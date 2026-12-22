use std::fs;
use std::path::Path;
use std::process::Command;

fn janus() -> Command {
    Command::new(env!("CARGO_BIN_EXE_janus"))
}

fn sample(path: &Path, lines: usize) {
    let text: String = (0..lines)
        .map(|index| format!("line {index}: value={}\n", index * 7))
        .collect();
    fs::write(path, text).unwrap();
}

#[test]
fn file_round_trip_with_log() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("data.txt");
    sample(&input, 5000);
    let packed = root.path().join("data.jan");
    let restored = root.path().join("data.out");
    let log = root.path().join("log.json");
    let status = janus()
        .arg("-c")
        .arg(&input)
        .arg(&packed)
        .arg("--log")
        .arg(&log)
        .arg("--quiet")
        .status()
        .unwrap();
    assert!(status.success());
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&log).unwrap()).unwrap();
    assert_eq!(json["mode"], "compress");
    assert!(json["segments"]
        .as_array()
        .is_some_and(|segments| !segments.is_empty()));
    assert!(janus()
        .arg("-d")
        .arg(&packed)
        .arg(&restored)
        .arg("--quiet")
        .status()
        .unwrap()
        .success());
    assert_eq!(fs::read(&input).unwrap(), fs::read(&restored).unwrap());
}

#[test]
fn short_quiet_flag_is_never_an_output_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("input.txt"), b"keep the output name").unwrap();
    fs::write(root.join("-q"), b"unrelated").unwrap();
    for args in [["-c", "input.txt", "-q"], ["-d", "input.txt.jan", "-q"]] {
        let result = janus().current_dir(root).args(args).output().unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(result.stdout.is_empty(), "{result:?}");
        assert_eq!(fs::read(root.join("-q")).unwrap(), b"unrelated");
    }
    assert_eq!(
        fs::read(root.join("input.txt.jan.unjan")).unwrap(),
        b"keep the output name"
    );
}

#[test]
fn directory_pack_list_unpack() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("project");
    fs::create_dir_all(source.join("a/b")).unwrap();
    fs::create_dir_all(source.join("empty")).unwrap();
    sample(&source.join("a/one.txt"), 300);
    sample(&source.join("a/b/two.log"), 700);
    fs::write(
        source.join("blob.bin"),
        (0..20_000u32)
            .map(|value| (value * 31 % 256) as u8)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let archive = root.path().join("project.jan");
    assert!(janus()
        .arg("pack")
        .arg(&source)
        .arg("-o")
        .arg(&archive)
        .arg("-q")
        .status()
        .unwrap()
        .success());

    let listing = janus().arg("list").arg(&archive).output().unwrap();
    let listing = String::from_utf8_lossy(&listing.stdout);
    assert!(listing.contains("a/b/two.log"));
    assert!(listing.contains("empty/"));

    let restored = root.path().join("restored");
    assert!(janus()
        .arg("unpack")
        .arg(&archive)
        .arg("-o")
        .arg(&restored)
        .arg("-q")
        .status()
        .unwrap()
        .success());
    for relative in ["a/one.txt", "a/b/two.log", "blob.bin"] {
        assert_eq!(
            fs::read(source.join(relative)).unwrap(),
            fs::read(restored.join(relative)).unwrap()
        );
    }
    assert!(restored.join("empty").is_dir());

    let again = janus()
        .arg("unpack")
        .arg(&archive)
        .arg("-o")
        .arg(&restored)
        .output()
        .unwrap();
    assert_eq!(again.status.code(), Some(1));

    let legacy = root.path().join("legacy");
    assert!(janus()
        .arg("-d")
        .arg(&archive)
        .arg(&legacy)
        .arg("--quiet")
        .status()
        .unwrap()
        .success());
    assert_eq!(
        fs::read(source.join("a/one.txt")).unwrap(),
        fs::read(legacy.join("a/one.txt")).unwrap()
    );
}

#[test]
fn media_pack_logs_results_and_keeps_warnings_off_stdout() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("assets");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("game.lua"), b"start()").unwrap();
    let archive = temp.path().join("assets.jan");
    let log = temp.path().join("report.json");
    let result = janus()
        .arg("pack")
        .arg(&source)
        .arg("-o")
        .arg(&archive)
        .args(["--media", "lossless", "--threads", "1", "--quiet", "--log"])
        .arg(&log)
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("metadata"));
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&log).unwrap()).unwrap();
    assert_eq!(json["profile"], "lossless");
    assert_eq!(json["source_bytes"], 7);
    assert_eq!(
        json["pack"]["archive"]["compressed_size"],
        fs::metadata(archive).unwrap().len()
    );
}

#[test]
fn reports_cannot_replace_the_archive_or_an_input_file() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("assets");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("item"), b"untouched").unwrap();
    for log in ["./test.jan", "assets/item"] {
        let output = janus()
            .current_dir(temp.path())
            .args([
                "pack", "assets", "-o", "test.jan", "--media", "lossless", "--log", log,
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(!temp.path().join("test.jan").exists());
        assert_eq!(fs::read(source.join("item")).unwrap(), b"untouched");
    }
}

#[test]
fn plan_is_read_only_and_summary_does_not_identify_files() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("private");
    fs::create_dir(&dir).unwrap();
    image::RgbaImage::new(12, 12)
        .save(dir.join("secret-🔒.png"))
        .unwrap();
    fs::write(dir.join("music.lua"), b"song = 1").unwrap();
    let plan = |args: &[&str]| {
        let output = janus()
            .arg("plan")
            .arg(&dir)
            .arg("--json")
            .args(args)
            .env("JANUS_FFMPEG", temp.path().join("missing"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let plain = plan(&[]);
    assert_eq!(plain["groups"]["bytes"]["files"], 2);
    assert!(
        plain["plain_stream_bytes"].as_u64().unwrap() > plain["source_bytes"].as_u64().unwrap()
    );
    assert_eq!(plain["stream_limit_bytes"], 8u64 << 30);
    let media = plan(&["--media", "lossless"]);
    assert_eq!(media["groups"]["bytes"]["files"], 1);
    assert_eq!(media["groups"]["pixels"]["files"], 1);
    assert_eq!(media["items"].as_array().unwrap().len(), 2);
    assert!(media["ffmpeg_available"].is_null());
    let summary = plan(&["--media", "lossless", "--summary"]);
    assert_eq!(media["groups"], summary["groups"]);
    for private in ["secret", "music", "private", "items"] {
        assert!(!summary.to_string().contains(private));
    }
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
}

#[test]
fn unavailable_encoder_is_reported_and_preserves_input() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("input");
    fs::create_dir(&dir).unwrap();
    let archive = temp.path().join("media.jan");
    fs::write(dir.join("trailer.mp4"), b"video").unwrap();
    let run = |cmd: &str| {
        let mut cli = janus();
        cli.env("JANUS_FFMPEG", temp.path().join("missing"))
            .arg(cmd)
            .arg(&dir)
            .args(["--media", "small"]);
        cli
    };
    let preview = run("plan").arg("--json").output().unwrap();
    let json: serde_json::Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(json["unresolved"], 1);
    assert_eq!(json["ffmpeg_available"], false);
    assert_eq!(json["groups"]["bytes"]["files"], 1);
    let packed = run("pack")
        .args(["--quiet", "-o"])
        .arg(&archive)
        .output()
        .unwrap();
    assert!(packed.status.success());
    assert!(String::from_utf8_lossy(&packed.stderr).contains("kept original trailer.mp4"));
    let restored = temp.path().join("restored");
    janus::unpack_directory(&archive, &restored, 1, &janus::NoProgress).unwrap();
    assert_eq!(fs::read(restored.join("trailer.mp4")).unwrap(), b"video");
}

#[test]
fn fast_is_byte_exact_and_conflicts_with_trial() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("assets");
    fs::create_dir(&input).unwrap();
    let source = input.join("level.json");
    sample(&source, 4000);
    for (command, path) in [("-c", &source), ("pack", &input)] {
        let archive = tmp.path().join("fast.jan");
        let log = tmp.path().join("run.json");
        let mut cmd = janus();
        cmd.arg(command).arg(path);
        if command == "pack" {
            cmd.arg("-o");
        }
        cmd.arg(&archive)
            .args(["--fast", "--quiet", "--log"])
            .arg(&log);
        assert!(cmd.status().unwrap().success());
        let result: serde_json::Value = serde_json::from_slice(&fs::read(&log).unwrap()).unwrap();
        let segment = &result["segments"][0];
        if segment["algorithm"] == "brotli" {
            assert_eq!(segment["brotli_quality"], 5);
        } else {
            assert_eq!(segment["algorithm"], "lzma-ultra");
            assert_eq!(segment["notation_style"], "templates");
        }
        let output = tmp.path().join(format!("out-{command}"));
        assert!(janus()
            .arg("-d")
            .arg(&archive)
            .arg(&output)
            .arg("--quiet")
            .status()
            .unwrap()
            .success());
        let restored = if command == "pack" {
            output.join("level.json")
        } else {
            output
        };
        assert_eq!(fs::read(restored).unwrap(), fs::read(&source).unwrap());
        let invalid = cmd.arg("--trial").output().unwrap();
        assert_eq!(invalid.status.code(), Some(1));
    }
}

#[test]
fn verify_checks_data_and_reports_failure_as_json() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("sprite.bin");
    let archive = tmp.path().join("sprite.jan");
    fs::write(&input, b"x").unwrap();
    assert!(janus()
        .arg("-c")
        .arg(&input)
        .arg(&archive)
        .arg("--quiet")
        .status()
        .unwrap()
        .success());
    let verify = || {
        janus()
            .arg("verify")
            .arg(&archive)
            .arg("--json")
            .output()
            .unwrap()
    };
    let good = verify();
    assert!(good.status.success());
    let json: serde_json::Value = serde_json::from_slice(&good.stdout).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["restored_bytes"], 1);
    let mut bytes = fs::read(&archive).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&archive, bytes).unwrap();
    let bad = verify();
    assert_eq!(bad.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&bad.stdout).unwrap();
    assert_eq!(json["ok"], false);
    assert!(json["error"].as_str().unwrap().contains("segment 1"));
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
}

#[test]
fn verify_against_checks_names_empty_folders_and_contents() {
    let source = tempfile::tempdir().unwrap();
    let input = source.path().join("test.txt");
    let empty = source.path().join("empty");
    fs::create_dir(&empty).unwrap();
    let bytes = vec![b'x'; 139_000];
    fs::write(&input, &bytes).unwrap();
    for path in [input.as_path(), source.path()] {
        let archive = source.path().join("backup.jan");
        assert!(janus()
            .arg("-c")
            .arg(path)
            .arg(&archive)
            .arg("--quiet")
            .status()
            .unwrap()
            .success());
        let check = |success: bool, message: &str| {
            let result = janus()
                .arg("verify")
                .arg(&archive)
                .arg("--against")
                .arg(path)
                .arg("--json")
                .output()
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
            assert_eq!(json["ok"], success, "{json}");
            assert_eq!(result.status.success(), success);
            if success {
                assert_eq!(json["comparison"]["byte_exact_files"], 1);
            } else {
                assert!(json["error"].as_str().unwrap().contains(message), "{json}");
            }
        };
        check(true, "");
        let mut changed = bytes.clone();
        changed[100_001] ^= 1;
        fs::write(&input, changed).unwrap();
        check(false, "byte 100001");
        fs::write(&input, &bytes).unwrap();
        if path.is_dir() {
            fs::remove_dir(&empty).unwrap();
            check(false, "missing or wrong type: empty");
            fs::create_dir(&empty).unwrap();
            fs::write(source.path().join("extra"), b"").unwrap();
            check(false, "extra entry: extra");
        }
        fs::remove_file(archive).unwrap();
    }
}

#[test]
fn single_file_archive_is_not_unpacked_as_directory() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("x.txt");
    sample(&input, 10);
    let packed = root.path().join("x.jan");
    assert!(janus()
        .arg("-c")
        .arg(&input)
        .arg(&packed)
        .arg("--quiet")
        .status()
        .unwrap()
        .success());
    let output = janus()
        .arg("unpack")
        .arg(&packed)
        .arg("-o")
        .arg(root.path().join("dir"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn inspect_json_reports_segments() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("x.txt");
    sample(&input, 1000);
    let packed = root.path().join("x.jan");
    assert!(janus()
        .arg("-c")
        .arg(&input)
        .arg(&packed)
        .arg("--quiet")
        .status()
        .unwrap()
        .success());
    let output = janus()
        .arg("inspect")
        .arg(&packed)
        .arg("--json")
        .output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["version"], 3);
    assert_eq!(json["mode"], "single-file");
}

#[test]
fn an_existing_source_is_never_an_archive_destination() {
    let source = tempfile::tempdir().unwrap();
    let original = source.path().join("level.json");
    fs::write(&original, b"preserve me").unwrap();
    for flags in [&[][..], &["--media", "lossless"], &["--media", "balanced"]] {
        let result = janus()
            .arg("pack")
            .arg(source.path())
            .arg("-o")
            .arg(&original)
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&result.stderr).contains("source file"));
        assert_eq!(fs::read(&original).unwrap(), b"preserve me");
    }
}

#[test]
fn automatic_output_uses_the_folder_name_and_preserves_unrelated_files() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("assets");
    fs::create_dir(&input).unwrap();
    fs::write(input.join("credits.txt"), b"credits").unwrap();
    let archive = root.path().join("assets.jan");
    for mode in ["pack", "-c"] {
        let result = janus()
            .current_dir(&input)
            .args([mode, ".", "--quiet", "--fast"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(archive.is_file());
        assert_eq!(fs::read_dir(&input).unwrap().count(), 1);
    }
    fs::write(&archive, b"keep me").unwrap();
    let failed = janus().arg("pack").arg(&input).output().unwrap();
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(fs::read(archive).unwrap(), b"keep me");
}

#[test]
fn automatic_batch_bundle_cannot_replace_input_even_if_it_is_an_archive() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("source");
    fs::create_dir(&input).unwrap();
    let existing = input.join("converted.jan");
    assert!(janus()
        .arg("pack")
        .arg(&input)
        .arg("-o")
        .arg(&existing)
        .arg("-q")
        .status()
        .unwrap()
        .success());
    let original = fs::read(&existing).unwrap();
    let output = input.join("converted");
    let result = janus()
        .args(["media", "batch"])
        .arg(&input)
        .arg(&output)
        .arg("--bundle")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(!output.exists());
    assert_eq!(fs::read(existing).unwrap(), original);
}

#[test]
fn a_batch_report_cannot_replace_a_converted_file() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("in");
    let output = root.path().join("out");
    fs::create_dir(&input).unwrap();
    fs::create_dir(&output).unwrap();
    fs::write(input.join("credits.txt"), b"credits").unwrap();
    let result = janus()
        .args(["media", "batch"])
        .arg(&input)
        .arg(&output)
        .arg("--report")
        .arg(output.join("credits.txt"))
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("report path"));
    assert_eq!(fs::read_dir(&output).unwrap().count(), 0);
}
