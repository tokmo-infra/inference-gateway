# Only inert candidate inputs. Never calls systemctl start/stop or nft apply.
import os
import sys
import json
import subprocess as sp
import hashlib
import pathlib as pl
import pwd
import grp
import re
import stat

if not __debug__:
    raise SystemExit("safety checks require assertions enabled")
P = pl.Path
if len(sys.argv) != 3:
    raise SystemExit("usage: stage.py 61|62 /root/reviewed-input-directory")
here = P(__file__).resolve().parent
review = P(sys.argv[2])
assert review.is_absolute() and review.resolve() == review
names = (
    "settings.review.env",
    "topology.review.json",
    "destinations.review.json",
    "wg.json",
    "rules.review.json",
    "tls-policy.shape.json",
)
for p in (review, *review.parents, *(review / name for name in names)):
    assert (
        p.lstat().st_uid == 0 and not p.lstat().st_mode & 0o022 and not p.is_symlink()
    )
payload = {name: (review / name).read_text() for name in names}
for name in (
    "assemble_registry.py",
    "publish_registry.py",
    "admission.py",
    "ready.py",
):
    payload[name] = (here / name).read_text()
payload["rust-tls-capacity.env"] = (here / "rust-tls-capacity.env.example").read_text()
n = sys.argv[1]
assert n in ("61", "62")
os.umask(0o077)
d = P("/opt/shim-ingress/candidates/unified-4479781-cap12k")
rel = P("/opt/shim-ingress/releases/447978176d91bcdb7cc7071ece79238a0c756b65")
elf = rel / "bin/tokmo-gateway"
ac = pwd.getpwnam("shim")
u, g = ac.pw_uid, ac.pw_gid
assert (
    hashlib.sha256(elf.read_bytes()).hexdigest()
    == "22364fa732498d259de29cb1b15bece5e461ece4ae02e20a95db1c5369f32ebb"
)


def put(p, data, mode=0o640):
    if type(data) is str:
        data = data.encode()
    if p.exists():
        assert (
            p.is_file()
            and not p.is_symlink()
            and p.read_bytes() == data
            and p.stat().st_uid == 0
        )
        return
    with open(p, "xb") as f:
        f.write(data)
        os.fchown(f.fileno(), 0, g)
        os.fchmod(f.fileno(), mode)
        os.fsync(f.fileno())


def directory(p, uid=0, gid=g, mode=0o750):
    if not p.exists():
        p.mkdir()
        os.chown(p, uid, gid)
        p.chmod(mode)
    m = p.lstat()
    assert stat.S_ISDIR(m.st_mode) and (
        m.st_uid,
        m.st_gid,
        stat.S_IMODE(m.st_mode),
    ) == (uid, gid, mode)


def raw(*a):
    return sp.check_output(a, text=True).strip()


def obj(v):
    return json.dumps(v, sort_keys=True, indent=2) + "\n"


directory(d)
private = d / "keys"
directory(private)
for k in ("binding.key", "history.key"):
    p = private / k
    if not p.exists():
        put(p, os.urandom(32))
    assert (
        p.stat().st_uid == 0
        and p.stat().st_gid == g
        and stat.S_IMODE(p.stat().st_mode) == 0o640
        and p.stat().st_size == 32
    )
for name in (
    "assemble_registry.py",
    "publish_registry.py",
    "tls-policy.shape.json",
    "destinations.review.json",
    "admission.py",
    "ready.py",
):
    put(d / name, payload[name])
top = json.loads(payload["topology.review.json"])
top.update(http_port=28180, tls_port=28543, management_port=28181)
put(d / "topology.json", obj(top))
wg = json.loads(payload["wg.json"])
for row in wg["callers"].values():
    row.update(legacy_binding_cache=True, max_body_bytes=268435456)
put(d / "wg.json", obj(wg))
rules = json.loads(payload["rules.review.json"])
pid = raw("systemctl", "show", "llm-shim-ds41-run003", "-p", "MainPID", "--value")
assert int(pid) > 1
ev = dict(
    t.split("=", 1)
    for t in P("/proc", pid, "environ").read_bytes().decode().split("\0")
    if "=" in t
)
live = json.loads(P(ev["SHIM_RULES_PATH"]).read_text())
assert (
    len(live["model_routes"]) == 4
    and all(rules["model_routes"][m] == v for m, v in live["model_routes"].items())
    and all(
        all(rules["backend_bindings"][m].get(k) == v for k, v in b.items())
        for m, b in live["backend_bindings"].items()
    )
)
put(d / "rules.json", obj(rules))
legacy = ev["SHIM_BINDING_TENANT"]
assert (
    re.fullmatch("[A-Za-z0-9_.:-]+", legacy)
    and ev["SHIM_BINDING_KEY_FILE"] == "/opt/shim-ds41-run003/private/binding.key"
)
log = P("/var/log/shim-unified-4479781")
state = P("/var/lib/shim-unified-4479781")
directory(log, mode=0o751)
directory(state, u, g, 0o700)
for k in ("raw", "reasons"):
    directory(log / k, u, g, 0o700)
lg = grp.getgrnam("tokmo-ledger").gr_gid
directory(log / "ledger", u, lg, 0o2750)
env = dict(
    j.split("=", 1)
    for j in (
        payload["settings.review.env"] + "\n" + payload["rust-tls-capacity.env"]
    ).splitlines()
    if j and not j.startswith("#")
)
env.update(
    SHIM_PRIMARY_STANDBY_NODE="A1/61" if n == "61" else "A2/62",
    SHIM_PRIMARY_STANDBY_MODE="maintenance-owner" if n == "61" else "primary",
    SHIM_PRIMARY_STANDBY_CONFIG=str(d / "topology.json"),
    SHIM_RULES_PATH=str(d / "rules.json"),
    SHIM_PRIMARY_STANDBY_REVIEWED_DESTINATIONS_PATH=str(d / "destinations.review.json"),
    SHIM_INGRESS_CALLERS_PATH=str(d / "callers.json"),
    SHIM_BINDING_TENANT="unified-4479781",
    SHIM_BINDING_KEY_FILE=str(private / "binding.key"),
    SHIM_LEGACY_CACHE_BINDING_TENANT=legacy,
    SHIM_HISTORY_CLUSTER_KEY_FILE=str(private / "history.key"),
    SHIM_HISTORY_DIR=str(state / "history"),
    SHIM_HISTORY_NODE="wgnew447",
    SHIM_LEGACY_MONITOR_BIND="192.168.17." + n + ":28544",
    SHIM_FAILURE_LOG_DIR=str(log / "raw"),
    SHIM_FAILURE_REASON_DIR=str(log / "reasons"),
    SHIM_LEDGER_DIR=str(log / "ledger"),
    SHIM_FAILURE_LOG_NODE="prod-" + n,
    SHIM_LEDGER_NODE="prod-" + n,
)
sys.path.insert(0, str(d))
import publish_registry as pub

put(
    d / "preflight.json",
    obj({k: v for k, v in env.items() if k in pub.REQUIRED | pub.OPTIONAL}),
)
args = [
    sys.executable,
    "-EsB",
    str(d / "publish_registry.py"),
    "--tls",
    "/etc/tokmo/shim-callers.json",
    "--wg",
    str(d / "wg.json"),
    "--wg-sha256",
    hashlib.sha256((d / "wg.json").read_bytes()).hexdigest(),
    "--env-json",
    str(d / "preflight.json"),
    "--binary",
    str(elf),
    "--output",
    str(d / "callers.json"),
    "--service-user",
    "shim",
    "--service-group",
    "shim",
]
sp.run(args, check=True)
assert all(re.fullmatch("[A-Za-z0-9_,.:/=-]+", v) for v in env.values())
put(d / "gateway.env", "".join(k + "=" + v + "\n" for k, v in sorted(env.items())))
# No installation, daemon-reload or automatic activation; standby must receive latest history before handover.
unit = (
    """[Unit]
Description=Unified Rust HTTP and TLS ingress (manual owner activation)
After=network-online.target
[Service]
Type=simple
User=shim
Group=shim
UMask=0027
EnvironmentFile=ENVFILE
ExecStartPre=+/usr/bin/python3 -IB CANDIDATE/admission.py NODE
ExecStartPost=/usr/bin/python3 -IB CANDIDATE/ready.py
ExecStart=BINARY --primary-standby
Restart=no
TimeoutStopSec=infinity
KillSignal=SIGTERM
NoNewPrivileges=true
PrivateTmp=true
ProtectHome=true
ProtectSystem=strict
ReadWritePaths=STATE LOG/raw LOG/reasons LOG/ledger
AllowedCPUs=96-127
CPUQuota=3200%
MemoryHigh=14G
MemoryMax=16G
TasksMax=4096
LimitNOFILE=131072
LimitCORE=0
""".replace("CANDIDATE", str(d))
    .replace("NODE", n)
    .replace("ENVFILE", str(d / "gateway.env"))
    .replace("BINARY", str(elf))
    .replace("STATE", str(state))
    .replace("LOG", str(log))
)
put(d / "shim-unified-owner.service", unit)
sp.run(["systemd-analyze", "verify", str(d / "shim-unified-owner.service")], check=True)
if n == "61":
    sp.run(
        [str(elf), "--standby-ready"],
        env=env,
        user=u,
        group=g,
        extra_groups=[],
        check=True,
    )
print(
    "actual registry, TLS, routes, candidate env and inactive unit prepared; no production listeners changed"
)
