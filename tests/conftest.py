"""Opt-in backends always bind loopback and use synthetic engine data."""
import hashlib
import json
import importlib.util
import io
import os
from pathlib import Path
import shutil
import subprocess
import time

import pytest


@pytest.fixture(scope="session")
def dynamo_http(tmp_path_factory):
    source = os.environ.get("DYNAMO_SOURCE")
    if not source:
        pytest.skip("set DYNAMO_SOURCE to the pinned CPU-buildable checkout")
    source = Path(source).resolve()
    root = tmp_path_factory.mktemp("dynamo-http")
    target = source / "lib/llm/tests/shim_external_http.rs"
    if target.exists():
        pytest.fail(f"refusing to overwrite existing test target: {target}")
    shutil.copyfile(Path(__file__).with_name("dynamo_http_server.rs"), target)
    (root / "case.json").write_text("{}")
    env = {**os.environ, "SHIM_LOOPBACK_DIR": str(root),
           "DYN_HTTP_GRACEFUL_SHUTDOWN_TIMEOUT_SECS": "0"}
    env.pop("DYN_DISABLE_FRONTEND_NVEXT", None)
    with (root / "server.log").open("w") as log:
        proc = None
        try:
            proc = subprocess.Popen(["cargo", "test", "--locked", "-p", "dynamo-llm",
                "--no-default-features", "--test", "shim_external_http", "--", "--ignored",
                "--nocapture"], cwd=source, env=env, stdout=log, stderr=subprocess.STDOUT)
            deadline = time.monotonic() + 300
            while not (root / "ready.json").exists():
                if proc.poll() is not None or time.monotonic() > deadline:
                    pytest.fail((root / "server.log").read_text()[-8000:])
                time.sleep(.05)
            yield {"url": json.loads((root / "ready.json").read_text())["url"], "root": root}
        finally:
            (root / "stop").touch()
            try:
                if proc is not None:
                    try:
                        proc.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        proc.terminate()
                        proc.wait(timeout=10)
            finally:
                target.unlink()


@pytest.fixture(scope="module")
def router_http():
    source, binary = os.getenv("VLLM_ROUTER_SOURCE"), os.getenv("VLLM_ROUTER_BINARY")
    if not source and not binary:
        pytest.skip("set VLLM_ROUTER_SOURCE and VLLM_ROUTER_BINARY to the pinned Router")
    if not source or not binary:
        pytest.fail("set both VLLM_ROUTER_SOURCE and VLLM_ROUTER_BINARY from the same Router build")
    path = Path(source) / "tests/mooncake_dialogue_test.py"
    pin = "621b7304a5b5454d6c2978d448b7e1c3a70bacba"
    # Also support unpacked source archives, which have no .git metadata.
    if hashlib.sha256(path.read_bytes()).hexdigest() != "bf8355ec918a904288bcb42cbed72e566401b46536893c9f9dd5ab8cfedb0d5d":
        pytest.fail(f"Wrong Mooncake worker fixture: use VLLM_ROUTER_SOURCE from {pin} ({path})")
    spec = importlib.util.spec_from_file_location("router_http_fixture", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    original = module.Worker

    class Worker(original):
        def reply(self, value, status=200):
            usage = value.get("usage")
            if status == 200 and usage is not None and "input_tokens" in usage:
                usage["output_tokens"] = 1
                if value.get("object") == "response":
                    usage["total_tokens"] = usage["input_tokens"] + 1
            super().reply(value, status)

        def do_POST(self):
            raw = self.rfile.read(int(self.headers["Content-Length"]))
            body = json.loads(raw)
            stream_failure = (body.get('metadata') or {}).get('fixture_stream')
            if body.get('stream') and stream_failure:
                self.server.calls.append((self.server.role, self.server.server_port,
                                          self.path, body, self.headers))
                if self.path == module.CHAT:
                    live = {'choices': [{'index': 0, 'delta': {'content': '中文'}, 'finish_reason': None}]}
                    terminal = '[DONE]'
                elif self.path == module.RESPONSES:
                    live = {'type': 'response.output_text.delta', 'delta': '中文'}
                    terminal = {'type': 'response.completed', 'response': {'status': 'in_progress'}}
                else:
                    live = {'type': 'message_start', 'message': {'content': [], 'usage': module.USAGE}}
                    terminal = {'type': 'message_stop'}
                frames = [live] if stream_failure == 'eof' else [live, terminal]
                raw = b''.join(('data: ' + (item if isinstance(item, str) else json.dumps(item,
                    ensure_ascii=False)) + '\r\n\r\n').encode() for item in frames)
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.end_headers()
                for i in range(0, len(raw), 7):
                    self.wfile.write(raw[i:i + 7])
                    self.wfile.flush()
                return
            failure = (body.get("metadata") or {}).get("fixture_error")
            if failure:
                self.server.calls.append((self.server.role, self.server.server_port,
                                          self.path, body, self.headers))
                errors = {
                    "media": (400, "Request decoded media exceeds VLLM_MAX_MEDIA_REQUEST_DECODE_BYTES=715827880 (716467400 bytes).", None),
                    "context": (400, "This model's maximum context length is 1048576 tokens. However, your messages resulted in 5980349 tokens.", "messages"),
                    "tool": (400, "vLLM Kimi tool_call_id does not match an assistant tool call at http://127.0.0.1/private", "messages"),
                }
                status, message, param = errors[failure]
                self.reply({"error": {"type": "invalid_request_error", "message": message, "param": param}}, status)
                return
            if body.get("stream") and self.path in (module.MESSAGES, module.CHAT):
                self.server.calls.append((self.server.role, self.server.server_port, self.path, body, self.headers))
                if self.path == module.MESSAGES:
                    usage = {**module.USAGE, "output_tokens": 1}
                    events = [("message_start", {"type": "message_start", "message": {
                        "id": "msg_fixture", "type": "message", "role": "assistant", "model": module.MODEL,
                        "content": [], "stop_reason": None, "usage": usage}}),
                        ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                        ("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "OK"}}),
                        ("content_block_stop", {"type": "content_block_stop", "index": 0}),
                        ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": usage}),
                        ("message_stop", {"type": "message_stop"})]
                else:
                    frame = {"id": "chatcmpl_fixture", "object": "chat.completion.chunk", "created": 1, "model": module.MODEL}
                    events = [("", {**frame, "choices": [{"index": 0, "delta": {"content": "OK"}, "finish_reason": None}]}),
                              ("", {**frame, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})]
                    if (body.get("stream_options") or {}).get("include_usage") is True:
                        events.append(("", {**frame, "choices": [], "usage": {"prompt_tokens": 25,
                            "completion_tokens": 1, "total_tokens": 26,
                            "prompt_tokens_details": {"cached_tokens": 17, "cache_write_tokens": 3}}}))
                raw = b"".join(((f"event: {name}\r\n" if name else "") +
                    f"data: {json.dumps(event)}\r\n\r\n").encode() for name, event in events)
                if self.path == module.CHAT:
                    raw += b"data: [DONE]\r\n\r\n"
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                for i in range(0, len(raw), 19):
                    self.wfile.write(raw[i:i + 19])
                    self.wfile.flush()
                return
            self.rfile = io.BytesIO(raw)
            super().do_POST()

    module.Worker = Worker
    module.MODEL = "kimi-k3.1-pro"
    with pytest.MonkeyPatch.context() as env:
        env.setenv("VLLM_ROUTER_K31_MEDIA_WORKERS", "0")
        env.setenv("VLLM_ROUTER_DS41_IMAGE_WORKERS", "0")
        cls = module.MooncakeDialogueTest
        try:
            cls.setUpClass()
            # The Router's package version does not distinguish incompatible builds.
            # Probe the actual binary directly before attributing failures to Shim.
            harness = cls()
            for path, body in ((module.RESPONSES, {"input": "ping", "store": False, "max_output_tokens": 16}),
                               (module.MESSAGES, {"messages": [module.user("ping")], "max_tokens": 16})):
                start = len(cls.calls)
                status, _ = harness.post(path, body)
                roles = [call[0] for call in cls.calls[start:]]
                if status != 200 or roles != ["P", "D"]:
                    pytest.fail(f"Router contract preflight: {path} returned {status}, workers={roles}; "
                                f"build VLLM_ROUTER_BINARY from {pin} (got {binary})")
            start = len(cls.calls)
            status, raw = harness.post(module.RESPONSES, {"input": "ping", "store": False, "max_output_tokens": 16,
                "metadata": {"fixture_prefill_failure": {"status": "failed"}}})
            roles = [call[0] for call in cls.calls[start:]]
            if status != 503 or roles != ["P"] or json.loads(raw).get("error", {}).get("code") != "prefill_aborted":
                pytest.fail(f"Router contract preflight: aborted prefill returned {status}, workers={roles}; "
                            f"build VLLM_ROUTER_BINARY from {pin} (got {binary})")
            cls.calls.clear()
            yield cls
        finally:
            cls.doClassCleanups()


@pytest.fixture
def rust_environment(tmp_path, monkeypatch):
    if not os.getenv('RUST_SHIM_BINARY'):
        pytest.skip('set RUST_SHIM_BINARY to the compiled Rust gateway')
    key = tmp_path / 'binding.key'
    key.write_bytes(b'k' * 32)
    monkeypatch.setenv('SHIM_BINDING_KEY_FILE', str(key))
    monkeypatch.setenv('SHIM_BINDING_TENANT', 'test-tenant')
