"""Offline legacy-to-unified Responses rehearsal. Only accepts a gateway binary.

All processes, stores, credentials, issuance evidence and traffic are synthetic.
"""
from contextlib import ExitStack, closing, contextmanager
from hashlib import sha256
from http.client import HTTPConnection
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading

from kimi_history_smoke import KEY, identity
from unified_ingress_smoke import DS, KEYS, KIMI, RESPONSES, Mock, until, write


def request(port, model=None, *, headers=None, **fields):
    with closing(HTTPConnection("127.0.0.1", port, timeout=5)) as conn:
        if model is None:
            conn.request("GET", "/shim_health")
        else:
            body = {"model": model, "input": "synthetic follow-up", **fields}
            conn.request("POST", RESPONSES, json.dumps(body),
                         {"Content-Type": "application/json", **(headers or {})})
        response = conn.getresponse()
        return response.status, json.load(response)


def run(binary, root, upstream):
    models = (DS, KIMI)
    callers = ("a", "b")
    selected = {DS: "a", KIMI: "b"}
    url = f"http://127.0.0.1:{upstream.server_port}"
    common = dict(version="1", endpoints=["responses"], responses_history="shim", history_store="shared")
    bindings = {DS: dict(common, target="dynamo-contract", namespace="ds", profile="performance-default-v1",
                         measured_usage=True),
                KIMI: dict(common, target="router-contract", namespace="k31", profile="official-first-v1",
                           router_media_disabled=True, history_require_identity=True)}
    write(root / "rules", {"model_routes": dict.fromkeys(models, url), "backend_bindings": bindings})
    write(root / "callers", {"callers": {name: {"key_sha256": [sha256(KEYS[name].encode()).hexdigest()],
          "src_cidrs": ["127.0.0.1/32"], "listeners": ["plain"], "models": list(models)} for name in callers}})
    for name, key in [("binding", b"b" * 32), ("cluster", b"c" * 32), ("identity", KEY)]:
        (root / name).write_bytes(key)
    (root / "openssl.cnf").write_text("[req]\ndistinguished_name=dn\nx509_extensions=ext\n"
                                      "[dn]\n[ext]\nsubjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n")
    subprocess.run(["openssl", "req", "-config", str(root / "openssl.cnf"), "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                    "-subj", "/CN=localhost", "-keyout", str(root / "tls.key"), "-out", str(root / "tls.crt")],
                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    with ExitStack() as stack:
        ports = [stack.enter_context(socket.socket()) for _ in range(3)]
        for sock in ports:
            sock.bind(("127.0.0.1", 0))
        plain, tls, mgmt = [sock.getsockname()[1] for sock in ports]

    @contextmanager
    def gateway(directory, unified):
        env = dict(PATH=os.environ["PATH"], SHIM_HOST="127.0.0.1", SHIM_PORT=str(plain), SHIM_RUNTIME_THREADS="2",
                   SHIM_RULES_PATH=str(root / "rules"), SHIM_BINDING_TENANT="deployment",
                   SHIM_BINDING_KEY_FILE=str(root / "binding"), SHIM_HISTORY_ENABLE="1", SHIM_HISTORY_IDENTITY="signed",
                   SHIM_HISTORY_IDENTITY_KEY_FILE=str(root / "identity"), SHIM_HISTORY_CLUSTER_KEY_FILE=str(root / "cluster"),
                   SHIM_HISTORY_DIR=str(root / directory), SHIM_HISTORY_NODE="test61" if directory == "source" else "test62",
                   SHIM_HISTORY_PLACEMENT="strict-local" if unified else "local", SHIM_MEDIA_ENABLE="0",
                   SHIM_FAILURE_LOG_ENABLE="0", SHIM_FAILURE_REASON_DIR=str(root / "reasons"), SHIM_LEDGER_DIR=str(root / "ledger"))
        if unified:
            env.update(SHIM_REQUIRE_UNIFIED_INGRESS="1", SHIM_INGRESS_CALLERS_PATH=str(root / "callers"),
                       SHIM_TLS_CERT=str(root / "tls.crt"), SHIM_TLS_KEY=str(root / "tls.key"),
                       SHIM_TLS_PORT=str(tls), SHIM_MANAGEMENT_PORT=str(mgmt))
        with (root / "gateway.log").open("w+") as log:
            proc = subprocess.Popen([binary], cwd=root, env=env, stdout=log, stderr=subprocess.STDOUT)
            try:
                def ready():
                    if proc.poll() is not None:
                        log.seek(0)
                        raise RuntimeError(log.read())
                    return request(mgmt if unified else plain)[1].get("runtime") == "rust"
                until(ready, 10)
                yield
            finally:
                proc.terminate()
                try:
                    assert proc.wait(timeout=10) == 0, "gateway did not shut down cleanly"
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise

    def call(model, caller, *, unified=False, **body):
        # Send the *valid old proof* even on the candidate: it must never override channel auth.
        headers = identity(caller)
        if unified:
            headers["Authorization"] = "Bearer " + KEYS[caller]
        return request(plain, model, headers=headers, **body)

    def denied(model, caller, previous, *, unified):
        before = len(upstream.calls)
        status, body = call(model, caller, unified=unified, previous_response_id=previous, store=False)
        assert (status, body["error"]["code"]) == (404, "response_not_found"), body
        assert body["error"]["param"] == "previous_response_id"
        assert "full conversation in input" in body["error"]["message"]
        assert len(upstream.calls) == before, "history miss reached the backend"

    issued = {}
    with gateway("source", unified=False):
        for model in models:
            for caller in callers:
                status, body = call(model, caller, input=f"synthetic marker {model}/{caller}")
                assert status == 200 and body["id"].startswith("resp_shim_test61_"), body
                issued[model, caller] = body["id"]
        denied(KIMI, "b", issued[KIMI, "a"], unified=False)
        for model in models:
            assert call(model, "a", previous_response_id=issued[model, "a"], store=False)[0] == 200

    with closing(sqlite3.connect((root / "source/responses.sqlite3").as_uri() + "?mode=ro", uri=True)) as db:
        assert dict(db.execute("SELECT model, COUNT(DISTINCT scope) FROM sessions GROUP BY model")) == {DS: 1, KIMI: 2}
        # The owner/caller association comes from our issuance observation, not the opaque scope.
        manifest = []
        for model, caller in selected.items():
            owner, session, _ = issued[model, caller].split("_")[2:]
            scope, = db.execute("SELECT scope FROM sessions WHERE root=? AND model=?", (session, model)).fetchone()
            manifest.append(dict(owner=owner, root=session, old_scope=scope, model=model,
                                 caller=caller, evidence="synthetic authenticated issuance observed by this fixture"))

    # Same exact database, keys, deployment and binding metadata. Only ingress identity/placement changed.
    with gateway("source", unified=True):
        for (model, _), parent in issued.items():
            for caller in callers:
                denied(model, caller, parent, unified=True)
        # The client retained its own transcript. Recover once without trusting the old ID.
        for model in models:
            transcript = [{"role":"user", "content":"local user marker"},
                          {"role":"assistant", "content":"local answer marker"},
                          {"role":"user", "content":"continue after migration"}]
            before = len(upstream.calls)
            status, fresh = call(model, "a", unified=True, input=transcript, store=True)
            assert status == 200 and len(upstream.calls) == before + 1, fresh
            assert fresh["id"].split("_")[3] != issued[model, "a"].split("_")[3]
            wire = json.dumps(upstream.calls[-1][2]); assert all(m["content"] in wire for m in transcript)
            assert 'synthetic marker' not in wire
            status, child = call(model, "a", unified=True, previous_response_id=fresh["id"])
            assert status == 200 and child["previous_response_id"] == fresh["id"]
            assert "local answer marker" in json.dumps(upstream.calls[-1][2])
            denied(model, "b", fresh["id"], unified=True)
    with gateway("destination", unified=True):
        pass  # initialize the destination using the real gateway schema, then stop the writer
    migrate = Path(__file__).resolve().parents[2] / "deploy/history/migrate.py"
    args = [sys.executable, str(migrate), "--source", str(root / "source"), "--destination", str(root / "destination"),
            "--manifest", str(root / "manifest"), "--rules", str(root / "rules"), "--callers", str(root / "callers"),
            "--binding-key", str(root / "binding"), "--cluster-key", str(root / "cluster"), "--deployment", "deployment"]
    write(root / "manifest", [manifest[0], {**manifest[1], "old_scope": "0" * 64}])
    assert subprocess.run(args, capture_output=True).returncode != 0, "invalid batch accepted"
    write(root / "manifest", manifest)
    result = json.loads(subprocess.check_output(args))
    assert (result["roots"], result["turns"]) == (2, 2)  # first batch did not partially commit
    with gateway("destination", unified=True):
        for model, allowed in selected.items():
            other = next(name for name in callers if name != allowed)
            parent = issued[model, allowed]
            status, body = call(model, allowed, unified=True, previous_response_id=parent)
            assert status == 200 and body["previous_response_id"] == parent, body
            assert body["id"].startswith("resp_shim_test61_" + parent.split("_")[3] + "_")
            assert f"synthetic marker {model}/{allowed}" in json.dumps(upstream.calls[-1][2])
            denied(model, other, parent, unified=True)
            for caller in callers:
                denied(model, caller, issued[model, other], unified=True)
            denied(model, allowed, "resp_native_fixture", unified=True)
            status, fresh = call(model, allowed, unified=True)
            assert status == 200 and fresh["id"].startswith("resp_shim_test62_"), fresh


def main():
    if not __debug__ or len(sys.argv) != 2:
        sys.exit("run without -O: python3 history_cutover_smoke.py PATH_TO_GATEWAY")
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="history-cutover-") as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Mock) as upstream:
        upstream.calls, upstream.closed = [], threading.Event()
        thread = threading.Thread(target=upstream.serve_forever, daemon=True)
        thread.start()
        try:
            run(binary, Path(tmp), upstream)
        finally:
            upstream.shutdown()
            thread.join()
    print("PASS: synthetic legacy scopes denied; only mapped roots resumed by their channel")


if __name__ == "__main__":
    main()
