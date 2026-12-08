# Fails closed before launching a production writer. Metadata and private health only.
import os
import sys
import subprocess as sp
import stat
import http.client
import pathlib as pl

if not __debug__:
    raise SystemExit("safety checks require assertions enabled")
P = pl.Path
n = sys.argv[1]
assert n in ("61", "62") and os.geteuid() == 0 and not sys.flags.optimize
if n == "62":
    for unit in ("shim-dd3a320-a2-wg-pilot", "shim-wg-ingress-a2"):
        assert (
            sp.check_output(
                ["systemctl", "show", unit, "-p", "ActiveState", "--value"], text=True
            ).strip()
            == "inactive"
        ), "old Rust writer must first be drained and stopped"
# A bare A1 cannot become a writer using independently seeded keys. A data handover must explicitly prepare it.
if n == "61":
    p = P("/opt/shim-ingress/candidates/unified-4479781-cap12k/handoff-approved")
    assert (
        p.is_file()
        and not p.is_symlink()
        and p.stat().st_uid == 0
        and stat.S_IMODE(p.stat().st_mode) == 0o600
    ), "require drained A2 history, current keys and verified handover receipt"
base = P("/var/log/shim-unified-4479781")
dev = P("/").stat().st_dev
for p in (base / "raw", base / "reasons", base / "ledger"):
    assert p.lstat().st_dev == dev and p.is_dir() and not p.is_symlink()
G = 1 << 30
M = 1 << 20
# Retired diagnostic folders count against the same per-node allowance; never read raw bodies.
used = 0
for p in [P("/var/log/shim-wg-ingress-a2") / k for k in ("raw", "reasons")] + [
    P("/var/log/shim-cvm3-ab1b065-" + k) for k in ("raw", "reasons")
]:
    if not p.exists():
        continue
    for f in [p, *p.rglob("*")]:
        s = f.lstat()
        assert s.st_dev == dev and (stat.S_ISREG(s.st_mode) or stat.S_ISDIR(s.st_mode))
        used += max(s.st_size, s.st_blocks * 512)
c = http.client.HTTPConnection("192.168.17." + n, 18080, timeout=2)
c.request("GET", "/metrics")
r = c.getresponse()
assert r.status == 200
ms = dict(
    x.split() for x in r.read(2 << 20).decode().splitlines() if len(x.split()) == 2
)
c.close()
assert (
    ms["shim_failure_reason_max_bytes"] == str(G)
    and ms.get("shim_failure_log_max_bytes", "0") == "0"
    and ms["shim_failure_reason_writer_available"] == "1"
)
assert (
    704 * M * 8 + G + G + used + 64 * M <= 8 * G
    and os.statvfs(base).f_bavail * os.statvfs(base).f_frsize > 8 * G
)
print("writer fence and root filesystem budget ready")
