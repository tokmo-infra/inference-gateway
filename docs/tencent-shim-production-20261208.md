# Tencent fixes compatible with the current production engine

Historical rollout record. The production engines and Shim were subsequently
updated together; current state is in [the 2026-12-09 record](tencent-k31-production-20261209.md).

The production Shim rollout is based on main `c57eaed` and keeps the running
K31 engine unchanged. It contains the five gateway-only fixes: Responses usage
object shape, Chat allowed-tools selection, final assistant text continuation,
serial Messages content blocks, and requested Responses reasoning summaries.
The current media sharing, local history authority, cache-write Msh headers,
request-tier 5m/1h accounting and video/body limits remain in place.

The complete Tencent candidate `c11fadc` is installed on the isolated P59/D89
service. That service also has the matching four engine patches. The complete
candidate must not be used with the older production K31 engine: a real A2
comparison found `reasoning_effort=none` returned HTTP 200 through the old Shim
(its existing maximum-effort fallback), but HTTP 400 through the complete
candidate because the production engine does not accept the new control.

For this gateway-only rollout, preserve the production engine's existing input
policy. Do not deploy disabled-thinking forwarding, the Messages schema change
that depends on it, or Responses zero-top-p forwarding in this production
artifact. Deferred-tool visibility and Responses logprobs corrections also need
the separate engine rollout. This does not claim those controls are repaired on
the production engine. They remain available in the isolated Tencent service.

No cache granularity or P/D lifecycle change is part of this release. Prefix
matching remains 2048. Web search, remote image URLs and prompt templates remain
on hold. New API's dedicated test token became invalid after successful routing
and post-update history checks; the user deferred token re-registration and
external retesting to operations.

Use the A1-then-A2 rollout sequence: validate and update A1 as standby, start a
protected parallel gateway on A2, validate it, atomically direct new connections
to it while retaining VIP/conntrack and old requests, then retire the old gateway
only after natural drain. Record actual artifacts and completed checks in the
deployment receipt; this source note alone is not a completed rollout claim.

## Verified rollout and remaining engine dependencies

On 2026-12-08 A1 standby and A2 new connections were updated to the pinned
production artifact `32acb4c8f17dfc9224a3fc4317a2641a5167f3b6` (binary SHA256
`c0e7351d52e6ad4d604a257adeee81c94922761460744dc73427822e6c389a6c`). VIP stayed on
A2. An approximately 100-second HTTP/1.1 SSE, a slow upload and a second request
on the original keepalive connection completed across the selector change.
Old connections remain on their original process until natural drain; this is
not an unconditional no-loss guarantee or an HTTP/2 rollout claim.

Against the unchanged production engine, 28 of 32 selected original Tencent
cases passed. Four Messages parallel-tool cases did not produce the required
multiple calls on either the old 058a01e or new 32acb4c Shim. Messages tool
inventory rebuilding also depends on the engine deferred-tools patch. The
serial content-block fix is validated with wire fixtures, but full parallel-tool
behavior is not claimed repaired on the unchanged production engine. The same
four original cases all pass on the isolated P59/D89 engine with c11fadc Shim.

The production artifact passed 92 Rust tests, 427 Python tests and 199 subtests,
14 live cache/header checks, seven mixed-version history checks, ten Kimi history
checks and seven A2 model/media probes. 741 optional Python tests were skipped.
The mainline merge retains the separate media changes already on main 9c9b568;
its integration build passed the Rust suite and 449 Python tests (447 in the
first run plus two successful fixture-packaging retests), 199 subtests, seven
mixed-version history and ten Kimi history checks. The mainline build is not
the binary deployed in this rollout.

Only production-compatible gateway fixes are merged into main in this release.
Full Tencent control forwarding stays on `fix/tencent-r1-responses-usage-20261207`
until a separately authorized compatible production engine rollout. Model P/D,
Router, Worker and history-authority processes were not restarted here. Live
configuration and observation receipts belong in model-runtime-config and the
prod-config review, not in this source repository.
