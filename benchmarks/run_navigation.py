"""Time manifest listing and integrity checking on one multi-segment archive."""

import argparse
import json
import os
import random
import subprocess
import tempfile
from pathlib import Path

from measure import default_janus, executable, machine, measure, summarize, version


def benchmark(args, work):
    janus = executable(args.janus)
    source = work / "assets"
    source.mkdir()
    blob = source / "data.bin"
    block = random.Random(151).randbytes(1024 * 1024)
    with blob.open("wb") as stream:
        for _ in range(args.mib):
            stream.write(block)
    os.utime(blob, (1700000000, 1700000000))
    archive = work / "data.jan"
    measure([janus, "pack", source, "-o", archive, "-q", "--fast", "--threads", "2"])
    info = json.loads(subprocess.check_output([janus, "inspect", archive, "--json"]))
    if len(info["segments"]) < 2:
        raise RuntimeError("expected at least two segments")
    listing = [janus, "list", archive, "--json"]
    verify = [janus, "verify", archive, "--threads", "2", "--json"]
    commands = {"list": listing, "verify": verify}
    tools = {"janus": version(janus)}
    expected = json.loads(subprocess.check_output(listing))
    if args.baseline:
        baseline = executable(args.baseline)
        tools["baseline"] = version(baseline)
        previous = [baseline, "list", archive, "--json"]
        if json.loads(subprocess.check_output(previous)) != expected:
            raise RuntimeError("manifest listings differ")
        commands["baseline-list"] = previous
    measure([janus, "verify", archive, "--against", source, "-q"])
    results = {}
    for label, command in commands.items():
        measure(command)
        timings = [measure(command) for _ in range(args.runs)]
        result = summarize(timings, blob.stat().st_size)
        if label.endswith("list"):
            # A manifest lookup does not read the entire logical stream.
            del result["mib_per_s"]
        results[label] = result
        print(f"{label} {result['median_s']:.5f} s", flush=True)

    # The last segment only contains payload. Its CRC is outside the list operation.
    with archive.open("r+b") as stream:
        stream.seek(-1, os.SEEK_END)
        byte = stream.read(1)[0]
        stream.seek(-1, os.SEEK_END)
        stream.write(bytes([byte ^ 1]))
    if json.loads(subprocess.check_output(listing)) != expected:
        raise RuntimeError("corruption outside the manifest affected listing")
    bad = subprocess.run(verify, capture_output=True)
    if bad.returncode != 1 or json.loads(bad.stdout)["ok"] is not False:
        raise RuntimeError("verify did not detect a damaged tail")
    return {
        "machine": machine(), "tools": tools, "warmups": 1, "runs": args.runs,
        "input_bytes": blob.stat().st_size, "archive_bytes": archive.stat().st_size,
        "segments": len(info["segments"]), "results": results, "tail_corruption_detected": True,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--janus", default=default_janus())
    parser.add_argument("--baseline", help="Janus 0.3 executable")
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--mib", type=int, default=128)
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    if args.runs < 1 or not 16 <= args.mib <= 8191:
        parser.error("use at least one run and a size from 16 to 8191 MiB")
    with tempfile.TemporaryDirectory(prefix="janus-nav-") as directory:
        report = benchmark(args, Path(directory))
    if args.json:
        args.json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
