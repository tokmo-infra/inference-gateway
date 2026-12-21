#!/usr/bin/env python3
"""Offline release tool. Create a private second index and pin immutable blobs on the same disk."""
import argparse, os, re, sqlite3, stat, time
from contextlib import closing
from pathlib import Path


def seed(src, dst):
    meta = src.lstat()
    if not stat.S_ISDIR(meta.st_mode) or meta.st_uid != os.geteuid() or meta.st_mode & 0o077:
        raise ValueError('run as the existing worker owner on a private cache directory')
    dst.mkdir(mode=0o700)
    if dst.stat().st_dev != meta.st_dev:
        raise ValueError('candidate cache must be on the same filesystem')
    index = 'index-v1.sqlite3'
    with closing(sqlite3.connect((src/index).resolve(strict=True).as_uri()+'?mode=ro', uri=True)) as old, \
         closing(sqlite3.connect(dst/index)) as new:
        old.backup(new, pages=256)
        if new.execute('pragma quick_check').fetchone() != ('ok',):
            raise ValueError('invalid snapshot')
        new.execute('delete from entries where expires <= ?', (time.time_ns(),))
        count, missed = 0, []
        for key, size in new.execute('select key,size from entries'):
            if not re.fullmatch('r?[0-9a-f]{64}',key):
                raise ValueError('unexpected media key')
            folder = dst/key[0]
            folder.mkdir(mode=0o700,exist_ok=True)
            path = src/key[0]/key
            try:
                if not stat.S_ISDIR(path.parent.lstat().st_mode):
                    raise ValueError('invalid cache shard')
                os.link(path,folder/key,follow_symlinks=False)
                info = (folder/key).lstat()
                if not stat.S_ISREG(info.st_mode) or info.st_size != size or info.st_uid != meta.st_uid:
                    (folder/key).unlink()
                    raise ValueError('invalid cached file')
                count += 1
            except FileNotFoundError:  # evicted after the SQLite snapshot
                missed.append((key,))
        new.executemany('delete from entries where key=?',missed)
        new.commit()
        return count, len(missed)


if __name__ == '__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('source',type=Path)
    parser.add_argument('candidate',type=Path)
    args=parser.parse_args()
    print('seeded=%d evicted_during_snapshot=%d' % seed(args.source,args.candidate))
