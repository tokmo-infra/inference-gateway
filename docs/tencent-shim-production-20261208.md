# Tencent fixes compatible with the current production engine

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
