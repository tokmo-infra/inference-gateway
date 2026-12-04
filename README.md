# inference-gateway · 推理网关

两台 CPU 节点内网 Shim 的替换项目。提供现役 HTTP 代理、Chat / Responses / Messages 适配、流式工具与错误处理、按模型选路及租户隔离的独立媒体 Worker。生产仍按原发布流程逐台切换。

| 目录 | 内容 |
|---|---|
| src/inference_gateway/ | HTTP 接入、协议和错误、路由算法、后端绑定、媒体 Worker |
| configs/ | 安全起步配置和参数预设示例 |
| deploy/systemd/、scripts/ | Shim 和媒体 Worker 的独立启动入口 |
| tests/ | 网关单测、本地 HTTP/媒体测试、可选后端联调 |
| docs/ | [部署及回滚](docs/deployment.md)、[构建与离线安装](docs/build.md)、[后端对接](docs/backend-contract.md) |

    python -m pip install -e '.[media,test]'
    python -m pytest -q

生产 IP、节点权重、版本和流量切换由 prod-config 唯一维护；运行参数候选在 model-runtime-config，跨协议黑盒验收在 inference-tests。仓库不保存凭据、客户请求或编解码二进制。GPU 调度和 KV 交接仍在引擎。当前提供内网 HTTP 服务；公网 TLS 服务另行迁移。
