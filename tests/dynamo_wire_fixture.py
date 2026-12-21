"""Emit prepared Shim HTTP DTOs for the pinned Dynamo loopback harness."""
import asyncio
import base64
import io
import json
from pathlib import Path
import tempfile

from PIL import Image

from gateway_testkit import capture_wire, worker


async def fixtures():
    image = io.BytesIO()
    Image.new('RGB', (32, 32), 'blue').save(image, 'BMP')
    raw = base64.b64encode(image.getvalue()).decode()
    uri = 'data:image/bmp;base64,' + raw
    with tempfile.TemporaryDirectory(dir='/tmp') as temp:
        async with worker(Path(temp)) as sock:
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
                data.append(await capture_wire(sock, 'deepseek-v4.1-flash-1017', endpoint,
                                               body, dynamo=True))
            return data


if __name__ == '__main__':
    print(json.dumps(asyncio.run(fixtures())))
