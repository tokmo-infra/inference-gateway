import http.client
import time

# Do not return successful service startup until both private log writers are healthy.
for _ in range(80):
    c = http.client.HTTPConnection("127.0.0.1", 28181, timeout=0.3)
    try:
        c.request("GET", "/metrics")
        r = c.getresponse()
        lines = r.read(1 << 20).decode().splitlines()
        m = {s.split()[0]: s.split()[1] for s in lines if len(s.split()) == 2}
        expected = {
            "shim_failure_log_unavailable": "0",
            "shim_failure_reason_persistent": "1",
            "shim_failure_reason_writer_available": "1",
            "shim_failure_log_max_bytes": str(704 * 8 * (1 << 20)),
            "shim_failure_reason_max_bytes": str(1 << 30),
            "shim_failure_log_retention_seconds": "604800",
            "shim_failure_reason_retention_seconds": "604800",
            "tokmo_shim_ledger_write_errors_total": "0",
            "shim_ledger_dropped_total": "0",
        }
        if r.status == 200 and all(m.get(k) == v for k, v in expected.items()):
            break
    except (OSError, http.client.HTTPException):
        pass
    finally:
        c.close()
    time.sleep(0.15)
else:
    raise SystemExit("private failure/ledger metrics not ready")
