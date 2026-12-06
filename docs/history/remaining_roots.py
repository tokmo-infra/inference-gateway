"""Count unexpired sessions in two detached, standalone Rust history backups.

Exit 0: zero in both supplied snapshots; 1: some remain; 2: unknown.
No network, production paths, snapshot creation, migration, or writer fencing.
"""
import argparse
from contextlib import closing
import json
import math
import os
from pathlib import Path
import sqlite3
import stat
import sys
import time


SHARDS = ("test61", "test62")
SCHEMAS = {
    "sessions": (("root", "TEXT"), ("scope", "TEXT"), ("model", "TEXT"),
                 ("expires", "REAL"), ("bytes", "INTEGER")),
    "turns": (("id", "TEXT"), ("root", "TEXT"), ("parent", "TEXT"),
              ("input", "BLOB"), ("output", "BLOB")),
}


def file_metadata(path):
    st = path.lstat()
    if (not stat.S_ISREG(st.st_mode) or st.st_nlink != 1 or st.st_size < 100
            or st.st_uid != os.geteuid() or st.st_mode & 0o077):
        raise ValueError("not a standalone snapshot")
    if any(os.path.lexists(str(path) + suffix) for suffix in ("-wal", "-shm", "-journal")):
        raise ValueError("snapshot has a sidecar")
    return st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns


def expiry_only(action, table, column, database, origin):
    allowed = origin is None and (
        action == sqlite3.SQLITE_SELECT or
        (action == sqlite3.SQLITE_READ and (database, table, column) == ("main", "sessions", "expires")) or
        (action == sqlite3.SQLITE_FUNCTION and column in ("typeof", "sum", "coalesce")))
    return sqlite3.SQLITE_OK if allowed else sqlite3.SQLITE_DENY


def inspect_snapshot(path, cutoff):
    with path.open("rb") as fp:
        header = fp.read(20)
    if header[:16] != b"SQLite format 3\0" or header[18:20] != b"\x01\x01":
        raise ValueError("expected standalone rollback-journal format")
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
        db.execute("PRAGMA query_only=ON")
        db.execute("PRAGMA trusted_schema=OFF")
        # table_list distinguishes ordinary tables from views, shadow and virtual tables.
        tables = {row[1]: row[2] for row in db.execute("PRAGMA main.table_list")}
        if {name for name in tables if not name.startswith("sqlite_")} != set(SCHEMAS):
            raise ValueError("unexpected store schema")
        for name, schema in SCHEMAS.items():
            if tables.get(name) != "table":
                raise ValueError("unexpected table")
            columns = list(db.execute(f"PRAGMA main.table_xinfo({name})"))
            if (tuple((c[1], c[2]) for c in columns) != schema
                    or [c[1] for c in columns if c[5]] != [schema[0][0]] or any(c[6] for c in columns)):
                raise ValueError("unexpected columns")
        db.set_authorizer(expiry_only)
        # Scan every session, across all scopes/models; don't trust an expiry index or SQLite's type coercion.
        bad, remaining = db.execute("""
            SELECT coalesce(sum(CASE WHEN typeof(expires) IN ('integer','real') AND expires BETWEEN 0 AND ?
                                     THEN 0 ELSE 1 END), 0), coalesce(sum(expires > ?), 0)
              FROM main.sessions NOT INDEXED
        """, (sys.float_info.max, cutoff)).fetchone()
        if bad:
            raise ValueError("invalid expiry")
        return remaining


def inventory(directory, cutoff):
    if not math.isfinite(cutoff) or cutoff <= 0:
        raise ValueError("invalid clock")
    st = directory.lstat()
    if (not stat.S_ISDIR(st.st_mode) or st.st_uid != os.geteuid() or st.st_mode & 0o077
            or os.path.lexists(directory / "responses.lock")):
        raise ValueError("expected a private backup directory, not a gateway store")
    paths = {node: directory.absolute() / (node + ".snapshot.sqlite3") for node in SHARDS}
    before = {node: file_metadata(path) for node, path in paths.items()}
    if len({meta[:2] for meta in before.values()}) != len(SHARDS):
        raise ValueError("duplicate file")
    counts = {node: inspect_snapshot(path, cutoff) for node, path in paths.items()}
    if before != {node: file_metadata(path) for node, path in paths.items()}:
        raise ValueError("snapshots changed")
    return counts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("snapshot_directory", type=Path)
    args = parser.parse_args()
    cutoff = int(time.time())
    try:
        counts = inventory(args.snapshot_directory, cutoff)
    except (OSError, ValueError, sqlite3.Error):
        print(json.dumps({"snapshot_expiry": "unknown", "reason": "missing, changed, invalid or unreadable backup pair"}))
        return 2
    remain = any(counts.values())
    print(json.dumps({"snapshot_expiry": "roots_remain" if remain else "zero_in_snapshots",
                      "as_of_unix": cutoff, "remaining_by_shard": counts}))
    return int(remain)


if __name__ == "__main__":
    sys.exit(main())
