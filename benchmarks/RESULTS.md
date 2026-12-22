# Janus 0.4.0 benchmarks

For quick iteration on a game project, try `--fast` first. For the smallest
byte-exact Godot archive in this run, `--trial` saved 2,023 bytes relative
to 7z, at about 19 times the pack time. tar + Zstd packed every test folder
faster than Janus. The best trade-off depends on the files.

[Godot](#godot-project) · [Generated inputs](#generated-inputs) · [Media](#media-archives) · [Listing](#listing-and-verification) · [Video](#video) · [Reproduce](#reproduce)

## Method

One Windows 11 PC with a Ryzen 7 5700X, 32 GB RAM, 16 logical CPUs,
Rust 1.98.1 release builds and Python 3.14.6. Times are medians of five
complete CLI runs after one warm-up, including startup and disk I/O.
Verification and cleanup are outside the timer. Filesystem caches were
not flushed. The inputs are small enough that startup matters.

- Janus and 7-Zip were asked for two threads. Media encoders can have
  their own workers. The 0.3 media scheduler did not apply this limit
  to every stage.
- 7-Zip 24.09 used Deflate for ZIP and LZMA2 for 7z, both at `-mx=7`.
  bsdtar 3.8.9 used `--zstd` with its own defaults.
- The byte-exact suite rotated the order of the tools. All 210 extractions,
  including warm-ups, matched the original paths, empty directories and
  SHA-256 of every file. Permissions and timestamps were outside the check.
- The raw JSON includes timings for individual runs. The memory figures
  are process peaks and exclude child processes such as FFmpeg.

## Godot project

[Dodge the Creeps](https://github.com/godotengine/godot-demo-projects/tree/64e8cd6dd1495acf1dfa1461d632b9b18abeab0e/2d/dodge_the_creeps)
from the Godot demo projects repository, exported before opening in the editor.
This is the only external project in the suite. [Raw results](results/godot.json)

48 files, 2,170,287 input bytes.

| Method | Bytes | Pack (s) | Unpack (s) |
|---|---:|---:|---:|
| Janus 0.3.0 | 1,711,970 | 2.4961 | 0.1178 |
| Janus 0.4.0 | 1,711,970 | 2.4473 | 0.0535 |
| 0.4.0 `--fast` | 1,776,426 | 0.0810 | 0.0485 |
| 0.4.0 `--trial` | 1,708,920 | 2.8656 | 0.1059 |
| ZIP Deflate | 1,806,131 | 0.1311 | 0.0701 |
| 7z LZMA2 | 1,710,943 | 0.1509 | 0.0699 |
| tar + Zstd | 1,817,822 | 0.0328 | 0.0538 |

`--fast` took 0.0810 s instead of 2.4961 s for Janus 0.3.0.
The archive grew by 64,456 bytes (3.8%). The default settings in both
versions gave the same size, with a shorter restore time in 0.4.0.

## Generated inputs

[Generator](corpus.py) · [Raw results](results/archives.json)

### Scripts

Repeated Lua calls and JSON objects with changing numbers across 24 levels.
This layout suits the numeric templates in Janus Notation. Handwritten source
code may behave very differently.

48 files, 1,167,686 input bytes.

| Method | Bytes | Pack (s) | Unpack (s) |
|---|---:|---:|---:|
| Janus 0.3.0 | 33,450 | 2.4454 | 0.3246 |
| Janus 0.4.0 | 33,450 | 2.3915 | 0.0631 |
| 0.4.0 `--fast` | 28,162 | 0.1091 | 0.0644 |
| 0.4.0 `--trial` | 27,322 | 3.6440 | 0.0661 |
| ZIP Deflate | 133,660 | 0.1616 | 0.0808 |
| 7z LZMA2 | 32,683 | 0.1426 | 0.0786 |
| tar + Zstd | 63,795 | 0.0392 | 0.0683 |

### Mixed folder

Lua, JSON, PNG overlays, binary blocks, a PCM loop, UTF-8 text and an empty directory.

26 files, 1,894,446 input bytes.

| Method | Bytes | Pack (s) | Unpack (s) |
|---|---:|---:|---:|
| Janus 0.3.0 | 1,311,385 | 3.0172 | 0.2027 |
| Janus 0.4.0 | 1,311,385 | 3.0921 | 0.0562 |
| 0.4.0 `--fast` | 1,356,343 | 0.0716 | 0.0494 |
| 0.4.0 `--trial` | 1,301,381 | 3.8684 | 0.1054 |
| ZIP Deflate | 1,378,190 | 0.1077 | 0.0616 |
| 7z LZMA2 | 1,310,261 | 0.1363 | 0.0769 |
| tar + Zstd | 1,371,290 | 0.0348 | 0.0518 |

### Pseudorandom data

One 1 MiB block. The smallest result still adds a header.

1 file, 1,048,576 input bytes.

| Method | Bytes | Pack (s) | Unpack (s) |
|---|---:|---:|---:|
| Janus 0.3.0 | 1,048,639 | 0.1757 | 0.0351 |
| Janus 0.4.0 | 1,048,639 | 0.1661 | 0.0237 |
| 0.4.0 `--fast` | 1,048,639 | 0.0335 | 0.0239 |
| 0.4.0 `--trial` | 1,048,639 | 0.5344 | 0.0240 |
| ZIP Deflate | 1,048,728 | 0.0714 | 0.0243 |
| 7z LZMA2 | 1,048,765 | 0.0686 | 0.0243 |
| tar + Zstd | 1,049,649 | 0.0243 | 0.0276 |

### Repeated binary blocks

Four copies of the same 256 KiB block under different names. Formats that
share compression history across files have an advantage here.

4 files, 1,048,576 input bytes.

| Method | Bytes | Pack (s) | Unpack (s) |
|---|---:|---:|---:|
| Janus 0.3.0 | 265,966 | 0.2076 | 0.0584 |
| Janus 0.4.0 | 265,966 | 0.1531 | 0.0348 |
| 0.4.0 `--fast` | 262,248 | 0.0322 | 0.0257 |
| 0.4.0 `--trial` | 262,242 | 0.3642 | 0.0261 |
| ZIP Deflate | 1,049,126 | 0.0520 | 0.0261 |
| 7z LZMA2 | 262,796 | 0.0463 | 0.0262 |
| tar + Zstd | 263,354 | 0.0241 | 0.0303 |

## Media archives

These tests use `pack --media lossless`, except for the plain reference.
The contract changes for eligible images. File names and decoded pixels
must survive, while PNG bytes and metadata can change. Every run used
`verify --against` and an independent restore check. FFmpeg 8.1.2 decoded
the restored images and the WAV comparison included its header and trailer.
The media modes ran in the listed order.

### Generated textures and PCM

Six PNGs with unfiltered scanlines and one WAV. These generated textures
are particularly favorable to pixel prediction. [Raw results](results/media.json)

7 files, 1,053,465 input bytes.

| Method | Bytes | Pack (s) | Unpack (s) |
|---|---:|---:|---:|
| 0.3.0 lossless | 510,809 | 2.9849 | 0.2192 |
| 0.4.0 plain | 932,129 | 0.1802 | 0.0642 |
| 0.4.0 lossless | 326,153 | 0.6150 | 0.1799 |
| 0.4.0 lossless `--fast` | 329,943 | 0.0921 | 0.1687 |
| 0.4.0 lossless `--trial` | 321,512 | 4.9978 | 0.1682 |

Default lossless was 36.1% smaller than in 0.3.0 and took 0.6150 s
instead of 2.9849 s. `--trial` saved a further 4,641 bytes at a cost of
about 4.4 seconds.

### Same Godot folder

11 images used lossless WebP, one WAV used FLAC and 36 files kept their
original bytes in the 0.4.0 lossless run. [Raw results](results/media-godot.json)

48 files, 2,170,287 input bytes.

| Method | Bytes | Pack (s) | Unpack (s) |
|---|---:|---:|---:|
| 0.3.0 lossless | 1,618,323 | 3.0969 | 0.1441 |
| 0.4.0 plain | 1,711,970 | 2.4518 | 0.0523 |
| 0.4.0 lossless | 1,618,876 | 3.3798 | 0.0762 |
| 0.4.0 lossless `--fast` | 1,643,372 | 0.1262 | 0.0739 |
| 0.4.0 lossless `--trial` | 1,618,408 | 4.6654 | 0.0771 |

Here the default lossless pack was slower than 0.3.0 and 553 bytes larger.
Even `--trial` finished 85 bytes above the older version. The fast setting
traded 25,049 bytes relative to 0.3.0 for a shorter pack time.

## Listing and verification

One 128 MiB file made by repeating a 1 MiB block. The same 17-segment
archive was used for every read. [Raw results](results/navigation.json)

| Operation | Median (ms) | Peak working set (MiB) |
|---|---:|---:|
| 0.3.0 list | 96.99 | 48.9 |
| 0.4.0 list | 22.00 | 27.2 |
| 0.4.0 verify | 86.03 | 43.8 |

`list` stops after decoding the manifest. A damaged final segment still
allowed listing. `verify` read the full archive and rejected the damage.

## Video

A generated 480×270 H.264 + AAC clip, 48 frames at 24 fps, 261,567 bytes.
The script alternates Janus with equivalent FFmpeg 8.1.2 commands, checks
stream types, duration, resolution and frame count, and compares encoded
stream hashes. [Raw results](results/video.json)

| Target | Bytes | Janus (s) | FFmpeg (s) | PSNR (dB) | SSIM |
|---|---:|---:|---:|---:|---:|
| H.265 CRF 23, AAC copied | 163,186 | 0.4043 | 0.3159 | 44.44 | 0.994887 |
| AV1 CRF 38, Opus 96k | 120,027 | 0.3522 | 0.2749 | 40.20 | 0.987520 |

Janus invokes FFmpeg. All ten timed pairs had identical encoded video and
audio hashes. Probing and staging add overhead, especially on a two-second
clip. Both presets are lossy. Quality metrics describe this input only.

## Reproduce

Use Python 3.10+ in an extracted package or run `cargo build --release --locked`
in the source tree. Pass `--janus PATH` if the binary is elsewhere. The
baseline, 7-Zip and tar are optional. Replace `janus-03` with the path to
the 0.3.0 CLI. The media checks require FFmpeg, and video also requires
ffprobe and the encoders listed in [run_video.py](run_video.py).

```sh
python3 -B benchmarks/run_archives.py --baseline janus-03 --seven-zip 7z --tar tar --json archives.json
python3 -B benchmarks/run_media.py --baseline janus-03 --trial --json media.json
python3 -B benchmarks/run_navigation.py --baseline janus-03 --json navigation.json
python3 -B benchmarks/run_video.py --json video.json
```

For the real project, start with a local clone of
[godot-demo-projects](https://github.com/godotengine/godot-demo-projects)
and an empty destination. Git export avoids changing line endings at checkout.

```sh
git -C godot-demo-projects archive --format=tar --output=../godot.tar 64e8cd6dd1495acf1dfa1461d632b9b18abeab0e 2d/dodge_the_creeps
mkdir sample
tar -xf godot.tar -C sample
python3 -B benchmarks/run_archives.py --baseline janus-03 --seven-zip 7z --tar tar --folder sample/2d/dodge_the_creeps --json godot.json
python3 -B benchmarks/run_media.py --baseline janus-03 --folder sample/2d/dodge_the_creeps --trial --json media-godot.json
```

For a personal project, use `--folder PATH` with either folder benchmark.
Keep the JSON outside that folder. The report omits its paths and filenames
but includes computer details, counts and sizes.
