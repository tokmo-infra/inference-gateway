"""Only disposable local databases; no host history path or real identities."""
from contextlib import closing
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest

from remaining_roots import expiry_only, inventory


class SnapshotAcceptance(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.files = [self.root / (label + ".snapshot.sqlite3") for label in ("test61", "test62")]
        for path in self.files:
            with closing(sqlite3.connect(path)) as db:
                db.executescript("""
                    CREATE TABLE sessions(root TEXT PRIMARY KEY,scope TEXT NOT NULL,model TEXT NOT NULL,
                                          expires REAL NOT NULL,bytes INTEGER NOT NULL);
                    CREATE TABLE turns(id TEXT PRIMARY KEY,root TEXT NOT NULL REFERENCES sessions(root) ON DELETE CASCADE,
                                       parent TEXT,input BLOB NOT NULL,output BLOB NOT NULL);
                    CREATE INDEX session_expiry ON sessions(expires);
                    CREATE INDEX turns_root ON turns(root);
                """)
            path.chmod(0o600)

    def rows(self, path, *expiries):
        with closing(sqlite3.connect(path)) as db, db:
            for i, expiry in enumerate(expiries):
                db.execute("INSERT INTO sessions VALUES(?, 'opaque', ?, ?, 100)",
                           (str(i), "synthetic-unusual-model-" + str(i), expiry))
                db.execute("INSERT INTO turns VALUES(?,?,NULL,?,?)", (str(i), str(i), b'body-canary', b'not JSON'))

    def cli(self, code):
        proc = subprocess.run([sys.executable, "-B", str(Path(__file__).with_name("remaining_roots.py")), str(self.root)],
                              capture_output=True, text=True, timeout=10)
        self.assertEqual(proc.returncode, code, proc.stderr + proc.stdout)
        self.assertEqual(proc.stderr, "")
        self.assertNotIn("body-canary", proc.stdout)
        self.assertNotIn("synthetic-unusual", proc.stdout)
        return json.loads(proc.stdout)

    def test_expiry_boundary_all_models_all_shards_no_mutation(self):
        self.rows(self.files[0], 99, 100, 100.001)
        self.rows(self.files[1], 100, 101, 102)
        before = {p: p.read_bytes() for p in self.files}  # synthetic test oracle only
        self.assertEqual(inventory(self.root, 100), {"test61": 1, "test62": 2})
        self.assertEqual(self.cli(0)["snapshot_expiry"], "zero_in_snapshots")
        self.assertEqual(set(self.root.iterdir()), set(self.files))
        self.assertEqual(before, {p: p.read_bytes() for p in self.files})

    def test_even_one_unexpired_on_second_shard_blocks(self):
        self.rows(self.files[1], 4102444800.)
        self.assertEqual(self.cli(1)["remaining_by_shard"], {"test61": 0, "test62": 1})

    def test_unrecognized_or_nonfinite_expiry_blocks(self):
        for value in ("unknown", b"unknown", float("inf"), -1):
            with self.subTest(value=value):
                with closing(sqlite3.connect(self.files[0])) as db, db:
                    db.execute("DELETE FROM turns")
                    db.execute("DELETE FROM sessions")
                self.rows(self.files[0], value)
                self.assertEqual(self.cli(2)["snapshot_expiry"], "unknown")

    def test_missing_alias_or_incomplete_files_unknown(self):
        other = self.files[1]
        other.unlink()
        self.cli(2)
        other.symlink_to(self.files[0])
        self.cli(2)
        other.unlink()
        other.write_bytes(bytes(512))
        other.chmod(0o600)
        self.cli(2)

    def test_live_directory_sidecars_or_wal_header_rejected(self):
        for marker in (self.root / "responses.lock", *(Path(str(self.files[1]) + s) for s in ("-wal", "-shm", "-journal"))):
            marker.touch()
            self.cli(2)
            marker.unlink()
        with closing(sqlite3.connect(self.files[0])) as db:
            self.assertEqual(db.execute("PRAGMA journal_mode=WAL").fetchone(), ("wal",))
        self.cli(2)

    def test_unexpected_schema_fails_before_data_query(self):
        with closing(sqlite3.connect(self.files[1])) as db:
            db.executescript("DROP TABLE sessions; CREATE VIEW sessions AS SELECT input AS expires FROM turns;")
        self.cli(2)

    def test_authorizer_forbids_turn_data_and_session_identifiers(self):
        with closing(sqlite3.connect(self.files[0])) as db:
            db.set_authorizer(expiry_only)
            for query in ("SELECT input,output FROM turns", "SELECT root,scope,model FROM sessions", "DELETE FROM sessions"):
                with self.assertRaises(sqlite3.DatabaseError):
                    db.execute(query)


if __name__ == "__main__":
    unittest.main()
