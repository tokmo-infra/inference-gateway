#!/usr/bin/env python3
"""Read-only rollout checks. No body, credentials or environment values in output."""
import argparse
import json
from pathlib import Path
import re
import subprocess
import time
import urllib.parse
import urllib.request


def run(*args):
    return subprocess.check_output(args, timeout=5, text=True).strip()


def unit(name):
    if not re.fullmatch(r'[a-zA-Z0-9@_.-]+\.service', name) or name.startswith('-'):
        raise ValueError('expected an exact service unit')
    fields = ('ActiveState MainPID InvocationID Requires Wants BindsTo PartOf After '
              'RequiredBy BoundBy ConsistsOf PropagatesStopTo NeedDaemonReload Job')
    raw = run('systemctl', 'show', '-p', ','.join(fields.split()), name)
    result = dict(line.split('=', 1) for line in raw.splitlines() if '=' in line)
    if result.get('ActiveState') != 'active' or int(result['MainPID']) < 2 or not result['InvocationID']:
        raise RuntimeError(f'{name} not active')
    if result.get('Job') or result.get('NeedDaemonReload') != 'no':
        raise RuntimeError(f'{name} changing')
    return result


def env(pid):
    parts = Path(f'/proc/{pid}/environ').read_bytes().decode().split(chr(0))
    return dict(x.split('=', 1) for x in parts if x.startswith('SHIM_'))


def metrics(port):
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(f'http://127.0.0.1:{port}/metrics', timeout=3) as response:
        return {k: float(v) for line in response.read().decode().splitlines()
                if line.startswith(('shim_', 'tokmo_shim_')) and '{' not in line
                for k, v in [line.split()[:2]]}


def inspect(name, history):
    u = unit(name)
    pid = u['MainPID']
    e = env(pid)
    topology = json.loads(Path(e['SHIM_PRIMARY_STANDBY_CONFIG']).read_bytes())
    ports = [int(topology[k]) for k in ('http_port', 'tls_port')]
    ports.append(int(e['SHIM_LEGACY_MONITOR_BIND'].rsplit(':', 1)[1]))
    expr = '( ' + ' or '.join('sport = :' + str(p) for p in ports) + ' )'
    rows = run('ss', '-Htanp', expr).splitlines()
    if not all(any(f':{p} ' in row and row.startswith('LISTEN') and f'pid={pid},' in row
                   for row in rows) for p in ports):
        raise RuntimeError('unexpected listener owner')
    tcp = sum(row.split()[0] not in ('LISTEN', 'TIME-WAIT') for row in rows)
    m = metrics(int(topology['management_port']))
    counters = {k: v for k, v in m.items() if k.startswith(('shim_failure_', 'shim_ledger_', 'tokmo_shim_ledger_')) and k.endswith('_total')}
    if 'tokmo_shim_ledger_records_total' not in counters:
        raise RuntimeError('missing ledger counter')
    h = unit(history)
    coupled = any(history in u.get(k, '').split() for k in ('Requires', 'BindsTo', 'PartOf')) or any(
        name in h.get(k, '').split() for k in ('RequiredBy', 'BoundBy', 'ConsistsOf', 'PropagatesStopTo'))
    if unit(name)['InvocationID'] != u['InvocationID']:
        raise RuntimeError('unit changed during sample')
    return dict(pid=pid, invocation=u['InvocationID'], ports=ports, tcp=tcp,
                inflight=m['shim_inflight'], pending=m['shim_ledger_pending_records'],
                history_coupled=coupled, history_invocation=h['InvocationID'], counters=counters), e


def compare(a, b):
    files = ('SHIM_RULES_PATH', 'SHIM_INGRESS_CALLERS_PATH', 'SHIM_PRIMARY_STANDBY_REVIEWED_DESTINATIONS_PATH')
    paths = ('SHIM_FAILURE_LOG_DIR', 'SHIM_FAILURE_REASON_DIR', 'SHIM_LEDGER_DIR')
    expected = {*files, *paths, 'SHIM_PRIMARY_STANDBY_CONFIG', 'SHIM_LEGACY_MONITOR_BIND'}
    delta = {k for k in a.keys() | b.keys() if a.get(k) != b.get(k)}
    if set(a) != set(b) or delta - expected:
        raise RuntimeError(f'unreviewed environment differences: {sorted(delta)}')
    for key in files:
        if Path(a[key]).read_bytes() != Path(b[key]).read_bytes():
            raise RuntimeError(f'{key} contents differ')
    if {Path(a[k]).resolve() for k in paths} & {Path(b[k]).resolve() for k in paths}:
        raise RuntimeError('per-generation storage overlaps')
    def inventory(e):
        t = json.loads(Path(e['SHIM_PRIMARY_STANDBY_CONFIG']).read_bytes())
        return {k: v for k, v in t.items() if k not in ('http_port', 'tls_port', 'management_port')}
    if inventory(a) != inventory(b):
        raise RuntimeError('non-port topology drift')
    return sorted(delta)


def check_scrapes(instance, expected_start):
    """Run on the monitoring host. Check actual scrapes, not repeated instant-query values."""
    if not re.fullmatch(r'[0-9.]+:[0-9]+', instance) or not expected_start:
        raise SystemExit('supply the address:port and --expected-start from the new metrics port')
    names = ('up', 'tokmo_shim_process_start_time_seconds', 'tokmo_shim_ledger_records_total')
    query = '{job="shim_tls",instance="' + instance + '",__name__=~"' + '|'.join(names) + '"}[2m]'
    url = 'http://127.0.0.1:9090/api/v1/query?' + urllib.parse.urlencode({'query': query})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(url, timeout=4) as r:
        rows = json.load(r)['data']['result']
    data = {row['metric']['__name__']: row['values'][-2:] for row in rows}
    if len(rows) != 3 or set(data) != set(names) or any(len(d) < 2 for d in data.values()):
        raise SystemExit('need two complete scrapes from one target')
    timestamps = [t for t, _ in data['up']]
    if (timestamps[0] >= timestamps[1] or not -5 <= time.time() - timestamps[-1] < 45
            or any([t for t, _ in d] != timestamps for d in data.values())
            or any(float(x) != 1 for _, x in data['up'])
            or any(float(x) != expected_start for _, x in data[names[1]])):
        raise SystemExit('scrape stale, failed or still targeting another process')
    print(json.dumps(data))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('old', nargs='?')
    parser.add_argument('--scrape', metavar='IP:PORT', help='verify two scrapes on the Prometheus host')
    parser.add_argument('--expected-start', type=int)
    parser.add_argument('new', nargs='?')
    parser.add_argument('--history', default='tokmo-history@unified.service')
    parser.add_argument('--observe', type=int, default=0, help='wait up to this many seconds for 90 s idle')
    args = parser.parse_args()
    if args.scrape:
        if args.old or args.observe:
            parser.error('use --scrape separately on the monitoring host')
        return check_scrapes(args.scrape, args.expected_start)
    if not args.old or args.observe < 0:
        parser.error('expected an active gateway unit and a nonnegative observation time')
    old, a = inspect(args.old, args.history)
    print(json.dumps(old), flush=True)
    if args.new:
        new, b = inspect(args.new, args.history)
        if old['history_coupled'] or new['history_coupled']:
            raise RuntimeError('history stop can propagate to a gateway')
        if set(old['ports']) & set(new['ports']) or new['history_invocation'] != old['history_invocation']:
            raise RuntimeError('overlapping ports or history instance drift')
        print(json.dumps(dict(new=new, changed=compare(a, b))), flush=True)
    if not args.observe:
        return
    until = time.monotonic() + args.observe
    idle = None
    while True:
        now = time.monotonic()
        current, _ = inspect(args.old, args.history)
        if any(current[k] != old[k] for k in ('invocation', 'history_invocation', 'ports')):
            raise RuntimeError('generation or dependency changed')
        if current['tcp'] or current['pending'] or current['inflight'] or current['counters'] != old['counters']:
            idle = None
        elif idle is None:
            idle = time.monotonic()
        old = current
        duration = max(0, int(now - idle)) if idle is not None else 0
        print(json.dumps(dict(tcp=old['tcp'], inflight=old['inflight'], pending=old['pending'], idle=duration)), flush=True)
        if duration >= 90:
            if args.new and unit(args.new)['InvocationID'] != new['invocation']:
                raise RuntimeError('candidate changed during observation')
            return
        if now > until:
            raise SystemExit('still active; keep the old process')
        time.sleep(3)


if __name__ == '__main__':
    main()
