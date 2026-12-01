# Media benchmarks (Janus 0.3.0)

Machine: 2 vCPU sandbox, Linux x86-64, release build, ffmpeg 7.1. Sizes in bytes.

## Lossless: byte level (0.2) vs pixel / sample level (0.3 `pack --media lossless`)

`v0.2` = original Janus 0.2.0 Linux release `-c`; `0.3 bytes` = Rust `-c` (same algorithm);
`0.3 media` = `janus pack --media lossless` (one-file folder, includes ~40 B manifest).
Pixels / samples were verified identical after `unpack`; WAV files are restored byte for byte.

| File | Content | Original | v0.2 | 0.3 bytes | 0.3 media | Codec | vs v0.2 | Time, s |
|---|---|---:|---:|---:|---:|---|---:|---:|
| cellauto_gray.png | 1024² gray, cellular automaton | 71,046 | 70,889 | 70,908 | **39,053** | jpix | 44.9% smaller | 4.4 |
| fractal.png | 1024×768 RGB Mandelbrot | 496,541 | 492,119 | 492,257 | **298,106** | webp-lossless | 39.4% smaller | 9.3 |
| frame_123.png | 1080² RGB, real frame from 123.mp4 | 732,572 | 724,884 | 724,861 | **247,432** | webp-lossless | 65.9% smaller | 7.7 |
| ui_testsrc.png | 1280×720 RGB test pattern | 106,840 | 95,076 | 95,125 | **55,713** | webp-lossless | 41.4% smaller | 1.3 |
| screenshot.bmp | 1920×1080 RGB BMP (24-bit) | 6,220,854 | 169,803 | 169,728 | **123,877** | webp-lossless | 27.0% smaller | 2.6 |
| audio_123.wav | PCM 16-bit 48 kHz stereo, audio track of 123.mp4 | 3,432,526 | 3,174,335 | 3,194,554 | **2,526,529** | flac | 20.4% smaller | 0.2 |
| pink_noise.wav | PCM 16-bit 48 kHz stereo pink noise | 960,078 | 386,919 | 387,335 | **356,064** | flac | 8.0% smaller | 0.0 |
| sine.wav | PCM 16-bit 44.1 kHz stereo 440 Hz tone | 1,411,278 | 6,877 | 6,877 | **6,831** | bytes (guard) | 0.7% smaller | 0.2 |

`sine.wav`: a pure synthetic tone compresses better as bytes (LZ finds the period) than as FLAC;
the pack step compares every pixel/sample encoding with a fast Brotli pass of the original and keeps
the original bytes when they win, so the media path is not worse than plain packing.

## Video: 123.mp4 (H.264 1080×1080, 18.2 s, 1074 decoded frames, AAC)

Quality is measured frame by frame against the decoded original (ffmpeg `psnr` / `ssim`, frames aligned by index).

| Method | Size | Smaller by | PSNR, dB | SSIM | Time, s |
|---|---:|---:|---:|---:|---:|
| Original | 54,350,069 | — | — | — | — |
| Janus 0.2 byte level `-c` | 52,630,936 | 3.2% | ∞ (lossless) | 1 | 5.4 |
| Janus 0.3 `pack --media lossless` (video kept, segments stored) | 52,630,885 | 3.2% | ∞ | 1 | 2.1 |
| Janus 0.3 `media video --codec h265 --crf 23` (balanced) | 15,490,747 | 71.5% | 41.89 | 0.9866 | 103 |
| Janus 0.3 `media video --codec av1 --crf 38` + Opus 96k (small) | 12,374,948 | 77.2% | 41.48 | 0.9840 | 43 |

PSNR above ~40 dB and SSIM above ~0.98 are generally considered visually transparent.
Byte-level compression cannot shrink an H.264 stream meaningfully; pixel-level re-encoding does.

## Mixed folder (`janus media batch --profile balanced`)

7 files (2 PNG, 1 JPEG, 2 WAV, 1 H.264 MP4 4 s 720p, 1 TXT): 6.06 MB → 2.54 MB (58.1 % smaller) in 7.2 s.
Video ran on its own lane while images and audio were encoded in parallel.

Reproduce: `benchmarks/run_media.sh` (needs ffmpeg, the 0.2 release binary and `123.mp4`).
