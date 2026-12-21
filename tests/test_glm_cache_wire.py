"""GLM origin -> real gateway -> client and on-disk ledger. Loopback only."""
from contextlib import ExitStack, contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import threading
import time

import pytest

from test_ingress_candidate import candidate_ingress, digest, request

CHAT, RESP, MSG = '/v1/chat/completions', '/v1/responses', '/v1/messages'
FULL, FLASH = 'glm-5.3', 'glm-5.3-flash'
ROUTES = {FULL: (CHAT, RESP), FLASH: (CHAT, RESP, MSG)}


def reply(model, path, uid, stream, cached, usage_enabled):
    assert path in ROUTES[model]
    if path == MSG:
        # Anthropic input excludes both cache reads and writes.
        usage = dict(input_tokens=32-(cached or 0)-2, cache_creation_input_tokens=2, output_tokens=4)
        if cached is not None:
            usage['cache_read_input_tokens'] = cached
        result = dict(type='message', id=uid, role='assistant', model=model, content=[], stop_reason='end_turn', usage=usage)
        frames = [dict(type='message_start', message={**result, 'stop_reason': None, 'usage': dict(input_tokens=0, output_tokens=0)}),
                  dict(type='message_delta', delta=dict(stop_reason='end_turn'), usage=usage), dict(type='message_stop')]
    else:
        prefix, out = ('prompt', 'completion') if path == CHAT else ('input', 'output')
        usage = {prefix+'_tokens': 32, out+'_tokens': 4, 'total_tokens': 36}
        if cached is not None:
            usage[prefix+'_tokens_details'] = dict(cached_tokens=cached)
        if path == RESP:
            if cached is not None:
                details = usage['input_tokens_details']
                details['cache_write_tokens'] = 0
                if model == FLASH:
                    details.update(cached_tokens_per_turn=[cached], input_tokens_per_turn=[32])
            result = dict(id=uid, object='response', model=model, status='completed', output=[], usage=usage)
            frames = [dict(type='response.created', response={**result, 'status': 'in_progress', 'usage': None}),
                      dict(type='response.completed', response=result)]
        else:
            result = dict(id=uid, object='chat.completion', model=model, usage=usage, choices=[
                dict(index=0, finish_reason='stop', message=dict(role='assistant', content='ok'))])
            chunk = dict(id=uid, object='chat.completion.chunk', model=model)
            frames = [dict(chunk, choices=[dict(index=0, delta=dict(content='ok'), finish_reason=None)]),
                      dict(chunk, choices=[dict(index=0, delta={}, finish_reason='stop')])]
            if usage_enabled:
                frames.append(dict(chunk, choices=[], usage=usage))
            frames.append('[DONE]')
    if not stream:
        return result, 'application/json', json.dumps(result).encode()
    data = ''.join(('event: '+f['type']+'\n' if path != CHAT else '') + 'data: ' +
                   (f if isinstance(f, str) else json.dumps(f))+'\n\n' for f in frames)
    return frames, 'text/event-stream', data.encode()


@contextmanager
def origin(model):
    root = os.getenv('GLM_CACHE_KEY_FIXTURE')
    if root:
        from glm_origin_keys import load_key
        key_for_prefix = load_key(root, model)
    else:
        key_for_prefix = lambda ids, salt: (tuple(ids), salt)

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_): pass

        def do_POST(self):
            b = json.loads(self.rfile.read(int(self.headers['content-length'])))
            assert b['model'] == model
            uid = f'req_{len(s.seen)}'
            # Deterministic synthetic token IDs for the text; this is not a tokenizer.
            prompt = {k: b[k] for k in ('input','messages','instructions','system','tools','chat_template_kwargs') if k in b}
            ids = list(json.dumps(prompt, sort_keys=True).encode())
            scope = key_for_prefix(ids, b.get('cache_salt'))
            cached = (9 if scope in s.prefixes else 0) if s.cache == 'reuse' else s.cache
            s.prefixes.add(scope)
            value, ct, raw = reply(model, self.path, uid, b['stream'], cached,
                                   b.get('stream_options', {}).get('include_usage') is True)
            s.seen.append((b, {k.lower(): v for k,v in self.headers.items()}, value, uid))
            self.send_response(200); self.send_header('content-type', ct)
            self.send_header('content-length', str(len(raw))); self.end_headers(); self.wfile.write(raw)

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as s:
        s.cache, s.seen, s.prefixes = 0, [], set()
        t = threading.Thread(target=s.serve_forever, kwargs={'poll_interval': .03}, daemon=True)
        t.start()
        try: yield s
        finally: s.shutdown(); t.join()


def config(root, origins, *, legacy_cache):
    dest = root / 'candidate'; dest.mkdir()
    bindings = {m: dict(target='legacy', namespace=m+'-20261205', version='72c0214', profile='official-first-v1',
                        media_owner='backend', responses_history='stateless', endpoints=[p[4:] for p in ROUTES[m]]) for m in origins}
    if FULL in bindings:
        bindings[FULL]['responses_effort_in_template'] = True
    rules = dict(backend_bindings=bindings, model_routes={m: f'http://127.0.0.1:{s.server_port}' for m,s in origins.items()})
    (dest/'rules.json').write_text(json.dumps(rules))
    common = dict(src_cidrs=['127.0.0.1/32'], models=list(origins), paths=[CHAT, RESP, MSG], max_pending=4, max_concurrency=2)
    callers = {k: dict(common, listeners=['tls'], key_sha256=[digest(k)]) for k in ('alice','bob')}
    callers['bob']['force_include_usage'] = True
    callers['source'] = dict(common, listeners=['plain'], plain_source_compat=True)
    if legacy_cache:
        callers['source']['legacy_binding_cache'] = True
    (dest/'callers.json').write_text(json.dumps(dict(callers=callers)))


def send(server, port, model, path, stream=False, *, tls=None, key=None, session='s1', extra=None, include=True):
    body = dict(model=model, stream=stream)
    if path == RESP: body.update(input='fixed prefix', store=False)
    else: body.update(messages=[dict(role='user', content='fixed prefix')], max_tokens=16)
    if path == CHAT and stream and include: body['stream_options'] = {'include_usage': True}
    before = len(server.seen)
    status, raw = request(port, path, key, {**body, **(extra or {})}, tls, **{
        'X-Session-ID': session, 'X-Dynamo-Session-Id': 'untrusted', 'X-Tenant-Id': 'untrusted'})
    assert status == 200, (status, raw[:300])
    assert len(server.seen) == before+1
    wire, headers, expected, uid = server.seen[-1]
    assert not {'x-session-id','x-dynamo-session-id','x-tenant-id','authorization'} & headers.keys()
    if stream:
        value = [x if x == '[DONE]' else json.loads(x) for line in raw.decode().splitlines()
                 if line.startswith('data:') for x in [line[5:].strip()]]
    else: value = json.loads(raw)
    def usages(obj):
        return [e.get('response', e.get('message', e)).get('usage') for e in (obj if stream else [obj]) if isinstance(e, dict)]
    assert usages(value) == usages(expected), (model, path, value)
    if stream:
        assert len(value) == len(expected)
        assert value[-1] == '[DONE]' if path == CHAT else value[-1]['type'] == expected[-1]['type']
    return wire, uid


def rows(ledger):
    return [json.loads(s) for p in ledger.glob('usage-*.jsonl') for s in p.read_text().splitlines()]


def matrix(server, model, paths, port, tls, key, ledger):
    expected = {}
    for path in paths:
        for stream in (False, True):
            for n in (9, 0, None):
                server.cache = n
                _, uid = send(server, port, model, path, stream, tls=tls, key=key)
                expected[uid] = (n, True)
    if CHAT in paths:
        _, uid = send(server, port, model, CHAT, True, tls=tls, key=key, include=False)
        expected[uid] = (None, False)
    for _ in range(100):
        actual = [r for r in rows(ledger) if r['model'] == model and r['status'] == 200]
        if len(actual) >= len(expected): break
        time.sleep(.02)
    assert len(actual) == len(expected) and {r['up_id'] for r in actual} == expected.keys()
    for r in actual:
        n, present = expected[r['up_id']]
        assert (r['prompt'], r['completion'], r['cached'], r['usage_src']) == (
            32 if present else 0, 4 if present else 0, n or 0, 'upstream' if present else 'missing')
        assert r['cached_measured'] == n


@pytest.fixture
def candidate(tmp_path, request):
    if not os.getenv('RUST_SHIM_BINARY'): pytest.skip('set RUST_SHIM_BINARY')
    legacy_cache = getattr(request, 'param', False)
    (tmp_path/'old-binding-key').write_bytes(b'old-synthetic-binding-key' * 2)
    (tmp_path/'old-binding-key').chmod(0o600)
    env = dict(SHIM_LEGACY_CACHE_BINDING_TENANT='historical-fixture',
               SHIM_LEGACY_CACHE_BINDING_KEY_FILE=str(tmp_path/'old-binding-key')) if legacy_cache else {}
    with ExitStack() as stack:
        origins = {m: stack.enter_context(origin(m)) for m in ROUTES}
        config(tmp_path, origins, legacy_cache=legacy_cache)
        plain, tls, trust = stack.enter_context(candidate_ingress(tmp_path, extra_env=env))
        yield origins, plain, tls, trust


@pytest.mark.parametrize('model', ROUTES)
def test_cache_accounting(candidate, tmp_path, model):
    origins, _, tls, trust = candidate
    matrix(origins[model], model, ROUTES[model], tls, trust, 'alice', tmp_path/'ledger')


@pytest.mark.parametrize('model', ROUTES)
def test_cache_scope(candidate, model):
    origins, plain, tls, trust = candidate
    server = origins[model]; server.cache = 'reuse'
    def once(key, salt, session='s1'):
        b, _ = send(server, tls if key else plain, model, CHAT, key=key, tls=trust if key else None,
                    session=session, extra={} if salt is None else dict(cache_salt=salt))
        hit = server.seen[-1][2]['usage']['prompt_tokens_details']['cached_tokens']
        return b['cache_salt'], hit
    default, n = once('alice', None); assert n == 0
    a, n = once('alice', 'partition-a'); assert a != default and n == 0
    assert once('alice','partition-a','s2') == (a,9)
    b, n = once('alice','partition-b'); assert b not in (default,a) and n == 0
    other, n = once('bob','partition-a'); assert other != a and n == 0
    forged, n = once('bob',a); assert forged != a and n == 0
    for salt in (None, 'partition-a', 'partition-a'):
        ephemeral, n = once(None,salt); assert ephemeral not in (a,b,other) and n == 0
    assert all(s.startswith('v1.') for s in (a,b,other,forged,ephemeral))
    other_model = FLASH if model == FULL else FULL
    w, _ = send(origins[other_model], tls, other_model, CHAT, key='alice', tls=trust, extra=dict(cache_salt='partition-a'))
    assert w['cache_salt'] != a


def test_temperature_reload_per_model(candidate, tmp_path):
    origins, plain, tls, trust = candidate
    path = tmp_path / 'candidate/rules.json'
    rules = json.loads(path.read_text())
    binding = rules['backend_bindings'][FLASH]

    def publish(value):
        if value is None:
            binding.pop('default_temperature')
        else:
            binding['default_temperature'] = value
        tmp = path.with_suffix('.tmp')
        tmp.write_text(json.dumps(rules))
        tmp.replace(path)

    def observe(expected):
        until = time.monotonic() + 6
        while True:
            status, _ = request(plain, CHAT, body=dict(model=FLASH, messages=[
                dict(role='user', content='hello')], stream=False, max_tokens=16))
            assert status == 200
            wire = origins[FLASH].seen[-1][0]
            if wire.get('temperature') == expected:
                assert ('temperature' in wire) == (expected is not None)
                return
            assert time.monotonic() < until
            time.sleep(.15)

    observe(None)
    publish(.1)
    observe(.1)  # no session header
    for api in ROUTES[FLASH]:
        for supplied in ({}, {'temperature': 0}, {'temperature': .73}):
            wire, _ = send(origins[FLASH], tls, FLASH, api, stream=True, tls=trust,
                           key='alice', extra={**supplied, 'top_p': .8})
            assert wire['temperature'] == supplied.get('temperature', .1)
            assert wire['top_p'] == .8
    assert 'temperature' not in send(origins[FULL], plain, FULL, CHAT)[0]
    publish(0)
    observe(0)
    publish(2.1)
    time.sleep(2.5)
    observe(0)  # last valid snapshot remains live
    publish(None)
    observe(None)


def count(server, path):
    value = server.seen[-1][2]
    if isinstance(value, list):
        if path == CHAT: value = value[-2]
        elif path == RESP: value = value[-1]['response']
        else: value = value[-2]
    u = value['usage']
    if path == MSG: return u['cache_read_input_tokens']
    return u['prompt_tokens_details' if path == CHAT else 'input_tokens_details']['cached_tokens']


@pytest.mark.parametrize('candidate', [True], indirect=True)
@pytest.mark.parametrize('model', ROUTES)
def test_shared_prefix_preserves_salt_and_usage(candidate, model, tmp_path):
    origins, plain, tls, trust = candidate
    server = origins[model]
    server.cache = 'reuse'
    hits = set()
    for path in ROUTES[model]:
        for salt in (None, 'explicit-client-salt'):
            server.prefixes.clear()
            hints = dict(prompt_cache_key='fixture-prefix')
            if salt is not None:
                hints['cache_salt'] = salt
            for expected in (0, 9):
                wire, uid = send(server, plain, model, path, stream=salt is None, extra=hints)
                assert wire.get('cache_salt') == salt and ('cache_salt' in wire) == (salt is not None)
                assert wire['prompt_cache_key'] == 'fixture-prefix'
                assert count(server, path) == expected
            hits.add(uid)
            for key in ('alice', 'bob'):
                wire, _ = send(server, tls, model, path, key=key, tls=trust, extra=hints)
                assert wire['cache_salt'] != salt and count(server, path) == 0
    for _ in range(100):
        records = [r for r in rows(tmp_path/'ledger') if r['up_id'] in hits]
        if len(records) >= len(hits):
            break
        time.sleep(.02)
    assert len(records) == len(hits) and {r['up_id'] for r in records} == hits
    assert all((r['cached'], r['cached_measured'], r['usage_src']) == (9, 9, 'upstream') for r in records)
    hints = dict(session_id='fixture', session_params={'id':'fixture'}, routing_key='fixture')
    wire, _ = send(server, plain, model, CHAT, extra=hints)
    assert hints.keys().isdisjoint(wire)
    before = len(server.seen)
    for extra, status in ((dict(store=True), 400), (dict(previous_response_id='resp_fixture'), 404)):
        assert request(plain, RESP, body=dict(model=model, input='fixed prefix', **extra))[0] == status
    assert len(server.seen) == before
