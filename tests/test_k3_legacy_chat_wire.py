"""Opt-in differential: real old HTTP/TLS handlers and Rust ingress -> loopback mock."""
from contextlib import ExitStack, contextmanager
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import time

import pytest

from test_ingress_candidate import CHAT, K3, PRO, candidate_ingress, fixture, request, run_cli, upstream


@contextmanager
def old_ingress(root, snapshot, tls, trust):
    src = snapshot / ("shim-tls" if tls else "shim")
    dest = root / ("old-tls" if tls else "old-http")
    dest.mkdir()
    pin = ("80c4b5e42496c324fbe5f5e02767640274a526220a51f8ea6999ec93d9dcce84" if tls else
           "52f9ab1afd4820d11c6e76cf6fa4d10fc2cc9f4098b8b241c5930eb1d6a2a3d0")
    assert hashlib.sha256((src / "shim.py").read_bytes()).hexdigest() == pin, "unexpected legacy handler"
    for name in ("shim.py", "responses_tools.py", "apply_patch_grammar.py"):
        shutil.copyfile(src / name, dest / name)
    shutil.copyfile(root / "legacy-rules.json", dest / "shim_rules.json")
    with ExitStack() as setup:
        ports = [setup.enter_context(socket.socket()) for _ in range(2)]
        for sock in ports:
            sock.bind(("127.0.0.1", 0))
        port, mgmt = [s.getsockname()[1] for s in ports]
    env = {"PATH": os.environ["PATH"], "SHIM_PORT": str(port), "SHIM_UPSTREAM": "http://127.0.0.1:1"}
    if tls:
        env.update(SHIM_TLS_BIND="127.0.0.1", SHIM_TLS_PORT=str(port), SHIM_MGMT_ADDR=f"127.0.0.1:{mgmt}",
                   SHIM_MGMT_ALLOW="127.0.0.1/32", SHIM_CALLERS=str(root / "candidate/callers.json"),
                   SHIM_RULES=str(dest / "shim_rules.json"), SHIM_TLS_CERT=str(root / "cert.pem"),
                   SHIM_TLS_KEY=str(root / "tls.key"), SHIM_LEDGER_DIR=str(dest / "ledger"))
    cmd = [sys.executable, "-B"] + (["shim.py"] if tls else ["-c", "import shim; from aiohttp import web; "
           "web.run_app(shim.app,host='127.0.0.1',port=shim.PORT,handler_cancellation=True,access_log=None)"])
    with (dest / "server.log").open("w+") as log:
        proc = subprocess.Popen(cmd, cwd=dest, env=env, stdout=log, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + 10
            while proc.poll() is None and time.monotonic() < deadline:
                try:
                    if request(port, "/shim_health", tls=trust if tls else None)[0] == 200:
                        break
                except OSError:
                    pass
                time.sleep(.025)
            else:
                log.seek(0)
                pytest.fail(log.read())
            yield port
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()


@pytest.mark.skipif(not (os.getenv("K3_LEGACY_SOURCE") and os.getenv("RUST_SHIM_BINARY")),
                    reason="requires local pre-delegation shim sources/rules and a native Rust build")
@pytest.mark.parametrize("tls", [False, True], ids=["plain", "tls"])
def test_standalone_chat_wire(tmp_path, tls):
    snapshot = Path(os.environ["K3_LEGACY_SOURCE"])
    with ExitStack() as stack:
        url, seen = upstream(stack)
        pro_url, pro_seen = upstream(stack)
        data = fixture()
        # Preserve the old model rules, replace every destination before starting either process.
        old = json.loads((snapshot / "shim/shim_rules.json").read_text())
        old.update(model_routes={K3: url, PRO: pro_url}, default_route="http://127.0.0.1:1")
        data["legacy-rules"] = old
        data["review"][K3]["destination"] = url
        data["base-rules"]["model_routes"] = dict.fromkeys(data["base-rules"]["model_routes"], pro_url)
        caller = data["old-callers"]["callers"]["existing-tls"]
        caller.update(listeners=["tls", "plain"], models=[K3, PRO], paths=[CHAT, "/v1/responses", "/v1/messages"])
        result = run_cli(tmp_path, data)
        assert result.returncode == 0, result.stderr
        plain, encrypted, trust = stack.enter_context(candidate_ingress(tmp_path))
        candidate = encrypted if tls else plain
        legacy = stack.enter_context(old_ingress(tmp_path, snapshot, tls, trust))
        ctx = trust if tls else None
        base = {"model": K3.upper(), "messages": [{"role": "developer", "content": "synthetic"}],
                "metadata": {"reasoning_effort": "untouched"}}

        def wire(port, fields):
            n = len(seen)
            status, _ = request(port, CHAT, "fixture-tls", {**base, **fields}, tls=ctx)
            assert status == 200 and len(seen) == n + 1 and seen[-1][0] == CHAT
            value = dict(seen[-1][1])
            assert value["model"] == K3
            if port == candidate:
                assert value.pop("cache_salt").startswith("v1.")  # intentional caller isolation
            return value

        template = lambda v: {"chat_template_kwargs": {"thinking_effort": v, "keep": 7}}
        public = lambda v: {"reasoning_effort": v}
        cases = [{}, {"temperature": 0, "top_p": .33}, {"temperature": None, "top_p": None},
                 {"thinking": {"type": "enabled"}}, {"thinking": {"type": "disabled"}, **public("max"), **template("high")},
                 {**template("none"), **public("xhigh")}, {**template("high"), **public("none")},
                 {**public("future"), "chat_template_kwargs": {"thinking": False, "keep": 7}},
                 {**public("max"), "chat_template_kwargs": {"enable_thinking": False, "thinking_effort": "max"}},
                 {**template("medium"), **public("low")}, {"thinking": "opaque"},
                 {"stream": False, "tools": [{"type": "function", "function": {"name": "lookup",
                  "parameters": {"type": "object", "properties": {"reasoning_effort": {"const": "medium"}}}}}],
                  "tool_choice": "auto", "messages": [{"role": "user", "content": [
                      {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}]}]}]
        for value in ["minimal", "none", "low", "medium", "high", "xhigh", "max", "LoW", "MEDIUM", "MAX"]:
            cases.extend((public(value), template(value)))
        for fields in cases:
            assert wire(candidate, fields) == wire(legacy, fields), fields

        for field in (public, template):
            for unsupported in ["typo", "", None, 3, True, [], {}]:
                fields = field(unsupported)
                # Old str(None).lower() was "none"; other unrecognized inputs used high.
                assert wire(legacy, fields) == wire(legacy, field("none" if unsupported is None else "high"))
                assert wire(candidate, fields) == wire(legacy, field("max"))

        n = len(seen)
        assert request(candidate, CHAT, "fixture-tls", {**base, **public("none"), "chat_template_kwargs": []}, tls=ctx)[0] == 400
        for path in ("/v1/responses", "/v1/messages"):
            assert request(candidate, path, "fixture-tls", base, tls=ctx)[0] == 404
        assert len(seen) == n and not pro_seen
