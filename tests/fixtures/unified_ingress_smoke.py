#!/usr/bin/env python3
"""Standalone loopback regression; no dependencies, routes or credentials from host."""
import argparse
import base64
import hashlib
from http.client import HTTPConnection, HTTPSConnection
import json
import os
import re
from pathlib import Path
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CHAT = "/v1/chat/completions"
RESPONSES = "/v1/responses"
DS = "deepseek-v4.1-flash-1017"
FLASH = "glm-5.3-flash"
KIMI = "kimi-k3.1-pro"
KEYS = {n: f"synthetic-only-channel-{n}-credential" for n in ("a", "b", "plain", "blocked")}


def event(value):
    return b"data: " + (value.encode() if isinstance(value, str) else json.dumps(value).encode()) + b"\n\n"


class Mock(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        v = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
        self.server.calls.append((self.path, dict((k.lower(), v) for k, v in self.headers.items()), v))
        try:
            self.respond(v)
        except (BrokenPipeError, ConnectionResetError):
            self.server.closed.set()

    def respond(self, v):
        if self.path == RESPONSES:
            return self.reply({"id":"resp_fixture", "status":"completed", "object":"response", "output":[{"role":"assistant", "type":"message", "content":[{"type":"output_text", "text":"OK"}]}],
                               "usage":{"input_tokens":9,"output_tokens":2,"total_tokens":11,"input_tokens_details":{"cached_tokens":3}}})
        usage = {"prompt_tokens":9,"completion_tokens":2,"total_tokens":11,"prompt_tokens_details":{"cached_tokens":3},"completion_tokens_details":{"reasoning_tokens":1}}
        fixture = (v.get("metadata") or {}).get("case")
        if fixture == "upstream-error":
            return self.reply({"error":{"message":"private upstream credential should never be echoed"}}, 400)
        if v.get("stream"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            base = {"id":"chat_fixture", "object":"chat.completion.chunk"}
            self.wfile.write(event({**base,"choices":[{"index":0,"delta":{"content":"first"},"finish_reason":None}]}))
            self.wfile.flush()
            if fixture == "interrupted":
                return
            if fixture in ("drain", "queued", "cancel"):
                assert self.server.release.wait(90), "fixture never released"
            if fixture == "cancel":
                self.wfile.write(event({**base,"choices":[{"index":0,"delta":{"content":"z" * 200000},"finish_reason":None}]}))
                return
            self.wfile.write(event({**base,"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}))
            self.wfile.write(event({**base,"choices":[],"usage":usage}) + event("[DONE]"))
            return
        self.reply({"id":"chat_fixture", "choices":[{"index":0,"message":{"content":"OK"},"finish_reason":"stop"}],"usage":usage})

    def reply(self, value, status=200):
        data = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("X-Shim-Route", "synthetic-internal-route")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def until(f, seconds=10):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        try:
            value = f()
            if value:
                return value
        except (OSError, json.JSONDecodeError):
            pass
        time.sleep(.04)
    raise AssertionError("fixture deadline expired")


def write(path, value):
    path.write_text(json.dumps(value))


def row(d, name, rid):
    for f in d.glob(name):
        with f.open() as lines:
            for line in lines:
                item = json.loads(line)
                if item.get("request_id", item.get("rid")) == rid:
                    return item
    return None


def worker_environment(binary, cwd):
    """Bind both the Worker and its -m shim_media.codec child to the same code."""
    version = subprocess.check_output([str(binary), "--version"], text=True).strip().split()
    if len(version) != 3 or version[0] != "tokmo-gateway":
        raise ValueError("unrecognized gateway version")
    if version[-1] == "development":
        source = Path(__file__).resolve().parents[2] / "src"
        if not all((source / "shim_media" / name).is_file() for name in ("__init__.py", "media_service.py", "codec.py")):
            raise ValueError("development smoke needs the checkout's src/shim_media")
    else:
        source = binary.parent / "smoke-media-worker.zip"
        if not source.is_file():
            raise ValueError("missing smoke-media-worker.zip: package the Worker at the gateway revision")
        checksum = source.with_suffix(".sha256")
        expected = hashlib.sha256(source.read_bytes()).hexdigest() + "  " + source.name
        if not checksum.is_file() or checksum.read_text().strip() != expected:
            raise ValueError("missing or mismatched Worker archive checksum")
        with zipfile.ZipFile(source) as z:
            manifest = json.loads(z.read("release.json"))
        if (not re.fullmatch(r"[0-9a-f]{40}", version[-1]) or manifest.get("revision") != version[-1]
                or manifest.get("gateway_sha256") != hashlib.sha256(binary.read_bytes()).hexdigest()):
            raise ValueError("gateway and bundled Worker do not match")
    env = dict(PATH=os.environ["PATH"], TMPDIR=str(cwd), PYTHONPATH=str(source),
               PYTHONNOUSERSITE="1", PYTHONDONTWRITEBYTECODE="1")
    # Probe using the very interpreter, cwd and import path used for both children.
    probe = """import importlib.util, sys
from pathlib import Path
root = Path(sys.argv[1]) / 'shim_media'
for name in ('media_service', 'codec', 'media_formats'):
    if Path(importlib.util.find_spec('shim_media.' + name).origin) != root / (name + '.py'):
        raise SystemExit('unexpected media module origin: ' + name)
"""
    subprocess.run([sys.executable, "-B", "-c", probe, str(source)], env=env, cwd=cwd, check=True)
    return env


def suite(binary, migrate, large=False, drain=0, log_failure=False, media_worker=False):
    with tempfile.TemporaryDirectory(prefix="shim-unified-") as tmp:
        root = Path(tmp)
        upstream = ThreadingHTTPServer(("127.0.0.1", 0), Mock)
        upstream.daemon_threads = True
        upstream.calls, upstream.release, upstream.closed = [], threading.Event(), threading.Event()
        serving = threading.Thread(target=upstream.serve_forever, daemon=True)
        serving.start()
        cert, key = root / "cert.pem", root / "tls.key"
        cnf = root / "openssl.cnf"
        cnf.write_text("[req]\nprompt=no\ndistinguished_name=dn\nx509_extensions=extensions\n[dn]\nCN=localhost\n[extensions]\nsubjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=critical,CA:true\nkeyUsage=critical,digitalSignature,keyEncipherment,keyCertSign\nextendedKeyUsage=serverAuth\n")
        subprocess.run(["openssl","req","-config",str(cnf),"-x509","-newkey","rsa:2048","-nodes","-days","1","-subj","/CN=localhost","-keyout",str(key),"-out",str(cert)], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        ctx = ssl.create_default_context(cafile=str(cert))
        sock = [socket.socket() for _ in range(3)]
        for s in sock:
            s.bind(("127.0.0.1", 0))
        plain, tls, mgmt = [s.getsockname()[1] for s in sock]
        for s in sock:
            s.close()
        failure_dir, ledger_dir = root / "failures", root / "usage"
        failure_dir.mkdir(mode=0o700) if not log_failure else failure_dir.touch()
        ledger_dir.mkdir(mode=0o750)
        reasons = root / "reasons"
        reasons.mkdir(mode=0o700)
        (root / "binding.key").write_bytes(b"b" * 32)
        (root / "cluster.key").write_bytes(b"c" * 32)
        url = f"http://127.0.0.1:{upstream.server_port}"
        def binding(target, namespace, **kwargs):
            return dict(target=target, version="1", profile=("official-first-v1" if namespace in ("kimi", "flash") else "fixture-v1"), namespace=namespace, endpoints=["chat/completions","responses"], **kwargs)
        rules = {"model_routes":{m:url for m in (DS,FLASH,KIMI)},"canonical_models":[DS,FLASH,KIMI],"model_alias":{"ds":DS},
                 "backend_bindings":{DS:binding("dynamo-contract","ds", session_affinity_header="X-Session-ID", measured_usage=True,responses_history="shim",history_store="shared"),
                    FLASH:binding("legacy","flash",responses_history="backend", responses_effort_in_template=True),
                    KIMI:binding("router-contract","kimi",responses_history="shim", history_store="shared", history_require_identity=True, router_media_disabled=True)}}
        write(root / "rules.json", rules)
        policy = lambda n, **extra: dict(key_sha256=[hashlib.sha256(KEYS[n].encode()).hexdigest()], src_cidrs=["127.0.0.1/32"], listeners=["tls","plain"][0:2], **extra)
        callers = {"a":policy("a", deepseek_large_media=True, max_concurrency=1, max_pending=2, max_queue=1, max_wait_s=.2, force_include_usage=True),
                   "b":policy("b", models=[DS, KIMI]), "plain":policy("plain"), "blocked":policy("blocked")}
        callers["plain"]["listeners"] = ["plain"]
        callers["blocked"]["src_cidrs"] = ["127.0.0.2/32"]
        write(root / "callers.json", {"callers":callers})
        env = {"PATH":os.environ["PATH"], "SHIM_REQUIRE_UNIFIED_INGRESS":"1", "SHIM_HOST":"127.0.0.1", "SHIM_PORT":str(plain), "SHIM_TLS_PORT":str(tls), "SHIM_MANAGEMENT_PORT":str(mgmt),
               "SHIM_RULES_PATH":str(root / "rules.json"),"SHIM_TLS_CERT":str(cert), "SHIM_TLS_KEY":str(key),"SHIM_INGRESS_CALLERS_PATH":str(root / "callers.json"),
               "SHIM_BINDING_KEY_FILE":str(root / "binding.key"),"SHIM_BINDING_TENANT":"offline-smoke","SHIM_HISTORY_ENABLE":"1","SHIM_HISTORY_IDENTITY":"bearer","SHIM_HISTORY_CLUSTER_KEY_FILE":str(root / "cluster.key"),
               "SHIM_FAILURE_LOG_DIR":str(failure_dir), "SHIM_FAILURE_REASON_DIR":str(reasons),
               "SHIM_FAILURE_LOG_NODE":os.environ.get("SHIM_TEST_NODE", "offline"), "SHIM_LEDGER_DIR":str(ledger_dir), "SHIM_RUNTIME_THREADS":"2", "SHIM_MAX_INFLIGHT":"8", "SHIM_SHUTDOWN_SECONDS":"1", "SHIM_REQUEST_MEMORY_MIB":"768"}
        logfile = (root / "gateway.log").open("w+")
        proc = None
        worker = None
        worker_root = None
        def conn(port):
            return (HTTPSConnection("127.0.0.1", port, timeout=100, context=ctx) if port == tls else HTTPConnection("127.0.0.1", port, timeout=100))
        def http(path, who="a", body=None, port=tls, headers=None, opened=False):
            client = conn(port)
            h = {"Content-Type":"application/json", **(headers or {})}
            if who:
                h["Authorization"] = "Bearer " + KEYS.get(who, who)
            try:
                client.request("GET" if body is None else "POST", path, headers=h, body=None if body is None else (body if isinstance(body, bytes) else json.dumps(body)))
                res = client.getresponse()
                if opened:
                    return client, res
                return res.status, res.getheader("X-Tokmo-Request-Id"), res.read()
            finally:
                if not opened:
                    client.close()
        def start(node, history):
            p = subprocess.Popen([str(binary)], env={**env, "SHIM_HISTORY_NODE":node, "SHIM_HISTORY_DIR":str(history)}, stdout=logfile, stderr=subprocess.STDOUT)
            try:
                until(lambda: http("/shim_health", port=mgmt)[0] == 200 if p.poll() is None else False, 5)
            except BaseException:
                if p.poll() is None:
                    p.kill(); p.wait()
                raise
            return p
        chat = lambda m=DS, **kw: {"model":m,"messages":[{"role":"user","content":"offline fixture"}],**kw}
        try:
            if media_worker:
                worker_root = tempfile.TemporaryDirectory(prefix="shim-media-", dir="/tmp")
                media_sock = Path(worker_root.name) / "m.sock"
                worker_env = worker_environment(binary, root)
                worker = subprocess.Popen([sys.executable, "-B", "-m", "shim_media.media_service", "--socket", str(media_sock), "--spool", str(root / "media-spool"), "--image-workers", "1", "--video-workers", "1"], env=worker_env, cwd=root, stdout=logfile, stderr=subprocess.STDOUT)
                until(media_sock.exists)
                env.update(SHIM_MEDIA_ENABLE="1", SHIM_MEDIA_SOCKET=str(media_sock), SHIM_REQUEST_MEMORY_MIB="2048")
            proc = start("test61", root / "old")
            status, rejected_id, rejected_body = http(CHAT, None, chat())
            assert status == 403
            if not log_failure:
                denied = until(lambda: row(failure_dir, "failures.jsonl*", rejected_id))
                assert denied["request_body_capture"] == "not_read"
                assert base64.b64decode(denied["response_body_b64"]) == rejected_body
                metrics = dict(line.split() for line in http("/metrics", port=mgmt)[2].decode().splitlines()
                               if line.startswith(("shim_failure_log_", "shim_failure_reason_")))
                assert int(metrics["shim_failure_log_max_bytes"]) + int(metrics["shim_failure_reason_max_bytes"]) == 8 << 30
                assert metrics["shim_failure_log_retention_seconds"] == metrics["shim_failure_reason_retention_seconds"] == "604800"
            status, rid, body = http("/v1/models", "wrong")
            assert status == 403
            if not log_failure:
                denied = until(lambda: row(failure_dir, "failures.jsonl*", rid))
                assert base64.b64decode(denied["response_body_b64"]) == body
            client, wrong_method = http(CHAT, opened=True)
            try:
                assert wrong_method.status == 405 and wrong_method.getheader("Allow") == "POST"
                rid = wrong_method.getheader("X-Tokmo-Request-Id")
                assert json.loads(wrong_method.read())["error"]["code"] == "method_not_allowed"
            finally:
                client.close()
            if not log_failure:
                logged = until(lambda: row(failure_dir, "failures.jsonl*", rid))
                assert logged["status"] == 405
                assert list(map(base64.b64decode, logged["response_headers_b64"]["allow"])) == [b"POST"]
            status, rid, body = http("/missing?literal=1")
            assert status == 404 and json.loads(body)["error"]["code"] == "path_not_allowed"
            if not log_failure:
                unmatched = until(lambda: row(failure_dir, "failures.jsonl*", rid))
                assert unmatched["request_uri"] == "/missing?literal=1" and unmatched["path"] == "(unmatched)"
            assert http(CHAT,"wrong",chat())[0] == 403
            assert http(CHAT,"plain",chat())[0] == 403
            assert http(CHAT,"blocked",chat(),headers={"X-Forwarded-For":"127.0.0.2"})[0] == 403
            assert http(CHAT,"plain",chat(),port=plain)[0] == 200
            client, tls_response = http(CHAT, "a", chat(), headers={"X-Data-Parallel-Rank":"999"}, opened=True)
            try:
                assert tls_response.status == 200
                assert tls_response.getheader("X-Shim-Route") is None
                assert tls_response.getheader("X-Shim-Applied") is None
                tls_response.read()
                assert "x-data-parallel-rank" not in upstream.calls[-1][1]
            finally:
                client.close()
            assert http("/metrics",port=plain)[0] == 404
            assert http("/v1/messages", body=chat())[0] == 404
            assert http("/v1/%63hat/completions",body=chat())[0] == 404
            assert http(CHAT,"b",chat(FLASH))[0] == 404
            assert FLASH not in http("/v1/models", "b")[2].decode()
            fake = {"X-Tokmo-Caller-Key":"fake","X-Tenant-ID":"fake","X-Shim-History-Tenant":"fake", "X-Session-ID":"same", "X-Dynamo-Session-ID":"fake", "Cookie":"private"}
            for who in ("a", "a", "b"):
                assert http(CHAT + "?discard=secret",who,chat(),headers=fake)[0] == 200
            calls = upstream.calls[-3:]
            prefixes = [h["x-tenant-id"] for _, h, _ in calls]
            sessions = [h["x-dynamo-session-id"] for _, h, _ in calls]
            assert prefixes[0] == prefixes[1] == prefixes[2] != "fake"
            assert sessions[0] == sessions[1] != sessions[2] and "fake" not in sessions
            assert all(path == CHAT and not set(h).intersection({"x-tokmo-caller-key","authorization","cookie","x-shim-history-tenant"}) for path,h,_ in calls)
            try_glm = http(CHAT,"a",chat(FLASH, reasoning_effort="none"))
            assert try_glm[0] == 200, try_glm
            assert upstream.calls[-1][2].get("chat_template_kwargs", {}).get("reasoning_effort") == "low", upstream.calls[-1][2]
            assert http(RESPONSES,"a",{"model":FLASH,"input":"offline","previous_response_id":"unproven-native"})[0] == 404
            for who in ("a", "b"):
                assert http(CHAT,who,chat(KIMI,cache_salt="same"))[0] == 200
            assert upstream.calls[-2][2]["cache_salt"] != upstream.calls[-1][2]["cache_salt"]
            status, rid, body = http(CHAT, "a", chat(stream=True))
            assert status == 200 and b"[DONE]" in body
            assert upstream.calls[-1][2]["stream_options"]["include_usage"] is True
            ok_rid = rid
            account = until(lambda: row(ledger_dir, "usage-*.jsonl", rid))
            assert (account["caller"], account["listener"], account["usage_src"], account["prompt"], account["cached"], account["completion"], account["reasoning"]) == ("a", "tls", "upstream", 9, 3, 2, 1), account
            status,rid,body = http(CHAT,"a",chat(stream=True,metadata={"case":"interrupted"}))
            assert status == 200 and b"first" in body and b"[DONE]" not in body
            if not log_failure:
                logged = until(lambda: row(failure_dir, "failures.jsonl*", rid))
                assert (logged["http_status"], logged["status"]) == (200,502), logged
                assert base64.b64decode(logged["response_body_b64"]) == body
                assert b"first" in base64.b64decode(logged["upstream_body_b64"])
                assert row(failure_dir, "failures.jsonl*", ok_rid) is None
                assert row(reasons, "failure-*.jsonl", ok_rid) is None
            else:
                assert b"shim_failure_log_unavailable 1" in http("/metrics", port=mgmt)[2]
            raw = json.dumps(chat(metadata={"case":"upstream-error","api_key":"raw-key",
                                            "url":"https://test.invalid/file?sig=raw"}), indent=2).encode()
            client = conn(tls)
            try:
                client.putrequest("POST", CHAT + "?raw=1")
                client.putheader("Authorization", "Bearer " + KEYS["a"])
                client.putheader("Cookie", "raw-cookie")
                client.putheader("X-Duplicate", "first")
                client.putheader("X-Duplicate", b"\xff")
                client.putheader("X-New-Api-Request-Id", "outer-offline-1")
                client.putheader("Content-Type", "application/json")
                client.putheader("Content-Length", str(len(raw)))
                client.endheaders(raw)
                response = client.getresponse()
                status, rid, body = response.status, response.getheader("X-Tokmo-Request-Id"), response.read()
            finally:
                client.close()
            assert status == 400 and b"credential" not in body
            if not log_failure:
                logged = until(lambda: row(failure_dir, "failures.jsonl*", rid))
                assert logged["node"] == os.environ.get("SHIM_TEST_NODE", "offline")
                assert logged["request_uri"] == CHAT + "?raw=1"
                assert base64.b64decode(logged["request_body_b64"]) == raw
                assert base64.b64decode(logged["response_body_b64"]) == body
                assert base64.b64decode(logged["upstream_body_b64"]) == json.dumps(
                    {"error":{"message":"private upstream credential should never be echoed"}}).encode()
                h = logged["request_headers_b64"]
                assert list(map(base64.b64decode, h["x-duplicate"])) == [b"first", b"\xff"]
                assert base64.b64decode(h["cookie"][0]) == b"raw-cookie"
                assert base64.b64decode(h["authorization"][0]) == ("Bearer " + KEYS["a"]).encode()
                summary = until(lambda: row(reasons, "failure-*.jsonl", rid))
                assert summary["correlation_ids"]["x-new-api-request-id"] == "outer-offline-1"
                assert (failure_dir / "failures.jsonl").stat().st_mode & 0o777 == 0o600
                malformed = b'{ "key" : "\xff"'
                status, malformed_id, malformed_body = http(CHAT, "a", malformed)
                assert status == 400
                bad = until(lambda: row(failure_dir, "failures.jsonl*", malformed_id))
                assert base64.b64decode(bad["request_body_b64"]) == malformed
                assert base64.b64decode(bad["response_body_b64"]) == malformed_body
            if large:
                too_large = str(16 * 1024**2 + 1)
                assert http(CHAT,"b",b"",headers={"Content-Length":too_large})[0] == 413
                request = chat(messages=[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64," + "A" * (33 * 1024**2)}}]}], metadata={"api_key":"scrub"})
                status,rid,_ = http(CHAT,"a",request)
                assert status != 200
                logged = until(lambda: row(failure_dir, "failures.jsonl*", rid), 25)
                assert logged["request_body_capture"] == "captured"
                assert hashlib.sha256(base64.b64decode(logged["request_body_b64"])).hexdigest() == hashlib.sha256(json.dumps(request).encode()).hexdigest()
            if media_worker:
                from io import BytesIO
                from PIL import Image
                with BytesIO() as png:
                    Image.new("L", (8192, 8192), 128).save(png, format="PNG", compress_level=0)
                    assert 40 * 1024**2 < png.tell() < 128 * 1024**2
                    source_bytes = png.tell()
                    data_url = "data:image/png;base64," + base64.b64encode(png.getbuffer()).decode("ascii")
                message = [{"role":"user","content":[{"type":"image_url","image_url":{"url":data_url}}]}]
                # An ordinary TLS caller is rejected at admission; don't upload a
                # large body after the server has already rejected its length.
                # Also exercise the ordinary source cap on the actual Unix worker.
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as uds:
                    uds.settimeout(5)
                    uds.connect(str(media_sock))
                    uds.sendall(("POST /image/v1/jobs HTTP/1.1\r\nHost: localhost\r\n"
                                 "Content-Type: image/png\r\nX-Media-Profile: default\r\n"
                                 f"X-Media-Scope: {'0' * 64}\r\nContent-Length: {40 * 1024**2 + 1}\r\n\r\n").encode())
                    from http.client import HTTPResponse
                    reply = HTTPResponse(uds); reply.begin()
                    assert reply.status == 413 and json.loads(reply.read())["error"] == "media_too_large"
                print("ordinary Worker image: 40 MiB + 1 byte declared, rejected (413 media_too_large)", flush=True)
                count = len(upstream.calls)
                status,_,body = http(CHAT,"b",b"",headers={"Content-Length": str(16 * 1024**2 + 1)})
                assert status == 413 and json.loads(body)["error"]["code"] == "request_too_large" and len(upstream.calls) == count
                print("ordinary TLS caller: 16 MiB + 1 byte declared, rejected (413 request_too_large), no upstream dispatch", flush=True)
                for port in (tls, plain):
                    before = len(upstream.calls)
                    status,_,body = http(CHAT,"a",chat(messages=message),port=port)
                    assert status == 200, (status, json.loads(body)["error"]["code"])
                    assert len(upstream.calls) == before + 1
                    wire = upstream.calls[-1][2]["messages"][0]["content"][0]["image_url"]["url"]
                    compressed = base64.b64decode(wire.split(",",1)[1], validate=True)
                    assert wire != data_url and len(compressed) <= 4 * 1024**2
                    with Image.open(BytesIO(compressed)) as img:
                        assert 0 < img.width < 8192 and 0 < img.height < 8192
                        print(f"DeepSeek {'TLS' if port == tls else 'HTTP'}: 200; input={source_bytes} bytes 8192x8192; normalized={len(compressed)} bytes {img.width}x{img.height}; one upstream dispatch", flush=True)
            status,rid,body = http(RESPONSES,"a",{"model":DS,"input":"offline history"})
            assert status == 200, body
            old_id = json.loads(body)["id"]
            assert old_id.startswith("resp_shim_test61_")
            assert http(RESPONSES,"b",{"model":DS,"input":"forbidden","previous_response_id":old_id})[0] == 404
            proc.terminate(); assert proc.wait(10) == 0
            proc = start("test62", root / "new")
            proc.terminate(); assert proc.wait(10) == 0
            import sqlite3
            with sqlite3.connect(root / "old" / "responses.sqlite3") as db:
                old_scope = db.execute("SELECT scope FROM sessions WHERE root=?", (old_id.split("_")[3],)).fetchone()[0]
            manifest = root / "manifest.json"
            entry = {"owner":"test61","root":old_id.split("_")[3],"old_scope":old_scope,"model":DS,"caller":"a","evidence":"synthetic issued-ID provenance"}
            write(manifest, [entry])
            args = [sys.executable,str(migrate),"--source",str(root/"old"),"--destination",str(root/"new"),"--manifest",str(manifest),"--rules",str(root/"rules.json"),"--callers",str(root/"callers.json"),"--binding-key",str(root/"binding.key"),"--cluster-key",str(root/"cluster.key"),"--deployment","offline-smoke"]
            assert json.loads(subprocess.check_output(args))["roots"] == 1
            assert subprocess.run(args, capture_output=True).returncode != 0
            proc = start("test62", root / "new")
            assert http(RESPONSES,"b",{"model":DS,"input":"forbidden","previous_response_id":old_id})[0] == 404
            code,_,body = http(RESPONSES,"a",{"model":DS,"input":"continuation","previous_response_id":old_id})
            assert code == 200 and json.loads(body)["id"].startswith("resp_shim_test61_"), body
            assert "offline history" in json.dumps(upstream.calls[-1][2]["input"])
            code,_,body = http(RESPONSES,"a",{"model":KIMI,"input":"K31 caller history"})
            assert code == 200 and json.loads(body)["store"] is True, body
            kimi_id = json.loads(body)["id"]
            assert http(RESPONSES,"b",{"model":KIMI,"input":"forbidden","previous_response_id":kimi_id})[0] == 404
            assert http(RESPONSES,"a",{"model":KIMI,"input":"continue","previous_response_id":kimi_id})[0] == 200
            assert "K31 caller history" in json.dumps(upstream.calls[-1][2]["input"])
            code,_,body = http(RESPONSES,"a",{"model":DS,"input":"new root"})
            assert code == 200 and json.loads(body)["id"].startswith("resp_shim_test62_")
            client, response = http(CHAT,"a",chat(stream=True,metadata={"case":"queued"}),opened=True)
            assert b"first" in response.readline()
            assert http(CHAT,"a",chat())[0] == 429
            assert http(CHAT,"b",chat())[0] == 200
            upstream.release.set()
            assert b"[DONE]" in response.read(); client.close()
            upstream.release.clear()
            client,response = http(CHAT,"a",chat(stream=True,metadata={"case":"drain"}),opened=True)
            assert b"first" in response.readline()
            proc.terminate(); time.sleep(drain or 1.2)
            assert proc.poll() is None
            upstream.release.set()
            assert b"[DONE]" in response.read(); client.close()
            assert proc.wait(10) == 0
        except BaseException:
            logfile.seek(0)
            print(logfile.read()[-5000:], file=sys.stderr)
            raise
        finally:
            upstream.release.set()
            if proc is not None and proc.poll() is None:
                proc.kill(); proc.wait()
            if worker is not None and worker.poll() is None:
                worker.terminate()
                try:
                    worker.wait(10)
                except subprocess.TimeoutExpired:
                    worker.kill(); worker.wait()
            if worker_root:
                worker_root.cleanup()
            upstream.shutdown(); upstream.server_close(); serving.join(); logfile.close()


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=lambda v: Path(v).resolve())
    p.add_argument("migration_script", type=lambda v: Path(v).resolve())
    p.add_argument("--large", action="store_true")
    p.add_argument("--drain", type=float, default=0)
    p.add_argument("--log-failure", action="store_true")
    p.add_argument("--media-worker", action="store_true")
    a = p.parse_args()
    suite(a.binary,a.migration_script,large=a.large,drain=a.drain,log_failure=a.log_failure,media_worker=a.media_worker)
    if a.media_worker:
        print("8192×8192 PNG over HTTP and TLS through isolated Unix media worker: PASS", flush=True)
    print("isolated Rust HTTP/TLS auth, scopes, history import and resume, ledger, failure capture, and SSE drain: PASS", flush=True)
