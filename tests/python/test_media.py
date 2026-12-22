"""End-to-end tests for a build of FFmpeg with libx264, libx265 and libopus."""

import argparse
import json
import os
import random
import subprocess
import tempfile
import unittest
import wave
from pathlib import Path


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--exe", required=True, type=Path)
args, test_args = parser.parse_known_args()
JANUS = args.exe.resolve()
FFMPEG = os.getenv("JANUS_FFMPEG", "ffmpeg")
FFPROBE = os.getenv("JANUS_FFPROBE", "ffprobe")


def ffmpeg(*argv):
    subprocess.run([FFMPEG, "-nostdin", "-v", "error", *argv], check=True, timeout=60)


def streams(path):
    data = subprocess.check_output([
        FFPROBE, "-v", "error", "-count_frames", "-show_streams", "-of", "json", path,
    ], timeout=60)
    return json.loads(data)["streams"]


class Media(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="janus media ")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.assets = self.root / "source"
        self.assets.mkdir()
        self.source = self.assets / "video sample.mp4"

    def run_cli(self, *args, success=True):
        result = subprocess.run([JANUS, *args], cwd=self.root, capture_output=True, timeout=120)
        if success:
            self.assertEqual(result.returncode, 0, result.stderr.decode(errors="replace"))
        else:
            self.assertNotEqual(result.returncode, 0)
        return result

    def video(self):
        ffmpeg("-f", "lavfi", "-i", "testsrc2=size=480x270:rate=24:duration=1",
               "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=1",
               "-c:v", "libx264", "-preset", "fast", "-crf", "12", "-pix_fmt", "yuv420p",
               "-c:a", "aac", self.source)

    def test_downscale_and_measure(self):
        self.video()
        output = self.root / "preview.mp4"
        result = self.run_cli("media", "video", self.source, "-o", output, "--codec", "h265",
                              "--max-height", "181", "--measure", "--json")
        summary = json.loads(result.stdout)
        self.assertEqual(summary["report"]["output_size"], output.stat().st_size)
        self.assertGreater(summary["quality"]["psnr_db"], 20)
        self.assertGreater(summary["quality"]["ssim"], 0.8)
        video, audio = streams(output)
        self.assertEqual((video["codec_name"], video["width"], video["height"]), ("hevc", 320, 180))
        self.assertEqual(int(video["nb_read_frames"]), 24)
        self.assertEqual(audio["codec_name"], "aac")
        self.assertAlmostEqual(float(video["duration"]), 1.0, places=2)

    def test_opus_and_failed_mux_preserve_existing_output(self):
        source = self.assets / "tone.wav"
        ffmpeg("-f", "lavfi", "-i", "sine=frequency=523:duration=1", "-c:a", "pcm_s16le", source)
        output = self.root / "sound.opus"
        self.run_cli("media", "audio", source, "-o", output, "--codec", "opus")
        self.assertEqual(streams(output)[0]["codec_name"], "opus")

        incompatible = self.root / "old.mp3"
        incompatible.write_bytes(b"previous output")
        result = self.run_cli("media", "audio", source, "-o", incompatible, "--codec", "opus",
                              success=False)
        self.assertIn(b"ffmpeg failed", result.stderr)
        self.assertEqual(incompatible.read_bytes(), b"previous output")
        self.assertFalse(list(self.root.rglob(".janus-tmp-*")))

    def test_flac_sample_count_in_an_independent_decoder(self):
        for width, fmt in ((1, "u8"), (2, "s16le"), (3, "s24le")):
            for frames in (1, 4096, 4097, 44100):
                with self.subTest(width=width, frames=frames):
                    source = self.assets / "loop.wav"
                    samples = random.Random(12).randbytes(frames * width * 2)
                    with wave.open(str(source), "wb") as stream:
                        stream.setparams((2, width, 44100, 0, "NONE", "unknown"))
                        stream.writeframes(samples)
                    output = self.root / "sound.flac"
                    result = self.run_cli("media", "audio", source, "-o", output, "--json")
                    self.assertEqual(json.loads(result.stdout)["encoder"], "native")
                    decoded = subprocess.check_output([
                        FFMPEG, "-v", "error", "-i", output, "-c:a", "pcm_" + fmt,
                        "-f", fmt, "-",
                    ], timeout=60)
                    self.assertEqual(len(decoded), len(samples))
                    self.assertEqual(decoded, samples)

    def test_truncated_flac_preserves_destination(self):
        source = self.assets / "tone.flac"
        ffmpeg("-f", "lavfi", "-i", "sine=frequency=523:duration=1", "-c:a", "flac", source)
        source.write_bytes(source.read_bytes()[:-2348])
        target = self.root / "previous.wav"
        target.write_bytes(b"original")
        self.run_cli("media", "audio", source, "-o", target, success=False)
        self.assertEqual(target.read_bytes(), b"original")

    def test_batch_keeps_extra_audio_and_converts_simple_video(self):
        self.video()
        multi = self.assets / "two tracks.mkv"
        ffmpeg("-i", self.source, "-map", "0:v", "-map", "0:a", "-map", "0:a", "-c", "copy", multi)
        plan = self.run_cli("plan", self.assets, "--media", "balanced", "--json")
        planned = {item["path"]: item["preservation"] for item in json.loads(plan.stdout)["items"]}
        self.assertEqual(planned, {self.source.name: "lossy", multi.name: "bytes"})
        output = self.root / "converted"
        report = self.root / "batch.json"
        result = self.run_cli("media", "batch", self.assets, output, "--profile", "balanced",
                              "--keep-larger", "--report", report, "--bundle", "-q")
        self.assertIn(b"Warning", result.stderr)
        self.assertEqual(json.loads(report.read_bytes())["failures"], 0)
        self.assertEqual((output / multi.name).read_bytes(), multi.read_bytes())
        self.assertEqual(streams(output / self.source.name)[0]["codec_name"], "hevc")
        self.run_cli("verify", self.root / "converted.jan", "--against", output)
        self.assertFalse(list(self.root.rglob(".janus-tmp-*")))


if __name__ == "__main__":
    unittest.main(argv=[__file__, *test_args])
