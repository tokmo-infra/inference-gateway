# Responses history cutover evidence — 2026-12-06

**Hold existing Responses continuations on their authorized path.** The delegated production path has live Rust-owned DeepSeek and Kimi K3.1 history on both nodes. The unified candidate changes the authorization scope and removes peer lookup. Copying the SQLite files or preserving node names and keys does not make existing IDs usable by the new callers. No production root-to-channel mapping was established in this review.

## What was observed on 61 and 62

On December 6, 2026, both the Python HTTP unit (`llm-shim`) and the Python TLS unit (`llm-shim-tls`) used the delegated model rules. Both routed the four delegated canonical models to port 18080 on their **own** node. The running `llm-shim-ds41-run003` process was `tokmo-gateway` on each. Its open file descriptors included `/var/lib/shim-ds41-run003/history/responses.sqlite3` and `responses.lock`. The directory name alone would not identify the writer. The gateway executable SHA-256 was `51a7f2192c7dddbcad7829a139aa5c674d4af9f65a6a517c778c252de6d29d23` on both; the deployed edge delegation helper matched the archived helper (`git show 67304bf:deploy/legacy_edge/delegation.py`) on both edges of both nodes.

History was enabled, identity mode was signed, placement was `local`, and the nodes were `test61` and `test62` with reciprocal peer configuration. Both had a binding tenant configured and no unified caller registry configured. Local placement prefers the ingress node for new roots; peer access to the owning shard is not replication. The unified candidate requires `strict-local` placement.

| Canonical model | Observed production binding | Unexpired roots / distinct stored scopes on 61 | On 62 |
| --- | --- | ---: | ---: |
| `deepseek-v4.1-flash-1017` (also both DeepSeek route aliases) | Dynamo, Shim/shared history, fixed binding tenant; no per-caller history requirement | 10 / 1 | 99 / 1 |
| `kimi-k3.1-pro` | Router, Shim/shared history, `history_require_identity=true` | 13 / 2 | 5 / 2 |
| `glm-5.3`, `glm-5.3-flash` | Both explicitly stateless | 0 | 0 |

The inventory was a read-only aggregate at **11:18:24 UTC** (19:18:24 Shanghai), not a drained snapshot. The query counted unexpired session rows and distinct scopes grouped by model, with SQLite opened in read-only, query-only mode; its authorizer restricted row reads to `sessions.model`, `scope` and `expires`. No root, turn, individual scope, request/response body, customer log or key material was returned. The counts are per shard; scopes are neither customer counts nor proof of caller ownership. No requests were sent to either production gateway, and no production state was changed.

`kimi-k3` is a separate legacy edge route, not an alias for delegated `kimi-k3.1-pro`. Its backend history was not inspected. Native backend IDs, older deployments and non-Responses APIs are outside these counts and outside the Rust importer’s scope.

## Why the scopes do not carry over

- **DeepSeek:** the old binding authenticates a deployment tenant. A stored scope can cover independent callers. A root ID, possession of a turn ID, shard, timestamp, model, or single observed scope is insufficient to select a destination channel.
- **Kimi K3.1:** the old binding combines the fixed binding scope with a verified, opaque edge principal. TLS signs the authenticated caller; private HTTP uses the presented credential, or the direct peer address when anonymous. A shared credential or NAT address may represent multiple users. Even a distinct signed scope is not a reversible New API channel name.
- **Unified Rust:** [channel identity](../crates/gateway/src/transport/ingress.rs) derives the tenant from the deployment and authenticated caller name. [Binding](../crates/gateway/src/backends/mod.rs) adds namespace, profile, version and binding ID (or model); [history](../crates/gateway/src/history/mod.rs) applies the cluster key and checks the exact turn, model, scope and expiry. The [request handler](../crates/gateway/src/transport/mod.rs) selects this path even when valid old proof headers are present. Neither a matching ID prefix nor an old signed header authorizes fallback on a miss.

## Offline regression

From the checkout, with cached dependencies and OpenSSL available:

~~~sh
cargo build --offline --locked --bin tokmo-gateway
python3 -B tests/fixtures/history_cutover_smoke.py target/debug/tokmo-gateway
~~~

The [fixture](../tests/fixtures/history_cutover_smoke.py) accepts only a local binary and creates temporary stores, keys, rules and a loopback backend. A missing binary, disabled assertions or a failed expectation yields a nonzero exit status. The Rust-enabled pytest job runs the same rehearsal via [test_history_cutover.py](../tests/test_history_cutover.py).

**Observed offline:** two synthetic callers issued roots through both legacy bindings. After a drained restart on the **same node and database**, with unchanged deployment, bindings and keys, neither channel could resume any old root (404, no upstream call). A batch with a bad second mapping rolled back. Using the fixture’s independent issuance record, the [importer](../deploy/history/migrate.py) copied only the two selected roots to a stopped second store. The intended channel resumed the exact old IDs and replayed their markers; the other channel, unmapped roots and native IDs failed closed. New roots had the destination node prefix; continuations kept their original root and prefix. The new regression passed locally, as did the existing [Kimi two-node JSON/SSE peer regression](../tests/fixtures/kimi_history_smoke.py). These tests exercise the checkout in both ingress modes, not the deployed binary or real customer traffic.

## Release conditions still outstanding

1. For a transfer, establish an independently audited binding from **each entire root** (including branches) to exactly one authenticated destination channel with access to that model. The importer trusts the operator’s manifest: a nonempty `evidence` string is not verification. Do not assign all DeepSeek roots to one channel, infer a Kimi channel from a digest, or migrate ambiguous roots. Keep continuations on an independently authorized compatibility route, or require the client to replay full input. Do not send an authorization miss to a weaker owner.
2. Drain both old writers and in-flight completions; take consistent SQLite backups of both shards and the destination. A free `responses.lock` between requests does not prove the writer stopped. Reconcile coverage against both drained snapshots, including unmapped unexpired roots; a successful partial import is not fleet readiness. If retiring through expiry instead, verify no unexpired roots on either shard after the final write; successful stored continuations renew the 24-hour TTL.
3. In an isolated restore, prove exact old-ID resume, wrong-channel rejection, and routing to exactly one writer per root, including after rollback. A moved root still embeds the old owner; the prefix alone cannot route a mixture of moved and unmoved roots. Once a destination accepts writes, preserve its current authority through rollback. No production migration, routing change, key comparison or rollback drill was performed.
