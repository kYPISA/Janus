#!/usr/bin/env sh
set -eu
cd "$(dirname "$0")"

command -v cargo >/dev/null || { echo "Install Rust from https://rustup.rs" >&2; exit 1; }
command -v python3 >/dev/null || { echo "Packaging requires Python 3.10 or newer." >&2; exit 1; }
target="${CARGO_TARGET_DIR:-target}"

case "$(uname -s)" in
    Linux)
        platform=linux
        cargo build --target x86_64-unknown-linux-gnu --release --locked
        release="$target/x86_64-unknown-linux-gnu/release"
        ;;
    Darwin)
        platform=mac
        export MACOSX_DEPLOYMENT_TARGET=11.0
        for arch in x86_64 aarch64; do
            cargo build --target "$arch-apple-darwin" --release --locked
        done
        release="$target/universal/release"
        mkdir -p "$release"
        for file in janus libjanus.dylib; do
            lipo -create "$target/x86_64-apple-darwin/release/$file" \
                "$target/aarch64-apple-darwin/release/$file" -output "$release/$file"
            codesign --force --sign - --identifier "io.github.kypisa.$file" "$release/$file"
            codesign --verify --strict --all-architectures "$release/$file"
        done
        ;;
    *) echo "Use cargo build --release --locked on this platform." >&2; exit 1 ;;
esac
python3 -B tools/package.py --platform "$platform" --bin-dir "$release"
