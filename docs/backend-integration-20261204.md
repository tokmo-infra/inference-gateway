# 2026-12-04：DeepSeek Dynamo + Shim、Kimi Router + Shim 联调

> 本页保留首次联调的版本与结果。后续仔细复查发现的参数丢失、默认值和媒体兼容遗漏，以及新增验证，见 [同日二次复核](backend-parity-audit-20261204.md)。不能仅凭本页的 194 项回归判定完整对齐。

本轮在 macOS arm64 本机运行真实 Shim HTTP 服务、真实 Dynamo frontend / Router，以及合成推理引擎 / loopback P/D。没有向 92/93 发请求、登录、部署、重启或清理缓存。线上对比使用已有归档；官方对比使用文档，没有调用付费厂商 API。**本记录是协议与组件联调结果，不能作为真实模型、P/D 缓存或生产发布的完整验收结论。**

## 版本和测试结果

| 组件 | 固定版本 |
|---|---|
| Shim 起点 | GitHub `tokmo-infra/inference-gateway` main `8ff6dc07dec903c72e71deca0da83c4f75bf5273` |
| Shim 工作分支 | `develop/backend-integration`，本记录随修复一同提交 |
| Dynamo | `develop/shim-backend-contract`，`171d1c8685d2f847e2ca8a5c497917affc9e20c3` |
| Router | `develop/shim-backend-contract`，`1054492d5a27e7df3e93e67d1cbc8c190cc89714` |
| 测试模型标识 | `deepseek-v4.1-flash-1017`、`kimi-k3.1-pro`；引擎输出是固定合成数据 |

Python **3.10.22 与 3.14.10** 的完整回归均为 **194 passed、2 skipped、169 subtests passed**。跳过的是要求 Linux FFmpeg/ffprobe 的 GLM 参考抽帧实片用例。新测试的分布：

| 测试 | 项数 | 真实组件和主要断言 |
|---|---:|---|
| `test_dynamo_http.py` | 89 | 实际 Shim→Dynamo HTTP：三协议 JSON/SSE、实际后端计数投影、缺失/非法计数、EOF、截断、思考、四类工具选择字段、调用 ID、采样、历史、超时/断开取消 |
| `test_router_http.py` | 27 | 实际 Shim→Router→模拟 P/D：Kimi 三协议、仅归一化显式固定参数、工具/历史字段、别名与未知模型、Chat 流式用量显式开关、计数接口、已归档错误与恢复 |
| `test_http_media.py` | 12 | 两条链路×三协议×PNG/BMP，实际独立 Worker 转换与透传；Kimi PNG 保持原字节 |
| `test_http_history.py` | 5 | 两条链路×JSON/SSE，显式 local owner、公开 store/previous ID、冲突拒绝、受信租户隔离；instructions-only 保存与续接 |
| `test_projection.py` | 9 | UTF-8/CRLF 逐字节分帧、多 choice 累计用量只出现一次、已知零/非法缓存计数、Messages 首帧等待真实用量 |

原有单测和可选 Router 回归也运行，包括参数子用例、原生媒体保真、Worker 作用域及转换幂等、Responses 工具形状与诊断字段。wheel 构建成功。Dynamo 近期 stop 修复另复验 **22 项 CPU 测试**：`test_stop_behavior` 19 项、frontend 按实际渲染启用门控 1 项、sidecar 保留 EOS/预算及部分流实际 usage 2 项，全部通过。后端联调默认不进普通 CI：须按 [复验命令](backend-contract.md#本地复验) 提供对应源码、Rust 构建环境和 Router 二进制；缺失时会明确 skip。

## 联调发现与修复

1. 原仓库的 `prepare_backend_request` 等接入模块没有接到实际 HTTP 入口。新增按模型显式 binding 的转发路径，直接复用这些模块，不重复经过旧 Shim 规则。客户凭证/内部控制头不透传；命名空间由受信上下文产生。
2. Dynamo 的内部流与公开语义不同：补齐 DeepSeek Chat 末 choice usage 和 cache hit/miss 字段、Messages 延迟首帧、Responses 终态/时间字段与未知可选计数处理。计数缺失和异常 EOF 返回错误；没有用零掩盖缺失。
3. DeepSeek Responses 默认请求丢失已生成的思考。Dynamo 需要显式选择思考返回，Shim 在此模型 binding 中补上选择；JSON `reasoning_text` 与 SSE 增量均验证通过。仅传 instructions 时补出等价的空 input 集合，以满足后端类型要求。没有在共享 Dynamo 中加入 DeepSeek 默认策略。
4. Responses 需要明确的历史 owner。增加显式本地有界 store，验证先保存再完成、分支、store=false、隔离和公开回显。两台 Shim 共享历史、持久化、旧 ID 迁移仍未实现，不能用 local 模式替代。
5. 在使用新 binding 的配置中，未知模型返回 404，避免 highspeed 拼写/别名漏配后落到其他模型。测试通过显式别名映射验证实际 P/D 收到正确模型名。
6. 媒体解码预算超限仍返回 413；提示改为聚合解码内存预算，并在原错误有可靠数字时返回限制值和拒绝时已计入字节。删除误导性的“换多模态模型”建议。没有更改引擎内存限额、图片尺寸或历史内容。

## 线上记录与最近问题复核

以下证据位于工作区 `ai-infra`，均为已有记录；本轮没有重新施加线上流量。

| 已有证据 | 本轮复核 | 边界 |
|---|---|---|
| `outputs/ds41-sampling-audit-20261204/REPORT.md` | 复用现役默认/显式/null/关闭思考的兼容口径；新增真实 frontend 参数断言 | 不能据此证明新引擎采样输出已逐题等价 |
| `notes/vllm-pd/dsv41-flash/production-b300-4p2-2d8-20261109/DELIVERY.md` 的 R11.5/R11.6 | 关闭思考空字段、三协议 stop 透传；复验 Dynamo 既有正文 stop 门控测试 | 模板实际渲染、真实 token 停止位置、256 条线上旧版记录不是新版上线结果 |
| `outputs/k31-shim-param-fix-20261204/README.md` | temp=1、top_p=.95、Chat n=1/penalties=0，仅归一化显式字段；named→required；工具 schema 内同名字段不改 | 这是现役兼容策略，不能写成官方对非法显式值的处理 |
| `outputs/k31-stop-400-investigation-20261204/findings.json` | highspeed 别名明确选中 Kimi；未知模型 404；上下文错误保持 400 并可恢复 | 不冒称已回放客户原始请求；模拟错误不测实际分词边界 |
| `outputs/k31-tool-id-400-investigation-20261204-1654/findings.json` | Kimi 工具调用/回填 ID 与 Unicode 透传；错误消息去内部信息；DeepSeek Messages 使用实际返回的 toolu ID 回填 | Kimi 严格配对校验仍属于引擎；本轮没有重新执行运行容器源码或模型工具链 |
| `outputs/k31-media-413-investigation-20261204/findings.json` | 三协议注入已归档解码预算错误，验证 413、两项数字、正确文案、后续恢复 | 只模拟错误报文，没有分配 716 MB 媒体或修改生产预算 |

## 官方对齐与明确差异

核对日期 2026-12-04。DeepSeek 公共 `deepseek-flash` 的当前版本关系见 [模型文档](https://api-docs.deepseek.com/)；本服务使用内部注册名和现有别名。不同模型版本或托管平台能力不混同为引擎能力。

| 项目 | 本轮结论与依据 |
|---|---|
| DeepSeek Chat usage | 末个 choice 块携带累计量，hit/miss 与 cached/总输入相符；不额外加 usage-only 帧，符合当前 [Chat 文档](https://api-docs.deepseek.com/api/create-chat-completion/) 的字段/位置。计数为合成引擎事实，真实 token 准确性未测。 |
| DeepSeek 思考 | 非空 Chat reasoning_content、Responses reasoning_text 分开返回；原生 Responses 默认缺口已补齐。实际开关/强度和模型行为待 GPU 验收。依据 [思考文档](https://api-docs.deepseek.com/guides/thinking_mode/) 与 [Responses 指南](https://api-docs.deepseek.com/guides/responses_api/)。 |
| DeepSeek 采样 | 保留现役 compat-v1，Chat 缺省 top_p=.95；官方当前 Flash 缺省/非思考 top_p 及档位别名规则存在差异。没有在本次联调中悄悄替换兼容口径。依据 [思考文档](https://api-docs.deepseek.com/guides/thinking_mode/)。 |
| DeepSeek Messages 参数 | 官方 budget_tokens 忽略、max_tokens 可省略及 temperature 范围与通用 Anthropic 后端规则并不完全相同。当前保留有效采样兼容和原生校验；这些边界未完成逐项实测，不能宣称全量官方一致。依据 [Anthropic 兼容文档](https://api-docs.deepseek.com/guides/anthropic_api/)。 |
| DeepSeek Responses 历史 | 官方是无状态服务；本服务为现役客户兼容保留可选有状态续接，是扩展。多实例共享历史待接入。依据 [Responses API](https://api-docs.deepseek.com/api/create-response/)。 |
| Kimi 固定参数与工具 | 官方固定参数的非法显式取值会拒绝；现役 Shim 归一化后接受。指定名称转 required 也不保证只调用指定函数。这两项是明确兼容例外，不能写成同义等价。依据 [模型参数](https://platform.kimi.com/docs/api/models-overview.md)。 |
| Kimi Chat 流式 usage | 新 binding 默认不开启；显式 include_usage=true 时只有一份末尾 choices=[] 用量块；省略/false 不公开该块，已联调。依据 [Chat 文档](https://platform.kimi.com/docs/api/chat.md)。 |
| 图片/视频与 URL | 内联图片与 Worker 转换已联调。当前 Worker 拒绝 URL；Dynamo Responses/Messages 视频未发布；与支持相应输入的官方托管 API 存在范围差异。Kimi 视频 HTTP 全链路、识图及原始张量等价未验收。依据 [Kimi 视觉文档](https://platform.kimi.com/docs/guide/use-kimi-vision-model.md)。 |
| 缓存 TTL 与写入计量 | 本地计数只验证实际值的转发/拒绝未知值；容量淘汰不等于官方显式 TTL，不能宣称 5m/1h 已实现。依据 [Kimi 缓存文档](https://platform.kimi.com/docs/guide/context-caching.md)。 |

Kimi Responses / Messages 的已有 2026-12-03 官方快照位于 `outputs/k31-shim-formats-20261203/official/`。本轮文档工具未能重新抓取两页正文，故不将旧快照说成 12-04 新抓取结果；当前官方 [文档索引](https://platform.kimi.com/docs/llms.txt) 仍列出这两个入口。

## 对照 PD_FUNCTIONAL_ACCEPTANCE 的剩余验收

| 清单项（模板行） | 本轮覆盖 | 仍需真实入口/隔离 GPU 环境 |
|---|---|---|
| 三协议/流式/用量（7–12、45） | JSON/SSE、计数位置、累计语义、异常终态、取消 | 实际模型答案与 token 数、各 D worker 覆盖、计费系统 |
| 思考/强度（5–6） | 控制字段、生成思考的公开位置、关闭后的空字段 | 模板、各强度确实生效、实际思考开关 |
| 长度/上下文/stop（13–17） | 截断原因、stop 透传、既有 CPU 门控、归档超限错误 | 分词边界、模型窗口、正文停止位置与输出预算 |
| 多轮/中途系统指令（27、46） | 历史展开、store、分支和工具/系统输入保留 | 模型确实遵守/复述；跨 Shim 共享、故障切换 |
| 内容/计量/计数（9、24、32–34、45） | 合成 usage、cache=0/全命中/未知/越界、Kimi count 路由 | 真实输入/输出/思考/缓存写、Dynamo 独立计数接口 |
| 结构化输出（35–37） | 工具参数 JSON/schema 的传输与合成工具参数拼接 | JSON object/schema 生成约束、工具回填后的最终答案 |
| 搜索/模型能力（25–26） | 未启用搜索执行器 | 服务端搜索、文件/独立音频等能力的产品范围与实测 |
| 多模态/大小（18–21） | 实际 Worker 图片转换、字节保真；媒体预算错误回归 | 识图、音频、视频时序、URL、各类临界大小与峰值内存 |
| 缓存（22–24、45） | 受信命名空间与公开计数语义 | P 冷写热读、KV 传输、命中追踪、TTL 与亲和 |
| 工具（38–42） | 四类选择字段、调用 ID、schema 不误改、错误恢复 | 误调用、并行/串行/A→B、长提示、错误结果后模型重试 |
| EOS/审核（28–29） | 未做专项 | 腾讯 1000 次、top-5 logprobs、审核样本与配置 |
| 鉴权/客户策略（30–31、43–44） | 内部头不可信、未知模型、公开错误及恢复 | 公开入口有效/缺失/过期/吊销凭证、客户限流/封禁 |

下一阶段应在隔离环境使用真实模型串行复测上述未测项，先 DeepSeek，再 Kimi；共享历史和认证上下文接入完成后再测跨实例。现有 92/93 保持现役服务，不为联调复用或重启。
