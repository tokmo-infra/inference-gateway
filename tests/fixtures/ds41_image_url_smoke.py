#!/usr/bin/env python3
"""Replay the public DS4.1 image samples through a candidate and real worker.

The upstream listens on localhost and checks image bytes. It does not run a model.
"""
import argparse
import base64
import copy
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import threading
import time
from urllib.error import HTTPError
from urllib.request import ProxyHandler, Request, build_opener

from PIL import Image

MODEL = 'deepseek-v4.1-flash-1017'
HOSTS = 'dummyimage.com,filecdn.minimax.chat'
PATHS = {'anthropic_messages': '/v1/messages', 'openai_chat': '/v1/chat/completions',
         'openai_responses': '/v1/responses'}
MARKER = 'image accepted by test backend'


def output(path, stream):
    if path.endswith('/messages'):
        message = dict(id='msg_fixture', type='message', role='assistant', stop_reason='end_turn',
                       content=[dict(type='text', text=MARKER)],
                       usage=dict(input_tokens=10, output_tokens=2, cache_read_input_tokens=0))
        if not stream:
            return message
        return [('message_start', dict(type='message_start', message={**message, 'stop_reason': None, 'content': []})),
                ('content_block_delta', dict(type='content_block_delta', index=0, delta=dict(type='text_delta', text=MARKER))),
                ('message_delta', dict(type='message_delta', delta=dict(stop_reason='end_turn'), usage=message['usage'])),
                ('message_stop', dict(type='message_stop'))]
    if path.endswith('/responses'):
        response = dict(id='resp_fixture', object='response', status='completed', created_at=1,
                        output=[dict(type='message', role='assistant', content=[dict(type='output_text', text=MARKER)])],
                        usage=dict(input_tokens=10, output_tokens=2, total_tokens=12,
                                   input_tokens_details=dict(cached_tokens=0)))
        if not stream:
            return response
        return [('response.output_text.delta', dict(type='response.output_text.delta', delta=MARKER)),
                ('response.completed', dict(type='response.completed', response=response))]
    usage = dict(prompt_tokens=10, completion_tokens=2, total_tokens=12, prompt_tokens_details=dict(cached_tokens=0))
    if not stream:
        return dict(id='chat_fixture', object='chat.completion', usage=usage,
                    choices=[dict(index=0, message=dict(role='assistant', content=MARKER), finish_reason='stop')])
    return [('', dict(choices=[dict(index=0, delta=dict(content=MARKER))])),
            ('', dict(choices=[dict(index=0, delta={}, finish_reason='stop')], usage=usage)), ('', '[DONE]')]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('gateway', type=Path)
    parser.add_argument('socket', type=Path)
    parser.add_argument('cases', type=Path)
    parser.add_argument('--group', help='optional supplementary socket group for the gateway')
    args = parser.parse_args()
    root = args.cases.resolve().parent
    cases = json.loads(args.cases.read_text())
    observed = []
    opener = build_opener(ProxyHandler({}))

    class Backend(BaseHTTPRequestHandler):
        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            assert all(host not in json.dumps(request) for host in HOSTS.split(','))
            parts = (request.get('input') or request['messages'])[0]['content']
            part, = [p for p in parts if p['type'] in ('image_url', 'input_image', 'image')]
            if 'source' in part:
                assert part['source']['type'] == 'base64'
                encoded = part['source']['data']
            else:
                source = part['image_url']
                if isinstance(source, dict):
                    source = source['url']
                assert source.startswith(('data:image/png;base64,', 'data:image/jpeg;base64,'))
                encoded = source.split(',', 1)[1]
            raw = base64.b64decode(encoded, validate=True)
            assert len(raw) <= 4 * 1024 * 1024
            with Image.open(io.BytesIO(raw)) as image:
                image.load()
                assert image.format in ('PNG', 'JPEG')
                assert not image.getexif() and not image.info.get('icc_profile')
                observed.append((self.path, request.get('stream', False), image.size))
            result = output(self.path, request.get('stream', False))
            if isinstance(result, list):
                data = ''.join((f'event: {event}\n' if event else '') +
                               f'data: {value if isinstance(value, str) else json.dumps(value)}\n\n'
                               for event, value in result).encode()
                content_type = 'text/event-stream'
            else:
                data = json.dumps(result).encode()
                content_type = 'application/json'
            self.send_response(200)
            self.send_header('Content-Type', content_type)
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *_):
            pass

    backend = ThreadingHTTPServer(('127.0.0.1', 0), Backend)
    threading.Thread(target=backend.serve_forever, daemon=True).start()
    rules = {'model_alias':{'deepseek-v4.1-flash': MODEL},
             'model_routes': {MODEL: f'http://127.0.0.1:{backend.server_port}'},
             'backend_bindings': {MODEL: {'target':'dynamo-contract', 'namespace':'ds41-url-smoke',
                 'profile':'performance-default-v1', 'version':'20261205-t01',
                 'endpoints':['chat/completions','messages','responses'], 'responses_history':'shim',
                 'media_owner':'worker', 'measured_usage':True}}}
    rules['model_routes']['text-fixture'] = rules['model_routes'][MODEL]
    rules['backend_bindings']['text-fixture'] = dict(rules['backend_bindings'][MODEL], namespace='text-fixture')
    (root/'rules.json').write_text(json.dumps(rules))
    key = root/'binding.key'
    key.write_bytes(secrets.token_bytes(32))
    key.chmod(0o600)

    def call(port, path, body=None):
        req = Request(f'http://127.0.0.1:{port}{path}',
                      data=json.dumps(body).encode() if body is not None else None,
                      headers={'Content-Type':'application/json'})
        try:
            with opener.open(req, timeout=20) as response:
                return response.status, response.read().decode()
        except HTTPError as response:
            return response.code, response.read().decode()

    for mode in ('unset', 'off', 'on'):
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            port = sock.getsockname()[1]
        env = dict(PATH='/usr/bin:/bin', SHIM_HOST='127.0.0.1', SHIM_PORT=str(port), SHIM_RUNTIME_THREADS='2',
                   SHIM_RULES_PATH=str(root/'rules.json'), SHIM_BINDING_TENANT='ds41-url-smoke',
                   SHIM_BINDING_KEY_FILE=str(key), SHIM_MEDIA_ENABLE='1', SHIM_MEDIA_SOCKET=str(args.socket))
        if mode != 'unset':
            env['SHIM_MEDIA_REMOTE_IMAGES'] = '1' if mode == 'on' else '0'
        cmd = [str(args.gateway.resolve())]
        if args.group:
            cmd = ['sudo', '-n', '-g', args.group, '--', 'env', '-i',
                   *(f'{k}={v}' for k,v in env.items()), *cmd]
        with (root/f'gateway-{mode}.log').open('w') as log:
            process = subprocess.Popen(cmd, env=env, stdout=log, stderr=log, start_new_session=True)
            try:
                deadline = time.monotonic() + 8
                while True:
                    assert process.poll() is None, f'candidate exited in {mode}; see {log.name}'
                    try:
                        if call(port, '/v1/models')[0] == 200:
                            break
                    except OSError:
                        pass
                    assert time.monotonic() < deadline, 'candidate did not become ready'
                    time.sleep(.05)
                for number, protocol, payload in (cases if mode == 'on' else cases[:1]):
                    if protocol == 'openai_responses':
                        payload = {**payload, 'store': False}
                    status, raw = call(port, PATHS[protocol], payload)
                    if mode == 'on':
                        assert status == 200 and MARKER in raw, (number, status, raw[:400])
                        print(f'{number:03d} {protocol} stream={payload["stream"]} HTTP 200 image={observed[-1][2]}', flush=True)
                    else:
                        assert status == 400 and 'media url not supported' in raw and not observed, (mode, status, raw[:400])
                        print(f'{mode}: original URL rejected before dispatch', flush=True)
                if mode == 'on':
                    _, protocol, body = cases[2]
                    status, raw = call(port, PATHS[protocol], {**body, "model": "text-fixture"})
                    assert status == 400 and "media_url_not_supported" in raw, (status, raw[:400])
                    print("Text-only binding rejected original public URL before dispatch", flush=True)
                    for url in ['https://127.0.0.1/image.png', 'http://dummyimage.com/image.png',
                                'https://dummyimage.com:8443/image.png']:
                        modified = copy.deepcopy(body)
                        modified['messages'][0]['content'][0]['image_url']['url'] = url
                        status, raw = call(port, PATHS[protocol], modified)
                        assert status == 400 and 'media_url_not_supported' in raw, (url, status, raw[:400])
                    assert len(observed) == len(cases)
                    print('Blocked loopback IP, HTTP, and alternate HTTPS port; none dispatched', flush=True)
            finally:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, 9)
                    process.wait(timeout=5)
    backend.shutdown()


if __name__ == '__main__':
    main()
