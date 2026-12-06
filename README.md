> 2026-12-06 失败原因日志：A1/A2 已逐台排空更新 Rust 核心到 `0f788e7e`，二进制 SHA256 `052dce9b07121b847f59d6ef8c090153052b6ba441086ca29d477e9ec96d5049`。失败摘要私有落盘，24 小时清理、每节点 1 GiB 上限；不保存请求正文。GitHub 主线同步为 `6b0124fe`，统一 Rust 入口仍未上线。原 HTTP/TLS、媒体 Worker、VIP、模型进程和历史存储均保留。详见 `docs/failure-reasons.md`、`sources.lock.json` 与 prod-config 待审交付。

# inference-gateway · 推理网关

两台 CPU 节点内网 Shim 的替换项目。Rust 核心处理 HTTP 转发、Chat / Responses / Messages、工具、用量、会话历史和 Router / Dynamo 绑定；独立 Python Worker 处理媒体编解码。生产仍按原发布流程逐台切换。

| 目录 | 内容 |
|---|---|
| crates/gateway/src/ | Rust 核心；config、models、backends、protocol、transport、history、media 分别负责配置、模型策略、后端、协议、传输、历史和媒体客户端 |
| src/shim/ | Python 兼容参考与显式回退入口 |
| src/shim_media/ | 独立媒体 Worker，对应拟部署的 /opt/shim-media |
| configs/ | 安全起步配置和参数预设示例 |
| deploy/systemd/、scripts/ | llm-shim.service、llm-shim-canary.service 和 shim-media.service 的独立启动入口 |
| tests/ | 网关单测、本地 HTTP/媒体测试、可选后端联调 |
| docs/ | [部署及回滚](docs/deployment.md)、[构建与离线安装](docs/build.md)、[后端对接](docs/backend-contract.md)、[Responses 会话存储](docs/response-history.md) |

    cargo build --release --locked --bin tokmo-gateway
    cargo test --workspace --locked
    python -m pip install -e '.[media,test]'
    python -m pytest -q

本仓只维护 Shim：协议转换、模型兼容策略、会话历史和媒体 Worker。Router、Dynamo 源码分别在 `inference-engine` 的 `router/`、`dynamo/`，镜像构建输入在 `images/`；模型运行参数在 `model-runtime-config`。生产目录中的实际参数、节点、启动命令按模型归档到 `model-runtime-config/models/`，A1/A2 共用部署配置在其 `shared/shim/`。完整验收与历史回执留在本机生产目录，不向 `inference-tests` 推送；实际部署基线另经 `prod-config` PR 交 `wynn-approve` 审批。仓库不保存凭据、客户原始请求或编解码二进制。生产 HTTP 入口已接入新 Shim；原 TLS/认证/账本入口保留。

新后端通过显式 `backend_bindings` 接入实际 HTTP 入口，示例见 [本机联调配置](configs/backend-bindings.loopback.json)。此路径只用于已由入口隔离的固定租户，Dynamo / Router 的 Responses 可显式接入持久化 Shim 历史，跨节点续轮由 ID 指定的 shard 处理；`local` 仍只用于单个固定 owner 的本机联调。配置条件、真实 HTTP 回归命令及待验收范围见 [后端对接](docs/backend-contract.md) 和 [2026-12-04 联调记录](docs/backend-integration-20261204.md)。

Rust 入口要求每个模型路由有明确绑定，使用 `history_store=shared`。旧的无绑定规则继续由 Python 回退入口承接，迁移时需要显式补齐能力和策略；不会把错误配置静默转发到默认模型。配置无效则启动失败，热加载无效则保留上次验证通过的完整快照。

`scripts/start-shim` 默认启动 Rust 统一入口。正式回退使用 `SHIM_INGRESS_IMPLEMENTATION=legacy` 和保留的旧入口 launcher；现役内部绑定单元沿用显式的 `SHIM_IMPLEMENTATION`。模型参数与 Router / Dynamo 类型独立选择，连接池、资源限额、取消和 TTFT 指标覆盖全部模型。万并发与媒体带宽配置见 [Rust 运行与容量](docs/rust-runtime.md)、[不同带宽双机部署](docs/asymmetric-nodes.md) 和 [验证范围](docs/rust-validation.md)。

DeepSeek 内联静态图片先经过媒体 Worker，压缩后再验证模型输入限制。原件资源上限为 128 MiB、100,000,000 像素；超出返回 413。每张输出独立满足 4 MiB、最长边 8192 和 `ds_span <= 1024`，追加图片不会按整轮数量重压旧图。此原件预算是网关预处理扩展，不代表原厂上传限制。Worker 按预计解码内存共享 2 GiB 准入预算，排队 30 秒、转换 60 秒；超时或资源不足仍明确失败。

部署该策略须同时更新 Rust Shim 和 Python Worker，并保持 `SHIM_REQUEST_MEMORY_MIB` 至少为默认的 4096。HTTP JSON 解析按请求字节的 8 倍预留内存；512 MiB 的备用节点配置会在 48 MiB 图片经 base64 编码后提前返回 429。总 HTTP 请求体仍受独立的 256 MiB 上限和并发内存预算约束。回归入口为 `tests/test_deepseek_large_images.py`；设置 `RUST_SHIM_BINARY` 才会执行真实 Rust HTTP 与全新 Worker 的历史重放检查。

内网正式主线为 `main`，GitHub 开发入口为 `tokmo-infra/inference-gateway:main`。本次合并保留内网与 GitHub 完整历史；除本 README 和 `sources.lock.json` 的内网归档信息外，源码与上列 GitHub 提交完全一致。生产 Rust 制品基于原核心单独构建，Python 媒体 Worker 仍用 `72c0214`。本次未新建或移动发布标签，源码同步不代表统一入口已部署。
