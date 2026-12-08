"""Requested K31 summaries stay consistent across JSON, SSE and stored history."""
import asyncio
from copy import deepcopy
import json

import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from shim import shim
from test_dynamo_http import events
from test_rust_http import RustClient
from test_rust_runtime import binding, rust_environment


@pytest.mark.parametrize('summary', ['auto', 'concise', 'detailed', None])
@pytest.mark.parametrize('stream', [False, True])
@pytest.mark.parametrize('model', ['kimi-k3.1-pro', 'other-model'])
def test_summary_wire_and_history(rust_environment, monkeypatch, summary, stream, model):
    async def run():
        calls = []
        text = '检查输入，然后计算。'
        item = {'id': 'rs_fixture', 'type': 'reasoning', 'summary': [],
                'content': [{'type': 'reasoning_text', 'text': text}]}
        message = {'id': 'msg_fixture', 'type': 'message', 'role': 'assistant',
                   'status': 'completed', 'content': [{'type': 'output_text', 'text': '42', 'annotations': []}]}
        expected = deepcopy(item)
        project = model == 'kimi-k3.1-pro' and summary is not None
        if project:
            expected['summary'] = [{'type': 'summary_text', 'text': text}]
            del expected['content']

        async def backend(request):
            body = await request.json()
            calls.append(body)
            reply = {'id': 'resp_fixture', 'object': 'response', 'model': model,
                     'status': 'completed', 'output': [item, message],
                     'usage': {'input_tokens': 10, 'output_tokens': 8, 'total_tokens': 18,
                               'input_tokens_details': {'cached_tokens': 0}}}
            if not body.get('stream'):
                return web.json_response(reply)
            frames = [
                {'type': 'response.created', 'response': {**reply, 'status': 'in_progress', 'output': [], 'usage': None}},
                {'type': 'response.output_item.added', 'item': {'id': 'rs_fixture', 'type': 'reasoning', 'summary': []}},
                {'type': 'response.content_part.added', 'part': {'type': 'reasoning_text', 'text': ''}, 'content_index': 0},
                {'type': 'response.reasoning_text.delta', 'delta': text[:4], 'content_index': 0},
                {'type': 'response.reasoning_text.delta', 'delta': text[4:], 'content_index': 0},
                {'type': 'response.reasoning_text.done', 'text': text, 'content_index': 0},
                {'type': 'response.content_part.done', 'part': item['content'][0], 'content_index': 0},
                {'type': 'response.output_item.done', 'item': item},
                {'type': 'response.output_text.delta', 'delta': '42', 'content_index': 0},
                {'type': 'response.completed', 'response': reply},
            ]
            response = web.StreamResponse(headers={'Content-Type': 'text/event-stream'})
            await response.prepare(request)
            wire = ''.join('id: event-' + str(i) + '\r\nevent: ' + f['type'] + '\r\ndata: ' +
                           json.dumps({**f, 'sequence_number': i}, ensure_ascii=False) + '\r\n\r\n'
                           for i, f in enumerate(frames)).encode()
            for start in range(0, len(wire), 11):
                await response.write(wire[start:start + 11])
            return response

        app = web.Application()
        app.router.add_post('/v1/responses', backend)
        async with TestServer(app) as upstream:
            config = {**binding(), 'profile': 'official-first-v1', 'responses_history': 'shim', 'history_store': 'shared'}
            monkeypatch.setattr(shim, 'rules', lambda: {'model_routes': {model: str(upstream.make_url('/')).rstrip('/')},
                                                       'backend_bindings': {model: config}})
            async with RustClient({}) as client:
                body = {'model': model, 'input': 'Compute.', 'stream': stream, 'store': True}
                if summary is not None:
                    body['reasoning'] = {'summary': summary}
                r = await client.post('/v1/responses', json=body)
                raw = await r.text()
                assert r.status == 200, raw
                frames = events(raw) if stream else []
                result = frames[-1]['response'] if stream else json.loads(raw)
                assert result['output'] == [expected, message]
                if stream:
                    assert [f['sequence_number'] for f in frames] == list(range(10))
                    assert frames[7]['item'] == expected
                    channel = 'reasoning_summary_text' if project else 'reasoning_text'
                    assert ''.join(f['delta'] for f in frames if f['type'] == f'response.{channel}.delta') == text
                    assert frames[5]['type'] == f'response.{channel}.done'
                    index = 'summary_index' if project else 'content_index'
                    assert all(frames[i][index] == 0 for i in range(2, 7))
                    for i in range(10):
                        assert f'id: event-{i}\n' in raw
                    assert [line[7:] for line in raw.splitlines() if line.startswith('event: ')] == [f['type'] for f in frames]
                child = await client.post('/v1/responses', json={**body, 'stream': False, 'store': False,
                    'previous_response_id': result['id'], 'input': 'Continue.'})
                assert child.status == 200, await child.text()
                assert expected in calls[-1]['input']
    asyncio.run(run())
