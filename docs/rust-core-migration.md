# Rust 核心迁移与职责边界

状态：Rust 核心和隔离候选验证已完成；验证范围与未测项见 [验证记录](rust-validation.md)。SWE 启动仍受最终提交/产物、会话、内存与缓存检查约束。生产入口尚未替换。

当前 Python HTTP 核心约 4400 行，`shim.py` 同时持有旧模型策略、HTTP 转发、SSE 净化与入口生命周期；`shim_contract.py` 又编排新绑定、历史和投影。已有模块划分，但模型判断、后端判断和协议判断仍交织。迁移不以 Rust 代理包住 Python HTTP 转发作为完成标准。

## 目标目录

| 目录 | 责任 | 不承担的责任 |
|---|---|---|
| `crates/gateway/src/config` | 类型化部署配置、模型别名、能力验证与热加载 | 客户端指定内部路由 |
| `crates/gateway/src/models` | DeepSeek、K31、通用模型公开参数和兼容策略 | 选择 P/D、计算视觉 token |
| `crates/gateway/src/backends` | Router/Dynamo 契约、请求头隔离、租户/缓存/会话作用域 | 重复模型策略和媒体转换 |
| `crates/gateway/src/protocol` | Chat/Responses/Messages 请求与响应、usage、终态、工具兼容 | 伪造 token 用量或提前成功 |
| `crates/gateway/src/transport` | Rust HTTP 生命周期、连接复用、异步背压、取消、超时、分阶段延迟 | 模型专用分支 |
| `crates/gateway/src/history` | 授权续接、持久化、跨节点 peer、事务及配额 | 用 session hint 授权读历史 |
| `crates/gateway/src/media` | Unix socket 客户端、作用域、媒体字段定位与预算 | 图片/视频编解码 |
| `src/shim_media` | 独立 Python 媒体 Worker，保留现有 codec 和压缩规则 | HTTP 推理转发 |
| `src/shim` | 迁移期兼容参考与回退实现 | Rust 完成后默认生产转发 |
| `tests/conformance` | Python 参考行为与 Rust 差分、真实 HTTP/流式验证 | 用静态检查替代集成验证 |

模型策略与后端适配独立选择：相同模型可以绑定 Router 或 Dynamo；同一后端承载多个模型。命名空间、能力、协议、配置版本绑定在同一个已验证快照内，单个请求不得跨版本拼装。配置错误失败关闭，不自动降级到其他后端。

## 完成门槛

1. Rust 负责完整文本请求与流式响应关键路径，不经 Python HTTP 入口中转。媒体继续独立进程，避免编解码占用转发执行线程。
2. 对照既有功能清单及已修复问题，验证三协议、DS/K31/通用模型、工具、reasoning、参数/错误、usage、终态、取消、会话作用域和跨节点 Responses 历史。保留故障记录与未测范围。
3. 先在 A1/A2 独立实例、端口、目录和密钥验证；生产 Shim/TLS 的 PID、启动时间和源码/规则哈希保持不变。
4. 并发下验证首内容及时转发、连接池复用、各线程负载与内存上限。Rust 多线程运行时数量与 32 核预算匹配；媒体另有 24 核预算。
5. 代码和验证推送 GitHub `develop/rust-gateway-core`。不提交或推送内网仓库。
6. 功能通过后才清理独立 1 TiB L2 + 2 TiB 上限 L3 测试缓存并启动 C3072/A4608；D 准入保持 4。优先使用已确认的千兆 CPU 节点入口，另一台用于历史 peer 验证；本机回环容量与真实网络压测分别记录。
7. 每十分钟保存可复核的性能快照。首先比较同阶段窗口的端到端 TTFT、TPM、RPM、输入输出长度、缓存命中与错误率；92/93 的较大缓存与直连入口差异明确列出。不能用不同阶段或不同输入长度的 TPM 宣称对齐。
