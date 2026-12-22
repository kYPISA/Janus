# Janus 0.4.0 command guide

[Quick start](../README.md) · [Archive options](#archive-options) · [Media tools](#media-tools) · [C library](#c-library) · [Format and limits](#format-and-limits)

Commands below assume `janus` is on the executable search path. To run it
from the current directory, use `.\janus.exe` in PowerShell or `./janus`
on Linux and macOS. Quote file names that contain spaces.

## Archive options

```text
janus -c INPUT [ARCHIVE] [--threads N] [--fast|--trial] [--log FILE] [-q]
janus -d ARCHIVE [OUTPUT] [--threads N] [--log FILE] [-q]

janus plan DIRECTORY [--media PROFILE] [--summary] [--json]
janus pack DIRECTORY [-o ARCHIVE] [--threads N] [--fast|--trial] [--media PROFILE] [--log FILE] [-q]
janus unpack ARCHIVE [-o DIRECTORY] [--threads N] [-q]
janus list ARCHIVE [--json]
janus inspect ARCHIVE [--json]
janus verify ARCHIVE [--against SOURCE] [--threads N] [--json] [-q]
```

- `-c` accepts a file or a directory. `-d` chooses between restoring a file
  and restoring a directory from the archive header. The default names
  append `.jan` and `.unjan`, respectively.
- `pack` and `unpack` operate on directories. `pack .` uses a sibling named
  after the current folder. `unpack` removes a trailing `.jan` by default.
  Supply `-o` if that name already exists.
- Write the archive and reports outside the source tree. Choose new file
  names. A successful operation can replace an existing output file.
  A directory restore requires an absent or empty destination.
- `--threads N` accepts 1–16. Plain archive operations default to one or two
  workers. Media processing can use more available cores when unspecified.
  External codecs can start their own threads.
- `-q` or `--quiet` suppresses progress and routine output. Check stderr for
  warnings about skipped inputs, media changes and conversion failures.
  The CLI returns 0 on success and 1 on error. A successful run can still
  contain files copied after a conversion failed.
- `--log FILE` writes JSON with sizes, timing and memory information.
  Compression logs include segment choices, filters, CRCs, Brotli quality
  when known and the Notation strategy when used. If a final report write
  fails, a completed archive can still exist.

### Choose the compression effort

| Option | What the encoder tries |
|---|---|
| Default | Estimate a filter and select a backend using the file hint and sampled bytes. Compare against storing the segment |
| `--fast` | Brotli quality 5, plus a bounded extra trial on compact numeric templates |
| `--trial` | Compare additional transforms, Brotli settings and LZMA. Spend more time searching for a small payload |

`--fast` and `--trial` are mutually exclusive. Neither enables media
conversion. A mode can win on one folder and lose on another. Measure
with [the same folder](../benchmarks/RESULTS.md#reproduce) to choose.

### Preview a folder

```sh
janus plan assets --media lossless
janus plan assets --media small --summary --json
```

The preview reads the tree and inspects candidate formats. It does not
write an archive or run an encode. It groups inputs by what should survive
the process (bytes, pixels, samples or a lossy conversion) and can report
missing tools. A planned conversion may fall back to a copy. The plain
stream size includes the manifest and is not an estimate of compressed size.

`--summary --json` omits paths and file names. A full plan, list, diagnostics,
reports and errors can include them. Review logs before posting an issue.

### Inspect and verify

| Command | What it checks |
|---|---|
| `inspect` | Container header and segment descriptors for either kind of archive |
| `list` | Directory manifest, including entry sizes and encodings. Stops when it has read the manifest |
| `verify` | Every segment, decoded lengths, checksums and embedded media, without writing extracted files |
| `verify --against SOURCE` | Also checks names, entry types, empty directories, regular file bytes and decoded raster values where applicable |

A valid table of contents can coexist with damage near the end. Use
`verify --json` in scripts and check the exit code. For example, after
packing a single file, run `janus verify scene.jan --against scene.json`.
Comparison does not require matching timestamps or permissions. It follows
the packing policy for skipped links and special files.

For `--media lossless`, the comparison includes color values under fully
transparent pixels. Stored files and WAV reconstructions must match byte
for byte. A pixel match makes no claim about metadata. A lossy package
normally differs from the original directory. To compare it to an exact
reference, make a converted directory with `media batch --bundle` and
compare the bundle against that directory.

## Media tools

### Pick a profile

```sh
janus pack assets -o textures.jan --media lossless --fast
janus verify textures.jan --against assets
janus media batch assets converted --profile balanced --report conversion.json --bundle
janus verify converted.jan --against converted
```

| Input | `pack --media lossless` | `balanced` | `small` |
|---|---|---|---|
| Eligible PNG, BMP, TIFF, TGA, PNM, QOI | JPIX or lossless WebP, restored in source format | Lossless WebP when suitable | AVIF q55 or WebP q80 with alpha |
| JPEG | Original | AVIF q75 | AVIF q55 |
| Supported PCM WAV | FLAC with original header and trailing data | FLAC | Opus 96k |
| Already compressed audio | Original | Original | Opus 96k when suitable |
| Video | Original | H.265 CRF 23 | AV1 CRF 38 with Opus 96k |

These are candidates. Some formats or variants are left alone. Examples
include animated images, files with protected metadata, and videos with
extra audio tracks or subtitles. Preview the actual inputs first.

`pack --media lossless` estimates the cost of compressing the original
bytes before accepting an encoded entry. The estimate is local to the file.
The resulting archive can still be larger than plain `pack`.

`balanced` and `small` convert a staging copy and archive those files.
File extensions can change. Game scenes, manifests and scripts may still
point to the old names. Check references and test the converted project.
Conversion normally needs to save at least 5% or the original is copied.

`media batch` writes ordinary converted files into a new or empty destination.
Even `--profile lossless` can change extensions and metadata here. The
default batch profile is `balanced`. Add `--keep-larger` to retain successful
conversions below the 5% threshold. Put `--report` outside both the input
and output trees. `--bundle` also packs the converted folder. If an encoder
fails, inspect warnings and the report for files copied unchanged.
An unreadable source or a failed copy is an error.

### Convert an individual file

```sh
janus media probe trailer.mp4 --json
janus media image overlay.png -o overlay.webp --target webp-lossless --compare
janus media audio sound.wav -o sound.flac --codec flac
janus media video trailer.mp4 -o preview.mp4 --codec h265 --crf 23 --max-height 720 --measure
```

- Image targets are `webp-lossless`, `webp`, `jpeg`, `avif`, `jxl` and `png`.
  `--quality` defaults to 80. `--compare` reports PSNR and SSIM. Use
  archive verification for exact channel comparisons.
- Audio codecs include `flac`, `opus`, `aac` and `mp3`. `--kbps` defaults
  to 128. Use `janus media audio sound.flac -o sound.wav` to restore PCM.
  A standalone FLAC conversion
  has a different preservation contract than WAV inside a lossless bundle.
- Video codecs are `h264`, `h265`, `av1` and `vp9`. `--speed` accepts
  `fast`, `medium` and `slow`. Default CRF is 23 for H.264/H.265 and 34
  for AV1/VP9 in the individual command. `--max-height` only scales down.
  `--measure` compares against the source at the output resolution.
  `--reencode-audio` requests Opus with `--audio-kbps` (default 128).
- The individual commands accept `--json`. Choose the output extension to
  match the requested format. Explicit conversions may produce larger
  files and discard tracks or metadata.

Plain packing and the lossless archive profile work without external
programs. For probing, video and optional codecs such as AVIF, JPEG XL and
Opus, install a suitable FFmpeg build. Janus looks for `ffmpeg` and
`ffprobe` on the search path or at `JANUS_FFMPEG` and `JANUS_FFPROBE`.
Available encoders depend on that build.

## C library

The release ZIP contains `janus_lib.h` and the shared library in its root.
In the source tree the header lives in `include/`. The four exported functions
accept NUL-terminated UTF-8 paths, where applicable. Compression and
decompression return 1 for success and 0 for failure. `janus_last_error()`
belongs to the current thread. Copy it before another archive call on
that thread. A null log path disables reporting.

Compile [roundtrip.c](../examples/roundtrip.c) in the extracted ZIP.

```sh
# Linux
cc -I. examples/roundtrip.c -L. -ljanus -Wl,-rpath,'$ORIGIN' -o roundtrip
# macOS
cc -I. examples/roundtrip.c -L. -ljanus -Wl,-rpath,@executable_path -o roundtrip
# Either system
./roundtrip LICENSE example.jan restored.txt
```

```bat
rem Windows x64 Native Tools Command Prompt
cl /nologo /I. examples\roundtrip.c janus.lib /Fe:roundtrip.exe
roundtrip.exe LICENSE example.jan restored.txt
```

## Format and limits

- `.jan` v3 stores a header, segment table and payloads. A folder stream
  begins with a `JDIR` manifest containing relative paths, types, lengths
  and metadata. The encoded-entry extension carries media information.
- The uncompressed archive stream is limited to 8 GiB including the
  manifest. A normal segment is about 8 MiB, with up to 65,535 segments
  and 16 MiB per segment. Large media can require substantial memory
  for decoded images and audio. Allow extra disk space for staging.
- Bundle paths must be representable as UTF-8. Extraction rejects unsafe
  components, absolute paths and backslashes. Check target filesystem
  restrictions such as case-insensitive names before moving between OSes.
- Modification times and Unix permissions are restored where supported.
  Ownership, ACLs, extended attributes and link identity are outside the
  archive contract. Links and special files are skipped.
- Treat files from unknown sources with care. CRC32 can detect corruption.
  There is no password protection, encryption or publisher authentication.
- Debug modes `janus --raw-brotli [-d] IN OUT` and
  `janus --raw-lzma [-d] IN OUT` bypass the Janus container and use a
  128 MiB limit. They are intended for codec experiments.
