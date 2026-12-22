# Janus

**Archive a game project and verify it against the original.** Janus is a
command-line tool that packs a folder into one `.jan` file. Keep regular
files byte for byte, or let Janus compress eligible textures as pixels and
PCM audio as samples. Verify either archive against the source folder
without extracting a second copy.

[Releases](https://github.com/kYPISA/Janus/releases) · [Quick start](docs/QUICKSTART.md) · [CLI guide](docs/CLI.md) · [Benchmarks](benchmarks/RESULTS.md) · [What's new](CHANGELOG.md)

```console
$ janus plan assets --media lossless --summary
Pack preview (lossless)  26 files, 8 directories, 1.81 MB input
bytes       20 files      924.66 KB
pixels       6 files      925.38 KB

$ janus pack assets -o textures.jan --media lossless --fast
[Janus Engine] textures.jan (lossless profile): 26 files, 1.81 MB -> 409.90 KB (77.8% smaller) in 0.1 s

$ janus verify textures.jan --against assets
Source matches: 20 byte-exact, 6 pixel-exact, 0 skipped links or special files
```

An excerpt from the generated demo. Its repeating overlays compress especially
well. Run `python -B benchmarks/demo.py` in an extracted 0.4.0 package to try
both modes in a temporary folder. Python 3.10+ is the only demo dependency.
It works offline.

## Try it on your project

Extract the ZIP for Windows x64, Linux x86-64 (glibc) or macOS 11+ (Intel
and Apple silicon). Open a terminal there. Use `.\janus.exe` in PowerShell
or `./janus` on Linux and macOS in place of `janus` below. The commands
in this guide require 0.4.0. If an earlier version is the latest published
release, [build from source](#build-from-source).

```sh
janus pack assets -o backup.jan --fast
janus verify backup.jan --against assets
janus unpack backup.jan -o restored
```

Use a new or empty destination. Plain `pack` preserves regular file bytes
and empty directories. Links and special files are skipped with a warning.
Keep the source until you have checked the restored project.

| Goal | Command | What can change |
|---|---|---|
| Iterate quickly | `janus pack assets --fast` | Compression effort only |
| Spend more time on size | `janus pack assets --trial` | Compression effort only |
| Preview texture and audio candidates | `janus plan assets --media lossless` | Nothing is written |
| Compress decoded textures | `janus pack assets --media lossless` | Image bytes and metadata can change. Decoded pixels match |
| Make smaller distribution copies | `janus pack assets --media small` | Quality, formats and paths can change. Check engine references |
| See the directory tree | `janus list backup.jan` | Only reads through the manifest |
| Test a download | `janus verify backup.jan` | Reads all segments and decodes embedded media |

**For backups, omit `--media`.** The `lossless` profile reconstructs eligible
images in the original format. A re-encoded PNG can have a different hash.
Supported PCM WAV files keep their original headers, samples and trailing
data. The optional `balanced` and `small` profiles may use FFmpeg. They
are intended for copies you can inspect before shipping.

## How fast is it?

Median wall-clock time on Windows 11, Ryzen 7 5700X, five timed runs after
a warm-up. These three comparisons preserve file bytes. All sizes include
the complete archive.

| Input | Janus 0.3.0 | Janus 0.4.0 `--fast` | 7z LZMA2 |
|---|---:|---:|---:|
| 48 generated Lua and JSON files | 2.445 s · 33,450 B | **0.109 s · 28,162 B** | 0.143 s · 32,683 B |
| 26 mixed files | 3.017 s · 1,311,385 B | **0.072 s** · 1,356,343 B | 0.136 s · **1,310,261 B** |
| 48 files from a [Godot demo](https://github.com/godotengine/godot-demo-projects/tree/64e8cd6dd1495acf1dfa1461d632b9b18abeab0e/2d/dodge_the_creeps) | 2.496 s · 1,711,970 B | **0.081 s** · 1,776,426 B | 0.151 s · **1,710,943 B** |

On the Godot project, `--fast` cut pack time by a factor of 30.8 versus
0.3.0 at a 3.8% size cost. tar + Zstd was faster still at 0.033 s with
a 1,817,822-byte archive. For a smaller Janus archive, `--trial` produced
1,708,920 bytes in 2.866 s.

[Full results and scripts](benchmarks/RESULTS.md) include extraction times,
ZIP, tar + Zstd, incompressible data, media, memory use and cases where
0.3.0 did better.

## Inside a Janus archive

- **Janus Notation** finds repeated text around changing numbers. A level
  containing thousands of similar spawn calls is a good candidate. The
  encoder keeps the transform when it helps the final compressed size.
- **JPIX** samples the image to choose color representation and per-channel
  predictors. It competes with lossless WebP where supported. Transparent
  pixels retain their color values.
- **Segmented storage** lets adjacent small files compress together. Janus
  chooses Brotli, LZMA or stored bytes per segment. CRC32 detects damage.
  The format provides no encryption or authentication.

The container stays at v3. Compatibility checks cover single files with
0.2 and 0.3, and directory bundles with 0.3 in both directions. The input
stream, including the directory manifest, is limited to 8 GiB. See the
[format and limits](docs/CLI.md#format-and-limits) before packing large projects.

## Build from source

Install stable [Rust](https://rustup.rs/) and a native C toolchain. On
Windows use the MSVC build tools. On macOS use Xcode Command Line Tools.

```sh
cargo build --release --locked
cargo test --locked
```

The CLI and shared library are in `target/release`. Python 3.10+ is needed
for the demo, benchmarks and packaging scripts. Each packaging command
writes one ZIP under `build/`.

| Host | Package command |
|---|---|
| Windows x64 | `build.bat` |
| Linux x86-64 with glibc | `sh build.sh` |
| macOS | `rustup target add x86_64-apple-darwin aarch64-apple-darwin` then `sh build.sh` |

The universal Mac build uses an ad hoc signature and has no Apple notarization.
If macOS blocks a downloaded binary, you can build it locally.
FFmpeg and ffprobe are external tools for [optional conversions](docs/CLI.md#media-tools).
Plain archives, lossless packing, extraction and verification run without them.

## Use it in a tool

The Rust crate exports `pack_directory`, `verify_archive`, `verify_against`,
`unpack_directory` and the single-file API. Run `cargo doc --no-deps` for
the API reference. The [C example](examples/roundtrip.c) uses the four-function
C interface. See [linking instructions](docs/CLI.md#c-library).

Have an archive that got bigger or a project that restores differently?
[Share a small reproduction](CONTRIBUTING.md) or an aggregate plan. Please
keep private project files out of public reports.

[MIT license](LICENSE)
