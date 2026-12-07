# Fresh local Responses history on a shared WireGuard ingress

This opt-in adds local Responses history for DeepSeek V4.1 Flash (Dynamo binding) and Kimi K3.1 Pro (Router binding). A WG socket peer admits traffic under the existing plain-source policy; it does not identify a channel. Only an enrolled, unambiguous Authorization bearer on a source explicitly approved for that credential gets a stable history partition. Unknown/absent bearers remain stateless. Media scope, caller admission, ledger attribution and any separately reviewed prefix-cache compatibility stay as before.

**New generation only.** A missing previous_response_id plus omitted store defaults to persistent storage for an enrolled channel; explicit true also stores. The gateway expands references and persists successful terminal responses in SQLite before delivering the final result/terminal SSE event. The backend receives store=false and no previous ID. With explicit false the caller can use an authorized parent but the new turn is not saved. Another channel, another model, a foreign owner or an absent turn receives 404 before inference. GLM keeps full-input stateless replay; explicit true is rejected. This applies to WG source grants, not to unrelated listeners or private backend APIs.

## Legacy Python partitioning on production WG sources

An explicitly reviewed plain-source row may set `wg_python_history_compat: true` instead of enrolling channel keys. For fresh DeepSeek and Kimi Responses the first nonempty Authorization, X-Tokmo-Caller-Key or X-Api-Key field selects the history partition, in that order, using its entire value. Without a credential the direct canonical socket peer selects the partition. Two credentialless requests from the same peer share that partition, as at the old edge; this is not end-user authentication. A credential can resume across separately enabled WG peers. Forwarded IPs and client-supplied history headers do not determine the partition. This does not import old IDs or change TLS admission, media scope, prefix caching, or GLM storage. Leave the option absent on the stateless test source. Do not mix it with enrolled grants on the same source.

## Candidate configuration

1. Obtain separate high-entropy bearer tokens under exclusive control of each channel, or have their owner attest to existing exclusive tokens. Enroll only SHA-256 of the exact bearer token bytes (not the Authorization scheme); no endpoint, prompt, source, client-provided identity header or shared API key substitutes for this. Tokens must be 32–512 visible ASCII bytes, with no commas or spaces. Ambiguous credential slots or an Authorization header nominated by Connection cannot grant history. Never give two channels a common token. A token shared by end users within a channel does not isolate those users.
2. Choose a row-local or shared grant (see below) in the candidate generator's `--plain-source-review` input. The runtime rejects duplicate digests and overlap with normal caller keys; the generator also checks held caller digests. Source/model/path ACLs still apply. Rotate keys by assigning new exclusive digests to the same permanent label and removing the revoked digests. Do not recycle a source-row or channel label for another principal in the same generation.
3. Configure DS and K3.1 Responses bindings with responses_history=shim and history_store=shared (the existing name for the persistent Shim store). For K3.1 use history_require_identity=true; no Python signer is involved in the WG channel path. Keep GLM stateless. Choose a new owner (wgnew prefix, lowercase alphanumeric, maximum 16 characters) and a **nonexistent absolute directory under a private, trusted local parent** on durable storage. Never point this mode at the old Python database. Only one gateway may own the directory.

Example environment (paths are placeholders; no production credentials are included):

~~~sh
SHIM_WG_HISTORY_ENABLE=1
SHIM_HISTORY_ENABLE=1
SHIM_HISTORY_DIR=/private/example/wg-responses-generation-1
SHIM_HISTORY_NODE=wgnewone
SHIM_HISTORY_PLACEMENT=strict-local
SHIM_HISTORY_IDENTITY=bearer
SHIM_HISTORY_MODELS=deepseek-v4.1-flash-1017,kimi-k3.1-pro
SHIM_HISTORY_CLUSTER_KEY_FILE=/private/example/new-history.key
~~~

**Choose the grant by who owns the credential.** For one source, keep `wg_history_channels` inside its caller row as in [the row-local example](../configs/wg-history-source-review.example.json). Two rows with the same label still own separate histories.

For one New API channel using two tunnels, use [the shared-channel review example](../configs/wg-history-shared-source-review.example.json). Its top-level `wg_history_shared_channels` entry names one stable channel, its exclusive bearer digest(s), and exactly two distinct IP literals. Each must match a separately approved plain source row with Responses access. Record evidence of both peer approvals and exclusive credential custody in the private review. The generator omits the evidence from the runtime file. Both peers must present the same enrolled credential (or an explicitly enrolled rotation key). A tunnel address, caller-supplied label, forwarded address or history ID alone grants no access. Sharing is optional and off by default.

A shared partition uses the deployment, global channel label and model binding; only the authorization check depends on the peer. Removing a peer revokes its shared history access on subsequent requests under the new policy, while its ordinary source ACL still applies. A row-local partition, even with the same label, is separate. Moving a digest from a local grant to a shared grant starts new shared roots; it does not reassign, import or delete the old rows. Do not enroll a general service-wide bearer if multiple independent channels can present it.

Use a fresh durable history key; keep the active binding key, deployment tenant, source/channel labels, binding namespace/profile/version/ID, owner, and history key stable across restarts. Do not set either peer environment variable. The existing process-wide history service uses this selected generation: this is not a second writer added alongside a legacy history DB. The first run creates a private directory and owner marker; restart requires that marker and the same owner, and an exclusive writer lock is held for the process lifetime. An existing unmarked directory is rejected before opening SQLite. No migration, import, old-history read, cleanup or deletion is needed. In this generation **all Python-era IDs are invalid**, even if the caller recognizes the ID. Ordinary retention/capacity limits still apply to newly saved turns. There is no cross-node replication or automatic history failover.

The deployment prerequisite is a per-channel credential and a confirmed exclusive local writer with durable state. If unavailable, leave this opt-in disabled; explicit store=true on the WG source-only path must fail. Rollback: stop routing new history traffic, drain the writer, remove the new history grants and opt-in together, and retain the new directory intact. Resuming its IDs requires the same generation and keys. Never start the older binary against the new configuration (an older parser can ignore new fields); a stateless rollback does not provide continuity.

## Offline acceptance

With a locally built gateway in RUST_SHIM_BINARY, run **python -m pytest -q tests/test_wg_responses_store.py**. It uses real plain HTTP, two independent synthetic channel credentials and a synthetic loopback inference backend. It checks SQLite rows and parents after a process restart, resumed upstream inputs/outputs, credential rotation, cross-channel/model denial, old IDs, SSE completion, no-write continuations, stateless GLM, refusal to open an old directory and exclusive writer fencing. No host network or live service changes.

Also set `RUST_SHIM_TEST_BINARY` to the executable for `src/main.rs` listed by `cargo test --locked --offline --no-run`. Run `python -m pytest -q tests/test_wg_shared_channel.py tests/test_prepare_plain_source_review.py`. The shared-channel test uses real TCP sources 127.0.0.1 and ::1 on the same gateway; only the inventory and inference origin are synthetic. It checks DS and K3.1 roots, cross-peer continuation, process death/restart, SQLite ancestry, and denials before inference, including a correct bearer from a revoked peer. This is tunnel-source continuity to the same local writer, not replication or a gateway-host failover test.
