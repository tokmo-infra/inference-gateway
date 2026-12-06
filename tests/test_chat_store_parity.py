"""Chat.store at the actual HTTP edge/core; all origins loopback, no model weights."""

from contextlib import ExitStack, contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import sqlite3
import sys
import threading

import pytest

from test_glm_cache_legacy import HOOK, PINS, child, port
from test_ingress_candidate import CHAT, candidate_ingress, digest, request

DS = "deepseek-v4.1-flash-1017"
K31 = "kimi-k3.1-pro"
FLASH, FULL, K3 = "glm-5.3-flash", "glm-5.3", "kimi-k3"
ALIASES = {"deepseek-4.1-flash": DS, "deepseek-v4.1-flash": DS}
CASES = {
    "omitted": {},
    "true": {"store": True},
    "false": {"store": False},
    "null": {"store": None},
    "string": {"store": "true"},
    "integer": {"store": 1},
    "object": {"store": {}},
}


def rules(urls):
    bindings = {
        m: dict(
            target=target,
            profile=profile,
            version=version,
            namespace="test-" + m,
            endpoints=["chat/completions", "responses"],
            responses_history="shim",
        )
        for m, target, profile, version in [
            (DS, "dynamo-contract", "performance-default-v1", "20261205-t01"),
            (K31, "router-contract", "official-first-v1", "621b730-72c0214"),
            (FLASH, "legacy", "official-first-v1", "72c0214"),
            (FULL, "legacy", "official-first-v1", "72c0214"),
        ]
    }
    bindings[DS]["measured_usage"] = True
    bindings[K31]["router_media_disabled"] = True
    bindings[K3] = dict(
        target="legacy",
        id=K3,
        model_family="generic",
        profile="kimi-k3-legacy-chat-v1",
        version="separate-fixture",
        namespace="separate-k3",
        endpoints=["chat/completions"],
    )
    return dict(model_routes=dict(urls), backend_bindings=bindings, model_alias=ALIASES)


@contextmanager
def native_spy():
    """A forwarding witness; accepting a value here does NOT prove origin semantics."""
    seen = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            b = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            seen.append(b)
            base = dict(id="chatcmpl-fixture", model=b["model"])
            usage = dict(
                prompt_tokens=10,
                completion_tokens=2,
                total_tokens=12,
                prompt_tokens_details={"cached_tokens": 3},
            )
            stop = dict(index=0, finish_reason="stop")
            if b.get("stream"):
                events = [
                    dict(base, choices=[dict(index=0, delta={"content": "OK"}, finish_reason=None)]),
                    dict(base, choices=[dict(stop, delta={})]),
                    dict(base, choices=[], usage=usage),
                ]
                raw = (
                    "".join("data: " + json.dumps(e) + "\n\n" for e in events) + "data: [DONE]\n\n"
                ).encode()
                content = "text/event-stream"
            else:
                raw = json.dumps(
                    dict(
                        base,
                        choices=[dict(stop, message={"role": "assistant", "content": "OK"})],
                        usage=usage,
                    )
                ).encode()
                content = "application/json"
            self.send_response(200)
            self.send_header("content-type", content)
            self.send_header("content-length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        t = threading.Thread(target=server.serve_forever, daemon=True)
        t.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", seen
        finally:
            server.shutdown()
            t.join()


def history_env(root, node):
    key = root / "history.key"
    key.write_bytes(b"local-synthetic-history-" * 2)
    key.chmod(0o600)
    return dict(
        SHIM_HISTORY_ENABLE="1",
        SHIM_HISTORY_DIR=str(root / "history"),
        SHIM_HISTORY_NODE=node,
        SHIM_HISTORY_CLUSTER_KEY_FILE=str(key),
        SHIM_HISTORY_IDENTITY="bearer",
    )


def session_count(root):
    with sqlite3.connect(f"file:{root}/history/responses.sqlite3?mode=ro", uri=True) as conn:
        return conn.execute("select count(*) from sessions").fetchone()[0]


@contextmanager
def gateways(tmp, urls, cache, monkeypatch):
    binary = os.getenv("OLD_RUST_SHIM_BINARY")
    snap = os.getenv("SHIM_GLM_EDGE_SNAPSHOT")
    if not (snap and binary and os.getenv("RUST_SHIM_BINARY")):
        pytest.skip("requires offline old/new gateways and Python edge snapshot")
    assert (
        hashlib.sha256(Path(binary).read_bytes()).hexdigest()
        == "f088639c1a0f41a328b9991e8eda578efd7978d7144e48f05b90d11798b2a028"
    )
    dest = tmp / "candidate"
    dest.mkdir()
    (dest / "rules.json").write_text(json.dumps(rules(urls)))
    policy = dict(src_cidrs=["127.0.0.1/32"], models=[*urls], paths=[CHAT, "/v1/responses"])
    callers = dict(
        source=dict(policy, listeners=["plain"], plain_source_compat=True, legacy_binding_cache=cache),
        keyed=dict(policy, listeners=["tls"], key_sha256=[digest("fixture")]),
    )
    (dest / "callers.json").write_text(json.dumps({"callers": callers}))
    owner = tmp / "old"
    owner.mkdir()
    key = owner / "binding.key"
    key.write_bytes(b"local-synthetic-binding-" * 2)
    key.chmod(0o600)
    env = history_env(tmp, "candidate")
    if cache:
        env.update(SHIM_LEGACY_CACHE_BINDING_TENANT="old", SHIM_LEGACY_CACHE_BINDING_KEY_FILE=str(key))
    with ExitStack() as stack:
        plain, tls, trust = stack.enter_context(candidate_ingress(tmp, extra_env=env))
        op = port()
        core_url = f"http://127.0.0.1:{op}"
        old_rules = rules(urls)
        del old_rules["model_routes"][K3]
        del old_rules["backend_bindings"][K3]
        (owner / "rules").write_text(json.dumps(old_rules))
        stack.enter_context(
            child(
                [binary],
                owner,
                dict(
                    SHIM_RULES_PATH=str(owner / "rules"),
                    SHIM_HOST="127.0.0.1",
                    SHIM_PORT=str(op),
                    SHIM_BINDING_TENANT="old",
                    SHIM_BINDING_KEY_FILE=str(key),
                    SHIM_MEDIA_ENABLE="0",
                    SHIM_FAILURE_LOG_ENABLE="0",
                    SHIM_RUNTIME_THREADS="2",
                    **history_env(owner, "old"),
                ),
                op,
            )
        )
        monkeypatch.syspath_prepend(str(HOOK))
        from patch import patch

        src = Path(snap) / "shim"
        edge = tmp / "edge"
        edge.mkdir()
        code = patch((src / "shim.py").read_text(), "http").encode()
        assert hashlib.sha256(code).hexdigest() == PINS["http"]
        (edge / "edge.py").write_bytes(code)
        for name in ["responses_tools.py", "apply_patch_grammar.py"]:
            shutil.copyfile(src / name, edge / name)
        shutil.copyfile(HOOK / "delegation.py", edge / "delegation.py")
        # K3 is direct native on the old edge, never delegated to the K3.1 owner.
        cfg = dict(
            model_alias=ALIASES,
            delegated_models=[DS, K31, FULL, FLASH],
            default_route="http://127.0.0.1:1",
            model_routes={**dict.fromkeys([DS, K31, FULL, FLASH, *ALIASES], core_url), K3: urls[K3]},
        )
        (edge / "shim_rules.json").write_text(json.dumps(cfg))
        ep = port()
        args = [
            sys.executable,
            "-B",
            "-c",
            f'from edge import app,web;web.run_app(app,host="127.0.0.1",port={ep},access_log=None)',
        ]
        stack.enter_context(child(args, edge, dict(SHIM_DELEGATION_IDENTITY_KEY_FILE=str(key)), ep))
        yield ep, plain, tls, trust
        assert session_count(tmp) == session_count(owner) == 0


def post(port, model, fields, stream, **auth):
    b = dict(model=model, messages=[{"role": "user", "content": "fixture"}], stream=stream, **fields)
    if stream:
        b["stream_options"] = {"include_usage": True}
    status, raw = request(port, CHAT, body=b, **auth)
    if status == 200:
        if stream:
            frames = [line[5:].strip() for line in raw.splitlines() if line.startswith(b"data:")]
            assert frames.count(b"[DONE]") == 1 and frames[-1] == b"[DONE]"
            events = [json.loads(f) for f in frames[:-1]]
            assert not any("error" in e for e in events)
            assert any(c.get("finish_reason") == "stop" for e in events for c in e["choices"])
        else:
            assert json.loads(raw)["choices"][0]["finish_reason"] == "stop"
    return status


def record(wire):
    return "omitted" if "store" not in wire else json.dumps(wire["store"], sort_keys=True)


@pytest.mark.parametrize("cache", [False, True], ids=["ephemeral", "prefix-compat"])
def test_chat_store_matrix(tmp_path, monkeypatch, cache, dynamo_http, router_http):
    # The real Dynamo and Router fixtures use synthetic execution only. The two
    # native GLM paths and the independent K3 have forwarding witnesses instead.
    with ExitStack() as stack:
        spies = {m: stack.enter_context(native_spy()) for m in (FULL, FLASH, K3)}
        urls = {DS: dynamo_http["url"], K31: router_http.url, **{m: s[0] for m, s in spies.items()}}
        old, plain, tls, trust = stack.enter_context(gateways(tmp_path, urls, cache, monkeypatch))

        def observed(m):
            if m == DS:
                p = dynamo_http["root"] / "requests.jsonl"
                return [] if not p.exists() else [json.loads(line) for line in p.read_text().splitlines()]
            if m == K31:
                return [c[3] for c in router_http.calls if c[0] == "D"]
            return spies[m][1]

        for model in [DS, *ALIASES, K31, FLASH, FULL, K3]:
            m = ALIASES.get(model, model)
            for stream in (False, True):
                for label, fields in CASES.items():
                    for who, addr in [("old", old), ("rust", plain)]:
                        before = len(observed(m))
                        status = post(addr, model, fields, stream)
                        rows = observed(m)[before:]
                        trace = (who, model, stream, label, status, [record(r) for r in rows])
                        print(trace)
                        if who == "old":
                            expected = 400 if m == DS and label in ("integer", "string", "object") else 200
                        elif label in ("omitted", "false") or (
                            m in (DS, K31, FLASH) and label in ("true", "null")
                        ):
                            expected = 200
                        else:
                            expected = 400
                        assert status == expected, trace
                        assert len(rows) == int(status == 200), trace
                        if rows:
                            assert rows[0]["model"] == m
                            wanted = record(fields)
                            if who == "rust" and label in ("true", "null"):
                                wanted = "false"
                            if who == "old" and m == DS and label == "null":
                                wanted = "omitted"
                            assert record(rows[0]) == wanted, trace
        # An authenticated caller still uses the upstream's own contract, even
        # on a binding whose anonymous requests normalize store:true to false.
        for m in (DS, K31, FLASH, FULL, K3):
            before = len(observed(m))
            assert post(tls, m, {"store": True}, False, tls=trust, key="fixture") == 200
            rows = observed(m)[before:]
            assert len(rows) == 1 and rows[0]["store"] is True
        for m in (DS, K31, FLASH):
            before = len(observed(m))
            for ref in ["previous_response_id", "conversation", "previous_input_messages"]:
                assert post(plain, m, {"store": True, ref: "not-owned"}, False) == 404
            assert post(plain, m, {"store": True, "background": True}, True) == 400
            status, _ = request(plain, "/v1/responses", body={"model": m, "input": "fixture", "store": True})
            assert status == 400
            assert len(observed(m)) == before
