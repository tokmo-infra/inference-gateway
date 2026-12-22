# Local Shim ingress rollout

The rollout tool is a selector for two **already staged, independently running** Shim slots on one Linux host. A cut points new inbound IPv4 TCP flows at the candidate. A rollback points new flows at the primary, even if the candidate is down. The transaction changes the elements of one dedicated named nftables map. Existing conntrack NAT bindings, including HTTP keep-alives and SSE, stay with their original slot. The tool does not restart, stop, reload or retire a unit, reset conntrack, move the VIP, deploy artifacts, or change history, firewall or application policy.

## Inspect running slots and finish HTTP/1 reuse

For the systemd primary/standby deployment, run `python3 -IB deploy/ingress/rollout_audit.py OLD.service NEW.service` on the gateway. This compares the processes' effective SHIM environment, policy files, topology, history dependencies and per-generation paths. The tool prints differences by name. Check the selected slot, boot selection and VIP separately. Use `--observe 600` to wait up to ten minutes for 90 seconds of zero old business/monitor connections, no in-flight or pending ledger work and stable ledger/diagnostic counters. This command never stops a service.

On the Prometheus host, run `python3 -IB rollout_audit.py --scrape IP:PORT --expected-start EPOCH_SECONDS`. Supply the stable metrics target and the new process's start time from its compatibility metrics listener. Compare the peer socket and PID on both hosts as well; start times alone can coincide.

After moving new connections, a gateway built with the HTTP/1 finish marker can retire pooled clients without entering shutdown. Use only on the verified **unselected** unit. Check both the live and boot selectors immediately before enabling. Capture the old unit's current systemd InvocationID and create an empty root-owned file `/run/shim-finish-http1-<InvocationID>` (mode 0600). The existing management loop samples that one file once a second. Wait for the journal confirmation. On rollback, remove this exact file and wait for the disabled confirmation before selecting the slot again.

An HTTP/1 request admitted by that instance still gets a normal response. The next response headers indicate `Connection: close` so the client reconnects after the body finishes. Already sent headers, active SSE bodies, upgrades, HTTP/2 and the separate metrics listener continue normally. Idle connections may still need time to close. Confirm the complete drain and recheck dependency and selection state under the release lock before stopping the old unit. Remove the marker after retirement. Older builds without this feature require natural drain.

## Before the first install

1. Review the host and network in advance. This version covers ingress through an IPv4 NAT **prerouting** hook in the host network namespace, with port-only DNAT. It excludes IPv6, UDP, host-originated connections, other namespaces, peer failover, and any route that bypasses the table. Review all applicable filter, NAT, conntrack and offload rules outside the dedicated table. In particular, prevent direct ingress to either slot's business ports, allow the intended translated paths, keep management private, and exclude other routes or NAT rules that could take precedence. The tool checks its own table and local VIP placement. It cannot establish that other hosts do not own the VIP or that packets traverse this table.
2. Stage both units while the primary still serves. Give them immutable root-owned executable and config files, separate ports and unambiguous systemd identities. Each slot needs exact IPv4 business listeners at the reviewed destination addresses, an additional `127.0.0.1` listener on the slot's plain HTTP port for `/shim_health` (HTTP 200 with JSON `{"ok":true}`), and a private `127.0.0.1` management port for `/metrics`. Only the owning unit's MainPID may hold those listeners. Stage and review dependencies separately, including caller policy, TLS, history and ledger compatibility, and exercise real per-path application smoke tests in the acceptance environment. Listener ownership and loopback health do not establish backend or storage health.
3. Install a single root-owned state directory (mode `0700`) for this selector on persistent storage and create an empty regular root-owned `selector.lock` file (mode `0600`). Keep the state directory and lock inodes for the lifetime of this selector. All tooling that changes the selector table, the persistent include, the manifest or the staged slot deployment must coordinate through this same lock; do not reload the firewall concurrently. The manifest, state directory and pinned files must use canonical paths without symlinks. Every ancestor up to `/` must be root-owned and not writable by group or others; writable sticky directories such as `/tmp` are refused. The lock, boot intent and marker are opened or updated relative to the same verified state directory. Put the tool in a reviewed checkout. The runtime needs Python 3.10+, nft with JSON support, iproute2, systemd and access to host `/proc`; conntrack-tools is used only for drain observations.
4. Install the dedicated table and boot intent below in a separately planned change. Make `boot-check` a required, fail-closed dependency of the boot/reload path before it loads the include or exposes the ingress. Boot must use the exact verified include with the empty map definition, in the same ruleset load. Do not run an independent selector writer between the check and load: order boot before rollout can run, and coordinate reloads with the same lock. The script does not install or verify these external integrations. An interruption marker only fences boot if the operator wires this check into the actual path and propagates its failure.
5. Install the topology on an isolated acceptance host or namespace before any real deployment. Compare the actual `nft --json list table ip …` output against the inventory contract, run `preflight`, and verify the path with an already open connection and a fresh connection across cut and rollback. Also test an interrupted boot in that environment. Fake-selector tests cannot establish kernel, nft version, or boot integration compatibility.

The dedicated table has one unflagged `inet_service : inet_service` map, one `ip` NAT prerouting chain at priority `-100` (policy `accept`), and one rule per manifest endpoint, in manifest order. Use the exact rule form below. Keep the table free of other objects, flags, comments, counters and rules. Operator-owned boot configuration defines the empty map; it then includes the element file as a separate top-level statement in the same load. The examples use documentation addresses and placeholder digests, with no production inventory.

~~~nft
table ip shim_select {
    map backend_ports {
        type inet_service : inet_service
    }
    chain new_tcp {
        type nat hook prerouting priority -100; policy accept;
        iifname "wan0" ip daddr 192.0.2.10 ct state new tcp dport 443 dnat to :tcp dport map @backend_ports
        iifname "wg0" ip daddr 198.51.100.8 ct state new tcp dport 80 dnat to :tcp dport map @backend_ports
    }
}
include "/var/lib/shim-ingress-rollout/selector.nft"
~~~

The initial `selector.nft` must match these three lines byte for byte, including the final newline. Replace the placeholder with the lowercase SHA-256 of the **raw** reviewed manifest. Format the port mappings in ascending front-port order with the spaces shown. The boot include records the intended slot and contains just the generated element command. Reformatting or changing the manifest changes its identity and requires a separately reviewed, locked update to the pinned boot intent. It is not a way to change slots during a cut.

~~~nft
# manifest-sha256: REPLACE_WITH_RAW_MANIFEST_SHA256
# slot: primary
add element ip shim_select backend_ports { 80 : 28080, 443 : 28443 }
~~~

## Manifest and commands

The machine digest covers the raw `/etc/machine-id` bytes, including its newline. Each slot declares `fragment_path` and the ordered `drop_in_paths` list separately from the hashes in `files`. These must match systemd's `FragmentPath` and `DropInPaths` exactly; use `[]` when no drop-ins are loaded. Include the executable, fragment and every drop-in in `files` along with any other immutable files needed to identify the staged rollout, such as the reviewed listener plan and policy config. The tool verifies content hashes, the running executable inode and the service's MainPID and InvocationID. Effective out-of-band or hot-loaded configuration that is not pinned here is part of the external review. All front, backend and metrics ports are distinct; endpoints may share a front port only if they share the corresponding translated port. The VIP must be one of the reviewed destinations.

~~~json
{
  "version": 1,
  "machine_id_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
  "state_dir": "/var/lib/shim-ingress-rollout",
  "vip": {"interface": "wan0", "address": "192.0.2.10"},
  "selector": {
    "table": "shim_select",
    "chain": "new_tcp",
    "map": "backend_ports",
    "endpoints": [
      {"interface": "wan0", "address": "192.0.2.10", "port": 443},
      {"interface": "wg0", "address": "198.51.100.8", "port": 80}
    ]
  },
  "slots": {
    "primary": {
      "unit": "shim-primary.service",
      "executable": "/opt/shim/primary/gateway",
      "fragment_path": "/etc/systemd/system/shim-primary.service",
      "drop_in_paths": [],
      "files": {
        "/opt/shim/primary/gateway": "0000000000000000000000000000000000000000000000000000000000000000",
        "/etc/systemd/system/shim-primary.service": "0000000000000000000000000000000000000000000000000000000000000000"
      },
      "health_port": 28080,
      "metrics_port": 28081,
      "ports": {"80": 28080, "443": 28443}
    },
    "candidate": {
      "unit": "shim-candidate.service",
      "executable": "/opt/shim/candidate/gateway",
      "fragment_path": "/etc/systemd/system/shim-candidate.service",
      "drop_in_paths": [],
      "files": {
        "/opt/shim/candidate/gateway": "0000000000000000000000000000000000000000000000000000000000000000",
        "/etc/systemd/system/shim-candidate.service": "0000000000000000000000000000000000000000000000000000000000000000"
      },
      "health_port": 38080,
      "metrics_port": 38081,
      "ports": {"80": 38080, "443": 38443}
    }
  }
}
~~~

Invoke as root on the reviewed host: `python3 -IB deploy/ingress/rollout.py --manifest /etc/shim/rollout.review.json ACTION`.

| Action | Result |
| --- | --- |
| `status` | Reports live and persistent selectors, marker, local VIP, per-slot observations and drift/errors as JSON. Check `consistent` and the individual observations; the exit code alone is not a readiness result. |
| `boot-check` | Validates the manifest, machine, marker absence and canonical boot intent. Does not read the live selector or require running units. |
| `preflight` | Checks both selector views and verifies the proposed switch to the other slot, including `nft --check`. No changes. |
| `cut --check` / `rollback --check` | The same read-only verification with the required direction. Neither reserves approval nor guarantees that later apply will pass. |
| `cut --apply` / `rollback --apply` | Repeats preflight under the exclusive lock, persists the marker, rechecks identity, readiness, VIP and selector, commits one nft batch, verifies the result, and atomically replaces the boot intent. Clears the marker only after verifying both views. |

A cut verifies both staged identities and initial readiness; a rollback verifies the original slot's active identity and readiness and still verifies the reviewed files for both slots. Read-only operations use the same lock in shared mode. The lock covers cooperating processes; there is no kernel compare-and-swap with the VIP or an unrelated privileged firewall writer. Keep owner supervision and VIP fencing in place and look at resulting status after a switch.

## Drain and interrupted switches

Keep both slots running. Open connections can admit more requests on the old slot, and neither cut nor rollback terminates them. `status` reports **busy** if it sees a non-listening IPv4 TCP socket on a reviewed business address and translated port, a conntrack reply with that same source tuple, or nonzero `shim_inflight` / `shim_ledger_pending_records`. The socket and conntrack counts exclude loopback health and management traffic, including health connections that share a business port. The drain socket snapshot must include all expected business, health and metrics listeners owned by the slot's MainPID. Only an unselected slot with a consistent selector, the local VIP, and successful zero readings across all three probes can show **zero-observed**. Incomplete or malformed probes, including stderr diagnostics from `ip` or `ss`, a changed process identity, or an unreconciled selector cannot establish that result. The samples are separate instants; zero does not certify that ingress is fenced, requests cannot recur, writes were durable, or stopping a slot is safe. Recheck over the operator's drain interval and reconcile ledger outcomes independently before any separate retirement procedure.

If `selector.incomplete.json` exists, the nft call may have succeeded despite a timeout, a failure status, or lost output. Keep the current slots up, avoid reboot/reload, and collect `status`. Never infer the selected slot from the marker's target alone. For any recovery writes, acquire an exclusive lock (`LOCK_EX`) on the existing `selector.lock` inode. With that lock held, reread the live selector, boot intent and marker before reconciling them with an explicitly reviewed recovery procedure:

- If live and disk agree on a reviewed slot, verify that slot, the topology, the manifest identity and the VIP before accepting that outcome.
- If live is a reviewed slot but disk differs, explicitly decide which healthy slot should serve. Retain the verified live slot and align the canonical boot intent, or use a separately approved selector-only transaction if the live slot must change. Keep the marker while making and verifying any repair.
- If either view is unknown, the VIP is lost, or neither slot can be verified, keep the fence and escalate. Do not guess or replace the whole ruleset.

Back up the marker as evidence. After verifying both views and the chosen serving slot, remove the marker and fsync the state directory before releasing the exclusive lock. Do not delete it as a way to unblock an unverified rollback. There is no automatic recovery or forced retirement command in this version.

Offline fixture tests: `python3 -m pytest -q tests/test_ingress_rollout.py`. They use temporary state, synthetic nft JSON and fake command results; they do not load nftables or start services.
