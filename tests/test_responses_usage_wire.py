"""Tencent round 1 issue 13 through the real Rust HTTP entry and local backend."""
import asyncio
from copy import deepcopy
import json

from aiohttp import web
from aiohttp.test_utils import TestServer
import pytest

from shim import shim
from test_dynamo_http import events
from test_rust_http import RustClient
from test_rust_runtime import binding, rust_environment  # noqa: F401

MODEL = 'kimi-k3.1-pro'
PUBLIC_USAGE = {
    'input_tokens': 10, 'output_tokens': 3, 'total_tokens': 13,
    'input_tokens_details': {'cached_tokens': 4, 'cache_write_tokens': 2},
    'output_tokens_details': {'reasoning_tokens': 2, 'tool_output_tokens': 0},
}
INTERNAL_FIELDS = {
    'input_tokens_details': ('input_tokens_per_turn', 'cached_tokens_per_turn'),
    'output_tokens_details': ('output_tokens_per_turn', 'tool_output_tokens_per_turn'),
}


@pytest.mark.parametrize('target', ['router-contract', 'dynamo-contract'])
@pytest.mark.parametrize('stream', [False, True])
@pytest.mark.parametrize('status', ['completed', 'incomplete'])
def test_responses_usage_wire(rust_environment, monkeypatch, target, stream, status):
    async def run():
        calls = []
        current_usage = None
        output = [{'type': 'message', 'id': 'msg_fixture', 'role': 'assistant',
                   'status': 'completed', 'content': [{'type': 'output_text',
                       'text': '{"input_tokens_per_turn": [], "中文": "保留"}',
                       'annotations': []}]}]

        async def backend(request):
            body = await request.json()
            calls.append(body)
            reply = {'id': 'resp_fixture', 'object': 'response', 'model': MODEL,
                     'status': status, 'output': output, 'usage': current_usage,
                     'metadata': {'usage': {'input_tokens_per_turn': []}}}
            if status == 'incomplete':
                reply['incomplete_details'] = {'reason': 'max_output_tokens'}
            if not body.get('stream'):
                # Pretty JSON must be normalized as a complete document.
                return web.Response(content_type='application/json', text=json.dumps(reply, indent=2))
            frames = [{'type': 'response.created', 'response': {
                **reply, 'status': 'in_progress', 'usage': None, 'output': []}},
                {'type': 'response.in_progress', 'response': {**reply, 'status': 'in_progress'}},
                {'type': 'response.output_text.delta', 'delta': output[0]['content'][0]['text']},
                {'type': f'response.{status}', 'response': reply}]
            response = web.StreamResponse(headers={'content-type': 'text/event-stream'})
            await response.prepare(request)
            wire = ''.join('event: ' + frame['type'] + '\r\ndata: ' +
                           json.dumps(frame, ensure_ascii=False) + '\r\n\r\n' for frame in frames).encode()
            for start in range(0, len(wire), 7):
                await response.write(wire[start:start + 7])
            return response

        app = web.Application()
        app.router.add_post('/v1/responses', backend)
        async with TestServer(app) as upstream:
            config = binding(target)
            config.update(profile='official-first-v1', responses_history='shim', history_store='shared')
            rules = {'model_routes': {MODEL: str(upstream.make_url('/')).rstrip('/')},
                     'backend_bindings': {MODEL: config}}
            monkeypatch.setattr(shim, 'rules', lambda: rules)
            async with RustClient({}) as client:
                # Omit only empty placeholders. Populated statistics (including
                # GLM per-turn counts) and other existing values remain intact.
                for internal in [[], [10, 3], None, 0, 'absent']:
                    current_usage = deepcopy(PUBLIC_USAGE)
                    if internal != 'absent':
                        for detail, names in INTERNAL_FIELDS.items():
                            current_usage[detail].update({name: internal for name in names})
                    expected_usage = PUBLIC_USAGE if internal == [] else current_usage
                    request_body = {'model': MODEL, 'input': 'Reply OK.', 'stream': stream,
                                    'max_output_tokens': 16, 'store': True}
                    response = await client.post('/v1/responses', json=request_body)
                    wire = await response.text()
                    assert response.status == 200, wire
                    frames = events(wire) if stream else []
                    replies = [f['response'] for f in frames if 'response' in f] if stream else [json.loads(wire)]
                    assert replies
                    if stream:
                        assert [f['type'] for f in frames] == [
                            'response.created', 'response.in_progress',
                            'response.output_text.delta', f'response.{status}']
                        assert frames[2]['delta'] == output[0]['content'][0]['text']
                        assert replies[0]['usage'] is None
                    for reply in replies[1:] if stream else replies:
                        assert reply['usage'] == expected_usage
                        assert reply['output'] == output
                        assert reply['metadata'] == {'usage': {'input_tokens_per_turn': []}}
                    terminal = replies[-1]
                    assert terminal['status'] == status and terminal['store'] is True
                    assert terminal['id'].startswith('resp_shim_')
                    if status == 'incomplete':
                        assert terminal['incomplete_details'] == {'reason': 'max_output_tokens'}
                    # Stored conversation output remains intact after projection.
                    child = await client.post('/v1/responses', json={**request_body,
                        'previous_response_id': terminal['id'], 'input': 'Continue.',
                        'stream': False, 'store': False})
                    assert child.status == 200, await child.text()
                    child_reply = await child.json()
                    assert child_reply['usage'] == expected_usage
                    assert child_reply['previous_response_id'] == terminal['id']
                    assert output[0] in calls[-1]['input']
    asyncio.run(run())
