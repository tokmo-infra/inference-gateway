# Responses encrypted reasoning

With a keyring mounted, all authorized Responses bindings support inline reasoning by default. To block issuance and restore on a model, set responses_encrypted_reasoning=false on its resolved backend binding in the hot rules file. Remove the field to restore access. Aliases share this policy; ordinary requests do not change. Encrypted requests never use backend history. Only include: ["reasoning.encrypted_content"] requests a new token, and only if the backend produces reasoning text. This adds an opaque continuation field, not end-to-end encryption or redaction of other output fields. New JSON and SSE items have no time-based expiry. The client carries the encrypted items; they do not occupy stored Responses history. Replay still requires the original item ID, an authorized scope and a retained key.

## Request contract

Return the complete reasoning item on every turn. If only the id is omitted,
the process can recover it for the last 32,768 distinct tokens it issued or
successfully opened with an id. This in-memory FIFO stores a SHA-256 digest
and the item id. It retains no reasoning text or token. A hit still requires
the normal scope and authentication checks; an explicit id always takes priority.
After eviction, restart or switching replicas, a missing id may return 400 on
input[i].id. Resend the original item, or rebuild from visible messages without it.

When a conversation changes providers, a reasoning item can contain a provider-local
reference instead of a replayable token. The gateway recognizes a hyphenated UUID
followed by a hyphen and a decimal index, for example
`c07d19a2-04dc-43c4-8def-90a1bc341204-0`. It skips the whole item with or without
an item ID, keeping visible messages, tool calls and results in order. If no
conversation input remains, send the visible conversation again (HTTP 400 on
`input`). Local tokens still require authentication, and unrecognized formats
still produce an error. Errors use the original input indices. The same request
can ask for fresh encrypted reasoning via `include`.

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
- replay: foreign_skipped counts provider-local references omitted during restore, separately from successful decryption.
- decrypt: success, malformed, unknown_key, authentication (including wrong caller/model/item scope), or expired. Divide the rate of successful decrypts by the rate of all decrypts over the same window, excluding windows without attempts. These count items, not HTTP requests.
- access: denied or unavailable before cryptographic processing. Public errors remain intentionally generic.

## Resource limits and retries

Encrypted input has no separate item count or aggregate ciphertext quota. The caller body cap and shared request budget apply. Issuance permits 4 MiB of serialized reasoning per item and 32 MiB of buffered envelopes per reply. Restore authenticates every item, including those past the old 32-item boundary. Malformed, unknown-key and out-of-scope items return 400. For authenticated older items with an elapsed deadline, the gateway omits that reasoning item and continues with the remaining inline messages. If no input remains it returns 400 and asks for the visible conversation. Oversized envelopes or tool definitions return 413. Do not replay these unchanged. Temporary gateway memory exhaustion before dispatch returns 503 with Retry-After: 1. Uploads can wait up to 250 ms total (64 waiters); caller throttling remains 429. Do not retry an already-started stream.

History gateway and authority use SHIM_HISTORY_SESSION_MIB (default/max 128), SHIM_HISTORY_SESSION_TURNS (default 8192, max 65536); apply matching settings on both processes. Managed conversation preparation, nonstream and streaming deadlines use SHIM_CONVERSATION_PREPARE_SECONDS, SHIM_CONVERSATION_NONSTREAM_SECONDS, SHIM_CONVERSATION_STREAM_SECONDS (defaults 180, 600, 1800; cap 1800). These are startup settings. Caller limits and shorter binding deadlines take precedence. Large inline conversation turns still require enough remaining space for prior turns and the reply. These limits do not grant access to the Conversations API.

Responses tool adaptation budgets 32 MiB for definitions, expanded namespace descriptions and metadata. Individual adapted arguments allow 16 MiB and aggregate streaming arguments 64 MiB. DeepSeek Chat accepts adaptive as an explicit thinking request; omitted controls keep the binding default.
