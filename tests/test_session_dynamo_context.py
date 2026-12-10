"""Authenticated Rust gateway -> pinned Dynamo HttpService -> typed AsyncEngine input."""
import hashlib
import json
import os
import re

import pytest

from test_dynamo_http import DS, PATHS, payload
from test_ingress_candidate import candidate_ingress, request


@pytest.mark.skipif(not os.environ.get("RUST_SHIM_BINARY"), reason="requires the Rust gateway binary")
@pytest.mark.parametrize("api", PATHS)
def test_dynamo_worker_session_context(tmp_path, dynamo_http, api):
    candidate = tmp_path / "candidate"
    candidate.mkdir()
    binding = dict(target="dynamo-contract", namespace="ds-session-test", profile="compat-v1", version="1",
                   endpoints=list(PATHS), session_affinity_header="X-Session-ID", measured_usage=True,
                   responses_history="shim", isolate_prefix_cache_per_caller=True)
    (candidate / "rules.json").write_text(json.dumps({"model_routes": {DS: dynamo_http["url"]},
                                                     "backend_bindings": {DS: binding}}))
    credentials = {name: "fixture-key-" + name for name in ("channel-a", "channel-b")}
    path = "/v1/" + api
    (candidate / "callers.json").write_text(json.dumps({"callers": {name: {
        "key_sha256": [hashlib.sha256(key.encode()).hexdigest()], "src_cidrs": ["127.0.0.1/32"],
        "listeners": ["tls", "plain"], "paths": [path], "models": [DS],
    } for name, key in credentials.items()}}))
    (dynamo_http["root"] / "case.json").write_text("{}")
    observations = dynamo_http["root"] / "effective.jsonl"

    with candidate_ingress(tmp_path) as (plain, tls, trust):
        # Public TLS serves Chat/Responses; Messages is exercised on authenticated plain ingress.
        port, ctx = (plain, None) if api == "messages" else (tls, trust)

        def send(caller, session=None, spoof=None):
            body = {**payload(api), "model": DS}
            headers = {"X-Session-ID": session} if session is not None else {}
            if spoof is not None:
                # Use the *actual* other channel's observed values, not just an invalid sentinel.
                headers.update({"X-Dynamo-Session-ID": spoof["affinity"], "X-Tenant-ID": spoof["cache_salt"],
                                "Thread-ID": "forged-thread", "X-Dynamo-Parent-Session-ID": "forged-parent",
                                "X-Dynamo-Prefill-Instance-ID": "41", "X-Dynamo-Worker-Instance-ID": "42"})
                body["nvext"] = {"cache_salt": spoof["cache_salt"], "prefill_worker_id": 41, "decode_worker_id": 42}
            offset = observations.stat().st_size if observations.exists() else 0
            status, reply = request(port, path, credentials[caller], body, tls=ctx, **headers)
            assert status == 200, reply
            with observations.open("rb") as records:
                records.seek(offset)
                row, = records.readlines()  # exactly one new engine call; never reuse an older observation
            route = json.loads(row)["route_context"]
            assert route["agent_session"] == route["affinity"]
            assert route["agent_parent"] is route["prefill_worker"] is route["decode_worker"] is None
            assert re.fullmatch(r"v1\.[0-9a-f]{64}", route["cache_salt"])
            if session is not None:
                assert re.fullmatch(r"v1\.[0-9a-f]{64}", route["affinity"])
            else:
                assert route["affinity"] is None
            return route

        a = send("channel-a", "same-public-id")
        b = send("channel-b", "same-public-id")
        assert a["affinity"] != b["affinity"] and a["cache_salt"] != b["cache_salt"]
        assert send("channel-a", "same-public-id", spoof=b) == a
        changed = send("channel-a", "different-public-id")
        assert changed["affinity"] != a["affinity"] and changed["cache_salt"] == a["cache_salt"]
        assert send("channel-a", spoof=b)["cache_salt"] == a["cache_salt"]
