"""Exercise the Rust media adapter with a local worker and upstream.

Run with RUST_SHIM_BINARY pointing to a compiled tokmo-gateway.
"""

import asyncio
import base64
from contextlib import asynccontextmanager
from dataclasses import dataclass
import io
import json
import os
from pathlib import Path
import random
import socket
import subprocess
import tempfile

import aiohttp
from aiohttp import web
from aiohttp.test_utils import TestServer
from imageio_ffmpeg import get_ffmpeg_exe
from PIL import Image
import pytest


CHAT = "/v1/chat/completions"
MODEL = "kimi-k3.1-pro"
WAIT = 3
QUIET = 0.25


@pytest.fixture
def rust_binary():
    binary = os.getenv("RUST_SHIM_BINARY")
    if not binary:
        pytest.skip("set RUST_SHIM_BINARY to the compiled Rust gateway")
    return Path(binary).resolve(strict=True)


@pytest.fixture
def mp4(tmp_path):
    path = tmp_path / "fixture.mp4"
    subprocess.run([
        get_ffmpeg_exe(), "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi",
        "-i", "color=c=blue:s=32x32:r=8", "-t", "0.5", "-c:v", "libx264", "-threads", "1",
        str(path),
    ], check=True, timeout=10)
    return path.read_bytes()


def picture(fmt, index, size):
    buffer = io.BytesIO()
    with Image.new("RGB", size, (40 * index, 60, 180)) as image:
        image.save(buffer, fmt)
    return buffer.getvalue()


def large_jpeg():
    size = (1200, 1000)
    pixels = random.Random(0).randbytes(size[0] * size[1] * 3)
    buffer = io.BytesIO()
    with Image.frombytes("RGB", size, pixels) as image:
        image.save(buffer, "JPEG", quality=95)
    data = buffer.getvalue()
    assert len(data) > 1024 * 1024
    return data


@dataclass(frozen=True)
class Job:
    mime: str
    source: bytes
    jpeg_result: bytes = b""

    @property
    def kind(self):
        return self.mime.split("/")[0]

    def part(self, converted=False):
        mime, data = self.mime, self.source
        if converted and self.jpeg_result:
            mime, data = "image/jpeg", self.jpeg_result
        field = self.kind + "_url"
        return {"type": field, field: {"url": f"data:{mime};base64,{base64.b64encode(data).decode('ascii')}"}}


def make_jobs(formats, video=None):
    jobs = []
    for i, fmt in enumerate(formats):
        if fmt == "MP4":
            jobs.append(Job("video/mp4", video))
        else:
            data = large_jpeg() if fmt == "large JPEG" else picture(fmt, i, (32, 32))
            mime = "image/" + fmt.split()[-1].lower()
            jobs.append(Job(mime, data, picture("JPEG", i, (24, 24))))
    return jobs


class GatedWorker:
    def __init__(self, jobs, errors):
        self.jobs = jobs
        self.errors = errors
        self.by_source = {job.source: i for i, job in enumerate(jobs)}
        self.uploads = asyncio.Queue()
        self.requested = [asyncio.Event() for _ in jobs]
        self.release = [asyncio.Event() for _ in jobs]
        self.sent = [asyncio.Event() for _ in jobs]
        self.app = web.Application(client_max_size=4 * 1024 * 1024)
        self.app.router.add_post("/{kind}/v1/jobs", self.upload)
        self.app.router.add_get("/{kind}/v1/jobs/{index}", self.result)
        # Large payloads first try the worker cache, which is empty here. The
        # unmatched lookup route returns 404 so they continue to the upload.

    async def upload(self, request):
        index = self.by_source[await request.read()]
        job = self.jobs[index]
        assert request.match_info["kind"] == job.kind
        assert request.headers["Content-Type"] == job.mime
        self.uploads.put_nowait(index)
        return web.json_response({"id": str(index)}, status=202)

    async def result(self, request):
        index = int(request.match_info["index"])
        job = self.jobs[index]
        assert request.match_info["kind"] == job.kind
        self.requested[index].set()
        await self.release[index].wait()
        if index in self.errors:
            status, code = self.errors[index]
            response = web.json_response({"error": code}, status=status)
        elif job.jpeg_result:
            response = web.Response(body=job.jpeg_result, content_type="image/jpeg")
        else:
            response = web.Response(status=204, headers={"X-Media-Type": job.mime})
        await response.prepare(request)
        await response.write_eof()
        self.sent[index].set()
        return response

    async def expect_pending(self, *indices):
        arrived = []
        for _ in indices:
            try:
                arrived.append(await asyncio.wait_for(self.uploads.get(), WAIT))
            except asyncio.TimeoutError:
                raise AssertionError(f"Expected pending uploads {indices}; received {arrived}") from None
        assert sorted(arrived) == sorted(indices)
        for i in indices:
            await asyncio.wait_for(self.requested[i].wait(), WAIT)

    async def expect_no_upload(self):
        try:
            unexpected = await asyncio.wait_for(self.uploads.get(), QUIET)
        except asyncio.TimeoutError:
            return
        pytest.fail(f"Job {unexpected} uploaded while an earlier batch was still pending")

    async def finish(self, index):
        self.release[index].set()
        await asyncio.wait_for(self.sent[index].wait(), WAIT)


@asynccontextmanager
async def gateway(binary, tmp_path, upstream, worker_socket):
    rules = tmp_path / "rules.json"
    rules.write_text(json.dumps({
        "model_routes": {MODEL: str(upstream.make_url("/")).rstrip("/")},
        "backend_bindings": {MODEL: {
            "target": "router-contract", "namespace": "parallel-images-test",
            "profile": "official-first-v1", "version": "1", "endpoints": ["chat/completions"],
            "media_owner": "worker", "router_media_disabled": True,
        }},
    }))
    key = tmp_path / "binding.key"
    key.write_bytes(b"k" * 32)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    # Do not inherit listener, upstream, history, or media configuration.
    env = {
        "SHIM_HOST": "127.0.0.1", "SHIM_PORT": str(port), "SHIM_WORKERS": "2",
        "SHIM_RULES_PATH": str(rules), "SHIM_BINDING_TENANT": "parallel-images-test",
        "SHIM_BINDING_KEY_FILE": str(key), "SHIM_MEDIA_ENABLE": "1",
        "SHIM_MEDIA_ENABLE_VIDEO": "1", "SHIM_MEDIA_SOCKET": str(worker_socket),
    }
    log_path = tmp_path / "gateway.log"
    with log_path.open("wb") as log:
        proc = await asyncio.create_subprocess_exec(str(binary), cwd=tmp_path, env=env,
                                                    stdout=log, stderr=log)
        try:
            async with aiohttp.ClientSession(base_url=f"http://127.0.0.1:{port}",
                                             timeout=aiohttp.ClientTimeout(total=15)) as client:
                for _ in range(250):
                    if proc.returncode is not None:
                        break
                    try:
                        async with client.get("/shim_health", timeout=0.2) as response:
                            assert (await response.json())["runtime"] == "rust"
                        break
                    except (aiohttp.ClientConnectionError, asyncio.TimeoutError):
                        await asyncio.sleep(0.02)
                else:
                    pytest.fail(f"Rust gateway did not start: {log_path.read_text()}")
                assert proc.returncode is None, log_path.read_text()
                yield client
        finally:
            if proc.returncode is None:
                proc.terminate()
                try:
                    await asyncio.wait_for(proc.wait(), 5)
                except asyncio.TimeoutError:
                    proc.kill()
                    await proc.wait()


def content(jobs, converted=False):
    return [{"type": "text", "text": "before"}, *(job.part(converted) for job in jobs),
            {"type": "text", "text": "after"}]


@asynccontextmanager
async def exchange(rust_binary, tmp_path, jobs, errors=None):
    wire = []

    async def backend(request):
        wire.append((await request.json())["messages"][0]["content"])
        return web.json_response({
            "id": "chatcmpl_fixture", "object": "chat.completion", "model": MODEL,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "OK"},
                         "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 2, "completion_tokens": 1, "total_tokens": 3},
        })

    worker = GatedWorker(jobs, errors or {})
    upstream = web.Application()
    upstream.router.add_post(CHAT, backend)
    runner = web.AppRunner(worker.app, handler_cancellation=True)
    with tempfile.TemporaryDirectory(dir="/tmp") as temp:
        sock = Path(temp) / "media.sock"
        await runner.setup()
        try:
            await web.UnixSite(runner, str(sock)).start()
            async with TestServer(upstream, host="127.0.0.1") as server:
                async with gateway(rust_binary, tmp_path, server, sock) as client:
                    async def send():
                        async with client.post(CHAT, json={
                            "model": MODEL, "stream": False, "max_tokens": 16,
                            "messages": [{"role": "user", "content": content(jobs)}],
                        }) as reply:
                            return reply.status, await reply.json()

                    request = asyncio.create_task(send())
                    try:
                        yield worker, wire, request
                    finally:
                        request.cancel()
                        await asyncio.gather(request, return_exceptions=True)
        finally:
            await runner.cleanup()


def test_small_jpegs_run_in_pairs_and_keep_wire_order(rust_binary, tmp_path):
    jobs = make_jobs(["JPEG"] * 5)

    async def run():
        async with exchange(rust_binary, tmp_path, jobs) as (worker, wire, request):
            await worker.expect_pending(0, 1)
            await worker.expect_no_upload()  # A third upload would exceed the pair size.
            await worker.finish(1)  # Return second before first; the wire must still be ordered.
            await worker.expect_no_upload()
            await worker.finish(0)
            await worker.expect_pending(2, 3)
            await worker.finish(3)
            await worker.finish(2)
            await worker.expect_pending(4)
            await worker.finish(4)
            status, body = await request
            assert status == 200, body
            assert wire == [content(jobs, converted=True)]
            assert worker.uploads.empty()

    asyncio.run(run())


@pytest.mark.parametrize("first_fails", [True, False], ids=["both-fail", "second-only"])
def test_pair_reports_first_error_in_input_order(rust_binary, tmp_path, first_fails):
    jobs = make_jobs(["JPEG"] * 3)
    errors = {1: (413, "media_too_large")}
    if first_fails:
        errors[0] = (400, "invalid_media")

    async def run():
        async with exchange(rust_binary, tmp_path, jobs, errors) as (worker, wire, request):
            await worker.expect_pending(0, 1)
            await worker.finish(1)
            done, _ = await asyncio.wait({request}, timeout=QUIET)
            assert not done, "The later error escaped before the first image finished"
            await worker.finish(0)
            status, body = await request
            reported = 0 if first_fails else 1
            expected_status, expected_code = errors[reported]
            assert status == expected_status, body
            assert body["error"]["code"] == expected_code
            assert body["error"]["param"] == f"messages[0].content[{reported + 1}]"
            assert not wire
            assert worker.uploads.empty()

    asyncio.run(run())


@pytest.mark.parametrize("formats", [
    ("JPEG", "PNG", "JPEG"),
    ("JPEG", "BMP", "BMP", "JPEG"),
    ("JPEG", "MP4", "JPEG"),
    ("JPEG", "large JPEG", "JPEG"),
], ids=["mixed-image-formats", "bmp", "video", "large-jpeg"])
def test_image_pairs_ignore_format_and_size_but_stop_at_video(rust_binary, tmp_path, request, formats):
    video = request.getfixturevalue("mp4") if "MP4" in formats else None
    jobs = make_jobs(formats, video)

    async def run():
        async with exchange(rust_binary, tmp_path, jobs) as (worker, wire, request):
            i = 0
            while i < len(jobs):
                pair = i + 1 < len(jobs) and jobs[i].kind == jobs[i + 1].kind == "image"
                indices = (i, i + 1) if pair else (i,)
                await worker.expect_pending(*indices)
                await worker.expect_no_upload()
                for index in reversed(indices):
                    await worker.finish(index)
                i += len(indices)
            status, body = await request
            assert status == 200, body
            assert wire == [content(jobs, converted=True)]
            assert worker.uploads.empty()

    asyncio.run(run())
