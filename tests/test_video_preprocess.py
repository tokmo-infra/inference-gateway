import hashlib
import json
import os
import shutil
import struct
import subprocess
import sys
import time
import unittest
from fractions import Fraction
from pathlib import Path
from unittest.mock import patch

from inference_gateway import video_preprocess as video


HERE = Path(__file__).resolve()
CLI = HERE.parents[1] / "video_preprocess.py"
FFMPEG = os.environ.get("SHIM_MEDIA_FFMPEG", "ffmpeg")
FFPROBE = os.environ.get("SHIM_MEDIA_FFPROBE", "ffprobe")


def unpack(wire):
    assert wire[:6] == b"GLMV1\n"
    length, = struct.unpack(">I", wire[6:10])
    return json.loads(wire[10:10 + length]), wire[10 + length:]


def probe_output(**overrides):
    row = {"index": 0, "codec_name": "h264", "width": 2, "height": 2,
           "start_pts": 0, "duration_ts": 80, "nb_frames": "8",
           "avg_frame_rate": "4/1", "time_base": "1/40"}
    row.update(overrides)
    return json.dumps({"streams": [row]}).encode()


def showinfo(indices, *, pts=None):
    rows = ["[Parsed_showinfo_0 @ 0x111] config in time_base: 1/40, frame_rate: 4/1"]
    rows += [f"[Parsed_showinfo_0 @ 0x111] n:  {i} pts:  {i * 10 if pts is None else pts[i]} "
             f"pts_time:{i / 4} duration: 10 fmt:yuv420p cl:left sar:1/1 s:2x2 i:P iskey:0 type:P"
             for i in indices]
    return "\n".join(rows).encode()


class VideoTests(unittest.TestCase):
    def test_cli_is_closed_without_an_explicit_offline_flag(self):
        for profile, expected in ((video.PROFILE, "profile_unverified"),
                                  ("glm-invented-v1", "unsupported_profile")):
            with self.subTest(profile=profile):
                result = subprocess.run([sys.executable, "-B", "-m", "inference_gateway.video_preprocess", "--profile", profile,
                                         "--input", "/does/not/exist", "--timeout-ms", "1000"],
                                        capture_output=True, timeout=3)
                self.assertEqual(result.returncode, 1)
                self.assertEqual(result.stdout, b"")
                self.assertEqual(json.loads(result.stderr)["error"]["code"], expected)

    def test_reference_indices_cover_fractional_duration_and_padding(self):
        vectors = [(32, 8, [0, 4, 8, 12, 16, 20, 24, 28]),
                   (15, 10, [0, 2, 5, 5]), (12, 8, [0, 2, 4, 4]),
                   (3, 1, [0, 1, 2, 2]), (18, Fraction(30000, 1001), [0, 0])]
        for count, fps, expected in vectors:
            with self.subTest(count=count, fps=fps):
                self.assertEqual(video._sample(count, fps), expected)
        with self.assertRaisesRegex(video.VideoError, "shorter"):
            video._sample(2, Fraction(24))

    def test_rejects_unknown_timing_geometry_and_probe_overflow(self):
        for overrides in ({"start_pts": 1}, {"duration_ts": 81}, {"avg_frame_rate": "0/1"},
                          {"nb_frames": "N/A"}, {"sample_aspect_ratio": "3:4"},
                          {"side_data_list": [{"side_data_type": "Display Matrix"}]},
                          {"width": 1921}):
            with self.subTest(overrides=overrides), patch.object(
                video, "_run", return_value=(probe_output(**overrides), b"")
            ), self.assertRaises(video.VideoError):
                video._probe(None, time.monotonic() + 1, "ffprobe")
        with open(HERE, "rb") as source, self.assertRaisesRegex(video.VideoError, "output exceeded"):
            video._run([sys.executable, "-c", "import os; os.write(2, b'x'*4096)"],
                       source, time.monotonic() + 2, 32, 64)

    def test_checks_discarded_frame_timestamps_and_missing_trailing_frame(self):
        stream = video._Stream(0, 2, 2, Fraction(4), Fraction(1, 40), 10, 8)
        video._check_decoded_timeline(showinfo(range(8)), stream)
        variable = [0, 10, 20, 31, 40, 50, 60, 70]
        for log in (showinfo(range(8), pts=variable), showinfo(range(7))):
            with self.assertRaisesRegex(video.VideoError, "timestamps are inconsistent"):
                video._check_decoded_timeline(log, stream)

    def test_artifact_binds_pixels_original_bytes_exact_time_and_padding(self):
        stream = video._Stream(0, 2, 1, Fraction(4), Fraction(1, 40), 10, 7)
        red, blue, green = b"\xff\0\0" * 2, b"\0\0\xff" * 2, b"\0\xff\0" * 2
        source_digest = hashlib.sha256(b"staged source bytes").hexdigest()
        indices = [0, 2, 5, 5]
        wire = video._pack(stream, indices, red + blue + green, {0: 0, 2: 6, 5: 12}, source_digest)
        manifest, pixels = unpack(wire)
        self.assertEqual(manifest["input_sha256"], source_digest)
        self.assertEqual(manifest["payload_sha256"], hashlib.sha256(pixels).hexdigest())
        self.assertEqual(manifest["profile"], video.PROFILE)
        self.assertEqual(manifest["wire_version"], 1)
        self.assertFalse(manifest["do_sample_frames"])
        self.assertEqual(manifest["source_time_base"], [1, 40])
        self.assertEqual(manifest["placeholder_seconds"], [0, 1])
        self.assertEqual([(row["source_index"], row["pts_ticks"], row["offset_bytes"])
                          for row in manifest["frames"]], [(0, 0, 0), (2, 20, 6), (5, 50, 12), (5, 50, 18)])
        self.assertEqual(pixels, red + blue + green * 2)
        other = video._pack(stream, [0, 2, 4, 4], red + blue + green,
                            {0: 0, 2: 6, 4: 12}, source_digest)
        self.assertEqual(unpack(other)[1], pixels)
        self.assertNotEqual(hashlib.sha256(other).digest(), hashlib.sha256(wire).digest())

    def test_tool_deadline_kills_and_reaps(self):
        child = None
        popen = subprocess.Popen

        def launch(*args, **kwargs):
            nonlocal child
            child = popen(*args, **kwargs)
            return child

        with open(HERE, "rb") as source, patch.object(video.subprocess, "Popen", side_effect=launch):
            with self.assertRaisesRegex(video.VideoError, "deadline"):
                video._run([sys.executable, "-c", "import time; time.sleep(600)"],
                           source, time.monotonic() + 0.2, 64, 64)
        self.assertIsNotNone(child.returncode)

    def test_output_budget_rejected_before_decode(self):
        stream = video._Stream(0, 2, 2, Fraction(4), Fraction(1, 40), 10, 8)
        raw = HERE.read_bytes()
        with open(HERE, "rb") as source, patch.object(video, "_probe", return_value=stream), \
                patch.object(video, "_decode") as decode, patch.object(video, "MAX_OUTPUT_BYTES", 40), \
                patch.object(source, "read", side_effect=[raw[:4] + b"ftyp", raw]):
            with self.assertRaisesRegex(video.VideoError, "artifact limit"):
                video._preprocess(source, time.monotonic() + 1, FFMPEG, FFPROBE)
            decode.assert_not_called()

    def test_non_mp4_and_external_url_rejected_before_opening_a_tool(self):
        for path in (HERE, "https://example.invalid/video.mp4"):
            with self.subTest(path=path), patch.object(video, "_run") as run:
                with self.assertRaises(video.VideoError):
                    video.preprocess_video(path, profile=video.PROFILE, timeout_ms=1000,
                                           reference_only=True)
                run.assert_not_called()


@unittest.skipUnless(hasattr(os, "memfd_create") and shutil.which(FFMPEG) and shutil.which(FFPROBE),
                     "requires Linux memfd and FFmpeg/ffprobe with fd input and libx264")
class FFmpegFixtureTests(unittest.TestCase):
    def encode(self, rows, filters=()):
        # Per-frame grayscale ramps distinguish selection indices without
        # depending on the exact RGB conversion of every FFmpeg build.
        pixels = b"".join(bytes([value]) * (32 * 32 * 3) for value in rows)
        with os.fdopen(os.memfd_create("fixture-mp4"), "w+b") as dst:
            subprocess.run(
                [FFMPEG, "-v", "error", "-f", "rawvideo", "-pixel_format", "rgb24", "-video_size", "32x32",
                 "-framerate", "4", "-i", "pipe:0", "-an", *filters, "-c:v", "libx264", "-pix_fmt", "yuv420p",
                 "-threads", "1", "-bf", "0", "-fps_mode", "passthrough", "-f", "mp4", "fd:"],
                input=pixels, stdout=dst, stderr=subprocess.PIPE, check=True, timeout=5,
            )
            dst.seek(0)
            return dst.read()

    def test_real_decode_is_repeatable_and_samples_expected_frames(self):
        raw = self.encode(range(16, 16 + 8 * 25, 25))
        with os.fdopen(os.memfd_create("fixture"), "w+b") as source:
            source.write(raw)
            source.flush()
            runs = []
            for _ in range(2):
                source.seek(0)
                runs.append(video._preprocess(source, time.monotonic() + 5, FFMPEG, FFPROBE))
            self.assertEqual(*runs)
        manifest, pixels = unpack(runs[0])
        self.assertEqual(manifest["input_sha256"], hashlib.sha256(raw).hexdigest())
        self.assertEqual([row["source_index"] for row in manifest["frames"]], [0, 2, 4, 6])
        self.assertEqual(manifest["placeholder_seconds"], [0, 1])
        self.assertEqual(len(pixels), 4 * 32 * 32 * 3)
        for i, expected in enumerate([16, 66, 116, 166]):
            self.assertLessEqual(abs(pixels[i * 32 * 32 * 3] - expected), 3)

    def test_real_variable_frame_rate_is_rejected(self):
        raw = self.encode(range(16, 16 + 8 * 25, 25), ("-vf", r"setpts=N+gte(N\,4)"))
        with os.fdopen(os.memfd_create("fixture-vfr"), "w+b") as source:
            source.write(raw)
            source.flush()
            source.seek(0)
            with self.assertRaises(video.VideoError) as failure:
                video._preprocess(source, time.monotonic() + 5, FFMPEG, FFPROBE)
            self.assertEqual(failure.exception.code, "unsupported_video")


if __name__ == "__main__":
    unittest.main()
