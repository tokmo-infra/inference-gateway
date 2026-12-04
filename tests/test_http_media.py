"""Media worker -> actual Shim/backend HTTP, with synthetic inference engines."""
import asyncio
import base64
import io
import json
from pathlib import Path
import tempfile

import pytest
from aiohttp.test_utils import TestClient, TestServer
from PIL import Image

from shim import shim as server
from test_backend_handoff import worker
from test_dynamo_http import PATHS, configure as ds_configure, payload as ds_payload
from test_router_http import configure as kimi_configure, payload as kimi_payload


@pytest.mark.parametrize("backend", ("dynamo", "router"))
@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("fmt", ("PNG", "BMP"))
def test_inline_images_worker_and_native_wire(request, tmp_path, monkeypatch, backend, path, fmt):
    dynamo = backend == "dynamo"
    service = request.getfixturevalue("dynamo_http" if dynamo else "router_http")
    configure = ds_configure if dynamo else kimi_configure
    configure(tmp_path, monkeypatch, service, media_owner="worker")
    if dynamo:
        (service["root"] / "case.json").write_text("{}")
    monkeypatch.setenv("SHIM_MEDIA_ENABLE", "1")
    monkeypatch.setenv("SHIM_MEDIA_SINGLE_TENANT", "isolated-test-tenant")
    monkeypatch.setenv("SHIM_MEDIA_SCOPE_KEY_FILE", str(tmp_path / "scope.key"))
    image = io.BytesIO()
    Image.new("RGB", (32, 32), "blue").save(image, fmt)
    mime = "image/" + fmt.lower()
    encoded = base64.b64encode(image.getvalue()).decode()
    url = f"data:{mime};base64,{encoded}"

    async def run():
        with tempfile.TemporaryDirectory(dir="/tmp") as temp:
            async with worker(Path(temp)) as sock:
                monkeypatch.setenv("SHIM_MEDIA_SOCKET", sock)
                async with TestClient(TestServer(server.create_app())) as client:
                    body = (ds_payload if dynamo else kimi_payload)(path)
                    if path == "messages":
                        part = {"type": "image", "source": {"type": "base64", "media_type": mime, "data": encoded}}
                    elif path == "responses":
                        part = {"type": "input_image", "image_url": url}
                    else:
                        part = {"type": "image_url", "image_url": {"url": url}}
                    key = "input" if path == "responses" else "messages"
                    body[key] = [{"role": "user", "content": [part]}]
                    reply = await client.post("/v1/" + path, json=body)
                    raw = await reply.text()
                    assert reply.status == 200, raw
                    wire = (json.loads((service["root"] / "requests.jsonl").read_text().splitlines()[-1])
                            if dynamo else service.calls[-1][3])
                    text = json.dumps(wire)
                    assert "image/bmp" not in text
                    if fmt == "BMP":
                        assert encoded not in text
                    elif not dynamo:
                        assert encoded in text  # Kimi native PNG is preserved byte-for-byte.
                    assert "image/png" in text or "image/jpeg" in text
    asyncio.run(run())
