"""Real loopback TLS + plain transports and management scrape; synthetic backend only."""
import contextlib
import hashlib
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import re
import socket
import threading
import unittest

import test_primary_standby as ps


@unittest.skipUnless(ps.BINARY and ps.TEST_BINARY, 'set both Rust gateway binary paths')
class TLSCallerMetrics(unittest.TestCase):
    def setUp(self):
        self.gw = ps.PrimaryStandby()
        self.addCleanup(self.gw.doCleanups)
        self.gw.setUp()
        self.gw.test_command = [ps.TEST_BINARY, '--exact', 'primary_standby_test_server', '--nocapture']
        self.gw.write('addresses', ['127.0.0.1'])
        cfg = ps.rules('fixture')
        cfg['backend_bindings']['fixture']['endpoints'].append('responses')
        self.gw.write('rules', cfg)
        row = dict(listeners=['plain', 'tls'], src_cidrs=['127.0.0.1/32'],
                   key_sha256=[hashlib.sha256(b'fixture').hexdigest()],
                   max_concurrency=1, max_queue=1, max_pending=3, max_wait_s=30)
        self.gw.write('callers', dict(callers={'fixture': row}))
        self.gw.root.joinpath('ledger').chmod(0o700)
        with socket.socket() as s:
            s.bind(('127.0.0.1', 0))
            self.port = s.getsockname()[1]

    @contextlib.contextmanager
    def gateway(self):
        class Backend(BaseHTTPRequestHandler):
            def do_POST(self):
                n = int(self.headers['Content-Length'])
                body = json.loads(self.rfile.read(n))
                self.server.last_length = n
                if body.get('input') == 'before-headers':
                    self.server.entered.set()
                    self.connection.settimeout(8)
                    if not self.connection.recv(1):
                        self.server.closed.set()
                    return
                if body.get('stream'):
                    self.send_response(200)
                    self.send_header('Content-Type', 'text/event-stream')
                    self.end_headers()
                    self.wfile.write(b'data: {"choices":[{"index":0,"delta":{"content":"ok"}}]}\n\n')
                    self.wfile.flush()
                    self.connection.settimeout(8)
                    if not self.connection.recv(1):
                        self.server.closed.set()
                    return
                if body.get('input') == 'error':
                    status, value = 429, {'error': {'code': 'synthetic_backend_error'}}
                elif body.get('input') == 'upstream-auth':
                    status, value = 403, {'error': {}}
                elif body.get('input'):
                    status, value = 200, {'id': 'resp_fixture', 'usage': {'input_tokens': 7, 'output_tokens': 3,
                        'input_tokens_details': {'cached_tokens': 2}, 'output_tokens_details': {'reasoning_tokens': 1},
                        'reasoning_tokens': 2}}
                else:
                    status, value = 200, {'choices': []}
                data = json.dumps(value).encode()
                self.send_response(status)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *_):
                pass

        with ThreadingHTTPServer(('127.0.0.1', 0), Backend) as server:
            server.closed = threading.Event()
            server.entered = threading.Event()
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            env = dict(self.gw.env, SHIM_TEST_LOCAL_ADDRESSES=str(self.gw.root/'addresses'),
                       SHIM_TEST_BACKEND_PROXY=f'127.0.0.1:{server.server_port}',
                       SHIM_LEGACY_MONITOR_SOURCE='192.0.2.99', SHIM_LEGACY_MONITOR_BIND=f'127.0.0.1:{self.port}',
                       SHIM_BODY_BUDGET_MB='1')
            try:
                with self.gw.listening(env) as proc:
                    self.proc = proc
                    yield server
            finally:
                server.shutdown()
                thread.join()

    def scrape(self):
        status, body = self.gw.get(self.port, '/shim_metrics')
        self.assertEqual(200, status)
        rows = {}
        for line in body.decode().splitlines():
            if line.startswith('#'):
                continue
            name, val = line.rsplit(' ', 1)
            rows[name.removeprefix('tokmo_shim_')] = int(val) if re.fullmatch(r'\d+', val) else float(val)
        return rows

    def wait(self, **gauges):
        def ok():
            rows = self.scrape()
            for name, n in gauges.items():
                key = f'caller_{name}{{caller="fixture"}}' if name in ('queued', 'inflight', 'pending') else name
                if rows.get(key) != n:
                    return False
            return True
        self.gw.wait_until(ok, self.proc)

    def send(self, port, payload, path='/v1/chat/completions'):
        c = self.gw.connection(port)
        self.addCleanup(c.close)
        c.request('POST', path, json.dumps(payload).encode(), {'x-api-key': 'fixture', 'content-type': 'application/json'})
        return c

    def test_completed_rejected_and_usage(self):
        with self.gateway():
            tls, plain = self.gw.tls, self.gw.http
            for port in (plain, tls):
                self.assertEqual(200, self.gw.get(port)[0])
                self.assertEqual(403, self.gw.get(port, key='unregistered-test-value')[0])
                self.assertEqual(404, self.gw.get(port, '/not-a-metric-label')[0])
                for marker, expected in [('ok', 200), ('error', 429), ('upstream-auth', 502)]:
                    with self.send(port, {'model': 'fixture', 'input': marker, 'store': False}, '/v1/responses').getresponse() as r:
                        self.assertEqual(expected, r.status, r.read())
                with self.send(port, {'model': 'typo-not-a-label'}).getresponse() as r:
                    self.assertEqual(404, r.status)
                with self.send(port, {'model': 'fixture', 'messages': []}).getresponse() as r:
                    self.assertEqual(200, r.status, r.read())
            rows = self.scrape()
            for key in ['caller_requests_total{caller="fixture",model="-",api="models",result="2xx"}',
                        'caller_requests_total{caller="fixture",model="fixture",api="responses",result="2xx"}',
                        'caller_requests_total{caller="fixture",model="fixture",api="responses",result="4xx"}',
                        'caller_usage_src_total{caller="fixture",api="chat",usage_src="missing"}',
                        'caller_usage_src_total{caller="fixture",api="responses",usage_src="upstream"}',
                        'caller_requests_total{caller="fixture",model="fixture",api="responses",result="upstream_status"}',
                        'caller_rejected_total{caller="-",reason="invalid_caller_key"}',
                        'caller_rejected_total{caller="fixture",reason="path_not_allowed"}',
                        'caller_rejected_total{caller="fixture",reason="model_not_found"}']:
                self.assertEqual(1, rows[key], key)
            for kind, n in dict(prompt=7, cached=2, completion=3, reasoning=2).items():
                self.assertEqual(n, rows[f'caller_tokens_total{{caller="fixture",model="fixture",api="responses",kind="{kind}"}}'])
            self.assertEqual(2, rows['caller_usage_src_total{caller="fixture",api="responses",usage_src="n/a"}'])
            self.assertEqual(5, sum(v for k, v in rows.items() if k.startswith('caller_requests_total{')))
            self.assertEqual(3, sum(v for k, v in rows.items() if k.startswith('caller_rejected_total{')))
            self.assertNotRegex(str(rows), 'typo-not-a-label|not-a-metric-label|unregistered-test-value|synthetic_backend_error')
            self.wait(queued=0, inflight=0, pending=0, body_reserved_bytes=0)

    def test_cancel_before_response_headers(self):
        with self.gateway() as backend:
            c = self.send(self.gw.tls, {'model': 'fixture', 'input': 'before-headers', 'store': False}, '/v1/responses')
            self.assertTrue(backend.entered.wait(3))
            self.wait(queued=0, inflight=1, pending=1, body_reserved_bytes=backend.last_length)
            c.close()
            self.assertTrue(backend.closed.wait(3))
            self.wait(queued=0, inflight=0, pending=0, body_reserved_bytes=0)
            rows = self.scrape()
            self.assertEqual(1, rows['caller_client_gone_total{caller="fixture",stage="upstream"}'])
            self.assertEqual(1, rows['caller_requests_total{caller="fixture",model="fixture",api="responses",result="client_gone"}'])
            self.assertEqual(1, rows['caller_usage_src_total{caller="fixture",api="responses",usage_src="client_gone"}'])

    def test_real_shared_queue_cancel_and_body_budget(self):
        with self.gateway() as backend:
            stream = {'model': 'fixture', 'stream': True, 'messages': [{'role': 'user', 'content': 'hold'}]}
            data = {'model': 'fixture', 'messages': [{'role': 'user', 'content': 'wait'}]}
            for port in (self.gw.http, self.gw.tls):
                c = self.send(port, stream)
                with c.getresponse() as response:
                    self.assertEqual(200, response.status)
                    self.assertIn(b'data:', response.readline())
                    own = int(port == self.gw.tls)
                    self.wait(queued=0, pending=own, inflight=own, body_reserved_bytes=own * backend.last_length)
                    q = self.send(self.gw.tls, data)
                    self.wait(queued=1, pending=own + 1, inflight=own,
                              body_reserved_bytes=own * backend.last_length + len(json.dumps(data).encode()))
                    with self.send(self.gw.tls, data).getresponse() as overflow:
                        self.assertEqual(429, overflow.status)
                    q.close()
                    self.wait(queued=0, pending=own, inflight=own, body_reserved_bytes=own * backend.last_length)
                c.close()
                self.assertTrue(backend.closed.wait(3), 'upstream stream was not cancelled')
                backend.closed.clear()
                self.wait(queued=0, pending=0, inflight=0, body_reserved_bytes=0)
            rows = self.scrape()
            self.assertEqual(2, rows['caller_client_gone_total{caller="fixture",stage="queue"}'])
            self.assertEqual(1, rows['caller_client_gone_total{caller="fixture",stage="stream"}'])
            self.assertEqual(2, rows['caller_rejected_total{caller="fixture",reason="concurrency_limit"}'])
            self.assertEqual(1, rows['caller_requests_total{caller="fixture",model="fixture",api="chat",result="client_abort"}'])
            self.assertEqual(1, rows['caller_usage_src_total{caller="fixture",api="chat",usage_src="client_abort"}'])
            # A slow Content-Length body reserves its entire length before any upload.
            cap = 1048576
            with contextlib.closing(self.gw.connection(self.gw.tls)) as too_big:
                too_big.putrequest('POST', '/v1/chat/completions')
                too_big.putheader('Content-Length', str(cap + 1))
                too_big.putheader('x-api-key', 'fixture')
                too_big.endheaders()
                with too_big.getresponse() as r:
                    self.assertEqual(413, r.status)
            self.assertEqual(1, self.scrape()['caller_rejected_total{caller="fixture",reason="body_too_large"}'])
            c = self.gw.connection(self.gw.tls)
            self.addCleanup(c.close)
            c.putrequest('POST', '/v1/chat/completions')
            c.putheader('Content-Length', str(cap))
            c.putheader('x-api-key', 'fixture')
            c.endheaders()
            self.wait(pending=1, inflight=0, body_reserved_bytes=cap)
            with self.send(self.gw.tls, data).getresponse() as r:
                self.assertEqual(429, r.status)
            c.close()
            self.wait(pending=0, body_reserved_bytes=0)
            # Chunked uploads charge the bytes received, not the missing header.
            with contextlib.closing(self.gw.connection(self.gw.tls)) as c:
                c.putrequest('POST', '/v1/chat/completions')
                c.putheader('Transfer-Encoding', 'chunked')
                c.putheader('x-api-key', 'fixture')
                c.endheaders()
                c.send(b'4\r\nabcd\r\n')
                self.wait(pending=1, body_reserved_bytes=4)
            self.wait(queued=0, inflight=0, pending=0, body_reserved_bytes=0)
            rows = self.scrape()
            self.assertEqual(1, rows['caller_rejected_total{caller="fixture",reason="body_budget"}'])
            self.assertEqual(cap, rows['body_budget_bytes'])
            self.assertEqual(cap, rows['body_reserved_peak_bytes'])


if __name__ == '__main__':
    unittest.main()
