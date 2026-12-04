"""Reference-only GLM-5-Next CPU video artifact (POSIX Python 3.10).

CLI: --profile glm5next-video-rgb24-v1 --input ABSOLUTE_PRIVATE_FILE
     --timeout-ms REMAINING_MS [--reference-only]
No verified backend/profile is registered. Omit --reference-only for Worker
jobs: they fail closed. The flag is for trusted offline experiments only.
Only pass an immutable, private staged file and trusted tool paths. The Worker
owns process supervision (including the deadline on stdout delivery), resource
isolation and any decision to route. SHIM_MEDIA_FFMPEG and SHIM_MEDIA_FFPROBE
select the executables; both need seekable input via the FFmpeg fd protocol.
Pin the tool build for repeatable pixel bytes; this profile does not promise
bitwise equivalence across FFmpeg builds or with an OpenCV decoder.

Wire: b'GLMV1\n' + uint32be JSON length + canonical JSON + tightly packed RGB24
(HWC, row-major, no stride). Frame offsets are relative to the RGB payload.
Repeated indices occupy distinct payload ranges. SHA-256 over the entire wire
binds every manifest field to the pixel bytes; it is a content ID, not auth.
This is the presampled RGB boundary. The model still owns spatial resize/pad,
rescale, channel normalization, patchification, prompts, vision and KV.
"""

import argparse
import hashlib
import json
import os
import re
import selectors
import signal
import stat
import struct
import subprocess
import sys
import time
from dataclasses import dataclass
from fractions import Fraction

PROFILE = "glm5next-video-rgb24-v1"
MIME = "application/vnd.shim.glm-video-preprocess.v1"
WIRE_VERSION = 1
MAGIC = b"GLMV1\n"
MAX_OUTPUT_BYTES = 32 * 1024**2
MAX_MANIFEST_BYTES = 128 * 1024
MAX_INPUT_BYTES = 32 * 1024**2
MAX_DURATION = 60  # seconds; reject rather than changing the reference sample
MAX_SOURCE_FRAMES = 1800
MAX_DIMENSION = 1920
MAX_PIXELS = 1920 * 1080
MAX_DECODE_PIXELS = 240_000_000
MAX_TIMEOUT_MS = 30_000
VLLM_REVISION = "7e55ef8dbbf07bd6251aaf6410d81bb62ee7c184"
REFERENCE_PROCESSOR_SHA256 = "18ab6ab9fbf210d6838e907450282b02370b6cd4b59676929205873c943d559f"
# Installed Transformers 5.17.0 reference defaults, not checkpoint settings.
_SAMPLE_FPS, _SAMPLER_MAX_FRAMES, _TEMPORAL_PATCH = 2, 2048, 2


class VideoError(Exception):
    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


def _remaining(deadline):
    left = deadline - time.monotonic()
    if left <= 0:
        raise VideoError("timeout", "Video preprocessing deadline exceeded.")
    return left


def _run(args, source, deadline, stdout_limit, stderr_limit):
    """Drain both pipes under byte caps. On every exit, reap the direct child."""
    _remaining(deadline)
    try:
        # Avoid tool-specific inherited settings such as FFREPORT, which can
        # cause FFmpeg to write diagnostics to disk.
        proc = subprocess.Popen(args, stdin=source, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE,
                                env={"PATH": os.environ.get("PATH", os.defpath), "LC_ALL": "C"})
    except OSError:
        raise VideoError("tool_unavailable", "A video preprocessing tool is unavailable.") from None
    out, err = bytearray(), bytearray()
    try:
        with selectors.DefaultSelector() as selector:
            selector.register(proc.stdout, selectors.EVENT_READ, (out, stdout_limit))
            selector.register(proc.stderr, selectors.EVENT_READ, (err, stderr_limit))
            while selector.get_map():
                for key, _ in selector.select(_remaining(deadline)):
                    buffer, limit = key.data
                    data = os.read(key.fd, min(65536, limit - len(buffer) + 1))
                    if not data:
                        selector.unregister(key.fileobj)
                    elif len(buffer) + len(data) > limit:
                        raise VideoError("resource_limit", "Video tool output exceeded its limit.")
                    else:
                        buffer.extend(data)
        if proc.wait(timeout=_remaining(deadline)) != 0:
            raise VideoError("invalid_video", "Video tool could not process this input.")
    except subprocess.TimeoutExpired:
        raise VideoError("timeout", "Video preprocessing deadline exceeded.") from None
    finally:
        try:
            if proc.poll() is None:
                proc.kill()
            proc.wait()
        finally:
            proc.stdout.close()
            proc.stderr.close()
    return out, err


@dataclass(frozen=True)
class _Stream:
    index: int
    width: int
    height: int
    fps: Fraction
    time_base: Fraction
    ticks_per_frame: int
    count: int

    @property
    def frame_bytes(self):
        return self.width * self.height * 3


def _input_options():
    # fd: uses the inherited, seekable stdin. No filename or file/network
    # protocol reaches the demuxer; MOV external track references are disabled.
    return ["-protocol_whitelist", "fd", "-f", "mov", "-enable_drefs", "0",
            "-use_absolute_path", "0", "-probesize", "1048576", "-analyzeduration", "1000000"]


def _fraction(value):
    if not isinstance(value, str) or not re.fullmatch(r"[0-9]{1,10}/[0-9]{1,10}", value):
        raise ValueError
    return Fraction(value)


def _probe(source, deadline, ffprobe):
    fields = ("stream=index,codec_name,width,height,pix_fmt,sample_aspect_ratio,"
              "avg_frame_rate,time_base,start_pts,duration_ts,nb_frames,"
              "field_order,color_transfer:stream_side_data=side_data_type")
    output, diagnostics = _run(
        [ffprobe, "-v", "error", "-max_alloc", str(64 * 1024**2),
         "-nofind_stream_info", "-select_streams", "V", "-show_entries", fields,
         "-of", "json", *_input_options(), "fd:"], source, deadline, 65536, 16384,
    )
    if diagnostics:
        raise VideoError("invalid_video", "Video container probe reported errors.")
    try:
        streams = json.loads(output)["streams"]
        if len(streams) != 1:
            raise ValueError
        row = streams[0]
        if (row["codec_name"] != "h264" or row.get("pix_fmt", "yuv420p") != "yuv420p"
                or row.get("field_order") not in (None, "unknown", "progressive")
                or row.get("sample_aspect_ratio") not in (None, "N/A", "1:1")
                or row.get("color_transfer") in ("smpte2084", "arib-std-b67")
                or row.get("side_data_list")):
            raise ValueError
        index, width, height = (int(row[k]) for k in ("index", "width", "height"))
        fps, time_base = (_fraction(row[k]) for k in ("avg_frame_rate", "time_base"))
        count = int(row["nb_frames"])
        if index < 0 or int(row["start_pts"]) != 0 or not 0 < fps <= 60 or time_base <= 0:
            raise ValueError
        ticks = 1 / (fps * time_base)
        if ticks.denominator != 1 or int(row["duration_ts"]) != count * ticks:
            raise ValueError
    except (ValueError, ZeroDivisionError, KeyError, TypeError, UnicodeError, RecursionError):
        raise VideoError("unsupported_video", "Expected one unrotated progressive CFR H.264 video track with exact timing.") from None
    if not (0 < count <= MAX_SOURCE_FRAMES and 0 < width <= MAX_DIMENSION
            and 0 < height <= MAX_DIMENSION and width * height <= MAX_PIXELS
            and count / fps <= MAX_DURATION and count * width * height <= MAX_DECODE_PIXELS):
        raise VideoError("resource_limit", "Source video exceeds preprocessing limits.")
    return _Stream(index, width, height, fps, time_base, int(ticks), count)


def _linspace_indices(start, stop, count):
    if count <= 1:
        return [start] if count else []
    # Match NumPy linspace(..., dtype=int) for the nonnegative, bounded
    # indices here, including float64 rounding before floor and exact endpoint.
    step = (stop - start) / (count - 1)
    return [int(i * step + start) for i in range(count - 1)] + [stop]


def _sample(count, fps):
    """Transformers 5.17.0 sample_frames, for reference defaults and exact CFR."""
    fps = float(fps)
    duration = count / fps  # same convention as the pinned OpenCV loader
    requested = min(int(duration * _SAMPLE_FPS), _SAMPLER_MAX_FRAMES)
    if not requested:
        raise VideoError("unsupported_video", "Video is shorter than a reference sampling interval.")
    if count < requested:
        picks = _linspace_indices(0, count - 1, requested)
    else:
        picks = []
        next_second, step = 0.0, 1 / fps
        for i in range(count):
            if i * step >= next_second:
                picks.append(i)
                next_second += 1 / _SAMPLE_FPS
                if next_second >= int(duration):
                    break
    if len(picks) < requested:
        picks = _linspace_indices(picks[0], picks[-1], requested)
    elif len(picks) > requested:
        picks = _linspace_indices(0, count - 1, requested)
    picks = list(dict.fromkeys(picks))
    if len(picks) % _TEMPORAL_PATCH:
        picks.append(picks[-1])
    return picks


_SHOW_INFO = re.compile(rb"^\[Parsed_showinfo_\d+ @ [^\]]+\][ \t]*(.*)$", re.MULTILINE)
_TIME_BASE = re.compile(rb"config in time_base:\s*(\d+/\d+)")
_FRAME = re.compile(rb"n:\s*(\d+)\s+pts:\s*(-?\d+)\s+pts_time:\S+.*?\bfmt:(\S+).*?\bsar:(\S+)\s+s:(\d+)x(\d+)\s+i:(\S+)")


def _check_decoded_timeline(stderr, stream):
    rows = _SHOW_INFO.findall(stderr)
    configs = [_TIME_BASE.match(row) for row in rows if row.startswith(b"config in")]
    try:
        valid_base = (len(configs) == 1 and configs[0] is not None
                      and _fraction(configs[0][1].decode("ascii")) == stream.time_base)
    except (ValueError, ZeroDivisionError):
        valid_base = False
    if not valid_base:
        raise VideoError("unsupported_video", "Decoded video time base is inconsistent.")
    if any(b"color_trc:smpte2084" in row or b"color_trc:arib-std-b67" in row
           for row in rows if row.startswith(b"color_range:")):
        raise VideoError("unsupported_video", "HDR video is outside this reference profile.")
    frames = [_FRAME.match(row) for row in rows if row.startswith(b"n:")]
    if len(frames) != stream.count or any(
        frame is None or int(frame[1]) != i or int(frame[2]) != i * stream.ticks_per_frame
        or frame[3] != b"yuv420p" or frame[4] not in (b"1/1", b"0/1")
        or (int(frame[5]), int(frame[6])) != (stream.width, stream.height) or frame[7] != b"P"
        for i, frame in enumerate(frames)
    ):
        raise VideoError("unsupported_video", "Decoded video count, geometry or timestamps are inconsistent.")


def _decode(source, deadline, ffmpeg, stream, indices):
    unique = sorted(set(indices))
    choose = "+".join(f"eq(n,{i})" for i in unique)
    # showinfo precedes select: validate PTS on every decoded frame, even frames
    # not kept. No output frame limit that could hide trailing decode failures.
    command = [
        ffmpeg, "-nostdin", "-hide_banner", "-nostats", "-loglevel", "info",
        "-xerror", "-max_error_rate", "0", "-max_alloc", str(64 * 1024**2),
        "-cpuflags", "0", "-filter_threads", "1", "-copyts", *_input_options(),
        "-nofind_stream_info", "-threads", "1", "-hwaccel", "none",
        f"-c:{stream.index}", "h264", "-noautorotate",
        "-max_pixels", str(MAX_PIXELS), "-err_detect", "explode", "-i", "fd:",
        "-map", f"0:{stream.index}", "-an", "-sn", "-dn", "-vf",
        f"showinfo=checksum=0,select='{choose}',format=rgb24",
        "-sws_flags", "+accurate_rnd+bitexact", "-fps_mode", "passthrough",
        "-threads:v", "1", "-c:v", "rawvideo", "-f", "rawvideo", "pipe:1",
    ]
    size = len(unique) * stream.frame_bytes
    data, diagnostics = _run(command, source, deadline, size, 2 * 1024**2)
    _check_decoded_timeline(diagnostics, stream)
    if len(data) != size:
        raise VideoError("invalid_video", "Decoded RGB output has the wrong size.")
    return data, {index: i * stream.frame_bytes for i, index in enumerate(unique)}


def _ratio(value):
    return [value.numerator, value.denominator]


def _pack(stream, indices, data, offsets, source_sha256):
    payload = memoryview(data)
    digest = hashlib.sha256()
    frames = []
    chunks = []
    for i, index in enumerate(indices):
        offset = offsets[index]
        frame = payload[offset:offset + stream.frame_bytes]
        chunks.append(frame)
        digest.update(frame)
        frames.append({"source_index": index, "pts_ticks": index * stream.ticks_per_frame,
                       "offset_bytes": i * stream.frame_bytes})
    manifest = {
        "profile": PROFILE, "wire_version": WIRE_VERSION, "mode": "reference_only",
        "reference": {"vllm_revision": VLLM_REVISION, "transformers_version": "5.17.0",
                      "video_processor_source_sha256": REFERENCE_PROCESSOR_SHA256},
        "input_sha256": source_sha256, "payload_sha256": digest.hexdigest(),
        "payload_bytes": len(indices) * stream.frame_bytes,
        "pixel_format": "rgb24", "layout": "THWC", "width": stream.width, "height": stream.height,
        "frame_bytes": stream.frame_bytes, "source_frame_count": stream.count,
        "source_fps": _ratio(stream.fps), "source_time_base": _ratio(stream.time_base),
        "source_duration": _ratio(stream.count / stream.fps),
        "do_sample_frames": False, "temporal_patch_size": _TEMPORAL_PATCH,
        # Pinned vLLM placeholder path truncates float(source_index / fps).
        "placeholder_seconds": [int(i / float(stream.fps)) for i in indices[::_TEMPORAL_PATCH]],
        "frames": frames,
    }
    header = json.dumps(manifest, sort_keys=True, separators=(",", ":"), allow_nan=False).encode("utf-8")
    if len(header) > MAX_MANIFEST_BYTES:
        raise VideoError("resource_limit", "Video artifact manifest exceeds its limit.")
    wire = b"".join((MAGIC, struct.pack(">I", len(header)), header, *chunks))
    if len(wire) > MAX_OUTPUT_BYTES:
        raise VideoError("resource_limit", "Video artifact exceeds its limit.")
    return wire


def _source_stamp(source):
    info = os.fstat(source.fileno())
    return info.st_size, info.st_mtime_ns, info.st_ctime_ns


def _preprocess(source, deadline, ffmpeg, ffprobe):
    info = os.fstat(source.fileno())
    if not stat.S_ISREG(info.st_mode) or info.st_size < 16:
        raise VideoError("invalid_input", "Input must be a staged regular MP4 file.")
    if info.st_size > MAX_INPUT_BYTES:
        raise VideoError("resource_limit", "Input video exceeds its byte limit.")
    stamp = _source_stamp(source)
    if source.read(8)[4:] != b"ftyp":
        raise VideoError("unsupported_video", "Expected an MP4 container with an ftyp header.")
    source.seek(0)
    digest = hashlib.sha256()
    remaining = info.st_size
    while remaining:
        _remaining(deadline)
        block = source.read(min(65536, remaining))
        if not block:
            raise VideoError("invalid_input", "Staged video size changed.")
        digest.update(block)
        remaining -= len(block)
    source.seek(0)
    stream = _probe(source, deadline, ffprobe)
    indices = _sample(stream.count, stream.fps)
    if len(indices) * stream.frame_bytes + MAX_MANIFEST_BYTES + len(MAGIC) + 4 > MAX_OUTPUT_BYTES:
        raise VideoError("resource_limit", "Reference frame selection exceeds the artifact limit.")
    source.seek(0)
    data, offsets = _decode(source, deadline, ffmpeg, stream, indices)
    if _source_stamp(source) != stamp:
        raise VideoError("invalid_input", "Staged video changed during preprocessing.")
    wire = _pack(stream, indices, data, offsets, digest.hexdigest())
    _remaining(deadline)
    return wire


def preprocess_video(input_path, *, profile, timeout_ms, reference_only=False,
                     ffmpeg="ffmpeg", ffprobe="ffprobe") -> bytes:
    """Return the complete artifact or raise VideoError; perform no writes."""
    if profile != PROFILE:
        raise VideoError("unsupported_profile", "Unknown video preprocessing profile.")
    if reference_only is not True:
        raise VideoError("profile_unverified", "This video profile has no verified backend contract.")
    if type(timeout_ms) is not int or not 0 < timeout_ms <= MAX_TIMEOUT_MS:
        raise VideoError("invalid_request", "Timeout must be an integer from 1 to 30000 milliseconds.")
    deadline = time.monotonic() + timeout_ms / 1000
    if not os.path.isabs(input_path):
        raise VideoError("invalid_input", "An absolute staged video path is required.")
    try:
        with open(input_path, "rb", opener=lambda path, flags: os.open(
            path, flags | os.O_NOFOLLOW | os.O_NONBLOCK
        )) as source:
            return _preprocess(source, deadline, ffmpeg, ffprobe)
    except (OSError, ValueError):
        raise VideoError("invalid_input", "Could not read the staged video file.") from None


class _ArgumentParser(argparse.ArgumentParser):
    def error(self, _message):
        raise VideoError("invalid_request", "Invalid video preprocessing command arguments.")


def main(argv=None):
    parser = _ArgumentParser(description=__doc__, allow_abbrev=False,
                             formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--profile", required=True)
    parser.add_argument("--input", required=True)
    parser.add_argument("--timeout-ms", required=True, type=int)
    parser.add_argument("--reference-only", action="store_true")
    try:
        args = parser.parse_args(argv)
        wire = preprocess_video(
            args.input, profile=args.profile, timeout_ms=args.timeout_ms,
            reference_only=args.reference_only, ffmpeg=os.environ.get("SHIM_MEDIA_FFMPEG", "ffmpeg"),
            ffprobe=os.environ.get("SHIM_MEDIA_FFPROBE", "ffprobe"),
        )
    except VideoError as error:
        print(json.dumps({"error": {"code": error.code, "message": str(error)}}), file=sys.stderr)
        return 1
    try:
        sys.stdout.buffer.write(wire)
        sys.stdout.buffer.flush()
    except BrokenPipeError:
        return 1
    return 0


def _terminate(_sig, _frame):
    raise VideoError("cancelled", "Video preprocessing was cancelled.")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, _terminate)
    sys.exit(main())
