"""Package a Janus release from a Cargo output directory. Python 3.10+."""

import argparse
import os
import re
import stat
import subprocess
import tempfile
import time
import zipfile
from pathlib import Path

from notices import ROOT, collect

TARGETS = {
    "windows": ["x86_64-pc-windows-msvc"],
    "linux": ["x86_64-unknown-linux-gnu"],
    "mac": ["x86_64-apple-darwin", "aarch64-apple-darwin"],
}
DOCUMENTS = (
    "README.md", "LICENSE", "CHANGELOG.md", "CONTRIBUTING.md",
    "docs/CLI.md", "docs/QUICKSTART.md", "examples/roundtrip.c",
    "tests/python/test_integration.py", "tests/python/test_media.py",
    "tests/python/check_compatibility.py",
    "benchmarks/demo.py", "benchmarks/corpus.py", "benchmarks/measure.py",
    "benchmarks/run_archives.py", "benchmarks/run_media.py",
    "benchmarks/run_navigation.py", "benchmarks/run_video.py",
    "benchmarks/RESULTS.md", "benchmarks/MEDIA.md", "benchmarks/media_results.json",
)
REPORTS = ("archives", "godot", "media", "media-godot", "navigation", "video")


def binaries(platform, folder):
    if platform == "windows":
        library = folder / "janus.dll.lib"
        if not library.is_file():
            library = folder / "janus.lib"
        return {"janus.exe": folder / "janus.exe", "janus.dll": folder / "janus.dll",
                "janus.lib": library}
    shared = "libjanus.dylib" if platform == "mac" else "libjanus.so"
    return {"janus": folder / "janus", shared: folder / shared}


def start_here(platform, version):
    exe = r".\janus.exe" if platform == "windows" else "./janus"
    host = {"windows": "Windows x64", "linux": "Linux x86-64 (glibc)",
            "mac": "macOS 11+ (Intel and Apple silicon)"}[platform]
    apple = ("\nThe macOS binaries are ad hoc signed and not notarized by Apple.\n"
             "If macOS blocks them, you can build from source. See README.md.\n"
             if platform == "mac" else "")
    return f"""Janus {version} for {host}

Janus is a command-line tool. Extract the entire ZIP and open a terminal
in the extracted folder.
  {exe} --version
  {exe} --help

Try a temporary example with Python 3.10+ (no network or FFmpeg needed).
  {"python" if platform == "windows" else "python3"} -B benchmarks/demo.py

For a folder named assets, choose a new output location for each command.
  {exe} pack assets -o backup.jan --fast
  {exe} verify backup.jan --against assets
  {exe} unpack backup.jan -o restored

Keep the original files. Plain pack preserves file bytes. Adding --media
lossless can change image metadata and file bytes. The balanced and small
profiles can change filenames and quality. Links and special files are skipped.
{apple}
See docs/QUICKSTART.md for your first archive and docs/CLI.md for all options.
The C example uses janus_lib.h in the root of this ZIP.
https://github.com/kYPISA/Janus
"""


def write_entry(archive, name, data, timestamp):
    info = zipfile.ZipInfo(name, timestamp)
    info.create_system = 3
    mode = 0o755 if name in {"janus", "janus.exe"} else 0o644
    info.external_attr = (stat.S_IFREG | mode) << 16
    archive.writestr(info, data, compress_type=zipfile.ZIP_DEFLATED, compresslevel=9)


def package(platform, folder, output):
    manifest = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    version = re.search(r'^version\s*=\s*"([^"]+)"', manifest, re.MULTILINE)[1]
    files = binaries(platform, folder)
    files["janus_lib.h"] = ROOT / "include/janus_lib.h"
    files.update({name: ROOT / name for name in DOCUMENTS})
    for case in REPORTS:
        path = f"benchmarks/results/{case}.json"
        files[path] = ROOT / path

    sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
    rust = Path(sysroot) / "share/doc/rust/COPYRIGHT-library.html"
    if rust.is_file():
        files["licenses/rust-library.html"] = rust
    for path in files.values():
        if not path.is_file() or path.stat().st_size == 0:
            raise FileNotFoundError(f"Missing or empty package input: {path}")

    notices = collect(TARGETS[platform])
    epoch = int(os.environ.get("SOURCE_DATE_EPOCH", time.time()))
    timestamp = time.gmtime(max(epoch, 315532800))[:6]  # ZIP dates start in 1980.
    output.mkdir(parents=True, exist_ok=True)
    target = output / f"janus {version} {platform}.zip"
    with tempfile.TemporaryDirectory(dir=output) as temp:
        path = Path(temp) / target.name
        with zipfile.ZipFile(path, "w") as archive:
            write_entry(archive, "START-HERE.txt", start_here(platform, version), timestamp)
            for name, source in files.items():
                write_entry(archive, name, source.read_bytes(), timestamp)
            write_entry(archive, "THIRD_PARTY_NOTICES.txt", notices, timestamp)
        with zipfile.ZipFile(path) as archive:
            damaged = archive.testzip()
            if damaged:
                raise ValueError(f"Bad ZIP entry: {damaged}")
        os.replace(path, target)
    print(target)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--platform", required=True, choices=TARGETS)
    parser.add_argument("--bin-dir", required=True, type=Path)
    parser.add_argument("--output-dir", type=Path, default=ROOT / "build")
    options = parser.parse_args()
    package(options.platform, options.bin_dir, options.output_dir)
