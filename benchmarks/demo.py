"""Pack and verify a temporary example project with no downloads."""

import argparse
import hashlib
import subprocess
import tempfile
from pathlib import Path

from corpus import generate
from measure import default_janus


def files(root):
    return {
        item.relative_to(root): hashlib.sha256(item.read_bytes()).digest() if item.is_file() else None
        for item in root.rglob("*")
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--janus", type=Path, default=default_janus(), help="path to the Janus executable")
    args = parser.parse_args()
    exe = args.janus.resolve()
    if not exe.is_file():
        parser.error("build Janus first or use --janus PATH")

    with tempfile.TemporaryDirectory(prefix="janus-demo-") as directory:
        root = Path(directory)
        source = root / "assets"
        generate(source, "mixed")

        def run(*command):
            print("\n$ janus", *command, flush=True)
            subprocess.run([exe, *command], cwd=root, check=True)

        print("Generated a temporary folder with scripts, PNG overlays, PCM audio and binary data.")
        run("plan", "assets", "--media", "lossless", "--summary")
        run("pack", "assets", "-o", "backup.jan", "--fast")
        run("verify", "backup.jan", "--against", "assets")
        run("unpack", "backup.jan", "-o", "restored", "-q")
        if files(source) != files(root / "restored"):
            raise RuntimeError("extracted tree or file contents changed")
        print("All file hashes and directory names match.", flush=True)

        run("pack", "assets", "-o", "textures.jan", "--fast", "--media", "lossless")
        run("verify", "textures.jan", "--against", "assets")
        print("\nThe second archive may rewrite image metadata. Keep the byte-exact archive for backups.")
        print("Both checks passed. Removing the temporary example.")


if __name__ == "__main__":
    main()
