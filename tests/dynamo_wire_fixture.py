"""Emit prepared Shim HTTP DTOs for the pinned Dynamo loopback harness."""
import asyncio
import base64
import io
import json
from pathlib import Path
import tempfile

from PIL import Image

from inference_gateway.shim_backend import prepare_backend_request
from inference_gateway.shim_media_adapter import MediaAdapter
from test_backend_handoff import IDENTITY, config, worker


async def fixtures():
    image = io.BytesIO()
    Image.new('RGB', (32, 32), 'blue').save(image, 'BMP')
    raw = base64.b64encode(image.getvalue()).decode()
    uri = 'data:image/bmp;base64,' + raw
    profile = config('dynamo-contract', responses_history='shim', measured_usage=True, media_owner='worker')
    with tempfile.TemporaryDirectory(dir='/tmp') as temp:
        async with worker(Path(temp)) as sock:
            media = MediaAdapter(enabled=True, socket_path=sock)
            await media.start(None)
            try:
                data = []
                for endpoint, part in (
                    ('chat/completions', {'type': 'image_url', 'image_url': {'url': uri}}),
                    ('responses', {'type': 'input_image', 'image_url': uri}),
                    ('messages', {'type': 'image', 'source': {'type': 'base64', 'media_type': 'image/bmp', 'data': raw}}),
                ):
                    body = {'stream': False, 'temperature': 0, 'nvext': {'require_measured_usage': False},
                            'cache_salt': 'untrusted', 'store': True}
                    root = 'input' if endpoint == 'responses' else 'messages'
                    body[root] = [{'role': 'user', 'content': [part]}]
                    if endpoint != 'responses':
                        body['max_tokens'] = 16
                    out = await prepare_backend_request(body, endpoint, profile, IDENTITY,
                                                        [('X-Tenant-ID', 'untrusted')], media,
                                                        authorized_history_expanded=True)
                    data.append({'path': '/v1/' + endpoint, 'body': out.body, 'headers': dict(out.bound.headers)})
                return data
            finally:
                await media.stop(None)


if __name__ == '__main__':
    print(json.dumps(asyncio.run(fixtures())))
