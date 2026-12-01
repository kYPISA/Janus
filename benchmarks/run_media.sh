#!/usr/bin/env bash
set -euo pipefail
JANUS=${JANUS:-./build/janus}
BASELINE=${BASELINE:?path to Janus 0.2 binary}
VIDEO=${VIDEO:?path to 123.mp4}
WORK=${WORK:-benchmarks/media}
mkdir -p "$WORK" && cd "$WORK"
ffmpeg -v fatal -y -f lavfi -i "mandelbrot=size=1024x768" -frames:v 1 fractal.png
ffmpeg -v fatal -y -f lavfi -i "cellauto=size=1024x1024:rule=110" -frames:v 1 -pix_fmt gray cellauto_gray.png
ffmpeg -v fatal -y -f lavfi -i "testsrc2=size=1280x720" -frames:v 1 ui_testsrc.png
ffmpeg -v fatal -y -f lavfi -i "testsrc2=size=1920x1080" -frames:v 1 -pix_fmt rgb24 screenshot.bmp
ffmpeg -v fatal -y -ss 5 -i "$VIDEO" -frames:v 1 frame_123.png
ffmpeg -v fatal -y -i "$VIDEO" -vn -c:a pcm_s16le audio_123.wav
ffmpeg -v fatal -y -f lavfi -i "anoisesrc=d=5:c=pink:a=0.3" -ac 2 -ar 48000 -sample_fmt s16 pink_noise.wav
ffmpeg -v fatal -y -f lavfi -i "sine=frequency=440:duration=8" -ac 2 -ar 44100 -sample_fmt s16 sine.wav
echo "file,original,v0.2_bytes,rust_bytes,media_lossless"
for f in *.png *.bmp *.wav; do
  "$BASELINE" -c "$f" b.jan >/dev/null; "$JANUS" -c "$f" r.jan --quiet >/dev/null
  rm -rf d && mkdir d && cp "$f" d/ && "$JANUS" pack d -o m.jan --media lossless -q >/dev/null
  echo "$f,$(stat -c%s "$f"),$(stat -c%s b.jan),$(stat -c%s r.jan),$(stat -c%s m.jan)"
  rm -rf d b.jan r.jan m.jan
done
"$JANUS" media video "$VIDEO" -o h265.mp4 --codec h265 --crf 23 --measure
"$JANUS" media video "$VIDEO" -o av1.mp4 --codec av1 --crf 38 --reencode-audio --audio-kbps 96 --measure
