# Failure reasons in the production Rust core

The Rust core emits one JSON record for a failed request,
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

A dedicated thread writes through a bounded queue of 256 records.
Request tasks use nonblocking `try_send`; if the writer cannot keep up, records
are dropped instead of delaying requests. `/metrics` exposes:

- `shim_failure_reason_written_total`
- `shim_failure_reason_dropped_total`
- `shim_failure_reason_write_errors_total`
- `shim_failure_reason_writer_available`
- `shim_failure_reason_pruned_files_total` / `shim_failure_reason_pruned_bytes_total`

Production sets `SHIM_FAILURE_REASON_DIR=/var/log/shim-failure-reasons` through
`deploy/failure-reasons/85-failure-reasons.conf`. Records are written only to this
private directory, without a duplicate in journald. Files use mode 0600 and the
directory uses 0700. An exclusive process lock prevents two writers sharing it.
When this variable is unset, development runs retain the previous stderr form
`[shim failure] {json}`; its retention is managed by the caller.

Production retention is **24 hours with a 1 GiB total limit per node**. Segments
rotate hourly or at 16 MiB. Cleanup runs at startup, before writes and every 30
seconds while idle; it removes expired segments and then the oldest segments
until the next record fits. Expiry uses segment creation time, so the normal
time window is approximately 23–24 hours, with up to 30 seconds cleanup latency.
The capacity limit can shorten retention further. Cleanup resumes at startup if
the process was stopped. Unrecognized files are counted against capacity but
never deleted; filesystem or lock failures do not fall back to journald.

`shim_failure_reason_persistent` must be 1 in production. The configured bounds
are exposed as `shim_failure_reason_retention_seconds=86400` and
`shim_failure_reason_max_bytes=1073741824`. Writer errors and dropped records
must be monitored; successful asynchronous submission is not a durability ACK.

On A1/A2, query recent reasons with administrator access:

```bash
sudo jq 'select(.request_id == "REQUEST_ID") |
  {timestamp,request_id,correlation_ids,path,model,stage,status,http_status,upstream_status,error}' \
  /var/log/shim-failure-reasons/failure-*.jsonl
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
File-writer tests advance time to verify the 24-hour boundary without waiting a
day, and verify segment rotation, oldest-first eviction, private permissions,
restart persistence and exclusive writer ownership. HTTP tests exercise both
stderr and private files for each protocol.
