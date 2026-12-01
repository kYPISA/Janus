# Janus Engine (Rust)

Adaptive compressor: Brotli / LZMA backends, RLE / Delta / Janus Notation prefilters,
`.jan` container v3. Rust rewrite of Janus 0.2, archive-compatible with it in both
directions. Can also pack a whole folder into one file and restore it.

**New in 0.3: media is compressed at the pixel / sample level, not as bytes.**
Images are coded from their pixels (own JPIX predictor codec or WebP lossless,
whichever is smaller), PCM audio from its samples (FLAC), video and lossy formats are
re-encoded with modern codecs (H.265, AV1, AVIF, Opus) and checked with PSNR / SSIM.
On real content this is 20–66 % smaller than 0.2 losslessly, and 71–77 % smaller for
video at PSNR ≈ 41.5 dB (see [`benchmarks/MEDIA.md`](benchmarks/MEDIA.md)).

## Build

Requires Rust (https://rustup.rs).

| OS | Command | Result |
|----|---------|--------|
| Windows | `build.bat` | `build\janus.exe`, `build\janus.dll`, `build\janus.lib`, `build\janus_lib.h` |
| Linux / macOS | `./build.sh` | `build/janus`, `build/libjanus.so` (`.dylib`), `build/janus_lib.h` |

Both scripts run `cargo build --release`, create `build/` and copy the fresh binaries there.

## Usage

```
janus -c <file_or_folder> [output] [--log log.json] [--threads N] [--trial] [--quiet]
janus -d <archive> [output]        [--log log.json] [--threads N] [--quiet]

janus pack   <folder> [-o out.jan] [--threads N] [--trial] [--log log.json]
janus unpack <archive> [-o folder]
janus list   <archive> [--json]
janus inspect <archive> [--json]

janus pack <folder> --media lossless|balanced|small     (media-aware folder archive)

janus media probe <file> [--json]
janus media image <in> -o <out> [--target webp-lossless|webp|jpeg|avif|jxl|png] [--quality 0-100] [--compare]
janus media audio <in> -o <out> [--codec flac|opus|aac|mp3] [--kbps N]
janus media video <in> -o <out> [--codec h264|h265|av1|vp9] [--crf N] [--speed fast|medium|slow]
                                 [--max-height N] [--reencode-audio] [--measure]
janus media batch <in-folder> <out-folder> [--profile lossless|balanced|small] [--report r.json] [--bundle]

janus --raw-brotli [-d] <in> <out>     (debug / benchmark, as in 0.2)
janus --raw-lzma   [-d] <in> <out>
```

* Default output: `<input>.jan` for compression, `<input>.unjan` for `-d`;
  `unpack` defaults to the archive name without `.jan`.
* `-d` detects the archive kind: a single-file archive becomes a file,
  a folder bundle becomes a folder.
* Exit code 0 on success, 1 on any error. Output is written atomically: on failure
  the old destination is untouched and no temporary files remain.

## Folder bundles

`janus pack photos` → `photos.jan`; `janus unpack photos.jan -o photos_restored`.

* Stream layout: `JDIR` manifest (kind, `/`-separated relative path, size, permissions, mtime)
  followed by file contents in manifest order; the stream is compressed by the normal
  segment pipeline (parallel, CRC per segment), so many small files compress together.
* Restored: files, empty folders, permissions (Unix), modification times.
* Skipped with a warning: symlinks and special files.
* Safety on unpack: paths with `..`, absolute paths, drive letters and backslashes are rejected;
  the tree is built in a hidden staging folder next to the destination and renamed into place
  only after every byte was verified; the destination must not exist or be empty.
* Limits: up to 65535 segments × 16 MiB per archive (same as the container format), 8 GiB total.

## Media: pixel- and sample-level compression

Byte-level compressors cannot shrink a PNG, a WAV or an MP4 much: the redundancy is in
the pixels and samples, hidden behind the file format's own entropy coding. Janus 0.3
decodes media and compresses the signal itself.

| Media | Lossless (`--media lossless`, exact) | `balanced` | `small` |
|---|---|---|---|
| PNG / BMP / TIFF / TGA / PNM / QOI | pixels → JPIX or WebP lossless (smaller wins) | same | AVIF q55 (WebP q80 with alpha) |
| JPEG | kept | AVIF q75 | AVIF q55 |
| WAV (8/16/24-bit PCM) | samples → FLAC, restored **byte for byte** | FLAC | Opus 96k |
| MP3 / AAC / Ogg / FLAC | kept | kept | Opus 96k |
| Video | kept (segments stored, no wasted CPU) | H.265 CRF 23 | AV1 CRF 38 + Opus 96k |

* **JPIX** (`src/media/pixel.rs`): planar split, reversible green subtraction, per-plane best
  predictor (zero / left / up / average / MED / Paeth), zig-zag residuals, then LZMA or
  Brotli; 8 and 16 bits per sample, CRC32 of the pixels. It wins on grayscale and
  synthetic images, WebP lossless usually wins on photos; Janus tries both per image.
* **Exactness.** `pack --media lossless` + `unpack` gives back every file under its original
  name and format. WAV files are byte-identical (header and trailer are stored, CRC-checked).
  Raster images have identical pixels, but the file is re-encoded, so bytes and metadata
  chunks (ICC, EXIF, text) differ. JPEG, GIF, animated PNG and lossy audio are never touched.
* **Guard.** Each pixel/sample encoding is compared with a fast byte-level pass of the
  original and dropped if it is not smaller; segments that look already compressed
  (entropy > 7.97 bit/byte) are stored instead of spending minutes in LZMA.
* **Lossy profiles** (`balanced`, `small`, `media batch`) produce new files (`.webp`,
  `.avif`, `.flac`, `.opus`, `.mp4`); a result is kept only if it is at least 5 % smaller,
  otherwise the original is copied. Video uses `-fps_mode passthrough`, so every source
  frame is kept; `--measure` reports PSNR / SSIM against the source, aligned frame by frame.
* **Scheduling** (`media batch`): videos run one by one on their own lane (each ffmpeg encode
  is multi-threaded), images and audio are encoded in parallel on the remaining cores.
  Outputs are written atomically; on an error the original is copied and the error is
  recorded in the JSON report.
* **Native vs ffmpeg.** JPIX, WebP, PNG, JPEG, FLAC encode/decode and image PSNR/SSIM are
  native Rust. Video, Opus/AAC/MP3, AVIF and JPEG XL use an `ffmpeg` / `ffprobe` executable
  from `PATH` (or `JANUS_FFMPEG` / `JANUS_FFPROBE`); without it lossless mode still works.

## How the codec is chosen (same as 0.2)

1. Input is split into ~8 MiB segments (safetensors / GGUF headers get their own segment).
2. Prefilter on a 256 KiB sample: RLE if it shrinks the sample below 85 %,
   Delta if it lowers entropy by ≥ 0.25 bit/byte.
3. Codec: by extension (`txt json lua xml html css js md yaml yml` → Brotli,
   `bin safetensors gguf pth pt ckpt` → LZMA), otherwise entropy of the first 4 KiB
   (> 7.5 bit/byte → LZMA, else Brotli). With `--trial` both are tried.
4. Janus Notation is tried on unfiltered segments ≥ 64 bytes and kept only if smaller.
5. If nothing shrinks the segment it is stored.

Folder bundles have no single extension, so the entropy rule (or `--trial`) decides.

## Debug output

* Progress line: `Compressing 42.0% | 10.00 MB / 23.80 MB | 1.20 MB/s | ETA 11.5s`.
* `--log file.json`: timestamp, mode, sizes, ratio, time, peak memory and, for compression,
  per-segment algorithm / prefilter / notation sizes / CRC (same keys as 0.2).
* `janus inspect --json`: full segment table of any archive.

## Library

* Rust: `janus::compress_file`, `decompress_file`, `pack_directory`, `unpack_directory`,
  `list_bundle`, `inspect_archive`, `compress_bytes`, `decompress_bytes`,
  with `CompressOptions` and a `ProgressObserver` trait (progress, per-segment info, cancellation).
* Media (Rust): `janus::media::pack::pack_media_directory`, `media::batch::process_directory`,
  `media::image` (`encode_lossless_file_bytes`, `restore_lossless`, `encode_image`),
  `media::pixel` (JPIX), `media::audio` (`wav_to_exact_flac`, `transcode_audio`),
  `media::video::transcode_video`, `media::quality::{psnr, ssim}`.
* C: `include/janus_lib.h` — same four functions as Janus 0.2.

## Tests

`cargo test` runs 75 unit tests (archive, JPIX, WebP, FLAC/WAV exactness, profiles,
media pack round trip), CLI tests and the original Janus 0.2 Python integration suite
(`tests/python/test_integration.py`) against the Rust binary and library.

## License

MIT (see `LICENSE`).
