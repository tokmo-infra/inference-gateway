"""Exercise the staged selector protocol with fixture-only nft and host evidence."""

import fcntl
import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace

import pytest

spec = importlib.util.spec_from_file_location(
    "ingress_rollout", Path(__file__).resolve().parents[1] / "deploy/ingress/rollout.py"
)
rollout = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = rollout
spec.loader.exec_module(rollout)


def rule(interface, ip, port):
    return {
        "rule": {"family": "ip", "table": "shim_select", "chain": "new_tcp", "handle": 4,
                 "expr": [
                     {"match": {"op": "==", "left": {"meta": {"key": "iifname"}}, "right": interface}},
                     {"match": {"op": "==", "left": {"payload": {"protocol": "ip", "field": "daddr"}}, "right": ip}},
                     {"match": {"op": "in", "left": {"ct": {"key": "state"}}, "right": "new"}},
                     {"match": {"op": "==", "left": {"payload": {"protocol": "tcp", "field": "dport"}}, "right": port}},
                     {"dnat": {"port": {"map": {"key": {"payload": {"protocol": "tcp", "field": "dport"}},
                                               "data": "@backend_ports"}}}},
                 ]},
    }


CUT_BATCH = b"flush map ip shim_select backend_ports\nadd element ip shim_select backend_ports { 80 : 38080, 443 : 38443 }\n"
ROLLBACK_BATCH = b"flush map ip shim_select backend_ports\nadd element ip shim_select backend_ports { 80 : 28080, 443 : 28443 }\n"


class StagedHost:
    def __init__(self, state):
        self.state = state
        self.rows = {"nftables": [
            {"metainfo": {"version": "1.1.7", "json_schema_version": 1}},
            {"table": {"family": "ip", "name": "shim_select", "handle": 1}},
            {"map": {"family": "ip", "name": "backend_ports", "table": "shim_select", "handle": 2,
                     "type": "inet_service", "map": "inet_service", "elem": [[443, 28443], [80, 28080]]}},
            {"chain": {"family": "ip", "table": "shim_select", "name": "new_tcp", "handle": 3,
                       "type": "nat", "hook": "prerouting", "prio": -100, "policy": "accept"}},
            rule("wan0", "192.0.2.10", 443),
            rule("wg0", "198.51.100.8", 80),
        ]}
        self.pid = {"shim-primary.service": 102, "shim-candidate.service": 303}
        self.unready = set()
        self.local_vip = True
        self.failure = None
        self.on_check = lambda: None
        self.on_apply = lambda: None
        self.events = []
        self.evidence = dict(tcp_sockets={"value": 0}, conntrack_entries={"value": 0},
                             metrics={"value": {"shim_inflight": 0, "shim_ledger_pending_records": 0}})

    @property
    def nft_map(self):
        return self.rows["nftables"][2]["map"]

    def machine(self):
        return "1" * 64

    def live(self, manifest):
        return json.dumps(self.rows).encode()

    def vip(self, manifest):
        return self.local_vip

    def identity(self, slot, executable_id):
        return self.pid[slot.unit], f"invocation-{self.pid[slot.unit]}"

    def ready(self, manifest, slot, identity):
        rollout.require(slot.unit not in self.unready, "fake readiness failed")
        return True

    def drain(self, manifest, slot, identity):
        return self.evidence

    def batch(self, data, *, check):
        assert data in (CUT_BATCH, ROLLBACK_BATCH)
        self.events.append((check, data))
        if check:
            self.on_check()
            if self.failure == "check":
                raise rollout.Refused("nft check failed")
            return
        assert (self.state / rollout.MARKER).is_file()
        self.on_apply()
        if self.failure == "before-commit":
            raise rollout.Refused("nft failed")
        self.nft_map["elem"] = ([[80, 38080], [443, 38443]] if data == CUT_BATCH
                                else [[80, 28080], [443, 28443]])
        if self.failure == "after-commit":
            raise rollout.Refused("nft client lost acknowledgement")


@pytest.fixture
def trusted_tmp():
    # The production policy rejects even sticky, world-writable ancestors such as /tmp.
    with tempfile.TemporaryDirectory(dir=Path.home().resolve(), prefix="ingress-rollout-fixture-") as name:
        yield Path(name)


@pytest.fixture
def staged(trusted_tmp, monkeypatch):
    def reject(*args, **kwargs):
        pytest.fail("test attempted to use a real subprocess")

    monkeypatch.setattr(rollout.subprocess, "run", reject)
    state = trusted_tmp / "state-parent" / "state"
    state.mkdir(mode=0o700, parents=True)
    (state / rollout.LOCK).touch(mode=0o600)
    slots = {}
    for name, base in (("primary", 28000), ("candidate", 38000)):
        root = trusted_tmp / name / "pins"
        root.mkdir(parents=True)
        unit = root / f"shim-{name}.service"
        exe = root / f"gateway-{name}"
        drop_ins = [root / "10-base.conf", root / "20-override.conf"]
        files = {}
        for p in (unit, exe, *drop_ins):
            p.write_text(p.name)
            files[str(p)] = rollout.digest(p.read_bytes())
        slots[name] = dict(unit=unit.name, executable=str(exe), fragment_path=str(unit),
                           drop_in_paths=list(map(str, drop_ins)), files=files, health_port=base + 80,
                           metrics_port=base + 81, ports={"80": base + 80, "443": base + 443})
    manifest = trusted_tmp / "manifest" / "config" / "review.json"
    manifest.parent.mkdir(parents=True)
    manifest.write_text(json.dumps({
        "version": 1, "state_dir": str(state), "machine_id_sha256": "1" * 64,
        "vip": {"interface": "wan0", "address": "192.0.2.10"},
        "selector": {"table": "shim_select", "chain": "new_tcp", "map": "backend_ports", "endpoints": [
            {"interface": "wan0", "address": "192.0.2.10", "port": 443},
            {"interface": "wg0", "address": "198.51.100.8", "port": 80},
        ]}, "slots": slots,
    }))
    host = StagedHost(state)
    manager = rollout.Rollout(manifest, host, os.geteuid())
    (state / rollout.INTENT).write_bytes(manager.m.intent("primary"))
    return manager, host


def switch(manager, action="cut", *, apply=False):
    with manager.locked(write=apply):
        return manager.switch(action, apply=apply)


def tree(state):
    return {p.name: (p.stat().st_ino, p.read_bytes()) for p in state.iterdir()}


def status(manager):
    with manager.locked(write=False):
        return manager.status()


def test_checks_leave_state_and_cut_then_rollback(staged):
    m, host = staged
    before = tree(m.state)
    with m.locked(write=False):
        assert m.status()["consistent"]
        assert m.boot_check()["persistent"] == "primary"
    assert switch(m, "preflight")["nft_batch"].encode() == CUT_BATCH
    assert switch(m)["applied"] is False
    assert tree(m.state) == before
    assert host.events == [(True, CUT_BATCH), (True, CUT_BATCH)]

    assert switch(m, apply=True)["to"] == "candidate"
    with m.locked(write=False):
        assert m.live() == m.persistent() == "candidate"
    assert host.events[-2:] == [(True, CUT_BATCH), (False, CUT_BATCH)]
    assert not (m.state / rollout.MARKER).exists()

    host.unready.add("shim-candidate.service")
    del host.pid["shim-candidate.service"]  # rollback must not require the outgoing generation
    assert switch(m, "rollback")["applied"] is False
    assert switch(m, "rollback", apply=True)["to"] == "primary"
    with m.locked(write=False):
        assert m.live() == m.persistent() == "primary"
    assert host.events[-3:] == [(True, ROLLBACK_BATCH), (True, ROLLBACK_BATCH), (False, ROLLBACK_BATCH)]
    assert (m.state / rollout.LOCK).stat().st_ino == before[rollout.LOCK][0]


@pytest.mark.parametrize("which", ["manifest", "state", "pins"])
def test_rejects_writable_ancestor(staged, which):
    m, host = staged
    ancestor = {"manifest": m.path.parent.parent, "state": m.state.parent,
                "pins": m.m.slots["candidate"].executable.parent.parent}[which]
    ancestor.chmod(0o770)
    with pytest.raises(rollout.Refused, match="unsafe directory"):
        switch(m, apply=True)
    assert host.events == []


def test_rejects_symlinked_manifest_ancestor(staged):
    m, host = staged
    ancestor = m.path.parent
    original = ancestor.rename(ancestor.with_name("original"))
    ancestor.symlink_to(original, target_is_directory=True)
    with pytest.raises(OSError):
        rollout.Rollout(m.path, host, os.geteuid())


def test_replaced_state_directory_cannot_redirect_reads_or_apply(staged):
    m, host = staged
    old_state = m.state.with_name("original-state")

    def replace_state():
        m.state.rename(old_state)
        m.state.mkdir(mode=0o700)
        (m.state / rollout.INTENT).write_bytes(m.m.intent("primary"))
        assert m.marker()["to"] == "candidate"

    host.on_apply = replace_state
    with pytest.raises(rollout.Refused, match="state directory changed"):
        switch(m, apply=True)
    assert (old_state / rollout.MARKER).is_file()
    assert (old_state / rollout.INTENT).read_bytes() == m.m.intent("primary")
    assert tree(m.state).keys() == {rollout.INTENT}


@pytest.mark.parametrize("drift", ["rule", "map", "extra", "mixed", "different-slot", "file", "manifest"])
def test_drift_refuses_before_nft_check(staged, drift):
    m, host = staged
    if drift == "rule":
        host.rows["nftables"][4]["rule"]["expr"].pop(2)
    elif drift == "map":
        host.nft_map["flags"] = ["timeout"]
    elif drift == "extra":
        host.rows["nftables"].append({"set": {"name": "unreviewed"}})
    elif drift == "mixed":
        host.nft_map["elem"][0][1] = 38443
    elif drift == "different-slot":
        (m.state / rollout.INTENT).write_bytes(m.m.intent("candidate"))
    elif drift == "file":
        m.m.slots["candidate"].executable.write_bytes(b"unexpected")
    else:
        m.path.write_bytes(m.path.read_bytes() + b"\n")
        m = rollout.Rollout(m.path, host, os.geteuid())  # boot intent still pins the original manifest
    before = tree(m.state)
    with pytest.raises(rollout.Refused, match="drift|disagree|reviewed slot"):
        switch(m, apply=True)
    assert host.events == []
    assert tree(m.state) == before


@pytest.mark.parametrize("change", ["vip", "restart", "readiness", "nft-check"])
def test_final_gate_refuses_late_change(staged, change):
    m, host = staged
    if change == "vip":
        host.on_check = lambda: setattr(host, "local_vip", False)
    elif change == "restart":
        host.on_check = lambda: host.pid.update({"shim-candidate.service": 505})
    elif change == "readiness":
        host.on_check = lambda: host.unready.add("shim-candidate.service")
    else:
        host.failure = "check"
    before = tree(m.state)
    with pytest.raises(rollout.Refused):
        switch(m, apply=True)
    assert host.events == [(True, CUT_BATCH)]
    assert tree(m.state) == before


@pytest.mark.parametrize("failure,expected_live", [("before-commit", "primary"), ("after-commit", "candidate")])
def test_ambiguous_nft_failure_leaves_durable_fence(staged, failure, expected_live):
    m, host = staged
    host.failure = failure
    with pytest.raises(rollout.Refused):
        switch(m, apply=True)
    reopened = rollout.Rollout(m.path, host, os.geteuid())
    with reopened.locked(write=False):
        status = reopened.status()
        assert status["live"] == {"value": expected_live}
        assert status["persistent"] == {"value": "primary"}
        assert status["consistent"] is False
        assert status["interruption"]["value"]["to"] == "candidate"
        with pytest.raises(rollout.Refused, match="interrupted"):
            reopened.boot_check()
    with pytest.raises(rollout.Refused, match="interrupted"):
        switch(reopened, "rollback", apply=True)
    assert host.events == [(True, CUT_BATCH), (False, CUT_BATCH)]


def test_persistent_write_failure_leaves_marker(staged, monkeypatch):
    m, host = staged
    write = rollout.atomic_write

    def fail_intent(directory, name, data):
        if name == rollout.INTENT:
            raise OSError("persistence failure")
        write(directory, name, data)

    monkeypatch.setattr(rollout, "atomic_write", fail_intent)
    with pytest.raises(OSError, match="persistence failure"):
        switch(m, apply=True)
    with m.locked(write=False):
        assert m.live() == "candidate" and m.persistent() == "primary"
        assert m.marker()["to"] == "candidate"
    assert host.events == [(True, CUT_BATCH), (False, CUT_BATCH)]


def test_vip_loss_during_apply_preserves_old_boot_intent(staged):
    m, host = staged
    host.on_apply = lambda: setattr(host, "local_vip", False)
    with pytest.raises(rollout.Refused, match="VIP"):
        switch(m, apply=True)
    with m.locked(write=False):
        assert m.live() == "candidate" and m.persistent() == "primary"
        assert m.marker()["to"] == "candidate"


def test_lock_serializes_checks_and_switches(staged):
    m, host = staged
    with (m.state / rollout.LOCK).open("rb") as external:
        fcntl.flock(external, fcntl.LOCK_SH | fcntl.LOCK_NB)
        with pytest.raises(rollout.Refused, match="lock is busy"):
            switch(m, apply=True)
        assert switch(m)["applied"] is False
        fcntl.flock(external, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with pytest.raises(rollout.Refused, match="lock is busy"):
            switch(m)
    assert host.events == [(True, CUT_BATCH)]


def test_status_reports_only_supported_drain_evidence(staged):
    m, host = staged
    assert status(m)["slots"]["primary"]["drain"] == "unknown"
    assert status(m)["slots"]["candidate"]["drain"] == "zero-observed"
    host.evidence["conntrack_entries"] = {"error": "unavailable"}
    assert status(m)["slots"]["candidate"]["drain"] == "unknown"
    host.evidence["metrics"]["value"]["shim_inflight"] = 1
    assert status(m)["slots"]["candidate"]["drain"] == "busy"
    assert host.events == []


@pytest.mark.parametrize("change", ["none", "absent", "omitted", "reordered", "extra", "fragment"])
def test_systemd_requires_exact_reviewed_paths(staged, monkeypatch, change):
    m, _ = staged
    linux = rollout.Linux()
    slot = m.m.slots["candidate"]
    fragment, drop_ins = slot.fragment_path, slot.drop_in_paths
    if change == "omitted":
        drop_ins = drop_ins[:1]
    elif change == "reordered":
        drop_ins = drop_ins[::-1]
    elif change == "extra":
        drop_ins = (*drop_ins, slot.executable)  # separately hashed, but not a reviewed drop-in
    elif change == "fragment":
        fragment = slot.drop_in_paths[0]
    invocation = "1" * 32
    stdout = (f"ActiveState=active\nMainPID=303\nInvocationID={invocation}\nNeedDaemonReload=no\n"
              f"FragmentPath={fragment}\n")
    if change != "absent":
        stdout += f"DropInPaths={' '.join(map(str, drop_ins))}\n"
    monkeypatch.setattr(linux, "run", lambda *args: SimpleNamespace(stdout=stdout.encode()))
    original_stat = Path.stat
    exe_stat = slot.executable.stat()

    def fake_stat(p, *args, **kwargs):
        return exe_stat if p == Path("/proc/303/exe") else original_stat(p, *args, **kwargs)

    monkeypatch.setattr(Path, "stat", fake_stat)
    if change == "none":
        assert linux.identity(slot, (exe_stat.st_dev, exe_stat.st_ino)) == (303, invocation)
    else:
        with pytest.raises(rollout.Refused, match="incomplete unit identity|path drift"):
            linux.identity(slot, (exe_stat.st_dev, exe_stat.st_ino))


@pytest.mark.parametrize("fault", [None, "stderr", "missing-ifname", "missing-local"])
def test_vip_requires_complete_inventory(staged, monkeypatch, fault):
    m, _ = staged
    linux = rollout.Linux()
    row = {"ifname": "wan0", "flags": ["UP"], "addr_info": [{"family": "inet", "local": "192.0.2.10"}]}
    other = {"ifname": "wg0", "flags": ["UP"], "addr_info": [{"family": "inet", "local": "198.51.100.8"}]}
    if fault == "missing-ifname":
        del other["ifname"]
    if fault == "missing-local":
        del other["addr_info"][0]["local"]
    monkeypatch.setattr(linux, "run", lambda *args: SimpleNamespace(
        stdout=json.dumps([row, other]).encode(), stderr=b"Dump was interrupted\n" if fault == "stderr" else b""
    ))
    if fault:
        with pytest.raises(rollout.Refused):
            linux.vip(m.m)
    else:
        assert linux.vip(m.m) is True


@pytest.mark.parametrize("reply_ip", [None, "192.0.2.10", "127.0.0.1"])
def test_conntrack_requires_complete_dump_for_exact_reply_tuple(monkeypatch, reply_ip):
    linux = rollout.Linux()
    endpoint = {("192.0.2.10", 28443)}

    def fake_run(*args, **kwargs):
        assert args[-4:] == ("--reply-src", "192.0.2.10", "--reply-port-src", "28443")
        if reply_ip is None:
            return SimpleNamespace(stdout=b"", stderr=b"")
        return SimpleNamespace(
            stdout=(f"tcp 6 300 ESTABLISHED src=192.0.2.50 dst=192.0.2.10 sport=52000 dport=443 "
                    f"src={reply_ip} dst=192.0.2.50 sport=28443 dport=52000 mark=0 use=1\n").encode(),
            stderr=b"conntrack v1.4.8 (conntrack-tools): 1 flow entries have been shown.\n",
        )

    monkeypatch.setattr(linux, "run", fake_run)
    if reply_ip == "192.0.2.10":
        assert linux.conntrack(endpoint) == 1
    else:
        with pytest.raises(rollout.Refused, match="incomplete|unexpected conntrack tuple"):
            linux.conntrack(endpoint)


def test_readiness_rejects_a_listener_from_another_pid(staged, monkeypatch):
    m, _ = staged
    linux = rollout.Linux()
    monkeypatch.setattr(linux, "run", lambda *args: SimpleNamespace(
        stdout=b'LISTEN 0 16 192.0.2.10:28443 0.0.0.0:* users:(("gateway",pid=999,fd=5))\n', stderr=b""
    ))
    with pytest.raises(rollout.Refused, match="unowned slot listener"):
        linux.ready(m.m, m.m.slots["primary"], (102, "invocation"))


@pytest.mark.parametrize("snapshot,expected", [
    ("loopback", 0), ("business", 1), ("missing", None), ("empty", None),
    ("stderr", None), ("incomplete", None), ("malformed", None),
])
def test_drain_requires_complete_ss_and_counts_only_business_tuples(staged, monkeypatch, snapshot, expected):
    m, _ = staged
    linux = rollout.Linux()
    slot = m.m.slots["primary"]
    listeners = ["192.0.2.10:28443", "198.51.100.8:28080", "127.0.0.1:28080", "127.0.0.1:28081"]
    if snapshot == "missing":
        listeners.pop(0)
    raw = "".join(f'LISTEN 0 16 {p} 0.0.0.0:* users:(("gateway",pid=102,fd=5))\n' for p in listeners)
    raw += "ESTAB 0 0 127.0.0.1:28080 127.0.0.1:54000\n"  # health shares the HTTP port
    raw += "TIME-WAIT 0 0 192.0.2.10:28080 192.0.2.42:51000\n"  # both values reviewed separately
    if snapshot == "business":
        raw += "TIME-WAIT 0 0 198.51.100.8:28080 192.0.2.42:52000\n"
    if snapshot == "malformed":
        raw += "ESTAB 0 0 - 192.0.2.42:52000\n"
    if snapshot == "incomplete":
        raw = raw.rstrip("\n")
    if snapshot == "empty":
        raw = ""

    def fake_run(*args, **kwargs):
        if args[0] == "ss":
            assert args[1] == "-4Hanpt"
            return SimpleNamespace(stdout=raw.encode(), stderr=b"Dump was interrupted\n" if snapshot == "stderr" else b"")
        assert args[0] == "conntrack"
        return SimpleNamespace(stdout=b"", stderr=b"conntrack v1.4.8: 0 flow entries have been shown.\n")

    monkeypatch.setattr(linux, "run", fake_run)
    monkeypatch.setattr(linux, "http", lambda *args: b"shim_inflight 0\nshim_ledger_pending_records 0\n")
    evidence = linux.drain(m.m, slot, (102, "invocation"))
    assert evidence["conntrack_entries"] == {"value": 0}
    if expected is None:
        assert "error" in evidence["tcp_sockets"] and "error" in evidence["metrics"]
    else:
        assert evidence["tcp_sockets"] == {"value": expected}
        assert evidence["metrics"]["value"] == {"shim_inflight": 0, "shim_ledger_pending_records": 0}
