"""Small, deterministic game-like inputs. No downloads or game files needed."""

import os
import random
import struct
import wave
import zlib
from pathlib import Path


def png(width, height, rows, channels=4, depth=8):
    """Write unfiltered scanlines so the sample data is independent of Pillow."""
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))

    color = {1: 0, 3: 2, 4: 6}[channels]
    header = struct.pack(">2I5B", width, height, depth, color, 0, 0, 0)
    scanlines = b"".join(b"\0" + row for row in rows)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
            + chunk(b"IDAT", zlib.compress(scanlines, 4)) + chunk(b"IEND", b""))


def scripts(root, levels=24):
    for level in range(levels):
        folder = root / f"level-{level:02d}"
        folder.mkdir()
        entities = [
            '{"name":"pylon_%d","type":"guard","level":%d,"at":[%d,%d],"active":true}'
            % (i, level, (i * 13 + level) % 941, (i * 43 - level) % 739)
            for i in range(420)
        ]
        (folder / "items.json").write_bytes(("[\n" + ",\n".join(entities) + "\n]\n").encode())
        (folder / "spawn.lua").write_bytes(b"".join(
            b'spawn("pylon_%d", %d, %d) -- level %d\n'
            % (i, i * 7 % 320, i * 3 % 719, level) for i in range(420)
        ))


def mixed(root):
    scripts(root, levels=6)
    (root / "unused" / "empty").mkdir(parents=True)
    (root / "credits.txt").write_bytes("“Janus” demo\n".encode())
    rng = random.Random(731)
    for i in range(6):
        folder = root / f"level-{i:02d}"
        rows = (bytes(value for x in range(256) for value in (
            (x + 7 * y + i) % 256, (x // 8 + y // 16 + i) % 16 * 16,
            (y - x + i) % 256, 255 if (x + y) % 19 else 0,
        )) for y in range(192))
        (folder / "overlay.png").write_bytes(png(256, 192, rows))
        (folder / "packed.bin").write_bytes(rng.randbytes(64 * 1024))
    with wave.open(str(root / "loop.wav"), "wb") as stream:
        stream.setparams((1, 2, 44100, 0, "NONE", "not compressed"))
        stream.writeframes(b"".join(
            struct.pack("<h", (i * 151 % 32767) - 16384) for i in range(44100 * 3)
        ))


def noise(root):
    (root / "noise.bin").write_bytes(random.Random(423).randbytes(1024 * 1024))


def repeats(root):
    block = random.Random(423).randbytes(256 * 1024)
    for i in range(4):
        (root / f"copy-{i}.bin").write_bytes(block)


CASES = {"scripts": scripts, "mixed": mixed, "noise": noise, "repeats": repeats}


def generate(root: Path, case: str):
    root.mkdir()
    CASES[case](root)
    # File times are part of most archive headers.
    for path in [root, *root.rglob("*")]:
        os.utime(path, (1700000000, 1700000000))
