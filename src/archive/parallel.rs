use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

/// Runs `work` over a stream of jobs on `threads` workers and hands results to
/// `consume` strictly in submission order, keeping at most `2 * threads` jobs in flight.
///
/// This is the Rust counterpart of the original thread pool plus reorder buffer.
pub fn run_ordered<Job, Output, Error>(
    threads: usize,
    mut next_job: impl FnMut() -> Result<Option<Job>, Error>,
    work: impl Fn(Job) -> Result<Output, Error> + Sync,
    mut consume: impl FnMut(Output) -> Result<(), Error>,
) -> Result<(), Error>
where
    Job: Send,
    Output: Send,
    Error: Send,
{
    if threads <= 1 {
        while let Some(job) = next_job()? {
            consume(work(job)?)?;
        }
        return Ok(());
    }

    let window = threads * 2;
    std::thread::scope(|scope| {
        let (job_sender, job_receiver) = mpsc::sync_channel::<(usize, Job)>(window);
        let job_receiver = Arc::new(Mutex::new(job_receiver));
        let (result_sender, result_receiver) = mpsc::channel::<(usize, Result<Output, Error>)>();
        let work = &work;

        for _ in 0..threads {
            let receiver = Arc::clone(&job_receiver);
            let sender = result_sender.clone();
            scope.spawn(move || loop {
                let next = match receiver.lock() {
                    Ok(guard) => guard.recv(),
                    Err(_) => break,
                };
                let Ok((index, job)) = next else { break };
                if sender.send((index, work(job))).is_err() {
                    break;
                }
            });
        }
        drop(result_sender);

        let mut pending = BTreeMap::new();
        let mut submitted = 0usize;
        let mut written = 0usize;
        let mut exhausted = false;
        let mut failure: Option<Error> = None;

        loop {
            while !exhausted && failure.is_none() && submitted - written < window {
                match next_job() {
                    Ok(Some(job)) => {
                        if job_sender.send((submitted, job)).is_err() {
                            exhausted = true;
                        } else {
                            submitted += 1;
                        }
                    }
                    Ok(None) => exhausted = true,
                    Err(error) => {
                        failure = Some(error);
                        exhausted = true;
                    }
                }
            }
            if written == submitted {
                break;
            }
            let Ok((index, result)) = result_receiver.recv() else {
                break;
            };
            pending.insert(index, result);
            while let Some(result) = pending.remove(&written) {
                written += 1;
                match result {
                    Ok(output) if failure.is_none() => {
                        if let Err(error) = consume(output) {
                            failure = Some(error);
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        if failure.is_none() {
                            failure = Some(error);
                        }
                    }
                }
            }
        }
        drop(job_sender);
        failure.map_or(Ok(()), Err)
    })
}

/// Default worker count: half the available cores, at least one, at most two
/// (the original engine's default, chosen to bound Brotli/LZMA memory).
pub fn default_threads() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1);
    (cores / 2).clamp(1, 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(threads: usize, count: usize) -> Vec<usize> {
        let mut next = 0;
        let mut output = Vec::new();
        run_ordered::<usize, usize, String>(
            threads,
            || {
                next += 1;
                Ok((next <= count).then_some(next))
            },
            |job| {
                std::thread::sleep(std::time::Duration::from_micros(
                    ((job * 7919) % 13) as u64 * 50,
                ));
                Ok(job * 10)
            },
            |result| {
                output.push(result);
                Ok(())
            },
        )
        .unwrap();
        output
    }

    #[test]
    fn preserves_order_for_any_thread_count() {
        let expected: Vec<usize> = (1..=50).map(|value| value * 10).collect();
        for threads in [1, 2, 3, 8] {
            assert_eq!(collect(threads, 50), expected);
        }
    }

    #[test]
    fn propagates_worker_errors() {
        let mut next = 0;
        let result = run_ordered::<usize, usize, String>(
            4,
            || {
                next += 1;
                Ok((next <= 20).then_some(next))
            },
            |job| {
                if job == 7 {
                    Err(format!("job {job} failed"))
                } else {
                    Ok(job)
                }
            },
            |_| Ok(()),
        );
        assert_eq!(result, Err("job 7 failed".to_string()));
    }

    #[test]
    fn propagates_consumer_errors() {
        let mut next = 0;
        let result = run_ordered::<usize, usize, String>(
            2,
            || {
                next += 1;
                Ok((next <= 10).then_some(next))
            },
            Ok,
            |value| {
                if value == 3 {
                    Err("stop".into())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(result, Err("stop".to_string()));
    }
}
