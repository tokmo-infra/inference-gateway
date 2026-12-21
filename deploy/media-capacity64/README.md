# 64-slot media profile

Load profile.env.example in both the Rust gateway and the isolated Rust worker. Use separate sockets and cache indexes per slot. Preserve the previous env and arguments for rollback. Set SHIM_MEDIA_QUEUE_MULTIPLIER=6 in both units before passing --image-queue 192 --video-queue 12. The previous value 3 still selects 96/6. Only the isolated worker may enable remote input. Keep the node's approved CPU affinity, cgroup limits, decode budgets and video deadlines.

| Pool | Active | Waiting | Decode | Spool |
|---|---:|---:|---:|---:|
| Images | 64 | 192 | 16 GiB | 16 GiB |
| Video | 4 | 12 | 2 GiB | 16 GiB |

Image and video uploads count toward admission. Decode and spool budgets can bind before the nominal queue depth. The 6x profile reserves up to 16 GiB of disk for 4 active and 12 queued Kimi videos (1 GiB per job); previous profiles retain 8 GiB. Monitor busy_admission, busy_queue_timeout, reserved_bytes and decode_reserved_bytes to tell these cases apart. The gateway allows 256 image jobs and 30 video jobs; worker concurrency stays 64/4.

## CPU placement must be reviewed separately on each host

On 2026-12-08 the two hosts had 128 physical cores / 256 logical CPUs; CPU x and x+128 are SMT siblings. Both dedicated and legacy production-size workers used CPUs 0–23 with quota 24, memory 3/5 GiB, image 16/8 and video 4/2. The standby owner on 61 used 96–127; a separate isolated gateway was pinned 64–71. On 62 the 058a01e and 4f5d8b4 A2 owners were pinned 24–55, and the original owner was pinned 96–127. Recheck all active and retained drain/rollback owners before choosing the mask. Do not borrow an SMT sibling of a protected gateway core. Also include any constrained history or host roles in the placement review; the currently unpinned history service remains a shared-host dependency.

Do not copy a mask of 0–95 to both hosts. On 62, even excluding only 24–55 and 96–127, at most 64 non-gateway physical cores remain. Keeping the old worker's 0–23 cores exclusive leaves only 40 physical cores (80 logical with SMT) on 62. A 96-CPU quota is not 96 available physical cores. Do not run two full budget worker generations under the current 62 placement; obtain a separate approved CPU layout or use a separately accepted lower overlap budget, then verify again after old connections drain. On 61 the isolated test uses a mask disjoint from all pinned gateways and existing workers, with 60 physical cores plus 36 SMT siblings, and no change to any current host service affinity.

The example Worker unit requires a reviewed per-node 50-reviewed-cpus.conf with both AllowedCPUs and CPUAffinity set to the reviewed mask, and the review marker enabled only in that drop-in. Review the effective cgroup cpuset and /proc affinity after launch, including sibling overlap. Test host pressure, memory and disk headroom, and video p95 alongside isolated image load. Candidate disk capacity must cover at least the 16 GiB image plus existing 8 GiB video spool reservations, cache and free-space floor. Any retained old generation's spool/cache and ext4 writeback must also fit. Use separate candidate socket, spool and cache; never point two processes at the same Worker state. Do not change gateway CPU/memory/caller limits as part of this profile.

For a later authorized rollout, first check a candidate's loaded revision and both health endpoints: image 64/32 with 16 GiB decode; video 4/2 with its original decode budget. Validate exact Rust + Worker artifacts together on private sockets, including the two-image/4-extra policy, 64/30 admission, ordered results, errors and video progress. Check real route text and media latency with an approved guardrail before any more traffic. If there is a fault or any mismatch, move new requests back to the previous gateway and its matching worker socket; drain the candidate before stopping it. Preserve gateway listener, VIP, history authority, ledger directory and existing worker settings. No deploy, restart, traffic switch or host-affinity change is part of this candidate.

## 61 isolated validation — 2026-12-08

The earlier 8 GiB version of the 64 profile ran on a real Linux Worker from candidate 9dd90a5, with the remote media_service.py SHA-256 verified as 16e9c8d3b85e1a57b313431e84c2ae9d86cbfea9323234c2ef2b32a041af8e52. The 16 profile is the earlier control; the new generic/GLM charge activates only in profile 64. The control started at 12:13:29; its five foreground phases totaled 20.097 s. The 64 rerun was 12:16:35–12:17:10 (Asia/Shanghai). Worker CPU mask for 64 was 24–63,72–91,152–187; the load driver stayed on 92–95. All inputs were synthetic, cold, and fed directly to the Worker over a private Unix socket. Each row had two independent background video producers. The active production services and their CPU assignments were unchanged.

| Image workload | 16 success / offered, seconds | 64 success / offered, seconds | 64 image p95 / queue p95 | 64 sampled image running / decode reservation peak | 64 mixed video p95 |
|---|---:|---:|---:|---:|---:|
| Generic BMP, 16 lanes | 128/128, 5.683 | 128/128, 6.102 | 858 / 6.7 ms | 16 / 1.32 GiB | 991 ms |
| Kimi JPEG, 16 lanes | 160/160, 7.624 | 160/160, 2.210 | 355 / 7.7 ms | 16 / 8 GiB | 615 ms |
| Kimi JPEG, 64 lanes | 48/160, 2.584 | 160/160, 1.823 | 851 / 415 ms | 16 / 8 GiB | 748 ms |
| Generic BMP, 64 lanes | 19/192, 1.718 | 192/192, 6.007 | 2,122 / 64 ms | 49 / 4.03 GiB | 1,647 ms |
| GLM BMP, 64 lanes | — | 160/160, 5.164 | 2,108 / 68 ms | 50 / 4.11 GiB | 1,815 ms |
| Generic BMP + GLM BMP + Kimi JPEG, 64 lanes | — | 191/192, 5.176 | 2,266 / 147 ms | 45 / 8 GiB | 1,578 ms |
| Kimi BMP, 4 lanes | 12/12, 2.488 | 12/12, 1.537 | 559 / 5.4 ms | 4 / 8 GiB | 802 ms |

Totals for 64: 1,003/1,004 images and 65/65 videos; all matched the expected image bytes or output format. Peak cgroup memory 756.7 MiB, image spool reservations peaked at 11.55 GiB, no CPU throttling or high-memory/OOM events. Worker health captured 51 simultaneous image tasks (50 in the samples); this verifies the 64-slot configuration and operation beyond 16, not 64 simultaneous codecs. The shared-budget run hit 8 GiB and one accepted GLM image hit the existing queue deadline (POST 202, result 503); no retries. Generic BMP had no speedup at 16 offered lanes and the 64-lane BMP burst increased video tail time versus the 16 control (1,647 vs 1,185 ms; the latter had just four video samples and rejected most images). Keep a video tail latency and image queue timeout gate; aggregate success is not sufficient to approve rollout. The test did not exercise Rust, a model backend, customer traffic, or media TTFT.

## Ordered image windows and the optional decode pool

For gateway builds with the ordered scheduler, SHIM_MEDIA_IMAGE_WINDOW (default 8 on 64 slots, 4 on 16 slots) caps a single request. SHIM_MEDIA_SHARED_IMAGE_WINDOW (default 4) bounds the first fill and further fills with competing multi-image requests. The 64-slot candidate profile sets 32/4. Both settings accept 1 through the pool size (16 or 64). Existing in-flight work finishes when another batch arrives. The smaller cap applies to new work during contention. A window of 1 disables speculation including URL lookahead. Without unified media limits inline work stays capped at two. The 64-slot scheduler allows at most 48 extra in-flight conversions per process, excludes queued capacity from free slots, and retains request-memory headroom. A rejected speculative queue submission may be retried once at its ordinary position. URLs remain one download per request and may overlap conversion of the preceding URL.

For an isolated 64-slot image Worker, SHIM_MEDIA_IMAGE_DECODE_GIB may be 16 (default), 32, or 64. The image reservation pool is independent of cgroup limits. Before raising it, provision matching memory headroom for codec overhead, cache and video and validate on a separate socket, spool and cache. The variable does not raise individual input limits, queue limits, video budgets or image slot counts. Verify decode_budget_bytes on the selected Worker and preserve the prior Worker for rollback. These options supersede the fixed pairing and aggregate decode values above only for the updated binaries.

### Gateway request memory for concurrent remote images

The [high-memory gateway example](gateway.request-memory.conf.example) pairs a
16 GiB request reservation pool with a 28 GiB cgroup high watermark and a
32 GiB hard limit. It assumes a separate 4 GiB stream budget. Allow room for
both gateway generations during rollout, the media service, caches, logging
and the rest of the host. Keep the original unit available for rollback.

For a Flash 1017 HTTPS image under the unified 128 MiB image policy, scratch
and result space can cost about 440 MiB per in-flight conversion, even for a
short URL. In the isolated fixture 8 GiB admitted 18 out of 32 concurrent
requests. 16 GiB admitted all 32. Concurrent uploads and other models also
use the pool. Admission remains bounded and can still return 503 at saturation.

Apply the budget in the effective gateway launch environment. Verify it on
both hosts along with the cgroup limits, then check the per-model
`gateway_capacity_exceeded` count, pending ledger writes, cgroup memory
events and real remote image responses. The Worker decode pool, per-image
limits, URL policy and streaming budget are independent of this setting.

For a single DeepSeek HTTPS image under the unified media limits, a failed
scratch reservation can now wait briefly before any network or Worker I/O.
The gateway allows up to 16 such waiters per request pool, with a one-second
wait budget including time already spent on upload admission. No request is
replayed. Requests too large for the pool fail immediately. Sustained pressure,
a full wait queue or a timeout still produces `gateway_capacity_exceeded`.
The separate upload queue retains its existing limit. Multi-image requests,
video, inline images and other model families retain their existing behavior.

When a parsed request fails in preparation, the usage ledger records its
boolean `stream` field even when the HTTP error itself is an ordinary JSON
response. A failure before parsing the body cannot establish the client flag.
