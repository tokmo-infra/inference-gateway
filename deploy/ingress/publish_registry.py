#!/usr/bin/env python3
"""Publish an approved node-local registry. Linux, Python 3 stdlib, one invocation per node."""

import argparse
import fcntl
import grp
import hashlib
import json
import os
from pathlib import Path
import pwd
import re
import stat
import subprocess
import sys
import tempfile

from assemble_registry import load, merge, unique


MAX = 1 << 20
REVISION = "447978176d91bcdb7cc7071ece79238a0c756b65"
ELF = "22364fa732498d259de29cb1b15bece5e461ece4ae02e20a95db1c5369f32ebb"
MONITOR_POLICY = "223ccc2896a901f34302812ffa7292ece2a58099afaef1e3bd0dac2efa202891"
HERE = Path(__file__).resolve().parent
REQUIRED = set(
    "SHIM_PRIMARY_STANDBY_CONFIG SHIM_PRIMARY_STANDBY_REVIEWED_DESTINATIONS_PATH SHIM_PRIMARY_STANDBY_NODE SHIM_PRIMARY_STANDBY_MODE SHIM_RULES_PATH SHIM_BINDING_TENANT SHIM_BINDING_KEY_FILE SHIM_LEGACY_CACHE_BINDING_TENANT SHIM_LEGACY_CACHE_BINDING_KEY_FILE SHIM_TLS_CERT SHIM_TLS_KEY SHIM_LEDGER_DIR SHIM_FAILURE_LOG_ENABLE".split()
)
OPTIONAL = set(
    "SHIM_FAILURE_LOG_DIR SHIM_HISTORY_ENABLE SHIM_WG_HISTORY_ENABLE SHIM_HISTORY_NODE SHIM_HISTORY_DIR SHIM_HISTORY_IDENTITY SHIM_HISTORY_CLUSTER_KEY_FILE SHIM_HISTORY_IDENTITY_KEY_FILE SHIM_HISTORY_PLACEMENT SHIM_LEGACY_MONITOR_BIND SHIM_LEGACY_MONITOR_SOURCE SHIM_TLS_MAX_CONN SHIM_TLS_MAX_CONN_PER_IP SHIM_TLS_HANDSHAKE_S SHIM_TLS_FIRST_REQ_S SHIM_TLS_KEEPALIVE SHIM_BODY_BUDGET_MB".split()
)


class Rejected(Exception):
    pass


def need(ok, why):
    if not ok:
        raise Rejected(why)


def trusted(path, directory=False):
    need(
        path.is_absolute() and path == path.resolve(strict=False),
        "use canonical absolute paths",
    )
    for parent in path.parents if not directory else (path, *path.parents):
        meta = parent.lstat()
        need(
            meta.st_uid == 0
            and stat.S_ISDIR(meta.st_mode)
            and not meta.st_mode & 0o022,
            "untrusted parent directory",
        )


def stamp(meta):
    return meta.st_dev, meta.st_ino, meta.st_size, meta.st_ctime_ns, meta.st_mtime_ns


def read(path, *, group=None, exact=None, limit=MAX):
    trusted(path)
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        meta = os.fstat(stream.fileno())
        mode = stat.S_IMODE(meta.st_mode)
        need(
            stat.S_ISREG(meta.st_mode)
            and meta.st_nlink == 1
            and meta.st_uid == 0
            and not mode & 0o022
            and (exact is None or mode == exact)
            and (group is None or meta.st_gid == group),
            "unsafe input or live registry metadata",
        )
        data = stream.read(limit + 1)
        tag = stamp(meta)
        need(
            len(data) <= limit
            and tag == stamp(os.fstat(stream.fileno())) == stamp(path.lstat()),
            "input changed or exceeded size limit",
        )
    return data, tag


def decode(data):
    return json.loads(data, object_pairs_hook=unique)


def stage(directory, data, gid, mode):
    fd, path = tempfile.mkstemp(dir=directory, prefix=".registry-")
    path = Path(path)
    try:
        with os.fdopen(fd, "wb") as f:
            os.fchown(f.fileno(), 0, gid)
            os.fchmod(f.fileno(), mode)
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        return path
    except BaseException:
        path.unlink(missing_ok=True)
        raise


def status(dirfd, directory, state, reason):
    data = (
        json.dumps(dict(status=state, reason=reason), separators=(",", ":")).encode()
        + b"\n"
    )
    candidate = stage(directory, data, 0, 0o600)
    try:
        os.replace(candidate, directory / "publish-status.json")
        os.fsync(dirfd)
    finally:
        candidate.unlink(missing_ok=True)


def check_config(data):
    config = decode(data)
    need(
        isinstance(config, dict)
        and REQUIRED <= set(config) <= REQUIRED | OPTIONAL
        and all(isinstance(s, str) and s and "\x00" not in s for s in config.values()),
        "invalid preflight environment",
    )
    pairs = {
        ("A1/61", "maintenance-owner"),
        ("A2/62", "primary"),
        ("A1/61", "stage"),
        ("A2/62", "stage"),
    }
    need(
        (config["SHIM_PRIMARY_STANDBY_NODE"], config["SHIM_PRIMARY_STANDBY_MODE"])
        in pairs,
        "invalid preflight node or mode",
    )
    for key, value in config.items():
        if key.endswith(("_FILE", "_PATH", "_CONFIG", "_DIR")) or key in {
            "SHIM_TLS_CERT",
            "SHIM_TLS_KEY",
        }:
            need(Path(value).is_absolute(), "preflight paths must be absolute")
    return config


def attach_monitor(registry, code):
    rows = registry["callers"]
    need(
        not any(name.lower() == "canary-lan63" for name in rows),
        "monitor caller is reserved",
    )
    scope = {}
    # Execute only the exact policy shipped with the verified release. Avoid importing bytecode.
    exec(compile(code, "release/monitor_policy.py", "exec"), scope)
    out = scope["attach"](registry)
    approved = dict(
        listeners=["plain"],
        src_cidrs=["192.168.17.63/32"],
        paths=["/v1/chat/completions"],
        plain_source_compat=True,
        max_body_bytes=65536,
        models=[
            "deepseek-v4.1-flash-1017",
            "kimi-k3.1-pro",
            "glm-5.3-flash",
            "glm-5.3",
        ],
    )
    need(
        out == {**registry, "callers": {**rows, "canary-lan63": approved}},
        "unexpected monitor scope",
    )
    return out


def preflight(binary, config, candidate, uid, gid):
    env = dict(
        config,
        PATH="/usr/sbin:/usr/bin:/sbin:/bin",
        LANG="C",
        SHIM_RUNTIME_THREADS="2",
        SHIM_REQUIRE_UNIFIED_INGRESS="1",
        SHIM_INGRESS_CALLERS_PATH=str(candidate),
    )
    run = subprocess.run(
        [
            "/usr/bin/setpriv",
            "--reuid",
            str(uid),
            "--regid",
            str(gid),
            "--clear-groups",
            "--no-new-privs",
            str(binary),
            "--check-primary-standby",
        ],
        cwd="/",
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        timeout=20,
    )
    need(
        run.returncode == 0 and b"no sockets opened" in run.stdout,
        "gateway preflight rejected candidate",
    )


def publish(args):
    out = args.output
    directory = out.parent
    trusted(directory, directory=True)
    need(out.name == "callers.json", "output must be a dedicated callers.json")
    files = (args.tls, args.wg, args.env_json, args.binary, out)
    need(
        len(set(files)) == len(files)
        and all(p != directory / "publish-status.json" for p in files),
        "inputs must differ from publication paths",
    )
    shim = grp.getgrnam("shim").gr_gid
    account = pwd.getpwnam(args.service_user)
    group = grp.getgrnam(args.service_group).gr_gid
    need(account.pw_uid != 0 and group != 0, "require an unprivileged gateway identity")
    dfd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(dfd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        state = "rejected"
        try:
            # Sources are opened read-only. The WG snapshot has an independent approval pin.
            tls, ta = read(args.tls, group=shim, exact=0o640)
            wg, wa = read(args.wg, group=group, exact=0o640)
            raw_env, ea = read(args.env_json)
            elf, ba = read(args.binary, limit=64 << 20)
            need(hashlib.sha256(elf).hexdigest() == ELF, "unexpected gateway ELF")
            release = args.binary.parent.parent
            need(
                release.name == REVISION
                and args.binary.relative_to(release) == Path("bin/tokmo-gateway"),
                "expected the pinned release bin/tokmo-gateway",
            )
            policy = release / "source/deploy/ingress/monitor_policy.py"
            code, pa = read(policy)
            need(
                hashlib.sha256(code).hexdigest() == MONITOR_POLICY,
                "unexpected release monitor policy",
            )
            need(
                re.fullmatch("[0-9a-f]{64}", args.wg_sha256)
                and hashlib.sha256(wg).hexdigest() == args.wg_sha256,
                "WG snapshot approval pin mismatch",
            )
            config = check_config(raw_env)
            try:
                result = attach_monitor(
                    merge(
                        decode(wg), decode(tls), load(HERE / "tls-policy.shape.json")
                    ),
                    code,
                )
                data = (
                    json.dumps(
                        result, sort_keys=True, separators=(",", ":"), allow_nan=False
                    ).encode()
                    + b"\n"
                )
            except (ValueError, TypeError, KeyError, AttributeError):
                raise Rejected(
                    "registry assembly or policy review rejected candidate"
                ) from None
            need(len(data) <= MAX, "assembled registry exceeded size limit")
            try:
                current, old = read(out, group=group, exact=0o640)
            except FileNotFoundError:
                current = old = None
            candidate = stage(directory, data, group, 0o640)
            try:
                preflight(args.binary, config, candidate, account.pw_uid, group)
                for p, expected in zip(files[:-1], (ta, wa, ea, ba)):
                    need(stamp(p.lstat()) == expected, "input changed during preflight")
                need(
                    stamp(policy.lstat()) == pa,
                    "monitor policy changed during preflight",
                )
                observed = (
                    stamp(out.lstat()) if out.exists() or out.is_symlink() else None
                )
                need(observed == old, "live registry changed during preflight")
                if current != data:
                    os.replace(candidate, out)
                    state = "published-unconfirmed"
                    os.fsync(dfd)
                    state = "published"
                else:
                    state = "current"
                status(
                    dfd,
                    directory,
                    state,
                    "verify gateway reload and effective revocation",
                )
                print(json.dumps(dict(status=state)))
            finally:
                candidate.unlink(missing_ok=True)
        except Exception as e:
            reason = (
                str(e)
                if isinstance(e, Rejected)
                else "input, preflight or filesystem failure"
            )
            if state not in {"rejected", "current"}:
                state = "published-unconfirmed"
            status(dfd, directory, state, reason)
            raise Rejected(state + ": " + reason) from None
    finally:
        os.close(dfd)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for name in ("tls", "wg", "env-json", "binary", "output"):
        p.add_argument("--" + name, type=Path, required=True)
    p.add_argument("--wg-sha256", required=True)
    p.add_argument("--service-user", required=True)
    p.add_argument("--service-group", required=True)
    args = p.parse_args()
    try:
        need(
            sys.platform == "linux" and os.geteuid() == 0,
            "requires node-local Linux root publisher",
        )
        publish(args)
    except Rejected as e:
        sys.exit("registry publish failed: " + str(e))
    except Exception:
        sys.exit(
            "registry publish failed: lock, status or filesystem failure; verify live reload before retry"
        )


if __name__ == "__main__":
    main()
