# Rolling upgrades of a local history domain

## Encrypted reasoning IDs

Upgrade the independent local authority once using its existing directory, keys,
owner, socket and **serve** mode. Use an authority maintenance window that protects
stored conversations and in-flight commits. Do not initialize a new generation.
The original hello, history schema and reasoning envelope remain compatible. A
gateway-only rollout can go first but uses just its in-memory ID cache until it
detects the new authority. Later gateway releases can share the running authority.

1. Check shim_reasoning_shared_index_enabled=1 on both new gateway slots. Keep the
   keyring and caller policy aligned. Leave the local authority running during the switch.
2. On synthetic inline data, issue on A and observe shared_written. Omit the ID on B,
   verify the restored item and shared_hit, then test an incorrect explicit ID (400).
   HTTP 200 alone can mean a continuation on visible messages only. Check the replay
   counters foreign_skipped and unrestored_skipped separately from decrypt success.
   Use tests/fixtures/responses_shared_item_ids.py --stress for an isolated run.
   It checks immediate handoff, restart, a mixed transcript, and writer contention.
3. Switch only new connections. Observe the item_id counters, drain old connections and
   allow queued writes to finish. On rollback, older gateways still accept complete
   reasoning items. An old gateway cannot consult the new index. Preserve the original
   database, sidecar and keyring. This index is local to one history authority.

## Service and storage lifecycle

Install the history daemon at a root-controlled path independent of the gateway release, and install the two systemd templates from deploy/systemd. Choose distinct instance names (for example unified and binding) for separate identity domains. Each /etc/shim/history-authority/INSTANCE.env contains only SHIM_HISTORY_NODE, SHIM_HISTORY_IDENTITY, SHIM_HISTORY_CLUSTER_KEY_FILE and, for signed identity, SHIM_HISTORY_IDENTITY_KEY_FILE. Use the same key files as the gateway; do not put secrets in the environment file. Use a root-owned private environment file. Never override the database or socket location there. The gateway and authority must run as the same dedicated service user. Confirm the data directory is on persistent local storage with free space.

For the first installation only, explicitly start tokmo-history-init@INSTANCE.service. The init command refuses even an empty preexisting history directory. A failure discovering an existing generation is not an instruction to delete it. Do not enable the init service. Start and enable tokmo-history@INSTANCE.service and verify the gateway authenticates before giving it traffic. No gateway start/restart should transitively restart the writer. In particular do not add PartOf= for the gateway. If the existing disk or generation disappears, stop rollout and restore the correct data rather than running init.

Set SHIM_HISTORY_AUTHORITY_SOCKET=/run/shim-history-INSTANCE/history.sock on BOTH gateway slots. Keep owner, model bindings, tenant, trust scopes, identity mode and keys stable. Test create on A → resume on B → resume on A, cross-scope rejection, and an SSE started before the redirect. Keep both slots live until old transports and writer queues drain. The first installation may leave existing sessions in the old store; never overwrite it. After installation only roll back to an authority-compatible gateway for stateful requests. A TCP selector alone cannot make old keepalive connections understand new IDs. The socket and database are local: moving a VIP or redirecting requests to another host does not move histories. Prove cross-host continuation separately or leave the stateful endpoint on its owner.

Usage records: compatible generations can share the local daily ledger with a per-record bounded lock in the background writer. During migration from a version that immediately fails on contention, keep generation paths separate and check the downstream consumer reads each file exactly once. Verify pending drains and no increments in drop/write-error counters. Failure archives and failure reasons each require a dedicated writer directory per simultaneous process. Sum configured limits of all writable directories plus retained files and reserve before starting a slot; never count only currently written bytes of an active writer. Do not unlink locks or point two rotating writers at one directory.

Media worker: gateway-only updates reuse the same independently running worker/socket. Its job spool and durable media cache each have a single writer. To replace that worker, route new jobs to a tested worker with its own private spool/cache, allow previously submitted jobs/results to finish on their original socket, and count both cache allocations against the node limit. To reuse an existing warm disk cache, transfer exclusive ownership only after old tasks, cache writes and consumers drain; file copying a live SQLite cache is not a handoff. If sufficient capacity or an independent socket is unavailable, keep using the working worker until a safe handoff is prepared.
