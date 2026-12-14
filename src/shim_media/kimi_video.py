"""K31 native MP4 admission, moved from production Router c2b171e750.

These are service admission limits, not model sampling. The engine retains its
pinned processor. Keeping native bytes avoids unnecessary second sampling.
"""
import base64
import io
import json
import math
import os
import shutil
import subprocess
import tempfile
from fractions import Fraction
from pathlib import Path

import av
from .media_formats import KIMI_PIXELS, KIMI_FFMPEG_SECONDS, KIMI_VIDEO_INPUT, KIMI_VIDEO_SOURCE, REMOTE_VIDEO_INPUT

MIB = 1024 * 1024
VIDEO_BYTES = KIMI_VIDEO_INPUT
MAX_SOURCE_PIXELS = KIMI_PIXELS
DECODE_BYTES = 256 * MIB
VIDEO_TOKENS = 8192
MAX_VIDEO_FRAMES = 96


class MediaPolicyError(ValueError):
    pass


def cells(w, h):
    return math.ceil(w / 28) * math.ceil(h / 28)


def native_cells(w, h, patches):
    # Match the deployed checkpoint's 14px patches, 2x2 merge, 512-patch edge.
    scale = min(
        1, math.sqrt(patches / (max(1, w // 14) * max(1, h // 14))), 7168 / w, 7168 / h
    )
    return cells(max(1, int(w * scale)), max(1, int(h * scale)))


def fit(w, h, budget, *, video=False):
    # Grid padding matters for wide/tall inputs. A pixel area bound alone can overshoot.
    unit = 2 if video else 1

    def size(scale):
        return tuple(max(unit, int(edge * scale) // unit * unit) for edge in (w, h))

    hi = min(1, 1920 / max(w, h), 1080 / min(w, h)) if video else 1
    if cells(*size(hi)) <= budget:
        return size(hi)
    lo = 0.0
    for _ in range(32):
        mid = (lo + hi) / 2
        if cells(*size(mid)) <= budget:
            lo = mid
        else:
            hi = mid
    return size(lo)


def inspect_video(raw, demuxer="mov"):
    try:
        with av.open(
            io.BytesIO(raw),
            format=demuxer,
            options={"protocol_whitelist": "file,pipe", **({"enable_drefs": "0", "use_absolute_path": "0"} if demuxer == "mov" else {})},
        ) as movie:
            stream = movie.streams.video[0]
            width, height = stream.codec_context.width, stream.codec_context.height
            duration = (
                Fraction(stream.duration) * stream.time_base
                if stream.duration
                else Fraction(movie.duration or 0, av.time_base)
            )
            fps = stream.average_rate
            if not (
                width > 0
                and height > 0
                and width * height <= MAX_SOURCE_PIXELS
                and duration > 0
                and fps
                and fps > 0
            ):
                raise MediaPolicyError(
                    "Video has unsupported dimensions, frame rate or duration"
                )
            frames = stream.frames or max(1, round(duration * fps))
            return width, height, duration, fps, frames
    except (IndexError, av.FFmpegError) as e:
        raise MediaPolicyError("Cannot read the MP4 video stream") from e


def normalize_video(raw, budget, *, native=True, demuxer="mov", spool=None, remote=False):
    if len(raw) > (REMOTE_VIDEO_INPUT if remote else KIMI_VIDEO_SOURCE):
        raise MediaPolicyError("Source video exceeds the input limit")
    # External containers must never reach the inference backend unmodified.
    native = native and not remote
    w, h, duration, fps, frames = inspect_video(raw, demuxer)
    per_chunk = native_cells(w, h, 16384)
    native_n = min(
        frames,
        max(1, round(frames * min(8, fps) / fps)),
        768,
        655360 // (4 * per_chunk),
        4 * (40960 // per_chunk),
    )
    native_tokens = math.ceil(native_n / 4) * per_chunk
    if (
        native
        and len(raw) <= VIDEO_BYTES
        and native_tokens <= budget
        and native_n * w * h * 3 <= DECODE_BYTES
        and max(w, h) <= 1920
        and min(w, h) <= 1080
    ):
        return raw, "video/mp4", native_tokens
    count = min(
        frames, MAX_VIDEO_FRAMES, max(1, round(duration * min(8, fps))), 4 * budget
    )
    target = fit(w, h, budget // math.ceil(count / 4), video=True)
    rate = (Fraction(count, 1) / duration).limit_denominator(1_000_000)
    if rate <= 0:
        raise MediaPolicyError("Video duration exceeds the supported sampling range")
    ffmpeg = os.environ.get("SHIM_MEDIA_FFMPEG") or shutil.which("ffmpeg")
    if not ffmpeg:
        import imageio_ffmpeg

        ffmpeg = imageio_ffmpeg.get_ffmpeg_exe()
    with tempfile.TemporaryDirectory(dir=spool) as tmp:
        src, dst = Path(tmp) / "source.mp4", Path(tmp) / "normalized.mp4"
        src.write_bytes(raw)
        for crf in (23, 32):
            filters = (
                f"setpts=PTS-STARTPTS,fps={rate},scale={target[0]}:{target[1]}:"
                "force_original_aspect_ratio=decrease:force_divisible_by=2,setsar=1"
            )
            cmd = [
                ffmpeg,
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-protocol_whitelist",
                "file",
                "-f",
                demuxer,
                *(["-enable_drefs", "0", "-use_absolute_path", "0"] if demuxer == "mov" else []),
                "-threads",
                "2",
                "-i",
                str(src),
                "-map",
                "0:v:0",
                "-an",
                "-sn",
                "-dn",
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
                "-filter_threads",
                "1",
                "-vf",
                filters,
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-preset",
                "veryfast",
                "-crf",
                str(crf),
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
                "-fs",
                str(VIDEO_BYTES + MIB),
                str(dst),
            ]
            try:
                subprocess.run(
                    cmd,
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.PIPE,
                    timeout=KIMI_FFMPEG_SECONDS,
                )
            except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as e:
                raise MediaPolicyError(
                    "Cannot normalize the video within the processing limit"
                ) from e
            if dst.stat().st_size > VIDEO_BYTES:
                continue
            encoded = dst.read_bytes()
            nw, nh, nd, nfps, nframes = inspect_video(encoded)
            used = math.ceil(nframes / 4) * cells(nw, nh)
            if (
                0 < nframes <= count
                and used <= budget
                and nframes * nw * nh * 3 <= DECODE_BYTES
                and abs(duration - nd) <= max(Fraction(1, 1000), 1 / nfps)
                and nframes == count
            ):
                return encoded, "video/mp4", used
    raise MediaPolicyError(
        "Could not fit the complete video into the configured budget"
    )


def response_frames(normalized):
    """Sample only our own bounded, constant-frame-rate MP4, including both ends."""
    with av.open(io.BytesIO(normalized), format='mov', options={'enable_drefs': '0'}) as movie:
        stream = movie.streams.video[0]
        stream.thread_count = 1
        count = stream.frames
        if not 1 <= count <= MAX_VIDEO_FRAMES:
            raise MediaPolicyError('Invalid normalized frame count')
        n = min(8, count)
        indices = {round(i * (count - 1) / max(1, n - 1)) for i in range(n)}
        frames = []
        for i, frame in enumerate(movie.decode(stream)):
            if i not in indices:
                continue
            image = frame.to_image()
            image.thumbnail((768, 768))
            buf = io.BytesIO()
            image.save(buf, format='JPEG', quality=86)
            frames.append(base64.b64encode(buf.getvalue()).decode('ascii'))
        if len(frames) != n:
            raise MediaPolicyError('Incomplete video frames')
        return json.dumps(frames, separators=(',', ':')).encode('ascii')
