"""Compare Janus presets with equivalent FFmpeg commands on a generated clip."""

import argparse
import json
import os
import statistics
import subprocess
import tempfile
from pathlib import Path

from measure import default_janus, executable, machine, measure, version


def make_clip(ffmpeg, path):
    subprocess.run([
        ffmpeg, "-nostdin", "-v", "error", "-f", "lavfi", "-i",
        "testsrc2=size=480x270:rate=24:duration=2", "-f", "lavfi", "-i",
        "sine=frequency=440:sample_rate=48000:duration=2", "-c:v", "libx264",
        "-preset", "fast", "-crf", "12", "-pix_fmt", "yuv420p", "-c:a", "aac", path,
    ], check=True)


def check_streams(ffmpeg, ffprobe, path, video, audio):
    probe = subprocess.check_output([
        ffprobe, "-v", "error", "-count_frames", "-show_streams", "-of", "json", path,
    ])
    first, second = json.loads(probe)["streams"]
    if (first["codec_name"], second["codec_name"]) != (video, audio):
        raise RuntimeError(f"unexpected codecs in {path.name}")
    if (first["width"], first["height"], int(first["nb_read_frames"])) != (480, 270, 48):
        raise RuntimeError(f"frame count or resolution changed in {path.name}")
    if any(abs(float(track["duration"]) - 2) > 0.05 for track in (first, second)):
        raise RuntimeError(f"unexpected duration in {path.name}")
    return subprocess.check_output([
        ffmpeg, "-v", "error", "-i", path, "-map", "0:v:0", "-map", "0:a:0",
        "-c", "copy", "-f", "streamhash", "-hash", "sha256", "-",
    ])


def benchmark(args, root):
    janus = executable(args.janus)
    ffmpeg = executable(os.getenv("JANUS_FFMPEG", "ffmpeg"))
    ffprobe = executable(os.getenv("JANUS_FFPROBE", "ffprobe"))
    source = root / "input.mp4"
    make_clip(ffmpeg, source)
    check_streams(ffmpeg, ffprobe, source, "h264", "aac")
    report = {
        "machine": machine(), "janus": version(janus), "ffmpeg": version(ffmpeg, "-version"),
        "input_bytes": source.stat().st_size, "frames": 48, "fps": 24, "warmups": 1,
        "runs": args.runs, "results": {},
    }
    presets = [
        ("balanced", "hevc", "aac", ["--codec", "h265", "--crf", "23"],
         ["libx265", "-crf", "23", "-preset", "medium", "-tag:v", "hvc1",
          "-x265-params", "log-level=error"], ["-c:a", "copy"]),
        ("small", "av1", "opus", ["--codec", "av1", "--crf", "38", "--reencode-audio",
                                  "--audio-kbps", "96"],
         ["libsvtav1", "-crf", "38", "-preset", "8"], ["-c:a", "libopus", "-b:a", "96k"]),
    ]
    for name, video, audio, settings, video_flags, audio_flags in presets:
        commands = {
            "janus": [janus, "media", "video", source, *settings, "--speed", "medium", "--json", "-o"],
            "ffmpeg": [ffmpeg, "-nostdin", "-v", "error", "-xerror", "-i", source,
                       "-map", "0:v:0", "-map", "0:a:0?", "-c:v", *video_flags,
                       "-pix_fmt", "yuv420p", "-fps_mode", "passthrough", *audio_flags,
                       "-movflags", "+faststart"],
        }
        times = {key: [] for key in commands}
        sizes = {key: [] for key in commands}
        same_streams = 0
        for index in range(args.runs + 1):
            order = list(commands)
            if index % 2:
                order.reverse()
            hashes = {}
            for key in order:
                path = root / f"{name}-{key}-{index}.mp4"
                elapsed, _ = measure([*commands[key], path])
                hashes[key] = check_streams(ffmpeg, ffprobe, path, video, audio)
                if index:
                    times[key].append(round(elapsed, 6))
                    sizes[key].append(path.stat().st_size)
            if index and hashes["janus"] == hashes["ffmpeg"]:
                same_streams += 1
        # The quality pass decodes both videos again. Keep it outside the timing.
        sample = root / f"{name}-quality.mp4"
        result = json.loads(subprocess.check_output([*commands["janus"], sample, "--measure"]))
        if result["report"]["encoder"] != video_flags[0]:
            raise RuntimeError(f"the {name} comparison requires {video_flags[0]}")
        check_streams(ffmpeg, ffprobe, sample, video, audio)
        rows = {key: {
            "seconds": times[key], "median_s": statistics.median(times[key]),
            "sizes": sizes[key], "bytes": statistics.median(sizes[key]),
        } for key in commands}
        report["results"][name] = {
            "video": video, "audio": audio, "quality": result["quality"],
            "equal_stream_hashes": same_streams, **rows,
        }
        print(f"{name}  {rows['janus']['bytes']:,} B  Janus {rows['janus']['median_s']:.4f} s  "
              f"FFmpeg {rows['ffmpeg']['median_s']:.4f} s  matching streams {same_streams}/{args.runs}",
              flush=True)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--janus", default=default_janus())
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    with tempfile.TemporaryDirectory(prefix="janus-video-") as directory:
        report = benchmark(args, Path(directory))
    if args.json:
        args.json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
