"""Real launcher/gateway candidate tests; loopback sockets and synthetic inventory only."""
import contextlib
import hashlib
import http.client
import json
import os
from pathlib import Path
import socket
import ssl
import subprocess
import tempfile
import time
import unittest

LAUNCH = Path(__file__).resolve().parents[1] / 'scripts/start-shim'
BINARY = os.environ.get('RUST_SHIM_BINARY')
BACKEND = 'http://192.0.2.40:18000'


def rules(model, route=BACKEND):
    return {'model_routes': {model: route}, 'backend_bindings': {model: {
        'target': 'legacy', 'profile': 'fixture', 'version': '1', 'namespace': 'fixture',
        'endpoints': ['messages']}}}


@unittest.skipUnless(BINARY, 'set RUST_SHIM_BINARY to built gateway')
class PrimaryStandby(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = self.root = Path(tmp.name)
        (root / 'bin').mkdir()
        (root / 'bin/tokmo-gateway').symlink_to(Path(BINARY).resolve())
        (root / 'binding').write_bytes(b'k' * 32)
        (root / 'ledger').mkdir()
        (root / 'cert.conf').write_text('[req]\nprompt=no\ndistinguished_name=dn\nx509_extensions=ext\n'
                                        '[dn]\nCN=localhost\n[ext]\nsubjectAltName=IP:127.0.0.1\n')
        subprocess.run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
                        '-config', 'cert.conf', '-keyout', 'tls.key', '-out', 'cert'], cwd=root,
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        with contextlib.ExitStack() as stack:
            sockets = [stack.enter_context(socket.socket()) for _ in range(3)]
            for s in sockets:
                s.bind(('127.0.0.1', 0))
            self.http, self.tls, self.mgmt = (s.getsockname()[1] for s in sockets)
        self.inventory = dict(service_ip='192.0.2.10', a2_62_addresses=['192.0.2.20'],
                              a1_61_addresses=['192.0.2.30'], direct_backend_origins=[BACKEND],
                              http_port=self.http, tls_port=self.tls, management_port=self.mgmt)
        self.write('topology', self.inventory)
        self.write('rules', rules('before'))
        self.write('callers', {'callers': {'fixture': {'listeners': ['plain', 'tls'],
                   'src_cidrs': ['127.0.0.1/32'], 'paths': ['/v1/models'],
                   'key_sha256': [hashlib.sha256(b'fixture').hexdigest()]}}})
        self.env = dict(SHIM_HOME=str(root), SHIM_PRIMARY_STANDBY_CONFIG=str(root/'topology'),
                        SHIM_PRIMARY_STANDBY_NODE='A1/61', SHIM_PRIMARY_STANDBY_MODE='stage',
                        SHIM_RULES_PATH=str(root/'rules'), SHIM_INGRESS_CALLERS_PATH=str(root/'callers'),
                        SHIM_BINDING_KEY_FILE=str(root/'binding'), SHIM_BINDING_TENANT='offline',
                        SHIM_TLS_CERT=str(root/'cert'), SHIM_TLS_KEY=str(root/'tls.key'),
                        SHIM_FAILURE_LOG_ENABLE='0', SHIM_LEDGER_DIR=str(root/'ledger'), SHIM_RUNTIME_THREADS='2')
        self.ctx = ssl.create_default_context(cafile=str(root/'cert'))

    def write(self, name, data):
        temp = self.root / (name + '.new')
        temp.write_text(json.dumps(data))
        temp.replace(self.root / name)

    def command(self, *args, ok=False, env=None):
        p = subprocess.run([LAUNCH, *args], env=self.env if env is None else env,
                           capture_output=True, text=True, timeout=5)
        self.assertEqual(p.returncode == 0, ok, (args, p.stdout, p.stderr))
        return p.stdout if ok else p.stderr

    def get(self, port, path='/v1/models', key='fixture'):
        c = (http.client.HTTPSConnection('127.0.0.1', port, context=self.ctx, timeout=1)
             if port == self.tls else http.client.HTTPConnection('127.0.0.1', port, timeout=1))
        try:
            c.request('GET', path, headers={'x-api-key': key})
            r = c.getresponse()
            return r.status, json.loads(r.read())
        finally:
            c.close()

    def test_modes_and_conflicting_configuration(self):
        check = '--check-primary-standby'
        for node, mode in [('A2/62','primary'), ('A1/61','maintenance-owner')]:
            env = dict(self.env, SHIM_PRIMARY_STANDBY_NODE=node, SHIM_PRIMARY_STANDBY_MODE=mode)
            plan = self.command(check, ok=True, env=env)
            self.assertIn(f'http=192.0.2.10:{self.http} tls=192.0.2.10:{self.tls} management=127.0.0.1:{self.mgmt}', plan)
            self.assertIn('refusing public bind', self.command('--primary-standby', env=env))
        for key, value in [('SHIM_PRIMARY_STANDBY_MODE', 'primary'), ('SHIM_PRIMARY_STANDBY_MODE','auto'),
                           ('SHIM_INGRESS_IMPLEMENTATION', 'legacy'), ('SHIM_IMPLEMENTATION', 'python'),
                           ('SHIM_HOST','0.0.0.0'), ('SHIM_TLS_BIND','::'), ('SHIM_PORT','8080'),
                           ('SHIM_UPSTREAM',BACKEND), ('SHIM_HISTORY_PLACEMENT','balanced'),
                           ('SHIM_HISTORY_PEER_URL',BACKEND), ('SHIM_PEER_PORT','9000')]:
            with self.subTest(key=key, value=value):
                self.command(check, env=dict(self.env, **{key:value}))
        self.command('--primary-standby', env={'SHIM_HOME':str(self.root)})
        self.command(env=dict(self.env, SHIM_INGRESS_IMPLEMENTATION='legacy'))
        env = self.env.copy()
        del env['SHIM_INGRESS_CALLERS_PATH']
        self.command(check, env=env)
        for port in (self.http, self.tls, self.mgmt):
            with socket.socket() as s:
                self.assertNotEqual(s.connect_ex(('127.0.0.1', port)), 0)

    def test_forbidden_routes_before_binding(self):
        for ip in ['192.0.2.10', '192.0.2.20', '192.0.2.30', '192.0.2.99', '127.0.0.1', 'shim.invalid']:
            self.write('rules', rules('unsafe', [BACKEND, 'http://' + ip + ':18000']))
            self.command('--check-primary-standby')
        self.write('rules', {**rules('fallback'), 'default_route': BACKEND})
        self.assertIn('default_route', self.command('--primary-standby'))
        self.write('rules', {'model_routes': {'unbound': BACKEND}})
        self.command('--check-primary-standby')
        self.write('rules', rules('valid'))
        self.write('topology', dict(self.inventory, service_ip='0.0.0.0'))
        self.command('--check-primary-standby')

    def test_staged_listeners_and_reload(self):
        plan = self.command('--check-primary-standby', ok=True)
        self.assertIn(f'http=127.0.0.1:{self.http} tls=127.0.0.1:{self.tls}', plan)
        log_path = self.root/'log'
        with log_path.open('w') as log:
            proc = subprocess.Popen([LAUNCH], env=dict(self.env, SHIM_INGRESS_IMPLEMENTATION='primary-standby'),
                                    stdout=log, stderr=subprocess.STDOUT)
        def until(fn):
            deadline = time.monotonic() + 8
            while proc.poll() is None and time.monotonic() < deadline:
                try:
                    if fn():
                        return
                except OSError:
                    pass
                time.sleep(.04)
            self.fail(log_path.read_text())
        try:
            until(lambda: self.get(self.mgmt, '/shim_health')[1]['runtime'] == 'rust')
            # A wildcard listener would also accept another loopback address on Linux.
            for port in (self.http, self.tls, self.mgmt):
                with socket.socket() as s:
                    s.settimeout(.5)
                    self.assertNotEqual(s.connect_ex(('127.0.0.2', port)), 0)
            for port in (self.http, self.tls):
                self.assertEqual(self.get(port)[1]['data'][0]['id'], 'before')
                self.assertEqual(self.get(port, key='wrong')[0], 403)
            self.write('rules', rules('bad', 'http://192.0.2.30:18000'))
            until(lambda: 'rules reload rejected' in log_path.read_text())
            self.assertEqual(self.get(self.tls)[1]['data'][0]['id'], 'before')
            self.write('rules', rules('after'))
            until(lambda: self.get(self.http)[1]['data'][0]['id'] == 'after')
            proc.terminate()
            self.assertEqual(proc.wait(timeout=5), 0)
        finally:
            if proc.poll() is None:
                proc.kill(); proc.wait()


if __name__ == '__main__':
    unittest.main()
