# Opt-in profile for 64 image slots

Review material only. The default rollout stays on the existing media profile. Pair a verified capacity-aware Rust gateway with a verified capacity-aware Python Worker, both using the same profile env and the new private worker socket. Keep the env scoped to those units; it is not a global default or a live rollout directive. A legacy executable is not an acceptable target even if systemd accepts the env file.

The legacy shared-UID unit remains inline-only. The isolated unit runs as a dedicated account (create shim-media-cap64 and the shim-media-sock group; grant the gateway socket access). Downloaded and inline images share one 64-slot queue, decode budget and cache. Enable SHIM_MEDIA_REMOTE_IMAGES on the gateway after validating the worker and site egress.

| Limit | Current default | Candidate |
|---|---:|---:|
| Python image workers / generic queue | 16 / 8 | 64 / 32 |
| Python image decode budget / temporary spool reservation | 2 / 4 GiB | 16 / 16 GiB |
| Python video workers / generic queue | 4 / 2 | 4 / 2 |
| Python video decode budget / temporary spool reservation | 2 / 8 GiB | 2 / 8 GiB |
| Rust media permits per gateway process | 30 shared | 64 images, 30 videos, separate |
| Rust parallel images per request / extra in-flight images per process | 2 / 1 | 2 / 4 |
| Worker cgroup CPU quota, memory soft/hard limit | 24 CPU, 3/5 GiB | 96 CPU, 12/20 GiB |

Python chooses image defaults from the env at startup. Do not carry forward explicit 16/8 image flags from the current service. Per-image workspace reservations, input limits and codec settings are unchanged. Existing DeepSeek/Kimi per-image decode charges are unchanged. In either profile, generic/GLM images also spend the shared image decode pool: reserving 16 bytes per source pixel plus 64 MiB, or 256 MiB when the header probe cannot establish dimensions. For example, small native Kimi images still charge 512 MiB each (16 GiB allows up to 32 such codecs at once), and large or non-native Kimi images still charge 2 GiB each. The 64-worker ceiling therefore does not promise 64 concurrent decodes for every profile. Generic video admission stays at 4+2 and Kimi retains its existing per-pool rule (three admitted per worker, including uploads/queued/running). The 30 Rust video permits are an upstream admission guard, not 30 active transcodes. No change to video cache, format, timeout, or byte limits. All supported inline image formats and sizes are eligible for pairing; pairs never span a video. A queued codec starts only if its reservation fits. Queue deadlines, admission caps and per-model input limits still apply. The gateway's extra four slots are speculative lanes across the process within its image admission budget, not four more image permits or a per-caller reservation.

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
