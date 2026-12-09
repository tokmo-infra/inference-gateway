#!/usr/bin/env python3
"""Switch one reviewed local IPv4 TCP ingress selector between two staged slots."""

import argparse
from contextlib import contextmanager
from dataclasses import dataclass
import fcntl
import hashlib
import http.client
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import stat
import subprocess
import sys
import time


class Refused(RuntimeError):
    """The available evidence does not authorize the operation."""


def require(ok, message):
    if not ok:
        raise Refused(message)


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def json_read(raw):
    def unique(pairs):
        obj = dict(pairs)
        require(len(obj) == len(pairs), "duplicate JSON key")
        return obj

    try:
        return json.loads(raw, object_pairs_hook=unique)
    except (UnicodeError, ValueError):
        raise Refused("invalid JSON") from None


def fields(obj, *keys):
    require(isinstance(obj, dict) and obj.keys() == set(keys),
            "expected fields: " + ", ".join(keys))
    return obj


def matching(value, pattern, label):
    require(isinstance(value, str) and re.fullmatch(pattern, value), f"invalid {label}")
    return value


def port(value):
    require(type(value) is int and 0 < value < 65536, "invalid TCP port")
    return value


def ipv4(value):
    try:
        return ipaddress.IPv4Address(matching(value, r"[0-9.]+", "IPv4 address"))
    except ValueError:
        raise Refused("invalid IPv4 address") from None


def address(value):
    ip = ipv4(value)
    require(not (ip.is_unspecified or ip.is_multicast or ip.is_loopback or
                 ip.is_link_local or ip.is_reserved), "unusable ingress IPv4 address")
    return str(ip)


def iface(value):
    return matching(value, r"[A-Za-z0-9_.-]{1,15}", "interface name")


def path(value):
    p = Path(matching(value, r"/[A-Za-z0-9_./@+:-]+", "absolute path"))
    require(str(p) == value and p.anchor == "/" and ".." not in p.parts, "noncanonical path")
    return p


SHA = r"[0-9a-f]{64}"
NFT_NAME = r"[A-Za-z][A-Za-z0-9_]{0,47}"
SLOTS = ("primary", "candidate")
LOCK = "selector.lock"
INTENT = "selector.nft"
MARKER = "selector.incomplete.json"
TCP_STATES = frozenset("ESTAB SYN-SENT SYN-RECV FIN-WAIT-1 FIN-WAIT-2 TIME-WAIT UNCONN "
                       "CLOSE-WAIT LAST-ACK LISTEN CLOSING".split())
SS_OWNER = r'\("[^"\r\n]+",pid=([1-9][0-9]*),fd=[0-9]+\)'


def ss_endpoint(value):
    host, _, number = value.rpartition(":")
    ip = host if host == "*" else str(ipv4(host))
    return (ip, None if number == "*" else port(int(matching(number, r"[0-9]{1,5}", "ss port"))))


@contextmanager
def trusted_directory(directory, uid):
    require(directory.anchor == "/" and ".." not in directory.parts, "noncanonical directory path")
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    current = Path("/")
    fd = os.open(current, flags)

    def verify():
        s = os.fstat(fd)
        require(s.st_uid in (0, uid) and not s.st_mode & 0o022, f"unsafe directory: {current}")

    try:
        verify()
        for name in directory.parts[1:]:
            child = os.open(name, flags, dir_fd=fd)
            os.close(fd)
            fd = child
            current /= name
            verify()
        yield fd
    finally:
        os.close(fd)


def secure_open(p, uid, *, dir_fd=None):
    if dir_fd is None:
        with trusted_directory(p.parent, uid) as parent:
            return secure_open(p.name, uid, dir_fd=parent)
    fd = os.open(p, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=dir_fd)
    f = os.fdopen(fd, "rb")
    try:
        s = os.fstat(fd)
        require(stat.S_ISREG(s.st_mode) and s.st_uid == uid and s.st_nlink == 1
                and not s.st_mode & 0o022, f"unsafe file: {p}")
    except BaseException:
        f.close()
        raise
    return f


def read_file(p, uid, *, dir_fd=None):
    with secure_open(p, uid, dir_fd=dir_fd) as f:
        raw = f.read(1024 * 1024 + 1)
    require(len(raw) <= 1024 * 1024, f"file too large: {p}")
    return raw


def pin_file(p, sha, uid):
    with secure_open(p, uid) as f:
        h = hashlib.sha256()
        for block in iter(lambda: f.read(1024 * 1024), b""):
            h.update(block)
        require(h.hexdigest() == sha, f"slot file digest drift: {p}")
        s = os.fstat(f.fileno())
    return (s.st_dev, s.st_ino)


def atomic_write(directory, name, raw):
    tmp = f".{name}.{secrets.token_hex(8)}"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=directory)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(raw)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, name, src_dir_fd=directory, dst_dir_fd=directory)
        os.fsync(directory)
    finally:
        try:
            os.unlink(tmp, dir_fd=directory)
        except FileNotFoundError:
            pass


@dataclass(frozen=True)
class Slot:
    unit: str
    executable: Path
    fragment_path: Path
    drop_in_paths: tuple
    files: dict
    health_port: int
    metrics_port: int
    ports: dict

    @classmethod
    def parse(cls, obj, front_ports):
        fields(obj, "unit", "executable", "fragment_path", "drop_in_paths", "files",
               "health_port", "metrics_port", "ports")
        unit = matching(obj["unit"], r"[A-Za-z0-9_][A-Za-z0-9_:@.-]*\.service", "unit")
        files = obj["files"]
        require(isinstance(files, dict) and 2 <= len(files) <= 64, "invalid slot file pins")
        files = {path(p): matching(sha, SHA, "file digest") for p, sha in files.items()}
        exe = path(obj["executable"])
        fragment = path(obj["fragment_path"])
        require(isinstance(obj["drop_in_paths"], list), "invalid ordered drop-in paths")
        drop_ins = tuple(path(p) for p in obj["drop_in_paths"])
        unit_paths = {exe, fragment, *drop_ins}
        require(len(unit_paths) == 2 + len(drop_ins) and unit_paths <= files.keys(),
                "executable, fragment and each drop-in must have distinct file pins")
        ports = obj["ports"]
        require(isinstance(ports, dict) and ports.keys() == {str(p) for p in front_ports},
                "slot port keys must equal the reviewed front ports")
        ports = {int(k): port(v) for k, v in ports.items()}
        health, metrics = port(obj["health_port"]), port(obj["metrics_port"])
        require(health in ports.values() and metrics not in ports.values()
                and len(set(ports.values())) == len(ports), "invalid slot listener ports")
        return cls(unit, exe, fragment, drop_ins, files, health, metrics, ports)


@dataclass(frozen=True)
class Manifest:
    sha: str
    machine_sha: str
    state_dir: Path
    vip: tuple
    table: str
    chain: str
    map_name: str
    endpoints: tuple
    slots: dict

    @classmethod
    def parse(cls, raw):
        obj = fields(json_read(raw), "version", "machine_id_sha256", "state_dir",
                     "vip", "selector", "slots")
        require(type(obj["version"]) is int and obj["version"] == 1, "unsupported manifest version")
        machine = matching(obj["machine_id_sha256"], SHA, "machine ID digest")
        state = path(obj["state_dir"])
        vip = fields(obj["vip"], "interface", "address")
        vip = (iface(vip["interface"]), address(vip["address"]))
        selector = fields(obj["selector"], "table", "chain", "map", "endpoints")
        table, chain, name = (matching(selector[k], NFT_NAME, f"nft {k}")
                              for k in ("table", "chain", "map"))
        endpoints = selector["endpoints"]
        require(isinstance(endpoints, list) and 1 <= len(endpoints) <= 32, "invalid endpoint list")
        points = []
        for e in endpoints:
            fields(e, "interface", "address", "port")
            points.append((iface(e["interface"]), address(e["address"]), port(e["port"])))
        require(len(set(points)) == len(points), "duplicate selector endpoint")
        require(any(e[:2] == vip for e in points), "VIP has no selector endpoint")
        front = {p for _, _, p in points}
        slots = {k: Slot.parse(v, front) for k, v in fields(obj["slots"], *SLOTS).items()}
        a, b = (slots[k] for k in SLOTS)
        require(a.unit != b.unit and a.executable != b.executable, "slots must have distinct identities")
        all_ports = list(front) + [p for s in slots.values() for p in (*s.ports.values(), s.metrics_port)]
        require(len(all_ports) == len(set(all_ports)), "front, slot and metrics ports must be disjoint")
        return cls(digest(raw), machine, state, vip, table, chain, name, tuple(points), slots)

    def element_command(self, slot):
        pairs = ", ".join(f"{k} : {v}" for k, v in sorted(self.slots[slot].ports.items()))
        return f"add element ip {self.table} {self.map_name} {{ {pairs} }}\n"

    def intent(self, slot):
        return (f"# manifest-sha256: {self.sha}\n# slot: {slot}\n" + self.element_command(slot)).encode()

    def business_endpoints(self, slot):
        return {(ip, slot.ports[p]) for _, ip, p in self.endpoints}

    def batch(self, slot):
        return (f"flush map ip {self.table} {self.map_name}\n" + self.element_command(slot)).encode()

    def rule(self, endpoint):
        def match(left, right, op="=="):
            return {"match": {"op": op, "left": left, "right": right}}

        interface, addr, p = endpoint
        dport = {"payload": {"protocol": "tcp", "field": "dport"}}
        return [match({"meta": {"key": "iifname"}}, interface),
                match({"payload": {"protocol": "ip", "field": "daddr"}}, addr),
                match({"ct": {"key": "state"}}, "new", "in"),
                match(dport, p),
                {"dnat": {"port": {"map": {"key": dport, "data": "@" + self.map_name}}}}]

    def live_slot(self, raw):
        rows = fields(json_read(raw), "nftables")["nftables"]
        require(isinstance(rows, list) and len(rows) == 4 + len(self.endpoints), "nft inventory count drift")
        inventory = {"metainfo": [], "table": [], "chain": [], "map": [], "rule": []}
        for row in rows:
            require(isinstance(row, dict) and len(row) == 1, "malformed nft inventory row")
            kind, value = next(iter(row.items()))
            require(kind in inventory and isinstance(value, dict), "unexpected nft inventory object")
            inventory[kind].append({k: v for k, v in value.items() if k != "handle"})
        meta = inventory["metainfo"]
        require(len(meta) == 1 and type(meta[0].get("json_schema_version")) is int
                and meta[0]["json_schema_version"] == 1, "unsupported nft JSON schema")
        require(inventory["table"] == [{"family": "ip", "name": self.table}], "nft table drift")
        ref = {"family": "ip", "table": self.table}
        require(inventory["chain"] == [dict(ref, name=self.chain, type="nat", hook="prerouting",
                                           prio=-100, policy="accept")], "nft chain drift")
        require(len(inventory["map"]) == 1, "expected one named nft map")
        selector = inventory["map"][0]
        elems = selector.pop("elem", None)
        require(selector == dict(ref, name=self.map_name, type="inet_service", map="inet_service"),
                "nft map schema drift")
        rules = inventory["rule"]
        require(rules == [dict(ref, chain=self.chain, expr=self.rule(e)) for e in self.endpoints],
                "nft selector rule drift")
        require(isinstance(elems, list), "nft map is empty or malformed")
        current = {}
        for pair in elems:
            require(isinstance(pair, list) and len(pair) == 2, "malformed nft map element")
            k, v = map(port, pair)
            require(k not in current, "duplicate nft map key")
            current[k] = v
        for slot in SLOTS:
            if self.slots[slot].ports == current:
                return slot
        raise Refused("nft map elements do not match either reviewed slot")


class Linux:
    """Fixed commands and direct loopback HTTP; no manifest-provided commands."""

    def run(self, *argv, data=None, timeout=8):
        try:
            p = subprocess.run(argv, input=data, stdin=subprocess.DEVNULL if data is None else None,
                               capture_output=True, timeout=timeout, check=False,
                               env={"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "LC_ALL": "C"})
        except (OSError, subprocess.TimeoutExpired):
            raise Refused(f"{argv[0]} unavailable or timed out") from None
        if p.returncode:
            raise Refused(f"{argv[0]} failed (exit {p.returncode})")
        return p

    def machine(self):
        return digest(Path("/etc/machine-id").read_bytes())

    def live(self, m):
        return self.run("nft", "--json", "list", "table", "ip", m.table).stdout

    def batch(self, data, *, check):
        mode = ("--check",) if check else ()
        self.run("nft", *mode, "-f", "-", data=data)

    def iproute(self, *argv):
        result = self.run(*argv)
        require(not result.stderr, f"incomplete {argv[0]} output: diagnostics on stderr")
        return result.stdout

    def vip(self, m):
        rows = json_read(self.iproute("ip", "-j", "-4", "address", "show"))
        require(isinstance(rows, list), "invalid ip address inventory")
        interfaces = set()
        matches = []
        for row in rows:
            require(isinstance(row, dict) and isinstance(row.get("flags"), list)
                    and all(isinstance(flag, str) and flag for flag in row["flags"])
                    and isinstance(row.get("addr_info"), list), "invalid ip interface inventory")
            name = row.get("ifname")
            require(isinstance(name, str) and name and name not in interfaces, "invalid ip interface name")
            interfaces.add(name)
            for addr in row["addr_info"]:
                require(isinstance(addr, dict) and addr.get("family") == "inet"
                        and all(type(addr.get(flag, False)) is bool for flag in ("tentative", "dadfailed")),
                        "invalid ip interface address")
                if str(ipv4(addr.get("local"))) == m.vip[1]:
                    usable = "UP" in row["flags"] and not (addr.get("tentative") or addr.get("dadfailed"))
                    matches.append((name, usable))
        return matches == [(m.vip[0], True)]

    def identity(self, slot, executable_id):
        props = ("ActiveState", "MainPID", "InvocationID", "NeedDaemonReload", "FragmentPath", "DropInPaths")
        lines = self.run("systemctl", "show", "--all", "--no-pager", *(f"-p{k}" for k in props),
                         "--", slot.unit).stdout.decode().splitlines()
        pairs = [line.split("=", 1) for line in lines if "=" in line]
        values = dict(pairs)
        require(len(lines) == len(pairs) == len(values) and values.keys() == set(props),
                f"incomplete unit identity: {slot.unit}")
        require(values["ActiveState"] == "active" and values["NeedDaemonReload"] == "no",
                f"inactive or pending daemon-reload: {slot.unit}")
        main = int(matching(values["MainPID"], r"[1-9][0-9]{0,9}", "MainPID"))
        invocation = matching(values["InvocationID"], r"[0-9a-f]{32}", "InvocationID")
        require(main > 1 and int(invocation, 16) != 0, f"missing unit identity: {slot.unit}")
        require(values["FragmentPath"] == str(slot.fragment_path)
                and values["DropInPaths"] == " ".join(map(str, slot.drop_in_paths)),
                f"systemd fragment/drop-in path drift: {slot.unit}")
        s = Path(f"/proc/{main}/exe").stat()
        require((s.st_dev, s.st_ino) == executable_id, f"running executable drift: {slot.unit}")
        return (main, invocation)

    def sockets(self, ports, *, listeners=False):
        filt = "( " + " or ".join(f"sport = :{p}" for p in sorted(ports)) + " )"
        raw = self.iproute("ss", "-4Hlnpt" if listeners else "-4Hanpt", filt)
        require(not raw or raw.endswith(b"\n"), "incomplete ss output: unterminated row")
        for line in raw.decode().splitlines():
            row = line.split(maxsplit=5)
            require(len(row) >= 5 and row[0] in TCP_STATES and (not listeners or row[0] == "LISTEN")
                    and all(re.fullmatch(r"[0-9]+", q) for q in row[1:3]), "invalid ss output")
            local = ss_endpoint(row[3])
            require(local[1] in ports, "unexpected ss source port")
            ss_endpoint(row[4])
            owners = set()
            if len(row) == 6:
                info = row[5].rstrip()
                require(re.fullmatch(rf"users:\({SS_OWNER}(?:,{SS_OWNER})*\)", info), "invalid ss owners")
                owners.update(re.findall(SS_OWNER, info))
            yield row[0], local, owners

    def slot_sockets(self, m, slot, pid, *, listeners=False):
        business = m.business_endpoints(slot)
        expected = business | {("127.0.0.1", slot.health_port), ("127.0.0.1", slot.metrics_port)}
        count = 0
        for state, local, owners in self.sockets({*slot.ports.values(), slot.metrics_port}, listeners=listeners):
            if state == "LISTEN":
                require(owners == {str(pid)} and local in expected,
                        f"unexpected or unowned slot listener: {slot.unit}")
                expected.remove(local)
            elif local in business:
                count += 1
        require(not expected, f"missing slot listeners: {slot.unit}")
        return count

    def http(self, p, endpoint, limit):
        c = http.client.HTTPConnection("127.0.0.1", p, timeout=2)
        try:
            c.request("GET", endpoint, headers={"Connection": "close"})
            r = c.getresponse()
            require(r.status == 200, f"loopback {endpoint} returned {r.status}")
            raw = r.read(limit + 1)
            require(len(raw) <= limit, f"loopback {endpoint} response too large")
            return raw
        except (OSError, http.client.HTTPException):
            raise Refused(f"loopback {endpoint} unavailable") from None
        finally:
            c.close()

    def ready(self, m, slot, identity):
        self.slot_sockets(m, slot, identity[0], listeners=True)
        data = json_read(self.http(slot.health_port, "/shim_health", 4096))
        require(isinstance(data, dict) and data.get("ok") is True, f"slot not ready: {slot.unit}")
        return True

    def conntrack(self, endpoints):
        deadline = time.monotonic() + 8
        total = 0
        for ip, p in sorted(endpoints):
            remaining = deadline - time.monotonic()
            require(remaining > 0, "conntrack observation timed out")
            result = self.run("conntrack", "-L", "-f", "ipv4", "-p", "tcp", "--reply-src", ip,
                              "--reply-port-src", str(p), timeout=remaining)
            summary = re.fullmatch(rb"conntrack v[^\n]+: ([0-9]+) flow entries have been shown\.?\n?",
                                   result.stderr)
            rows = result.stdout.splitlines()
            require(summary and int(summary[1]) == len(rows), "incomplete conntrack output")
            for row in rows:
                tuples = re.findall(rb"\bsrc=([0-9.]+) dst=[0-9.]+ sport=([0-9]+) dport=[0-9]+(?= |$)", row)
                require(len(tuples) == 2 and tuples[1] == (ip.encode(), str(p).encode()),
                        "unexpected conntrack tuple")
            total += len(rows)
        return total

    def drain(self, m, slot, identity):
        business = m.business_endpoints(slot)
        sockets = observe(lambda: self.slot_sockets(m, slot, identity[0]))

        def metrics():
            require("value" in sockets, "slot listeners not verified for drain metrics")
            names = ("shim_inflight", "shim_ledger_pending_records")
            values = {}
            for line in self.http(slot.metrics_port, "/metrics", 1024 * 1024).decode().splitlines():
                cols = line.split()
                if cols and cols[0] in names:
                    require(len(cols) == 2 and cols[0] not in values and re.fullmatch(r"[0-9]+", cols[1]),
                            "invalid drain metrics")
                    values[cols[0]] = int(cols[1])
            require(values.keys() == set(names), "missing drain metrics")
            return values

        return {"tcp_sockets": sockets, "conntrack_entries": observe(lambda: self.conntrack(business)),
                "metrics": observe(metrics)}


def observe(fn):
    try:
        return {"value": fn()}
    except (Refused, OSError, ValueError) as exc:
        return {"error": str(exc)}


class Rollout:
    def __init__(self, manifest_path, system, uid):
        self.path = manifest_path
        self.sys = system
        self.uid = uid
        self.m = Manifest.parse(read_file(manifest_path, uid))
        self.state = self.m.state_dir
        self._state_fd = None
        with self.state_directory() as fd:
            s = os.fstat(fd)
            self._state_id = s.st_dev, s.st_ino
        require(self.sys.machine() == self.m.machine_sha, "manifest is for another machine")

    @contextmanager
    def state_directory(self):
        with trusted_directory(self.state, self.uid) as fd:
            s = os.fstat(fd)
            require(s.st_uid == self.uid and stat.S_IMODE(s.st_mode) == 0o700, "unsafe state directory")
            yield fd

    @property
    def state_fd(self):
        require(self._state_fd is not None, "state directory is not locked")
        return self._state_fd

    def state_unchanged(self, fd):
        s = os.fstat(fd)
        require((s.st_dev, s.st_ino) == self._state_id, "state directory changed")

    @contextmanager
    def locked(self, *, write):
        require(self._state_fd is None, "state directory is already locked")
        with self.state_directory() as fd, secure_open(LOCK, self.uid, dir_fd=fd) as lock:
            self.state_unchanged(fd)
            try:
                fcntl.flock(lock, (fcntl.LOCK_EX if write else fcntl.LOCK_SH) | fcntl.LOCK_NB)
            except BlockingIOError:
                raise Refused("selector lock is busy") from None
            self.manifest_unchanged()
            self._state_fd = fd
            try:
                yield
            finally:
                self._state_fd = None

    def manifest_unchanged(self):
        require(digest(read_file(self.path, self.uid)) == self.m.sha, "manifest changed")

    def persistent(self):
        raw = read_file(INTENT, self.uid, dir_fd=self.state_fd)
        for s in SLOTS:
            if raw == self.m.intent(s):
                return s
        raise Refused("persistent selector or manifest digest drift")

    def live(self):
        return self.m.live_slot(self.sys.live(self.m))

    def marker(self):
        try:
            raw = read_file(MARKER, self.uid, dir_fd=self.state_fd)
        except FileNotFoundError:
            return None
        obj = fields(json_read(raw), "manifest_sha256", "from", "to")
        require(obj["manifest_sha256"] == self.m.sha and obj["from"] in SLOTS and obj["to"] in SLOTS
                and obj["from"] != obj["to"], "invalid interruption marker")
        return obj

    @staticmethod
    def marker_present(fd):
        try:
            os.stat(MARKER, dir_fd=fd, follow_symlinks=False)
        except FileNotFoundError:
            return False
        return True

    def no_marker(self):
        require(not self.marker_present(self.state_fd), "interrupted selector transaction; inspect status")

    def pins(self):
        return {name: {p: pin_file(p, h, self.uid) for p, h in slot.files.items()}
                for name, slot in self.m.slots.items()}

    def ident(self, name, pins):
        slot = self.m.slots[name]
        return self.sys.identity(slot, pins[name][slot.executable])

    def boot_check(self):
        self.no_marker()
        return {"persistent": self.persistent(), "manifest_sha256": self.m.sha}

    def status(self):
        views = {"live": observe(self.live), "persistent": observe(self.persistent),
                 "interruption": observe(self.marker), "vip_local": observe(lambda: self.sys.vip(self.m))}
        live = views["live"].get("value")
        known = (live in SLOTS and views["persistent"].get("value") == live
                 and views["interruption"] == {"value": None})
        result = dict(views, consistent=known, manifest_sha256=self.m.sha, slots={})
        for name, slot in self.m.slots.items():
            try:
                pins = {name: {p: pin_file(p, h, self.uid) for p, h in slot.files.items()}}
                ident = self.ident(name, pins)
                ready = observe(lambda: self.sys.ready(self.m, slot, ident))
                evidence = self.sys.drain(self.m, slot, ident)
                require(self.ident(name, pins) == ident, "slot invocation changed during sampling")
            except (Refused, OSError, ValueError) as exc:
                result["slots"][name] = {"drain": "unknown", "error": str(exc)}
                continue
            counts = [evidence[k].get("value") for k in ("tcp_sockets", "conntrack_entries")]
            metrics = evidence["metrics"].get("value")
            counts += list(metrics.values()) if metrics is not None else [None]
            if any(c is not None and c > 0 for c in counts):
                drain = "busy"
            elif known and name != live and views["vip_local"].get("value") is True and all(c == 0 for c in counts):
                drain = "zero-observed"
            else:
                drain = "unknown"
            result["slots"][name] = {"pid": ident[0], "invocation": ident[1], "readiness": ready,
                                     "drain": drain, "evidence": evidence}
        return result

    def switch(self, action, *, apply=False):
        self.no_marker()
        source = self.persistent()
        require(self.live() == source, "live and persistent selector disagree")
        dest = SLOTS[1 - SLOTS.index(source)]
        require(action == "preflight" or dest == {"cut": "candidate", "rollback": "primary"}[action],
                f"selector already points away from the requested source: {source}")
        watch = (dest,) if dest == "primary" else SLOTS
        pins = self.pins()
        identities = {name: self.ident(name, pins) for name in watch}

        def verify_intent(live, persistent):
            with self.state_directory() as fd:
                self.state_unchanged(fd)
            self.manifest_unchanged()
            require(self.persistent() == persistent and self.live() == live, "selector drift during operation")

        def verify_ready(live, persistent, *, all_watched=False):
            for name in watch if all_watched else (dest,):
                self.sys.ready(self.m, self.m.slots[name], identities[name])
            require(self.pins() == pins, "slot file identity changed during operation")
            verify_intent(live, persistent)
            require(all(self.ident(n, pins) == identities[n] for n in watch), "slot invocation changed during operation")
            require(self.sys.vip(self.m), "reviewed VIP is not uniquely local on its up interface")

        verify_ready(source, source, all_watched=True)
        data = self.m.batch(dest)
        self.sys.batch(data, check=True)
        verify_ready(source, source)
        report = {"from": source, "to": dest, "manifest_sha256": self.m.sha, "applied": apply,
                  "nft_batch": data.decode()}
        if not apply:
            return report

        marker = {"from": source, "to": dest, "manifest_sha256": self.m.sha}
        atomic_write(self.state_fd, MARKER, (json.dumps(marker, sort_keys=True) + "\n").encode())
        # The outcome of a failed nft client call may be ambiguous. From here onward,
        # preserve the marker on all failures; never attempt an automatic reverse cut.
        verify_ready(source, source)
        self.sys.batch(data, check=False)
        verify_ready(dest, source)
        atomic_write(self.state_fd, INTENT, self.m.intent(dest))
        verify_intent(dest, dest)
        os.unlink(MARKER, dir_fd=self.state_fd)
        os.fsync(self.state_fd)
        return report


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", required=True, help="absolute path to the reviewed JSON manifest")
    cmds = parser.add_subparsers(dest="action", required=True)
    for name in ("status", "boot-check", "preflight", "cut", "rollback"):
        cmd = cmds.add_parser(name)
        if name in ("cut", "rollback"):
            mode = cmd.add_mutually_exclusive_group(required=True)
            mode.add_argument("--check", action="store_true", help="verify the proposed change without writing")
            mode.add_argument("--apply", action="store_true", help="apply the verified change")
    args = parser.parse_args(argv)
    apply = getattr(args, "apply", False)
    rollout = None
    try:
        require(sys.platform == "linux" and os.geteuid() == 0, "run as root on the reviewed Linux host")
        rollout = Rollout(path(args.manifest), Linux(), 0)
        with rollout.locked(write=apply):
            if args.action == "status":
                result = rollout.status()
            elif args.action == "boot-check":
                result = rollout.boot_check()
            else:
                result = rollout.switch(args.action, apply=apply)
        print(json.dumps(result, sort_keys=True, indent=2))
    except (Refused, OSError, ValueError, KeyboardInterrupt) as exc:
        print(f"rollout refused: {exc or type(exc).__name__}", file=sys.stderr)
        if rollout:
            def marker_present():
                with rollout.state_directory() as fd:
                    rollout.state_unchanged(fd)
                    return rollout.marker_present(fd)

            if observe(marker_present).get("value") is not False:
                print("Interruption marker present or unverified; inspect status and follow the recovery runbook.",
                      file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
