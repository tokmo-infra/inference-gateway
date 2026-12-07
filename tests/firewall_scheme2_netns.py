"""Offline TCP policy regression. Only enter via firewall_scheme2_lab.sh (Linux)."""
import ctypes
import json
import os
from pathlib import Path
import resource
import selectors
import socket
import struct
import subprocess as sp
import sys
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
import firewall_scheme2_candidate as fw


def need(ok, message):
    if not ok:
        raise RuntimeError(message)


def run(*args, data=None):
    return sp.run(args, check=True, input=data, text=True, stdout=sp.PIPE).stdout.strip()


def nft(batch):
    run('nft', '-c', '-f', '-', data=batch)
    run('nft', '-f', '-', data=batch)


def log(msg):
    print(msg, flush=True)


def child(iface, v4, gw, v6, srcs):
    p = sp.Popen(['unshare', '--net', 'sleep', '155'])
    ns = f'/proc/{p.pid}/ns/net'
    for _ in range(500):
        if os.stat(ns).st_ino != os.fstat(server_fd).st_ino:
            break
        time.sleep(.005)
    need(os.stat(ns).st_ino != os.fstat(server_fd).st_ino, 'client not isolated')
    cfd = os.open(ns, os.O_RDONLY)
    def cli(*args):
        run('nsenter', '-t', str(p.pid), '-n', 'ip', *args)
    run('ip', 'link', 'add', iface, 'type', 'veth', 'peer', 'name', 's2client')
    run('ip', 'link', 'set', 's2client', 'netns', str(p.pid))
    run('ip', 'addr', 'add', gw + '/30', 'dev', iface)
    run('ip', 'link', 'set', iface, 'up')
    cli('link', 'set', 'lo', 'up')
    cli('link', 'set', 's2client', 'up')
    cli('addr', 'add', v4 + '/30', 'dev', 's2client')
    cli('route', 'add', 'default', 'via', gw)
    for addr in srcs:
        cli('addr', 'add', addr + '/32', 'dev', 'lo')
        run('ip', 'route', 'add', addr + '/32', 'via', v4, 'dev', iface)
    run('ip', '-6', 'addr', 'add', v6 + '1/64', 'dev', iface, 'nodad')
    cli('-6', 'addr', 'add', v6 + '2/64', 'dev', 's2client', 'nodad')
    return cfd


# Echo the actual local port so a successful probe distinguishes all listeners.
def start_echo(ports):
    sel = selectors.DefaultSelector()
    for port in ports:
        for family, addr in ((socket.AF_INET, '0.0.0.0'), (socket.AF_INET6, '::')):
            s = socket.socket(family, socket.SOCK_STREAM)
            if family == socket.AF_INET6:
                s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
            s.bind((addr, port))
            s.listen(128)
            sel.register(s, selectors.EVENT_READ, True)
    def serve():
        while True:
            for key, _ in sel.select():
                s = key.fileobj
                if key.data:
                    c, _ = s.accept()
                    sel.register(c, selectors.EVENT_READ, False)
                else:
                    try:
                        if s.recv(1):
                            ip, p = s.getsockname()[:2]
                            s.sendall(struct.pack('!H', p) + socket.inet_pton(s.family, ip))
                            continue
                    except ConnectionError:
                        pass
                    sel.unregister(s)
                    s.close()
    threading.Thread(target=serve, daemon=True).start()


def echo(s, port):
    s.sendall(b'?')
    wanted = struct.pack('!H', port) + socket.inet_pton(s.family, s.getpeername()[0])
    value = s.recv(len(wanted), socket.MSG_WAITALL)
    need(value == wanted, f'wrong listener address/port: expected {wanted!r}, got {value!r}')


def enter(fd):
    if libc.setns(fd, 0x40000000) != 0:
        raise OSError(ctypes.get_errno(), 'setns')


def probe(iface, source, dest, port, expected, keep=False):
    enter(fds[iface])
    try:
        s = socket.socket(socket.AF_INET6 if ':' in source else socket.AF_INET, socket.SOCK_STREAM)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack('ii', 1, 0))
        s.bind((source, 0))
        s.settimeout(.22 if expected is None else 2)
        try:
            s.connect((dest, port))
        except socket.timeout:
            s.close()
            if expected is None:
                return
            raise AssertionError(('allowed SYN dropped', iface, source, dest, port, expected))
        need(expected is not None, ('unexpected admission', iface, source, dest, port))
        echo(s, expected)
        if keep:
            return s
        s.close()
    finally:
        enter(server_fd)


def drops():
    chain = json.loads(run('nft', '-j', 'list', 'chain', 'inet', 'filter', fw.LIMIT))['nftables']
    return next(e['counter']['packets'] for x in chain if 'rule' in x for e in x['rule']['expr'] if 'counter' in e)


def matrix(phase):
    cut = phase == 'cut'
    h, t = (fw.HTTP, fw.TLS) if cut else (8080, 18443)
    for iface, src, dst, results in [
        ('ex-lan', lan_both, lan, (h, t, 18444)), ('ex-lan', lan_plain, lan, (h, None, None)),
        ('ex-lan', lan_denied, lan, (None, None, None)), ('ex-tunnel', wg, wgaddr, (h, None, None)),
        ('ex-tunnel', wg, lan, (h, None, None)), ('ex-lan', lan_both, vip, (h, t, 18444)),
        ('ex-wan', wan, vip, (None, t, None)), ('ex-wan', bad, vip, (None, None, None)),
        ('ex-wan', wan, otherwan, (None, None, None)),
        ('ex-tunnel', '2001:db8:2::2', '2001:db8:2::1', (8080, None, None)),
        ('ex-lan', '2001:db8:1::2', '2001:db8:1::1', (None, None, None)),
        ('ex-wan', '2001:db8:3::2', '2001:db8:3::1', (None, None, None)),
    ]:
        for port, exp in zip((8080, 18443, 18444, fw.HTTP, fw.TLS), (*results, None, None)):
            probe(iface, src, dst, port, exp)
    # Loopback follows the existing early accept and never traverses PREROUTING.
    for port in (8080, 18443, fw.HTTP, fw.TLS):
        probe('lo', '127.0.0.1', '127.0.0.1', port, port)
    for port, src, exp in ((30101, lan_both, None), (30101, peer, 30101), (30102, peer, 30102), (30102, lan_plain, None)):
        probe('ex-lan', src, lan, port, exp)
    log('PASS: 68 interface/source/destination/port cases, phase=' + phase)


def wait_for_slot(target):
    # nf_conncount garbage collection can be lazy after an abortive close.
    for _ in range(15):
        try:
            return probe('ex-wan', wan, vip, 18443, target, keep=True)
        except AssertionError:
            time.sleep(.12)
    raise RuntimeError('released slot did not recover')


def assert_full():
    before = drops()
    probe('ex-wan', wan, vip, 18443, None)
    need(drops() > before, 'overflow SYN did not hit shared connlimit')


def guard_negatives():
    # Model another port translation in the lab. Default denial at the public
    # port alone wouldn't prove that the post-DNAT input guard is effective.
    table = 's2fw_example_negative_fixture'
    head = f'add rule ip {table} pre'
    nft(f"""create table ip {table}
create chain ip {table} pre {{ type nat hook prerouting priority -101; policy accept; }}
{head} tcp dport 33001 dnat to :{fw.HTTP}
{head} tcp dport 33002 dnat to :{fw.TLS}
{head} iifname "ex-wan" ip daddr {otherwan} tcp dport 18443 dnat to {vip}:{fw.TLS}
{head} iifname "ex-wan" ip saddr {bad} tcp dport 18443 dnat to :{fw.TLS}
{head} iifname "ex-tunnel" tcp dport 18443 dnat to :{fw.TLS}
""")
    def guard_drops():
        c = json.loads(run('nft', '-j', 'list', 'chain', 'inet', 'filter', fw.GUARD))
        return next(x['counter']['packets'] for o in c['nftables'] if 'rule' in o
                    for x in o['rule']['expr'] if {'drop': None} in o['rule']['expr'] and 'counter' in x)
    for i, src, dst, p in [('ex-lan', lan_both, lan, 33001), ('ex-wan', wan, vip, 33002),
                            ('ex-wan', wan, otherwan, 18443), ('ex-wan', bad, vip, 18443),
                            ('ex-tunnel', wg, wgaddr, 18443)]:
        count = guard_drops()
        probe(i, src, dst, p, None)
        need(guard_drops() > count, ('no post-DNAT input drop', i, src, dst, p))
    nft(f'delete table ip {table}')
    log('PASS: 5 deliberately mismatched DNATs hit input guard drop')


def empty_drain_barrier():
    # Stronger than checking sockets: inside this exclusively owned namespace,
    # the synthetic generator is paused. No other clients can send traffic.
    return Path('/proc/sys/net/netfilter/nf_conntrack_count').read_text().strip() == '0'


def wait_empty():
    start = time.monotonic()
    while not empty_drain_barrier():
        need(time.monotonic() - start < 95, 'pre-stage conntracks still present; refusing cut')
        time.sleep(.1)


def test():
    baseline = fw.fixture(example).read_text()
    nft(baseline)
    snapshot = run('nft', '-a', 'list', 'ruleset')
    batches = {p: fw.render(p, example, snapshot) for p in ('stage', 'cut', 'rollback')}
    matrix('native')
    # Test continuity through stage with a pre-stage public connection.
    old = probe('ex-wan', wan, vip, 18443, 18443, keep=True)
    nft(batches['stage'])
    staged = run('nft', '-s', '-a', 'list', 'ruleset')
    echo(old, 18443)
    need(not empty_drain_barrier(), 'open pre-stage connection incorrectly passed gate')
    old.close()
    matrix('staged')
    wait_empty()
    log('PASS: drain barrier closed with pre-stage flow, then namespace conntrack count reached zero')
    held = [probe('ex-wan', wan, vip, 18443, 18443, keep=True) for _ in range(256)]
    old_plain = probe('ex-tunnel', wg, wgaddr, 8080, 8080, keep=True)
    need(staged == run('nft', '-s', '-a', 'list', 'ruleset'), 'staged rules/handles changed; refusing cut')
    for phase,source in [('one-test','198.51.100.4'),('one-primary',wg)]:
        nft(fw.render(phase,example,snapshot))
        first=probe('ex-tunnel',source,wgaddr,8080,fw.HTTP,keep=True)
        probe('ex-tunnel',source,wgaddr,8080,8080)
        nft(batches['rollback'])
        echo(first,fw.HTTP); echo(old_plain,8080); first.close()
        log('PASS: '+phase+' single new connection, withdrawal preserved open sockets')
    nft(batches['cut'])
    new_plain = probe('ex-tunnel', wg, wgaddr, 8080, fw.HTTP, keep=True)
    echo(old_plain, 8080)
    echo(held[0], 18443)
    matrix('cut')
    guard_negatives()
    time.sleep(1)
    held.extend(probe('ex-wan', wan, vip, 18443, fw.TLS, keep=True) for _ in range(fw.WAN_CAP - 256))
    assert_full()
    probe('ex-lan', lan_both, lan, 18443, fw.TLS)
    echo(held[0], 18443)
    echo(held[-1], fw.TLS)
    log('PASS: 256 native + 12032 translated; #12289 hit shared drop; LAN TLS independent')
    nft(batches['rollback'])
    echo(old_plain, 8080)
    echo(new_plain, fw.HTTP)
    old_plain.close()
    new_plain.close()
    assert_full()
    echo(held[0], 18443)
    echo(held[-1], fw.TLS)
    held.pop().close()
    held.append(wait_for_slot(18443))
    assert_full()
    log('PASS: rollback at cap; both old sockets live; released Rust slot refilled by legacy; #12289 dropped')
    for s in held:
        s.close()
    matrix('rollback')


if __name__ == '__main__':
    # Independent of caller intent: require private PID 1, a different network
    # namespace from the caller, lo only, empty rules and private tmpfs sources.
    need(sys.flags.optimize == 0 and os.getpid() == 1 and os.geteuid() == 0, 'use isolated wrapper')
    need(os.readlink('/proc/self/ns/net') != os.environ['FW_OUTER'], 'outer network namespace')
    need([a['ifname'] for a in json.loads(run('ip', '-j', 'link'))] == ['lo'], 'unexpected interface')
    need(not run('nft', 'list', 'tables') and run('findmnt', '-n', '-o', 'FSTYPE', '--target', os.getcwd()) == 'tmpfs', 'unexpected lab state')
    example = sys.argv[1]; need(example in ('alpha', 'beta'), 'example')
    _, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(resource.RLIMIT_NOFILE, (2 * fw.WAN_CAP + 2048, hard))
    server_fd = os.open('/proc/self/ns/net', os.O_RDONLY)
    libc = ctypes.CDLL(None, use_errno=True)
    lan, peer = ('192.0.2.80', '192.0.2.81') if example == 'alpha' else ('192.0.2.81', '192.0.2.80')
    lan_both, lan_plain, lan_denied = ('192.0.2.100', '192.0.2.101', '192.0.2.102')
    wan, bad, vip, otherwan = '203.0.113.48', '203.0.113.49', fw.VIP, '203.0.113.201'
    wgaddr, wg = '198.51.100.1', '198.51.100.2'
    run('ip', 'link', 'set', 'lo', 'up')
    fds = {'lo': server_fd}
    for num, (iface, local, sources) in enumerate([('ex-lan', lan, [lan_both, lan_plain, lan_denied, peer]),
            ('ex-tunnel', wgaddr, [wg,'198.51.100.4']), ('ex-wan', otherwan, [wan, bad])], 1):
        fds[iface] = child(iface, f'192.0.2.{4*num+2}', f'192.0.2.{4*num+1}', f'2001:db8:{num}::', sources)
        run('ip', 'addr', 'add', local + '/32', 'dev', iface)
    run('ip', 'addr', 'add', vip + '/32', 'dev', 'ex-wan')
    need(not run('ip', 'route', 'show', 'default'), 'unexpected default route')
    start_echo([8080, 18443, 18444, fw.HTTP, fw.TLS, 30101, 30102])
    log(f'SYNTHETIC example {example}; isolated TCP/netfilter regression')
    test()
