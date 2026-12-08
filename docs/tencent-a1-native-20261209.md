# A1 isolated Tencent native-protocol candidate

This candidate is based on production main `abed8ea` (the same source as live
`6d6764d`). It retains the production media, Msh headers, 5m/1h accounting and
history changes. It restores only the K31 controls deferred by the earlier
gateway-only rollout: Chat/Responses reasoning `none`, native Messages thinking
controls, and numeric Responses `top_p=0`. These require the matching engine
patches already installed on isolated P59/D89. Do not roll this artifact onto
the unchanged production engine pool.

New API's OpenAI channel converts Messages to Chat and drops the native schema
field. Its Anthropic channel converts Chat/Responses and changes their controls.
The Moonshot channel is a candidate for preserving all three native protocols;
its Messages upstream URL is `/anthropic/v1/messages`.

Set `SHIM_MOONSHOT_MESSAGES_PATH=1` only on the isolated A1 gateway to accept
that exact POST alias. It resolves to `/v1/messages` before the existing caller,
path, source and model authorization, policy, streaming and accounting logic.
The normal canonical caller permission is required; the alias grants no extra
permissions. The flag defaults to off, adds no count-tokens or other wildcard
routes, and preserves the opaque TLS Messages method/authentication failures.

The test channel uses public model `kimi-k3.1-pro-tencent`, mapped to
`kimi-k3.1-pro`, and group `k31-tencent-test`. A1 also resolves that model alias
for body-pass-through requests. Keep the existing test client key and upstream
credential. Disable the old test channel while validating the replacement so
fallback cannot mask conversion errors. Production channels stay unchanged.

Deployment scope is `k31-tencent-a1.service` only, listening on
`192.168.17.61:19880` with the independent history authority and media worker.
The existing test TCP forward at `10.98.0.1:18089` remains the New API upstream.
Neither the production A1 standby, A2 gateway, VIP, Router nor P/D processes
need to restart. Cache prefix granularity remains 2048. Web search, remote
image URLs and prompt templates remain on hold.

Validate the real New API fork after the isolated deployment: all three JSON
and SSE protocols, Messages schema, disabled thinking, zero top-p, Responses
history and cache accounting. This design note is not a deployment receipt or
a claim that the public Tencent round has passed. Enable the test channel and
start the functional round only after those checks pass.
