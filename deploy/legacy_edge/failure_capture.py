"""Opt-in local capture for failures that may never reach the Rust listener."""
import asyncio
import fcntl
import functools
import json
import os
import queue
import re
import stat
import sys
import threading
import time
import uuid
from datetime import datetime, timezone
from pathlib import Path
from urllib.parse import urlsplit
from aiohttp import web

HEADERS = (
    "content-type", "content-length", "user-agent", "x-request-id", "x-new-api-request-id",
    "x-oneapi-request-id",
    "x-correlation-id", "x-channel-id", "x-channel-name", "x-retry-chain", "x-token-name",
    "x-group", "x-native-format", "x-billing-source",
)
PATHS = {"/v1/chat/completions", "/v1/responses", "/v1/messages", "/v1/messages/count_tokens"}
STATE = web.RequestKey("tokmo.failure.capture") if hasattr(web, "RequestKey") else "tokmo.failure.capture"
EXACT = {"authorization", "proxyauthorization", "cookie", "setcookie", "token", "apikey",
         "xapikey", "xtokmocallerkey", "password", "credentials", "privatekey"}
ENDINGS = ("apikey", "accesstoken", "refreshtoken", "authtoken", "secret", "signature", "password")
DISK_LIMIT_BYTES = 12 << 30  # Each legacy listener has its own 12 GiB allocation.


def redact(value):
    if isinstance(value, dict):
        for key, child in value.items():
            name = key.lower().replace("-", "").replace("_", "")
            value[key] = "[redacted]" if name in EXACT or name.endswith(ENDINGS) else redact(child)
    elif isinstance(value, list):
        for i, child in enumerate(value):
            value[i] = redact(child)
    elif isinstance(value, str) and value.startswith(("http://", "https://")):
        value = re.split(r"[?#]", value, maxsplit=1)[0]
        if "@" in value.split("://", 1)[1].split("/", 1)[0]:
            return "[redacted URL credentials]"
    return value


def _size(name, default, lo, hi):
    n = int(os.environ.get("SHIM_EDGE_FAILURE_LOG_" + name, default))
    if not lo <= n <= hi:
        raise ValueError("invalid edge failure log size")
    return n


def _private(path):
    fd = os.open(path, os.O_CREAT | os.O_APPEND | os.O_WRONLY | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    info = os.fstat(fd)
    if not (stat.S_ISREG(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o600
            and info.st_uid == os.geteuid() and info.st_nlink == 1):
        os.close(fd)
        raise PermissionError("invalid edge failure log file access or owner")
    return os.fdopen(fd, "ab", buffering=0)


class Writer:
    def __init__(self, directory, node):
        self.dir = Path(directory)
        info = self.dir.lstat()
        if (not self.dir.is_absolute() or not stat.S_ISDIR(info.st_mode)
                or stat.S_IMODE(info.st_mode) != 0o700 or info.st_uid != os.geteuid()
                or not re.fullmatch(r"[A-Za-z0-9_.-]{1,64}", node)):
            raise PermissionError("invalid edge failure log directory or node")
        self.node = node
        self.body_cap = _size("BODY_MIB", 32, 1, 256) << 20
        self.mem_cap = _size("MEMORY_MIB", 64, 1, 1024) << 20
        self.file_cap = _size("FILE_MIB", 1536, 1, 12288) << 20
        self.backups = _size("BACKUPS", 7, 0, 31)
        if self.file_cap * (self.backups + 1) > DISK_LIMIT_BYTES:
            raise ValueError("failure log file size times (backups + 1) exceeds the edge 12 GiB allocation")
        self.jobs = queue.Queue(maxsize=64)
        self.lock = threading.Lock()
        self.used = 0
        self.last_warning = float("-inf")
        threading.Thread(target=self._run, name="edge-failure-log", daemon=True).start()

    def check_segments(self):
        allowed = {"failures.jsonl", *(f"failures.jsonl.{i}" for i in range(1, self.backups + 1))}
        for path in self.dir.glob("failures.jsonl*"):
            if path.name not in allowed:
                raise ValueError("existing failure log segments exceed retention; archive or remove them first")
            with _private(path) as segment:
                if os.fstat(segment.fileno()).st_size > self.file_cap:
                    raise ValueError("existing failure log segment exceeds size; archive or remove it first")

    def warn(self, kind):
        now = time.monotonic()
        with self.lock:
            if now - self.last_warning < 60:
                return
            self.last_warning = now
        print("[shim edge failure capture] " + kind, file=sys.stderr, flush=True)

    def reserve(self, n):
        with self.lock:
            if self.used + n > self.mem_cap:
                return False
            self.used += n
        return True

    def release(self, n):
        with self.lock:
            self.used -= n

    def _run(self):
        while True:
            case = self.jobs.get()
            try:
                self.write_case(case)
            except Exception:
                self.warn("write error; record dropped")
            finally:
                self.release(case.size)
                del case

    def write_case(self, case):
        record = case.record
        for name, raw in case.bodies.items():
            try:
                value = json.loads(raw)
                if name == "request" and not record.get("model") and isinstance(value, dict):
                    model = value.get("model")
                    if isinstance(model, str):
                        record["model"] = model[:512]
                record[name + "_body"] = value
                record[name + "_body_capture"] = "captured"
            except (ValueError, RecursionError, UnicodeError):
                record[name + "_body_capture"] = "invalid_or_non_json"
        self.append(redact(record))

    def append(self, record):
        def encode():
            return (json.dumps(record, ensure_ascii=True, allow_nan=False) + "\n").encode()
        try:
            line = encode()
        except ValueError:  # JSON written must be valid even after a nonstandard upstream reply.
            for name in ("request", "upstream", "response"):
                if name + "_body" in record:
                    record.pop(name + "_body")
                    record[name + "_body_capture"] = "invalid_or_non_json"
            line = encode()
        if len(line) > self.file_cap:
            for name in ("request", "upstream", "response"):
                if name + "_body" in record:
                    record.pop(name + "_body")
                    record[name + "_body_capture"] = "record_over_limit"
            line = encode()
        if len(line) > self.file_cap:
            raise ValueError("metadata exceeds failure log segment size")
        path = self.dir / "failures.jsonl"
        with _private(self.dir / "failures.lock") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.check_segments()
            with _private(path) as active:
                rotate = os.fstat(active.fileno()).st_size + len(line) > self.file_cap
            if rotate:
                for i in range(self.backups - 1, 0, -1):
                    old = self.dir / f"failures.jsonl.{i}"
                    if old.exists():
                        old.replace(self.dir / f"failures.jsonl.{i + 1}")
                if self.backups:
                    path.replace(self.dir / "failures.jsonl.1")
                else:
                    path.unlink()
            with _private(path) as active:
                end = os.fstat(active.fileno()).st_size
                try:
                    if active.write(line) != len(line):
                        raise OSError("short failure log write")
                except OSError:
                    os.ftruncate(active.fileno(), end)
                    raise


@functools.lru_cache(maxsize=1)
def _writer():
    try:
        return Writer(os.environ["SHIM_EDGE_FAILURE_LOG_DIR"], os.environ["SHIM_EDGE_FAILURE_LOG_NODE"])
    except (KeyError, ValueError, OSError) as error:
        print("[shim edge failure capture] configuration unavailable: " + type(error).__name__,
              file=sys.stderr, flush=True)
        return None


class Case:
    def __init__(self, request, layer, writer):
        self.writer = writer
        self.started = time.monotonic()
        self.bodies = {}
        self.size = 0
        headers = {name: [v[:512] for v in request.headers.getall(name, ())[:4]]
                   for name in HEADERS if name in request.headers}
        self.record = {"schema_version": 1, "node": writer.node, "layer": layer,
                       "method": request.method, "path": request.path, "source": request.remote,
                       "request_id": uuid.uuid4().hex, "request_headers": headers,
                       "request_body_capture": "not_read"}

    def body(self, name, raw, clipped=False):
        if name in self.bodies:
            return
        self.record[name + "_body_bytes"] = len(raw)
        if clipped or len(raw) > self.writer.body_cap:
            self.record[name + "_body_capture"] = "over_limit"
        elif self.writer.reserve(len(raw)):
            self.bodies[name] = raw
            self.size += len(raw)
        else:
            self.record[name + "_body_capture"] = "memory_limit"

    def finish(self, status, http_status):
        if status == 200:
            self.writer.release(self.size)
            return
        self.record.update(timestamp=datetime.now(timezone.utc).isoformat(), status=status,
                           http_status=http_status, duration_ms=int((time.monotonic()-self.started)*1000))
        try:
            self.writer.jobs.put_nowait(self)
        except queue.Full:
            self.writer.release(self.size)
            self.writer.warn("queue full; record dropped")


def body(request, name, raw, clipped=False):
    if (case := request.get(STATE)) is not None and isinstance(raw, (bytes, bytearray)):
        case.body(name, raw, clipped)


def fields(request, **values):
    if (case := request.get(STATE)) is not None:
        if values.get("upstream"):
            try:
                url = urlsplit(values["upstream"])
                # Never retain credentials, query or fragments from route configuration.
                values["upstream"] = url._replace(netloc=url.netloc.rsplit("@", 1)[-1], query="", fragment="").geturl()
            except ValueError:
                values["upstream"] = None
        case.record.update(values)


def upstream_headers(request, headers):
    for name in ("X-Request-Id", "X-Tokmo-Request-Id"):
        if rid := headers.get(name):
            fields(request, upstream_request_id=rid[:512])
            break


def wrap(layer):
    def decorate(handler):
        @functools.wraps(handler)
        async def captured(request):
            if (not os.environ.get("SHIM_EDGE_FAILURE_LOG_DIR") or request.method != "POST"
                    or request.path not in PATHS or (writer := _writer()) is None):
                return await handler(request)
            case = request[STATE] = Case(request, layer, writer)
            http = None
            status = 500
            try:
                response = await handler(request)
                http = response.status
                status = http
                if (rid := response.headers.get("X-Tokmo-Request-Id")):
                    case.record["request_id"] = rid[:512]
                if (rid := response.headers.get("X-Request-Id")):
                    case.record.setdefault("upstream_request_id", rid[:512])
                if status != 200:
                    body(request, "response", getattr(response, "body", None))
                return response
            except asyncio.CancelledError:
                status = 499
                raise
            except Exception as exc:
                case.record.setdefault("error_class", type(exc).__name__)
                if 400 <= getattr(exc, "status", 0) < 600:
                    http = status = exc.status
                raise
            finally:
                case.finish(case.record.pop("effective_status", status), case.record.pop("sent_status", http))
        return captured
    return decorate
