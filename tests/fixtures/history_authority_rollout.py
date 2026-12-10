#!/usr/bin/env python3
"""Black-box Responses rollover with real Rust gateways and a real UDS authority."""

import argparse
from contextlib import ExitStack, closing, contextmanager
from hashlib import sha256
from http.client import HTTPConnection, HTTPSConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import ssl
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time


HOST = "127.0.0.1"
RESPONSES = "/v1/responses"
MODEL = "kimi-k3.1-pro"
OWNER = "wgnewrollout"
TIMEOUT = 15
STREAM_TIMEOUT = 60
LONG = "in-flight stream started on A"
NATIVE_ID = "resp_native_fixture"


def transcript(items):
    def get_text(content):
        if isinstance(content, str):
            return content
        return "".join(part["text"] for part in content)

    return [(item["role"], get_text(item["content"])) for item in items]


class Origin(ThreadingHTTPServer):
    def __init__(self):
        super().__init__((HOST, 0), Handler)
        self.release = threading.Event()
        self.calls = []
        self.lock = threading.Lock()

    def observed(self):
        with self.lock:
            return list(self.calls)


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        with self.server.lock:
            self.server.calls.append((self.path, body, {k.lower() for k in self.headers}))
        items = body["input"]
        marker = items if isinstance(items, str) else transcript(items)[-1][1]
        reply = dict(id=NATIVE_ID, object="response", status="completed", model=MODEL,
                     output=[dict(type="message", role="assistant", status="completed",
                                  content=[dict(type="output_text", text="answer: " + marker)])],
                     store=False, usage=dict(input_tokens=7, output_tokens=2, total_tokens=9,
                                             input_tokens_details=dict(cached_tokens=0)))
        if not body.get("stream"):
            raw = json.dumps(reply).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
            return

        assert marker == LONG, marker
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def emit(kind, response):
            data = json.dumps(dict(type=kind, response=response))
            self.wfile.write(f"event: {kind}\ndata: {data}\n\n".encode())
            self.wfile.flush()

        emit("response.created", dict(reply, output=[], status="in_progress"))
        assert self.server.release.wait(STREAM_TIMEOUT), "rollout never released upstream SSE"
        emit("response.completed", reply)


def allocated_ports():
    with ExitStack() as stack:
        listeners = [stack.enter_context(socket.socket()) for _ in range(6)]
        for listener in listeners:
            listener.bind((HOST, 0))
        return tuple(listener.getsockname()[1] for listener in listeners)


@contextmanager
def child(root, name, argv, env):
    with (root / f"{name}.log").open("w") as log:
        process = subprocess.Popen(argv, cwd=root, env=env, stdin=subprocess.DEVNULL,
                                   stdout=log, stderr=subprocess.STDOUT)
        try:
            yield process
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=TIMEOUT)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def ready(process, name, check):
    deadline = time.monotonic() + TIMEOUT
    while time.monotonic() < deadline:
        assert process.poll() is None, f"{name} exited {process.returncode} during startup"
        try:
            if check():
                assert process.poll() is None, f"{name} exited after reporting readiness"
                return
        except (OSError, json.JSONDecodeError):
            pass
        time.sleep(0.04)
    raise AssertionError(f"timed out waiting for {name}")


def socket_ready(path):
    with closing(socket.socket(socket.AF_UNIX)) as client:
        client.settimeout(0.2)
        client.connect(str(path))
    return True


def rust_health(port, process):
    with closing(HTTPConnection(HOST, port, timeout=0.5)) as conn:
        conn.request("GET", "/shim_health")
        reply = conn.getresponse()
        if reply.status != 200:
            return False
        data = json.load(reply)
        return data.get("runtime") == "rust" and data.get("pid") == process.pid


@contextmanager
def post(port, token, marker, *, parent=None, stream=False, store=True):
    payload = dict(model=MODEL, input=marker, stream=stream, store=store)
    if parent is not None:
        payload["previous_response_id"] = parent
    with closing(HTTPConnection(HOST, port, timeout=STREAM_TIMEOUT if stream else TIMEOUT)) as conn:
        conn.request("POST", RESPONSES, json.dumps(payload),
                     {"Content-Type": "application/json", "Authorization": "Bearer " + token})
        with conn.getresponse() as reply:
            yield reply


def sse(reply):
    data = []
    for raw in iter(reply.readline, b""):
        line = raw.rstrip(b"\r\n")
        if not line and data:
            value = b"\n".join(data)
            yield None if value == b"[DONE]" else json.loads(value)
            data.clear()
        elif line.startswith(b"data:"):
            data.append(line[5:].lstrip(b" "))
    assert not data, "SSE ended mid-frame"


def run(args, root, origin):
    def passed(label):
        checks.append(label)
        print(f"PASS: {label}", flush=True)

    checks = []
    env = dict(PATH=os.defpath, LANG="C", HOME=str(root), TMPDIR=str(root))
    generation = root / "generation"
    contender_dir = root / "contender"
    contender_dir.mkdir(mode=0o700)
    contender_socket = contender_dir / "h.sock"
    uds = root / "h.sock"
    binding_key, cluster_key = root / "binding.key", root / "cluster.key"
    for key in (binding_key, cluster_key):
        key.write_bytes(secrets.token_hex(32).encode())
        key.chmod(0o600)

    history_env = dict(env, SHIM_HISTORY_DIR=str(generation), SHIM_HISTORY_NODE=OWNER,
                       SHIM_HISTORY_IDENTITY="bearer", SHIM_HISTORY_CLUSTER_KEY_FILE=str(cluster_key))

    def authority(mode, name, path=uds):
        return child(root, name, [args.authority, mode], dict(history_env, SHIM_HISTORY_AUTHORITY_SOCKET=str(path)))

    tokens = {name: secrets.token_hex(32) for name in ("alice", "bob")}
    rules = dict(model_routes={MODEL: f"http://{HOST}:{origin.server_port}"}, backend_bindings={
        MODEL: dict(target="router-contract", namespace="rollout", profile="official-first-v1", version="1",
                    endpoints=["responses"], responses_history="shim", history_store="shared",
                    history_require_identity=True, router_media_disabled=True),
    })
    callers = dict(callers=dict(loopback=dict(
        plain_source_compat=True, listeners=["plain"], src_cidrs=[HOST + "/32"], paths=[RESPONSES],
        models=[MODEL], wg_history_channels={label: [sha256(token.encode()).hexdigest()]
                                            for label, token in tokens.items()},
    )))
    if args.conversations:
        for who in ("tokmo", "other"):
            tokens[who] = secrets.token_hex(32)
            callers["callers"][who] = dict(listeners=["tls"], src_cidrs=[HOST+"/32"],
                key_sha256=[sha256(tokens[who].encode()).hexdigest()], models=[MODEL],
                paths=["/v1/conversations", "/v1/conversations/{id}", RESPONSES])
    for name, value in (("rules.json", rules), ("callers.json", callers)):
        (root / name).write_text(json.dumps(value))
    (root / "openssl.cnf").write_text("[req]\ndistinguished_name=dn\nx509_extensions=ext\n"
                                      "[dn]\n[ext]\nsubjectAltName=IP:127.0.0.1\n")
    subprocess.run(["openssl", "req", "-config", "openssl.cnf", "-x509", "-newkey", "rsa:2048",
                    "-nodes", "-days", "1", "-subj", "/CN=localhost", "-keyout", "tls.key",
                    "-out", "tls.crt"], cwd=root, env=env, timeout=TIMEOUT, check=True, capture_output=True)

    a, atls, amgmt, b, btls, bmgmt = allocated_ports()
    listeners = {"A": (a, atls, amgmt), "B": (b, btls, bmgmt)}
    binaries = {"A": args.gateway_a, "B": args.gateway_b}
    versions = {}
    for label, binary in binaries.items():
        version = subprocess.check_output([binary, "--version"], cwd=root, env=env,
                                          timeout=TIMEOUT, text=True).strip()
        assert version.startswith("tokmo-gateway "), (label, version)
        versions[label] = version
    print(f"Gateways: {json.dumps(versions, sort_keys=True)}", flush=True)

    local = {label: root / f"forbidden-local-{label}" for label in listeners}

    def gateway(label, name):
        plain, tls, mgmt = listeners[label]
        return child(root, name, [binaries[label]], dict(
            history_env, SHIM_HOST=HOST, SHIM_PORT=str(plain), SHIM_TLS_BIND=HOST, SHIM_TLS_PORT=str(tls),
            SHIM_MANAGEMENT_PORT=str(mgmt), SHIM_TLS_CERT="tls.crt", SHIM_TLS_KEY="tls.key",
            SHIM_REQUIRE_UNIFIED_INGRESS="1", SHIM_INGRESS_CALLERS_PATH="callers.json",
            SHIM_RULES_PATH="rules.json", SHIM_BINDING_TENANT="rollout-fixture",
            SHIM_BINDING_KEY_FILE=str(binding_key), SHIM_WG_HISTORY_ENABLE="1", SHIM_HISTORY_ENABLE="1",
            SHIM_HISTORY_PLACEMENT="strict-local", SHIM_HISTORY_DIR=str(local[label]),
            SHIM_HISTORY_AUTHORITY_SOCKET=str(uds), SHIM_HISTORY_MODELS=MODEL, SHIM_MEDIA_ENABLE="0",
            SHIM_RUNTIME_THREADS="2", SHIM_FAILURE_LOG_ENABLE="0", SHIM_LEDGER_NODE=label.lower(),
            SHIM_LEDGER_DIR=str(root / f"ledger-{label}"), SHIM_SHUTDOWN_SECONDS="3",
        ))

    parents = {}

    def response_id(value, parent, *, add=True):
        rid = value["id"]
        assert re.fullmatch(rf"resp_shim_{OWNER}_[a-f0-9]{{32}}_[a-f0-9]{{32}}", rid), value
        assert value["store"] is True and value["previous_response_id"] == parent, value
        if parent:
            assert rid.rsplit("_", 1)[0] == parent.rsplit("_", 1)[0], (rid, parent)
        assert rid not in parents, f"reused response ID {rid}"
        if add:
            parents[rid] = parent
        return rid

    def origin_call(before, markers):
        seen = origin.observed()[before:]
        assert len(seen) == 1, ("unexpected upstream request count", seen)
        path, body, headers = seen[0]
        assert path == RESPONSES and body["model"] == MODEL, (path, body)
        assert body["store"] is False and "previous_response_id" not in body, body
        assert "authorization" not in headers, headers
        expected = []
        for marker in markers[:-1]:
            expected.extend([("user", marker), ("assistant", "answer: " + marker)])
        expected.append(("user", markers[-1]))
        actual = [("user", body["input"])] if isinstance(body["input"], str) else transcript(body["input"])
        assert actual == expected, (actual, expected)

    def success(port, marker, *, who="alice", parent=None, ancestors=(), store=True):
        before = len(origin.observed())
        with post(port, tokens[who], marker, parent=parent, store=store) as reply:
            body = json.load(reply)
            assert reply.status == 200 and body["status"] == "completed", (reply.status, body)
        origin_call(before, (*ancestors, marker))
        if store:
            return response_id(body, parent)
        assert body["store"] is False and body["id"] == NATIVE_ID, body

    def denied(port, status, code, *, who="alice", parent=None):
        before = len(origin.observed())
        with post(port, tokens[who], "request must fail before inference", parent=parent) as reply:
            body = json.load(reply)
            assert reply.status == status and body["error"]["code"] == code, (reply.status, body)
        assert len(origin.observed()) == before, "rejected request reached inference"

    def no_local_history():
        for path in local.values():
            assert not os.path.lexists(path), f"gateway touched {path}"
        assert set(root.rglob("responses.sqlite3")) == {generation / "responses.sqlite3"}

    @contextmanager
    def conversation_http(port, path, payload=None, idem=None, who="tokmo"):
        ctx = ssl.create_default_context(cafile=str(root / "tls.crt"))
        headers = {"Authorization": "Bearer " + tokens[who], "Content-Type": "application/json"}
        if idem is not None:
            headers["Idempotency-Key"] = idem * 64
        with closing(HTTPSConnection(HOST, port, timeout=TIMEOUT, context=ctx)) as conn:
            conn.request("GET" if payload is None else "POST", path,
                         None if payload is None else json.dumps(payload), headers)
            with conn.getresponse() as reply:
                yield reply

    def check_disk():
        with closing(sqlite3.connect((generation / "responses.sqlite3").as_uri() + "?mode=ro",
                                    uri=True, timeout=2)) as database:
            assert dict(database.execute("SELECT id, parent FROM turns")) == parents
        no_local_history()

    with authority("init", "authority-init") as initializer:
        assert initializer.wait(timeout=TIMEOUT) == 0, "authority could not initialize a fresh generation"

    with ExitStack() as active, ExitStack() as b_process:
        first = active.enter_context(authority("serve", "authority-first"))
        ready(first, "initial authority", lambda: socket_ready(uds))
        assert uds.stat().st_mode & 0o777 == 0o600, "expected a private authority socket"
        ga = active.enter_context(gateway("A", "gateway-A"))
        ready(ga, "gateway A", lambda: rust_health(amgmt, ga))
        root_a = success(a, "root from A")
        # The first successful write proves the incumbent owns the generation before racing it.
        with authority("serve", "authority-contender", contender_socket) as contender:
            assert contender.wait(timeout=TIMEOUT) > 0, "competing authority must reject the live generation"
            assert not os.path.lexists(contender_socket), "contender exposed a second socket"
        assert "WG history writer already active" in (root / "authority-contender.log").read_text()

        before = len(origin.observed())
        with post(a, tokens["alice"], LONG, parent=root_a, stream=True) as reply:
            assert reply.status == 200 and reply.getheader("Content-Type", "").startswith("text/event-stream")
            events = sse(reply)
            created = next(events)
            assert created["type"] == "response.created" and created["response"]["status"] == "in_progress", created
            stream_id = response_id(created["response"], root_a, add=False)
            origin_call(before, ("root from A", LONG))
            try:
                gb = b_process.enter_context(gateway("B", "gateway-B"))
                ready(gb, "gateway B", lambda: rust_health(bmgmt, gb))
                # Move new client requests to B while the existing HTTP connection remains on A.
                child_b = success(b, "child from B", parent=root_a, ancestors=("root from A",))
                denied(b, 404, "response_not_found", parent=stream_id)
                assert ga.poll() is None and not origin.release.is_set()
                passed("A root continued on B while A's SSE is still open")
            finally:
                origin.release.set()
            completed = next(events)
            assert completed["type"] == "response.completed", completed
            assert completed["response"]["status"] == "completed", completed
            assert response_id(completed["response"], root_a) == stream_id, completed
            # Attempt continuation on receipt of the terminal frame, before draining A's HTTP body.
            stream_child = success(b, "stream child from B", parent=stream_id,
                                   ancestors=("root from A", LONG))
            assert all(event is None for event in events), "unexpected frames after terminal SSE"
        passed("pre-cutover SSE committed and continued on B after cutover")

        root_b = success(b, "root from B")
        assert root_b.split("_")[3] != root_a.split("_")[3]
        child_a = success(a, "child from A", parent=root_b, ancestors=("root from B",))
        passed("fresh B ID continued on A")
        denied(b, 404, "response_not_found", who="bob", parent=root_a)
        denied(a, 404, "response_not_found", who="bob", parent=root_b)
        bob_root = success(b, "isolated root from Bob", who="bob")
        denied(a, 404, "response_not_found", parent=bob_root)
        success(a, "Bob continued on A", who="bob", parent=bob_root, ancestors=("isolated root from Bob",))
        passed("different enrolled identity denied on both gateways before inference")
        check_disk()

        first.kill()
        assert first.wait(timeout=TIMEOUT) == -signal.SIGKILL, "expected authority to die by SIGKILL"
        try:
            assert not socket_ready(uds), "authority socket still accepts after authority died"
        except (FileNotFoundError, ConnectionRefusedError):
            pass
        for port, mgmt, process in ((a, amgmt, ga), (b, bmgmt, gb)):
            assert rust_health(mgmt, process), "gateway died with the authority"
            denied(port, 503, "history_unavailable", parent=child_b)
            denied(port, 503, "history_unavailable")
            success(port, "stateless request during outage", store=False)
        check_disk()

        b_process.close()
        with gateway("B", "gateway-B-no-authority") as unavailable:
            assert unavailable.wait(timeout=TIMEOUT) > 0, "B must reject startup without its authority"
            try:
                with socket.create_connection((HOST, b), timeout=0.5):
                    raise AssertionError("B exposed its business listener without an authority")
            except ConnectionRefusedError:
                pass
        assert "history_unavailable" in (root / "gateway-B-no-authority.log").read_text()
        check_disk()
        passed("authority outage failed closed without creating any gateway history files")

        second = active.enter_context(authority("serve", "authority-restart"))
        ready(second, "reopened authority", lambda: socket_ready(uds))
        # A never restarted. B is also started again to validate a fresh handshake.
        assert ga.poll() is None
        gb = b_process.enter_context(gateway("B", "gateway-B-restarted"))
        ready(gb, "restarted gateway B", lambda: rust_health(bmgmt, gb))
        success(a, "continue after crash on A", parent=stream_child,
                ancestors=("root from A", LONG, "stream child from B"))
        success(b, "continue after crash on B", parent=child_a, ancestors=("root from B", "child from A"))
        success(b, "continue original JSON branch", parent=child_b, ancestors=("root from A", "child from B"))
        check_disk()
        passed("same authority generation reopened after SIGKILL with all acknowledged writes")
        if args.conversations:
            collection = "/v1/conversations"
            with conversation_http(atls, collection, {"metadata": {"source": "fixture"}}, "a") as reply:
                created = json.load(reply)
                assert reply.status == 200 and created["object"] == "conversation"
            conv_id = created["id"]
            item = f"{collection}/{conv_id}"
            with conversation_http(btls, item) as reply:
                assert reply.status == 200 and json.load(reply) == created
            with conversation_http(btls, item, who="other") as reply:
                assert reply.status == 404
            request = dict(model=MODEL, conversation=conv_id, input="tokmo JSON on A")
            with conversation_http(atls, RESPONSES, request, "b") as reply:
                result = json.load(reply)
                assert reply.status == 200 and result["usage"]["input_tokens"] == 7, (reply.status, result)
            request2 = dict(model=MODEL, conversation={"id": conv_id}, input=LONG, stream=True)
            before = len(origin.observed())
            origin.release.clear()
            try:
                with conversation_http(btls, RESPONSES, request2, "c") as reply:
                    assert reply.status == 200
                    events = sse(reply)
                    assert next(events)["type"] == "response.created"
                    origin_call(before, ("tokmo JSON on A", LONG))
                    with conversation_http(atls, RESPONSES, request, "d") as busy:
                        assert busy.status == 409 and json.load(busy)["error"]["code"] == "conversation_busy"
                    origin.release.set()
                    terminal = next(events)
                    assert terminal["type"] == "response.completed" and terminal["response"]["usage"]["output_tokens"] == 2
                    assert all(event is None for event in events)
            finally:
                origin.release.set()
            with conversation_http(atls, RESPONSES, request2, "c") as duplicate:
                error = json.load(duplicate)["error"]
                assert duplicate.status == 409 and error["code"] == "idempotency_conflict" and "committed" in error["message"]
            assert len(origin.observed()) == before + 1
            passed("Tokmo Conversations JSON on A and SSE on B shared one authority over two real TLS gateways")

    no_local_history()
    passed("competing authority refused the live generation; only one SQLite store exists")
    return checks


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gateway-a", type=Path, required=True)
    parser.add_argument("--gateway-b", type=Path, help="defaults to the same build as A")
    parser.add_argument("--authority", type=Path, required=True)
    parser.add_argument("--conversations", action="store_true", help="also verify Tokmo Conversations on both TLS listeners")
    args = parser.parse_args()
    if not __debug__:
        parser.error("run without -O; the fixture relies on assertions")
    args.gateway_a = args.gateway_a.resolve(strict=True)
    args.gateway_b = (args.gateway_b or args.gateway_a).resolve(strict=True)
    args.authority = args.authority.resolve(strict=True)
    # Keep the UDS within sockaddr_un even if TMPDIR or the checkout is deeply nested.
    with tempfile.TemporaryDirectory(prefix="ha-", dir="/tmp") as tmp, Origin() as origin:
        root = Path(tmp)
        thread = threading.Thread(target=origin.serve_forever, daemon=True)
        thread.start()
        try:
            checks = run(args, root, origin)
        except Exception:
            for log in sorted(root.glob("*.log")):
                print(f"--- {log.name} ---\n{log.read_text(errors='replace')[-12000:]}", file=sys.stderr)
            raise
        finally:
            origin.release.set()
            origin.shutdown()
            thread.join(timeout=TIMEOUT)
    print(json.dumps(dict(passed=True, checks=checks)))


if __name__ == "__main__":
    main()
