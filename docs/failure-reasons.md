# Failure reasons in the production Rust core

The Rust core emits one `[shim failure] {json}` record for a failed request,
including local validation, upstream HTTP errors, stream failures and cancelled
requests. This is enabled at startup and does not change public error responses.
It is separate from any optional full-body capture in the unified ingress.

Each record includes the Shim `request_id`, up to four incoming correlation IDs,
API path, model, processing stage, final outcome, HTTP status, upstream status and
request ID, elapsed time, and a bounded error summary. For an error after SSE
headers, `http_status` remains 200 and `status` records the failure (normally 502).
Use `request_id` to correlate the existing `[shim transport]` category records.

The summary retains structured `code`, `type`, recognized `param`, and a scrubbed
`message`. Pydantic errors retain at most four locations/types/messages and the
total error count. It excludes rejected `input`, context objects, unknown fields,
request/response body archives, and authentication headers. Messages are limited
to 1,024 characters after removing quoted values, URLs, common credential forms,
opaque strings, and serialized input tails. Scrubbing is best effort: upstream
free-text errors must still be treated as internal operational data. Non-JSON
errors receive a parsing category rather than a raw body dump.

A dedicated thread writes to stderr through a bounded queue of 256 records.
Request tasks use nonblocking `try_send`; if the writer cannot keep up, records
are dropped instead of delaying requests. `/metrics` exposes:

- `shim_failure_reason_written_total`
- `shim_failure_reason_dropped_total`
- `shim_failure_reason_write_errors_total`

These counters cover the process writer, not downstream journal retention or
rate limiting. Inspect journald for suppression messages as well. The service's
stderr must be connected to journald, with persistent storage configured, to
retain records across service or host restarts. Existing journald size/retention
limits apply; this patch does not change host-wide retention policy.

On A1/A2, query recent reasons with administrator access:

```bash
journalctl -u llm-shim-ds41-run003.service --since '10 minutes ago' -o cat \
  | sed -n 's/^\[shim failure\] //p' \
  | jq '{timestamp,request_id,correlation_ids,path,model,stage,status,http_status,upstream_status,error}'
```

Filter the JSON by `request_id` or a captured `correlation_ids` value to locate a
specific failure. IDs are only retained when they meet the bounded identifier
format. Earlier failures cannot be reconstructed if their causes were not logged.
Logging does not make invalid client requests succeed or infer a cause omitted
by the upstream service.

Validation: Rust unit tests exercise bounds and scrubbing; actual Rust HTTP tests
in `tests/test_failure_reasons.py` exercise all three protocols, local rejection,
upstream 400, and an error after SSE HTTP 200. The existing runtime/cancellation
tests and two-node history fixture check resource release and history continuity.
