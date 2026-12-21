# 2026-12-05：DeepSeek 缺省性能档与显式采样规则

## 当前规则

DeepSeek Flash 新 binding 使用 `profile=performance-default-v1`。策略只在 Shim 的模型层执行，Router / Dynamo 负责协议承载与引擎执行。K31 保持 `official-first-v1`。`compat-v1` 保留旧回放语义，已有绑定不会因二进制更新而自动切换。

- 客户没有指定采样或思考控制时，采用候选性能采样：thinking 缺省开启、temperature=.1、top_p=1。工具定义、历史、输出上限和停止条件保留。这是本服务为性能选择的采样默认值，官方 thinking 模式另有默认值。
- 客户指定 temperature、top_p、penalty、seed、top_k/min_p、思考模式、effort 或思考预算等任一控制时，整组退出性能档，避免只指定 top_p 却被隐含性能温度覆盖。显式0和null不会按未传处理；输出 schema 和工具定义本身不触发退出。Responses 中传入 reasoning 对象（包括仅包含 summary 的对象）会启用显式策略。
- 显式控制按 Flash 官方规则：thinking 时 temperature=1，忽略 presence/frequency penalty，top_p 缺省1、低于.95归一到.95；non-thinking 保留合法 temperature，缺省/null为1，top_p固定1。temperature范围0–2；Chat top_p须大于0，Responses/Messages可传0并按模式归一。非法类型/越界值在转发前拒绝。
- effort 的 minimal→low、medium/xhigh→high、ultra→max。显式 thinking 模式优先；Messages adaptive按开启处理，budget_tokens和top_k按官方忽略。内部 Messages 用 adaptive 承载无预算的 thinking，避免原生 Anthropic enabled 强制预算校验。Dynamo Responses 的固定枚举没有max，Shim通过原生 template extension保留max等级，不降成high。
- 官方没有明确覆盖的旧扩展仍保留线上语义，例如 Chat `reasoning_effort:null`关闭思考（显式 thinking 模式优先）。三种协议分别验证 null 的含义。

官方依据（2026-12-05核对）：[思考模式](https://api-docs.deepseek.com/guides/thinking_mode/)、[Chat采样](https://api-docs.deepseek.com/api/create-chat-completion/)、[Responses采样](https://api-docs.deepseek.com/api/create-response/)、[Messages兼容表](https://api-docs.deepseek.com/guides/anthropic_api/)。本次验证范围为采样和思考控制，官方服务端工具能力另行核验。

## 历史性能证据

本次 DeepSeek 对照发现：压测源配置、客户端实际发送参数、Shim 规范化后的引擎参数是三个不同阶段。对比性能回归时，除了源配置，还需核对最终发出的请求。

## 已验证的差异

原压测客户端在启动前处理 `reasoning_effort:null`：删除字段，禁止自动 effort 探测。旧直连 Dynamo 因 effort 缺省而使用 thinking，保留 temperature=0；现行 Shim 同样使用 thinking，按既有公开兼容策略将 temperature 规范为1，并补 top_p=.95。

64条等距抽样、真实旧/新 Dynamo wheel、真实 Rust Shim 和同一 tokenizer 的捕获结果：三条路径64/64输入 token hash一致，均为 thinking；工具定义与历史均保留。旧服务发现快照和成功工具回执也证实旧链路已经开启工具解析。不得把差距归因为“新版本才开启工具调用”。

在同一套候选 P/D 上，用这64条请求交错执行三轮，各192次，C64、输出上限1024、natural EOS、缓存比例99.94%，得到：

| 有效策略与入口 | DSpark接受率 | 平均TTFT | 平均请求用时 | 平均输出token |
|---|---:|---:|---:|---:|
| 旧策略：直连，temperature0 | 62.741% | 0.616s | 1.819s | 313.4 |
| 新策略：直连，temperature1/top_p.95 | 60.534% | 0.690s | 2.171s | 464.7 |
| 新策略：Rust Shim，temperature1/top_p.95 | 60.465% | 0.642s | 2.156s | 451.0 |

576次正式请求、192次预热全部成功。仅采样变化复现约2.21个百分点的接受率下降，与此前全量对照的2.10个百分点接近。小并发测试定位了其中一个原因，全量高并发下的收入和吞吐影响仍待测量；估算长度变化时需控制输出随机性、上限和请求分布。

当时的调查保留兼容策略、未更改公开模型行为。后续明确选择了本页“当前规则”的缺省性能档；Run003 的配置按当时记录保留。

## 下一轮对照要求

- 分别归档源配置、客户端 resolve 后配置、请求关键字段和实际引擎 token hash/采样/停止控制。分别处理 null、字段缺省和显式 none。
- 当前固定客户端对已 resolve 的“effort缺省”配置再次 resolve 可能触发 auto 探测；CLI只执行一次 resolve，源配置与有效配置分开保存。
- 同机比较直连与 Shim 时使用相同有效采样、输入、缓存状态、输出上限、并发和时间窗口；工具与必要历史保留。
- 区分 CPU、链路和引擎证据。此前1Gb/s测试入口在3072并发达到约972Mb/s，而平均转发CPU只约4.17核；扩容需先解决网口瓶颈。
- 下一轮验证缺省性能档时，压测客户端实际请求须同时省略 temperature/top_p/effort。固定客户端源配置的 `reasoning_effort:null`只用于禁止auto探测，客户端resolve后会删除它；不能把它直接当HTTP字段发送。64条实际输入hash及有效采样必须重新捕获，与历史greedy基线核对后再清缓存压测。显式控制另做官方规则回归。

## 可靠性验收

此前缺省策略实现提交 `2a9b706`：11项Rust原生测试（含冻结兼容向量）、284项集成/多模型回归、8项参数别名边界检查通过。干净Linux构建已更新两台独立候选入口，生产未切换。用真实旧/新Dynamo wheel和实际模型tokenizer检查64条长上下文，共7,396,146输入token，64/64输入hash与停止控制一致，均为thinking、temperature0，新入口top_p1。该次离线检查只调用了 `_snapshot_body`，遗漏了上层 `body(spec)` 自动补入的 temperature=.1。实际发包需检查完整调用链。Run004 实际为客户端 .1 → Shim thinking 温度1/top_p1；该组数据归入对应策略的对照组，greedy 缺省档另测。

候选两台真实GPU三协议/工具/历史/结构化输出回归各16/16通过，另有12项三协议缺省参数生成检查通过。上述检查覆盖配置和功能，高并发吞吐恢复情况待全量验收；串行冒烟记录请求总用时，TTFT 需单独压测。部署时显式profile更改与二进制配套回滚；Python回退也须使用支持此profile的版本。

通用 Rust HTTP client 的隐含 TCP_USER_TIMEOUT 修复见提交 `0fb68ee`。干净 Linux 构建已更新两台独立候选入口，两边真实三协议回归各16/16通过；私有网络 ACK 丢失故障注入3/3通过。连接超时、TCP保活、连接池空闲期限、模型空闲/总期限须分开管理；已开始输出的流不得自动重放。

原五条失败缺底层 errno，无法回溯断言均由该缺陷造成。网络故障恢复情况及全量失败率仍需另测。生产服务未改动。

## 0、0.1 与官方温度的同机比较

2026-12-05，保持同一候选 D、top_p=1、thinking、64条输入、natural EOS及1024输出上限，按三种顺序轮换；每组192次，576次测量全部成功。下表记录 C64 诊断结果，满载数据另测。

| 实际引擎温度 | TTFT均值 | TPOT均值 | 输出token/s | 平均输出token | 推测解码接受率 |
|---|---:|---:|---:|---:|---:|
| 0 | .647s | 3.615ms | 5,378.6 | 334.2 | 63.30% |
| .1 | .656s | 3.518ms | 5,571.5 | 362.2 | 62.37% |
| 1 | .643s | 3.427ms | 5,859.1 | 433.5 | 59.44% |

三组输出长度不同，且均有请求触及输出上限。比较满载收入时还需统一负载并核对实际计费。.1相对0的TTFT增加9ms、TPOT没有劣化，按用户偏好选择.1作为下一轮缺省候选值；两者性能是否相同，需用 C3072/A4608 全量运行与 92/93 正式窗口比较。温度 0 走 greedy，.1 走随机采样，两种执行路径和输出需分别验证。

官方Flash thinking忽略客户temperature，等效温度1；top_p缺省1（允许.95–1）。客户显式传.1仍按这一官方规则处理；本服务对完全未传控制参数的请求使用.1，是明确的自建性能策略。K3.1官方固定1/.95，不应用这次DeepSeek缺省变更。

压测工具修复为显式开关 `omit_default_temperature=true`，完整运行 resolve、AttemptInput、Rust请求准备及最终分段正文后再验证字段缺省，不能只测试底层snapshot拼接。GitHub工具提交 [`685d659`](https://github.com/tokmo-infra/perf-benchmark/commit/685d659)；显式0/null及原有默认行为保留。之前暂停 Run004 是为了纠正测量归类，.1 仍可作为独立档位测试；保留全部结果及取消事实。
