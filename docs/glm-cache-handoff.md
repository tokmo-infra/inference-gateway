# GLM：旧 Python 预热与首条 Rust 缓存计数（2026-12-07）

**在同一份仍然驻留的前缀上，只有显式选择旧缓存策略的来源，可以直接复用普通旧 Python 请求的预热。** 默认 Rust 认证渠道使用各自的盐，匿名来源默认每请求换盐。统计切换后的首次命中时，只看第一条 Rust 请求；核对单笔用量时，以该请求的计量字段为准。这里的请求均为 loopback 合成请求；生产仅核对运行配置、计数器和缓存键代码，没有发推理、读取客户请求或改服务。

## 同一个 origin，旧 → 新 → 旧

两个模型分别启动独立的本地 origin。测试使用旧 Python HTTP 和 TLS 处理器（含真实委派钩子）→ 历史 Rust 委派进程，和另一台本地进程中的统一 Rust 入口。旧、新进程使用不同的合成 binding key/tenant。测试从 origin 实际收到的请求构造相同的合成 token 前缀；可选的固定源码模式直接在本地调用下述现役 worker 的键函数。命中给 9，未命中给 0；9 和 0 是测试用的模拟计数。

| 模式 | 旧 Python 到 GLM 的原始盐 | Rust 到 GLM 的盐 | 同一模型/前缀的结果 |
|---|---|---|---|
| 已认证 TLS，默认 | 客户不传则字段缺失，传字符串则原样发 | HMAC(已认证渠道、模型命名空间，及显式字符串子分区) | 旧 0、旧 9、首条新 0、再新 9；换渠道首次 0 |
| 来源准入，默认 | 同上 | 每请求独立 | 旧 0、旧 9、首条新 0、再新 0 |
| 仅该来源选择旧前缀共享 | 同上 | 与旧请求完全相同：字段缺失或原字符串 | **旧 0、首条新 9、回旧 9、再新 9**；同进程中两名未选择的 TLS 调用方各首次 0 |

兼容策略是调用方表中明确批准的 `plain_source_compat: true` 条目增加 `legacy_binding_cache: true`；进程单独接收 `SHIM_LEGACY_CACHE_BINDING_TENANT`、`SHIM_LEGACY_CACHE_BINDING_KEY_FILE`。开关的运行时实现见 Rawls 的独立补丁。两条 GLM 都是 `target=legacy`，旧路径**没有**给省略盐的请求自动添加 deployment salt；GLM 的缓存键需按其后端实现核对。显式盐和无盐分别验收。兼容来源保留旧 `prompt_cache_key`（如果提供），没有新增 `X-Session-ID`、`X-Dynamo-Session-Id` 或 `X-Tenant-Id` 到 origin。共享范围仅限前缀缓存，渠道准入、会话续写和历史访问各自校验；已测试 store/续写在 origin 前拒绝、后端会话字段被移除。两个 GLM binding 的媒体归后端，本专项未运行媒体 worker。

默认渠道按盐分区。要复用旧前缀，预热请求和新请求的缓存键需要一致。另设正对照：仅在合成环境，由受控预热者通过旧边缘带上为 Alice 单独计算的原始后端盐，Alice 的首条默认 Rust 请求为 9，Bob 为 0。盐由服务端控制，共享模式沿用现有接口。

## 两个真实 origin 的差别

| 现场 | 与重复前缀、计数有关的配置和行为 |
|---|---|
| GLM-5.3（.59:30000） | 此端口由 **SGLang Router** 监听，Flash 使用 vLLM。两个 SGLang worker 服务分别在 31001、32002；cache_aware，cache threshold 0.8，balance abs threshold 32，各 DP=4、page=64。启用 hierarchical cache、write_through、direct I/O、cache report、metrics。Chat/Responses 处理器把请求 salt 传进生成请求，再进调度器；RadixKey 子键包含独立的 extra_key 和非空 salt，无盐用不同键。已取两实例，键文件摘要一致。该实现明确不把 salt 加到外部 L3/远程存储页键；本次启动参数未见选择外部 storage backend，不把进程内结论扩大到可动态挂载的 L3。 |
| GLM-5.3-Flash（.85:18300） | 实际监听者是 vLLM PD Router，镜像前缀 b697e5b05494；两个 .85 P 服务 28483/28493，一个 .86 D。P 用 cache_aware、D 用 round_robin、Mooncake；复用 prompt IDs 与 P 的 length-cap 开关均启用。两个 P 镜像 a6673f40e7a3，启用 prefix caching、prompt tokens details、block=64。vLLM 在首个完整 block 上将非空 salt 加入 hash，后续块继承父 hash；Mooncake 调度器传 request.block_hashes。Messages 处理器也将 salt 传入 Chat 转换。两台 P 服务的键文件摘要一致。D 的传输长度只统计本次传输量，历史前缀命中长度需单独读取。 |

两处的前缀都受实际模板/effort、工具与输入 token、页/块对齐、worker/rank 选择、负载与淘汰影响。`cache_aware` 只是选路策略。测试固定前缀、模型、origin，不仿真调度、并发、真实分词、P/D 传输或逐层存储。真实首条命中率/命中长度没有测量；同一 origin 也可能把请求分给不同 worker。

只读采样（两个 .59 worker 的 `sglang:cached_tokens_total` 分别 459565056、1142301824；两个 .85 P 的 `vllm:prefix_cache_hits_total/queries_total` 分别 523699712/566415155、709421568/749610665）说明这些进程有过命中。这些是各端点的累计样本。切换增量需按时间取差值，单笔用量和重复计费需按请求 ID 对账。.59:30000 与 .85:18300 业务端口的 GET /metrics 分别 404、405，Flash Router 指标端口是 28301。

## 客户端与账本

- 两模型均验 Chat、Responses 的 JSON 和 SSE；Flash 另验 Messages 的 JSON 和 SSE。GLM-5.3 不声明 Messages，两条绑定都没有声明 count_tokens。旧 TLS 的外层 ACL 不开放 Messages；Flash 的历史对照实际经过旧私网 HTTP，该入口没有旧 TLS 用量账本。候选只在测试 ACL 中显式放行这些端点。
- Chat 读 `usage.prompt_tokens_details.cached_tokens`，SSE 验带用量的尾块和 [DONE]；Responses 读 `input_tokens_details.cached_tokens`，SSE 验 `response.completed.response.usage`。Flash Messages 读 `cache_read_input_tokens`，验 message_start 与 message_delta；账本总输入为未缓存输入 + read + creation。验证输出计数、终态、每个请求只有一次 dispatch 和一条计量记录。上游的 9、0、缺字段在客户端均原样保留。Chat 不请求用量且 origin 没给 usage 时是 `usage_src=missing`；调用方 force_include_usage 策略开启时旧、新 TLS 均实际向 origin 请求尾部用量。
- .59 当前 Chat 的 `UsageProcessor._details_if_cached` 在计数非正时省略 details；其 Responses 序列化器在内部无 details 时可输出显式零。Flash 的 Chat details 受开关及可用计数控制，Messages 转为未缓存/读/写拆分。正数、零和缺失分别测试**入口收到的字段**。各版本和协议实际返回的组合可能不同。
- 基线 v1 账本的数值 `cached` 把缺失与零都写为 0（旧 TLS 同口径）。保留这个兼容列，同时写 `cached_measured`：上游 9 → 9，显式 0 → 0，未给计数 → null，正常输入/输出计数仍可用。这里的“measured”仅表示观察到上游字段，并不鉴别引擎自己合成的零。该列与整合补丁 `7ee790c` 共用同一组结果，只统计一次。另一个基线差异是同一已认证 GLM 渠道内两个显式客户端盐被同一个后端盐覆盖：本提交将非空字符串盐纳入该渠道的 HMAC 子分区，不动无盐渠道的既有键。

## 复验与证据边界

用 [旧/新交接测试](../tests/test_glm_cache_legacy.py)、[逐模型 wire/账本测试](../tests/test_glm_cache_wire.py)、[固定 worker 键函数加载器](../tests/glm_origin_keys.py)。两份键源码放在同一只读 fixture 目录；先校验完整文件摘要，再只执行指定的类/函数，在 CPU 上以合成 token/固定 genesis 运行，不导入引擎、不需要 GPU。未设置 `GLM_CACHE_KEY_FIXTURE` 时使用普通盐敏感 mock。验证现役键实现需加载对应 fixture。

~~~sh
# 在含本提交及 legacy_binding_cache runtime 的整合 checkout 中
cargo build --offline --locked --bin tokmo-gateway
export RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway" PYTHONPATH="$PWD/src"
export OLD_RUST_SHIM_BINARY=/path/to/historical-local-gateway
export SHIM_GLM_EDGE_SNAPSHOT=/path/to/pinned-snapshot   # 内含 shim、shim-tls 源文件
export GLM_CACHE_KEY_FIXTURE=/path/to/pinned-worker-keys
python -m pytest -q tests/test_glm_cache_wire.py tests/test_glm_cache_legacy.py
~~~

最终复验基于 `7a76ac6` → Rawls 运行时 `9780ec09b3e8e04cda5ef3bf84dd62a6f306014b` → 本提交。固定键源码模式跑完 14 项 GLM 专项；加 GLM 协议、私网准入、候选配置回归共 **70 passed**，运行时 `legacy_binding_cache` Rust 测试 **3 passed**。基线在两模型均未保留显式子盐、账本无法区别未知/零；只加计量与子盐修正、没有 Rawls 实现时，两个首条交接用例仍按预期失败（Rust 发出了请求级盐）。最终本地验证二进制 SHA-256 `792f1a0e9424e73f2bccdb12361fcf2369da84e7acd908ce540fee084cdf4cd0`。

本地路径及摘要：

- 旧两层：Python snapshot `/private/tmp/wg-shim-release.neaTkf/k3ref`，打现役 hook 后的 HTTP/TLS SHA-256 分别为 `55c2468ea2731af591d62d26551fef851de71e3f9ba22be92492eecde74f2934`、`57fcda4d8bdacc50d7f5bb5fea46364505ab5ec777f4def0639457afe9499c72`；委派 helper `0e1ec17ef6404ff96ca1222a5edf4afce1953fba940a7876464381b610657f46`。仅复制代码，使用合成认证表、私钥和 loopback 路由。历史本机 Rust `/private/tmp/plain-wire.lo1p4A/old-gateway`，SHA-256 `f088639c1a0f41a328b9991e8eda578efd7978d7144e48f05b90d11798b2a028`；其留存 transport 源码与 3758919 相同。与[现场记录](responses-history-cutover-20261206.md)中的 Linux ELF 比较时，以协议表现为准，二进制字节一致性未验证。
- 固定源码与复验结果：`/Volumes/u/private-evidence/glm-cache-7a76ac6-iEmKOxrh`。SGLang radix_cache.py SHA-256 `9423d03abaf5918aa2de7f49dd1c4e2575d943fa555817bd67f8baa0a1b57ede`，vLLM kv_cache_utils.py `ec512ea68a5f20352a61f9027b4bba1e1fd98487ae3bf00e3b67189ea87a2c8d`。
