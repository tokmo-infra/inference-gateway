import os
import sys
import json
import subprocess as sp
import pathlib as pl
import time
import pwd
import tempfile
import http.client
import ssl

if not __debug__:
    raise SystemExit("safety checks require assertions enabled")
P = pl.Path
d = P("/opt/shim-ingress/candidates/unified-4479781-cap12k")
n = sys.argv[1]
u = pwd.getpwnam("shim")
uid, g = u.pw_uid, u.pw_gid
bin = "/opt/shim-ingress/releases/447978176d91bcdb7cc7071ece79238a0c756b65/bin/tokmo-gateway"
env = dict(x.split("=", 1) for x in (d / "gateway.env").read_text().splitlines())
units = ["llm-shim", "llm-shim-tls", "llm-shim-ds41-run003", "keepalived"]
run = lambda *c: sp.check_output(c, text=True).strip()
baseline = lambda: (
    run("systemctl", "show", *units, "-p", "ActiveState", "-p", "MainPID"),
    run("nft", "-sa", "list", "ruleset"),
)
before = baseline()
assert env["SHIM_TLS_MAX_CONN_PER_IP"] == "512" and env["SHIM_TLS_MAX_CONN"] == "2048"
assert env["SHIM_MEDIA_SOCKET"] and os.path.exists(env["SHIM_MEDIA_SOCKET"])
for k in ("SHIM_FAILURE_REASON_DIR", "SHIM_FAILURE_LOG_DIR", "SHIM_LEDGER_DIR"):
    sp.run(
        [
            "setpriv",
            "--reuid",
            str(uid),
            "--regid",
            str(g),
            "--clear-groups",
            "test",
            "-w",
            env[k],
        ],
        check=True,
    )
with tempfile.TemporaryDirectory(prefix="unified-smoke-", dir="/var/tmp") as tmp:
    t = P(tmp)
    os.chown(t, uid, g)
    t.chmod(0o700)
    for k, f in [
        ("SHIM_LEDGER_DIR", "ledger"),
        ("SHIM_FAILURE_LOG_DIR", "raw"),
        ("SHIM_FAILURE_REASON_DIR", "reasons"),
    ]:
        a = t / f
        a.mkdir(mode=0o700)
        os.chown(a, uid, g)
        env[k] = str(a)
    env.update(
        SHIM_PRIMARY_STANDBY_MODE="stage",
        SHIM_LEGACY_MONITOR_BIND="127.0.0.1:28544",
        SHIM_HISTORY_DIR=str(t / "newhistory"),
    )
    # Keep the real service environment, paths and sandbox, bind loopback only. Never install/enable a unit.
    unit = "shim-isolated-447-" + str(os.getpid())
    cmd = [
        "systemd-run",
        "--quiet",
        "--collect",
        "--unit",
        unit,
        "--service-type=exec",
        "-p",
        "User=shim",
        "-p",
        "Group=shim",
        "-p",
        "UMask=0027",
        "-p",
        "NoNewPrivileges=true",
        "-p",
        "ProtectSystem=strict",
        "-p",
        "ProtectHome=true",
        "-p",
        "PrivateTmp=false",
        "-p",
        "ReadWritePaths=" + tmp,
        "-p",
        "MemoryMax=16G",
        "-p",
        "AllowedCPUs=96-127",
        "-p",
        "LimitNOFILE=131072",
        "-p",
        "TimeoutStopSec=infinity",
    ]
    for k, v in env.items():
        cmd.append("--setenv=" + k + "=" + v)
    ctx = ssl.create_default_context(cafile="/etc/tokmo/tokmo-root-ca.crt")
    ctx.check_hostname = True
    import socket

    class TLS(http.client.HTTPSConnection):
        def connect(self):
            self.sock = ctx.wrap_socket(
                socket.create_connection(("127.0.0.1", 28543), 8),
                server_hostname="shim.ai.lan",
            )
            self.sock.settimeout(90)

    def request(port, path, payload=None):
        c = (
            TLS("shim.ai.lan")
            if port == 28543
            else http.client.HTTPConnection("127.0.0.1", port, timeout=2)
        )
        try:
            c.request(
                "POST" if payload else "GET",
                path,
                json.dumps(payload) if payload else None,
                {"Content-Type": "application/json"},
            )
            r = c.getresponse()
            return r.status, r.read()
        finally:
            c.close()

    def metrics():
        return dict(
            x.split()
            for x in request(28181, "/metrics")[1].decode().splitlines()
            if len(x.split()) == 2
        )

    try:
        sp.run(cmd + [bin, "--primary-standby"], check=True)
        for _ in range(100):
            try:
                if request(28180, "/shim_health")[0] == 200:
                    break
            except OSError:
                pass
            time.sleep(0.1)
        else:
            raise RuntimeError(
                "candidate not ready: "
                + run("journalctl", "-u", unit, "-n", "3", "--no-pager")[-450:]
            )
        listeners = [
            r.split()[3]
            for r in run("ss", "-lntH").splitlines()
            if r.split()[3].split(":")[-1] in ("28180", "28543", "28544", "28181")
        ]
        assert len(listeners) == 4 and all(
            a.startswith("127.0.0.1:") for a in listeners
        ), listeners
        assert request(28543, "/v1/models")[0] == 200
        for model in (
            "deepseek-v4.1-flash-1017",
            "kimi-k3.1-pro",
            "glm-5.3-flash",
            "glm-5.3",
        ):
            code, b = request(
                28543,
                "/v1/chat/completions",
                dict(
                    model=model,
                    messages=[dict(role="user", content="Reply 7.")],
                    stream=True,
                    max_tokens=16,
                    stream_options=dict(include_usage=True),
                ),
            )
            assert code == 200 and b"data: [DONE]" in b and b'"choices"' in b, (
                model,
                code,
                "missing completion",
            )
            print(n, model, "TLS real router SSE 200 + DONE", flush=True)
        m = metrics()
        checks = {
            "shim_ledger_dropped_total": 0,
            "tokmo_shim_ledger_write_errors_total": 0,
            "shim_failure_log_unavailable": 0,
            "shim_failure_reason_writer_available": 1,
            "shim_failure_log_retention_seconds": 604800,
            "shim_failure_log_max_bytes": 704 * 8 * 2**20,
        }
        assert all(int(m[k]) == v for k, v in checks.items())
        assert int(m["tokmo_shim_ledger_records_total"]) >= 4
        print("ledger, failure archive caps and certificate hostname verified")
    finally:
        sp.run(["systemctl", "stop", unit], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        assert before == baseline(), "production drift"
