# TLS caller metrics on the legacy management listener

Public TLS handlers own the following series. A caller configured for both listeners still shares its execution, queue and pending limits. If a plain request owns its only execution slot and one TLS request is waiting, the legacy scrape shows inflight=0, queued=1, pending=1 for that caller.

All names below have the prefix **tokmo_shim_**. Configured TLS callers have zero-valued live gauges before their first request. Counters appear only for observed label combinations and reset on process restart.

| Family | Labels | What is counted |
| --- | --- | --- |
| caller_pending, caller_queued, caller_inflight | caller | Admitted requests; actual waiters for a caller slot; requests that acquired execution admission (including unlimited callers). |
| caller_rejected_total | caller, reason | Local denials, including unknown keys (caller="-"), known caller ACL failures, validation, capacity and queue limits. Unclassified preparation errors use other_local_error. |
| caller_requests_total | caller, model, api, result | One terminal outcome per proxy attempt. Completed HTTP results use classes such as 2xx. Cancellation before/after streaming headers uses client_gone/client_abort. Successful local model listings are the single exception: model="-", api="models", result="2xx". |
| caller_usage_src_total | caller, api, usage_src | One observation per proxy attempt. No entry for model listings or pre-proxy denials. Measured usage takes precedence over an abort. A completed 200 without usage is missing; an ordinary non-200 without usage is n/a. |
| caller_tokens_total | caller, model, api, kind | Only nonzero observed prompt, cached, completion and reasoning tokens. Cached and reasoning tokens are subsets of prompt and completion. Cumulative stream events are not added together. |
| caller_client_gone_total | caller, stage | Cancelled request futures: body, queue, upstream, stream; prepare covers Rust's local preparation while holding execution admission. Queue cancellation does not create a proxy result. An incomplete body reported as a read error can instead be a local rejection. |
| body_budget_bytes, body_reserved_bytes, body_reserved_peak_bytes | none | Configured raw TLS body budget, outstanding TLS body reservations, and their process high-water mark. These do not measure heap allocation or a share of the global memory budget. |

**SHIM_BODY_BUDGET_MB** explicitly sets the raw TLS body admission limit in MiB for unified ingress, independent of scraping. With no setting the candidate retains its shared memory guard and has no additional TLS-only cap: the budget gauge is **0**. The old Python source default was **512 MiB**; set SHIM_BODY_BUDGET_MB=512 in a reviewed candidate configuration to select that limit. Enabling just the scrape does not impose that policy. Negative, nonfinite and positive sub-byte limits fail preflight.

A declared length exceeding the TLS cap gets 413. An otherwise admissible body that cannot fit beside current reservations gets 429 (body_budget). A known length is reserved before reading; a chunked body grows its reservation as bytes arrive. Rust queues before expensive preparation, so queued requests charge their received body length. After serialization the charge changes to the exact forwarding length. As in Python, rewriting an admitted body can take the total above the raw cap. The shared request/stream memory guards still apply. A reservation lasts until the handler or streaming body finishes or drops. A buffered non-streaming reply finishes when handed to Hyper; these counters cannot attest that the client consumed the last byte.

Rust measures parsed JSON/SSE usage. It does not invent Python's upstream_tail, overflow, encoded or shutdown classifications without matching observations. Stream framing, response projection and shutdown can produce different terminal outcomes from the old forwarding proxy. These counters measure request outcomes; the separate TLS ledger counters measure writes to disk.

Offline regression: with RUST_SHIM_BINARY and RUST_SHIM_TEST_BINARY set as in the primary/standby tests, run **python3 tests/test_tls_caller_metrics.py -v**. The test uses real loopback TLS, plain HTTP and management requests and a synthetic backend reached through the test-only loopback proxy. No deployed identities, credentials, bodies or captures are required.
