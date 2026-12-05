# 2026-12-04 二次复核：官方、线上与新 binding 的遗漏

> 后续规则变更：用户指定 K31 官方优先、线上兜底；当前实现与新验收以 [K31 对齐记录](k31-alignment-20261204.md) 为准。本文的 compat-v1 对照保留为当时的历史证据。

结论：首次联调确实漏掉了生成控制和现役兼容规则。已修复可在代码与本机组件层验证的遗漏；**仍不能宣布具备线上完整替换条件**。尤其旧实验运行时和产物不能直接用于带思考预算的完整协议验收；本地 parser 候选配置已另行准备，尚未部署。

本轮没有访问、施压、登录、修改或重启 92/93。线上依据为已有归档；官方依据为文档 GET，没有调用厂商生成接口。真实 Shim、Dynamo HTTP、Router、媒体 Worker 均在 loopback 运行；推理引擎/P-D 返回合成数据，不加载模型。

## 修复的遗漏

| 遗漏 | 原行为与影响 | 修复与验证 |
|---|---|---|
| Dynamo Messages 的结构化输出 | output_config 被保留为上下文元数据，format 没有进入采样约束；返回 200 不等于执行 Schema | format 的 json_schema 模式转为共享 response_format；三协议 JSON/SSE 均检查实际 guided JSON 约束，含嵌套对象、enum、required、additionalProperties |
| Dynamo Messages 的思考控制 | disabled 没有送出明确 false；effort 与 enabled budget 丢失，adaptive 没有保留模式 | 统一进入 template args、reasoning_effort、StopConditions；校验非法类型/预算/Schema；HTTP 拒绝发生在引擎调度前，随后有效请求可恢复；top_k 溢出不再变成关闭哨兵 |
| Kimi effort 兼容 | 新 binding 绕过旧 Shim，只迁了固定采样值；medium/none/xhigh/null 等没有映射 | 恢复 Chat 与 Responses 各自的现役映射、缺省和 Chat thinking.disabled 翻译；在实际 Router 后的 P/D 请求中断言，不给 Router 增加模型策略 |
| Kimi Responses 缺省与历史 | 原来强制 store=false、拒绝 previous ID 的规则遗漏，新路径可能落入后端默认保存；stream=null 未归一化 | 缺省 stateless owner，store=false；默认/null stream=false；非 null 历史引用转发前 400，错误 code=unsupported_parameter；显式 Shim local owner 仍可用于独立试验 |
| Responses 图片对象形态 | Dynamo 适配了 image_url 对象，Kimi Router 新路径遗漏 | 两条 binding 在已知图片槽位规整为字符串并补 detail；两后端 PNG/BMP 的对象/字符串形态经真实 Worker 和 HTTP 回归 |
| 新增整体超时 | 新 binding 默认 300 秒，旧 Shim 没有整体期限，长生成可能被提前截断 | 恢复缺省/null 无整体期限；显式正数期限仍有效，连接超时仍 10 秒；既有超时/断开取消测试保留 |
| K31 Router 路径缺少流终态检查（本次追加） | HTTP 200 后上游无终态 EOF，Shim 直接结束；非法成功终态也会透传 | 增加通用原生流检查，不套用 Dynamo 的用量投影。三协议提前 EOF / 非法终态共 6 项故障回归修复前全部失败；修复后返回流中错误，正常增量、可选 usage 与恢复请求保留 |

同时缩小 Kimi named→required 的匹配条件，缺少名称的非法对象不再被直接修复成 required。Kimi Chat 的原生 H.264 MP4 经 Worker、Shim、Router 后字节完全保留；MOV 转 MP4 后仍以一个 video_url 输入发送，没有在 Router 再转码。视频理解和张量一致性不在这些测试的证明范围内。

## 线上对照证据

工作区 ai-infra 中的归档只读使用：

- `outputs/ds41-sampling-audit-20261204/shim-a1.json` 与 `shim-a2.json`：112 组控制参数与 HTTP 状态一致。已提取为仓库内 [脱敏 fixture](../tests/fixtures/deepseek-public-controls-20261204.json)，只包含参数和状态，删除输入/输出、请求 ID 和地址，保留源 SHA256。新链路逐项对照通过；这不是重新测试线上。
- Kimi 旧策略由 `outputs/deepseek-official-compat-audit-20261203/shim-a1-rules.json` 的完整规则、`outputs/k31-stop-400-investigation-20261204/shim-a1-audit.json` 的当天模型覆盖，以及 `outputs/k31-shim-param-fix-20261204/shim.candidate.py` 核对。分清完整快照与局部覆盖，没有把局部 JSON 当成整份配置。
- `outputs/dsv41-r10-section2-20261123-2220/wire/M-json_schema-sse.json` 记录了 Messages JSON Schema 成功；生产镜像归档 `production-b300-4p2-2d8-20261109/images/prefill/runtime/vllm/entrypoints/anthropic/serving.py` 也明确将 format/effort/budget 送入生成控制。故不能以“官方 Messages 只支持 effort”为由删掉现役 Schema 扩展。
- Kimi `production-b300-2p2d-20261120/README.md` 的 R9.3 记录了原生媒体保真、单 MP4 路径和 Router 3600 秒期限；旧 Shim 的 ClientTimeout(total=None) 是新 binding 缺省期限的对照来源。
- 首次报告中的 stop、工具 ID、模型别名、聚合媒体解码预算错误和恢复测试随完整回归再次执行；没有把模拟错误说成实际分词/模型边界测试。

## 官方对照及有意保留的差异

2026-12-04 重新查阅 DeepSeek 官方页面。Kimi 的 `.md` 地址抓取失败后，改用官方 HTML Messages / Responses 页面成功读取；嵌套字段定义另与 12-03 官方快照交叉核对。

| 项目 | 官方依据与新 binding 的边界 |
|---|---|
| DeepSeek Messages | 当前托管 API 的 budget 被忽略、max_tokens 可省略、output_config 仅支持 effort；本服务保留现役 max_tokens 必填、enabled budget 校验/执行和 Schema 扩展，不能称为完全同一规则。[官方说明](https://api-docs.deepseek.com/guides/anthropic_api/) |
| DeepSeek 采样与历史 | 当前 Flash 的 top_p/档位规则与现役 compat-v1 不完全相同；保留已归档入口规则。官方 Responses 无状态，本服务 DS 历史续接是扩展。[思考](https://api-docs.deepseek.com/guides/thinking_mode/)、[Responses](https://api-docs.deepseek.com/guides/responses_api/) |
| Kimi effort、固定值、工具 | 官方原生档位为 low/high/max，默认 max；现役 Chat 有别名兜底，Responses 缺省 high。固定参数的非法显式值被 Shim 归一化；named→required 保留必须调工具的意图，但不保证指定函数。这是兼容例外。[模型参数](https://platform.kimi.com/docs/api/models-overview) |
| Kimi Responses 历史 | 官方响应 store=false、previous_response_id/conversation=null；新 binding 的缺省 stateless 与现役入口均不提供 previous ID 续接。请求非法引用保持现役公开拒绝。[Responses](https://platform.kimi.com/docs/api/responses) |
| Schema、缓存与停止词 | 官方 Kimi Messages 支持结构化输出；其停止词数量/字节限制、缓存写入分档和 TTL 属于独立验收项。不能把 Dynamo 通用 stop 范围或本地容量 LRU 说成 Kimi 官方规则已实现。[Messages](https://platform.kimi.com/docs/api/messages)、[缓存](https://platform.kimi.com/docs/guide/context-caching) |

## 部署前仍阻断的事项

1. **引擎能力与配置。** 最优实验的历史运行使用引擎 `--reasoning-parser none`、sidecar `--dyn-reasoning-parser deepseek_v41`。后续已按用户要求把本地 `prefill-92-{0,1,2,3}.sh` 和 `decode-93.sh` 改成引擎 `deepseek_v41`，旧配置保存在 reference，详见实验目录 `REASONING_MEDIA_CANDIDATE.md`；没有部署到 92/93。旧 wheel lock 未替换，新 Linux frontend/sidecar 仍须从 Dynamo a9c2e2 构建并冻结摘要。隔离验收须核实引擎实际报告 parser 和 vllm-proto >= 0.6，并执行逐请求 reasoning gate。无 parser 时显式预算会被拒绝、语法从首 token 生效可能改变思考行为。新配置的性能须重测，不能沿用旧最优数字。
2. **真实模型。** 思考关闭/各强度与预算、Schema 最终正文、工具调用后答案、正文 stop/EOS、token 边界、实际视觉理解及媒体大小临界值仍需 GPU。模板和 sidecar 控制测试不等于模型结果。
3. **真实 P/D 与多实例。** 冷写热读、P 侧命中相关性、KV 交接期间取消/回收、两个 Shim 的共享授权历史、故障切换、旧 response ID 迁移与逻辑会话亲和未完成。local LRU 不能替代共享存储。
4. **托管平台及客户入口。** TTL 5m/1h、缓存创建/思考 token 的真实明细、URL 取图、Files/搜索执行器、Dynamo 独立 token 计数、客户鉴权/吊销/限流、审核及腾讯 1000 次 EOS 专项未验收。未实现或未测的字段不补造为零。

上述项目按 `PD_FUNCTIONAL_ACCEPTANCE.md` 保持未验收，不能用本机 200、参数透传或旧版线上结果勾选通过。优先安排 DeepSeek 的隔离引擎能力与模型验收，再做 Kimi；不借用现役 92/93。

## 版本与复验

- Dynamo：`develop/shim-backend-contract`，`a9c2e2270f67363117a3ab1ac42b77e1cd881752`；通用协议修复，无模型名称分支。
- Shim：`develop/backend-integration`，本文件随二次复核修复提交；起点 `a8f36a037993b8e2b713e6675058701e54f8fceb`。
- Router：`1054492d5a27e7df3e93e67d1cbc8c190cc89714`，本轮无需修改。

首批 29 项补充用例在修复前为 **20 failed / 9 passed**。修复后完整 Python 3.10/3.14 回归均为 **353 passed、2 skipped、169 subtests passed**，其中新增 `test_parity_audit.py` 153 项、媒体 HTTP 从 12 项扩展到 18 项。两项跳过仍是 Linux GLM 参考抽帧，未伪装通过。

Dynamo Anthropic 转换/流解析 **103 项**、独立 gateway HTTP **5 项**、vLLM sidecar **133 项**通过。sidecar 回归覆盖 Schema 原生 gRPC 约束、预算、无 parser/旧协议拒绝，以及已有取消/usage/stop 路径。Rust 格式、diff 检查通过，定向 clippy 通过（依赖包已有 warning）。复验环境与命令见 [backend-contract](backend-contract.md#本地复验)。

## DS 与 K31 的实际分流

本节为 2026-12-04 后续追加检查，起点 Shim `efb6dd4`。以下是 [当前联调配置](../configs/backend-bindings.loopback.json)，不是线上部署状态；两个后端仍是多模型共用组件，模型与后端的关联由 binding 配置决定。

```mermaid
flowchart TD
    C[客户：Chat / Responses / Messages] --> S
    subgraph SHIM[Shim 网关及媒体 Worker]
        S[模型别名解析为 canonical model] --> B[按 model 读取 binding 和显式 route]
        B --> DS[DS compat-v1：采样、思考、历史、公开用量]
        B --> K[K31 compat-v1：固定参数、effort、无状态历史、工具兼容]
        DS --> DM[Shim Worker：deepseek 图片 profile；视频未开放]
        K --> KM[Shim Worker：kimi-live-v1 图片；仅 Chat 视频]
        DM --> DB[选择配置中的 Dynamo 后端]
        KM --> KB[选择配置中的 Router 后端]
    end
    DB --> D[Dynamo 通用协议、P/D 调度、KV、取消]
    KB --> R[Router 通用协议转发、P/D 调度、KV、取消]
    D --> DE[DS 引擎：模板、原生 processor、推理和真实计量]
    R --> KE[K31 引擎：模板、原生 processor、推理和真实计量]
    D -. 返回 .-> DP[Shim：Dynamo 用量投影、工具还原、终态检查]
    R -. 返回 .-> RP[Shim：原生流终态检查、工具还原、错误处理]
    DP --> C
    RP --> C
```

图中的 Worker 仅用于有媒体的请求；文本请求直接转发。模型 processor 的解码、模型规定的抽帧和张量化保留在引擎侧。新 Router 实例实际关闭两类旧媒体 Worker，再设置 binding 的 `router_media_disabled=true`，避免重复转码；配置声明本身不能证明线上进程已经关闭。

实际分支点是 [resolved_model / ContractGateway](../src/shim/shim_contract.py)、[prepare_backend_request / _adapt_kimi](../src/shim/shim_backend.py)、[adapt_ds_sampling](../src/shim/shim_protocol.py) 和 [MediaAdapter.transform](../src/shim/shim_media_adapter.py)。模型兼容规则目前按明确 canonical ID 分支；`profile/version` 用于绑定、隔离和策略版本标识，**还不是配置一个任意新模型名就自动加载策略的插件系统**。

| 区别 | DS | K31 |
|---|---|---|
| 联调模型 / 后端 | deepseek-4.1-flash → deepseek-v4.1-flash-1017 → Dynamo | kimi-k3.1-pro-highspeed → kimi-k3.1-pro → Router；仅为此配置显式别名，不推断生产版本/SLA 等价 |
| 参数 | 思考开启时有效 temperature 固定 1；关闭时保留有效显式值；Chat 缺省 top_p=.95 | 显式 temperature/top_p 归 1/.95；Chat/Responses penalties=0，Chat n=1；省略值不统一强行补齐 |
| 思考档位 | 按 DS 三协议控制，Dynamo 接收预算、effort、生成约束 | Chat none/minimal/null→low，medium→high，xhigh→max；Responses 默认 high、max/xhigh→high；Messages 不套用 Chat 的 effort 别名 |
| Responses 历史 | 示例启用 Shim 单进程 local 存储与 previous ID；后端 store=false | 默认 stateless，后端 store=false，非 null previous ID 在 Shim 拒绝 |
| 图片 | Worker 的 deepseek profile，超出 profile 几何/输出预算时转换 | 原生静态 JPEG/PNG/WebP 经校验保留字节；非原生格式另走转换预算 |
| 视频与 URL | 三协议视频未开放；URL 取图未实现 | 仅 Chat 视频；原生合规 MP4 保留、MOV 转 MP4；Responses/Messages 视频拒绝；URL 取图未实现 |
| 流用量 | Chat 末 choice 含 DS 缓存读/未命中字段；Dynamo 强制实际计量 | Chat 默认不请求 usage-only 块；显式开启才返回；原生协议用量不套 DS 投影 |
| 工具与计数 | named 选择交给 Dynamo；没有独立 Messages count_tokens | Chat/Responses named→required，是兼容降级，不保证指定函数；count_tokens 仅转 P，精确计数待真实 tokenizer 验证 |

再次 GET 官方文档确认：K3 的 `thinking` 开关不受支持，原生 effort 为 low/high/max、默认 max；固定参数的其他值应报错。当前 compat-v1 接受旧写法、归一化固定参数，以及 Responses 默认 high，必须记为兼容差异；尤其不能把收到 thinking.disabled 后返回 200 写成“已关闭思考”。[官方模型参数](https://platform.kimi.com/docs/api/models-overview)；官方 Responses 的无状态响应字段与本服务 DS 扩展/K31 默认分别记录。[官方 Responses](https://platform.kimi.com/docs/api/responses)

新加 [混合模型 HTTP 回归](../tests/test_mixed_models_http.py) 19 项：同一个 Shim 中 DS/K31/DS 交替调用三协议 JSON/SSE；断言两个真实后端的调度记录、实际归一化参数、不同且稳定的缓存作用域、历史和计数入口。相同 1800×1800 PNG 经同一个 Worker 时，DS 输出缩小、K31 原字节保留，再发 DS 命中相同转换结果。两模型 URL 图、未开放视频在发送给后端前拒绝并能恢复。这里校验的是媒体字节/像素与组件控制，不是模型视觉理解。

## 对照功能验收文档逐项复核

依据工作区 `notes/vllm-pd/PD_FUNCTIONAL_ACCEPTANCE.md` 的全部 16 项及其前置/收尾要求。**本次只有组件验证；没有一项因此自动升级为“新部署的客户入口验收通过”。** 原厂比较须保持相同模型版本，最新托管文档不能替代本地 1017 / K31 权重的实测。

| 检查项 / 模板行 | 本机已确认的范围 | 仍欠的验收与差异 |
|---|---|---|
| 三协议、流式、用量 / 7–12、45 | 两模型 JSON/SSE 转发、协议终态、DS 计量投影、K31 usage 开关；本次补 Router 早 EOF/非法终态检查 | 真实客户入口默认模式、答案正确性、各协议字段全面对照；新增逐事件解析开销未压测 |
| 思考与强度 / 5–6 | DS 生成控制进入 Dynamo 参数和 sidecar；K31 按协议保留旧 effort 兼容 | 真模型默认/开关/各档位/预算效果未测；K31 关闭请求不得当作已生效；DS parser 和配套产物待隔离部署 |
| 长度、上下文、stop / 13–17 | DS 停止控制和 length/incomplete 语义；现役非法 stop/context 错误回放及恢复 | 真实 tokenizer 边界、最大输入输出、停止位置、K31 官方 stop 数量/字节上限未完成 |
| 多轮、中途 system / 27、46 | 历史/工具 ID/系统消息送达；DS local previous ID、K31 stateless、模型间隔离 | 模型确实使用历史及中途 system 未测；跨 Shim 历史、持久化、旧 ID 和稳定会话亲和缺实现/验收 |
| 内容、计量、count / 9、24、32–34、45 | DS 未知用量不补零，已知零保留；K31 原生块位置保留；计数入口分流 | 无乱码/训练片段、重复 JSON 键全量审计、真实缓存写入/思考明细、精确独立计数未测；DS 无 count 接口 |
| 结构化输出 / 35–37 | DS 三协议 JSON Schema 到实际 guided_json 约束；K31 工具 Schema/参数不被兼容规则改写 | 两模型最终正文按 Schema 验证、JSON object、Schema 与工具组合需真实模型；K31 不能以 mock 200 证明约束执行 |
| 搜索、模型特有能力 / 25–26 | 普通函数工具协议路径已检查 | 托管搜索/Files/其他执行器未接入；没有事实检索或模型特殊能力验收，不能写“与官方均不支持” |
| 图、音、视频 / 18–20 | 三协议内联图；DS/K31 不同 profile；K31 Chat MP4/MOV；拒绝 URL 与未开放视频 | 真模型识图、视频时序、原图与压缩图答案均未测；独立音频未接入；DS 视频未开放；URL 与支持 URL 的原厂存在差异 |
| 文件/请求大小 / 21 | 源码限制已定位：HTTP 256 MiB，内联图 40 MiB/解码 1200 万像素，视频输入 150 MiB，输出 profile 另有限制；媒体错误/413 回放可恢复 | 尚未逐类跑阈值前/等于/超出；原始文件、Base64、HTTP 总体不能混用；K31 原生图并非统一 4 MiB 输出限制；文件上传入口未接入 |
| 缓存、到期、用量 / 22–24、45 | 请求 HMAC 作用域区分模型；DS 已知 0/全命中与无效计数、K31 usage 投影路径；Worker profile 隔离 | 真实 P 冷写热读、请求 ID 关联、TTL/续期/淘汰、写入分档未测；Responses local LRU 不是 KV Cache 或原厂 TTL |
| 工具调用与回传 / 38–39 | DS 四种选择到原生转换；K31 Chat/Responses 的选择和 ID/参数/Schema 保留 | K31 named→required 是差异；串行/并行/跨轮/A→B 模型实际使用唯一回填值未测，Messages 全模式覆盖仍不完整 |
| 工具边界与恢复 / 40–42 | 非法生成参数在 DS 调度前拒绝；错误 ID/上下文/媒体错误脱敏回放与恢复；Unicode 参数保留 | mock 接受请求不等于引擎验证 ID；无匹配、空工具、未定义函数、长 system、工具失败后模型重试待测 |
| 思考中 EOS / 28 | 组件能区分截断/异常流和正常终态 | 腾讯 1000 次、空正文比例、top-5 logprobs 全部未测 |
| 内容审核 / 29 | 无可据此宣称的客户审核结论 | 默认/关闭/白名单配置与腾讯样本未测；不能把未接入写成“无审核且已验收” |
| 鉴权、错误、恢复 / 30–31 | 去掉伪造内部头、未知模型拒绝、公开错误脱敏、故障后恢复 | 固定隔离租户不是公网认证；缺失/错误/过期/吊销凭证及 401 必须由真实客户入口验收 |
| 增速限流、封禁 / 43–44 | 无客户策略实测 | 需平台配置与隔离租户验证；未知不写“无” |

前置项：版本、别名和 loopback 拓扑有记录，但没有新部署的客户入口、生产健康前后快照和逐 D 覆盖。收尾项：腾讯授信额度/欠费服务策略（99–101 行）、性能/容量/稳定性报告仍未做。当前不能放行替换线上；无需占用 92/93 即可完成的协议、隔离与故障回归已经在本机执行，模型/GPU/客户平台层按上述范围保持未验收。

本次最终复验：Python **3.14 和 3.10 均为 387 passed、2 skipped、169 subtests passed**；新增 19 项混合模型 HTTP、6 项 Router 流故障/恢复、5 项原生流字段/多 choice/心跳检查。两项跳过仍为 Linux GLM 参考抽帧。wheel 构建和 `git diff --check` 通过。Dynamo / Router 源码版本保持前述提交，Rust 单测结果沿用上轮证据；本轮完整 Python 回归重新启动了真实 Dynamo HTTP / Router 并运行组件联调。新增流校验性能尚未测。日志和摘要归档于 ai-infra 的 `outputs/shim-model-split-audit-20261204/<本次提交短号>/`。
