"""Assemble a NEW private candidate registry from two separately approved snapshots. No network.
Use in a private local staging directory only. Neither input is changed. No key material in output messages.
"""

import argparse
import copy
import json
import os
import re
import stat
import tempfile
from pathlib import Path


def need(ok, msg):
    if not ok:
        raise ValueError(msg)


def unique(pairs):
    d = {}
    for k, v in pairs:
        need(k not in d, "duplicate input field")
        d[k] = v
    return d


def load(p):
    return json.loads(Path(p).read_bytes(), object_pairs_hook=unique)


def merge(wg, old, review):
    need(
        old["auth_fail_status"] == review["auth_fail_status"] == 403
        and old["version"] == review["version"] == 1,
        "TLS policy version/status mismatch",
    )
    need(
        set(old["callers"]) == set(review["callers"]) == {"hk", "canary"},
        "TLS caller set mismatch",
    )
    need(
        wg.get("auth_fail_status", 403) == 403
        and not (
            set(wg)
            - {"version", "callers", "auth_fail_status", "wg_history_shared_channels"}
        ),
        "unreviewed WG document",
    )
    out = copy.deepcopy(wg)
    rows = out["callers"]
    sources = set()
    for name, row in rows.items():
        need(
            name not in old["callers"]
            and row.get("listeners") == ["plain"]
            and row.get("plain_source_compat") is True
            and not row.get("allow_keyless_src")
            and "key_sha256" not in row,
            "unreviewed WG caller shape",
        )
        nets = row["src_cidrs"]
        need(len(nets) == 1 and nets[0] not in sources, "duplicate WG source")
        sources.add(nets[0])
        need(set(row["models"]).isdisjoint({"kimi-k3", "glm-5.3"}), "retired model in WG grant")
    need(
        sources == {"10.98.0.2/32", "10.98.0.3/32", "10.98.0.4/32"},
        "WG source set mismatch",
    )
    for name, row in old["callers"].items():
        shape = copy.deepcopy(row)
        slots = shape.pop("key_sha256", None)
        need(
            isinstance(slots, list)
            and all(
                isinstance(x, str) and re.fullmatch("[0-9a-fA-F]{64}", x) for x in slots
            ),
            "invalid TLS key slots",
        )
        shape["key_slots"] = len(slots)
        need(shape == review["callers"][name], "TLS ACL, slots or quota drift")
        rows[name] = dict(row, legacy_binding_cache=True)
    out["auth_fail_status"] = 403
    return out


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("wg", type=Path)
    p.add_argument("tls", type=Path)
    p.add_argument("new", type=Path)
    a = p.parse_args()
    out = merge(
        load(a.wg), load(a.tls), load(Path(__file__).with_name("tls-policy.shape.json"))
    )
    parent = a.new.parent.stat()
    need(
        stat.S_ISDIR(parent.st_mode)
        and parent.st_uid == os.geteuid()
        and not parent.st_mode & 0o077,
        "private staging parent required",
    )
    fd, name = tempfile.mkstemp(dir=a.new.parent)
    try:
        with os.fdopen(fd, "w") as f:
            json.dump(out, f, separators=(",", ":"))
            f.flush()
            os.fsync(f.fileno())
        os.link(name, a.new)  # no overwrite, including links
    finally:
        os.unlink(name)


if __name__ == "__main__":
    main()
