#!/usr/bin/env sh
set -eu
cd "$(dirname "$0")"

if ! command -v cargo >/dev/null 2>&1; then
    echo "[build] cargo not found. Install Rust from https://rustup.rs" >&2
    exit 1
fi

echo "[build] cargo build --release"
cargo build --release

mkdir -p build
cp -f target/release/janus build/janus
for lib in libjanus.so libjanus.dylib; do
    if [ -f "target/release/$lib" ]; then cp -f "target/release/$lib" "build/$lib"; fi
done
cp -f include/janus_lib.h build/janus_lib.h

echo "[build] Done. Files in $(pwd)/build:"
ls -l build
