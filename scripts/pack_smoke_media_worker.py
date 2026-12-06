#!/usr/bin/env python3
"""Build a deterministic, offline Python import archive for the release smoke test."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import zipfile


def pack(revision, binary, output):
    repo = Path(__file__).resolve().parents[1]
    def git(*args):
        return subprocess.check_output(['git', '-C', str(repo), *args])
    commit = git('rev-parse', '--verify', '--end-of-options', revision + '^{commit}').decode().strip()
    modules = git('ls-tree', '-r', '--name-only', commit, 'src/shim_media').decode().splitlines()
    if not {'src/shim_media/' + n + '.py' for n in ('__init__', 'media_service', 'codec', 'media_formats')} <= set(modules):
        raise ValueError('incomplete Worker tree')
    binary_hash = hashlib.sha256(binary.read_bytes()).hexdigest()
    # Only the receiver can execute a cross-built binary; it checks --version.
    with output.open('xb') as stream, zipfile.ZipFile(stream, 'w') as archive:
        for module in sorted(modules):
            if not re.fullmatch(r'src/shim_media/[A-Za-z0-9_]+\.py', module):
                raise ValueError(f'unexpected Worker package member: {module}')
            archive.writestr(zipfile.ZipInfo(module[4:]), git('show', f'{commit}:{module}'))
        archive.writestr(zipfile.ZipInfo('release.json'), json.dumps(
            {'revision': commit, 'gateway_sha256': binary_hash}, sort_keys=True))
    print(f'{hashlib.sha256(output.read_bytes()).hexdigest()}  {output.name}')


if __name__ == '__main__':
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--revision', required=True)
    p.add_argument('--binary', required=True, type=Path)
    p.add_argument('--output', required=True, type=Path)
    args = p.parse_args()
    pack(args.revision, args.binary, args.output)
