"""Real launcher/gateway candidate tests; loopback sockets and synthetic inventory only."""
import contextlib
import copy
import fcntl
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import ssl
import subprocess
import tempfile
import threading
import time
import unittest

LAUNCH = Path(__file__).resolve().parents[1] / 'scripts/start-shim'
BINARY = os.environ.get('RUST_SHIM_BINARY')
TEST_BINARY = os.environ.get('RUST_SHIM_TEST_BINARY')
BACKEND = 'http://192.0.2.40:18000'
MODES = [('A2/62', 'primary'), ('A1/61', 'maintenance-owner')]


def rules(model, route=BACKEND):
    return {'model_routes': {model: route}, 'backend_bindings': {model: {
        'target': 'legacy', 'profile': 'fixture', 'version': '1', 'namespace': 'fixture',
        'endpoints': ['messages', 'chat/completions']}}}


def review_v2(anchor, wg, lan2, lan1, both=False):
    def for_node(lan):
        return {'public': {'http': [anchor], 'tls': [anchor]},
                'wireguard': {'http': [wg] if both else [], 'tls': [wg]},
                'lan': {'http': [lan], 'tls': []}}
    return {'version': 2, 'a2_62': for_node(lan2), 'a1_61': for_node(lan1)}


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
                                        '[dn]\nCN=localhost\n[ext]\nsubjectAltName=IP:127.0.0.1,IP:::1\n')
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
        self.reviewed = {'wireguard': ['192.0.2.10'], 'lan': ['192.0.2.10'], 'public': []}
        self.write('reviewed-destinations', self.reviewed)
        self.write('rules', rules('before'))
        self.write('callers', {'callers': {'fixture': {'listeners': ['plain', 'tls'],
                   'src_cidrs': ['127.0.0.1/32', '::1/128'],
                   'paths': ['/v1/models', '/v1/chat/completions'],
                   'key_sha256': [hashlib.sha256(b'fixture').hexdigest()]}}})
        self.env = dict(SHIM_HOME=str(root), SHIM_PRIMARY_STANDBY_CONFIG=str(root/'topology'),
                        SHIM_PRIMARY_STANDBY_REVIEWED_DESTINATIONS_PATH=str(root/'reviewed-destinations'),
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
        if not ok:
            self.assertNotIn('candidate checked:', p.stdout)
        return p.stdout if ok else p.stderr

    def connection(self, port, address='127.0.0.1'):
        return (http.client.HTTPSConnection(address, port, context=self.ctx, timeout=5)
                if port == self.tls else http.client.HTTPConnection(address, port, timeout=5))

    def get(self, port, path='/v1/models', key='fixture', address='127.0.0.1'):
        c = self.connection(port, address)
        try:
            c.request('GET', path, headers={'x-api-key': key})
            r = c.getresponse()
            body = r.read()
            return r.status, json.loads(body) if r.getheader('Content-Type') == 'application/json' else body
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
        self.assertIn('primary-standby inputs require', self.command(env={
            'SHIM_HOME': str(self.root), 'SHIM_INGRESS_IMPLEMENTATION': 'legacy',
            'SHIM_PRIMARY_STANDBY_REVIEWED_DESTINATIONS_PATH': str(self.root/'reviewed-destinations'),
        }))
        env = self.env.copy()
        del env['SHIM_INGRESS_CALLERS_PATH']
        self.command(check, env=env)
        for port in (self.http, self.tls, self.mgmt):
            with socket.socket() as s:
                self.assertNotEqual(s.connect_ex(('127.0.0.1', port)), 0)

    def test_preflight_requires_independent_destination_review(self):
        key = 'SHIM_PRIMARY_STANDBY_REVIEWED_DESTINATIONS_PATH'
        check = '--check-primary-standby'
        self.assertIn('reviewed destination coverage checked', self.command(check, ok=True))
        env = self.env.copy()
        del env[key]
        self.assertIn(f'missing {key}', self.command(check, env=env))
        self.assertIn('absolute path', self.command(check, env=dict(self.env, **{key: 'reviewed'})))
        self.assertIn('cannot read reviewed destinations', self.command(
            check, env=dict(self.env, **{key: str(self.root/'missing')})))
        for reviewed in ({'wireguard': ['192.0.2.10'], 'public': []},
                         {'wireguard': ['192.0.2.10'], 'lan': ['192.0.2.10']},
                         dict(self.reviewed, lan=[]), dict(self.reviewed, wireguard=[]),
                         dict(self.reviewed, lan=['192.0.2.0/24']), dict(self.reviewed, lan=['lan.invalid'])):
            with self.subTest(reviewed=reviewed):
                self.write('reviewed-destinations', reviewed)
                self.assertIn('reviewed', self.command(check))

    def test_review_refuses_uncovered_destinations_before_public_start(self):
        for path, address, reason in [
            ('lan', '192.0.2.11', 'not covered by service_ip'),
            ('wireguard', '2001:db8::10', 'not covered by service_ip'),
            ('public', '192.0.2.12', 'not covered by service_ip'),
            ('lan', '0.0.0.0', 'not an allowed unicast IP'),
            ('wireguard', '::', 'not an allowed unicast IP'),
            ('lan', '::ffff:192.0.2.10', 'not an allowed unicast IP'),
        ]:
            with self.subTest(path=path, address=address):
                # An additional destination must not be hidden by an already covered IP.
                self.write('reviewed-destinations', dict(self.reviewed, **{path: ['192.0.2.10', address]}))
                self.assertIn(reason, self.command('--check-primary-standby'))
                for node, mode in [('A2/62', 'primary'), ('A1/61', 'maintenance-owner')]:
                    env = dict(self.env, SHIM_PRIMARY_STANDBY_NODE=node, SHIM_PRIMARY_STANDBY_MODE=mode)
                    self.assertIn(reason, self.command('--primary-standby', env=env))

    def test_preflight_supports_a_single_ipv6_address(self):
        self.write('topology', dict(self.inventory, service_ip='2001:db8::10'))
        self.write('reviewed-destinations', {
            'wireguard': ['2001:db8::10'], 'lan': ['2001:0db8:0:0:0:0:0:10'], 'public': ['2001:db8::10'],
        })
        env = dict(self.env, SHIM_PRIMARY_STANDBY_NODE='A2/62', SHIM_PRIMARY_STANDBY_MODE='primary')
        plan = self.command('--check-primary-standby', ok=True, env=env)
        self.assertIn(f'http=[2001:db8::10]:{self.http} tls=[2001:db8::10]:{self.tls}', plan)
        self.assertIn('external ownership not verified', plan)

    def test_local_business_ports_require_explicit_roles_on_both_owners(self):
        wg = '192.0.2.90'
        self.write('topology', dict(self.inventory, non_identity_addresses=[wg]))
        review = review_v2('192.0.2.10', wg, '192.0.2.20', '192.0.2.30')
        review['version'] = 3
        review['a2_62']['loopback'] = {'http': True, 'tls': False}
        review['a1_61']['loopback'] = {'http': False, 'tls': True}
        self.write('reviewed-destinations', review)
        for (node, mode), local_http in zip(MODES, (True, False)):
            env = dict(self.env, SHIM_PRIMARY_STANDBY_NODE=node, SHIM_PRIMARY_STANDBY_MODE=mode)
            plan = self.command('--check-primary-standby', ok=True, env=env)
            self.assertEqual(f'127.0.0.1:{self.http}' in plan, local_http)
            self.assertEqual(f'127.0.0.1:{self.tls}' in plan, not local_http)
            self.assertIn('refusing public bind', self.command('--primary-standby', env=env))
        for version, roles in ((2, None), (3, None), (3, [True, False]), (3, {'http': True})):
            bad = copy.deepcopy(review)
            bad['version'] = version
            if version == 2:
                del bad['a2_62']['loopback']
            bad['a1_61']['loopback'] = roles
            self.write('reviewed-destinations', bad)
            self.command('--check-primary-standby')
        for bad in (dict(review, version=2), dict(review, a1_61={
                k: v for k, v in review['a1_61'].items() if k != 'loopback'})):
            self.write('reviewed-destinations', bad)
            self.command('--check-primary-standby')

    def test_multi_preflight_pins_exact_roles_on_each_owner(self):
        wg = '2001:db8::90'
        review = review_v2('192.0.2.10', wg, '192.0.2.20', '192.0.2.30')
        # Repeated roles across paths collapse to one socket; a repeated literal inside a list fails.
        review['a2_62']['lan']['tls'] = [wg]
        self.write('topology', dict(self.inventory, non_identity_addresses=[wg, '192.0.2.98']))
        self.write('reviewed-destinations', review)
        for (node, mode), lan in zip(MODES, ('192.0.2.20', '192.0.2.30')):
            env = dict(self.env, SHIM_PRIMARY_STANDBY_NODE=node, SHIM_PRIMARY_STANDBY_MODE=mode)
            result = self.command('--check-primary-standby', ok=True, env=env)
            self.assertIn(f'http=192.0.2.10:{self.http},{lan}:{self.http} '
                          f'tls=192.0.2.10:{self.tls},[{wg}]:{self.tls} management=127.0.0.1:{self.mgmt}', result)
        env = dict(self.env, SHIM_PRIMARY_STANDBY_NODE='A2/62', SHIM_PRIMARY_STANDBY_MODE='primary')
        cases = [
            ('public', 'tls', [], 'listener roles must match'),
            ('wireguard', 'tls', [], 'at least one HTTP or TLS'),
            ('lan', 'http', ['192.0.2.20'], 'not an allowed inventory address'),
            ('wireguard', 'tls', ['192.0.2.30'], 'must not establish node identity'),
            ('wireguard', 'tls', ['::'], 'not an allowed inventory address'),
            ('wireguard', 'tls', ['::ffff:192.0.2.10'], 'not an allowed inventory address'),
            ('wireguard', 'tls', [wg, '2001:0db8:0:0:0:0:0:90'], 'duplicate reviewed'),
        ]
        for path, role, addresses, error in cases:
            with self.subTest(path=path, role=role, addresses=addresses):
                invalid = copy.deepcopy(review)
                invalid['a1_61'][path][role] = addresses
                self.write('reviewed-destinations', invalid)
                self.assertIn(error, self.command('--check-primary-standby', env=env))
        del review['a1_61']['lan']['tls']
        self.write('reviewed-destinations', review)
        self.assertIn('invalid reviewed destinations', self.command('--check-primary-standby', env=env))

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

    def test_partial_legacy_monitor(self):
        # Fixed listener + real TCP, actual leaf expiry/reload, synthetic local files only.
        with socket.socket() as sock:
            sock.bind(('127.0.0.1',0)); port=sock.getsockname()[1]
        env=dict(self.env, SHIM_LEGACY_MONITOR_BIND=f'127.0.0.1:{port}', SHIM_LEGACY_MONITOR_SOURCE='192.0.2.63')
        check='--check-primary-standby'
        for bad in [dict(env, SHIM_LEGACY_MONITOR_BIND=f'0.0.0.0:{port}'),
                    dict(env, SHIM_LEGACY_MONITOR_BIND=f'192.0.2.30:{port}'),
                    dict(env, SHIM_LEGACY_MONITOR_BIND=f'127.0.0.1:{self.mgmt}'),
                    dict(env, SHIM_LEGACY_MONITOR_SOURCE='0.0.0.0/0')]:
            self.command(check,env=bad)
        self.command(check, env=env, ok=True)
        # Sign a leaf with a short real validity window; no changes to system time.
        import datetime
        def stamp(seconds):
            return (datetime.datetime.now(datetime.timezone.utc)+datetime.timedelta(seconds=seconds)).strftime('%y%m%d%H%M%SZ')
        root=self.root; good=(root/'cert').read_bytes(); (root/'index').touch();(root/'serial').write_text('01\n')
        (root/'ca.cnf').write_text('[ca]\ndefault_ca=c\n[c]\ndatabase=index\nnew_certs_dir=.\nserial=serial\n'
            'certificate=cert\nprivate_key=tls.key\ndefault_md=sha256\npolicy=p\nx509_extensions=server\n[p]\ncommonName=supplied\n[server]\nbasicConstraints=CA:false\nsubjectAltName=IP:127.0.0.1\n')
        subprocess.run(['openssl','req','-new','-key','tls.key','-subj','/CN=localhost','-out','leaf.req'],cwd=root,check=True,capture_output=True)
        subprocess.run(['openssl','ca','-batch','-notext','-config','ca.cnf','-in','leaf.req','-out','short.crt','-startdate',stamp(-60),'-enddate',stamp(14)],cwd=root,check=True,capture_output=True)
        short=(root/'short.crt').read_bytes();(root/'cert').write_bytes(short)
        def fp(pem):return hashlib.sha256(ssl.PEM_cert_to_DER_cert(pem.decode())).hexdigest()
        with (root/'monitor.log').open('w') as log:
            proc=subprocess.Popen([LAUNCH,'--primary-standby'],env=env,stdout=log,stderr=subprocess.STDOUT)
        def until(fn):
            deadline=time.monotonic()+25
            while time.monotonic()<deadline and proc.poll() is None:
                try:
                    if fn():return
                except OSError:pass
                time.sleep(.08)
            self.fail((root/'monitor.log').read_text())
        def cert_swap(value):
            p=root/'cert.next';p.write_bytes(value);p.replace(root/'cert')
        def health():return self.get(port,'/shim_health')
        def installed():
            # Pin to the fingerprint of the actually presented leaf, not the file on disk.
            ctx=ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT);ctx.check_hostname=False;ctx.verify_mode=ssl.CERT_NONE
            with socket.create_connection(('127.0.0.1',self.tls),timeout=2) as raw:
                with ctx.wrap_socket(raw,server_hostname='localhost') as s:return hashlib.sha256(s.getpeercert(True)).hexdigest()
        try:
            until(lambda:health()[0]==200);state=health()[1]
            # Keep a verified TLS connection across leaf expiry. A new verifying
            # client would reject the expired certificate before sending HTTP.
            pinned=ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT); pinned.check_hostname=False; pinned.verify_mode=ssl.CERT_NONE
            probe=http.client.HTTPSConnection('127.0.0.1',self.tls,context=pinned,timeout=3); self.addCleanup(probe.close)
            probe.connect(); self.assertEqual(hashlib.sha256(probe.sock.getpeercert(True)).hexdigest(),fp(short))
            probe.request('GET','/shim_health'); res=probe.getresponse()
            self.assertEqual((res.status,json.loads(res.read())),(200,{'ok':True}))
            self.assertTrue(state['ok'] and state['rules_ok'] and state['callers_ok'] and state['tls']['listening'])
            self.assertEqual([],state['why']);self.assertEqual(state['tls']['sha256'],fp(short));self.assertEqual(installed(),fp(short))
            self.assertEqual(404,self.get(port,'/metrics')[0]);self.assertEqual(404,self.get(port,'/v1/models')[0]);self.assertEqual(200,self.get(self.mgmt,'/metrics')[0]);self.assertEqual(404,self.get(self.http,'/shim_metrics')[0]);
            cert_swap(b'not a cert');until(lambda:health()[1]['tls']['reload_pending']);self.assertEqual(health()[1]['tls']['last_error'],'cannot decode certificate leaf');self.assertEqual(health()[0],200);self.assertEqual(installed(),fp(short))
            until(lambda:health()[0]==503);code,state=health();self.assertFalse(state['ok']);self.assertFalse(state['tls']['cert_ok']);self.assertIn('tls_cert_expired',state['why']);self.assertIn(b'tokmo_shim_tls_ready 0\n',self.get(port,'/shim_metrics')[1])
            probe.request('GET','/shim_health'); res=probe.getresponse()
            self.assertEqual((res.status,json.loads(res.read())),(503,{'ok':False})); probe.close()
            cert_swap(good);until(lambda:health()[0]==200);self.assertEqual(health()[1]['tls']['sha256'],installed());self.assertEqual(installed(),fp(good));self.assertFalse(health()[1]['tls']['reload_pending']);self.assertIsNone(health()[1]['tls']['last_error'])
            self.assertEqual(self.get(self.tls,'/shim_health',key=''),(200,{'ok':True}))
            self.assertEqual(404,self.get(self.tls,'/shim_metrics')[0]);
            # No public name for unimplemented metrics and no internal gateway data.
            reg=json.loads((root/'callers').read_bytes());row=reg['callers']['fixture'];reg['callers']['plain-only']=dict(row,listeners=['plain'],key_sha256=[hashlib.sha256(b'unused').hexdigest()]);self.write('callers',reg)
            until(lambda:health()[1]['callers_n']==2)
            metrics=self.get(port,'/shim_metrics')[1];self.assertIn(b'tokmo_shim_tls_ready 1\n',metrics);self.assertIn(b'tokmo_shim_caller_pending_limit{caller="fixture"} 0',metrics);self.assertNotIn(b'plain-only',metrics);self.assertNotIn(b'shim_inflight',metrics);self.assertIn(b'tokmo_shim_body_reserved_bytes 0\n',metrics)
        finally:
            if proc.poll() is None:proc.terminate()
            try:proc.wait(5)
            except subprocess.TimeoutExpired:proc.kill();proc.wait()

    def test_legacy_process_metrics(self):
        with socket.socket() as s:
            s.bind(('127.0.0.1', 0)); port=s.getsockname()[1]
        node='fixture"\\node'
        env=dict(self.env, SHIM_LEGACY_MONITOR_BIND=f'127.0.0.1:{port}',
                 SHIM_LEGACY_MONITOR_SOURCE='192.0.2.63', SHIM_NODE=node,
                 SHIM_TLS_FIRST_REQ_S='1', SHIM_TLS_KEEPALIVE='.25', SHIM_TLS_MAX_CONN_PER_IP='1')
        def health(): return self.get(port,'/shim_health')[1]
        def metrics():
            samples = self.get(port,'/shim_metrics')[1].decode().splitlines()
            return {k:float(v) for k,v in (line.rsplit(' ',1) for line in samples if line and not line.startswith('#'))}
        def value(suffix): return metrics()['tokmo_shim_'+suffix]
        start=time.time()
        (self.root/'ledger').chmod(0o700)
        with (self.root/'serving.log').open('w') as log:
            proc=subprocess.Popen([LAUNCH,'--primary-standby'],env=env,stdout=log,stderr=subprocess.STDOUT)
        try:
            self.wait_until(lambda:self.get(port,'/shim_health')[0]==200,proc)
            h=health(); m=metrics(); prefix='tokmo_shim_'
            self.assertEqual(h['node'],node);self.assertTrue(h['version'].startswith('tokmo-gateway '))
            escaped=node.replace('\\','\\\\').replace('"','\\"')
            self.assertEqual(m[prefix+f'tls_info{{version="{h["version"]}",node="{escaped}"}}'],1)
            self.assertLessEqual(abs(start-m[prefix+'process_start_time_seconds']),3)
            self.assertEqual(h['tls']['port'],self.tls);self.assertIsNone(h['tls']['last_error'])
            self.assertEqual(h['ledger'],{'dir':str(self.root/'ledger'),'records':0,'errors':0})
            self.assertEqual(h['routes'],rules('before')['model_routes']);self.assertIsNone(h['default_route'])
            self.assertEqual(value('callers_config_reloads_total'),1)
            last=value('callers_config_last_success_timestamp_seconds');self.assertGreaterEqual(last,start-1)
            self.assertEqual(value('callers_config_errors_total'),0);self.assertEqual(value('rules_load_errors_total'),0)
            self.assertIsNone(h['rules_error']);self.assertIsNone(h['callers_error'])
            reg=json.loads((self.root/'callers').read_text());mtime=h['rules_mtime']
            self.write('rules',{'model_routes':'private-test-value'});self.write('callers',{'callers':{}})
            self.wait_until(lambda:health()['rules_error'] and health()['callers_error'],proc)
            h=health();self.assertTrue(h['ok'] and h['callers_ok'] and h['rules_ok'])
            self.assertEqual(h['rules_mtime'],mtime);self.assertEqual(h['routes'],rules('before')['model_routes'])
            self.assertNotIn('private-test-value',json.dumps(h));self.assertEqual(h['callers_n'],1)
            self.assertEqual(value('callers_config_reloads_total'),1);self.assertEqual(value('callers_config_last_success_timestamp_seconds'),last)
            self.assertGreaterEqual(value('callers_config_errors_total'),1);self.assertGreaterEqual(value('rules_load_errors_total'),1)
            self.write('rules',rules('after'));self.write('callers',reg)
            self.wait_until(lambda:health()['rules_error'] is None and health()['callers_error'] is None,proc)
            self.assertGreater(health()['rules_mtime'],mtime);self.assertEqual(health()['routes'],rules('after')['model_routes'])
            self.assertEqual(value('callers_config_reloads_total'),2);self.assertGreater(value('callers_config_last_success_timestamp_seconds'),last)
            self.assertEqual(value('tls_connections'),0);self.assertEqual(value('tls_first_request_timeouts_total'),0)
            with socket.create_connection(('127.0.0.1',self.tls)) as raw:
                # No handshake: an accepted TCP socket is not an open TLS connection.
                raw.sendall(b'not tls');self.assertEqual(value('tls_connections'),0)
            for n,proto in enumerate(['http/1.1','h2'],1):
                self.ctx.set_alpn_protocols([proto])
                with socket.create_connection(('127.0.0.1',self.tls)) as raw, self.ctx.wrap_socket(raw,server_hostname='127.0.0.1') as tls:
                    self.assertEqual(tls.selected_alpn_protocol(),proto)
                    self.wait_until(lambda:value('tls_connections')==1,proc)
                    self.wait_until(lambda:value('tls_first_request_timeouts_total')==n,proc)
                    self.assertEqual(value('tls_connections'),0)
            self.ctx.set_alpn_protocols(['http/1.1'])
            c=http.client.HTTPSConnection('127.0.0.1',self.tls,context=self.ctx,timeout=3)
            try:
                c.request('GET','/shim_health');r=c.getresponse();self.assertEqual(r.status,200);r.read()
                self.wait_until(lambda:value('tls_connections')==0,proc)
                self.assertEqual(value('tls_first_request_timeouts_total'),2)
            finally:c.close()
            # Only the fixture ledger is touched. Plain appends don't enter the TLS totals.
            def invalid_request(port):
                c=self.connection(port)
                try:
                    c.request('POST','/v1/chat/completions',b'!',{'x-api-key':'fixture'})
                    r=c.getresponse();self.assertEqual(r.status,400);r.read()
                finally:c.close()
            invalid_request(self.http);invalid_request(self.tls)
            self.wait_until(lambda:health()['ledger']['records']==1,proc)
            (self.root/'ledger').rename(self.root/'detached')
            invalid_request(self.tls)
            self.wait_until(lambda:health()['ledger']['errors']==1,proc)
            self.assertEqual(health()['ledger']['records'],1)
            label='tokmo_shim_tls_connections_rejected_total{reason="pre_handshake_per_ip"}'
            before=metrics()[label]
            with self.ctx.wrap_socket(socket.create_connection(('127.0.0.1',self.tls)),server_hostname='127.0.0.1'):
                with socket.create_connection(('127.0.0.1',self.tls)) as excess:
                    self.assert_tls_closed(excess)
                self.assertEqual(metrics()[label],before+1)
            self.assertFalse(any('handshakes_refused_total' in k for k in metrics()))
        finally:
            proc.terminate()
            try:proc.wait(5)
            except subprocess.TimeoutExpired:proc.kill();proc.wait()

    def test_staged_listeners_and_reload(self):
        plan = self.command('--check-primary-standby', ok=True)
        self.assertIn(f'http=127.0.0.1:{self.http} tls=127.0.0.1:{self.tls}', plan)
        env = dict(self.env, SHIM_INGRESS_IMPLEMENTATION='primary-standby')
        del env['SHIM_PRIMARY_STANDBY_REVIEWED_DESTINATIONS_PATH']
        log_path = self.root/'log'
        with log_path.open('w') as log:
            proc = subprocess.Popen([LAUNCH], env=env,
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

    @contextlib.contextmanager
    def tls_stage(self, **overrides):
        env = dict(self.env, SHIM_INGRESS_IMPLEMENTATION='primary-standby', **overrides)
        with (self.root/'serving.log').open('w') as log:
            proc = subprocess.Popen([LAUNCH], env=env, stdout=log, stderr=subprocess.STDOUT)
        try:
            self.wait_until(lambda: self.get(self.mgmt, '/shim_health')[0] == 200, proc)
            yield proc
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()

    def assert_tls_closed(self, sock):
        sock.settimeout(3)
        try:
            self.assertEqual(sock.recv(1), b'')
        except (ConnectionResetError, ssl.SSLEOFError):
            pass

    def test_tls_handshake_first_header_keepalive_and_quotas(self):
        def tcp():
            return socket.create_connection(('127.0.0.1', self.tls), timeout=3)

        def tls():
            return self.ctx.wrap_socket(tcp(), server_hostname='127.0.0.1')

        with self.tls_stage(SHIM_TLS_HANDSHAKE_S='.25', SHIM_TLS_FIRST_REQ_S='.6',
                            SHIM_TLS_KEEPALIVE='.35', SHIM_TLS_MAX_CONN='4',
                            SHIM_TLS_MAX_CONN_PER_IP='1'):
            # Pre-handshake sockets and established TLS connections both count.
            with tcp() as stalled:
                time.sleep(.08)
                with tcp() as excess:
                    self.assert_tls_closed(excess)
                self.assert_tls_closed(stalled)
            with tls() as partial:
                partial.sendall(b'GET /shim_health HTTP/1.1\r\nHost: localhost\r\n')
                # A partial header doesn't cancel the first request deadline.
                self.assert_tls_closed(partial)
            with tls() as silent:
                self.assert_tls_closed(silent)
            with contextlib.closing(self.connection(self.tls)) as c:
                c.request('GET', '/shim_health')
                self.assertEqual(c.getresponse().read(), b'{"ok":true}')
                underlying = c.sock
                c.request('GET', '/shim_health')
                self.assertEqual(c.getresponse().read(), b'{"ok":true}')
                self.assertIs(c.sock, underlying)
                self.assert_tls_closed(underlying)
            # No socket budget leak after a first request or idle timeout.
            self.assertEqual(self.get(self.tls, '/shim_health')[0], 200)
        with self.tls_stage(SHIM_TLS_FIRST_REQ_S='0', SHIM_TLS_KEEPALIVE='.15'):
            with contextlib.closing(self.connection(self.tls)) as c:
                c.connect()
                time.sleep(.35)
                c.request('GET', '/shim_health')
                self.assertEqual(c.getresponse().status, 200)
                self.assert_tls_closed(c.sock)

    def test_tls_inflight_on_reused_socket_survives_idle_timeout_and_drains(self):
        release = threading.Event()
        cancelled = threading.Event()
        calls = []

        class Backend(BaseHTTPRequestHandler):
            def do_POST(handler):
                payload = json.loads(handler.rfile.read(int(handler.headers['Content-Length'])))
                calls.append(payload['messages'][0]['content'])
                handler.send_response(200)
                handler.send_header('Content-Type', 'text/event-stream')
                handler.end_headers()
                handler.wfile.write(b'data: {"id":"local","object":"chat.completion.chunk","model":"fixture",'
                                    b'"choices":[{"index":0,"delta":{"content":"first"},"finish_reason":null}]}\n\n')
                handler.wfile.flush()
                if calls[-1] == 'cancel':
                    handler.connection.settimeout(4)
                    if not handler.connection.recv(1):
                        cancelled.set()
                    return
                if release.wait(8):
                    handler.wfile.write(b'data: {"id":"local","object":"chat.completion.chunk","model":"fixture",'
                                        b'"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n'
                                        b'data: [DONE]\n\n')

            def log_message(self, *_args):
                pass

        def send(c, marker, pause_upload=False):
            content = json.dumps({'model': 'fixture', 'stream': True,
                                  'messages': [{'role': 'user', 'content': marker}]}).encode()
            if pause_upload:
                c.putrequest('POST', '/v1/chat/completions')
                c.putheader('Content-Type', 'application/json')
                c.putheader('x-api-key', 'fixture')
                c.putheader('Content-Length', str(len(content)))
                c.endheaders()
                time.sleep(.55)  # complete headers, but still reading the body
                c.send(content)
            else:
                c.request('POST', '/v1/chat/completions', content,
                          {'Content-Type': 'application/json', 'x-api-key': 'fixture'})
            response = c.getresponse()
            return response

        with ThreadingHTTPServer(('127.0.0.1', 0), Backend) as server:
            worker = threading.Thread(target=server.serve_forever, daemon=True)
            worker.start()
            # Use the regular unified listener; the primary-standby suite also
            # exercises the same TLS server during anchor loss and rule reload.
            env = {k: v for k, v in self.env.items() if not k.startswith('SHIM_PRIMARY_STANDBY_')}
            env.update(SHIM_INGRESS_IMPLEMENTATION='rust', SHIM_HOST='127.0.0.1', SHIM_PORT=str(self.http),
                       SHIM_TLS_PORT=str(self.tls), SHIM_MANAGEMENT_PORT=str(self.mgmt),
                       SHIM_TLS_FIRST_REQ_S='0', SHIM_TLS_KEEPALIVE='.2')
            acl = json.loads((self.root/'callers').read_text())
            acl['callers']['fixture'].update(max_concurrency=1, max_pending=2)
            self.write('callers', acl)
            self.write('rules', rules('fixture', f'http://127.0.0.1:{server.server_port}'))
            proc = subprocess.Popen([LAUNCH], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            try:
                self.wait_until(lambda: self.get(self.mgmt, '/shim_health')[0] == 200, proc)
                with contextlib.closing(self.connection(self.tls)) as c:
                    response = send(c, 'cancel')
                    self.assertEqual(response.status, 200)
                    self.assertIn(b'first', response.readline())
                    response.close()
                self.assertTrue(cancelled.wait(4), 'TLS disconnect must release the upstream')
                with contextlib.closing(self.connection(self.tls)) as c:
                    c.request('GET', '/shim_health')
                    self.assertEqual(c.getresponse().read(), b'{"ok":true}')
                    underlying = c.sock
                    response = send(c, 'drain', pause_upload=True)
                    self.assertEqual(response.status, 200)
                    self.assertIs(c.sock, underlying, 'request must use the original TLS connection')
                    self.assertIn(b'first', response.readline())
                    time.sleep(.4)  # quiet longer than the reuse limit
                    with contextlib.closing(self.connection(self.tls)) as excess:
                        self.assertEqual(send(excess, 'over-limit').status, 429)
                    with socket.create_connection(('127.0.0.1', self.tls), timeout=3) as raw:
                        with self.ctx.wrap_socket(raw, server_hostname='127.0.0.1') as partial:
                            partial.sendall(b'GET /shim_health HTTP/1.1\r\nHost: localhost\r\n')
                            partial.settimeout(.25)
                            with self.assertRaises(socket.timeout):
                                partial.recv(1)
                            proc.terminate()
                            self.wait_until(lambda: not self.reachable('127.0.0.1', self.tls), proc)
                            self.assert_tls_closed(partial)
                            self.assertIsNone(proc.poll(), 'SSE must still be draining')
                            release.set()
                            self.assertIn(b'[DONE]', response.read())
                self.assertEqual(proc.wait(timeout=5), 0)
                self.assertEqual(calls, ['cancel', 'drain'], 'one upstream dispatch per admitted request')
            finally:
                release.set()
                if proc.poll() is None:
                    proc.kill()
                proc.wait()
                server.shutdown()
                worker.join()

    def test_tls_http2_alpn_and_first_request_deadline(self):
        ctx = ssl.create_default_context(cafile=str(self.root/'cert'))
        ctx.set_alpn_protocols(['h2'])

        @contextlib.contextmanager
        def h2():
            with socket.create_connection(('127.0.0.1', self.tls), timeout=3) as raw:
                with ctx.wrap_socket(raw, server_hostname='127.0.0.1') as conn:
                    self.assertEqual(conn.selected_alpn_protocol(), 'h2')
                    yield conn

        def frame(kind, flags, stream, payload=b''):
            return len(payload).to_bytes(3, 'big') + bytes([kind, flags]) + stream.to_bytes(4, 'big') + payload

        def preface(conn):
            conn.sendall(b'PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n' + frame(4, 0, 0))

        def read_frame(reader):
            header = reader.read(9)
            self.assertEqual(len(header), 9)
            size = int.from_bytes(header[:3], 'big')
            kind, flags = header[3:5]
            stream = int.from_bytes(header[5:], 'big')
            payload = reader.read(size)
            self.assertEqual(len(payload), size)
            return kind, flags, stream, payload

        def get_health(conn, reader, stream):
            # HPACK: indexed GET and https; literal :path and :authority.
            conn.sendall(frame(1, 5, stream, b'\x82\x87\x04\x0c/shim_health\x01\x09localhost'))
            body = bytearray()
            while True:
                kind, flags, source, payload = read_frame(reader)
                if kind == 4 and flags == 0:
                    conn.sendall(frame(4, 1, 0))
                if source == stream and kind == 0:
                    body.extend(payload)
                    if flags & 1:
                        return bytes(body)

        with self.tls_stage(SHIM_TLS_FIRST_REQ_S='.6', SHIM_TLS_KEEPALIVE='.15') as proc:
            with h2() as conn:
                # SETTINGS alone do not count as an application request.
                preface(conn)
                while conn.recv(4096):
                    pass
            with h2() as conn, conn.makefile('rb') as reader:
                preface(conn)
                self.assertEqual(get_health(conn, reader, 1), b'{"ok":true}')
                time.sleep(.7)
                self.assertEqual(get_health(conn, reader, 3), b'{"ok":true}')
            # A peer that never sends the HTTP/2 preface cannot hold a drain.
            with h2() as conn:
                proc.terminate()
                self.assertEqual(proc.wait(timeout=3), 0)
                # Hyper may already have sent its server SETTINGS frame.
                while conn.recv(4096):
                    pass

        with self.tls_stage() as proc, h2() as conn, conn.makefile('rb') as reader:
            preface(conn)
            self.assertEqual(get_health(conn, reader, 1), b'{"ok":true}')
            proc.terminate()
            # No active streams. Withhold the graceful GOAWAY PONG until the
            # gateway reports the wait, then let graceful shutdown complete.
            goaway = False
            while True:
                kind, flags, stream, payload = read_frame(reader)
                if kind == 7:
                    self.assertEqual(int.from_bytes(payload[:4], 'big'), 2**31 - 1)
                    goaway = True
                if kind == 6 and not flags & 1:
                    self.assertEqual(stream, 0)
                    self.assertEqual(len(payload), 8)
                    break
            self.assertTrue(goaway, 'initial GOAWAY must precede PING')
            self.wait_until(lambda: 'public TLS HTTP/2 drain: still waiting' in
                            (self.root/'serving.log').read_text(), proc)
            self.assertIsNone(proc.poll())
            conn.sendall(frame(6, 1, 0, payload))
            self.assertEqual(proc.wait(timeout=3), 0)

    def serving_fixture(self):
        if not TEST_BINARY:
            self.skipTest('set RUST_SHIM_TEST_BINARY to the cargo test gateway executable')
        self.anchor, self.wg = '127.0.0.1', '::1'
        self.write('topology', dict(self.inventory, service_ip=self.anchor, non_identity_addresses=[self.wg]))
        self.multi = review_v2(self.anchor, self.wg, self.anchor, self.anchor, both=True)
        self.write('reviewed-destinations', self.multi)
        # Both IP families use real loopback sockets; test identities are never bound or contacted.
        self.interfaces = [[self.anchor, self.wg, '192.0.2.20'], [self.anchor, self.wg, '192.0.2.30']]
        self.test_command = [TEST_BINARY, '--exact', 'primary_standby_test_server', '--nocapture']

    def serving_env(self, node, name='addresses'):
        label, mode = MODES[node]
        return dict(self.env, SHIM_PRIMARY_STANDBY_NODE=label, SHIM_PRIMARY_STANDBY_MODE=mode,
                    SHIM_TEST_LOCAL_ADDRESSES=str(self.root/name))

    def failed_start(self, env, reason):
        p = subprocess.run(self.test_command, env=env, capture_output=True, text=True, timeout=8)
        self.assertNotEqual(p.returncode, 0, p.stdout + p.stderr)
        self.assertIn(reason, p.stderr)
        self.assertNotIn('Rust Shim ready', p.stderr)

    @contextlib.contextmanager
    def listening(self, env):
        with (self.root/'serving.log').open('w') as log:
            proc = subprocess.Popen(self.test_command, env=env, stdout=log, stderr=subprocess.STDOUT)
        try:
            self.wait_until(lambda: self.get(self.mgmt, '/shim_health')[1]['runtime'] == 'rust', proc)
            yield proc
        finally:
            if proc.poll() is None:
                proc.kill()
            proc.wait()

    def wait_until(self, condition, proc):
        deadline = time.monotonic() + 8
        while proc.poll() is None and time.monotonic() < deadline:
            try:
                if condition():
                    return
            except OSError:
                pass
            time.sleep(.04)
        self.fail((self.root/'serving.log').read_text())

    def reachable(self, address, port):
        with socket.socket(socket.AF_INET6 if ':' in address else socket.AF_INET) as s:
            s.settimeout(.25)
            return s.connect_ex((address, port)) == 0

    def failure_log_fixture(self, name):
        directory = self.root/name
        directory.mkdir(mode=0o700)
        segment = directory/'failures.jsonl.1'
        segment.write_bytes(b'{"request_id":"old-fixture"}\n')
        segment.chmod(0o600)
        expired = time.time() - 8 * 24 * 3600
        os.utime(segment, (expired, expired))
        marker = directory/'keep-marker'
        marker.write_text('fixture marker')
        return directory

    def log_snapshot(self, directory):
        return {p.name: (p.read_bytes(), p.stat().st_ino, p.stat().st_mode, p.stat().st_mtime_ns)
                for p in directory.iterdir()}

    def test_preflight_does_not_start_failure_log(self):
        old = self.failure_log_fixture('old')
        snapshot = self.log_snapshot(old)
        env = dict(self.env, SHIM_FAILURE_LOG_ENABLE='1', SHIM_FAILURE_LOG_DIR=str(old))
        self.command('--check-primary-standby', ok=True, env=env)
        self.assertEqual(self.log_snapshot(old), snapshot)
        self.write('reviewed-destinations', {})
        self.command('--check-primary-standby', env=env)
        self.assertEqual(self.log_snapshot(old), snapshot)

    def test_late_bind_failure_does_not_start_failure_log(self):
        self.serving_fixture()
        self.write('addresses', self.interfaces[0])
        # A candidate pointed at an unlocked old directory must not create a
        # lock or expire old records when its last bind fails.
        old = self.failure_log_fixture('old')
        snapshot = self.log_snapshot(old)
        env = dict(self.serving_env(0), SHIM_FAILURE_LOG_ENABLE='1', SHIM_FAILURE_LOG_DIR=str(old))
        with socket.create_server((self.anchor, self.mgmt)):
            self.failed_start(env, 'cannot bind management listener')
        self.assertEqual(self.log_snapshot(old), snapshot)
        self.assertFalse(self.reachable(self.anchor, self.http))
        self.assertFalse(self.reachable(self.wg, self.tls))

    def test_failure_log_lock_blocks_readiness_but_live_write_error_degrades(self):
        self.serving_fixture()
        self.write('addresses', self.interfaces[0])
        directory = self.failure_log_fixture('raw')
        lock_path = directory/'failures.lock'
        lock_path.touch(mode=0o600)
        snapshot = self.log_snapshot(directory)
        env = dict(self.serving_env(0), SHIM_FAILURE_LOG_ENABLE='1', SHIM_FAILURE_LOG_DIR=str(directory))
        with lock_path.open('r+b') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.failed_start(env, 'primary-standby failure capture unavailable')
            self.assertEqual(self.log_snapshot(directory), snapshot)
            for host, ports in [(self.anchor, (self.http, self.tls, self.mgmt)),
                                (self.wg, (self.http, self.tls))]:
                for port in ports:
                    self.assertFalse(self.reachable(host, port))

        with self.listening(env) as proc:
            self.wait_until(lambda: not (directory/'failures.jsonl.1').exists(), proc)
            (directory/'failures.jsonl').chmod(0o644)  # Reject the next append without stopping ingress.
            self.assertEqual(self.get(self.tls, '/missing', address=self.wg)[0], 404)
            def metrics():
                return self.get(self.mgmt, '/metrics')[1].splitlines()
            self.wait_until(lambda: b'shim_failure_log_write_errors_total 1' in metrics(), proc)
            self.assertIn(b'shim_failure_log_unavailable 0', metrics())
            self.assertEqual(self.get(self.http)[0], 200)
            proc.terminate()
            self.assertEqual(proc.wait(timeout=8), 0)

    def test_multi_owner_handoff_and_retry_after_partial_bind(self):
        self.serving_fixture()
        # The shared address exists on the standby, but only the serving node has the anchor.
        self.write('other', self.interfaces[1][1:])
        self.failed_start(self.serving_env(1, 'other'), 'exclusive service_ip anchor')
        self.write('addresses', self.interfaces[0][::2])
        self.failed_start(self.serving_env(0), 'is not on a local up interface')
        self.write('addresses', self.interfaces[0])
        self.failed_start(self.serving_env(1), 'declared node identity')
        for address, port, role in [(self.wg, self.tls, 'TLS'), (self.anchor, self.mgmt, 'management')]:
            with self.subTest(role=role), socket.create_server(
                (address, port), family=socket.AF_INET6 if ':' in address else socket.AF_INET
            ):
                self.failed_start(self.serving_env(0), f'cannot bind {role} listener')
                self.assertFalse(self.reachable(self.anchor, self.http))
                self.assertFalse(self.reachable(self.wg, self.http))
                self.assertFalse(self.reachable(self.anchor, self.tls))

        for owner in (0, 1, 0):
            self.write('addresses', self.interfaces[owner])
            with self.listening(self.serving_env(owner)) as proc:
                for address in (self.anchor, self.wg):
                    for port in (self.http, self.tls):
                        self.assertEqual(self.get(port, address=address)[0], 200)
                        self.assertEqual(self.get(port, key='wrong', address=address)[0], 403)
                    self.assertEqual(self.get(self.tls, '/metrics', address=address)[0], 404)
                    self.assertEqual(self.get(self.http, '/metrics', address=address)[0], 404)
                self.assertEqual(self.get(self.http, '/shim_health', key='', address=self.anchor), (200, {'ok': True}))
                self.assertEqual(self.get(self.http, '/shim_health', key='', address=self.wg)[0], 404)
                self.assertFalse(self.reachable(self.wg, self.mgmt))
                self.failed_start(self.serving_env(owner), 'cannot bind HTTP listener')
                proc.terminate()
                self.assertEqual(proc.wait(timeout=8), 0)
            self.assertFalse(self.reachable(self.wg, self.tls))

    def test_multi_does_not_bind_unreviewed_protocols(self):
        self.serving_fixture()
        self.write('addresses', self.interfaces[0])
        for node in ('a2_62', 'a1_61'):
            self.multi[node]['public']['http'] = []
            self.multi[node]['wireguard']['tls'] = []
            self.multi[node]['lan']['http'] = []
        self.write('reviewed-destinations', self.multi)
        with self.listening(self.serving_env(0)) as proc:
            self.assertEqual(self.get(self.tls, address=self.anchor)[0], 200)
            self.assertEqual(self.get(self.http, address=self.wg)[0], 200)
            self.assertFalse(self.reachable(self.anchor, self.http))
            self.assertFalse(self.reachable(self.wg, self.tls))
            self.assertFalse(self.reachable(self.wg, self.mgmt))
            proc.terminate()
            self.assertEqual(proc.wait(timeout=8), 0)

    def test_hot_backend_origins_reload_together_with_routes_and_keep_sse(self):
        self.serving_fixture()
        if os.geteuid() != 0 or any(parent.stat().st_uid or parent.stat().st_mode & 0o022
                                    for parent in self.root.parents):
            self.skipTest('needs root-controlled TMPDIR (for example a private isolated container mount)')
        self.write('addresses', self.interfaces[0])
        self.write('topology', dict(self.inventory, service_ip=self.anchor,
                                   non_identity_addresses=[self.wg], allow_hot_backend_origins=True))
        release, calls = threading.Event(), []
        old, new = 'http://10.88.0.3:18001', 'http://10.88.0.4:18002'

        class Proxy(BaseHTTPRequestHandler):
            def do_POST(h):
                h.rfile.read(int(h.headers['Content-Length']))
                origin = h.path.split('/v1/')[0]
                calls.append(origin)
                h.send_response(200)
                h.send_header('Content-Type', 'text/event-stream')
                h.end_headers()
                def send(delta, stop=None):
                    frame = dict(id='chat-test', object='chat.completion.chunk', model='before',
                                 choices=[dict(index=0, delta=delta, finish_reason=stop)])
                    h.wfile.write(b'data: ' + json.dumps(frame).encode() + b'\n\n')
                    h.wfile.flush()
                send({'content':origin})
                if origin == old:
                    release.wait(20)
                send({}, 'stop')
                h.wfile.write(b'data: [DONE]\n\n')
            def log_message(self, *_args): pass

        def apply(generation, target, approved):
            cfg = rules('before', target)
            cfg['hot_backend_origins'] = {'generation':generation,'models':{'before':[approved]}}
            self.write('rules', cfg)

        def connect():
            conn = self.connection(self.tls, self.anchor)
            conn.request('POST','/v1/chat/completions',json.dumps({'model':'before','stream':True,
                         'messages':[{'role':'user','content':'test'}]}),
                         {'x-api-key':'fixture','Content-Type':'application/json'})
            return conn

        with ThreadingHTTPServer(('127.0.0.1',0),Proxy) as server:
            worker = threading.Thread(target=server.serve_forever,daemon=True)
            worker.start()
            try:
                apply(1, old, old)
                env = dict(self.serving_env(0), SHIM_TEST_BACKEND_PROXY=f'127.0.0.1:{server.server_port}')
                with self.listening(env) as proc, contextlib.closing(connect()) as first:
                    stream = first.getresponse()
                    self.assertEqual(stream.status, 200)
                    self.assertIn(old.encode(), stream.readline())
                    apply(2, new, new)
                    generation = lambda: self.get(self.mgmt,'/shim_health')[1]['hot_backend_generation']
                    self.wait_until(lambda:generation()==2,proc)
                    with contextlib.closing(connect()) as second:
                        self.assertIn(new.encode(), second.getresponse().read())
                    apply(3, 'http://10.88.0.4:18003', new)
                    self.wait_until(lambda: 'rules reload rejected; retaining last valid snapshot' in
                                    (self.root/'serving.log').read_text(), proc)
                    self.assertEqual(generation(), 2)
                    with contextlib.closing(connect()) as second:
                        self.assertIn(new.encode(), second.getresponse().read())
                    release.set()
                    self.assertIn(b'[DONE]', stream.read())
                    self.assertEqual(calls, [old,new,new])
            finally:
                release.set()
                server.shutdown()
                worker.join()

    def test_staged_hot_origin_conflict_closes_ingress(self):
        self.serving_fixture()
        if os.geteuid() != 0 or any(parent.stat().st_uid or parent.stat().st_mode & 0o022
                                    for parent in self.root.parents):
            self.skipTest('needs root-controlled TMPDIR (for example a private isolated container mount)')
        assigned = '10.88.0.9'
        origin = f'http://{assigned}:18001'
        self.write('addresses', self.interfaces[0])
        self.write('topology', dict(self.inventory, service_ip=self.anchor,
                                   non_identity_addresses=[self.wg], allow_hot_backend_origins=True))
        cfg = rules('before', origin)
        cfg['hot_backend_origins'] = {'generation':1,'models':{'before':[origin]}}
        self.write('rules', cfg)
        env = dict(self.serving_env(0), SHIM_PRIMARY_STANDBY_MODE='stage')
        with self.listening(env) as proc:
            self.write('addresses', [*self.interfaces[0], assigned])
            self.assertNotEqual(proc.wait(timeout=8), 0)
            self.assertIn('hot backend origins must be distinct private IPv4 origins outside Shim addresses',
                          (self.root/'serving.log').read_text())
            self.assertFalse(self.reachable(self.anchor, self.tls))

    def test_maintenance_canary_no_vip_and_only_limited_chat(self):
        self.serving_fixture()
        address, source = '127.0.0.2', '127.0.0.1'
        self.write('addresses', [address])
        self.write('topology', dict(self.inventory, a1_61_addresses=[address],
                   maintenance_canary={'address':address,'source':source,'model':'before',
                   'caller':'fixture','binding_profile':'fixture','binding_version':'1',
                   'binding_namespace':'fixture'}))
        model = rules('before')
        model['backend_bindings']['before'].update(target='dynamo-contract', measured_usage=True,
                                                   endpoints=['chat/completions'])
        self.write('rules',model)
        calls = []
        class Proxy(BaseHTTPRequestHandler):
            def do_POST(h):
                calls.append(json.loads(h.rfile.read(int(h.headers['Content-Length']))))
                data = json.dumps({'id':'chat-canary','object':'chat.completion','choices':[{'index':0,
                                  'message':{'role':'assistant','content':'ok'},'finish_reason':'stop'}],
                                  'usage':{'prompt_tokens':1,'completion_tokens':1,'total_tokens':2,
                                           'prompt_tokens_details':{'cached_tokens':0}}}).encode()
                h.send_response(200)
                h.send_header('Content-Type','application/json')
                h.send_header('Content-Length',str(len(data)))
                h.end_headers()
                h.wfile.write(data)
            def log_message(self,*_args): pass

        self.ctx.check_hostname = False  # Same generated CA; fixture cert SAN is 127.0.0.1 only.
        body = {'model':'before','max_tokens':8,'messages':[{'role':'user','content':'fixture'}]}
        def post(path='/v1/chat/completions', data=body, key='fixture', socksource=source):
            with contextlib.closing(http.client.HTTPSConnection(address,self.tls,context=self.ctx,
                                   source_address=(socksource,0),timeout=4)) as conn:
                conn.request('POST',path,json.dumps(data),{'x-api-key':key,'Content-Type':'application/json'})
                response = conn.getresponse()
                return response.status,response.read()

        with ThreadingHTTPServer((source,0),Proxy) as server:
            worker = threading.Thread(target=server.serve_forever, daemon=True)
            worker.start()
            env = dict(self.serving_env(1),SHIM_PRIMARY_STANDBY_MODE='maintenance-canary',
                       SHIM_TEST_BACKEND_PROXY=f'127.0.0.1:{server.server_port}')
            try:
                with self.listening(env):
                    self.assertFalse(self.reachable(address,self.http))
                    self.assertFalse(self.reachable(address,self.mgmt))
                    self.assertFalse(self.reachable(source,self.tls))
                    self.assertEqual(post()[0],200)
                    self.assertEqual(len(calls),1)
                    self.assertIs(calls[0]['store'],False)
                    self.assertEqual(post('/v1/responses')[0],404)
                    self.assertEqual(post(key='wrong')[0],403)
                    self.assertEqual(post(socksource='127.0.0.3')[0],404)
                    for extra in ({'store':True},{'tools':[]},{'max_tokens':0},{'previous_response_id':'x'}):
                        self.assertEqual(post(data=dict(body,**extra))[0],400,extra)
                    self.assertEqual(len(calls),1)
            finally:
                server.shutdown()
                worker.join()

    def test_multi_reload_and_drain_sse_when_anchor_is_lost(self):
        self.serving_fixture()
        self.write('addresses', self.interfaces[0])
        release = threading.Event()
        calls = []

        class Proxy(BaseHTTPRequestHandler):
            def do_POST(handler):
                calls.append(handler.path)
                handler.rfile.read(int(handler.headers['Content-Length']))
                handler.send_response(200)
                handler.send_header('Content-Type', 'text/event-stream')
                handler.end_headers()
                handler.wfile.write(b'data: {"id":"local","object":"chat.completion.chunk","model":"after",'
                                    b'"choices":[{"index":0,"delta":{"content":"before-drain"},"finish_reason":null}]}\n\n')
                handler.wfile.flush()
                if release.wait(12):
                    handler.wfile.write(b'data: {"id":"local","object":"chat.completion.chunk","model":"after",'
                                        b'"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n'
                                        b'data: [DONE]\n\n')

            def log_message(self, *_args):
                pass

        with ThreadingHTTPServer(('127.0.0.1', 0), Proxy) as server:
            worker = threading.Thread(target=server.serve_forever, daemon=True)
            worker.start()
            env = dict(self.serving_env(0), SHIM_TEST_BACKEND_PROXY=f'127.0.0.1:{server.server_port}')
            try:
                with self.listening(env) as proc:
                    # A topology edit doesn't replace the live plan; rule reloads reach every listener.
                    invalid = copy.deepcopy(self.multi)
                    invalid['a2_62']['wireguard']['tls'] = ['::']
                    self.write('reviewed-destinations', invalid)
                    self.write('rules', rules('after'))
                    self.wait_until(lambda: self.get(self.tls, address=self.wg)[1]['data'][0]['id'] == 'after', proc)
                    for address in (self.anchor, self.wg):
                        for port in (self.http, self.tls):
                            self.assertEqual(self.get(port, address=address)[1]['data'][0]['id'], 'after')
                    self.failed_start(env, 'not an allowed inventory address')
                    with contextlib.closing(self.connection(self.tls, self.wg)) as c:
                        c.request('POST', '/v1/chat/completions', json.dumps({
                            'model': 'after', 'stream': True,
                            'messages': [{'role': 'user', 'content': 'offline'}],
                        }), {'x-api-key': 'fixture', 'content-type': 'application/json'})
                        r = c.getresponse()
                        self.assertEqual(r.status, 200, r.read() if r.status != 200 else '')
                        self.assertIn(b'before-drain', r.readline())
                        self.write('addresses', self.interfaces[0][1:])
                        self.wait_until(lambda: all(not self.reachable(a, p)
                                        for a in (self.anchor, self.wg) for p in (self.http, self.tls)), proc)
                        self.assertIsNone(proc.poll(), 'active SSE must keep the process alive')
                        release.set()
                        self.assertIn(b'[DONE]', r.read())
                    self.assertNotEqual(proc.wait(timeout=8), 0)
                    self.assertIn('ownership or listener locality lost', (self.root/'serving.log').read_text())
                self.assertEqual(len(calls), 1, calls)
            finally:
                release.set()
                server.shutdown()
                worker.join()


if __name__ == '__main__':
    unittest.main()
