# Responses cutover without legacy issuance records

**Clients that opt in to full-history replay and have verified it works can move without a legacy mapping.** The client starts a new root on the candidate: it omits `previous_response_id` and resends the full conversation in `input`, including tool calls and results. Only clients that require transparent continuation with old IDs need the original authenticated route and history owners. If those clients cannot be routed separately, keep their shared endpoint on the original route, including first turns. Do not import unattributed roots: on 61/62, DeepSeek has a fixed binding scope, and Kimi K3.1 scopes encode old edge principals rather than new channel names. See the [production ownership evidence](../responses-history-cutover-20261206.md). Other APIs can move independently where a trusted layer can distinguish them; a service-IP move, L4 load balancer or DNS change cannot split Responses requests on a shared endpoint.

Current ordinary Responses histories use [capacity-based retention](../response-history.md). Waiting does not retire these roots. In a snapshot, their indexed `expires` value is a Unix microsecond access stamp and the seconds-based checker counts them as live. Continue using the same authority or hand off the complete state.

For legacy deployments:

1. **Wait for expiry (legacy TTL-only databases).** Agree a maintenance window; stop admissions that can create or extend old roots, drain JSON/SSE through their final history commits, then fence both old writers and their restart paths. Without a split this can require a Responses outage. Waiting 24 hours while the original path still accepts writes is not a drain: each stored continuation renews its root. Use the snapshot preflight below after the last possible write. If service must continue, keep the existing path until the second option is available.
2. **Leave old roots where they are; change who issues new ones.** Use an authenticated L7 upstream that already has the original caller context, or a separately reviewed, authenticated selector in front of both paths. Neither exists solely by enabling the [primary/standby candidate](../primary-standby.md). The selector chooses an **issuer/authority**, never the caller entitled to a history. The existing edge and selected owner still perform the original authentication and model/scope/expiry checks. No history is copied or re-scoped in this design.

## Conditions before the first split request

- Inventory all Responses forms, canonical models, aliases, native IDs, listeners and eligible callers. Prove coverage for the whole path to be split. An explicitly isolated opt-in endpoint for fresh conversations can be reviewed separately; clients would need to start a new root there. The separate legacy `kimi-k3` path and native IDs are not accounted for by the two Rust shards. Do not silently convert an existing continuation to full input or a fresh root.
- Inspect a bounded, unambiguous request **after authentication**; preserve the body and accepted streaming semantics. Reject malformed or duplicate routing fields before dispatch. An admitted first turn has no history reference; `store:false` with a parent is still a continuation. Account for alternate selectors (e.g. `conversation` or `previous_input_messages`); unsupported forms must never be classified as fresh. If that would break an existing supported client, keep the original path intact until it has a compatible route.
- Prove **one** of these classification contracts. (a) Permanently disjoint, fully inventoried issuer namespaces: reserve a fresh candidate epoch that no existing, native, rollback or standby writer can issue. Validate the complete ID grammar; the candidate cannot just reuse `test61`/`test62`. An issuer label selects an authority, not a caller or necessarily a physical node. (b) A trusted, durable registry positively identifies the sole authority for each continuable ID (or every descendant of an unambiguous registered root). Register at issuance, before any ID is exposed, including SSE; a failed reservation cannot produce a usable ID. Establish old routing entries from independent **authority** evidence, not caller claims. A registry of *only* new IDs is insufficient: absence never implies legacy. Collisions, missing coverage or uncertainty before activation mean hold the whole path. A client header, IP, model, session hint or guessed prefix is not a registry.
- Preserve the original authentication boundary end to end. The old TLS edge must receive the original acceptable credential/context; for private HTTP the credential or original direct-peer boundary must still mean the same principal. Proxying anonymous clients behind one selector IP changes that identity. A new channel credential, a copied scope, a guessed caller name, a signer you add to the selector or a shared service bearer cannot synthesize the old credential. Do not forward customer-supplied internal identity headers. If either side cannot authenticate its requests using its intended trust boundary, do not enable the split.
- Fence one writer **per root**, including old peer-owned roots, retries, restarts and rollback. Give the new issuer its own state and stable channel identity. Store the active routing epoch durably; a selector restart must not return to pre-split defaults. One external service address can have only one active owner; route via the authorized upstream, not via node-to-node fallback. The selector must not reserve a second writer merely because the first timed out.

| Once the split is active | Only permitted outcome |
| --- | --- |
| Authenticated first turn, supported form/model | New issuer and its verified channel. No dispatch if new admissions are paused. |
| Positive old issuer/registry match | Original edge with original auth and unchanged ID; old owner alone may read/extend. Missing old auth: deny. |
| Positive new issuer/registry match | Current authoritative new store with channel auth; exact ID and scope checks still apply. |
| Unknown, expired, unauthorized, ambiguous, registry unavailable, no unique writer, or timeout after dispatch | Fail closed. Return the selected owner's denial/error, or reject before dispatch. Never probe both stores, retry at the other owner, dual-write, or rewrite the ID. |

For rollback, pause first turns and retries, drain in-flight SSE/JSON, and continue routing each existing root to its sole authoritative writer. If this cannot be maintained, stop admissions. Restoring an old route table or snapshot after a new root was issued can lose accepted writes. Retire the old route only after **all** covered history authorities have cleared their own retirement gates; an old native backend needs its own evidence.

## Offline acceptance

From the checkout, with Python 3 and SQLite 3.37+:

~~~sh
python3 -B -m unittest discover -v -s docs/history
~~~

[test_routes.py](test_routes.py) is an in-memory design contract with separate original and channel credentials and an attempt recorder. It checks whole-route hold, both positive classification schemes, first turns and continuations (including `store:false`), credential loss, scope denial, no cross-owner retry, missing or conflicting registrations, duplicate writers, and rollback after new issuance. [test_remaining_roots.py](test_remaining_roots.py) exercises the preflight on disposable SQLite files. Neither test connects to a host. For the existing real gateway scope/404 regression, run `python3 -B tests/fixtures/history_cutover_smoke.py target/debug/tokmo-gateway` with a locally built binary; its migration is synthetic and is not the remediation proposed here.

Passing the model is not evidence that a deployed selector exists. Before a split, replay the same cases end to end on an isolated candidate with the actual upstream and credentials issued for the drill. Verify original TLS/private identity, exact backend attempt counts, negative cross-caller/model lookups, duplicate-field rejection, and JSON/SSE first turns, branches and terminal events. Exercise registry loss before an ID is emitted, loss of a writer after dispatch, and restart/rollback after the new issuer has accepted a continuation. Require a fenced writer and an intact last committed turn; if any of those cannot be demonstrated, keep the entire original path.

## Remaining-root preflight (detached backups only)

An operator must independently verify the capture identity for **both** old shard volumes, writer fencing, final commit/drain time and a consistent SQLite Backup API capture. Supply the standalone, restored rollback-journal-format backups in a private operator-owned directory (0700), as `test61.snapshot.sqlite3` and `test62.snapshot.sqlite3` (0600 or 0400). Do not point at a running store, rename live files or strip WAL/journal sidecars. Missing production snapshots are **unknown**, not empty. No production snapshots were taken for this work.

~~~sh
python3 -B docs/history/remaining_roots.py /private/offline-history-backups
~~~

[remaining_roots.py](remaining_roots.py) checks both supported schemas, then queries only the expiry column across **all models and scopes** at one local UTC epoch cutoff. It neither queries turns nor returns IDs, scopes, model names or bodies. It opens the backups read-only and immutable, refuses sidecars, a gateway lock directory, non-private files and malformed expiry/schema, and uses an SQLite authorizer on the aggregate. The result is a per-shard count; no migration, cleanup, writer lock or network access is performed.

| Exit | Meaning and next action |
| ---: | --- |
| 0 | Zero unexpired roots in **both supplied snapshots** at the cutoff. Not a release approval. |
| 1 | At least one unexpired root. Keep the old authority; do not delete, translate or reassign roots. |
| 2 | Missing, unreadable, changed, unsupported or ambiguous input. No expiry conclusion. |

The local clock must be trusted and agree with both issuers; wait out clock uncertainty. Filenames and distinct inodes cannot prove provenance, freshness or that two different copies actually came from different shards. A count is not a backup integrity test or a fence. If either writer might have committed since capture, repeat the drain and both captures. Even a verified zero for these two stores says nothing about native/other owners, live streams or the candidate’s readiness to issue new roots.
