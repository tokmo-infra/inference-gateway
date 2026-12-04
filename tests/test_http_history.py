import asyncio
import json

import pytest
from aiohttp.test_utils import TestClient, TestServer

from shim import shim as server
from shim.response_history import HistoryCluster, LocalHistory
from test_dynamo_http import configure as ds_configure, payload as ds_payload, events
from test_router_http import configure as kimi_configure, payload as kimi_payload


@pytest.mark.parametrize("backend", ("dynamo", "router"))
@pytest.mark.parametrize("stream", (False, True))
@pytest.mark.parametrize("history_store", ("local", "shared"))
def test_history_owner_public_store_and_tenant_isolation(request, tmp_path, monkeypatch, backend, stream, history_store):
    dynamo = backend == "dynamo"
    service = request.getfixturevalue("dynamo_http" if dynamo else "router_http")
    configure = ds_configure if dynamo else kimi_configure
    configure(tmp_path, monkeypatch, service, responses_history="shim", history_store=history_store)
    if dynamo:
        (service["root"] / "case.json").write_text("{}")

    async def run():
        history = (HistoryCluster(LocalHistory(tmp_path / "history"), "a", b"c" * 32)
                   if history_store == "shared" else None)
        async with TestClient(TestServer(server.create_app(history=history))) as client:
            body = (ds_payload if dynamo else kimi_payload)("responses", stream)
            body.update(input="remember CEDAR", store=True)
            reply = await client.post("/v1/responses", json=body)
            raw = await reply.text()
            assert reply.status == 200, raw
            responses = [e["response"] for e in events(raw) if "response" in e] if stream else [json.loads(raw)]
            assert all(r["store"] is True and r["previous_response_id"] is None for r in responses)
            parent = responses[-1]["id"]
            body.update(input="repeat it", store=False, stream=False, previous_response_id=parent)
            reply = await client.post("/v1/responses", json=body)
            child = await reply.json()
            assert reply.status == 200 and child["store"] is False, child
            assert child["previous_response_id"] == parent
            wire = (json.loads((service["root"] / "requests.jsonl").read_text().splitlines()[-1])
                    if dynamo else service.calls[-1][3])
            assert "CEDAR" in json.dumps(wire) and "repeat it" in json.dumps(wire)
            assert not wire.get("store") and not wire.get("previous_response_id")
            for field in ("conversation", "previous_input_messages"):
                invalid = await client.post("/v1/responses", json={**body, field: "unsupported"})
                assert invalid.status == 400, await invalid.text()
                await invalid.read()
            # Simulate another trusted identity using the same store: ownership
            # derives from server context, not from a client tenant header.
            gateway = client.server.app[server.CONTRACT]
            gateway.tenant = "different-isolated-tenant"
            reply = await client.post("/v1/responses", json=body, headers={"X-Tenant-ID": "isolated-test-tenant"})
            assert reply.status == 404, await reply.text()
            await reply.read()
    asyncio.run(run())


def test_instructions_only_response_can_be_stored(dynamo_http, tmp_path, monkeypatch):
    ds_configure(tmp_path, monkeypatch, dynamo_http, history_store="local")
    (dynamo_http["root"] / "case.json").write_text("{}")

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = ds_payload("responses")
            body.pop("input")
            body.update(instructions="Reply OK.", store=True)
            reply = await client.post("/v1/responses", json=body)
            value = await reply.json()
            assert reply.status == 200 and value["store"] is True, value
            child = await client.post("/v1/responses", json={**ds_payload("responses"),
                "previous_response_id": value["id"]})
            assert child.status == 200, await child.text()
            await child.read()
    asyncio.run(run())
