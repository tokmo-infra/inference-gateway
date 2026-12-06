"""Real processes, real HTTP/TLS/Unix sockets; only interface ownership is simulated."""
import contextlib
import copy
import os
from pathlib import Path
import shlex
import socket
import subprocess
import time
import unittest

import test_primary_standby as ps

VIP, LOCAL = '::1', '127.0.0.1'
SCRIPT = ps.LAUNCH.parents[1] / 'deploy/keepalived/chk_shim_candidate.sh'


@unittest.skipUnless(ps.BINARY and ps.TEST_BINARY, 'set both offline Rust gateway executables')
class Keepalived(unittest.TestCase):
    def node(self, index):
        c = ps.PrimaryStandby()
        self.addCleanup(c.doCleanups)
        c.setUp()
        c.serving_fixture()
        c.identity = c.interfaces[index][-1]
        c.write('addresses', [LOCAL, c.identity])
        c.write('topology', dict(c.inventory, service_ip=VIP, non_identity_addresses=[LOCAL]))
        c.review = ps.review_v2(VIP, LOCAL, VIP, VIP)
        c.review['version'] = 3
        for name in ('a1_61', 'a2_62'):
            c.review[name]['loopback'] = {'http': True, 'tls': False}
        c.write('reviewed-destinations', c.review)
        c.runtime = c.root / 'run'
        c.runtime.mkdir(mode=0o700)
        c.socket = c.runtime / 'eligible.sock'
        # Same packaged checker, with just its fixed production pathname relocated.
        src = SCRIPT.read_text()
        self.assertEqual(src.count('/run/shim-ps-vrrp/eligible.sock'), 1)
        c.check = c.root / 'check.sh'
        c.check.write_text(src.replace('/run/shim-ps-vrrp/eligible.sock', shlex.quote(str(c.socket))))
        c.wait_env = dict(c.serving_env(index), SHIM_TEST_PS_ACTION='--wait-primary-standby',
                          RUNTIME_DIRECTORY=str(c.runtime), SHIM_MAX_CONNECTIONS='1')
        return c

    def cli(self, c, action, ok, **env):
        r = subprocess.run(c.test_command, env=dict(c.wait_env, SHIM_TEST_PS_ACTION=action) | env,
                           capture_output=True, text=True, timeout=5)
        self.assertEqual(r.returncode == 0, ok, (r.stdout, r.stderr))

    def tracked(self, c):
        return subprocess.run(['/bin/sh', c.check], timeout=3).returncode == 0

    def legacy(self, c):
        r = subprocess.run(['/usr/bin/curl', '-q', '--noproxy', '*', '-sf', '-m', '2', '-o', os.devnull,
                            '-w', '%{http_code}', f'http://127.0.0.1:{c.http}/shim_health'],
                           capture_output=True, text=True, timeout=4)
        return r.returncode, r.stdout

    @contextlib.contextmanager
    def waiting(self, c):
        with (c.root/'serving.log').open('w') as log:
            p = subprocess.Popen(c.test_command, env=c.wait_env, stdout=log, stderr=subprocess.STDOUT)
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

    def test_cold_wait_promote_and_lose_vip_both_roles(self):
        for i, (name, _) in enumerate(ps.MODES):
            with self.subTest(node=name):
                c = self.node(i)
                c.failed_start(c.serving_env(i), 'exclusive service_ip anchor')
                self.assertEqual(self.legacy(c), (7, '000'))
                self.cli(c, '--standby-ready', True)
                self.assertFalse(c.socket.exists())
                self.assertFalse(self.tracked(c))
                with self.waiting(c) as p:
                    c.wait_until(lambda: self.tracked(c), p)
                    # Another unit/process must not unlink the live waiter's socket.
                    self.cli(c, '--wait-primary-standby', False)
                    self.assertTrue(self.tracked(c))
                    self.assertTrue(all(not c.reachable(a, n) for a in (LOCAL, VIP)
                                        for n in (c.http, c.tls, c.mgmt)))
                    self.assertEqual(list((c.root/'ledger').iterdir()), [])
                    # A changed/invalid ACL fails the next sample; waiting retains no stale policy.
                    original_acl = (c.root/'callers').read_bytes()
                    c.write('callers', {})
                    self.assertFalse(self.tracked(c))
                    (c.root/'callers').write_bytes(original_acl)
                    c.write('rules', ps.rules('on-acquire'))
                    self.assertTrue(self.tracked(c))
                    start = time.monotonic()
                    c.write('addresses', [LOCAL, c.identity, VIP])
                    c.wait_until(lambda: self.legacy(c) == (0, '200'), p)
                    self.assertTrue(self.tracked(c))
                    elapsed = time.monotonic() - start
                    self.cli(c, '--standby-ready', False)
                    self.assertEqual(c.get(c.tls)[1]['data'][0]['id'], 'on-acquire')
                    # Exhaust the actual business listener while the private checker and
                    # management remain live. A static/management-only owner check would pass.
                    with contextlib.closing(c.connection(c.http)) as held:
                        held.request('GET', '/shim_health')
                        self.assertEqual(held.getresponse().read(), b'{"ok":true}')
                        self.assertEqual(c.get(c.mgmt, '/shim_health')[0], 200)
                        self.assertFalse(self.tracked(c))
                    c.wait_until(lambda: self.tracked(c), p)
                    c.write('addresses', [LOCAL, c.identity])
                    self.assertFalse(self.tracked(c))
                    self.assertNotEqual(p.wait(timeout=5), 0)
                    self.assertEqual(self.legacy(c), (7, '000'))
                    self.assertFalse(self.tracked(c))
                    print(f'{name}: no VIP curl=7/000; eligible standby -> real HTTP 200 and eligible '
                          f'in {elapsed:.3f}s; saturated owner/lost VIP/stopped fail', flush=True)

    def test_preflight_rejects_bad_local_or_config_and_does_not_create_state(self):
        c = self.node(0)
        for addresses in ([LOCAL], [c.identity], [LOCAL, c.identity, '192.0.2.30'],
                          [LOCAL, c.identity, '192.0.2.40'], [LOCAL, c.identity, VIP, VIP]):
            c.write('addresses', addresses)
            self.cli(c, '--standby-ready', False)
        c.write('addresses', [LOCAL, c.identity])
        self.cli(c, '--standby-ready', False, SHIM_PRIMARY_STANDBY_MODE='stage')
        self.cli(c, '--standby-ready', False, SHIM_TLS_KEY=str(c.root/'binding'))
        h = dict(SHIM_HISTORY_ENABLE='1', SHIM_HISTORY_DIR=str(c.root/'history'),
                 SHIM_HISTORY_NODE='a2', SHIM_HISTORY_CLUSTER_KEY_FILE=str(c.root/'binding'),
                 SHIM_HISTORY_IDENTITY_KEY_FILE=str(c.root/'binding'))
        self.cli(c, '--standby-ready', False, **(h | dict(SHIM_HISTORY_CLUSTER_KEY_FILE=str(c.root/'missing'))))
        self.cli(c, '--standby-ready', True, **h)
        rev = copy.deepcopy(c.review)
        rev['a2_62']['loopback']['http'] = False
        c.write('reviewed-destinations', rev)
        self.cli(c, '--standby-ready', False)
        self.assertFalse((c.root/'history').exists())
        self.assertEqual(list((c.root/'ledger').iterdir()), [])
        # The release CLI cannot use the test-only loopback topology/interface override.
        c.command('--standby-ready', env=c.wait_env)

    def test_waiter_cannot_certify_a_different_listener_after_assignment(self):
        c = self.node(0)
        with socket.socket() as other, self.waiting(c) as p:
            c.wait_until(lambda: self.tracked(c), p)
            other.bind((LOCAL, c.http))
            other.listen()
            c.write('addresses', [LOCAL, c.identity, VIP])
            self.assertFalse(self.tracked(c))
            self.assertNotEqual(p.wait(timeout=5), 0)
            self.assertFalse(self.tracked(c))
            self.assertFalse(c.reachable(LOCAL, c.mgmt))

    def test_restart_only_standby_while_owner_serves(self):
        owner, standby = self.node(0), self.node(1)
        owner.write('addresses', [LOCAL, owner.identity, VIP])
        with self.waiting(owner) as p:
            owner.wait_until(lambda: self.legacy(owner) == (0, '200') and self.tracked(owner), p)
            with self.waiting(standby) as q:
                standby.wait_until(lambda: self.tracked(standby), q)
                self.assertEqual(self.legacy(standby), (7, '000'))
            self.assertFalse(self.tracked(standby))
            self.assertEqual(self.legacy(owner), (0, '200'))
            # Model systemd RuntimeDirectoryPreserve=no after the prior process exited.
            standby.socket.unlink()
            with self.waiting(standby) as q:
                standby.wait_until(lambda: self.tracked(standby), q)
                self.assertEqual(self.legacy(standby), (7, '000'))
                self.assertTrue(self.tracked(owner))
                self.assertEqual(owner.get(owner.tls)[0], 200)
                self.assertIsNone(p.poll())

    def test_draining_process_never_returns_to_standby_eligibility(self):
        c = self.node(1)
        c.write('addresses', [LOCAL, c.identity, VIP])
        with self.waiting(c) as p:
            c.wait_until(lambda: self.tracked(c), p)
            with socket.create_connection((LOCAL, c.http), timeout=3) as request:
                # 100 Continue confirms a real admitted upload, not an idle socket.
                request.sendall(b'POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\n'
                                b'x-api-key: fixture\r\nContent-Type: application/json\r\n'
                                b'Content-Length: 2\r\nExpect: 100-continue\r\n\r\n')
                with request.makefile('rb') as response:
                    self.assertIn(b'100 Continue', response.readline())
                    c.write('addresses', [LOCAL, c.identity])
                    c.wait_until(lambda: not c.reachable(LOCAL, c.http), p)
                    self.assertIsNone(p.poll())
                    self.assertFalse(self.tracked(c))
                    c.write('addresses', [LOCAL, c.identity, VIP])
                    self.assertFalse(self.tracked(c))
                    self.assertEqual(self.legacy(c), (7, '000'))
                    request.sendall(b'{}')
            self.assertNotEqual(p.wait(timeout=5), 0)


if __name__ == '__main__':
    if not all(Path(os.environ.get(k, '')).is_file() for k in ('RUST_SHIM_BINARY', 'RUST_SHIM_TEST_BINARY')):
        raise SystemExit('build and set both local gateway executables before running this fixture')
    unittest.main()
