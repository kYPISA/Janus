# Changelog

## 0.3.0 — media update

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

## 0.3.0 — Rust rewrite (archive core)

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
