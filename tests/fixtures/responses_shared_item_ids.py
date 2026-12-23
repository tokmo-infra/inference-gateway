#!/usr/bin/env python3
"""Black-box shared Responses reasoning IDs. Requires Python 3, openssl and three binaries.

python3 responses_shared_item_ids.py --gateway-a /path/to/a --gateway-b /path/to/b \
    --authority /path/to/tokmo-history-authority [--perf 100] \
    [--legacy-authority /path/to/old-authority] [--legacy-gateway /path/to/old-gateway]
"""

import argparse
from contextlib import ExitStack, closing, contextmanager
from hashlib import sha256
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
import os
from pathlib import Path
import secrets
import signal
import socket
import subprocess
import tempfile
import threading
import time


HOST = "127.0.0.1"
PATH = "/v1/responses"
MODEL = "kimi-k3.1-pro"
OTHER = "fixture-other"
TIMEOUT = 6
ISSUE = dict(input="issue synthetic reasoning", include=["reasoning.encrypted_content"])
BULK = dict(ISSUE, input="issue synthetic batch")
BATCH_ITEMS = 129  # Cross the 128-key authority RPC boundary in one replay.
PLAIN = dict(input="ordinary synthetic request")


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        count = BATCH_ITEMS if body["input"] == BULK["input"] else int(body["input"] == ISSUE["input"])
        items = [dict(type="reasoning", id="rs_" + secrets.token_hex(12), summary=[],
                      content=[dict(type="reasoning_text", text="synthetic " + secrets.token_hex(8))])
                 for _ in range(count)]
        self.server.calls.append((self.path, body, items))
        output = items.copy()
        output.append(dict(type="message", role="assistant", status="completed",
                           content=[dict(type="output_text", text="fixture answer")]))
        raw = json.dumps(dict(id="resp_fixture", object="response", status="completed",
                              model=body["model"], store=False, output=output,
                              usage=dict(input_tokens=7, output_tokens=2, total_tokens=9,
                                         input_tokens_details=dict(cached_tokens=0)))).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def ports():
    with ExitStack() as stack:
        listeners = [stack.enter_context(socket.socket()) for _ in range(6)]
        for listener in listeners:
            listener.bind((HOST, 0))
        return [s.getsockname()[1] for s in listeners]


@contextmanager
def child(root, argv, env, name, check):
    # Never forward gateway diagnostics, request bodies or keyring contents.
    process = subprocess.Popen(argv, cwd=root, env=env, stdin=subprocess.DEVNULL,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        deadline = time.monotonic() + TIMEOUT
        while time.monotonic() < deadline:
            assert process.poll() is None, f"{name} exited during startup: {process.returncode}"
            try:
                if check(process.pid):
                    break
            except (OSError, json.JSONDecodeError):
                pass
            time.sleep(0.04)
        else:
            raise AssertionError(f"timeout starting {name}")
        yield process
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def healthy(port, pid):
    with closing(HTTPConnection(HOST, port, timeout=0.5)) as conn:
        conn.request("GET", "/shim_health")
        with conn.getresponse() as reply:
            data = json.load(reply)
            return reply.status == 200 and data.get("runtime") == "rust" and data.get("pid") == pid


def item_metrics(port):
    with closing(HTTPConnection(HOST, port, timeout=TIMEOUT)) as conn:
        conn.request("GET", "/metrics")
        with conn.getresponse() as reply:
            assert reply.status == 200, "management metrics unavailable"
            prefix = 'shim_reasoning_operations_total{operation="item_id",result="'
            return {line[len(prefix):].split('"')[0]: int(line.split()[-1])
                    for line in reply.read().decode().splitlines() if line.startswith(prefix)}


def run(args, root, origin):
    env = dict(PATH=os.defpath, LANG="C", HOME=str(root), TMPDIR=str(root))
    uds = root / "h.sock"
    ring = root / "ring.json"
    ring.write_text(json.dumps(dict(active="fixture", keys=dict(fixture=secrets.token_urlsafe(32)))))
    ring.chmod(0o600)
    for key in (root / "cluster.key", root / "binding.key"):
        key.write_text(secrets.token_hex(32))
        key.chmod(0o600)
    token = secrets.token_hex(32)
    models = [MODEL, OTHER]
    binding = dict(target="router-contract", namespace="fixture", profile="official-first-v1",
                   version="1", endpoints=["responses"], responses_history="shim",
                   history_store="shared", history_require_identity=True, router_media_disabled=True)
    rules = dict(model_routes={m: f"http://{HOST}:{origin.server_port}" for m in models},
                 backend_bindings={MODEL: binding, OTHER: dict(binding, responses_encrypted_reasoning=True)})
    caller = dict(plain_source_compat=True, listeners=["plain"], src_cidrs=[HOST + "/32"],
                  paths=[PATH], models=models, wg_history_channels={"alice": [sha256(token.encode()).hexdigest()]})
    (root / "rules.json").write_text(json.dumps(rules))
    (root / "callers.json").write_text(json.dumps(dict(callers=dict(loopback=caller))))
    (root / "openssl.cnf").write_text("[req]\ndistinguished_name=dn\nx509_extensions=ext\n"
                                      "[dn]\n[ext]\nsubjectAltName=IP:127.0.0.1\n")
    subprocess.run(["openssl", "req", "-config", "openssl.cnf", "-x509", "-newkey", "rsa:2048",
                    "-nodes", "-days", "1", "-subj", "/CN=localhost", "-keyout", "tls.key",
                    "-out", "tls.crt"], cwd=root, env=env, timeout=TIMEOUT, check=True, capture_output=True)
    history = dict(env, SHIM_HISTORY_NODE="wgnewids",
                   SHIM_HISTORY_IDENTITY="bearer", SHIM_HISTORY_CLUSTER_KEY_FILE=str(root / "cluster.key"),
                   SHIM_HISTORY_AUTHORITY_SOCKET=str(uds))

    def socket_ready(_pid):
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(0.2)
            client.connect(str(uds))
        return True

    def authority(generation="current", binary=args.authority, *, reopen=False):
        config = dict(history, SHIM_HISTORY_DIR=str(root / generation))
        if not reopen:
            subprocess.run([binary, "init"], cwd=root, env=config, timeout=TIMEOUT,
                           check=True, capture_output=True)
        return child(root, [binary, "serve"], config, generation + " authority", socket_ready)

    a, atls, amgmt, b, btls, bmgmt = ports()

    def gateway(port, name, *, keyed=True, binary=None):
        default, tls, mgmt = ((args.gateway_a, atls, amgmt) if port == a else (args.gateway_b, btls, bmgmt))
        config = dict(history, SHIM_HOST=HOST, SHIM_PORT=str(port), SHIM_TLS_BIND=HOST,
                      SHIM_TLS_PORT=str(tls), SHIM_MANAGEMENT_PORT=str(mgmt), SHIM_TLS_CERT="tls.crt",
                      SHIM_TLS_KEY="tls.key", SHIM_REQUIRE_UNIFIED_INGRESS="1",
                      SHIM_INGRESS_CALLERS_PATH="callers.json", SHIM_RULES_PATH="rules.json",
                      SHIM_BINDING_TENANT="ids-fixture", SHIM_BINDING_KEY_FILE=str(root / "binding.key"),
                      SHIM_WG_HISTORY_ENABLE="1", SHIM_HISTORY_ENABLE="1", SHIM_HISTORY_PLACEMENT="strict-local",
                      SHIM_HISTORY_DIR=str(root / name), SHIM_HISTORY_MODELS=",".join(models),
                      SHIM_MEDIA_ENABLE="0", SHIM_RUNTIME_THREADS="2", SHIM_FAILURE_LOG_ENABLE="0",
                      SHIM_LEDGER_NODE=name, SHIM_LEDGER_DIR=str(root / ("ledger-" + name)),
                      SHIM_SHUTDOWN_SECONDS="1")
        if keyed:
            config["SHIM_RESPONSES_REASONING_KEYRING_FILE"] = str(ring)
        return child(root, [binary or default], config, name, lambda pid: healthy(mgmt, pid))

    headers = {"Content-Type": "application/json", "Authorization": "Bearer " + token}

    def post(port, request, *, model=MODEL, status=200, param=None, code=None, retry_after=None):
        origin.calls.clear()  # All requests in this fixture are sequential.
        payload = json.dumps({"store": False, **request, "model": model, "stream": False})
        with closing(HTTPConnection(HOST, port, timeout=TIMEOUT)) as conn:
            start = time.perf_counter_ns()
            conn.request("POST", PATH, payload, headers)
            with conn.getresponse() as reply:
                raw = reply.read()
                ms = (time.perf_counter_ns() - start) / 1e6
                assert reply.status == status, f"expected HTTP {status}, got {reply.status}"
                if retry_after is not None:
                    assert reply.getheader("Retry-After") == retry_after, "unexpected Retry-After"
        body = json.loads(raw)
        if status != 200:
            assert not origin.calls, "rejected request reached inference"
            error = body["error"]
            if param is not None:
                assert error["param"] == param, f"expected rejection on {param}"
            if code is not None:
                assert error["code"] == code, f"expected error code {code}"
            return
        assert body["status"] == "completed" and body["store"] is False
        assert len(origin.calls) == 1, "expected one inference request"
        path, wire, original = origin.calls[0]
        assert path == PATH and wire["model"] == model and wire["store"] is False
        assert body["output"][-1]["content"][0]["text"] == "fixture answer"
        return body, wire, original, ms

    def wait_written(target):
        deadline = time.monotonic() + 2
        while item_metrics(amgmt)["shared_written"] < target:
            assert time.monotonic() < deadline, "shared ID write not acknowledged"
            time.sleep(0.005)

    def issue(port=a, *, shared=True, bulk=False):
        # Only new A on a new authority is expected to publish these IDs.
        if shared:
            before = item_metrics(amgmt)["shared_written"]
        body, _, originals, _ = post(port, BULK if bulk else ISSUE)
        items = body["output"][:-1]
        assert len(items) == len(originals) == (BATCH_ITEMS if bulk else 1)
        issued = []
        for item, original in zip(items, originals):
            assert item["type"] == "reasoning" and item["id"] == original["id"]
            assert item["encrypted_content"].startswith("shim-r1.fixture.")
            issued.append((item["encrypted_content"], original))
        if shared:
            wait_written(before + len(items))
        return issued

    def replay(port, issued, *, explicit=False, **options):
        inputs = []
        for encrypted, original in issued:
            item = dict(type="reasoning", encrypted_content=encrypted, summary=[])
            if explicit:
                item["id"] = original["id"] if explicit is True else explicit
            inputs.append(item)
        inputs.append(dict(role="user", content="continue"))
        result = post(port, dict(input=inputs), **options)
        if result is not None:
            _, wire, _, ms = result
            *restored, followup = wire["input"]
            assert len(restored) == len(issued), "incomplete reasoning replay"
            for i, (item, (_, original)) in enumerate(zip(restored, issued)):
                assert item["type"] == "reasoning" and "encrypted_content" not in item
                assert item["id"] == original["id"] and item["content"] == original["content"], i
            assert followup["role"] == "user" and followup["content"] == "continue"
            return ms

    def ordinary(port):
        _, wire, _, ms = post(port, PLAIN)
        assert wire["input"] == PLAIN["input"]
        return ms

    def stress():
        from concurrent.futures import ThreadPoolExecutor
        import sqlite3

        # Skip the normal publication barrier. Real clients can switch slots immediately.
        for _ in range(100):
            replay(b, issue(shared=False))
        print("PASS: 100 immediate handoffs", flush=True)

        def one(pair):
            item = dict(type="reasoning", encrypted_content=pair[0])
            inputs = [item, dict(role="user", content="continue")]
            body = dict(input=inputs, model=MODEL, store=False, stream=False)
            with closing(HTTPConnection(HOST, b, timeout=TIMEOUT)) as conn:
                conn.request("POST", PATH, json.dumps(body), headers)
                with conn.getresponse() as reply:
                    assert reply.status == 200, f"cold handoff failed: HTTP {reply.status}"
                    assert json.load(reply)["status"] == "completed"

        origin.socket.listen(128)
        before = item_metrics(bmgmt)["shared_hit"]
        with ThreadPoolExecutor(max_workers=24) as workers:
            for _ in range(4):
                list(workers.map(one, issue(bulk=True)))
        assert item_metrics(bmgmt)["shared_hit"] - before == 4 * BATCH_ITEMS
        print(f"PASS: {4 * BATCH_ITEMS} cold replays at concurrency 24", flush=True)

        hot = issue()
        replay(b, hot)
        cold = issue()
        with closing(sqlite3.connect(root / "current" / "reasoning.sqlite3", timeout=2)) as lock:
            lock.execute("BEGIN EXCLUSIVE")
            replay(b, cold)
            for label, fn in [("ordinary", lambda: ordinary(b)), ("hot", lambda: replay(b, hot))]:
                timings = sorted(fn() for _ in range(300))
                print(label, "writer held, p50/p95/p99 ms", [round(timings[i], 3) for i in (149, 284, 296)])
            lock.rollback()
        replay(b, issue())
        print("PASS: index lock isolation and recovery", flush=True)

    def benchmark(count, *, legacy=False):
        samples = {"hot": [], "ordinary": []}
        if not legacy:
            samples["cross_process"] = []
            before = item_metrics(bmgmt)["shared_hit"]
        for _ in range(count):
            fresh = issue()  # Outside the timer. B has never seen this ciphertext.
            if legacy:
                replay(b, fresh, explicit=True)  # Seed old B's local cache outside the timer.
            else:
                samples["cross_process"].append(replay(b, fresh))
            samples["hot"].append(replay(b, fresh))
            samples["ordinary"].append(ordinary(b))
        if not legacy:
            assert item_metrics(bmgmt)["shared_hit"] - before == count, "expected one shared hit per pair"
        for label, values in samples.items():
            values.sort()
            latency = {f"p{p}": round(values[math.ceil(count * p / 100) - 1], 3) for p in (50, 95, 99)}
            if legacy:
                label = "legacy_" + label
            print(json.dumps(dict(path=label, samples=count, http_ms=latency)), flush=True)

    invalid = dict(status=400, param="input.encrypted_content")
    missing = dict(status=400, param="input[0].id")

    def fallback(port, fresh, *, offline=False):
        hidden = dict(type="reasoning", encrypted_content=fresh[0][0],
                      summary=[dict(type="summary_text", text="do not forward")])
        visible = dict(role="user", content="continue")
        foreign = dict(type="reasoning", encrypted_content="opaque.other.provider==")
        _, wire, _, _ = post(port, dict(input=[foreign, visible, hidden]))
        assert wire["input"] == [visible], "unverified reasoning reached the backend"
        if offline:
            post(port, dict(input=[hidden]), status=503, code="reasoning_index_unavailable", retry_after="1")
        else:
            post(port, dict(input=[hidden]), **missing)
        post(port, dict(input=[foreign, visible, hidden], store=True), status=400, param="store")

    def local_only_reader(fresh, *, legacy=False):
        if legacy:
            replay(b, fresh, **missing)
        else:
            fallback(b, fresh)
        replay(b, fresh, explicit=True)
        replay(b, fresh)

    with authority() as first, gateway(a, "a"), gateway(b, "b"):
        issued = issue()
        # An inline developer declaration carries its own ID but needs no history lookup.
        group = dict(type="additional_tools", role="developer", id="decl_1",
                     tools=[dict(type="namespace", name="files", tools=[dict(type="function", name="list")])])
        user = dict(role="user", content="continue")
        _, wire, _, _ = post(a, dict(input=[group, user], include=ISSUE["include"]))
        assert wire["input"] == [user] and len(wire["tools"]) == 1
        assert wire["tools"][0]["type"] == "function" and "files.list" in wire["tools"][0]["description"]
        post(a, dict(input=[group, dict(type="item_reference", id="msg_1")]), status=404, code="response_not_found")
        post(a, dict(input=[dict(group, tools=[]), user]), status=400, param="input[0].tools")
        print("PASS: inline tools with encrypted reasoning; unresolved references still rejected", flush=True)
        replay(b, issued)
        print("PASS: A issued, B restored original ID and reasoning without client ID", flush=True)
        replay(b, issued, explicit="rs_wrong", **invalid)
        replay(b, issued, model=OTHER, **invalid)
        replay(b, issued)
        print("PASS: wrong explicit ID and wrong model rejected before inference", flush=True)
        batch = issue(bulk=True)
        before = item_metrics(bmgmt)["shared_hit"]
        replay(b, batch)
        assert item_metrics(bmgmt)["shared_hit"] - before == BATCH_ITEMS
        print(f"PASS: all {BATCH_ITEMS} cold items restored in order in one request", flush=True)
        if args.perf:
            benchmark(args.perf)
        if args.stress:
            stress()
        # Keep one token entirely untouched for restart and one unseen by B for the outage.
        untouched = issue()
        cold = issue()
        replay(b, issued)  # Keep this one hot even for very large benchmark runs.
        first.kill()
        assert first.wait(timeout=TIMEOUT) == -signal.SIGKILL
        before = item_metrics(bmgmt)
        ordinary(a)
        ordinary(b)
        after = item_metrics(bmgmt)
        # Background writes may still complete or fail after the crash.
        for key in ("shared_hit", "shared_miss", "shared_unavailable", "recovered", "missing"):
            assert after[key] == before[key], "ordinary request touched item ID lookup counters"
        print("PASS: ordinary store:false requests on both gateways with authority offline", flush=True)
        fallback(b, cold, offline=True)
        replay(b, issued)
        replay(b, cold, explicit=True)
        assert item_metrics(bmgmt)["shared_unavailable"] == after["shared_unavailable"] + 2
        print("PASS: offline cold lookup used visible input or retryable 503; hot and explicit IDs succeeded", flush=True)

    with authority(reopen=True):
        with gateway(b, "restarted"):
            replay(b, untouched)
            replay(b, issued)
            print("PASS: cold gateway and reopened authority recovered both IDs", flush=True)
        with gateway(b, "nokey", keyed=False):
            replay(b, issued, **invalid)
            replay(b, issued, explicit=True, **invalid)
            post(b, ISSUE, model=OTHER, status=503, code="reasoning_encryption_unavailable")
            ordinary(b)
            print("PASS: no keyring rejects replay and forced issuance; ordinary request succeeds", flush=True)

    # Same keyring, fresh generation: a valid token with no mapping anywhere in this deployment.
    with authority("empty"), gateway(b, "cold"):
        fallback(b, untouched)
        assert item_metrics(bmgmt)["shared_miss"] == 2
        # Keep the A-originated item, discard only the unmapped one, and preserve tool order.
        with gateway(a, "mixedwriter"):
            (encrypted, original), = issue()
            known = dict(type="reasoning", encrypted_content=encrypted)
            unknown = dict(type="reasoning", encrypted_content=untouched[0][0])
            user = dict(role="user", content="check")
            tool = dict(type="function_call", name="status", call_id="c1", arguments="{}")
            answer = dict(type="function_call_output", call_id="c1", output="ready")
            mixed = dict(input=[user, unknown, known, tool, answer])
            _, wire, _, _ = post(b, mixed)
            assert wire["input"] == [user, original, tool, answer]
            assert item_metrics(bmgmt)["shared_hit"] == 1
            post(b, mixed, model=OTHER, **invalid)
            print("PASS: mixed shared hit and miss kept verified reasoning, tool order and model checks", flush=True)
        replay(b, untouched, explicit=True)
        print("PASS: real shared miss used visible input or 400; original ID validated the same token", flush=True)

    if args.legacy_authority:
        with authority("oldauth", args.legacy_authority), gateway(a, "fallbacka"), gateway(b, "fallbackb"):
            local_only_reader(issue(shared=False))
            print("PASS: new gateways on old authority use explicit IDs then local cache", flush=True)

    if args.legacy_gateway:
        with authority("mixed"), gateway(a, "publisher"):
            with gateway(b, "legacy", binary=args.legacy_gateway):
                local_only_reader(issue(), legacy=True)
                old = issue(b, shared=False)
                fallback(a, old)
                before = item_metrics(amgmt)["shared_written"]
                replay(a, old, explicit=True)
                wait_written(before + 1)
                print("PASS: old and new gateways continued with original IDs in both directions", flush=True)
                if args.perf:
                    benchmark(args.perf, legacy=True)
            with gateway(b, "reader"):
                replay(b, old)
                assert item_metrics(bmgmt)["shared_hit"] == 1
                print("PASS: fresh gateway recovered old issuer's ID after new gateway validated it", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for flag in ("--gateway-a", "--gateway-b", "--authority"):
        parser.add_argument(flag, type=Path, required=True)
    parser.add_argument("--legacy-authority", type=Path, help="check new gateways on an old authority")
    parser.add_argument("--stress", action="store_true", help="exercise immediate handoff, cold bursts and index writer contention")
    parser.add_argument("--legacy-gateway", type=Path, help="check mixed gateways; --perf adds old B baselines")
    parser.add_argument("--perf", nargs="?", type=int, const=100, default=0, metavar="N",
                        help="measure N sequential HTTP calls per path (default 100 when enabled)")
    args = parser.parse_args()
    if not __debug__ or args.perf < 0:
        parser.error("enable assertions and supply a nonnegative sample count")
    for binary in (args.gateway_a, args.gateway_b, args.authority, args.legacy_authority, args.legacy_gateway):
        if binary is None:
            continue
        if not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
            parser.error("each binary must be an absolute path to an executable file")

    def terminate(*_):
        raise SystemExit(128 + signal.SIGTERM)

    signal.signal(signal.SIGTERM, terminate)
    with tempfile.TemporaryDirectory(prefix="ids-", dir="/tmp") as tmp, ThreadingHTTPServer((HOST, 0), Handler) as origin:
        origin.calls = []
        thread = threading.Thread(target=origin.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        try:
            run(args, Path(tmp), origin)
        finally:
            origin.shutdown()
            thread.join(timeout=TIMEOUT)
    print(json.dumps(dict(passed=True)))


if __name__ == "__main__":
    main()
