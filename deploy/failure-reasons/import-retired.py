"""Import a retired generation's JSONL segments without copying raw customer data.
Run as root on the host, against trusted local paths. No live-directory import.
"""
import argparse
from contextlib import ExitStack
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pwd
import re
import stat
import time


def migrate(pool, source, kind, apply):
    uid = pwd.getpwnam('shim').pw_uid
    target = pool / kind
    if pool.resolve()!=pool or pool.stat().st_uid!=0 or pool.stat().st_mode & 0o022: raise ValueError("unsafe pool root")
    for directory in (source, target):
        m = directory.lstat()
        if directory.resolve() != directory or not stat.S_ISDIR(m.st_mode) or m.st_uid != uid or stat.S_IMODE(m.st_mode) != 0o700:
            raise ValueError(f'unexpected owner, mode or path: {directory}')
    if source.stat().st_dev != target.stat().st_dev or source == target:
        raise ValueError('expected distinct directories on the same filesystem')
    with ExitStack() as handles:
        for path in (pool/'pool.lock', source/('failures.lock' if kind == 'raw' else '.writer.lock')):
            fd = os.open(path, os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK)
            handles.callback(os.close, fd)
            m = os.fstat(fd)
            if not stat.S_ISREG(m.st_mode) or m.st_uid != uid or m.st_nlink != 1:
                raise ValueError('unexpected lock file')
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        for env in Path('/proc').glob('[0-9]*/environ'):
            try:
                values = env.read_bytes().split(bytes(1))
            except (FileNotFoundError, ProcessLookupError):
                continue
            if any(v.split(b'=', 1)[-1] == os.fsencode(source) for v in values):
                raise ValueError('source is still used by a process')
        used = sum(f.stat().st_size for k in ('raw','reasons') for f in (pool/k).iterdir())
        reserve = int((pool/'legacy-reserved-bytes').read_text())
        for f in sorted(source.iterdir()):
            if kind == 'raw':
                if not re.fullmatch(r'failures[.]jsonl(?:[.][0-9]+)?', f.name): continue
            else:
                match = re.fullmatch(r'failure-([0-9]+)-[0-9a-f]{32}[.]jsonl', f.name)
                if not match: continue
            m = f.lstat()
            if not stat.S_ISREG(m.st_mode) or m.st_nlink != 1 or m.st_uid != uid or stat.S_IMODE(m.st_mode) != 0o600: raise ValueError('unexpected log file')
            if not m.st_size: continue
            stamp = m.st_mtime_ns if kind == 'raw' else int(match[1]) * 10**9
            with f.open('rb') as h:
                digest = hashlib.file_digest(h, 'sha256').hexdigest() if hasattr(hashlib,'file_digest') else stream_hash(h)
                h.seek(-1, 2)
                if h.read() != bytes([10]): raise ValueError(f'incomplete final line: {f}')
            name = hashlib.sha256((str(f)+digest).encode()).hexdigest()[:32]
            dst = target / f'archive-{stamp}-{name}.jsonl'
            fresh = f.lstat()
            if dst.exists() or dst.is_symlink() or (fresh.st_ino,fresh.st_size,fresh.st_mtime_ns)!=(m.st_ino,m.st_size,m.st_mtime_ns): raise ValueError('source or destination changed')
            used += m.st_size
            if used + reserve > 32 * 2**30: raise ValueError('combined diagnostic budget exceeded')
            if apply:
                f.rename(dst)
                assert dst.stat().st_ino == m.st_ino and dst.stat().st_size == m.st_size
            print(json.dumps(dict(source=str(f),destination=str(dst),size=m.st_size,sha256=digest,moved=apply)),flush=True)


def stream_hash(h):
    digest=hashlib.sha256()
    while chunk:=h.read(1024*1024): digest.update(chunk)
    return digest.hexdigest()


if __name__ == '__main__':
    p=argparse.ArgumentParser();p.add_argument('pool',type=Path);p.add_argument('source',type=Path);p.add_argument('kind',choices=['raw','reasons']);p.add_argument('--apply',action='store_true');a=p.parse_args();migrate(a.pool,a.source,a.kind,a.apply)
