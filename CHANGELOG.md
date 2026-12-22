# Changelog

## 0.4.0

### Archive and restore

- Added `plan` to preview file handling before packing. Use `--summary --json`
  for a report without paths or individual file names.
- Added `verify` to check every segment and embedded media entry without
  extracting to disk. `--against` compares a file or a directory with its
  source, including empty directories and decoded raster values.
- Added `--fast` for short iteration cycles and extended `--trial` to compare
  more filters and backends. Janus Notation can now find templates around
  changing numbers without a new archive format.
- `list` stops after the manifest. Unpacking streams decoded data and
  restores timestamps with fewer file opens.
- Directory and media operations now check for output collisions, including
  hard links, report aliases and converted files with the same destination.
  Failures while copying an original file are surfaced to the caller.
- The legacy `-c` and `-d` commands accept `-q` as a short form of `--quiet`.

### Images, audio and video

- JPIX samples pixels across the image to choose predictors and a reversible
  color transform. The encoder can keep direct channels when they work better
  than subtracting green. Extra trials are available with `--trial`.
- PCM to FLAC conversion preserves the last partial block without adding
  samples. Verification checks reconstructed WAV bytes.
- Automatic conversions keep more complex sources intact, including animated
  images and videos with multiple audio tracks. Warnings cover skipped files,
  fallback copies, changes to metadata and potentially lossy outputs.
- Media outputs are staged before replacement. Video measurement now scales
  the reference to the requested output resolution.
- Media packs respect the requested worker count and report their decisions.
  The C ABI still exports four functions. The Rust API adds `verify_archive`,
  `verify_against` and `media::plan::plan_directory`.

### Distribution and compatibility

- Platform ZIPs include a CLI, shared library, C header, working example,
  offline demo, notices and [reproducible benchmarks](benchmarks/RESULTS.md).
- The archive format remains v3. The [compatibility suite](tests/python/check_compatibility.py)
  covers single files with 0.2 and 0.3 and directory bundles with 0.3.
- JSON compression logs use `brotli` for the algorithm. Read `brotli_quality`
  for the level when it is available. The archive itself does not store a
  Brotli quality level. Consumers of the old `brotli-l11` label should update.
- [Quick start](docs/QUICKSTART.md) and [CLI guide](docs/CLI.md).

## 0.3.0

### Media update

- Pixel-level image compression: new JPIX lossless codec (per-plane predictors, reversible
  colour transform, LZMA/Brotli residual coding, 8/16-bit) competing with WebP lossless.
- Sample-level audio: PCM WAV → FLAC (native Rust), restored byte for byte inside archives.
- `janus pack --media lossless|balanced|small`: media-aware folder archives
  (manifest v2 with encoded entries; v1 bundles still read).
- `janus media probe|image|audio|video|batch`: transcoding with H.265 / AV1 / VP9 / H.264,
  AVIF / WebP / JPEG XL / JPEG, Opus / AAC / MP3 / FLAC, PSNR / SSIM measurement,
  mixed-folder batch with a video lane and a parallel image/audio lane, JSON reports.
- `CompressOptions::store_incompressible`: store already-compressed segments (used by media packing).
- Benchmarks: `benchmarks/MEDIA.md` (123.mp4: −71.5 % H.265 / −77.2 % AV1 at ≈ 41.5–41.9 dB PSNR;
  images −27…−66 % and audio −8…−20 % vs Janus 0.2, lossless).

### Rust rewrite (archive core)

- Full rewrite of Janus Engine 0.2 (C++) in Rust; same `.jan` v3 container,
  readable by and from Janus 0.2 in both directions (verified against the v0.2.0 Linux release).
- Same compression logic: 8 MiB segments, RLE/Delta/Notation prefilters,
  Brotli q11 / LZMA level 9, extension + entropy heuristic, Store fallback.
- New: directory bundles (container mode `0x03`): `janus pack`, `janus unpack`,
  `janus list`, and `janus -c <dir>` / `janus -d <bundle>`.
- New: `--trial` (try Brotli and LZMA per segment, keep the smaller — what the 0.2 README promised).
- New: `janus inspect [--json]` for container headers and segment tables.
- Fixes vs 0.2: notation integer `2` was encoded as an opcode decoded as `-1`;
  unbounded repetition recursion in the decoder (now depth 64); peak memory on Linux
  is now reported (VmHWM); parallel decompression.
- C ABI unchanged (`janus_compress_file`, `janus_decompress_file`, `janus_last_error`,
  `janus_version_string`); both calls now accept directories / bundles.
