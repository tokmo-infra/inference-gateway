# Shim / Worker 与 Router、Dynamo 的 HTTP 对接

`backend_bindings` 已接入 `shim.create_app()` 的实际 HTTP 入口。兼容策略在 Shim 应用一次，再调用原生同协议后端。没有配置新 binding 的显式旧模型路由仍走旧路径；完全未配置 binding 的旧规则行为不变。新 binding 不在错误后切换模型或后端。

| 目标 | 联调固定提交 | Shim 负责 | 后端负责 |
|---|---|---|---|
| Router `develop/shim-backend-contract` | `1054492d5a27e7df3e93e67d1cbc8c190cc89714` | 模型别名、DS 采样兼容、Kimi 固定参数、Responses 请求形状、媒体 Worker、公开错误与流终态检查 | P/D、KV、原生渲染/处理器、生成、实际 usage、取消；尚未迁移的历史按原 owner 保留 |
| Dynamo `develop/shim-backend-contract` | `a9c2e2270f67363117a3ab1ac42b77e1cd881752` | 上述适配、可信命名空间、历史展开、公开 JSON/SSE 用量投影 | 原生三协议 frontend、sidecar、vLLM 渲染/处理器、停止条件、真实 usage、P/D 和 KV |

## 配置与可信上下文

[本机示例](../configs/backend-bindings.loopback.json) 只含 loopback 地址。highspeed→pro 是该联调配置的显式别名，不代表两个独立模型或不同 SLA。生产映射由 prod-config 确认后配置，不能靠 `default_route` 猜测。

- `backend_bindings` 按后端注册模型名配置 `target`、`namespace`、`profile`、`version`、`endpoints` 和 owner。每个 binding 必须有非空的显式 `model_routes`。模型列表包含已配置路由及其别名；新配置中未知模型返回 404，避免误入默认模型。
- 本实现以进程环境 `SHIM_BINDING_TENANT` 表示**入口已隔离的固定租户**，`SHIM_BINDING_KEY_FILE` 指向 32–4096 字节密钥文件。多租户公开入口的认证上下文注入尚未接入；不能把整个共享入口标成一个租户。公网 TLS、鉴权、客户限流仍由现有入口负责。
- 客户 `Authorization`、`x-api-key`、租户/请求/会话与 Dynamo 内部头不会原样送入新后端。需要上游认证时，用 binding 的 `upstream_api_key_env` 指定服务凭证环境变量。客户 `nvext`、`cache_salt` 不能覆盖受信策略。Dynamo 收到 HMAC 命名空间；Router 收到受信 `cache_salt`。
- 目前 HTTP 接入不从客户头构造逻辑会话键；不宣称会话亲和已验收。backend owner 的 Router 历史要求固定 Router/原有鉴权作用域；跨租户或跨池历史迁移另行接入。
- `timeout_seconds` 缺省或 null 时不增加整体请求期限，与现役 Shim 一致；需要期限时显式配置正数秒，覆盖媒体处理和后端调用。连接超时仍为 10 秒。客户端断开取消转发任务并关闭上游；取消和超时均不在生成开始后重试。

## Dynamo 公开协议投影

必须启用后端 Messages 入口和 frontend nvext，并设置 binding 的 `measured_usage=true`。Shim 固定传 `nvext.require_measured_usage=true`。计数来自后端，未知值不补零；已知零保留，输入/输出/缓存读不一致或缺失不能成功结束。

- DeepSeek Chat 在最后一个有 choice 的块带累计 usage，增加 `prompt_cache_hit_tokens` / `prompt_cache_miss_tokens`。`include_usage=true` 时前面的块为 `usage:null`。不会重复累加或再发一份 usage-only 块。其他 Dynamo 模型保持显式选择 usage-only 的通用 Chat 形状。
- DeepSeek 非空 `reasoning_content` 保留，并提供现役兼容字段 `reasoning`；空/未知字段不伪造为思考内容。DeepSeek Responses 的请求适配显式启用 Dynamo 的思考返回选择，原生后端提供 `reasoning_text` item/event，避免默认丢失思考。关闭思考仍由后端执行。
- Responses 保留 `response.completed` / `response.incomplete` / 失败语义，移除共享传输追加的 `[DONE]`，协议 `created_at` 为整数。未知 `reasoning_tokens` 不公开为零；不递归改写工具参数或用户内容。
- Messages 等到首个真实用量后再公开 `message_start`，不会合成输出零。中间内容块的内部用量扩展去掉，`message_delta` 使用真实累计用量；未知缓存写入不补造。工具调用使用返回的公开 ID 回填。
- 保留正常流式增量；只等待尚缺真实用量的首块或成功末块。事件缓冲与非流式响应各限 64 MiB。缺失终态、非法帧和超时均走公开错误，不制造成功末块。
- 正文 stop 的思考阶段门控仍由 Dynamo frontend 与 sidecar 执行，需配置 `--answer-stop-sequence '</think>'`；Shim 不吞掉 stop。该参数只适用于实际渲染模板的对应结束标记。

Router 的原生流另经 `NativeSSEGuard`：Chat 必须在各已出现的 choice 完成后收到 `[DONE]`；Responses 完成事件须与 response.status 一致；Messages 必须先有 message_start 和带 stop_reason 的 message_delta，再有 message_stop。提前 EOF、非法终态或解析错误会产生公开错误事件，不制造成功结束。它保留 Router 的字段、增量和用量位置，不要求 Kimi 缺省关闭的 usage-only 块，也不套用 Dynamo 的计量投影。额外的事件解析开销尚未做 GPU/吞吐压测。

## Responses 历史 owner

Dynamo 选择 `responses_history=shim`。内部请求只含展开后的完整输入和 `store=false`。

- 不配置历史服务时，只接收客户显式 `store=false` 且没有 `previous_response_id` 的请求。默认保存或续接会报配置错误，不能悄悄改成无状态成功。
- 显式 `history_store=local` 支持本机联调的单进程固定 owner：默认保存、`store=false`、正常/截断完成、分支续接、租户/模型/binding/策略版本隔离。存储上限 4096 条、64 MiB，按容量淘汰；重启丢失，未知 ID 返回 404。`conversation` 和内部 `previous_input_messages` 在此模式明确拒绝。
- 保存完成后才返回成功终态。公开 `store` / `previous_response_id` 按 Shim 语义回显，JSON 和 SSE 一致。Router 可显式选同一 local owner；不能两边同时保存。
- Kimi 新 HTTP binding 缺省选择 `responses_history=stateless`，与现役公开入口一致：强制内部 `store=false`，非 null 的 `previous_response_id`、`conversation` 和 `previous_input_messages` 在转发前报 400。显式 `shim` / `backend` owner 是另行选择的历史能力，不能误用为 Kimi 现役默认。其他 Router 模型缺省仍为 backend。
- **这不是两台 Shim 共享历史服务。** 跨实例读写、持久化、故障接管、旧 ID 迁移和认证注入仍是正式部署前的待办。不把本地 LRU 当成 KV Cache，也不在找不到历史时自动换池。

## 媒体 owner

新 Router/Dynamo HTTP binding 的媒体 owner 固定为 Shim Worker：省略 `media_owner` 时选择 worker，显式配置 backend 会作为配置错误拒绝，不允许绕过预处理。旧 legacy 入口的迁移配置单独保留；不要把旧入口的 backend 默认值复制到新 binding。

启用现有 `SHIM_MEDIA_ENABLE=1`、`SHIM_MEDIA_SOCKET`、`SHIM_MEDIA_SINGLE_TENANT`、`SHIM_MEDIA_SCOPE_KEY_FILE`；这些可信上下文必须与 binding 的入口租户一致。视频另开 `SHIM_MEDIA_ENABLE_VIDEO=1`。FFmpeg 只运行在独立 Worker。Worker 未就绪时，有媒体请求返回 503，不透传给下游；无媒体的正常文本请求无需运行编解码器。

请求顺序为 **客户 → Shim（协议与媒体边界检查）→ Shim 媒体 Worker（校验、转码/压缩）→ Shim → Router/Dynamo → 引擎**。Worker 是 Shim 侧独立进程，不占 HTTP 主进程执行 FFmpeg。模型原生 processor 仍由后端按同一模型版本完成解码、模型规定的抽帧/张量化、视觉 token 和实际输入计量；这不授权 Router 再做一遍入口转码。通用格式兼容与边界规则只由 Shim 维护。

Router 新实例须实际设置 `VLLM_ROUTER_K31_MEDIA_WORKERS=0`、`VLLM_ROUTER_DS41_IMAGE_WORKERS=0`，然后在 binding 配 `router_media_disabled=true`。这是进程级条件，不能应用到仍负责转码的旧线上实例。保留合规原生素材字节；转换后清除对应旧 UUID，避免两层处理。

Dynamo 三协议内联图片已做实际 HTTP 联调。当前 Worker 不下载 URL；DeepSeek 的三协议视频均未开放，不能仅靠 `dynamo_chat_video` 绕过模型媒体能力检查。该开关只是 Dynamo Chat 的协议门控，不是 DS 视频能力开关。Kimi 目前只开放 Chat 视频；Responses / Messages 视频明确拒绝。GLM 的参考抽帧 artifact 不属于本轮后端 HTTP 协议，尚无已验收的张量/KV 等价接收端。

两条 binding 均在已知 Responses 图片槽位将 `image_url: {url: ...}` 规整为字符串，缺省 detail 为 auto。Kimi Chat 的 MP4 原字节透传、MOV 经 Worker 转 MP4 后送达 Router 已有完整 HTTP 回归；这不证明模型理解视频或视频 KV 等价。

## compat-v1 参数边界

Kimi Chat 保留未传 effort 的状态；显式 none/minimal/null 归 low，medium 归 high，xhigh 归 max，非法档位归 max。Responses 缺省/空 reasoning 的 effort 为 high，none/minimal 归 low，max/xhigh 归 high；缺省或 null stream 归 false。这是 2026-12-04 公开 Shim 的冻结兼容行为，不是最新官方默认策略。Chat thinking.disabled 保留现役关闭参数的翻译，但 Kimi 模型本身是否接受关闭须按其能力验收。只有带有效名称的 named tool choice 才降级为 required。

DeepSeek Messages 的 output_config.format JSON Schema 扩展、effort 和 thinking 在 Dynamo 中进入实际共享生成参数；enabled 的 budget_tokens 要求至少 1024 且小于 max_tokens。当前官方 DeepSeek 忽略 budget、Messages 仅支持 output_config.effort 等差异没有在本轮静默替换。详见 [二次复核](backend-parity-audit-20261204.md)。

## 本地复验

安装依赖和构建方式见 [构建指南](build.md)。默认 Python 测试不需要 GPU；未提供后端源码/二进制时，后端测试会明确跳过。

```sh
python -B -m pytest -q
DYNAMO_SOURCE=/path/to/dynamo python -B -m pytest -q tests/test_dynamo_http.py
VLLM_ROUTER_SOURCE=/path/to/router VLLM_ROUTER_BINARY=/path/to/vllm-router python -B -m pytest -q tests/test_router_http.py tests/test_router_branch.py
# 同时提供上述三个变量后可运行全部测试，包括媒体和历史 owner 联调。
```

Dynamo 需要 Rust 工具链、protoc 和该固定版本的 CPU 编译环境。fixture 临时复制 `tests/dynamo_http_server.rs` 为 Dynamo 的 `lib/llm/tests/shim_external_http.rs`，运行真实 `HttpService`，完成后删除；已有同名文件时拒绝覆盖。Router 使用真实二进制、四个 loopback P/D 模拟服务。所有数据为合成数据，端口随机分配。详细结果和生产/官方差异见 [联调记录](backend-integration-20261204.md)。

`tests/test_mixed_models_http.py` 直接加载本机示例配置，将两个地址替换为测试端口，在同一个 Shim 中交替运行 DS / K31 / DS，核对实际模型路由、参数、缓存作用域、媒体 profile、历史和计数入口隔离。实际分流图与完整功能清单复核见 [验收复核](backend-parity-audit-20261204.md#ds-与-k31-的实际分流)。
