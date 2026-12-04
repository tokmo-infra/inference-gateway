# inference-gateway · 推理网关

两台 CPU 节点内网 Shim 的替换项目。提供现役 HTTP 代理、Chat / Responses / Messages 适配、流式工具与错误处理、按模型选路及租户隔离的独立媒体 Worker。生产仍按原发布流程逐台切换。

| 目录 | 内容 |
|---|---|
| src/shim/ | 对应现役 /opt/shim：shim.py、协议适配、路由和 Worker 客户端 |
| src/shim_media/ | 独立媒体 Worker，对应拟部署的 /opt/shim-media |
| configs/ | 安全起步配置和参数预设示例 |
| deploy/systemd/、scripts/ | llm-shim.service、llm-shim-canary.service 和 shim-media.service 的独立启动入口 |
| tests/ | 网关单测、本地 HTTP/媒体测试、可选后端联调 |
| docs/ | [部署及回滚](docs/deployment.md)、[构建与离线安装](docs/build.md)、[后端对接](docs/backend-contract.md)、[Responses 会话存储](docs/response-history.md) |

    python -m pip install -e '.[media,test]'
    python -m pytest -q

生产 IP、节点权重、版本和流量切换由 prod-config 唯一维护；运行参数候选在 model-runtime-config，跨协议黑盒验收在 inference-tests。仓库不保存凭据、客户请求或编解码二进制。GPU 调度和 KV 交接仍在引擎。当前提供内网 HTTP 服务；公网 TLS 服务另行迁移。

新后端通过显式 `backend_bindings` 接入实际 HTTP 入口，示例见 [本机联调配置](configs/backend-bindings.loopback.json)。此路径只用于已由入口隔离的固定租户，Dynamo / Router 的 Responses 可显式接入持久化 Shim 历史，跨节点续轮由 ID 指定的 shard 处理；`local` 仍只用于单个固定 owner 的本机联调。配置条件、真实 HTTP 回归命令及待验收范围见 [后端对接](docs/backend-contract.md) 和 [2026-12-04 联调记录](docs/backend-integration-20261204.md)。
