/// Pluggable statistics backend used by the segment pipeline.
///
/// Janus 0.2 shipped a CPU implementation and a GPU stub that reports itself
/// and falls back to the CPU path; both are preserved here.
pub trait AnalysisEngine: Send + Sync {
    /// Order-0 Shannon entropy in bits per byte.
    fn entropy(&self, data: &[u8]) -> f64;

    /// Short identifier shown in debug logs.
    fn name(&self) -> &'static str;
}

/// Exact byte-histogram analysis on the CPU.
#[derive(Debug, Default, Clone, Copy)]
pub struct CpuAnalysis;

impl AnalysisEngine for CpuAnalysis {
    fn entropy(&self, data: &[u8]) -> f64 {
        shannon_entropy(data)
    }

    fn name(&self) -> &'static str {
        "cpu"
    }
}

/// Placeholder for a future GPU histogram kernel; always delegates to the CPU.
#[derive(Debug, Default, Clone, Copy)]
pub struct GpuAnalysisStub;

impl AnalysisEngine for GpuAnalysisStub {
    fn entropy(&self, data: &[u8]) -> f64 {
        shannon_entropy(data)
    }

    fn name(&self) -> &'static str {
        "gpu-stub"
    }
}

/// Order-0 Shannon entropy of `data` in bits per byte (0.0 for empty input).
pub fn shannon_entropy(data: &[u8]) -> f64 {
    if data.is_empty() {
        return 0.0;
    }
    let mut histogram = [0usize; 256];
    for &byte in data {
        histogram[byte as usize] += 1;
    }
    let inverse_size = 1.0 / data.len() as f64;
    histogram
        .iter()
        .filter(|&&count| count > 0)
        .map(|&count| {
            let probability = count as f64 * inverse_size;
            -probability * probability.log2()
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entropy_of_constant_data_is_zero() {
        assert_eq!(shannon_entropy(&[7u8; 1024]), 0.0);
        assert_eq!(shannon_entropy(&[]), 0.0);
    }

    #[test]
    fn entropy_of_all_byte_values_is_eight_bits() {
        let data: Vec<u8> = (0..=255u8).collect();
        assert!((shannon_entropy(&data) - 8.0).abs() < 1e-12);
    }

    #[test]
    fn gpu_stub_matches_cpu() {
        let data = b"hello janus hello janus";
        assert_eq!(GpuAnalysisStub.entropy(data), CpuAnalysis.entropy(data));
        assert_eq!(GpuAnalysisStub.name(), "gpu-stub");
    }
}
