"""Benchmark byte-exact directory archiving. Python 3.10+ and a Janus binary."""

import argparse
import hashlib
import json
import statistics
import tempfile
from pathlib import Path

from corpus import CASES, generate
from measure import default_janus, executable, machine, measure, summarize, version


def snapshot(root):
    """Include file contents and empty directories, excluding times and permissions."""
    entries = {}
    for path in sorted(root.rglob("*")):
        name = path.relative_to(root).as_posix()
        if path.is_symlink() or getattr(path, "is_junction", lambda: False)():
            raise ValueError(f"links are outside the benchmark contract: {name}")
        if path.is_dir():
            entries[name] = None
        elif path.is_file():
            digest = hashlib.sha256()
            with path.open("rb") as stream:
                for block in iter(lambda: stream.read(1024 * 1024), b""):
                    digest.update(block)
            entries[name] = (path.stat().st_size, digest.hexdigest())
        else:
            raise ValueError(f"not a regular file: {name}")
    return entries


def tools(args, versions):
    threads = str(args.threads)
    modes = [
        ("janus", args.janus, []),
        ("janus-fast", args.janus, ["--fast"]),
        ("janus-trial", args.janus, ["--trial"]),
    ]
    if args.baseline:
        modes.insert(0, ("baseline", args.baseline, []))
    for label, path, flags in modes:
        exe = executable(path)
        versions[label] = version(exe)
        yield label, ".jan", (
            [exe, "pack", ".", "-o", "{archive}", "-q", "--threads", threads, *flags],
            [exe, "unpack", "{archive}", "-o", "{out}", "-q", "--threads", threads],
        )
    if args.seven_zip:
        exe = executable(args.seven_zip)
        versions["7zip"] = version(exe, "i")
        for label, fmt, method in [("zip", "zip", "deflate"), ("7z", "7z", "lzma2")]:
            yield label, "." + fmt, (
                [exe, "a", "-t" + fmt, "-mm=" + method, "-mx=7", "-mmt=" + threads,
                 "-bd", "{archive}", "."],
                [exe, "x", "-bd", "-y", "-mmt=" + threads, "-o{out}", "{archive}"],
            )
    if args.tar:
        exe = executable(args.tar)
        versions["tar"] = version(exe)
        yield "tar-zstd", ".tar.zst", (
            [exe, "-c", "--zstd", "-f", "{archive}", "."],
            [exe, "-x", "-f", "{archive}", "-C", "{out}"],
        )


def run_case(root, work, tools_to_run, runs):
    original = snapshot(root)
    size = sum(entry[0] for entry in original.values() if entry)
    files = sum(value is not None for value in original.values())
    results = {label: [] for label, _, _ in tools_to_run}
    print(f"{files} files, {size:,} bytes", flush=True)
    # Rotate first position across runs. Round zero is a full warm-up.
    for index in range(runs + 1):
        rotation = index % len(tools_to_run)
        for label, suffix, commands in tools_to_run[rotation:] + tools_to_run[:rotation]:
            with tempfile.TemporaryDirectory(dir=work) as base:
                archive = Path(base) / ("bundle" + suffix)
                restored = Path(base) / "restored"
                restored.mkdir()
                pack, unpack = [[part.format(archive=archive, out=restored)
                                 for part in command] for command in commands]
                packing = measure(pack, root)
                unpacking = measure(unpack, base)
                if snapshot(restored) != original:
                    raise RuntimeError(f"{label} changed the directory tree or file contents")
                if index:
                    results[label].append((archive.stat().st_size, packing, unpacking))
    report = {}
    for label, rows in results.items():
        sizes, packing, unpacking = zip(*rows)
        output = statistics.median(sizes)
        report[label] = {
            "bytes": output, "sizes": list(sizes),
            "pack": summarize(packing, size), "unpack": summarize(unpacking, size),
        }
        print(f"  {label:14} {output:>10,} B  "
              f"pack {report[label]['pack']['median_s']:.4f} s  "
              f"unpack {report[label]['unpack']['median_s']:.4f} s", flush=True)
    return {
        "files": files, "directories": len(original) - files,
        "input_bytes": size, "results": report,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--janus", default=default_janus())
    parser.add_argument("--baseline", help="Janus 0.3 executable")
    parser.add_argument("--seven-zip", help="7z or 7zz executable")
    parser.add_argument("--tar", help="tar with --zstd support (default compression settings)")
    parser.add_argument("--threads", type=int, default=2, choices=range(1, 17))
    parser.add_argument("--runs", type=int, default=5, help="timed runs after one warm-up")
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--case", choices=CASES, action="append")
    group.add_argument("--folder", type=Path, help="use a user folder instead of synthetic inputs")
    parser.add_argument("--json", type=Path, help="write measurements without paths or filenames")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    versions = {}
    suite = list(tools(args, versions))
    summary = {
        "machine": machine(), "tools": versions, "threads_janus_7z": args.threads,
        "warmups": 1, "runs": args.runs, "checks": "tree + SHA-256 on every extraction",
        "cases": {},
    }
    with tempfile.TemporaryDirectory(prefix="janus-bench-") as directory:
        work = Path(directory).resolve()
        cases = ["external"] if args.folder else args.case or list(CASES)
        for case in cases:
            if args.folder:
                root = args.folder.resolve(strict=True)
                if not root.is_dir() or work.is_relative_to(root):
                    parser.error("choose a folder outside the benchmark temporary directory")
                if args.json and args.json.resolve().is_relative_to(root):
                    parser.error("write the benchmark report outside the input folder")
            else:
                root = work / case
                generate(root, case)
            print(case, end=" ", flush=True)
            summary["cases"][case] = run_case(root, work, suite, args.runs)
    if args.json:
        args.json.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
