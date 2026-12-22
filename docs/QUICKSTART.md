# Your first Janus archive

Janus runs in a terminal. The 0.4.0 ZIP contains the command-line program,
a shared library for developers and an optional offline demo.

[Project overview](../README.md) · [CLI reference](CLI.md) · [Benchmarks](../benchmarks/RESULTS.md)

## 1. Open a terminal

Extract the entire ZIP into a new folder. Open a terminal in that folder
and check the version.

| System | Command |
|---|---|
| Windows x64, PowerShell | `.\janus.exe --version` |
| Linux x86-64 with glibc | `./janus --version` |
| macOS 11 or later, Intel or Apple silicon | `./janus --version` |

The expected output is `janus 0.4.0`. If a ZIP extractor dropped the executable
bit on Linux or macOS, run `chmod +x ./janus`. The Mac binaries have an ad hoc
signature and no Apple notarization. If macOS blocks them, you can
[build from source](../README.md#build-from-source).

## 2. Try a temporary project

With Python 3.10 or later, run `python -B benchmarks/demo.py` on Windows
or `python3 -B benchmarks/demo.py` on Linux and macOS.

The script creates 26 files, packs them twice and removes the temporary
project after checking both archives. It needs no downloads or FFmpeg.
The ordinary archive preserves all 26 files byte for byte. The second
archive uses image compression and compares six textures by pixel value.

## 3. Pack and restore your own folder

The examples assume a folder named `assets` next to the executable.
Use a new archive name and an empty or absent restore folder. Quote
any path containing spaces.

### Windows PowerShell

```powershell
.\janus.exe pack assets -o backup.jan --fast
.\janus.exe verify backup.jan --against assets
.\janus.exe unpack backup.jan -o restored
```

### Linux and macOS

```sh
./janus pack assets -o backup.jan --fast
./janus verify backup.jan --against assets
./janus unpack backup.jan -o restored
```

Read the verification summary. Check the restored folder before removing
any originals. Janus skips symbolic links and special files and warns
about them. A successful verification does not cover skipped entries.

## 4. Choose what to preserve

- **Regular file bytes.** Use plain `pack` for backups. Add `--fast` to
  spend less time packing or `--trial` to try more compression options.
- **Texture pixels.** Preview the candidates with
  `janus plan assets --media lossless`, then use
  `janus pack assets -o textures.jan --media lossless`. Image metadata
  and file hashes can change even when every pixel matches.
  Supported PCM WAV files restore byte for byte.
- **Smaller distribution copies.** The `balanced` and `small` media
  profiles can change quality, file names and extensions. Check any
  paths in scenes, manifests and scripts before distributing the result.

Use the same executable prefix as in step 1 when running these commands
from the extracted folder. For single files, logs, JSON reports and
media conversions, see the [CLI reference](CLI.md).
