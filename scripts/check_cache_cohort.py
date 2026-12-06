#!/usr/bin/env python3
"""Read a candidate's own usage ledger; print per-model counts, never customer data.

Run after a bounded canary, with --since set to its UTC Unix start time.
A zero exit confirms evidence of at least one upstream hit per requested model
in that window. It does not establish a hit rate, backend attribution or UI parity.
"""
import argparse
from collections import Counter
import json
from pathlib import Path
import sys


def report(rows, models, since):
    counts = {m: Counter(success=0, positive=0, zero=0, unknown=0) for m in models}
    for row in rows:
        model = row.get('model')
        if model not in counts or row.get('status') != 200 or row['ts'] < since:
            continue
        c = counts[model]
        c['success'] += 1
        measured = row.get('cached_measured')
        if 'cached_measured' not in row and row.get('cached', 0) > 0:
            measured = row['cached']  # Older ledgers collapsed missing and zero.
        if row.get('usage_src') != 'upstream' or type(measured) is not int or measured < 0:
            c['unknown'] += 1
        else:
            c['positive' if measured else 'zero'] += 1
    return counts


def records(directory):
    for path in sorted(directory.glob('usage-*.jsonl')):
        with path.open('rb') as f:
            for line in f:
                if not line.endswith(bytes([10])):  # Writer may still be appending.
                    break
                yield json.loads(line)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    parser.add_argument('--since', type=float, required=True, help='UTC Unix seconds')
    parser.add_argument('--model', action='append', required=True)
    args = parser.parse_args()
    if not args.directory.is_dir():
        parser.error('ledger directory not found')
    counts = report(records(args.directory), args.model, args.since)
    print(json.dumps(counts, sort_keys=True))
    return 0 if all(c['positive'] for c in counts.values()) else 1


if __name__ == '__main__':
    sys.exit(main())
