"""Node-local TLS ACLs survive the merge; a changed quota cannot be published unnoticed."""

from copy import deepcopy
import importlib.util
from pathlib import Path

import pytest

spec = importlib.util.spec_from_file_location(
    "assembler",
    Path(__file__).resolve().parents[1] / "deploy/ingress/assemble_registry.py",
)
assembler = importlib.util.module_from_spec(spec)
spec.loader.exec_module(assembler)


def test_tls_quota_pin_and_separate_wg_scope():
    wg = {
        "callers": {
            f"source-{i}": {
                "listeners": ["plain"],
                "src_cidrs": [f"10.98.0.{i}/32"],
                "models": ["example"],
                "plain_source_compat": True,
            }
            for i in (2, 3, 4)
        }
    }
    review = {
        "version": 1,
        "auth_fail_status": 403,
        "callers": {
            name: {"listeners": ["tls"], "max_concurrency": limit, "key_slots": 1}
            for name, limit in [("hk", 32), ("canary", 4)]
        },
    }
    old = deepcopy(review)
    for i, row in enumerate(old["callers"].values()):
        row.pop("key_slots")
        row["key_sha256"] = [f"{i:064x}"]
    merged = assembler.merge(wg, old, review)
    assert merged["callers"]["hk"] == dict(
        old["callers"]["hk"], legacy_binding_cache=True
    )
    assert (
        "hk" not in wg["callers"]
        and "max_concurrency" not in merged["callers"]["source-2"]
    )
    old["callers"]["hk"]["max_concurrency"] += 1
    with pytest.raises(ValueError, match="quota drift"):
        assembler.merge(wg, old, review)
