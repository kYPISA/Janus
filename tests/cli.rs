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
fn python_integration_suite_from_janus_0_2() {
    let Ok(python) = which_python() else { return };
    let library = Path::new(env!("CARGO_BIN_EXE_janus")).with_file_name(if cfg!(windows) {
        "janus.dll"
    } else if cfg!(target_os = "macos") {
        "libjanus.dylib"
    } else {
        "libjanus.so"
    });
    if !library.exists() {
        return;
    }
    let status = Command::new(python)
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/python/test_integration.py"))
        .arg("--exe")
        .arg(env!("CARGO_BIN_EXE_janus"))
        .arg("--library")
        .arg(&library)
        .status()
        .unwrap();
    assert!(status.success());
}

fn which_python() -> Result<&'static str, ()> {
    for candidate in ["python3", "python"] {
        if Command::new(candidate)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return Ok(candidate);
        }
    }
    Err(())
}
