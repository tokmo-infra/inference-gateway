"""Real Rust HTTP/HTTPS peer regression with synthetic K31 output, no GPU or credentials.

Run: python3 tests/fixtures/kimi_history_smoke.py PATH_TO_GATEWAY
"""
import contextlib
import hashlib
import hmac
import http.server
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

MODEL = "kimi-k3.1-pro"
KEY = b"synthetic-history-identity-key-0001"
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))

def identity(caller):
    return {"X-Shim-History-Tenant": caller, "X-Shim-History-Proof": hmac.new(
        KEY, b"shim-history-tenant/v1\0" + caller.encode(), hashlib.sha256).hexdigest()}

def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]

def call(base, body, caller="alice", headers=None):
    request = urllib.request.Request(base + "/v1/responses", json.dumps(body).encode(),
        {"Content-Type": "application/json", **(identity(caller) if caller else {}), **(headers or {})})
    try:
        with HTTP.open(request, timeout=10) as response:
            raw = response.read().decode()
            if body.get("stream"):
                events = [json.loads(line[5:]) for line in raw.splitlines() if line.startswith("data:")]
                return response.status, events
            return response.status, json.loads(raw)
    except urllib.error.HTTPError as error:
        return error.code, json.loads(error.read())

class Backend(http.server.BaseHTTPRequestHandler):
    calls = []
    def log_message(self, *args):
        pass
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.calls.append((body, dict(self.headers)))
        assert body["store"] is False and "previous_response_id" not in body
        assert not any(k.lower().startswith("x-shim-history-") for k in self.headers)
        if body.get("tools") and not any(item.get("type") == "function_call_output" for item in body["input"]):
            output = [{"type": "function_call", "id": "fc_synthetic", "call_id": "call_synthetic",
                       "name": "lookup", "arguments": '{"key":"CEDAR"}', "status": "completed"}]
        else:
            output = [{"type": "message", "id": "msg_synthetic", "role": "assistant", "status": "completed",
                       "content": [{"type": "output_text", "text": "CEDAR", "annotations": []}]}]
        value = {"id": "resp_native_synthetic", "object": "response", "created_at": 1,
                 "model": MODEL, "status": "completed", "output": output, "store": False,
                 "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12,
                           "input_tokens_details": {"cached_tokens": 4}}}
        if body.get("stream"):
            events = [{"type": "response.created", "response": {**value, "status": "in_progress", "output": []}},
                      {"type": "response.completed", "response": value}]
            raw = "".join("event: " + e["type"] + "\ndata: " + json.dumps(e) + "\n\n" for e in events).encode()
        else:
            raw = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream" if body.get("stream") else "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

def main(binary):
    checks = []
    with tempfile.TemporaryDirectory(prefix="k31-history-") as directory, contextlib.ExitStack() as stack:
        root = Path(directory)
        (root / "identity.key").write_bytes(KEY)
        (root / "cluster.key").write_bytes(b"synthetic-cluster-key-00000000001")
        (root / "binding.key").write_bytes(b"synthetic-binding-key-00000000001")
        def openssl(*args):
            subprocess.run(["openssl", *args], cwd=root, check=True,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", "/CN=History fixture CA", "-addext", "basicConstraints=critical,CA:TRUE",
            "-keyout", "ca.key", "-out", "ca.crt")
        openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
            "-keyout", "tls.key", "-out", "tls.csr")
        (root / "extensions").write_text("basicConstraints=critical,CA:FALSE\n"
            "subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n")
        openssl("x509", "-req", "-in", "tls.csr", "-CA", "ca.crt", "-CAkey", "ca.key",
            "-CAcreateserial", "-days", "1", "-extfile", "extensions", "-out", "tls.crt")
        backend = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Backend)
        threading.Thread(target=backend.serve_forever, daemon=True).start()
        stack.callback(backend.server_close)
        stack.callback(backend.shutdown)
        ports = [port() for _ in range(4)]
        rules = {"model_routes": {MODEL: "http://127.0.0.1:" + str(backend.server_port)},
                 "backend_bindings": {MODEL: {"target": "router-contract", "profile": "official-first-v1",
                    "version": "test", "namespace": "test", "endpoints": ["responses"],
                    "media_owner": "worker", "router_media_disabled": True, "responses_history": "shim",
                    "history_store": "shared", "history_require_identity": True}}}
        (root / "rules.json").write_text(json.dumps(rules))
        processes = {}
        bases = ["http://127.0.0.1:" + str(p) for p in ports[:2]]
        def stop(index):
            process = processes.pop(index, None)
            if process:
                process.terminate()
                process.wait(timeout=15)
        def start(index):
            env = {k:v for k,v in os.environ.items() if not k.startswith("SHIM_")}
            env.update(SHIM_HOST="127.0.0.1", SHIM_PORT=str(ports[index]), SHIM_RUNTIME_THREADS="2",
                SHIM_RULES_PATH=str(root / "rules.json"), SHIM_BINDING_TENANT="deployment",
                SHIM_BINDING_KEY_FILE=str(root / "binding.key"), SHIM_MEDIA_ENABLE="0",
                SHIM_HISTORY_ENABLE="1", SHIM_HISTORY_NODE="node" + str(index), SHIM_HISTORY_PLACEMENT="local",
                SHIM_HISTORY_DIR=str(root / ("history" + str(index))), SHIM_HISTORY_IDENTITY="signed",
                SHIM_HISTORY_IDENTITY_KEY_FILE=str(root / "identity.key"), SHIM_HISTORY_CLUSTER_KEY_FILE=str(root / "cluster.key"),
                SHIM_HISTORY_PEER_NODE="node" + str(1-index), SHIM_HISTORY_PEER_URL="https://127.0.0.1:" + str(ports[3-index]),
                SHIM_PEER_PORT=str(ports[index+2]), SHIM_PEER_TLS_CERT=str(root / "tls.crt"),
                SHIM_PEER_TLS_KEY=str(root / "tls.key"), SSL_CERT_FILE=str(root / "ca.crt"),
                SHIM_REQUEST_MEMORY_MIB="128", SHIM_STREAM_MEMORY_MIB="128")
            log = stack.enter_context((root / ("node" + str(index) + ".log")).open("a+"))
            process = subprocess.Popen([binary], env=env, stdout=log, stderr=subprocess.STDOUT)
            processes[index] = process
            for _ in range(150):
                if process.poll() is not None:
                    log.seek(0)
                    raise AssertionError(log.read())
                try:
                    with HTTP.open(bases[index] + "/shim_health", timeout=1) as reply:
                        assert json.load(reply)["runtime"] == "rust"
                    return
                except OSError:
                    time.sleep(.02)
            raise AssertionError("startup deadline")
        for i in range(2):
            stack.callback(stop, i)
            start(i)
        base = {"model": MODEL, "input": "Remember CEDAR", "reasoning": {"effort": "low"}}
        for stream in [False, True]:
            status, first = call(bases[0], {**base, "stream": stream})
            assert status == 200, first
            responses = [e["response"] for e in first if "response" in e] if stream else [first]
            parent = responses[-1]["id"]
            assert parent.startswith("resp_shim_node0_")
            assert all(r["id"] == parent and r["store"] is True for r in responses)
            if stream:
                assert first[-1]["type"] == "response.completed"
            status, child = call(bases[1], {**base, "input": "Repeat it", "previous_response_id": parent, "store": False})
            assert status == 200 and child["store"] is False and child["previous_response_id"] == parent, child
            sent, _ = Backend.calls[-1]
            assert "Remember CEDAR" in json.dumps(sent["input"]) and len(sent["input"]) == 3
            for caller in ["bob", None]:
                before = len(Backend.calls)
                status, error = call(bases[1], {**base, "previous_response_id": parent}, caller=caller)
                assert status == (404 if caller else 401), error
                assert len(Backend.calls) == before
            status, _ = call(bases[0], {**base, "previous_response_id": child["id"]})
            assert status == 404
            stop(0)
            status, _ = call(bases[1], {**base, "previous_response_id": parent})
            assert status == 503
            start(0)
            status, resumed = call(bases[1], {**base, "previous_response_id": parent})
            assert status == 200 and resumed["id"].startswith("resp_shim_node0_")
            checks.append("SSE" if stream else "JSON")
        tool = {"type": "function", "name": "lookup", "parameters": {"type": "object", "properties": {"key": {"type": "string"}}}}
        status, first = call(bases[0], {**base, "tools": [tool]})
        assert status == 200 and first["output"][0]["call_id"] == "call_synthetic", first
        status, child = call(bases[1], {**base, "tools": [tool], "previous_response_id": first["id"],
            "input": [{"type": "function_call_output", "call_id": "call_synthetic", "output": "CEDAR"}]})
        assert status == 200, child
        items = Backend.calls[-1][0]["input"]
        assert [i["type"] for i in items[-2:]] == ["function_call", "function_call_output"]
        assert items[-2]["call_id"] == items[-1]["call_id"] == "call_synthetic"
        status, _ = call(bases[0], base, headers={"X-Shim-History-Proof": "0" * 64})
        assert status == 401
        # Existing stateless full-input clients may opt out without an identity.
        status, value = call(bases[0], {**base, "store": False}, caller=None)
        assert status == 200 and value["store"] is False
        with sqlite3.connect(root / "history1" / "responses.sqlite3") as db:
            assert db.execute("select count(*) from turns").fetchone()[0] == 0
        checks += ["caller isolation", "signed identity", "cross-node HTTPS", "owner restart",
                   "owner unavailable", "no replica writes", "store=false", "tool continuation"]
    print(json.dumps({"passed": True, "checks": checks}))

if __name__ == "__main__":
    main(str(Path(sys.argv[1]).resolve()))
