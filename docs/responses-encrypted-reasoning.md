# DS4.1 Responses encrypted reasoning

On the DS4.1 Dynamo binding, `include: ["reasoning.encrypted_content"]` requests a Shim-issued token for reasoning the backend actually returned. The token is available in JSON and SSE, expires after 24 hours, and is private to this Shim deployment.

To continue, provide the prior items in `input` (including the reasoning item’s `id` and `encrypted_content`) followed by the new user turn. Set `store:false` and omit `previous_response_id`. A token is bound to the verified caller, model, binding, and item ID.

The feature is off by default. Mount a protected secret file and set `SHIM_RESPONSES_REASONING_KEYRING_FILE` to its path. The file contains `active` (current key ID), `keys` (key IDs mapped to 32 random bytes encoded as unpadded base64url), and `callers` (approved caller IDs). Use `signed-edge:<signed tenant label>` with the legacy signer verification setup in [Stored Responses prompts](responses-prompt-registry.md), or `ingress-caller:<registry name>` for unified TLS. Use a separate secret from the legacy identity and binding secrets. On rotation, distribute the new key to all eligible replicas first, then change `active`. Keep the previous key for at least 24 hours after it stops issuing. Replicas must share the keyring and use the same caller and binding scopes; changes to those scopes invalidate existing tokens.

## Rotation and monitoring

The process reads the configured path at startup, then checks for changes every two seconds. An unset path disables the feature. Setting or changing the path itself requires a new process. Invalid initial configuration fails startup. A failed or missing file during reload leaves the previous snapshot **including its caller grants** in effect. To revoke access, publish a valid updated policy or revoke the ingress credential; deleting the file is not a revocation mechanism. Each accepted request pins one snapshot through the end of its stream.

Use a protected directory with a service-readable file (for example root-owned, private service group, 0440). Replace the whole file by atomic rename within the same filesystem, setting permissions before publication. A systemd LoadCredential copy is a startup snapshot; changing its source alone will not refresh a running unit. Use a live path or directory mount for rotation. Use a fresh ID for each key; never replace key material under a reused ID. Check successful loads on every replica before switching active. Count the 24-hour overlap from the **last issuance**, including streams started before cutover.

Inspect the management /metrics or legacy /shim_metrics surface for shim_reasoning_operations_total{operation,result}. Values are cumulative since process start; they survive keyring replacement. No keys, caller identities, prompts, or tokens are labels.

- reload: success or error after startup. Compare deltas on every replica; on failure fix and republish the file.
- encrypt: success per newly sealed item (no double count for the terminal SSE copy), or error.
- decrypt: success, malformed, unknown_key, authentication (including wrong caller/model/item scope), or expired. Divide the rate of successful decrypts by the rate of all decrypts over the same window, excluding windows without attempts. These count items, not HTTP requests.
- access: denied or unavailable before cryptographic processing. Public errors remain intentionally generic.
