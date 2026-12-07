#!/usr/bin/env python3
"""Render inert review text for the synthetic firewall example. No network access."""
import argparse
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PREFIX = 's2fw_example'
NAT = PREFIX + '_nat'
PRE = PREFIX + '_pre'
ACTIVE = PREFIX + '_active'
GUARD = PREFIX + '_input'
WAN_CAP = 12288
LIMIT = PREFIX + '_wan_capacity'
F = 'inet filter'
VIP = '203.0.113.200'
WAN = 'iifname "ex-wan" ip saddr 203.0.113.48'
LAN_HTTP = 'iifname "ex-lan" ip saddr { 192.0.2.100, 192.0.2.101 }'
LAN_TLS = 'iifname "ex-lan" ip saddr 192.0.2.100'
TUNNEL = 'iifname "ex-tunnel"'
# Dedicated candidate ports only; do not reuse unrelated ports.
HTTP, TLS = 28080, 28443
ANCHOR = LAN_HTTP + ' tcp dport 8080 accept'


def fixture(node):
    if node not in ('alpha', 'beta'):
        raise ValueError('expected alpha or beta')
    return ROOT / f'tests/fixtures/firewall_scheme2_{node}.nft'


def normalize(s):
    s = re.sub(r' # handle [0-9]+(?=\s*$)', '', s, flags=re.M)
    s = re.sub(r'packets [0-9]+ bytes [0-9]+', 'packets 0 bytes 0', s)
    return [line.strip() for line in s.splitlines() if line.strip() and not line.lstrip().startswith('#')]


def render(stage, node, snapshot):
    if normalize(snapshot) != normalize(fixture(node).read_text()):
        raise ValueError('full ruleset differs from synthetic fixture; stop and re-review')
    anchor, = re.findall(r'^\s*' + re.escape(ANCHOR) + r' # handle (\d+)$', snapshot, re.M)
    g = f'add rule {F} {GUARD}'
    lo = f'add rule {F} {LIMIT}'
    def translated(original, target):
        return (f'tcp dport {target} ct status dnat ct original protocol tcp '
                f'ct original proto-dst {original}')
    http, tls = translated(8080, HTTP), translated(18443, TLS)
    if stage == 'stage':
        return '\n'.join([
            f'create table ip {NAT}',
            f'create chain ip {NAT} {PRE} {{ type nat hook prerouting priority dstnat; policy accept; }}',
            f'create chain {F} {GUARD}', f'create chain {F} {LIMIT}',
            # One anonymous count expression for both tuples; only one source reaches it.
            f'{lo} ct count over {WAN_CAP} counter drop',
            # Native traffic, including non-VIP destinations, still traverses the original rule.
            f'{g} {WAN} tcp dport 18443 ct state new jump {LIMIT}',
            f'{g} {WAN} {tls} ct state new jump {LIMIT}',
            f'{g} {WAN} ip daddr {VIP} ct original ip daddr {VIP} {tls} ct state new counter accept',
            f'{g} {LAN_TLS} meta nfproto ipv4 {tls} counter accept',
            f'{g} {LAN_HTTP} meta nfproto ipv4 {http} counter accept',
            f'{g} {TUNNEL} meta nfproto ipv4 {http} counter accept',
            # Wrong or absent original tuple, direct access, wrong iif/source: always deny.
            f'{g} tcp dport {{ {HTTP}, {TLS} }} counter drop',
            f'insert rule {F} input position {anchor} jump {GUARD}',
        ]) + '\n'
    if stage in ('one-primary','one-test'):
        ip='198.51.100.2' if stage=='one-primary' else '198.51.100.4'
        ticket='ticket_'+stage[-4:]
        return '\n'.join([f'create chain ip {NAT} {ACTIVE}',
            f'create set ip {NAT} {ticket} {{ type ipv4_addr; size 1; flags timeout; }}',
            f'add element ip {NAT} {ticket} {{ {ip} timeout 45s }}',
            f'add rule ip {NAT} {ACTIVE} iifname "ex-tunnel" ip saddr {ip} ip saddr @{ticket} ip daddr 198.51.100.1 tcp dport 8080 ct direction original ct state new ct status & confirmed == 0 tcp flags & (fin|syn|rst|ack) == syn limit rate 1/day burst 1 packets counter dnat to :{HTTP}',
            f'add rule ip {NAT} {PRE} jump {ACTIVE}'])+'\n'
    if stage == 'cut':
        a = f'add rule ip {NAT} {ACTIVE}'
        # Port-only DNAT keeps the original address, including a secondary VIP. No output hook.
        return '\n'.join([
            f'create chain ip {NAT} {ACTIVE}',
            *[f'{a} {acl} fib daddr type local tcp dport {p} counter dnat to :{q}'
              for acl, p, q in [(LAN_HTTP, 8080, HTTP), (TUNNEL, 8080, HTTP),
                                (LAN_TLS, 18443, TLS), (WAN + f' ip daddr {VIP}', 18443, TLS)]],
            f'add rule ip {NAT} {PRE} jump {ACTIVE}',
        ]) + '\n'
    if stage == 'rollback':
        return '\n'.join([f'flush chain ip {NAT} {PRE}', f'flush chain ip {NAT} {ACTIVE}',
                          f'delete chain ip {NAT} {ACTIVE}']) + '\n'
    raise ValueError(stage)


if __name__ == '__main__':
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('stage', choices=['stage','one-test','one-primary','cut','rollback'])
    p.add_argument('--example', choices=('alpha', 'beta'), required=True)
    p.add_argument('--baseline', type=Path, required=True, help='synthetic example fixture or its nft -a listing')
    args = p.parse_args()
    try:
        candidate = render(args.stage, args.example, args.baseline.read_text())
        # These are review artifacts, including the cut. Only the isolated lab
        # consumes executable batches; no CLI phase is an activation mechanism.
        print('# SYNTHETIC EXAMPLE ONLY: every line is inert. See docs/firewall-scheme2.md.')
        for line in candidate.splitlines():
            print('# ' + line)
    except ValueError as e:
        p.exit(1, f'candidate refused: {e}\n')
