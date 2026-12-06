"""Synthetic backend -> actual HTTP Chat; exercise both SSE usage placements."""
import asyncio
import json
import os
from pathlib import Path

from aiohttp import web
from aiohttp.test_utils import TestServer
from shim import shim
from test_rust_http import RustClient
from test_rust_runtime import binding, rust_environment

DS = 'deepseek-v4.1-flash-1017'
KIMI = 'kimi-k3.1-pro'
PATH = '/v1/chat/completions'
ABSENT = None


def test_chat_cache_wire(rust_environment, monkeypatch):
    capture = []
    baseline = os.environ.get('CACHE_WIRE_EXPECT_BASELINE') == '1'
    # Cache test values are cumulative prompt tokens, never per-choice counts.
    cases = {
        'hit': ({'prompt_tokens_details': {'cached_tokens': 7}}, 7),
        'zero': ({'prompt_tokens_details': {'cached_tokens': 0}}, 0),
        'flat': ({'cached_tokens': 7, 'prompt_tokens_details': {'audio_tokens': 2}}, 7),
        'flat_zero': ({'cached_tokens': 0}, 0),
        'no_details': ({'cached_tokens': 7, 'prompt_tokens_details': None}, 7),
        'null_count': ({'cached_tokens': 7, 'prompt_tokens_details': {'cached_tokens': None}}, 7),
        'alias_conflict': ({'cached_tokens': 7, 'prompt_cache_hit_tokens': 6}, ABSENT),
        'conflict': ({'cached_tokens': 7, 'prompt_tokens_details': {'cached_tokens': 0}}, 0),
        'absent': ({}, ABSENT), 'negative': ({'cached_tokens': -1}, ABSENT),
        'out_of_range': ({'cached_tokens': 17}, ABSENT), 'boolean': ({'cached_tokens': True}, ABSENT),
    }
    async def run():
        calls = []
        extra = {}
        async def backend(req):
            b = await req.json(); calls.append(b['model'])
            model = b['model']; base = dict(id='chat-test', model=model, created=1)
            usage = dict(prompt_tokens=16, completion_tokens=1, total_tokens=17, **extra)
            if not b.get('stream'):
                return web.json_response(dict(base, object='chat.completion', usage=usage,
                    choices=[dict(index=0, message=dict(role='assistant', content='ok'), finish_reason='stop')]))
            chunk = dict(base, object='chat.completion.chunk')
            events = [dict(chunk, choices=[dict(index=0, delta=dict(content='ok'), finish_reason=None)]),
                      dict(chunk, choices=[dict(index=0, delta={}, finish_reason='stop')])]
            if model == DS or b.get('stream_options', {}).get('include_usage'):
                events.append(dict(chunk, choices=[], usage=usage))
            return web.Response(content_type='text/event-stream',text=''.join(
                'data: '+json.dumps(e)+'\r\n\r\n' for e in events)+'data: [DONE]\r\n\r\n')
        app = web.Application(); app.router.add_post(PATH, backend)
        async with TestServer(app) as upstream:
            rules = dict(model_routes=dict.fromkeys([DS, KIMI], str(upstream.make_url('/')).rstrip('/')),
                         backend_bindings={DS:binding('dynamo-contract'), KIMI:{**binding(), 'profile':'official-first-v1'}})
            monkeypatch.setattr(shim, 'rules', lambda:rules)
            async with RustClient({}) as client:
                for model in (DS, KIMI):
                    for case, (extra, expected) in cases.items():
                        if model == DS and case not in ('hit', 'zero', 'absent'): continue
                        for mode in ('json', 'sse', 'sse-default'):
                            b = dict(model=model, messages=[dict(role='user', content='synthetic')], stream=mode!='json')
                            if mode=='sse': b['stream_options']={'include_usage':True}
                            n = len(calls); r = await client.post(PATH, json=b); wire = await r.text()
                            assert calls[n:]==[model]
                            if model==DS and case=='absent':
                                if mode=='json': assert r.status==502
                                else: assert r.status==200 and 'error' in wire and '[DONE]' not in wire
                                continue
                            assert r.status==200, wire
                            if mode=='json': events=[json.loads(wire)]
                            else:
                                lines=[s[6:] for s in wire.splitlines() if s.startswith('data: ')]
                                assert lines[-1]=='[DONE]' and lines.count('[DONE]')==1
                                events=[json.loads(s) for s in lines[:-1]]
                            measured=[e for e in events if isinstance(e.get('usage'),dict)]
                            if model==KIMI and mode=='sse-default':
                                assert not measured
                                continue
                            assert len(measured)==1 and measured[0] is events[-1]
                            u=measured[0]['usage']; assert u['prompt_tokens']==16 and u['total_tokens']==17
                            observed=(u.get('prompt_tokens_details') or {}).get('cached_tokens')
                            want = None if baseline and case in ('flat','flat_zero','no_details','null_count') else expected
                            assert observed==want, (model, case, mode, observed, want)
                            if 'cached_tokens' in extra: assert u['cached_tokens']==extra['cached_tokens']
                            if case=='flat': assert u['prompt_tokens_details']['audio_tokens']==2
                            if mode!='json': assert bool(measured[0]['choices'])==(model==DS)
                            if model==DS: assert (u['prompt_cache_hit_tokens'],u['prompt_cache_miss_tokens'])==(expected,16-expected)
                            if case in ('hit','zero','flat','flat_zero','no_details','conflict','absent'):
                                capture.append(dict(model=model, case=case, mode=mode, wire=wire, expected=want))
    asyncio.run(run())
    if out := os.environ.get('CACHE_WIRE_CAPTURE'):
        Path(out).write_text(json.dumps(capture,indent=2)+'\n')
