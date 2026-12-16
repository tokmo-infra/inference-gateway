# 多 worker 与首 token 延迟

本文记录 Python 多进程入口的配置。Rust 统一入口使用单进程、多线程，线程数、连接额度和阶段耗时见 [Rust 运行与容量](rust-runtime.md)。

高并发、长上下文和大量 SSE 帧会占满单个 Python 事件循环。即使容器允许使用多核，单 worker 也可能来不及读取请求、建立上游连接和转发首个内容事件。引擎侧排队很短时，客户端 TTFT 仍可能持续上升。

通用入口 `llm-shim` 支持 `SHIM_WORKERS`，对所有模型、Router/Dynamo 绑定及旧转发路径生效。默认值 1 保留原进程数；高并发部署应按实际 CPU 预算显式设置，例如 8 核容器设置 `SHIM_WORKERS=8`。容器 CPU 配额限制可用算力，worker 数需要单独配置。较大的专用 CPU 节点可以设置 24 或 32 个 worker，并匹配 CPU 配额；核对物理核、超线程和媒体进程预算，避免只增加 worker 而仍被较小的 cgroup 配额限制。

每个 worker 独立创建事件循环、媒体客户端、上游连接池和 SQLite 连接，Linux 多进程部署为每个 worker 创建独立 `SO_REUSEPORT` 监听 socket，由内核分散新连接，避免共享 accept 队列把请求集中到少数进程；其他平台保留共享监听。`SHIM_BACKLOG` 默认 4096。任一 worker 意外退出时，父进程停止剩余 worker 并返回非零，由容器或 systemd 重启完整服务组。正常 SIGTERM/SIGINT 先停止接纳并按 `SHIM_SHUTDOWN_SECONDS` 排空，超时后才结束剩余 worker。

上游连接池在应用启动时创建、清理时关闭，覆盖 Chat、Responses、Messages 等转发。`SHIM_UPSTREAM_CONNECTION_LIMIT` 是每个 worker 的连接上限，默认 0 保持原先不限接纳数量的行为，避免 aiohttp 默认 100 条连接给长流引入隐藏队列。配置非零值时要把排队等待纳入 TTFT 预算。连接超时仍为 10 秒；各模型原有读超时、usage 和终态策略保持。共享池不保存 Cookie 或租户级默认凭据，鉴权与请求头仍按每条请求绑定。

流式读取最多处理当前已到达的 64 KiB，不等待填满再发送。每次转发后让出事件循环，防止一个已经缓冲的长流独占执行。SSE 扫描消费已解析前缀一次，避免逐帧复制剩余大块数据；继续保留协议校验与真实 usage，不通过提前发送成功终态降低 TTFT。Chat/Messages 不再为未使用的 Responses 本地历史复制整个请求。

## Responses 历史与身份

多 worker 使用共享持久化历史。每台机器的 worker 必须使用相同 `SHIM_HISTORY_NODE`、历史目录、身份密钥和命名空间。历史操作在 HTTP 事件循环之外执行，并以同一目录的 `responses.lock` 跨进程串行化完整操作，覆盖读取、容量检查、写入和清理。不同机器继续使用既有认证 peer 协议；文件锁仅用于同一台机器的本地磁盘。

进程内 `history_store=local` 不支持多 worker：启动配置会拒绝；运行中规则改成该配置也会拒绝相关请求。单 worker 的原有行为继续可用。会话亲和仍由可信租户、模型命名空间和会话提示派生，不包含 PID，换 worker 不改变 Dynamo 会话 ID。

可选独立 peer 监听设置：

```sh
SHIM_WORKERS=8
SHIM_PEER_PORT=8443
SHIM_PEER_TLS_CERT=/etc/shim/node.crt
SHIM_PEER_TLS_KEY=/etc/shim/node.key
```

启用后 peer 端口只接受 TLS，公共端口隐藏内部历史路径。需要开启持久化历史并提供证书；`SHIM_PEER_HOST` 默认沿用 `SHIM_HOST`。不设置 peer 端口时保持原有单监听部署方式。

## 验证

`/shim_health` 的 `worker_pid` 用于内部检查进程分布。使用多条独立连接，避免一个 keep-alive 连接始终命中同一 worker。进程数之外，还要检查首内容延迟、入口 TCP 接收队列、健康接口响应、上游连接复用和 504。

`tests/test_transport.py` 用真实 HTTP 验证连接复用、Cookie/认证隔离，以及 144 条并发长流在终态被阻塞时仍全部收到首内容，覆盖三个协议、DeepSeek、K31和旧路径。`tests/test_workers.py` 启动真实子进程，验证跨 worker 历史续接、稳定会话 ID 和子进程失败后的整组退出。验证模型输出、GPU 性能和端到端 TTFT 时，保持有效请求、并发和缓存起点一致。
