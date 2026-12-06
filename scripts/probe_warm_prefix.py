#!/usr/bin/env python3
"""Compare first Rust use against an old entry on one approved Chat model.

Uses three serial synthetic requests: old(cold), new(first), old(warm control).
Never prints request text, credentials, response IDs, or completions. No retries.
Both entries must reach the same backend; the caller must supply the genuine
source and authorized credentials for those routes. No proxy or redirects.
"""
import argparse
import http.client
import json
import os
import secrets
import ssl
import sys
from urllib.parse import urlsplit


def read_usage(value):
    usage = value['usage']
    total = usage['prompt_tokens']
    details = usage.get('prompt_tokens_details') or {}
    hits = next((v for v in (details.get('cached_tokens'), usage.get('prompt_cache_hit_tokens'),
                             usage.get('cached_tokens')) if v is not None), None)
    if type(total) is not int or total <= 0 or (hits is not None and (type(hits) is not int or not 0 <= hits <= total)):
        raise ValueError('missing or invalid upstream cache measurement')
    return total, hits


def send(url, body, headers, context):
    u = urlsplit(url)
    if u.scheme not in ('https', 'http') or not u.hostname or u.username is not None or u.password is not None or u.query or u.fragment or u.path not in ('', '/'):
        raise ValueError('expected base URL with no credentials, path or query')
    cls = http.client.HTTPSConnection if u.scheme == 'https' else http.client.HTTPConnection
    conn = cls(u.hostname, u.port, timeout=90, **({'context':context} if u.scheme == 'https' else {}))
    try:
        conn.request('POST','/v1/chat/completions',body=body,headers=headers)
        r = conn.getresponse()
        if r.status != 200:
            raise ValueError(f'entry returned HTTP {r.status}')
        raw = r.read((1 << 20) + 1)
        if len(raw) > 1 << 20:
            raise ValueError('response exceeded probe limit')
        return read_usage(json.loads(raw))
    finally:
        conn.close()


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--old', required=True); p.add_argument('--candidate', required=True)
    p.add_argument('--model', required=True); p.add_argument('--ca', help='trusted TLS CA file')
    p.add_argument('--words', type=int, default=240, help='synthetic random words (32..2048)')
    a = p.parse_args()
    if not 32 <= a.words <= 2048:
        p.error('words must be in 32..2048')
    if a.old.rstrip('/') == a.candidate.rstrip('/'):
        p.error('old and candidate must be separately verified entries')
    rand = secrets.token_hex(16)
    prompt = rand + ' ' + ' '.join(secrets.token_hex(4) for _ in range(a.words)) + ' Reply OK.'
    body = json.dumps({'model':a.model,'messages':[{'role':'user','content':prompt}],
                       'max_tokens':1,'stream':False}).encode()
    headers = {'Content-Type':'application/json','X-Session-ID':'cache-probe-'+rand}
    if token := os.environ.get('SHIM_PROBE_BEARER'):
        headers['Authorization'] = 'Bearer ' + token
    ctx = ssl.create_default_context(cafile=a.ca)
    rows = {}
    for phase, url in [('old_cold',a.old),('rust_first',a.candidate),('old_control',a.old)]:
        rows[phase] = send(url,body,headers,ctx)
        print(json.dumps({phase:{'prompt':rows[phase][0],'cached':rows[phase][1]}}),flush=True)
    (i,c), (j,n), (k,w) = rows.values()
    # A shared chat template can hit even on a fresh nonce. Demand reuse of the
    # nonce-bearing sequence, comparable to the positive old control. Different
    # input lengths or absent control signal leave continuity unverified.
    # When the engine omits the cold count, never turn it into a measured zero.
    # Demand that the old control reuses most of the fresh, random prompt.
    threshold = c + 128 if c is not None else max(128, (i + 1) // 2)
    return 0 if i == j == k and n is not None and w is not None and n >= w >= threshold else 1


if __name__ == '__main__':
    try:
        sys.exit(main())
    except (OSError, ValueError, TypeError, KeyError, http.client.HTTPException) as e:
        print('Probe incomplete:', e.__class__.__name__, file=sys.stderr)
        sys.exit(2)
