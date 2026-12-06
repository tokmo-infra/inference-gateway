# Shim / Worker 与 Router、Dynamo 的 HTTP 对接

`backend_bindings` 已接入 `shim.create_app()` 的实际 HTTP 入口。兼容策略在 Shim 应用一次，再调用原生同协议后端。没有配置新 binding 的显式旧模型路由仍走旧路径；完全未配置 binding 的旧规则行为不变。新 binding 不在错误后切换模型或后端。

| 目标 | 联调固定提交 | Shim 负责 | 后端负责 |
|---|---|---|---|
| Router `develop/shim-backend-contract` | `621b7304a5b5454d6c2978d448b7e1c3a70bacba` | 模型别名、DS 采样兼容、Kimi 固定参数、停止词边界、Responses 请求形状、媒体 Worker、公开错误与流终态检查 | P/D、KV、原生渲染/处理器、生成、实际 usage、取消；尚未迁移的历史按原 owner 保留 |
| Dynamo `develop/shim-backend-contract` | `c3341d9fc10b3e3c3b755ecd243e58e0a5ea87c7` | 上述适配、可信命名空间、历史展开、公开 JSON/SSE 用量投影 | 原生三协议 frontend、sidecar、vLLM 渲染/处理器、停止条件、真实 usage、P/D 和 KV |

## 配置与可信上下文

[本机示例](../configs/backend-bindings.loopback.json) 只含 loopback 地址。示例没有隐式 highspeed→pro 别名；测试在隔离 fixture 中显式配置该别名。生产映射由 prod-config 确认后配置，不能靠 `default_route` 猜测。

- `backend_bindings` 按后端注册模型名配置 `target`、`namespace`、`profile`、`version`、`endpoints` 和 owner。每个 binding 必须有非空的显式 `model_routes`。模型列表包含已配置路由及其别名；新配置中未知模型返回 404，避免误入默认模型。
- DeepSeek Flash 新部署使用 `performance-default-v1`：控制参数缺省时采用 temperature=.1、top_p=1 的候选性能档，显式指定时按官方Flash采样规则；K31仍用`official-first-v1`。完整字段边界、兼容回退和实际引擎验证见[参数规则与性能证据](performance-controls-20261205.md)。更改profile属于显式灰度配置，不随二进制发布自动切换现有`compat-v1`路由。
- 本实现以进程环境 `SHIM_BINDING_TENANT` 表示**入口已隔离的固定租户**，`SHIM_BINDING_KEY_FILE` 指向 32–4096 字节密钥文件。多租户公开入口的认证上下文注入尚未接入；不能把整个共享入口标成一个租户。公网 TLS、鉴权、客户限流仍由现有入口负责。
- 客户 `Authorization`、`x-api-key`、租户/请求/会话与 Dynamo 内部头不会原样送入新后端。需要上游认证时，用 binding 的 `upstream_api_key_env` 指定服务凭证环境变量。客户 `nvext`、`cache_salt` 不能覆盖受信策略。Dynamo 收到 HMAC 命名空间；Router 收到受信 `cache_salt`，客户显式 salt 作为租户内子分区参与 HMAC，不能覆盖租户范围。
- Dynamo binding 可显式配置 `session_affinity_header: "X-Session-ID"`，也支持选择 `Thread-ID` 或 `X-Claude-Code-Session-ID`。缺省关闭。Shim 校验唯一、非空、最多 1024 UTF-8 字节的头值，将其与可信租户及模型 namespace 经 HMAC 派生为 `X-Dynamo-Session-ID`；原始值不传后端。同会话跨轮、跨 Shim 节点保持稳定（须共用绑定密钥/配置），不同租户或 namespace 隔离。该值只表示租户内路由偏好，不授权读取历史、不改变缓存作用域，也不从 request ID 或 previous_response_id 推导。客户的 `X-Dynamo-*` 始终剥离；重复/下划线歧义头返回 400。Router binding 暂不支持此配置，其历史仍要求固定 Router/原有鉴权作用域。
- `timeout_seconds` 缺省或 null 时不增加整体请求期限，与现役 Shim 一致；需要期限时显式配置正数秒，覆盖媒体处理和后端调用。K31 按官方增加 900 秒首响应/上游读取超时；持续有数据的 SSE 不按总时长截断。连接超时仍为 10 秒。客户端断开取消转发任务并关闭上游；取消和超时均不在生成开始后重试。

Rust 共用 HTTP 客户端在 Linux 显式关闭 reqwest 0.12.28 默认设置的 30 秒 `TCP_USER_TIMEOUT`，保留 TCP keepalive。该内核选项会覆盖 keepalive 重试次数，并不等于模型读取期限；隔离测试中，短暂丢失 keepalive ACK 可在约 45 秒触发流中断，而相同连接在恢复后本可完成。此策略同时适用于各模型与 Router/Dynamo，不改变上述显式模型期限，也不对已输出内容的请求自动重试。

传输失败日志记录内部 request ID、`upstream_send` / `upstream_read` 阶段、reqwest 错误类别，以及可取得的底层 I/O kind 和 errno。不要打印整个错误对象：其文本可能包含 URL、查询参数或上游内容。公开 JSON/SSE 错误保持原有中性格式；历史只有 504 的日志不能反推具体丢包原因。

## Dynamo 公开协议投影

必须启用后端 Messages 入口和 frontend nvext，并设置 binding 的 `measured_usage=true`。Shim 固定传 `nvext.require_measured_usage=true`。计数来自后端，未知值不补零；已知零保留，输入/输出/缓存读不一致或缺失不能成功结束。

- DeepSeek Chat 在最后一个有 choice 的块带累计 usage，增加 `prompt_cache_hit_tokens` / `prompt_cache_miss_tokens`。`include_usage=true` 时前面的块为 `usage:null`。不会重复累加或再发一份 usage-only 块。其他 Dynamo 模型保持显式选择 usage-only 的通用 Chat 形状。
- DeepSeek 非空 `reasoning_content` 保留，并提供现役兼容字段 `reasoning`；空/未知字段不伪造为思考内容。DeepSeek Responses 的请求适配显式启用 Dynamo 的思考返回选择，原生后端提供 `reasoning_text` item/event，避免默认丢失思考。关闭思考仍由后端执行。
- Responses 保留 `response.completed` / `response.incomplete` / 失败语义，移除共享传输追加的 `[DONE]`，协议 `created_at` 为整数。未知 `reasoning_tokens` 不公开为零；不递归改写工具参数或用户内容。
- Messages 等到首个真实用量后再公开 `message_start`，不会合成输出零。中间内容块的内部用量扩展去掉，`message_delta` 使用真实累计用量；未知缓存写入不补造。工具调用使用返回的公开 ID 回填。
- 保留正常流式增量；只等待尚缺真实用量的首块或成功末块。事件缓冲与非流式响应各限 64 MiB。缺失终态、非法帧和超时均走公开错误，不制造成功末块。
- 正文 stop 的思考阶段门控仍由 Dynamo frontend 与 sidecar 执行，需配置 `--answer-stop-sequence '</think>'`；Shim 不吞掉 stop。该参数只适用于实际渲染模板的对应结束标记。
- DeepSeek Messages 有 `stop_sequences` 时，Rust Shim 在受信 `nvext.extra_fields` 请求 `stop_reason`，且保留已有的实际用量设置。Dynamo 负责在 JSON 与 SSE 中报告已匹配的字符串；EOS 或 token ID 不等于字符串匹配。旧 frontend 若丢掉匹配信息，Shim 无法从请求中的候选字符串恢复它。

Router 的原生流另经 `NativeSSEGuard`：Chat 必须在各已出现的 choice 完成后收到 `[DONE]`；Responses 完成事件须与 response.status 一致；Messages 必须先有 message_start 和带 stop_reason 的 message_delta，再有 message_stop。提前 EOF、非法终态或解析错误会产生公开错误事件，不制造成功结束。它保留 Router 的字段、增量和用量位置，不要求 Kimi 缺省关闭的 usage-only 块，也不套用 Dynamo 的计量投影。额外的事件解析开销尚未做 GPU/吞吐压测。

## Responses 历史 owner

Dynamo 选择 `responses_history=shim`。内部请求只含展开后的完整输入和 `store=false`。

- 不配置历史服务时，只接收客户显式 `store=false` 且没有 `previous_response_id` 的请求。默认保存或续接会报配置错误，不能悄悄改成无状态成功。
- 显式 `history_store=local` 支持本机联调的单进程固定 owner：默认保存、`store=false`、正常/截断完成、分支续接、租户/模型/binding/策略版本隔离。存储上限 4096 条、64 MiB，按容量淘汰；重启丢失，未知 ID 返回 404。`conversation` 和内部 `previous_input_messages` 在此模式明确拒绝。
- 保存完成后才返回成功终态。公开 `store` / `previous_response_id` 按 Shim 语义回显，JSON 和 SSE 一致。Router 可显式选同一 local owner；不能两边同时保存。
- Kimi 新 HTTP binding 缺省选择 `responses_history=stateless`，与现役公开入口一致：强制内部 `store=false`，非 null 的 `previous_response_id`、`conversation` 和 `previous_input_messages` 在转发前报 400。显式 `shim` / `backend` owner 是另行选择的历史能力，不能误用为 Kimi 现役默认。其他 Router 模型缺省仍为 backend。
- Kimi stateless 的公开 Responses 对象按 [Kimi 官方 Responses 规范](https://platform.kimi.com/docs/api/responses) 固定返回 `tool_choice="auto"`、`store=false`、`background=false`、`previous_response_id=null`、`conversation=null`。JSON 和 SSE 的 response 对象应用相同投影；保留实际 usage、output、completed/incomplete 状态及工具参数。Router 无工具时的内部 `tool_choice="none"` 不外露。此投影不覆盖显式 `shim` / `backend` 历史 owner。
- 正式的持久化 owner 使用 `history_store=shared`（未指定且启用 `SHIM_HISTORY_ENABLE=1` 时也是该路径），接入同一套 [Responses 会话存储](response-history.md)。JSON 与 SSE 都先提交 SQLite，再返回成功完成；只保存 completed，incomplete/failed 不落盘。两个 Shim 通过签名 peer 协议读取/写入 ID 指定的 shard，支持跨节点续轮与数据库重开；不做副本或故障接管。配置 `SHIM_HISTORY_MODELS` 可限制模型，Kimi 默认 stateless 不会被全局开关改变。
- 新 binding 的历史作用域来自现有可信固定租户及 namespace/profile/version/binding ID，再以集群密钥隔离；两个节点必须使用相同绑定密钥和配置。客户端历史身份头不会覆盖这个上下文，也不会向后端转发。旧转发路径继续使用签名租户或已认证租户 bearer；两种入口的历史作用域独立，不隐式迁移。
- 未配置共享存储、模型未启用或原 owner 不可用时明确报错，不回退到进程内 LRU 或后端历史。`resp_shim_` ID 不能交给 backend owner；旧 Router ID 也不能直接迁入新 Dynamo binding。进程内 `local` 仍只适用于明确的本机联调，不是多节点共享存储或 KV Cache。

## 媒体 owner

新 Router/Dynamo HTTP binding 的媒体 owner 固定为 Shim Worker：省略 `media_owner` 时选择 worker，显式配置 backend 会作为配置错误拒绝，不允许绕过预处理。旧 legacy 入口的迁移配置单独保留；不要把旧入口的 backend 默认值复制到新 binding。

启用现有 `SHIM_MEDIA_ENABLE=1`、`SHIM_MEDIA_SOCKET`、`SHIM_MEDIA_SINGLE_TENANT`、`SHIM_MEDIA_SCOPE_KEY_FILE`；这些可信上下文必须与 binding 的入口租户一致。视频另开 `SHIM_MEDIA_ENABLE_VIDEO=1`。FFmpeg 只运行在独立 Worker。Worker 未就绪时，有媒体请求返回 503，不透传给下游；无媒体的正常文本请求无需运行编解码器。

请求顺序为 **客户 → Shim（协议与媒体边界检查）→ Shim 媒体 Worker（校验、转码/压缩）→ Shim → Router/Dynamo → 引擎**。Worker 是 Shim 侧独立进程，不占 HTTP 主进程执行 FFmpeg。模型原生 processor 仍由后端按同一模型版本完成解码、模型规定的抽帧/张量化、视觉 token 和实际输入计量；这不授权 Router 再做一遍入口转码。通用格式兼容与边界规则只由 Shim 维护。

Router 新分支已经移除媒体进程池、转换调用和镜像依赖，旧 Worker 环境变量不再生效。binding 的 `router_media_disabled=true` 是交接能力确认，防止误接仍负责转码的旧 Router；不是新 Router 的兼容开关。保留合规原生素材字节；转换后清除对应旧 UUID，避免两层处理。

Dynamo 三协议内联图片已做实际 HTTP 联调。当前 Worker 不下载 URL；DeepSeek 的三协议视频均未开放，不能仅靠 `dynamo_chat_video` 绕过模型媒体能力检查。该开关只是 Dynamo Chat 的协议门控，不是 DS 视频能力开关。Kimi 目前只开放 Chat 视频；Responses / Messages 视频明确拒绝。GLM 的参考抽帧 artifact 不属于本轮后端 HTTP 协议，尚无已验收的张量/KV 等价接收端。

两条 binding 均在已知 Responses 图片槽位将 `image_url: {url: ...}` 规整为字符串，缺省 detail 为 auto。Kimi Chat 的 MP4 原字节透传、MOV 经 Worker 转 MP4 后送达 Router 已有完整 HTTP 回归；这不证明模型理解视频或视频 KV 等价。

## K31 官方优先与 DS 独立策略

K31 使用 `official-first-v1`：显式固定采样值须合法，effort 为 low/high/max、默认 max；不支持关闭思考和指定工具降级。工具选择按三协议分别校验。请求体 100 MB，原生图片保持原字节，非原生图片转 PNG 时不按本轮图片总量缩放。公开规范未规定的媒体内部资源限制沿用线上值。完整来源、变更和各层职责见 [K31 对齐规则](k31-alignment-20261204.md)。旧入口的自动修正属于旧 compat 策略。

按 [Chat](https://platform.kimi.com/docs/api/chat) 与 [Messages](https://platform.kimi.com/docs/api/messages) 官方规范，`stop` / `stop_sequences` 最多 5 个字符串，每个最多 32 个 UTF-8 字节；非法值在 Shim 转发前拒绝。Router 不再统一按 4 个限制停止词。动图 GIF / WebP 按[官方视觉格式](https://platform.kimi.com/docs/guide/use-kimi-vision-model)转换为视频；Worker 未显式配置 FFmpeg 时使用随包程序，部署条件见[构建说明](build.md)。

Binding 可用 `max_stop_sequences` 声明更小的后端能力上限，Shim 在调度前校验。2026-12-05 的 K31 生产迁移按用户决定保留引擎 4 个停止词限制，binding 显式设为 4；这是已知的官方能力差异，不为第 5 个停止词重启模型或改写客户停止词。

GLM-5.3 / Flash 通过独立 `official-first-v1` 策略接入现有原生后端；不应用 Kimi 固定采样或 DS 性能默认值。具体参数、媒体 owner 和现有接口能力见 [GLM 对齐与迁移](glm-alignment-20261205.md)。

DeepSeek Chat 返回的 assistant 消息若同时含等价 `reasoning` / `reasoning_content`，回传时归并为官方 `reasoning_content`，保留原始内容与工具调用，避免 Dynamo 的输入别名解析报 duplicate field。两个非空字段冲突时明确报错，不猜选一个值。依据：[DeepSeek 思考与工具续轮](https://api-docs.deepseek.com/guides/thinking_mode/)。

DeepSeek Messages 的 output_config.format JSON Schema 扩展、effort 和 thinking 在 Dynamo 中进入实际共享生成参数；enabled 的 budget_tokens 要求至少 1024 且小于 max_tokens。当前官方 DeepSeek 忽略 budget、Messages 仅支持 output_config.effort 等差异没有在本轮静默替换。详见 [二次复核](backend-parity-audit-20261204.md)。

## 本地复验

安装依赖和构建方式见 [构建指南](build.md)。默认 Python 测试不需要 GPU；未提供后端源码/二进制时，后端测试会明确跳过。

```sh
python -B -m pytest -q
DYNAMO_SOURCE=/path/to/dynamo python -B -m pytest -q tests/test_dynamo_http.py
# 用同一固定提交构建 Router 和提供模拟 P/D；版本号 0.1.16 不能区别这些构建。
router_tmp=$(mktemp -d)
git -C /path/to/router worktree add --detach "$router_tmp/src" 621b7304a5b5454d6c2978d448b7e1c3a70bacba
(cd "$router_tmp/src" && cargo build --locked --bin vllm-router --target-dir "$router_tmp/build")
export VLLM_ROUTER_SOURCE="$router_tmp/src" VLLM_ROUTER_BINARY="$router_tmp/build/debug/vllm-router"
python -B -m pytest -q tests/test_router_http.py tests/test_router_branch.py
# Rust 入口的 Kimi、Router 媒体和跨轮用例（先构建本机 tokmo-gateway）
RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway" python -B -m pytest -q tests/test_rust_http.py -k 'kimi or (media_images and router) or media_prefix_stability'
# 同时提供上述三个变量后可运行全部测试，包括媒体和历史 owner 联调。
```

Dynamo 需要 Rust 工具链、protoc 和该固定版本的 CPU 编译环境。fixture 临时复制 `tests/dynamo_http_server.rs` 为 Dynamo 的 `lib/llm/tests/shim_external_http.rs`，运行真实 `HttpService`，完成后删除；已有同名文件时拒绝覆盖。Router 使用真实二进制、四个 loopback P/D 模拟服务。所有数据为合成数据，端口随机分配。详细结果和生产/官方差异见 [联调记录](backend-integration-20261204.md)。

`tests/test_mixed_models_http.py` 直接加载本机示例配置，将两个地址替换为测试端口，在同一个 Shim 中交替运行 DS / K31 / DS，核对实际模型路由、参数、缓存作用域、媒体 profile、历史和计数入口隔离。实际分流图与完整功能清单复核见 [验收复核](backend-parity-audit-20261204.md#ds-与-k31-的实际分流)。
