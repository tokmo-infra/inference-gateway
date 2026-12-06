#!/usr/bin/env python3
"""Copy authorized Rust Responses roots into an offline single-writer store.

The manifest is an operator-approved, private file. It is never obtained from
request headers. Both inputs must be offline, and the destination must already
have the gateway's schema. This tool never transfers native backend IDs.
"""
import argparse
import fcntl
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import sqlite3
import stat
import sys
import time
from contextlib import ExitStack, closing

ID = re.compile(r"resp_shim_([a-z0-9]{1,16})_([0-9a-f]{32})_([0-9a-f]{32})\Z")
SCOPE = re.compile(r"[0-9a-f]{64}\Z")
LIMIT = 64 * 1024**2


def opaque(key, purpose, parts):
    wire = json.dumps(["shim-binding/v1", purpose, *parts], ensure_ascii=False,
                      separators=(",", ":")).encode()
    return "v1." + hmac.digest(key, wire, "sha256").hex()


def target_scope(binding_key, cluster_key, deployment, caller, model, binding):
    tenant = opaque(binding_key, "ingress-channel/v1", [deployment, caller])
    scope = opaque(binding_key, "response-history", [tenant, binding["namespace"],
                   binding["profile"], binding["version"], binding.get("id") or model])
    return hmac.digest(cluster_key, b"contract-binding/v1\0" + scope.encode(), "sha256").hex()


def store(stack, path, mode):
    st = path.lstat()
    if not stat.S_ISDIR(st.st_mode) or st.st_uid != os.geteuid() or st.st_mode & 0o077:
        raise ValueError("store directory must be private and owned by the operator")
    fd = os.open(path / "responses.lock", os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK)
    stack.callback(os.close, fd)
    meta = os.fstat(fd)
    if not stat.S_ISREG(meta.st_mode) or meta.st_nlink != 1:
        raise ValueError("invalid history lock")
    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    st = (path / "responses.sqlite3").lstat()
    if not stat.S_ISREG(st.st_mode) or st.st_mode & 0o077 or st.st_nlink != 1:
        raise ValueError("invalid history database")
    return stack.enter_context(closing(sqlite3.connect((path / "responses.sqlite3").absolute().as_uri() + f"?mode={mode}", uri=True)))


def apply(src, dst, manifest, rules, callers, binding_key, cluster_key, deployment):
    if not all(32 <= len(k) <= 4096 for k in (binding_key, cluster_key)) or not deployment.strip():
        raise ValueError("invalid key or deployment")
    dst.execute("PRAGMA foreign_keys=ON")
    for db in (src, dst):
        if db.execute("PRAGMA quick_check").fetchall() != [("ok",)] or db.execute("PRAGMA foreign_key_check").fetchone():
            raise ValueError("SQLite integrity check failed")
    now = time.time()
    digest = hashlib.sha256()
    copied = turns_copied = 0
    dst.execute("BEGIN IMMEDIATE")
    try:
        for entry in manifest:
            owner, root, old_scope, model, caller = (entry[k] for k in ("owner", "root", "old_scope", "model", "caller"))
            match = ID.fullmatch(f"resp_shim_{owner}_{root}_{'0' * 32}")
            if not match or not SCOPE.fullmatch(old_scope) or not entry.get("evidence"):
                raise ValueError("invalid or unproven root mapping")
            policy = callers[caller]
            allowed = policy.get("models")
            if allowed is not None and model.lower() not in {m.lower() for m in allowed}:
                raise ValueError("caller cannot use this model")
            binding = rules["backend_bindings"][model]
            if binding.get("responses_history") != "shim":
                raise ValueError("cannot migrate a model without Shim-owned history")
            session = src.execute("SELECT root,scope,model,expires,bytes FROM sessions WHERE root=? AND scope=? AND model=? AND expires>?", (root,old_scope,model,now)).fetchone()
            if session is None or not 0 <= session[4] <= LIMIT:
                raise ValueError("missing, expired or oversized source root")
            scope = target_scope(binding_key, cluster_key, deployment, caller, model, binding)
            dst.execute("INSERT INTO sessions VALUES(?,?,?,?,?)", (root, scope, model, *session[3:]))
            parents = {}
            size = 0
            for id_, r, parent, inp, out in src.execute("SELECT id,root,parent,input,output FROM turns WHERE root=? ORDER BY id", (root,)):
                size += len(inp) + len(out)
                parsed = ID.fullmatch(id_)
                if size > LIMIT or not parsed or parsed.group(1, 2) != (owner, root) or not all(isinstance(json.loads(v), list) for v in (inp, out)):
                    raise ValueError("invalid or oversized source turn")
                parents[id_] = parent
                dst.execute("INSERT INTO turns VALUES(?,?,?,?,?)", (id_, r, parent, inp, out))
                if (r,parent,inp,out) != dst.execute("SELECT root,parent,input,output FROM turns WHERE id=?", (id_,)).fetchone():
                    raise ValueError("turn verification failed")
                digest.update(json.dumps([id_,parent,len(inp),len(out)], separators=(",", ":")).encode())
                digest.update(inp)
                digest.update(out)
            if size != session[4] or sum(v is None for v in parents.values()) != 1:
                raise ValueError("invalid root byte count or parent graph")
            seen = set()
            for leaf in parents:
                path = set()
                while leaf is not None and leaf not in seen:
                    if leaf in path or leaf not in parents or len(path) >= 2048:
                        raise ValueError("invalid parent graph")
                    path.add(leaf)
                    leaf = parents[leaf]
                seen.update(path)
            copied += 1
            turns_copied += len(parents)
        dst.commit()
    except BaseException:
        dst.rollback()
        raise
    return {"roots":copied, "turns":turns_copied, "turn_sha256":digest.hexdigest()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("source", "destination", "manifest", "rules", "callers", "binding-key", "cluster-key"):
        parser.add_argument("--" + name, required=True, type=Path)
    parser.add_argument("--deployment", required=True)
    args = parser.parse_args()
    if args.source.resolve() == args.destination.resolve():
        parser.error("source and destination must differ")
    os.umask(0o077)
    try:
        with ExitStack() as stack:
            source = store(stack, args.source, "ro")
            destination = store(stack, args.destination, "rw")
            report = apply(source, destination, json.loads(args.manifest.read_text()), json.loads(args.rules.read_text()), json.loads(args.callers.read_text())["callers"], args.binding_key.read_bytes(), args.cluster_key.read_bytes(), args.deployment)
        print(json.dumps(report))
    except (OSError, ValueError, TypeError, AttributeError, KeyError, sqlite3.Error) as exc:
        # SQLite/config errors can embed data. Only output generic diagnostics.
        sys.exit(f"migration failed ({type(exc).__name__}); no rows were committed")


if __name__ == "__main__":
    main()
