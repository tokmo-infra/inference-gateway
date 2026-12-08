# A2/62 primary, A1/61 maintenance standby (candidate)

Only one node serves production. The owner-exclusive public VIP in `service_ip` is the ownership anchor. The selected owner may also bind reviewed WireGuard and LAN destinations. A WireGuard address can be present on both hosts; that does not grant ownership. There is no election, automatic failover, ingress load balancing, cross-Shim forwarding or peer history lookup. A controlled handoff may leave no node serving.

| Local node | Explicit mode | HTTP and TLS | Management |
| --- | --- | --- | --- |
| A2/62 or A1/61 | `stage` | IPv4 loopback only | IPv4 loopback only |
| A2/62 | `primary` | Exact reviewed destinations for A2, gated by the public VIP | IPv4 loopback only |
| A1/61 | `maintenance-owner` | Exact reviewed destinations for A1, gated by the same public VIP | IPv4 loopback only |

**Inventory.** Use the same reviewed [inventory](../configs/primary-standby.example.json) on both hosts. Supply the owner-exclusive VIP, each node's exclusive permanent addresses, three distinct nonzero ports and the reviewed direct model backend origins. Put WireGuard and other non-identity addresses in `non_identity_addresses`, including shared addresses and WireGuard addresses that differ by host. Keep those addresses out of the two identity lists. The VIP and both sets of node addresses, including non-identity addresses, are excluded as backend destinations on every port. Each model needs a validated Rust binding and an explicit route; every member of a route pool must match a reviewed literal HTTP(S) origin. No DNS, path prefixes, implicit ports, default route or upstream retry to a different destination.

**Destination review.** Fill the independent [version 2 review](../configs/primary-standby-reviewed-destinations.example.json) from the actual public, WireGuard and LAN paths for **both** mode owners. For a translated path record the literal IP that reaches the Shim and retain the external mapping as evidence. Each path declares both `http` and `tls` arrays; an empty array means that protocol is unused on the path. Both LAN arrays may be empty only after confirming there is no LAN path. Each owner needs at least one WG destination and both server roles overall. Include the public VIP on the same public role or roles for both owners. The template shows TLS on the public VIP and HTTP on WG as an example of the shape; it does not prescribe production listener assignments.

A node can bind the VIP, its own inventory addresses, and declared non-identity addresses. WG destinations must be declared non-identity addresses. An address listed for only one protocol is bound only on that port. Repeating an address inside a single array is an error; the same protocol and IP on more than one ingress path is one socket. IPv4 and IPv6 are independent; IPv6 sockets are IPv6-only. Wildcard, loopback address ranges, IPv4-mapped IPv6, link-local, multicast, CIDR and DNS names are not accepted as serving destinations. Address selection does not change ACL policy or replace external routing and firewall rules: a socket bound to an IP is not an interface or source ACL.

For IPv4 applications that already call the local business ports, version 3 requires an explicit `loopback` object on each owner, for example `"loopback": {"http": true, "tls": false}`. Each true flag adds only 127.0.0.1 on that business port. It does not grant caller access, replace a required network listener, or authorize a standby without the VIP. Version 2 keeps its original sockets.

Existing inventories without `non_identity_addresses` still parse. The original flat `wireguard`, `lan` and `public` review arrays still work only when all supplied destinations equal `service_ip`; both serving sockets then bind just that IP. Use version 2 for different VIP/WG destinations. Do not copy the VIP into the review to make a distinct address pass.

**Start or preflight.** Package the matching launcher and binary. Pin the service command to `scripts/start-shim --primary-standby` or select it with `SHIM_INGRESS_IMPLEMENTATION=primary-standby`. Supply private, reviewed configuration:

- Absolute paths in `SHIM_PRIMARY_STANDBY_CONFIG` and `SHIM_PRIMARY_STANDBY_REVIEWED_DESTINATIONS_PATH`. Set `SHIM_PRIMARY_STANDBY_NODE` and `SHIM_PRIMARY_STANDBY_MODE` as in the table.
- Absolute `SHIM_RULES_PATH`, `SHIM_INGRESS_CALLERS_PATH`, `SHIM_TLS_CERT`, `SHIM_TLS_KEY`, `SHIM_BINDING_KEY_FILE` and the trusted `SHIM_BINDING_TENANT`. The certificate must cover the names or IPs the TLS clients verify.
- Absolute `SHIM_LEDGER_DIR` and, when enabled, `SHIM_FAILURE_LOG_DIR` and `SHIM_HISTORY_DIR`. Use strict-local history, unique stable node IDs and the keys for the chosen history identity mode. Stage uses separate state and credentials. Do not publish its ports through NAT, proxies or tunnels.
- Remove generic bind/port overrides, legacy launcher settings, ambient upstream and peer settings.

`scripts/start-shim --check-primary-standby` validates both owners' review, prints the selected mode's bind plan and checks the rules, caller registry, binding key and TLS keypair. It opens no sockets. It cannot prove review completeness, local or external IP ownership, backend reachability, effective ACLs or state migration. Use the serving mode for the node whose intended addresses you want printed. A stage start can run before destination review; a stage preflight still requires it.

A serving start requires the VIP, an exclusive identity for the selected node, and each reviewed local destination on up interfaces, with a unique local assignment for each. Any local peer identity, including on a down interface, prevents serving. The process reserves the entire socket set before listening, checks locality again before serving, and fails as a unit on a conflict. Connections and per-source TLS quotas are shared across destinations of the same protocol. Topology and the review are pinned until a controlled restart. Model rules, caller policy and the shared certificate keep their existing validated reload behavior; rejected updates retain the last valid snapshot.

**External contract and drain.** An external authority must enforce exclusive VIP ownership through partitions, reboots and supervision, and fence the old writer and its restart path before any new owner starts. Public, WG and LAN paths must route to the current owner; a locally configured shared WG address cannot prove this. Preserve reviewed ingress and direct egress controls. The process checks its pinned plan against up interfaces about once a second; if it detects loss of the anchor, identity or required destination, it closes all business listeners to new work, drains admitted requests, and exits with an error. It does not reopen if the address returns. Polling does not replace fencing or establish a zero-time transfer. On SIGTERM the gateway likewise stops admission and drains HTTP/TLS, including SSE already in progress. There is no listener-driven replay or failover.

**Maintenance handoff and rollback.** Verify the destination in loopback stage, then stop stage before the handoff. Pause new admissions and retries upstream, including new requests on reused connections. Keep all paths and the VIP on the old owner while requests, SSE, ledger and history finish. Stop and fence the process and its restart path; transfer authoritative post-drain state as required before granting the VIP. Assign and route the public VIP and steer the reviewed WG/LAN paths to the new owner. Start the explicit serving mode, verify each address/protocol, ACLs and history continuity, then reopen admissions. If a check fails keep admissions closed. Rollback uses the same sequence in reverse; do not restart against stale state or move a live TCP connection by moving its IP.

**Offline verification.** Build both the normal gateway and the Rust test executable. Run from the repository root:

```sh
cargo test --workspace --locked --offline
cargo build --bin tokmo-gateway --locked --offline
RUST_SHIM_TEST_BINARY="$(cargo test --bin tokmo-gateway --locked --offline --no-run --message-format=json |
  python3 -c 'import json,sys; print(next(x["executable"] for x in map(json.loads,sys.stdin) if x["reason"]=="compiler-artifact" and x["target"]["name"]=="tokmo-gateway" and x["executable"]))')"
RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway" RUST_SHIM_TEST_BINARY="$RUST_SHIM_TEST_BINARY" \
  python3 tests/test_primary_standby.py -v
```

The serving tests perform real IPv4/IPv6 HTTP and TLS exchanges on loopback, simulate the up-interface inventories for A2 → A1 → A2, and exercise missing ownership, a late bind failure and restart, rule reload and SSE drain. The synthetic inventory and loopback backend proxy exist only in the Rust test build. These tests do not move an IP or verify production routing or fencing.

For the Rust usage writer, shim_ledger_pending_records counts submitted records that are still being queued or appended. After stopping new admissions and draining connections and handlers, require zero pending and reconcile the written, dropped and write-error counters with the ledger. Zero alone does not prove successful writes, a disk sync, or that another request cannot submit a record. Older binaries that omit this metric have unknown pending state, not zero.
The primary/standby HTTP listener on exactly 127.0.0.1 accepts the existing Keepalived GET `/shim_health` from a loopback TCP peer without model credentials. The response reports that the ingress is accepting requests, not upstream model health. It does not publish metrics on that port. The network-facing plain HTTP listeners do not register this probe.

For the existing 61/62 Keepalived pair, see the [cold-start and maintenance candidate](keepalived-cold-start.md). The optional unit override waits without business listeners and gives Keepalived a private standby check. Once the VIP is local, only a serving process with healthy business HTTP can pass.
