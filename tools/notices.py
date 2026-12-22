"""Collect notices from the exact crates used for the target(s) in a package."""

import json
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PREFIXES = ("license", "licence", "copying", "copyright", "notice", "unlicense")


def dependencies(targets):
    packages = {}
    for target in targets:
        metadata = subprocess.check_output(
            ["cargo", "metadata", "--locked", "--format-version", "1",
             "--filter-platform", target], cwd=ROOT,
        )
        for package in json.loads(metadata)["packages"]:
            if package["source"]:
                packages[package["name"], package["version"]] = package
    return [packages[key] for key in sorted(packages)]


def license_texts(package, roots):
    name = package["name"]
    root = Path(package["manifest_path"]).parent
    for entry in sorted(root.iterdir()):
        if entry.name.lower().startswith(PREFIXES):
            if entry.is_file():
                yield entry.read_text(encoding="utf-8")
            elif entry.name == "LICENSES":
                for path in sorted(entry.glob("*.txt")):
                    yield path.read_text(encoding="utf-8")

    # Some crates omit the license stored at their upstream workspace root.
    if name == "alloc-stdlib":
        yield (roots["alloc-no-stdlib"] / "LICENSE").read_text(encoding="utf-8")
    elif name.startswith("symphonia"):
        yield (ROOT / "tools/licenses/MPL-2.0.txt").read_text(encoding="utf-8")
    elif name == "libwebp-sys":
        authors = ", ".join(package["authors"])
        terms = (ROOT / "LICENSE").read_text(encoding="utf-8").split("Permission is hereby", 1)[1]
        yield f"MIT License\n\nlibwebp-sys authors: {authors}\n\nPermission is hereby{terms}"
        for path in ["vendor/COPYING", "vendor/PATENTS"]:
            yield (root / path).read_text(encoding="utf-8")
    elif name == "liblzma-sys":
        for path in ["xz/COPYING", "xz/COPYING.0BSD"]:
            yield (root / path).read_text(encoding="utf-8")


def collect(targets):
    packages = dependencies(targets)
    roots = {p["name"]: Path(p["manifest_path"]).parent for p in packages}
    texts = {}
    lines = [
        "Janus dependencies and build tools",
        "==================================",
        "",
        "Links below point to the source packages used for this build, including",
        "the unmodified MPL-2.0 components of Symphonia. Identical notices appear",
        "once. The numbers next to each package refer to the texts below.",
        "",
    ]
    for package in packages:
        name, version = package["name"], package["version"]
        numbers = []
        for body in license_texts(package, roots):
            key = body.strip()
            if key:
                numbers.append(str(texts.setdefault(key, len(texts) + 1)))
        if not numbers:
            raise ValueError(f"No notice for {name} {version}")
        lines.extend([
            f"{name} {version}  |  {package['license']}  |  {', '.join(numbers)}",
            f"  https://crates.io/crates/{name}/{version}",
        ])
    for body, number in texts.items():
        lines.extend(["", f"--- Notice {number} ---", "", body])
    return "\n".join(lines) + "\n"
