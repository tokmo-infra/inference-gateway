import hashlib
import asyncio
import hmac
import importlib.util
import json
import os
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest
from multidict import CIMultiDict

ROOT = Path(__file__).resolve().parents[1] / "deploy/legacy_edge"
sys.path.insert(0, str(ROOT))
import delegation
from patch import patch


@pytest.fixture(autouse=True)
def key(tmp_path, monkeypatch):
    path = tmp_path / "identity.key"
    path.write_bytes(b"x" * 32)
    monkeypatch.setenv("SHIM_DELEGATION_IDENTITY_KEY_FILE", str(path))
    delegation.identity_key.cache_clear()
    yield
    delegation.identity_key.cache_clear()


def req(headers=(), peer="192.0.2.1"):
    return SimpleNamespace(headers=CIMultiDict(headers), remote=peer)


def test_delegation_is_opt_in_and_resolves_alias():
    rules = {"model_alias": {"ds": "ds-version"}, "delegated_models": ["ds-version"]}
    assert delegation.delegated_model({"model": "DS"}, rules) == "ds-version"
    assert delegation.delegated_model({"model": "kimi"}, rules) is None
    assert delegation.delegated_model({"model": "ds"}, {}) is None
    for body in (None, [], {"model": 1}):
        assert delegation.delegated_model(body, rules) is None


def test_authenticated_identity_not_spoofable():
    request = req([(name, "forged") for name in ("X-Shim-History-Tenant", "X-Shim-History-Proof",
                  "X-Dynamo-Session-Id", "X-Tenant-Id", "Authorization", "X-Api-Key")])
    actual = delegation.forwarding_headers(request, caller="customer")
    clean = delegation.forwarding_headers(req(), caller="customer")
    assert actual == clean
    assert actual != delegation.forwarding_headers(req(), caller="another")
    tenant = actual["X-Shim-History-Tenant"]
    assert actual["X-Shim-History-Proof"] == hmac.new(b"x" * 32,
        b"shim-history-tenant/v1\0" + tenant.encode(), hashlib.sha256).hexdigest()
    assert not any(k.lower() in ("authorization", "x-api-key", "x-dynamo-session-id") for k in actual)


def test_private_credentials_stable_across_edges_and_peer_fallback():
    first = delegation.forwarding_headers(req([("Authorization", "Bearer private")], "192.0.2.1"))
    second = delegation.forwarding_headers(req([("Authorization", "Bearer private")], "192.0.2.2"))
    assert first == second
    assert delegation.forwarding_headers(req(peer="192.0.2.1")) != delegation.forwarding_headers(req(peer="192.0.2.2"))
    assert "private" not in str(dict(first))


def test_session_ambiguity_preserved_and_hop_headers_removed():
    h = delegation.forwarding_headers(req([("X-Session-ID", "first"), ("X-Session-ID", "second"),
        ("X_Session_ID", "third")]), caller="one")
    assert h.getall("X-Session-ID") == ["first", "second"]
    assert h["X_Session_ID"] == "third"
    h = delegation.forwarding_headers(req([("X-Session-ID", "one"), ("Connection", "x-session-id")]), caller="one")
    assert "X-Session-ID" not in h


def test_missing_key_fails_closed(monkeypatch):
    monkeypatch.delenv("SHIM_DELEGATION_IDENTITY_KEY_FILE")
    with pytest.raises(KeyError):
        delegation.forwarding_headers(req(), caller="one")


@pytest.fixture
def legacy(tmp_path, monkeypatch):
    root = os.environ.get("SHIM_LEGACY_SNAPSHOT")
    if not root:
        pytest.skip("set SHIM_LEGACY_SNAPSHOT to the read-only production snapshot")
    root = Path(root)
    monkeypatch.syspath_prepend(str(root))
    result = {}
    for kind, filename in (("http", "opt__shim__shim.py"), ("tls", "opt__shim-tls__shim.py")):
        for variant in ("old", "new"):
            source = (root / filename).read_text()
            if variant == "new":
                source = patch(source, kind)
            path = tmp_path / (kind + variant + ".py")
            path.write_text(source)
            spec = importlib.util.spec_from_file_location(kind + variant, path)
            mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(mod)
            result[kind, variant] = mod
    rules = json.loads((root / "opt__shim__shim_rules.json").read_text())
    rules["delegated_models"] = ["deepseek-v4.1-flash-1017"]
    for mod in result.values():
        monkeypatch.setattr(mod, "rules", lambda: rules)
    return result


@pytest.mark.parametrize("kind", ["http", "tls"])
@pytest.mark.parametrize("model", ["kimi-k3.1-pro", "kimi-k3", "glm-5.3", "glm-5.3-flash"])
def test_existing_model_policy_identical(legacy, kind, model):
    cases = [{}, {"temperature": .1, "top_p": .5}, {"thinking": {"type": "disabled"}},
             {"reasoning_effort": "none"}, {"reasoning_effort": "high"},
             {"tool_choice": {"type": "function", "function": {"name": "lookup"}}}]
    for case in cases:
        body = dict(model=model, messages=[{"role": "user", "content": "test"}], **case)
        assert legacy[kind, "old"].adapt(json.loads(json.dumps(body)), "test") == legacy[kind, "new"].adapt(json.loads(json.dumps(body)), "test")


@pytest.mark.parametrize("api,path", [("chat", "/v1/chat/completions"), ("responses", "/v1/responses")])
@pytest.mark.parametrize("explicit", [False, True])
def test_actual_tls_preparation_preserves_client_fields(legacy, api, path, explicit):
    mod = legacy["tls", "new"]
    body = {"model": "deepseek-4.1-flash", "stream": True}
    body.update({"messages": [{"role": "user", "content": "test"}]} if api == "chat" else {"input": "test"})
    if explicit:
        body.update(temperature=.3, top_p=.8, thinking={"type": "enabled"}, reasoning_effort="low")
    request = req([("Content-Type", "application/json"), ("X-Session-ID", "thread-1")])
    result = asyncio.run(mod._prepare(request, 0, "test", "trusted", "key", {"force_include_usage": True},
        path, api, [], json.dumps(body).encode(), False))
    assert isinstance(result, dict)
    actual = json.loads(result["out"])
    expected = dict(body)
    if api == "chat":
        expected["stream_options"] = {"include_usage": True}
    assert actual == expected
    assert result["response_tools"] is None
    assert result["fwd"]["X-Session-ID"] == "thread-1"
    assert result["fwd"]["X-Shim-History-Proof"]


def test_patch_rejects_unexpected_source():
    with pytest.raises(ValueError):
        patch("# source changed", "http")


@pytest.mark.parametrize("path", ["/v1/chat/completions", "/v1/responses", "/v1/messages"])
@pytest.mark.parametrize("model", ["deepseek-4.1-flash", "kimi-k3.1-pro"])
def test_actual_http_handler_wire(legacy, monkeypatch, path, model):
    from aiohttp import web
    from aiohttp.test_utils import TestClient, TestServer

    async def exercise():
        captured = []

        async def receive(request):
            captured.append((await request.json(), request.headers.copy()))
            return web.json_response({"id": "fixture", "object": "chat.completion", "model": model,
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}})

        upstream = web.Application()
        upstream.router.add_route("*", "/{path:.*}", receive)
        async with TestServer(upstream) as server:
            body = {"model": model, "stream": False}
            body.update({"input": "hello", "store": False} if path.endswith("responses") else
                        {"messages": [{"role": "user", "content": "hello"}], "max_tokens": 8})
            for variant in ("old", "new"):
                mod = legacy["http", variant]
                monkeypatch.setattr(mod, "route_for", lambda *args: str(server.make_url("")).rstrip("/"))
                app = web.Application()
                app.router.add_route("*", "/{path:.*}", mod.handle)
                async with TestClient(TestServer(app)) as client:
                    async with client.post(path, json=body, headers={"X-Session-ID": "wire-session"}) as response:
                        assert response.status == 200, await response.text()
                        await response.read()
            if model.startswith("deepseek"):
                actual, headers = captured[-1]
                assert actual == body
                assert headers["X-Session-ID"] == "wire-session"
                assert headers["X-Shim-History-Proof"]
            else:
                assert captured[0][0] == captured[1][0]
                assert "X-Shim-History-Proof" not in captured[1][1]

    asyncio.run(exercise())
