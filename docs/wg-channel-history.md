# Fresh local Responses history on a shared WireGuard ingress

This opt-in adds local Responses history for DeepSeek V4.1 Flash (Dynamo binding) and Kimi K3.1 Pro (Router binding). A WG socket peer admits traffic under the existing plain-source policy; it does not identify a channel. Only an enrolled, unambiguous Authorization bearer on the exact reviewed source row gets a stable history partition. Unknown/absent bearers remain stateless. Media scope, caller admission, ledger attribution and any separately reviewed prefix-cache compatibility stay as before.

**New generation only.** A missing previous_response_id plus omitted store defaults to persistent storage for an enrolled channel; explicit true also stores. The gateway expands references and persists successful terminal responses in SQLite before delivering the final result/terminal SSE event. The backend receives store=false and no previous ID. With explicit false the caller can use an authorized parent but the new turn is not saved. Another channel, another model, a foreign owner or an absent turn receives 404 before inference. GLM keeps full-input stateless replay; explicit true is rejected. This applies to WG source grants, not to unrelated listeners or private backend APIs.

## Candidate configuration

1. Obtain separate high-entropy bearer tokens under exclusive control of each channel, or have their owner attest to existing exclusive tokens. Enroll only SHA-256 of the exact bearer token bytes (not the Authorization scheme); no endpoint, prompt, source, client-provided identity header or shared API key substitutes for this. Tokens must be 32–512 visible ASCII bytes, with no commas or spaces. Ambiguous credential slots or an Authorization header nominated by Connection cannot grant history. Never give two channels a common token. A token shared by end users within a channel does not isolate those users.
2. Add the reviewed map of stable channel labels to digest lists on the exact plain source row, as in **configs/wg-history-source-review.example.json**. The candidate generator accepts the map in its plain-source review. The runtime rejects duplicate digests and overlap with normal caller keys; the generator also checks held caller digests. Source/model/path ACLs still apply. Rotate keys by assigning new exclusive digests to the same permanent label and removing the revoked digests. Do not recycle a source-row or channel label for another principal in the same generation.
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

Use a fresh durable history key; keep the active binding key, deployment tenant, source/channel labels, binding namespace/profile/version/ID, owner, and history key stable across restarts. Do not set either peer environment variable. The existing process-wide history service uses this selected generation: this is not a second writer added alongside a legacy history DB. The first run creates a private directory and owner marker; restart requires that marker and the same owner, and an exclusive writer lock is held for the process lifetime. An existing unmarked directory is rejected before opening SQLite. No migration, import, old-history read, cleanup or deletion is needed. In this generation **all Python-era IDs are invalid**, even if the caller recognizes the ID. Ordinary retention/capacity limits still apply to newly saved turns. There is no cross-node replication or automatic history failover.

The deployment prerequisite is a per-channel credential and a confirmed exclusive local writer with durable state. If unavailable, leave this opt-in disabled; explicit store=true on the WG source-only path must fail. Rollback: stop routing new history traffic, drain the writer, remove the new history grants and opt-in together, and retain the new directory intact. Resuming its IDs requires the same generation and keys. Never start the older binary against the new configuration (an older parser can ignore new fields); a stateless rollback does not provide continuity.

## Offline acceptance

With a locally built gateway in RUST_SHIM_BINARY, run **python -m pytest -q tests/test_wg_responses_store.py**. It uses real plain HTTP, two independent synthetic channel credentials and a synthetic loopback inference backend. It checks SQLite rows and parents after a process restart, resumed upstream inputs/outputs, credential rotation, cross-channel/model denial, old IDs, SSE completion, no-write continuations, stateless GLM, refusal to open an old directory and exclusive writer fencing. No host network or live service changes.
