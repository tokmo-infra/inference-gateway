# inference-gateway · 推理网关

Rust 网关接收 HTTP/TLS 请求，处理 Chat、Responses 和 Messages 协议，管理工具调用、用量和会话历史，并按模型绑定转发到 Router 或 Dynamo。图片和视频由独立的 Rust Worker 处理。

| 目录 | 内容 |
|---|---|
| crates/gateway/src/ | Rust 核心；config、models、backends、protocol、transport、history、media 分别负责配置、模型策略、后端、协议、传输、历史和媒体客户端 |
| tests/conformance/ | 固定协议样本，供 Rust 回归使用 |
| crates/gateway/src/bin/media_worker/ | 独立媒体 Worker，部署目录示例：`/opt/shim-media` |
| configs/ | 安全起步配置和参数预设示例；[统一入口 25 Gb/s 容量与模型路由](configs/unified-25g/README.md) |
| deploy/systemd/、scripts/ | llm-shim.service、llm-shim-canary.service 和 shim-media.service 的独立启动入口 |
| tests/ | 网关单测、本地 HTTP/媒体测试、可选后端联调 |
| docs/ | [部署及回滚](docs/deployment.md)、[构建与离线安装](docs/build.md)、[后端对接](docs/backend-contract.md)、[Responses 会话存储](docs/response-history.md) |

## 构建与测试

    cargo build --locked --bins
    cargo test --workspace --locked
    python -m pip install -e '.[media,test]'
    RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway" python -m pytest -q

网关测试直接启动编译好的 Rust 进程。Python 用于离线测试和发布工具。编解码程序依赖及灰度流程见[媒体发布验证](docs/media-worker-release-smoke.md)。需要指定版本 Dynamo / Router 的联调用例见[后端对接](docs/backend-contract.md)。发布构建使用 cargo build --release --locked。

## 代码与部署配置

- 本仓维护协议转换、模型兼容、会话历史和媒体 Worker。Router、Dynamo 和镜像构建输入分别在 `inference-engine` 的 `router/`、`dynamo/` 和 `images/`。
- 生产参数、节点和启动命令按模型归档到 `model-runtime-config/models/`，A1/A2 共用配置在该仓库的 `shared/shim/`。实际部署基线通过 `prod-config` PR 交给 `wynn-approve` 审批。
- 完整验收记录和历史回执仅留在本机生产目录，不推送到 `inference-tests`。凭据、客户原始请求和编解码二进制保留在仓库外。

## 入口与路由

使用 `scripts/start-shim` 启动 Rust 网关。默认启用[统一入口](docs/unified-ingress.md)，主备模式使用 `--primary-standby`。启动前移除旧版实现选择变量，回滚时使用上一版 Rust 制品。

新配置使用[模型注册表](configs/model-registry.example.json)与模板继承；旧规则为每条 `model_routes` 配置对应的 `backend_bindings`，分别选择模型策略和后端协议。缺少绑定时启动失败；热加载验证失败时，正在运行的进程继续使用上一份完整配置。采样、思考档位和内联请求的兼容策略见[按模型热更新参数](docs/model-parameter-policy.md)。

- 统一入口使用 Shim 持久历史时，设置 `history_store=shared` 和 `SHIM_HISTORY_PLACEMENT=strict-local`。同机升级时保留同一个[历史写入服务](docs/history/rolling-upgrade.md)。
- 已隔离的固定租户可用 `--binding-only` 做[本机联调](configs/backend-bindings.loopback.json)。进程内 `history_store=local` 只适合单进程联调。旧分片模式按 ID 续接，见 [Responses 会话存储](docs/response-history.md)。
- [后端对接](docs/backend-contract.md)列出绑定条件和 HTTP 回归命令；[2026-12-04 联调记录](docs/backend-integration-20261204.md)列出当时实测的场景。

模型后端换址、非 VIP 节点灰度见 [Shim 滚动维护](docs/shim-rolling-maintenance.md)；入口版本的预检、切换、排空和回滚见 [入口切换工具](docs/ingress-rollout-tool.md)。

容量规划、连接池、取消和首字延迟（TTFT）见 [Rust 运行与容量](docs/rust-runtime.md)、[不同带宽双机部署](docs/asymmetric-nodes.md) 和[验证范围](docs/rust-validation.md)。

## DeepSeek 图片处理

| 阶段 | 检查内容 |
|---|---|
| HTTP 接入 | JSON 请求体最高 256 MiB，调用方、监听器或媒体规则可以设置更低的上限。内联图片按 Base64 编码后的请求体计入。 |
| 原图检查 | Worker 接受的单张静态原图最多 128 MiB、100,000,000 像素，超限返回 413。 |
| 模型输入 | 每张图单独处理，输出最多 4 MiB、最长边 8192 像素，且 `ds_span <= 1024`。追加图片时，已有图片仍按各自内容处理。 |

图片 Worker 的 16 槽和 64 槽配置分别共享 2 GiB 和 16 GiB 解码预算。DeepSeek 图片排队上限 30 秒，处理上限 60 秒。HTTPS 图片默认关闭，开启方法见[远程图片 URL](docs/remote-image-urls.md)。

部署时同步更新网关和媒体 Worker，建议保留 `SHIM_REQUEST_MEMORY_MIB=4096` 或更高预算。网关按请求体字节数的 8 倍加 64 KiB 预留解析内存。例如 48 MiB 原图转为 Base64 后已有 64 MiB，加上 JSON 等开销，512 MiB 预算会触发 `503 gateway_capacity_exceeded`。设置 `RUST_SHIM_BINARY` 后运行 `tests/test_deepseek_large_images.py`，可通过真实 Rust HTTP 入口和新启动的 Worker 检查历史重放。

## 发布记录

内网与 GitHub 主线各自保留提交历史。构建和部署单独执行，线上版本以实际运行的制品为准。见 [12 月 8 日 HTTP/TLS 统一入口发布记录](docs/tencent-shim-production-20261208.md)。

2026-12-09 A1 备用和 A2 生产新连接已更新为固定制品 `720f605`，沿用 `6d6764d` 媒体 Worker；生产 K31 为匹配协议修复的 3P3D。A1 专测入口已撤除，腾讯测试复用 A2 生产链路。已验证范围及旧连接保留状态见 [本轮生产记录](docs/tencent-k31-production-20261209.md)。
