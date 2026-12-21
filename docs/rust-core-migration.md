# Rust Shim 的运行边界

最低支持基线为 `3b46c15`。`scripts/start-shim` 启动 Rust 入口，HTTP 和 TLS 共用请求处理逻辑。图片和视频交给独立 Rust Worker；Python 仍用于发布工具、离线验证和历史交接。回退使用匹配配置的上一份受支持 Rust 制品。

## 模块职责

| 目录 | 责任 | 边界 |
|---|---|---|
| `crates/gateway/src/config` | 类型化部署配置、模型别名、能力验证与热加载 | 客户端指定内部路由 |
| `crates/gateway/src/models` | DeepSeek、K31、通用模型公开参数和兼容策略 | 选择 P/D、计算视觉 token |
| `crates/gateway/src/backends` | Router/Dynamo 契约、请求头隔离、租户/缓存/会话作用域 | 重复模型策略和媒体转换 |
| `crates/gateway/src/protocol` | Chat/Responses/Messages 请求与响应、usage、终态、工具兼容 | 伪造 token 用量或提前成功 |
| `crates/gateway/src/transport` | Rust HTTP 生命周期、连接复用、异步背压、取消、超时、分阶段延迟 | 模型专用分支 |
| `crates/gateway/src/history` | 授权续接、持久化、跨节点 peer、事务及配额 | 用 session hint 授权读历史 |
| `crates/gateway/src/media` | Unix socket 客户端、作用域、媒体字段定位与预算 | 图片/视频编解码 |
| `crates/gateway/src/bin/media_worker` | Rust 媒体 Worker 与独立 shim-codec | HTTP 推理转发 |
| `tests/conformance` | 历史样本与 Rust 差分、真实 HTTP/流式验证 | 用静态检查替代集成验证 |

模型策略与后端适配独立选择：相同模型可以绑定 Router 或 Dynamo；同一后端承载多个模型。每个请求使用同一份已验证的快照读取命名空间、能力、协议和配置版本。配置错误失败关闭，不自动降级到其他后端。

## 版本交接

- [同机更新](ingress-rollout-tool.md)只调整新连接的去向。复用旧连接的请求和在途 SSE 继续在原进程执行，退役前核对连接、在途、历史与账本。
- [本机历史服务](history/rolling-upgrade.md)独立持有写锁。两版网关通过同一授权套接字续写，保持节点标识、绑定、作用域和密钥一致。跨机主备切换另需交接权威数据。
- [媒体 Worker](media-worker-release-smoke.md)单独维护。只更新网关时可继续使用原 Worker。切换 Worker 时先确定任务、临时目录和缓存的归属。
- 升级前按[统一入口](unified-ingress.md)和[主备](primary-standby.md)的回环测试核对准入、转发、缓存、历史与排空。早期迁移实验见[历史验证记录](rust-validation.md)。
