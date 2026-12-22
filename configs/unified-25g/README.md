# 统一入口与媒体 Worker 的 25 Gb/s 配置示例

这套示例对应网关 `a57e03a` 的参数组合。网关、媒体 Worker 和独立历史服务分开运行。应用时将容量参数合入各自的环境文件，保留本机套接字、存储路径、身份、网络策略与凭据。仓库中的通用默认值保持原样。

| 文件 | 作用 |
|---|---|
| [gateway.env.example](gateway.env.example) | 网关 32 个运行线程，16 GiB 请求预算和 4 GiB 流式预算。单请求与多请求竞争时的图片窗口均为 8。 |
| [worker.env.example](worker.env.example) | 64 个图片槽，共享 32 GiB 解码预算。与网关使用相同的队列倍率 6。 |
| [rules.loopback.json](rules.loopback.json) | 作为 `SHIM_RULES_PATH` 的本机示例，包含四条绑定、协议和媒体规则、预填充准入参数。 |
| [model-forwarding.loopback.json](model-forwarding.loopback.json) | 作为 `SHIM_MODEL_FORWARDING_FILE` 的配套示例。测试名称转发到独立端点，使用 GLM Flash 的上游模型名。 |

## 部署时的配套设置

- [64 槽 Worker 的 systemd 示例](../../deploy/media-capacity64/shim-media-cap64.service.example)提供沙箱和启动参数。采用本配置时同时调整资源：网关 MemoryHigh/MemoryMax 为 28/32 GiB，Worker 为 36/44 GiB。按节点分配 CPU 并核对共存期间的可用内存。
- Worker 参数为 `--image-queue 192 --video-workers 4 --video-queue 12 --image-cache-max-bytes 137438953472 --image-cache-ttl-seconds 86400`。仅更新网关时可继续使用同一 Worker 和历史服务的 socket。独立 Worker 使用各自的可写索引和临时目录。
- 启用 [HTTPS 图片](../../docs/remote-image-urls.md)时，先设置本站出口拒绝网段，确认隔离 Worker 支持远程来源，再在网关启用 `SHIM_MEDIA_REMOTE_IMAGES=1`。模型授权和接口媒体开关仍分别生效。
- 示例只指向回环地址。接入时按模型一并替换路由、准入键、热更新允许地址、测试转发目标，并核对拓扑和调用方授权。版本标识与 [兼容表](../compat-models.json) 对应。已有部署沿用原来的命名空间、绑定键和历史身份；更新热配置时从当前代次递增。
