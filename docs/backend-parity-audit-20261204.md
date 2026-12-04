# 2026-12-04 二次复核：官方、线上与新 binding 的遗漏

结论：首次联调确实漏掉了生成控制和现役兼容规则。已修复可在代码与本机组件层验证的遗漏；**仍不能宣布具备线上完整替换条件**。尤其最优实验归档的引擎 parser 配置不能直接用于带思考预算的完整协议验收。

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

1. **引擎能力与配置。** 最优实验归档 `experiment-b300-92-93-4p2-1d8-dspark-eplb-dynamo-20261202/prefill-92-{0,1,2,3}.sh` 和 `decode-93.sh` 使用 `--reasoning-parser none`，sidecar 使用 `--dyn-reasoning-parser deepseek_v41`。这不能证明引擎会执行思考预算或在思考结束后才启用 Schema/工具语法。现有 sidecar 会拒绝无引擎 parser 的显式预算；无 parser 时语法从首 token 生效也可能改变思考行为。隔离验收须核实实际引擎支持对应 parser、报告 vllm-proto >= 0.6，并支持 Dynamo 的逐请求 reasoning gate。修改配置后的性能也须重测，不能沿用旧最优数字。本轮没有改实验归档或生产配置。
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
