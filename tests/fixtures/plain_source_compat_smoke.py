#!/usr/bin/env python3
"""Loopback wire contract. On each host: python3 plain_source_compat_smoke.py NEW OLD

OLD is the real unified gateway before plain_source_compat. Only this file, Python
3.8+, openssl, IPv4/IPv6 loopback and the two binaries are needed. All data are synthetic.

Compat Responses: omitted store and store:false go upstream as false. store:true
is 400 invalid_value (param=store). History references, including input references,
are 404 response_not_found (param=previous_response_id) before any backend call.
Inline tool calls/results with IDs remain ordinary request content.
"""
import argparse
from contextlib import ExitStack, closing, contextmanager
from copy import deepcopy
from hashlib import sha256
from http.client import HTTPConnection, HTTPSConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import sqlite3
import ssl
import subprocess
import tempfile
import threading
import time

CHAT, RESP = '/v1/chat/completions', '/v1/responses'
DS, KIMI = 'deepseek-v4.1-flash-1017', 'kimi-k3.1-pro'
V4, V6 = '127.0.0.1', '::1'
KEY = 'synthetic-keyed-control'
AUTH = {'Authorization': 'Bearer ' + KEY}
MARK = 'synthetic-routing-marker'
HINTS = dict.fromkeys(('X-Session-ID', 'Thread-ID', 'X-Parent-Session-ID', 'X-Claude-Code-Agent-ID',
                      'X-Claude-Code-Parent-Agent-ID', 'X-Claude-Code-Session-ID', 'X-Codex-Parent-Thread-ID',
                      'X-Dynamo-Session-ID', 'X-Tenant-ID', 'X-Prompt-Cache-Key', 'Prompt-Cache-Key',
                      'X-Agent-ID', 'X-Agent-Session-ID', 'X-Dynamo-Parent-Session-ID'), MARK)


class Mock(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.calls.append((self.path, {k.lower(): v for k, v in self.headers.items()}, body))
        if self.path == RESP:
            output = [{'type': 'message', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': 'ok'}]}]
            if body.get('tools') and not any(isinstance(i, dict) and i.get('type') == 'function_call_output'
                                             for i in body['input']):
                output = [{'type': 'function_call', 'id': 'fc_fixture', 'call_id': 'call_fixture',
                           'name': 'lookup', 'arguments': '{}', 'status': 'completed'}]
            result = dict(object='response', id='resp_fixture', status='completed', output=output,
                          usage=dict(input_tokens=3, output_tokens=2, total_tokens=5,
                                     input_tokens_details={'cached_tokens': 0}))
        else:
            result = dict(id='chat_fixture', choices=[dict(index=0, message=dict(role='assistant', content='ok'),
                                                          finish_reason='stop')],
                          usage=dict(prompt_tokens=3, completion_tokens=2, total_tokens=5,
                                     prompt_tokens_details={'cached_tokens': 0}))
        data = json.dumps(result).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def policies():
    keyed = dict(listeners=['tls'], src_cidrs=[V4 + '/32'], paths=[CHAT, RESP], models=[DS],
                 key_sha256=[sha256(KEY.encode()).hexdigest()])
    base = {'callers': {'keyed': keyed}}
    combined = deepcopy(base)
    base['callers']['keyed']['paths'].append('/v1/models')  # witness for old snapshot retention
    for name, cidr, models, paths in [('prod', V4 + '/32', [DS, KIMI], [CHAT, RESP]),
                                      ('test', V6 + '/128', [DS], [CHAT])]:
        combined['callers'][name] = dict(plain_source_compat=True, listeners=['plain'], src_cidrs=[cidr],
                                         models=models, paths=paths)
    return base, combined


def write(path, value):
    tmp = path.with_suffix('.new')
    tmp.write_text(json.dumps(value))
    tmp.replace(path)


def wait(check, what):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(.04)
    raise AssertionError('timed out: ' + what)


def ports(host):
    with ExitStack() as stack:
        result = []
        for ip in (host, V4, V4):
            sock = stack.enter_context(socket.socket(socket.AF_INET6 if ip == V6 else socket.AF_INET))
            sock.bind((ip, 0))
            result.append(sock.getsockname()[1])
        return result


def request(host, port, path, body=None, headers=None, tls=None):
    conn = HTTPSConnection(host, port, context=tls, timeout=5) if tls else HTTPConnection(host, port, timeout=5)
    with closing(conn):
        return exchange(conn, path, body, headers)


def exchange(conn, path, body, headers):
    conn.request('GET' if body is None else 'POST', path, None if body is None else json.dumps(body),
                 {'Content-Type': 'application/json', **(headers or {})})
    resp = conn.getresponse()
    return resp.status, json.loads(resp.read() or b'{}'), resp.getheader('X-Tokmo-Request-Id')


class Fixture:
    def __init__(self, root, mock):
        self.root, self.calls = root, mock.calls
        self.policy, self.log = root / 'callers.json', root / 'gateway.log'
        for name in ('ledger', 'reasons'):
            (root / name).mkdir(mode=0o700)
        for name in ('binding', 'cluster'):
            (root / name).write_bytes(sha256(('synthetic-' + name).encode()).digest())
        (root / 'cert.cnf').write_text('[req]\ndistinguished_name=dn\nx509_extensions=ext\n[dn]\n[ext]\n'
                                      'subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n')
        subprocess.run(['openssl', 'req', '-config', 'cert.cnf', '-x509', '-newkey', 'rsa:2048', '-nodes',
                        '-days', '1', '-subj', '/CN=fixture', '-keyout', 'tls.key', '-out', 'tls.crt'],
                       cwd=root, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, check=True)
        self.trust = ssl.create_default_context(cafile=str(root / 'tls.crt'))
        common = dict(version='1', endpoints=['chat/completions', 'responses'], responses_history='shim',
                      history_store='shared')
        write(root / 'rules', {'model_routes': dict.fromkeys([DS, KIMI], f'http://127.0.0.1:{mock.server_port}'),
                              'backend_bindings': {DS: dict(common, target='dynamo-contract', namespace='ds',
                                  profile='fixture-v1', measured_usage=True, session_affinity_header='X-Session-ID'),
                                  KIMI: dict(common, target='router-contract', namespace='k31', profile='official-first-v1',
                                             router_media_disabled=True, history_require_identity=True)}})

    @contextmanager
    def process(self, binary, host=V4):
        self.host = host
        self.plain, self.tls, self.mgmt = ports(host)
        env = dict(PATH=os.environ['PATH'], SHIM_HOST='[::1]' if host == V6 else host,
                   SHIM_PORT=str(self.plain), SHIM_TLS_BIND=V4, SHIM_TLS_PORT=str(self.tls),
                   SHIM_MANAGEMENT_PORT=str(self.mgmt), SHIM_REQUIRE_UNIFIED_INGRESS='1',
                   SHIM_RULES_PATH='rules', SHIM_INGRESS_CALLERS_PATH='callers.json',
                   SHIM_BINDING_TENANT='synthetic', SHIM_BINDING_KEY_FILE='binding',
                   SHIM_HISTORY_ENABLE='1', SHIM_HISTORY_IDENTITY='bearer', SHIM_HISTORY_DIR='history',
                   SHIM_HISTORY_NODE='test61', SHIM_HISTORY_CLUSTER_KEY_FILE='cluster',
                   SHIM_TLS_CERT='tls.crt', SHIM_TLS_KEY='tls.key', SHIM_FAILURE_LOG_ENABLE='0',
                   SHIM_FAILURE_REASON_DIR='reasons', SHIM_LEDGER_DIR='ledger', SHIM_MEDIA_ENABLE='0',
                   SHIM_RUNTIME_THREADS='2', SHIM_SHUTDOWN_SECONDS='1')
        with self.log.open('w') as log:
            p = subprocess.Popen([str(binary)], cwd=self.root, env=env, stdout=log, stderr=subprocess.STDOUT)
            try:
                yield p
            finally:
                if p.poll() is None:
                    p.terminate()
                    try:
                        p.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        p.kill()
                        p.wait()
                        raise

    def ready(self, p):
        def check():
            assert p.poll() is None, self.log.read_text()
            try:
                return request(V4, self.mgmt, '/shim_health')[1].get('runtime') == 'rust'
            except OSError:
                return False
        wait(check, 'gateway readiness')

    def rejected_config(self, binary, policy, label, reasons):
        write(self.policy, policy)
        with self.process(binary) as p:
            try:
                code = p.wait(timeout=4)
            except subprocess.TimeoutExpired:
                raise AssertionError(f'{label}: gateway accepted the policy') from None
            log = self.log.read_text().lower()
            assert code > 0 and any(s in log for s in reasons), (label, code, log)

    def call(self, path, body, *, headers=None, tls=False, error=None, conn=None):
        before = len(self.calls)
        if conn is None:
            status, value, rid = request(V4 if tls else self.host, self.tls if tls else self.plain, path, body,
                                         headers, self.trust if tls else None)
        else:
            status, value, rid = exchange(conn, path, body, headers)
        if error:
            e = value.get('error', {})
            actual = (status, e.get('code'), e.get('param'))
            assert actual[:len(error)] == error, (path, error, actual)
            assert len(self.calls) == before, f'{error}: rejected request reached backend'
            return
        assert status == 200 and len(self.calls) == before + 1, (path, status, value, len(self.calls) - before)
        wirepath, h, wire = self.calls[before]
        assert wirepath == path and wire['model'] == body['model'], (wirepath, wire['model'])
        return value, rid, h, wire

    def ledger(self, rid):
        def rows():
            return [r for p in (self.root / 'ledger').glob('usage-*.jsonl') for line in p.read_text().splitlines()
                    if line.endswith('}') and (r := json.loads(line)).get('rid') == rid]
        wait(rows, 'usage ledger for ' + rid)
        row, = rows()
        return row['caller'], row['auth'], row['listener']

    def history_counts(self):
        path = self.root / 'history' / 'responses.sqlite3'
        with closing(sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)) as db:
            return db.execute('SELECT (SELECT count(*) FROM sessions), (SELECT count(*) FROM turns)').fetchone()


def chat(model=DS, **fields):
    return dict(model=model, messages=[dict(role='user', content='fixture')], **fields)


def responses(**fields):
    return {'model': DS, 'input': 'fixture', **fields}


MISSING = (403, 'missing_caller_key')
INVALID = (403, 'invalid_caller_key')
HISTORY = (404, 'response_not_found', 'previous_response_id')


def rollback(f, old, base, combined):
    f.rejected_config(old, combined, 'rollback cold start', ('invalid caller policy',))
    write(f.policy, base)
    with f.process(old) as p:
        f.ready(p)
        f.call(CHAT, chat(), error=MISSING)
        original, _, _, _ = f.call(RESP, responses(store=True), tls=True, headers=AUTH)
        parent = original['id']
        assert parent.startswith('resp_shim_') and original['store'] is True
        assert f.history_counts() == (1, 1)
        write(f.policy, combined)
        wait(lambda: 'caller reload rejected; retaining last valid snapshot' in f.log.read_text(),
             'old gateway observing and rejecting the opt-in file')
        assert p.poll() is None
        f.call(CHAT, chat(), error=MISSING)
        f.call(CHAT, chat(), headers={'X-API-Key': 'unknown'}, error=INVALID)
        f.call(CHAT, chat(), tls=True, headers=AUTH)
        assert request(V4, f.tls, '/v1/models', headers=AUTH, tls=f.trust)[0] == 200
    print('PASS old binary: cold start and observed reload rejection; prior keyed policy retained', flush=True)
    return parent


def config_contract(f, new, good):
    # Each invalid file differs from an accepted one by exactly one property.
    policy_errors = ('invalid caller policy', 'invalid caller configuration')
    for field, value in [('allow_keyless_src', True), ('key_sha256', []),
                         ('key_sha256', [sha256(b'synthetic-other').hexdigest()]),
                         ('listeners', None), ('listeners', ['plain', 'tls']),
                         ('src_cidrs', ['127.0.0.0/24']), ('src_cidrs', ['::/64']),
                         ('src_cidrs', ['127.0.0.1/32', '127.0.0.2/32']),
                         ('paths', None), ('models', None)]:
        cfg = deepcopy(good)
        p = cfg['callers']['prod']
        if value is None:
            del p[field]
        else:
            p[field] = value
        f.rejected_config(new, cfg, f'{field}={value}', policy_errors)
    for other in [dict(good['callers']['keyed'], listeners=['plain'], src_cidrs=['127.0.0.0/24']),
                  dict(good['callers']['test'], src_cidrs=[V4 + '/32'])]:
        cfg = deepcopy(good)
        # Move the keyed policy as a whole, so rejection cannot be caused by a duplicate key.
        cfg['callers']['keyed' if 'key_sha256' in other else 'test'] = other
        f.rejected_config(new, cfg, 'overlap', ('overlap',))


def assert_ephemeral(f, reply, source):
    _, rid, headers, body = reply
    assert f.ledger(rid) == (source, 'plain_source_compat', 'plain')
    assert not {'authorization', 'x-api-key', 'x-tokmo-caller-key', 'cookie'} & headers.keys()
    assert MARK not in json.dumps([headers, body]), 'unscoped routing hint reached backend'
    return headers


def tool_replay(f):
    tool = dict(type='function', name='lookup', description='fixture', parameters={'type': 'object', 'properties': {}})
    prompt = {'role': 'user', 'content': 'look up the fixture'}
    first, _, _, wire = f.call(RESP, responses(input=[prompt], tools=[tool]))
    assert wire['store'] is False and wire['tools'][0]['name'] == 'lookup'
    issued, = first['output']
    assert issued['type'] == 'function_call' and issued['name'] == 'lookup'
    result = dict(type='function_call_output', id='fco_fixture', call_id=issued['call_id'], output='INLINE-RESULT')
    full = [prompt, issued, result]
    again, _, _, wire = f.call(RESP, responses(input=full, tools=[tool], store=False))
    assert again['output'][0]['type'] == 'message' and wire['input'] == full and wire['store'] is False
    assert 'previous_response_id' not in wire
    # Chat carries its own tool exchange too; call_id/tool_call_id are correlation, not stored history.
    transcript = [prompt, dict(role='assistant', tool_calls=[dict(id='call_fixture', type='function',
                  function=dict(name='lookup', arguments='{}'))]),
                  dict(role='tool', tool_call_id='call_fixture', content='INLINE-RESULT')]
    _, _, _, wire = f.call(CHAT, {'model': DS, 'messages': transcript})
    assert wire['messages'] == transcript


def prod_contract(f, parent):
    unknown = {'Authorization': 'Bearer synthetic-unknown', 'X-Tokmo-Caller-Key': 'unknown-token',
              'X-API-Key': 'unknown-api', 'X-Tokmo-Caller-Name': MARK, 'Cookie': MARK}
    # Known keys belong to their real policy. Mixing one into another credential slot must not downgrade it.
    for slot in ('Authorization', 'X-Tokmo-Caller-Key', 'X-API-Key'):
        h = {**unknown, slot: ('Bearer ' if slot == 'Authorization' else '') + KEY}
        f.call(CHAT, chat(), headers=h, error=INVALID)
    for h, error in [({}, MISSING), (unknown, INVALID)]:
        f.call(CHAT, chat(), tls=True, headers=h, error=error)
    f.call('/v1/models', None, headers=AUTH, tls=True, error=(404, 'path_not_allowed'))
    stable = [f.call(CHAT, chat(), tls=True, headers={**HINTS, **AUTH}) for _ in range(2)]
    assert f.ledger(stable[0][1]) == ('keyed', 'key', 'tls')
    for k in ('x-tenant-id', 'x-dynamo-session-id'):
        assert stable[0][2][k] == stable[1][2][k] != MARK
    child, _, _, _ = f.call(RESP, responses(previous_response_id=parent, store=False), tls=True, headers=AUTH)
    assert child['previous_response_id'] == parent, 'keyed control could not resume actual old root'
    stored = f.history_counts()
    assert stored == (1, 1)
    seen = {stable[0][2]['x-tenant-id'], stable[0][2]['x-dynamo-session-id']}
    with closing(HTTPConnection(f.host, f.plain, timeout=5)) as conn:
        conn.connect()
        original_socket = conn.sock
        for supplied in ({}, {**HINTS, **unknown}, {**HINTS, **unknown}):
            reply = f.call(CHAT, chat(prompt_cache_key=MARK, agent_id=MARK, session_id=MARK),
                           headers=supplied, conn=conn)
            headers = assert_ephemeral(f, reply, 'prod')
            assert conn.sock is original_socket, 'expected three requests on the same TCP connection'
            vals = [headers['x-tenant-id'], headers.get('x-dynamo-session-id'), reply[3].get('prompt_cache_key')]
            current = {x for x in vals if x is not None}
            assert all(current) and not current.intersection(seen), 'routing scope reused across requests'
            seen.update(current)
    salts = []
    for _ in range(2):
        reply = f.call(CHAT, chat(KIMI, cache_salt=MARK, prompt_cache_key=MARK), headers=HINTS)
        assert_ephemeral(f, reply, 'prod')
        salts.append(reply[3]['cache_salt'])
    assert salts[0] and salts[1] and salts[0] != salts[1]
    for fields in ({}, {'store': False}):
        reply = f.call(RESP, responses(prompt_cache_key=MARK, **fields), headers=HINTS)
        assert_ephemeral(f, reply, 'prod')
        value, _, h, wire = reply
        assert wire['store'] is False and value['store'] is False and value['previous_response_id'] is None
        assert h['x-tenant-id'] not in seen and 'previous_response_id' not in wire
        seen.add(h['x-tenant-id'])
    f.call(RESP, responses(store=True), error=(400, 'invalid_value', 'store'))
    # All history references return the same unavailable-history envelope, including native and existing Shim IDs.
    references = [{'previous_response_id': parent}, {'previous_response_id': value['id']},
                  {'conversation': 'conv_fixture'}, {'previous_input_messages': ['fixture']},
                  {'input': [{'type': 'item_reference', 'id': 'msg_fixture'}]}, {'input': [{'id': 'msg_fixture'}]},
                  {'input': [{'role': 'user', 'content': [{'type': 'item_reference', 'id': 'msg_fixture'}]}]}]
    for fields in references:
        f.call(RESP, responses(store=False, **fields), error=HISTORY)
    tool_replay(f)
    assert f.history_counts() == stored, 'anonymous requests added history rows'
    return seen


def run(new, old, f):
    base, combined = policies()
    parent = rollback(f, old, base, combined)
    config_contract(f, new, combined)
    write(f.policy, combined)
    with f.process(new) as p:
        f.ready(p)
        prod_scopes = prod_contract(f, parent)
        # Remove only IPv4 compat. IPv6 compat and the keyed TLS policy remain configured.
        no_prod = deepcopy(combined)
        del no_prod['callers']['prod']
        write(f.policy, no_prod)
        def applied():
            return request(V4, f.plain, '/v1/models')[1].get('error', {}).get('code') == 'missing_caller_key'
        wait(applied, 'IPv4 grant removal')
        f.call(CHAT, chat(), error=MISSING)
        f.call(CHAT, chat(), headers={'X-API-Key': 'unknown'}, error=INVALID)
    write(f.policy, combined)
    with f.process(new, V6) as p:
        f.ready(p)
        h = assert_ephemeral(f, f.call(CHAT, chat(), headers=HINTS), 'test')
        assert h['x-tenant-id'] not in prod_scopes
        f.call(CHAT, chat(KIMI), error=(404, 'model_not_found', 'model'))
        f.call(RESP, responses(), error=(404, 'path_not_allowed'))
    print('PASS candidate: policy validation, real IPv4/IPv6 sources, TLS, stateless wire, tool replay and scope')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('new', type=Path)
    parser.add_argument('old', type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error('run without -O; assertions are required')
    new, old = (p.resolve(strict=True) for p in (args.new, args.old))
    with tempfile.TemporaryDirectory(prefix='plain-source-wire-') as tmp, ThreadingHTTPServer((V4, 0), Mock) as mock:
        mock.calls = []
        thread = threading.Thread(target=mock.serve_forever, daemon=True)
        thread.start()
        try:
            run(new, old, Fixture(Path(tmp), mock))
        finally:
            mock.shutdown()
            thread.join()


if __name__ == '__main__':
    main()
