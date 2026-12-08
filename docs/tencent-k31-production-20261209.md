# K31 production protocol rollout — 2026-12-09

The pinned gateway artifact is `720f6050a40005f7e290745ef5132a4377ef3383`,
SHA256 `82d5790502ca1db95d76081accb5a3241c3eb33d6e0a06801c0d06fed9881f2f`.
It builds on GitHub main `abed8ea`, retaining the deployed media fixes, cache
write Msh headers, request-tier accounting and shared Responses history.

The production K31 engines now include the reviewed protocol patches. The Shim
therefore forwards disabled thinking, Messages JSON Schema and Responses
`top_p=0`. `SHIM_MOONSHOT_MESSAGES_PATH=1` adds `/anthropic/v1/messages` as an
alias under the existing Messages authentication and routing rules. The native
Chat, Responses and Messages APIs remain available.

A1 was validated and updated as standby. A protected parallel gateway was
started on A2 and checked through the public New API test channel against the
production 3P3D. The production new-connection selector then moved to the new
gateway, with the VIP, history authority, media Worker and conntrack retained.
A 4096-token SSE completed across the switch, including its terminal event and
usage; another request succeeded on the same HTTP/1.1 connection. A slow upload
also completed. Old gateway connections remain until natural drain; this is
not an HTTP/2 cutover result or a guarantee for all failure modes.

Validation includes the Rust workspace suite, 115 Python tests using the real
Rust gateway, candidate text/image/video requests, native SSE terminal/usage
checks, both directions of mixed-version Responses history, cache accounting,
ledger consumption and post-cutover K31/DeepSeek/GLM HTTP/TLS probes. All 57
targeted public original-case and supplemental checks passed through the
production path. Two non-streaming reasoning cases initially hit the test
client's 180-second socket read limit; both passed with a longer client window
in 204.906 and 242.560 seconds. Initial failures remain in the receipt. The
original 16,384-output-token stream completed in 530.844 seconds. These are
preflight results; the Tencent platform functionality/performance run is still
awaiting acceptance of its test authorization notice.

Testing uses the user's `k31-tencent-test` token and canonical model
`kimi-k3.1-pro`: New API → A2 production Shim → production Router → 3P3D.
There is no separate A1 test model or test engine path. Prefix matching remains
2048. Actual cache TTL leases remain disabled; the 5m/1h fields account for
new writes. Web search, remote image URLs and Responses prompt templates remain
on hold. Intelligence/effect evaluation is outside this round.

Exact active units, ports, Docker specs and verification receipts belong in
`model-runtime-config/models/kimi-k3.1-pro/production-full-20261209` and
`shared/shim/production-full-20261209`. Production configuration is submitted
through the existing prod-config PR #127 for review, without self-merging it.
