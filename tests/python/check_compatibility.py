"""Check both directions using local release binaries. No downloads."""

import argparse
import json
import random
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "benchmarks"))
from corpus import generate
from measure import executable
from run_archives import snapshot
from run_media import make_fixtures, validate


def run(*args):
    result = subprocess.run(args, capture_output=True, timeout=180)
    if result.returncode:
        raise RuntimeError(f"{args[0]} {args[1]} failed\n"
                           + result.stderr.decode(errors="replace")[-2000:])
    return result.stdout


def directions(current, previous):
    for old in previous:
        yield old, current, []
        for flags in ([], ["--fast"], ["--trial"]):
            yield current, old, flags


def single_files(root, current, previous):
    samples = {
        "empty.txt": b"",
        "one.txt": b"A",
        "data.json": b"".join(
            b'{"foo":"level_17","level":%d,"ok":true,"other_string":%d}\n' % (i % 125, i % 511)
            for i in range(1200)
        ),
        "code.lua": b"for _,enemy in pairs(level.guards) do update(enemy) end\n" * 500,
        "random.bin": random.Random(55).randbytes(77123),
        "delta.dat": bytes(range(256)) * 51,
        "rle.bin": (b"A" * 100 + b"C" * 400 + b"3" * 400) * 69,
        "wide.bin": bytes(range(256)) * 33000,
    }
    count = 0
    for name, data in samples.items():
        source = root / name
        source.write_bytes(data)
        for writer, reader, flags in directions(current, previous):
            archive = root / f"{count}.jan"
            restored = root / f"{count}.out"
            run(writer, "-c", source, archive, "--threads", "2", *flags)
            run(current, "verify", archive, "--against", source)
            run(reader, "-d", archive, restored)
            if restored.read_bytes() != data:
                raise RuntimeError(f"mismatch for {name}, {writer} -> {reader}")
            count += 1
    print(f"Single files passed {count} checks", flush=True)


def folders(root, current, previous, ffmpeg):
    folder, media = root / "scripts", root / "media"
    generate(folder, "scripts")
    original = snapshot(folder)
    media.mkdir()
    formats = make_fixtures(media)
    count = 0
    for writer, reader, flags in directions(current, [previous]):
        for source, options in ((folder, []), (media, ["--media", "lossless"])):
            archive = root / f"bundle-{count}.jan"
            restored = root / f"restored-{count}"
            run(writer, "pack", source, "-o", archive, "--threads", "2", *options, *flags)
            run(current, "verify", archive, "--against", source)
            run(reader, "unpack", archive, "-o", restored, "--threads", "2")
            if source == media:
                entries = json.loads(run(current, "list", archive, "--json"))["entries"]
                codecs = {entry.get("encoding", {}).get("codec") for entry in entries}
                if 3 not in codecs or not codecs.intersection({1, 2}):
                    raise RuntimeError("expected encoded images and exact WAV in the media bundle")
                validate(ffmpeg, media, restored, formats)
            elif snapshot(restored) != original:
                raise RuntimeError(f"folder mismatch, {writer} -> {reader}")
            count += 1
    print(f"Directory and media bundles passed {count} checks")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", required=True, help="current executable")
    parser.add_argument("--v03", required=True, help="Janus 0.3 executable")
    parser.add_argument("--v02", help="Janus 0.2 executable for single-file checks")
    parser.add_argument("--ffmpeg", default="ffmpeg")
    args = parser.parse_args()
    current, v03 = executable(args.exe), executable(args.v03)
    previous = [v03]
    if args.v02:
        previous.append(executable(args.v02))
    with tempfile.TemporaryDirectory(prefix="janus-compat-") as directory:
        root = Path(directory)
        single_files(root, current, previous)
        folders(root, current, v03, executable(args.ffmpeg))


if __name__ == "__main__":
    main()
