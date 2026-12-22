"""Time byte and pixel-exact archives, validating every output with FFmpeg."""

import argparse
import json
import os
import random
import statistics
import struct
import subprocess
import tempfile
import wave
from collections import Counter
from pathlib import Path

from corpus import png
from measure import default_janus, executable, machine, measure, summarize, version
from run_archives import snapshot


def make_fixtures(root):
    """Use known channel values, including nonzero RGB under transparent pixels."""
    width, height = 256, 192
    rng = random.Random(42)
    cases = {
        "masks": ("rgba", 4, 8, lambda x, y, g, u, v: (u, g, v, 255 if x % 9 else 0)),
        "channels": ("rgb48be", 3, 16, lambda x, y, g, u, v: (x * 41 + y, g * 251 + u, 78 * y + x)),
        "albedo": ("rgb24", 3, 8, lambda x, y, g, u, v: (g, g + u, g + v)),
        "height": ("gray16be", 1, 16, lambda x, y, g, u, v: (v * x + u,)),
        "gradient": ("rgb24", 3, 8, lambda x, y, g, u, v: (x * 3, y, (x + y) % 128)),
        "shared": ("rgb24", 3, 8, lambda x, y, g, u, v: (u, g, g)),
    }
    formats = {}
    for name, (fmt, channels, depth, sample) in cases.items():
        noise = rng.randbytes(width * height)
        rows = []
        for y in range(height):
            row = bytearray()
            for x in range(width):
                green = noise[y * width + x]
                stripe = 37 + x % 19 + y * 3
                tile = (x // 16 + y // 16) % 2 * 128
                for value in sample(x, y, green, stripe, tile):
                    if depth == 8:
                        row.append(value % 256)
                    else:
                        row.extend(struct.pack(">H", value % 65536))
            rows.append(row)
        path = root / (name + ".png")
        path.write_bytes(png(width, height, rows, channels, depth))
        formats[path.name] = (fmt, b"".join(rows))
    sound = root / "steps.wav"
    with wave.open(str(sound), "wb") as stream:
        stream.setparams((1, 2, 44100, 0, "NONE", "not compressed"))
        ticks = [((i * 193) % 32767) - 16384 + rng.randint(-7, 7) for i in range(88200)]
        stream.writeframes(struct.pack(f"<{len(ticks)}h", *ticks))
    # A WAV application chunk after the PCM must survive too.
    wav = bytearray(sound.read_bytes() + b"JUNK\x04\x00\x00\x00abcd")
    struct.pack_into("<I", wav, 4, len(wav) - 8)
    sound.write_bytes(wav)
    for path in root.iterdir():
        os.utime(path, (1700000000, 1700000000))
    return formats


def validate(ffmpeg, source, restored, formats):
    if sorted(p.name for p in restored.iterdir()) != sorted(p.name for p in source.iterdir()):
        raise RuntimeError("file set changed")
    for path in restored.iterdir():
        if path.name in formats:
            fmt, pixels = formats[path.name]
            # IHDR includes the dimensions, bit depth and colour type.
            if path.read_bytes()[16:26] != (source / path.name).read_bytes()[16:26]:
                raise RuntimeError(f"PNG layout changed in {path.name}")
            decoded = subprocess.check_output([
                ffmpeg, "-v", "error", "-i", path, "-frames:v", "1",
                "-pix_fmt", fmt, "-f", "rawvideo", "-",
            ])
            if decoded != pixels:
                raise RuntimeError(f"pixels changed in {path.name}")
        elif path.read_bytes() != (source / path.name).read_bytes():
            raise RuntimeError(f"file bytes changed in {path.name}")


def pixel_digest(ffmpeg, path, fmt):
    return subprocess.check_output([
        ffmpeg, "-v", "error", "-i", path, "-frames:v", "1",
        "-pix_fmt", fmt, "-c:v", "rawvideo", "-f", "hash", "-hash", "sha256", "-",
    ])


def check_folder(ffmpeg, source, target, original, entries, pixels):
    restored = snapshot(target)
    if original.keys() != restored.keys():
        raise RuntimeError("extracted paths differ")
    for name, value in original.items():
        if restored[name] == value:
            continue
        if entries.get(name, {}).get("codec") not in {"jpix", "webp"}:
            raise RuntimeError(f"file bytes or entry type changed in {name}")
        # Expanding paletted PNG to 16 bits can introduce scaler rounding
        # that differs from RGBA8 expansion. Compare at the source depth.
        with (source / name).open("rb") as stream:
            header = stream.read(26)
        png8 = header.startswith(b"\x89PNG\r\n\x1a\n") and header[24] <= 8
        fmt = "rgba" if png8 else "rgba64le"
        if name not in pixels:
            pixels[name] = pixel_digest(ffmpeg, source / name, fmt)
        if pixels[name] != pixel_digest(ffmpeg, target / name, fmt):
            raise RuntimeError(f"pixels changed in {name}")


def benchmark(args, work):
    janus = executable(args.janus)
    ffmpeg = executable(args.ffmpeg)
    media = ["--media", "lossless"]
    modes = [
        ("byte-exact", janus, []),
        ("lossless", janus, media),
        ("lossless-fast", janus, [*media, "--fast"]),
    ]
    if args.trial:
        modes.append(("lossless-trial", janus, [*media, "--trial"]))
    if args.baseline:
        modes.insert(0, ("baseline-lossless", executable(args.baseline), media))
    pixels = {}
    if args.folder:
        source = args.folder.resolve(strict=True)
        if not source.is_dir() or work.resolve().is_relative_to(source):
            raise ValueError("choose a folder outside the benchmark temporary directory")
        if args.json and args.json.resolve().is_relative_to(source):
            raise ValueError("write the benchmark report outside the source folder")
        original = snapshot(source)
        sizes = {name: data[0] for name, data in original.items() if data is not None}
    else:
        source = work / "assets"
        source.mkdir()
        formats = make_fixtures(source)
        validate(ffmpeg, source, source, formats)
        sizes = {path.name: path.stat().st_size for path in sorted(source.iterdir())}
    size = sum(sizes.values())
    results = {}
    threads = ["--threads", str(args.threads)]
    for label, exe, options in modes:
        pack, unpack, outputs = [], [], []
        print(label, flush=True)
        for i in range(args.runs + 1):
            with tempfile.TemporaryDirectory(dir=work) as directory:
                archive = Path(directory) / "media.jan"
                target = Path(directory) / "restored"
                packing = measure([exe, "pack", source, "-o", archive, "-q", *threads, *options])
                unpacking = measure([exe, "unpack", archive, "-o", target, "-q", *threads])
                measure([janus, "verify", archive, "--against", source, "-q", *threads])
                if i == 0:
                    listing = json.loads(subprocess.check_output([janus, "list", archive, "--json"]))
                    entries = {
                        item["path"]: {
                            "payload": item["size"],
                            "codec": ["bytes", "jpix", "webp", "flac"][item.get("encoding", {}).get("codec", 0)],
                        } for item in listing["entries"] if item["kind"] != "directory"
                    }
                if args.folder:
                    check_folder(ffmpeg, source, target, original, entries, pixels)
                else:
                    validate(ffmpeg, source, target, formats)
                if i:
                    pack.append(packing)
                    unpack.append(unpacking)
                    outputs.append(archive.stat().st_size)
        details = ({"codec_counts": Counter(item["codec"] for item in entries.values())}
                   if args.folder else {"entries": entries})
        results[label] = {
            "version": version(exe), "bytes": statistics.median(outputs), "sizes": outputs,
            "pack": summarize(pack, size), "unpack": summarize(unpack, size), **details,
        }
        print(f"  {results[label]['bytes']:,} B  pack {statistics.median(t[0] for t in pack):.4f} s",
              flush=True)
    return {
        "machine": machine(), "threads_requested": args.threads, "runs": args.runs,
        "warmups": 1, "ffmpeg": version(ffmpeg, "-version"),
        "input_bytes": size, "file_count": len(sizes), "results": results,
        **({"case": "external"} if args.folder else {"files": sizes, "case": "generated"}),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--janus", default=default_janus())
    parser.add_argument("--baseline", help="Janus 0.3 executable")
    parser.add_argument("--ffmpeg", default="ffmpeg")
    parser.add_argument("--folder", type=Path, help="measure your folder and omit file names from JSON")
    parser.add_argument("--trial", action="store_true", help="include high-effort lossless packing")
    parser.add_argument("--threads", type=int, default=2, choices=range(1, 17))
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    with tempfile.TemporaryDirectory(prefix="janus-media-") as directory:
        report = benchmark(args, Path(directory))
    if args.json:
        args.json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
