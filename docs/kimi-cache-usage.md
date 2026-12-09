# Kimi cache-write usage through New API

Native `/v1/messages` already returns the Router's measured
`usage.cache_creation.ephemeral_5m_input_tokens` and `ephemeral_1h_input_tokens`.
The sum equals `cache_creation_input_tokens`; each tier equals its
`msh-usage-cache-write-tokens-5m` / `msh-usage-cache-write-tokens-1h` header.
Counters in message_start and message_delta are cumulative, not additive.

For Kimi Chat JSON and SSE usage chunks, Shim copies the measured header pair
into `usage.cache_creation` and New API's DTO aliases
`claude_cache_creation_5_m_tokens` / `claude_cache_creation_1_h_tokens`.
This lets a Chat-to-Messages bridge reconstruct the standard nested object.
Projection requires both valid upstream headers and a matching
`prompt_tokens_details.cache_write_tokens` total. Missing/ambiguous measurements
stay unmodified; client headers, requested TTL, and prompt length are not
accounting evidence. Prompt/output/total/cache-read counts are never increased.
Content chunks, tool arguments, other models, and native Messages are unchanged.

Acceptance: a nonzero creation bucket must match the standard nested field,
aggregate creation count (for a single bucket), and corresponding Msh header.
A zero bucket may be omitted by New API. Direct Shim exposes both zero fields.

Separate New API issue: the tested public Messages-to-Chat conversion discards
top-level `cache_control.ttl`; a requested 1h arrives as the default 5m. Preserve
that control as Kimi `prompt_cache_options: {mode: implicit, ttl: 1h}` in the
New API adapter, or use native Messages routing. Shim cannot recover a discarded
request field. These are measured accounting buckets, not a retention guarantee.

Regression: `cargo test --workspace` and
`RUST_SHIM_BINARY=... pytest tests/test_kimi_cache_usage.py` cover actual JSON/SSE
HTTP in Rust and the Python reference, nonzero 5m/1h, known zero, fragmentation,
unambiguous headers, unchanged totals and malformed/mismatched measurements.
## Prompt cache option compatibility

K31's backend accepts `mode=implicit|explicit` and `ttl=5m|30m|1h` in
`prompt_cache_options`. The gateway forwards these values unchanged. This is
request compatibility; the fields do not establish TTL leases or change the
existing capacity-based cache policy.

For backend validation errors, Python and Rust recognize the fixed public
`prompt_cache_options` field and its `mode`/`ttl` diagnostic paths. The gateway
returns a neutral cache-parameter error and a request ID without exposing the
invalid value. Unknown diagnostic subfields remain hidden.

Validation: the baseline Rust gateway failed all four new Chat/Responses
JSON/SSE error-mapping cases. The candidate passed the 94-test Rust workspace
suite and 81 related Python/HTTP checks using the actual Rust binary on Linux.
Two existing edge-capture checks require a separate source snapshot and were
not run. The backend compatibility fix is maintained on vLLM's
`deploy/b300-kimi31-production` branch.
