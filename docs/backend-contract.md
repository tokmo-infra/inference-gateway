# Shim / Worker：两条后端分支的接入候选

代码为独立模块，等待接入即将提供的新 Shim；无生产改动。公开兼容规则以《Shim 与推理后端接口规范》3.2、3.3 和现役完整链路为基准。两条 HTTP 后端分支固定在以下提交；部署时按模型、接口和功能分别放行。

| 目标 | 固定提交 | Shim 发送 | 后端仍做 |
|---|---|---|---|
| Router develop/shim-backend-contract | 1054492d5a27e7df3e93e67d1cbc8c190cc89714 | 原生 Chat / Responses / Messages JSON；DS 有效采样、Kimi 固定值、Responses 扁平工具和明确 item 类型；可配 Kimi Chat 流 usage | P/D、usage、执行错误、现有历史和媒体。专用新 binding 中关掉 Router 的转换，才开 Worker。 |
| Dynamo develop/shim-backend-contract | 171d1c8685d2f847e2ca8a5c497917affc9e20c3 | 原生三协议、可信 X-Tenant-ID / X-Dynamo-Session-ID；历史已展开时 Responses store=false；可按 binding 固定 nvext.require_measured_usage=true | frontend / sidecar / vLLM 渲染、原生 processor、停止、真实 usage 与 KV。Messages 入口和 nvext 需启用；affinity 仍看后端配置。 |
| 已上线旧 Router | 已部署配置 | 原有形状和历史 owner；不传 Dynamo 内部头 | 原来的媒体转码和策略，未迁移项保留。 |

## 接入点

1. 从认证层取得可信租户、请求 ID 和可选会话键。从发布配置选择唯一模型、协议、目标版本及 owner。使用现成 HTTP 转发层过滤 hop-by-hop 头，并用服务凭证调用上游；不要转发客户凭证。Dynamo 不转发可能触发原生会话回退的客户头，也不接受客户直接指定 nvext / cache_salt 覆盖内部策略。
2. 在已有的 prepare_response_tools 之前调用 early_responses，或直接用 prepare_backend_request 输出作为工具校验的输入。模型的固定参数和工具选择由这一处应用；移除接入路径中对应的重复 Shim 规则。旧历史 ID 留在原所属后端，失败后不换池。内网 Responses 可启用通用的 [Shim 会话存储](response-history.md)，目前没有接入 Dynamo；Dynamo Responses 仍需在授权历史展开后才启用。
3. 调用 prepare_backend_request 后，把 body 与 bound.headers 发到选定后端。媒体由 MediaAdapter 经 Unix socket 处理。Worker 按可信租户、模型命名空间、策略版本与输入摘要去重；不下载 URL。保留合规内联素材的原字节，只有实际修改媒体字节才丢弃对应旧 UUID。Router 专用新实例若启用 Worker，先在该实例确认 VLLM_ROUTER_K31_MEDIA_WORKERS=0 / VLLM_ROUTER_DS41_IMAGE_WORKERS=0；这两个开关按进程，不配置在旧线上 Router。
4. 已有 Shim 在 _neutral_error 内传入上游原始结构获取 param；通用 400 且无可靠字段时保留 param=null 和可信请求 ID。继续沿用公开错误/SSE envelope 和真实终态处理。Dynamo strict accounting 的 Messages 流首帧可能含 usage=null；新 Shim 必须实现并验证首个权威用量帧到达时的公开首帧投影，接入前不要启用这类公开流量。本候选没有接管现有 Shim 的流处理或计费。

## 媒体边界

- Worker 从模型预设选择图片和 MP4 输出。通过验证的原生 Kimi 静态图保持字节，不套旧版视觉网格预算；非原生素材才用转换预算。DS 图片与 GLM 图片/视频按各自预设。已有格式测试是候选能力证据，不是两条新分支的真实模型验收；外链、文件服务和外网下载不在此交付。
- Dynamo 的 Chat 用户项可用原生 video_url，但必须明确启用已验证的模型 binding。当前 Responses 只支持内联图片，不接 input_video；Messages 不接视频。遇到这些视频用明确的字段错误，或在请求入口按已发布功能匹配旧绑定，不在后端失败后自动换池。Dynamo 计数不通过这一候选绑定发布。
- GLM 专用 CPU 预处理由独立 Worker 的参考 profile 执行，输出 RGB24、精确采样索引和时间戳与输入摘要。它只在隔离 Worker 显式使用 --reference-video 时可通过同一视频队列提交，不是新 HTTP 推理字段，Shim 不会向任何一条后端发送该 artifact。这两版后端没有可消费它并跳过重复抽帧的已验证接口。还需接收端支持，并比对实际帧、处理后的模型张量、prompt IDs、UUID 和 KV 身份。GPU 视觉编码和 KV 始终留引擎。参考 profile 只收满足严格边界的 H.264 CFR MP4；可用容器转换是另一条正常路径。

## 本地复验

安装 Python 3.10+、aiohttp 3.12+、Pillow 12、pillow-heif 1.x。测试另需 pytest 和 imageio-ffmpeg。正常视频需要 FFmpeg；参考抽帧另需支持 fd: 的 FFmpeg 与 ffprobe。Linux x86_64 依赖按 [构建指南](build.md) 生成离线 wheelhouse。systemd 模板不含参考 profile 开关。

    python -B -m pytest -p no:cacheprovider -q
    VLLM_ROUTER_SOURCE=/path/to/pinned/router VLLM_ROUTER_BINARY=/path/to/vllm-router python -B -m pytest -q tests/test_router_branch.py

Router loopback 走真实 Router、模拟 P/D。Dynamo 复验先在本目录执行 `python -B tests/dynamo_wire_fixture.py > /tmp/shim-dynamo-wire.json`，再将 tests/dynamo_shim_loopback.rs 放入固定 Dynamo checkout 的 lib/llm/tests/。从 Dynamo checkout 运行：

    SHIM_DYNAMO_WIRE=/tmp/shim-dynamo-wire.json DYN_HTTP_GRACEFUL_SHUTDOWN_TIMEOUT_SECS=0 cargo test --locked -p dynamo-llm --no-default-features --test dynamo_shim_loopback

Dynamo loopback 走真实 frontend、脚本引擎。完整真实模型、P/D 缓存和生产 rollout 需单独验证。

本次结果：Python **50 项通过、169 个子用例通过**；2 个需要 Linux 版 FFmpeg/ffprobe 的 GLM 参考抽帧实片用例跳过。新 Router 自带的 9 项 HTTP 回归通过；Shim 实际输出的 Kimi Chat 图片、DeepSeek Responses 工具与历史、GLM Chat MP4 均经真实 Router 到达模拟 P/D。新 Dynamo 自带的 5 项网关 HTTP 测试通过；Shim 生成的 DeepSeek Chat、Responses、Messages 图片请求通过真实 frontend 到达脚本引擎，断言了有效采样、图片 data URI、可信租户缓存隔离值以及 measured usage 开关。会话亲和实际选中相同 worker、真实模型结果和视觉/KV 等价仍待隔离环境验证。
