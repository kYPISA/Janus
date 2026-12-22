# Contributing to Janus

## Reporting a problem

Start with `janus --version`, your operating system and a minimal command.
For a folder, `janus plan assets --summary --json` gives counts and sizes
without file names. Include the same `--media` profile you used, if any.
Review pasted errors, full logs and reports for private paths.

- If a file changed, say whether you expected matching bytes, pixels or
  samples. Include `verify --against` output after removing names.
- If a pack is slower or larger, compare the same input and preservation
  settings on both versions. Include input bytes, output bytes, thread
  count and median elapsed time. The [benchmark scripts](benchmarks/RESULTS.md)
  can generate a small case or measure your folder locally.
- If a video conversion fails, include FFmpeg and ffprobe versions, the
  chosen codec and any resizing flags.

A script that makes a small failing example is ideal. Please avoid sharing
private game assets, crash dumps, customer data or unredacted logs. Submit
reports through [GitHub Issues](https://github.com/kYPISA/Janus/issues).

## Local checks

Use a stable Rust toolchain, a native C compiler and Python 3.10+.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
python3 -B benchmarks/demo.py
```

Run the integration suite against the CLI and the library from the same
build. On macOS use `libjanus.dylib`. On Windows use `python`, `janus.exe`
and `janus.dll`. When running inside an extracted ZIP, replace
`target/release/` with `./`.

```sh
python3 -B tests/python/test_integration.py --exe target/release/janus --library target/release/libjanus.so -v
python3 -B tests/python/test_media.py --exe target/release/janus -v
```

The second command requires FFmpeg and ffprobe. For format changes, run
the [compatibility checks](tests/python/check_compatibility.py) with local
copies of earlier releases. The suite does not download binaries.

```sh
python3 -B tests/python/check_compatibility.py --exe target/release/janus --v03 /path/to/0.3/janus --v02 /path/to/0.2/janus
```

Keep regression inputs small and generated. A codec change should include
a round trip and a malformed-input check where applicable. When reporting
a speedup, include the size trade-off and a case that did not improve.
