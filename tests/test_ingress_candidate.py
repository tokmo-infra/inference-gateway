"""Offline candidate prep: private temp files, synthetic policies, two distinct upstreams."""
from contextlib import ExitStack, closing, contextmanager
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import ssl
import stat
import subprocess
import sys
import threading
import time

import pytest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/prepare_ingress_candidate.py"
EXAMPLE = ROOT / "configs/ingress-candidate-review.example.json"
K3, PRO = "kimi-k3", "kimi-k3.1-pro"
CHAT, MODELS = "/v1/chat/completions", "/v1/models"


def digest(s):
    return hashlib.sha256(s.encode()).hexdigest()


def fixture():
    review = json.loads(EXAMPLE.read_text())
    base = json.loads((ROOT / "configs/backend-bindings.loopback.json").read_text())
    base["canonical_models"] = list(base["backend_bindings"])
    legacy = {"model_routes": {K3: review[K3]["destination"]}, "default_route": "http://127.0.0.1:29999"}
    legacy.update(sampling_defaults={"temperature": 1.0, "top_p": .95}, model_overrides={K3: {
        "effort_map": {"minimal": "low", "none": "__off", "low": "low", "medium": "high", "high": "high",
                       "xhigh": "max", "max": "max"}, "effort_default": "high", "effort_invalid_fallback": "high",
        "effort_passthrough": False, "thinking_off_kwarg": "thinking", "ctk_effort_key": "thinking_effort"}})
    old = {"auth_fail_status": 401, "callers": {
        "old-plain": {"key_sha256": [digest("fixture-plain")], "max_queue": 2, "max_pending": 3,
                      "max_concurrency": 1, "max_wait_s": .2, "max_body_bytes": 16384, "force_include_usage": True},
        "existing-tls": {"listeners": ["tls"], "src_cidrs": ["127.0.0.1/32"], "paths": [CHAT, MODELS],
                         "models": [PRO], "key_sha256": [digest("fixture-tls")]}, "unresolved": {}}}
    return {"base-rules": base, "legacy-rules": legacy, "old-callers": old, "review": review}


def run_cli(root, inputs):
    args = [sys.executable, str(SCRIPT), "--out-dir", str(root / "candidate")]
    for key, value in inputs.items():
        path = root / (key + ".json")
        path.write_text(value if isinstance(value, str) else json.dumps(value))
        args.extend(["--" + key, str(path)])
    before = {p: p.read_bytes() for p in root.glob("*.json")}
    result = subprocess.run(args, capture_output=True, text=True)
    assert before == {p: p.read_bytes() for p in before}
    return result


def generated(root, inputs):
    result = run_cli(root, inputs)
    assert result.returncode == 0, result.stderr
    assert "2 callers, 1 held" in result.stdout
    out = root / "candidate"
    assert stat.S_IMODE(out.stat().st_mode) == 0o700
    assert {p.name for p in out.iterdir()} == {"rules.json", "callers.json"}
    assert all(stat.S_IMODE(p.stat().st_mode) == 0o600 for p in out.iterdir())
    return tuple(json.loads((out / name).read_text()) for name in ("rules.json", "callers.json"))


def test_candidate_preserves_other_bindings_and_policies(tmp_path):
    data = fixture()
    pool = ["http://127.0.0.1:28003", "http://127.0.0.1:28004"]
    data["legacy-rules"]["model_routes"][K3] = data["review"][K3]["destination"] = pool
    rules, callers = generated(tmp_path, data)
    assert rules["model_routes"].pop(K3) == pool
    b = rules["backend_bindings"].pop(K3)
    assert b == {"id": K3, "target": "legacy", "model_family": "generic", "media_owner": "backend",
                 **{k: data["review"][K3][k] for k in ("namespace", "profile", "version", "endpoints", "responses_history")}}
    assert rules["canonical_models"].pop() == K3 and rules == data["base-rules"]
    old, reviewed = data["old-callers"]["callers"], data["review"]["callers"]
    assert callers == {"auth_fail_status": 401, "callers": {"existing-tls": old["existing-tls"],
        "old-plain": {**old["old-plain"], **reviewed["old-plain"]["complete"], "listeners": ["plain"]}}}
    assert run_cli(tmp_path, data).returncode != 0
    assert json.loads((tmp_path / "candidate/callers.json").read_text()) == callers


def test_reviewed_old_default_and_explicit_deny_lists(tmp_path):
    data = fixture()
    del data["base-rules"]["canonical_models"]
    del data["legacy-rules"]["model_routes"]
    data["legacy-rules"].update(canonical_models=[K3], default_route=data["review"][K3]["destination"])
    data["review"][K3]["route_source"] = "default_route"
    data["review"]["callers"]["old-plain"]["complete"].update(paths=[], models=[])
    rules, callers = generated(tmp_path, data)
    assert rules["model_routes"][K3] == data["legacy-rules"]["default_route"]
    assert "canonical_models" not in rules  # keep Rust's existing all-bound catalog
    assert callers["callers"]["old-plain"]["paths"] == callers["callers"]["old-plain"]["models"] == []


# Each mutation removes evidence, broadens authority, or conflicts with a known input.
@pytest.mark.parametrize("path,value", [
    (("review", "callers"), {}),
    (("review", "callers", "invented"), {"evidence": "from logs"}),
    (("review", "callers", "old-plain", "evidence"), ""),
    (("review", "callers", "old-plain", "complete", "paths"), None),
    (("review", "callers", "old-plain", "complete", "models"), None),
    (("review", "callers", "old-plain", "complete", "models"), ["deepseek-4.1-flash"]),
    (("review", "callers", "old-plain", "complete", "src_cidrs"), []),
    (("review", "callers", "old-plain", "complete", "listeners"), ["plain", "tls"]),
    (("review", "callers", "old-plain", "complete", "allow_keyless_src"), True),
    (("old-callers", "callers", "old-plain", "paths"), []),
    (("old-callers", "callers", "old-plain", "key_sha256"), []),
    (("old-callers", "callers", "old-plain", "key_sha256"), [digest("fixture-tls").upper()]),
    (("old-callers", "callers", "unresolved"), {"key_sha256": [digest("fixture-plain")]}),
    (("old-callers", "callers", "old-plain", "api_key"), "PRIVATE_KEY_SENTINEL"),
    (("old-callers", "callers", "existing-tls", "models"), None),
    (("review", K3, "evidence"), ""),
    (("review", K3, "profile"), ""),
    (("review", K3, "profile"), "unverified"),
    (("review", K3, "profile"), "official-first-v1"),
    (("review", K3, "profile"), "performance-default-v1"),
    (("review", K3, "namespace"), "kimi31-loopback"),
    (("review", K3, "destination"), "http://127.0.0.1:18001"),
    (("review", K3, "route_source"), "default_route"),
    (("review", K3, "responses_history"), None),
    (("review", K3, "endpoints"), []),
    (("review", K3, "endpoints"), ["chat/completions", "responses"]),
    (("review", K3, "endpoints"), ["messages"]),
    (("legacy-rules", "model_overrides", K3, "effort_default"), "max"),
    (("legacy-rules", "sampling_defaults", "top_p"), .8),
    (("legacy-rules", "developer_to_system_for"), [K3.upper()]),
    (("legacy-rules", "ua_overrides"), [{"set": {"temperature": .4}}]),
    (("legacy-rules", "force_thinking"), True),
    (("legacy-rules", "model_routes", PRO), "http://127.0.0.1:28003/"),
    (("legacy-rules", "model_alias"), {K3.upper(): PRO}),
    (("legacy-rules", "delegated_models"), [K3.upper()]),
    (("base-rules", "model_alias"), {PRO: K3}),
    (("base-rules", "model_routes", K3), "http://127.0.0.1:18001"),
    (("base-rules", "backend_bindings", K3), {"target": "router-contract"}),
    (("base-rules", "model_routes", PRO), "http://127.0.0.1:28003/"),
    (("legacy-rules",), {"canonical_models": [K3]}),
    (("old-callers",), '{"callers":{},"callers":{}}'),
])
def test_conflict_leaves_no_candidate(tmp_path, path, value):
    data = fixture()
    target = data
    for key in path[:-1]:
        target = target[key]
    target[path[-1]] = value
    result = run_cli(tmp_path, data)
    assert result.returncode and "candidate blocked:" in result.stderr
    assert "PRIVATE_KEY_SENTINEL" not in result.stderr + result.stdout
    assert digest("fixture-tls") not in (result.stdout + result.stderr).lower()
    assert not (tmp_path / "candidate").exists()


def test_ambiguous_keyless_principals_block(tmp_path):
    data = fixture()
    for name in ("old-plain", "unresolved"):
        data["old-callers"]["callers"][name] = {"src_cidrs": ["127.0.0.1/32"], "allow_keyless_src": True,
                                              "paths": [CHAT], "models": [K3]}
        data["review"]["callers"][name] = {"evidence": "synthetic review"}
    result = run_cli(tmp_path, data)
    assert result.returncode and "overlapping keyless" in result.stderr
    assert not (tmp_path / "candidate").exists()


class Echo(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        self.server.seen.append((self.path, body, self.headers))
        reply = json.dumps({"id": "chat-fixture", "model": body["model"], "choices": [
            {"index": 0, "message": {"role": "assistant", "content": "OK"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)


def upstream(stack):
    server = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), Echo))
    server.seen = []
    t = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": .05}, daemon=True)
    t.start()
    stack.callback(t.join)
    stack.callback(server.shutdown)
    return f"http://127.0.0.1:{server.server_port}", server.seen


def request(port, path, key=None, body=None, tls=None, **extra):
    headers = {"Content-Type": "application/json", **extra}
    if key:
        headers["Authorization"] = "Bearer " + key
    conn = (http.client.HTTPSConnection("127.0.0.1", port, context=tls, timeout=5) if tls else
            http.client.HTTPConnection("127.0.0.1", port, timeout=5))
    with closing(conn):
        conn.request("GET" if body is None else "POST", path, json.dumps(body) if body else None, headers)
        response = conn.getresponse()
        return response.status, response.read()


@contextmanager
def candidate_ingress(tmp_path, *, extra_env=None):
    with ExitStack() as stack:
        with ExitStack() as sockets:
            ports = []
            for _ in range(3):
                s = sockets.enter_context(socket.socket())
                s.bind(("127.0.0.1", 0))
                ports.append(s.getsockname()[1])
        plain, tls, mgmt = ports
        cert, key = tmp_path / "cert.pem", tmp_path / "tls.key"
        config = tmp_path / "openssl.cnf"
        config.write_text("[req]\nprompt=no\ndistinguished_name=dn\nx509_extensions=ext\n"
                          "[dn]\nCN=localhost\n[ext]\nsubjectAltName=IP:127.0.0.1\nbasicConstraints=CA:true\n")
        subprocess.run(["openssl", "req", "-config", str(config), "-x509", "-newkey", "rsa:2048", "-nodes",
                        "-days", "1", "-keyout", str(key), "-out", str(cert)], capture_output=True, check=True)
        trust = ssl.create_default_context(cafile=str(cert))
        binding_key = tmp_path / "binding-key"
        binding_key.write_bytes(b"fixture-only-binding-key" * 2)
        ledger = tmp_path / "ledger"
        ledger.mkdir(mode=0o700)
        env = {"PATH": os.environ["PATH"], "SHIM_HOST": "127.0.0.1", "SHIM_TLS_BIND": "127.0.0.1",
               "SHIM_PORT": str(plain), "SHIM_TLS_PORT": str(tls), "SHIM_MANAGEMENT_PORT": str(mgmt),
               "SHIM_RULES_PATH": str(tmp_path / "candidate/rules.json"), "SHIM_REQUIRE_UNIFIED_INGRESS": "1",
               "SHIM_INGRESS_CALLERS_PATH": str(tmp_path / "candidate/callers.json"),
               "SHIM_TLS_CERT": str(cert), "SHIM_TLS_KEY": str(key), "SHIM_BINDING_KEY_FILE": str(binding_key),
               "SHIM_BINDING_TENANT": "isolated-fixture", "SHIM_LEDGER_DIR": str(ledger),
               "SHIM_FAILURE_LOG_ENABLE": "0", "SHIM_RUNTIME_THREADS": "2"}
        log = stack.enter_context((tmp_path / "gateway.log").open("w+"))
        gateway = subprocess.Popen([os.environ["RUST_SHIM_BINARY"]], env={**env, **(extra_env or {})}, stdout=log, stderr=subprocess.STDOUT)
        try:
            until = time.monotonic() + 8
            while time.monotonic() < until and gateway.poll() is None:
                try:
                    if request(mgmt, "/shim_health")[0] == 200:
                        break
                except OSError:
                    time.sleep(.025)
            else:
                log.seek(0)
                pytest.fail(log.read())
            yield plain, tls, trust
        finally:
            if gateway.poll() is None:
                gateway.terminate()
                try:
                    gateway.wait(5)
                except subprocess.TimeoutExpired:
                    gateway.kill()
                    gateway.wait()


@pytest.mark.skipif(not os.getenv("RUST_SHIM_BINARY"), reason="set RUST_SHIM_BINARY for actual ingress wire test")
@pytest.mark.parametrize("keyless", [False, True])
def test_generated_candidate_on_rust_ingress(tmp_path, keyless):
    with ExitStack() as stack:
        k3_url, k3_seen = upstream(stack)
        pro_url, pro_seen = upstream(stack)
        data = fixture()
        data["legacy-rules"]["model_routes"][K3] = data["review"][K3]["destination"] = k3_url
        for model in data["base-rules"]["model_routes"]:
            data["base-rules"]["model_routes"][model] = pro_url
        data["old-callers"]["callers"]["old-plain"]["allow_keyless_src"] = keyless
        for name, listener, ip in (("tls-k3", "tls", "127.0.0.1"), ("different-peer", "plain", "192.0.2.1")):
            data["old-callers"]["callers"][name] = {"listeners": [listener], "paths": [CHAT], "models": [K3],
                "src_cidrs": [ip + "/32"], "key_sha256": [digest("fixture-" + name)]}
            data["review"]["callers"][name] = {"evidence": "synthetic inventory"}
        p = run_cli(tmp_path, data)
        assert p.returncode == 0, p.stderr
        plain, tls, trust = stack.enter_context(candidate_ingress(tmp_path))
        chat = {"model": K3.upper(), "messages": [{"role": "user", "content": "offline"}], "temperature": .3}
        plain_key, tls_key = "fixture-plain", "fixture-tls"
        code, catalog = request(plain, MODELS, plain_key)
        assert code == 200 and [m["id"] for m in json.loads(catalog)["data"]] == [K3]
        assert request(plain, CHAT, plain_key, {**chat, "model": PRO})[0] == 404
        assert request(plain, "/v1/responses", plain_key, chat)[0] == 404
        assert request(tls, CHAT, plain_key, chat, tls=trust)[0] == 403
        assert request(tls, CHAT, tls_key, chat, tls=trust)[0] == 404
        assert request(plain, CHAT, "unknown-fixture", chat)[0] == 401  # no keyless fallback
        assert request(plain, CHAT, "fixture-different-peer", chat, **{"X-Forwarded-For": "192.0.2.1"})[0] == 403
        if not keyless:
            assert request(plain, CHAT, None, chat)[0] == 401
        assert not k3_seen and not pro_seen
        for port, caller, ctx in ((plain, None if keyless else plain_key, None), (tls, "fixture-tls-k3", trust)):
            code, reply = request(port, CHAT, caller, chat, tls=ctx)
            assert code == 200 and json.loads(reply)["model"] == K3
        assert len(k3_seen) == 2 and not pro_seen
        for path, wire, headers in k3_seen:
            assert path == CHAT and wire["model"] == K3 and wire["temperature"] == .3
            assert wire["reasoning_effort"] == "high" and wire["top_p"] == .95
            assert "authorization" not in headers
        assert k3_seen[0][1]["cache_salt"] != k3_seen[1][1]["cache_salt"]
        code, reply = request(tls, CHAT, tls_key, {**chat, "model": PRO}, tls=trust)
        assert code == 200 and json.loads(reply)["model"] == PRO
        assert len(pro_seen) == 1 and pro_seen[0][1]["model"] == PRO and len(k3_seen) == 2


@pytest.mark.skipif(not os.getenv("RUST_SHIM_BINARY"), reason="set RUST_SHIM_BINARY")
def test_k3_chat_options_on_both_listeners(tmp_path):
    with ExitStack() as stack:
        url, seen = upstream(stack)
        data = fixture()
        data["legacy-rules"]["model_routes"][K3] = data["review"][K3]["destination"] = url
        data["old-callers"]["callers"]["existing-tls"].update(
            listeners=["tls", "plain"], models=[K3, PRO], paths=[CHAT, "/v1/responses", "/v1/messages"])
        result = run_cli(tmp_path, data)
        assert result.returncode == 0, result.stderr
        plain, tls, trust = stack.enter_context(candidate_ingress(tmp_path))
        base = dict(model=K3.upper(), messages=[dict(role="developer", content="synthetic")],
                    metadata=dict(reasoning_effort="untouched"), temperature=0, top_p=.33)
        for port, ctx in ((plain, None), (tls, trust)):
            for fields, expected in [
                (dict(reasoning_effort="future"), dict(reasoning_effort="max")),
                (dict(thinking={"type":"disabled"}, reasoning_effort="high"),
                 dict(chat_template_kwargs={"thinking":False})),
                (dict(chat_template_kwargs={"thinking_effort":"medium", "keep":7}),
                 dict(reasoning_effort="high", chat_template_kwargs={"thinking_effort":"high", "keep":7})),
            ]:
                before = len(seen)
                assert request(port, CHAT, "fixture-tls", {**base, **fields}, tls=ctx)[0] == 200
                assert len(seen) == before + 1
                wire = dict(seen[-1][1])
                assert wire.pop("cache_salt").startswith("v1.")
                assert wire == {**base, "model":K3, **expected}
            before = len(seen)
            bad = dict(base, reasoning_effort="none", chat_template_kwargs=[])
            assert request(port, CHAT, "fixture-tls", bad, tls=ctx)[0] == 400
            for path in ("/v1/responses", "/v1/messages"):
                assert request(port, path, "fixture-tls", base, tls=ctx)[0] == 404
            assert len(seen) == before
