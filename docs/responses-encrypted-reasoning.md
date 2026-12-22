# Responses encrypted reasoning

With a keyring mounted, all authorized Responses bindings support inline reasoning by default. To block issuance and restore on a model, set responses_encrypted_reasoning=false on its resolved backend binding in the hot rules file. Remove the field to restore access. Aliases share this policy; ordinary requests do not change. Encrypted requests never use backend history. Only include: ["reasoning.encrypted_content"] requests a new token, and only if the backend produces reasoning text. This adds an opaque continuation field, not end-to-end encryption or redaction of other output fields. New JSON and SSE items have no time-based expiry. The client carries the encrypted items; they do not occupy stored Responses history. Restoring hidden reasoning requires the original item ID, an authorized scope and a retained key. A request can also continue on its visible input alone.

## Request contract

Return the complete reasoning item on every turn. An explicit ID takes priority.
Empty, null or incorrect local IDs are rejected. When the field is absent the gateway
first checks its 32,768-entry memory cache, then the local history authority's
shared index if available. The gateway authenticates every recovered ID with
the original token, model and configured scope before using it.

| Replay condition | Action |
| --- | --- |
| Original ID present or recovered | Validate normally. A matching digest alone grants no access. |
| Local item with an omitted ID and no known mapping | Skip this item if visible input remains. Otherwise return 400 on the original input[i].id. |
| Another provider’s opaque record | Skip this item if visible input remains. Otherwise return 400 on input. |
| Shared lookup temporarily unavailable after activation | Continue on visible input. Without visible input, 503 reasoning_index_unavailable, Retry-After: 1. |
| Incorrect ID, unauthorized scope or invalid token | 400 on input.encrypted_content for authentication failure. Restore the correct item, credentials and model. |

### Shared ID index and rolling upgrades

With a keyring and a local Unix history authority, the gateway negotiates support
at startup and retries every 30 seconds until available. An old authority or
inline history configuration keeps the memory-only path. The authority stores
a SHA-256 digest and original item ID per mapping in reasoning.sqlite3, alongside
one quota record. The client keeps the ciphertext. The two local stores split
the default 36 GiB budget into 32 GiB for Responses (including 1 GiB for journal
overhead) and 4 GiB for ID recovery (including 256 MiB for WAL and overhead on
the standard 4 KiB page layout). Files grow on demand. The 32 GiB diagnostics
pool is separate. With a custom total, the index receives up to one eighth of it,
capped at 4 GiB. Small or nonstandard databases reserve more room for journals.
On initial adoption a large legacy history can reduce or disable the index. The
authority remembers the granted budget across restarts. Gateway workers use the
local socket and need no direct filesystem access.

Issuance and verified replay enqueue writes without waiting for disk. The queue
holds 4,096 updates; the writer batches up to 128 and coalesces hot touches for
five minutes. The authority has separate index reader and writer connections.
An independent task checks page counters once per second when idle. At 80% live
data page use it aims to free 20% of the index data budget. Each transaction
deletes at most 128 mappings in least recently refreshed order by rowid. Inserts
and authenticated refreshes move to the tail, past the current pass boundary.
If the writer is busy, cleanup yields. The task releases its lock before waiting
40 ms between batches (10 ms at 90% use). Free pages stay available for reuse.
Lookup is read-only, with up to 128 IDs per RPC and 150 ms cumulative wait
budget per request. When another slot may still be publishing a new item, only
missed keys are rechecked after 2, 5, 12 and 25 ms. All batches share this schedule
within the same 150 ms. The explicit-ID, memory-hit and ordinary request paths do not
wait for index I/O. Gateway shutdown allows two seconds for queued writes after
requests drain. A crash before commit, overload, eviction or switching hosts can
still require the original ID. A complete authenticated replay repopulates the
index even for an older issuer. See [rolling upgrades](history/rolling-upgrade.md).

### Visible continuation

Visible continuation is built into encrypted replay and needs no extra setting.
The existing model permission and keyring checks still apply. The gateway treats
nonempty opaque strings without whitespace outside the reserved shim- prefix as
foreign records. It skips those records without contacting another provider.
On a local ID miss, the envelope must still have a known key and valid structure.
Without the ID the gateway cannot authenticate that item, so it removes the
**entire** item, including its supplied summary and text. The same omission
applies to a foreign item or an authenticated expired legacy item.

Keep a nonblank user or assistant message, a supported visible content part, or a
readable tool result in input. The gateway retains their order, the tool calls and
all independently verified reasoning items. Errors use the original item indices.
The response can include fresh encrypted reasoning when requested via include.
A visible-only continuation does not reconstruct omitted reasoning.

For a binding handling encrypted reasoning, the same policy applies to issuance (`include: ["reasoning.encrypted_content"]`), replay (a `reasoning` item with `encrypted_content` in `input`), and both together. Forward the original fields to the gateway. Keep the reasoning item ID and ciphertext together.

| Incoming `store` | Gateway behavior |
| --- | --- |
| Omitted or boolean `false` | Use `store:false` before preparing history. No stored turn is created. |
| `true`, `null` or any other JSON value | HTTP 400 on `store` before inference. |

Send the complete history inline. JSON and SSE are supported. `background:true`, `previous_response_id`, `conversation` and `previous_input_messages` cannot be combined with this mode. Ingress authorization and model policy still apply. Ordinary Responses requests keep their configured storage behavior.

## Scope and keys

With no callers field in the keyring, an authorized ingress request can use a token on the same resolved model, even after switching channel or gateway. Treat the token plus item ID as a bearer secret. Listener, source, path and model checks still apply; this grants no access to stored history. Only use source-based access over a protected network. Binding-only listeners still require signed edge identity.

The feature is off by default. Mount a protected secret file and set `SHIM_RESPONSES_REASONING_KEYRING_FILE` to its path. The file contains `active` (current key ID), `keys` (key IDs mapped to 32 random bytes encoded as unpadded base64url), and optionally `callers` (nonempty list retaining the old strict caller and binding isolation; null/empty lists rejected). Use `signed-edge:<signed tenant label>` with the legacy signer verification setup in [Stored Responses prompts](responses-prompt-registry.md), or `ingress-caller:<registry name>` for unified TLS. Use a separate secret from the legacy identity and binding secrets. On rotation, distribute the new key to all eligible replicas first, then change `active`. Retain each old decryption key for as long as its issued items must remain usable. Removing a key invalidates those items. Replicas must share the keyring and use the same policy; changes to those scopes invalidate existing tokens.

## Rotation and monitoring

The process reads the configured path at startup, then checks for changes every two seconds. An unset path disables the feature. Setting or changing the path itself requires a new process. Invalid initial configuration fails startup. A failed or missing file during reload leaves the previous snapshot **including its caller grants** in effect. To revoke access, publish a valid updated policy or revoke the ingress credential; deleting the file is not a revocation mechanism. Each accepted request pins one snapshot through the end of its stream.

Use a protected directory with a service-readable file (for example root-owned, private service group, 0440). Replace the whole file by atomic rename within the same filesystem, setting permissions before publication. A systemd LoadCredential copy is a startup snapshot; changing its source alone will not refresh a running unit. Use a live path or directory mount for rotation. Use a fresh ID for each key; never replace key material under a reused ID. Check successful loads on every replica before switching active. Include in-flight streams when planning key retirement.

Inspect the management /metrics or legacy /shim_metrics surface for shim_reasoning_operations_total{operation,result}. Values are cumulative since process start; they survive keyring replacement. No keys, caller identities, prompts, or tokens are labels.

- reload: success or error after startup. Compare deltas on every replica; on failure fix and republish the file.
- encrypt: success per newly sealed item (no double count for the terminal SSE copy), or error.
- replay: foreign_skipped counts omitted external items. unrestored_skipped counts local items skipped because their ID was unavailable. Neither is a successful decryption.
- item_id: recovered and missing count items. shared_hit is the authenticated shared subset of recovered; shared_miss is a confirmed miss. Check shared_unavailable, shared_written and shared_dropped for lookup errors and background write progress. The gauge shim_reasoning_shared_index_enabled reports whether this gateway negotiated the feature.
- decrypt: success, malformed, unknown_key, authentication (including wrong caller/model/item scope), or expired. Divide the rate of successful decrypts by the rate of all decrypts over the same window, excluding windows without attempts. These count items, not HTTP requests.
- access: denied or unavailable before cryptographic processing. Public errors remain intentionally generic.

## Resource limits and retries

Encrypted input has no separate item count or aggregate ciphertext quota. The caller body cap and shared request budget apply. Issuance permits 4 MiB of serialized reasoning per item and 32 MiB of buffered envelopes per reply. Restore authenticates every local item it uses, including those past the old 32-item boundary. Invalid envelope structure, unknown keys and failed authentication return 400. For authenticated older items with an elapsed deadline, the gateway omits that reasoning item and continues with the remaining inline messages. If no input remains it returns 400 and asks for the visible conversation. Oversized envelopes or tool definitions return 413. Do not replay these unchanged. Temporary gateway memory exhaustion before dispatch returns 503 with Retry-After: 1. Uploads can wait up to 250 ms total (64 waiters); caller throttling remains 429. Do not retry an already-started stream.

History gateway and authority use SHIM_HISTORY_SESSION_MIB (default/max 128), SHIM_HISTORY_SESSION_TURNS (default 8192, max 65536); apply matching settings on both processes. Managed conversation preparation, nonstream and streaming deadlines use SHIM_CONVERSATION_PREPARE_SECONDS, SHIM_CONVERSATION_NONSTREAM_SECONDS, SHIM_CONVERSATION_STREAM_SECONDS (defaults 180, 600, 1800; cap 1800). These are startup settings. Caller limits and shorter binding deadlines take precedence. Large inline conversation turns still require enough remaining space for prior turns and the reply. These limits do not grant access to the Conversations API.

Responses tool adaptation budgets 32 MiB for definitions, expanded namespace descriptions and metadata. Individual adapted arguments allow 16 MiB and aggregate streaming arguments 64 MiB. DeepSeek Chat accepts adaptive as an explicit thinking request; omitted controls keep the binding default.
