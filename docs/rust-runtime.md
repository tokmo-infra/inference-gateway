# Rust 运行与容量

Rust 核心使用一个进程和多线程 Tokio 运行时。模型配置选择策略，后端绑定选择 Router / Dynamo 契约；HTTP 连接池和资源控制由传输层统一提供。媒体编解码仍在独立 Python Worker，历史 SQLite 在阻塞工作线程执行。

普通 HTTP 入口的所有监听 socket 由一个 `shim-accept` 线程接收连接，避免接入任务与高频 SSE 任务竞争同一个 Tokio 调度队列。接收到的 socket 先从接入运行时注销，再交给原业务运行时注册；HTTP/1、HTTP/2、请求处理和 SSE 都在业务线程执行。不会增加中间转发节点，也不改变端口、来源身份、主备归属、TLS 策略或历史存储。接入线程仍受原服务的 CPU 配额和绑核约束。

`SHIM_MAX_CONNECTIONS` 同时覆盖所有普通 HTTP 监听地址上的空闲连接、等待业务线程调度的连接和正在服务的连接。交接任务直接占用这份额度，没有额外无界队列。关闭服务时先关闭监听 socket，再让已开始的 HTTP/SSE 请求完成；主备入口继续使用既有的 drain gate 和排空策略。

| 参数 | 初始值 | 含义 |
|---|---|---|
| `SHIM_RUNTIME_THREADS` | `SHIM_WORKERS`，默认 32 | Tokio 线程与 JSON / SQLite 阻塞线程的各自上限；应与 CPU 配额一起配置 |
| `SHIM_MAX_INFLIGHT` | 12000 | 正数为进程活跃推理请求上限，达到时返回 `503 gateway_capacity_exceeded`；0 关闭此项限制，在途请求与 SSE 仍计数。调用方、连接和内存额度独立生效 |
| `SHIM_MAX_CONNECTIONS` | 24000 | 已接入客户端连接上限，包含空闲 keep-alive；超额连接关闭 |
| `SHIM_REQUEST_MEMORY_MIB` | 4096 | 读取、解析和准备请求的共享内存预算 |
| `SHIM_STREAM_MEMORY_MIB` | 4096 | 响应及流式事件缓冲的共享预算 |
| `SHIM_MEDIA_LINK_BPS` | 未设置则关闭预算 | 填实际链路 bit/s；多媒体处理预算固定为链路的 80%，另留 8% 协议开销余量 |

上传时若共享内存暂时不足，同一预算最多容纳 64 个等待者，每次上传的所有分块累计最多等待 250 ms。单次预留超过总预算、等待名额已满或等待超时，返回 `503 gateway_capacity_exceeded`。调用方策略中的排队或并发限额分别返回 `429 pending_limit` 或 `429 caller_concurrency_limit`。

一万条流式连接通常需要至少两万个转发 FD，再加上监听、空闲连接池、媒体与历史。systemd 示例使用 `LimitNOFILE=131072`；持续请求能力需在相同并发下另测。并发量、请求体长度、每秒事件数、带宽和线程利用率都必须一起测量。

请求使用共享 HTTP 客户端、独立请求头，不保留调用者 cookie，不自动重试生成。连接池只限制空闲连接数量，不设置 100 连接的隐式活跃队列。大 JSON 解析离开 IO 线程，流式读取按可用数据转发，客户端断开会释放上游、许可与缓冲预算。

## 媒体带宽

例如链路为 1 Gb/s，设置 `SHIM_MEDIA_LINK_BPS=1000000000`。80% 是 800 Mb/s；扣除 8% 开销余量后的应用载荷预算约为 92.59 MB/s，令牌桶最大突发 256 KiB。所有模型和线程共享同一个实例预算。识别出媒体请求后，在媒体处理前计入已接收请求体，再按块限制发往后端的媒体请求体；文本请求和输出 SSE 不消耗此额度。取消等待不会留下长时间的预占债务。

这是应用层处理吞吐预算。媒体识别发生在 JSON 解析后，此时 TCP 接收缓冲可能已收到数据。若需要限制瞬时入站流量，请在网络层设置。严格的入站链路整形需要发送方或网络设备配合。当前实现不修改生产网卡或系统 tc 配置；排队请求受整体内存和并发预算约束。

模型侧内网升级至 25 Gb/s 后，可使用 `configs/capacity/lan25g.env.example` 的 25,000,000,000 bit/s 链路基准。固定 80% 策略将媒体总预算限制为 20 Gb/s，预留 5 Gb/s；扣除协议开销余量后，媒体载荷预算约 2,314,814,815 byte/s（18.52 Gb/s）。并发、线程和内存仍需分别配置；该值不会改变公网带宽。容量环境变量在进程启动时读取。逐台切走新流量、排空连接并重启进程，使新值生效。发布要求见[双机部署](asymmetric-nodes.md)。

## 验证与观测

启用调用方账本时，`first_ms` 的字段以 Shim 开始处理请求为零点，单位毫秒：`upstream_byte` 是首个非空上游响应体数据块，流式请求另有 `event`（首个非 ping JSON 事件）、`reasoning`（思考增量）、`text`（正文）、`tool`（工具）。事件时间采自网关解析增量时，多种内容同块到达时可以相同。尚未观察到的字段为 null，非流式只记录上游首块时间。客户端实际看到正文还取决于后续网络与代理。原有 first_content 仍包含思考和工具。

`http_status` 记录响应 HTTP 状态，`status` 是终态。传输中断时，`err` 区分发头前断开 client_gone、发头后中断 client_abort 和上游返回的 upstream_499。即使转换失败或连接已断，只要已读到用量，`usage_src` 保持 upstream。

`/shim_health` 显示运行时、线程数、路由、活跃请求和预算占用。`/metrics` 提供请求读取、解析排队、准备、上游响应头、首字节、首内容及完整请求耗时，以及拒绝、取消、带宽等待和输入输出字节数。首内容时间不以 HTTP 200、SSE 心跳或角色事件代替。

接入观测增加 `shim_http_connections_accepted_total`、`shim_http_dispatch_pending`、连接额度拒绝、socket 注册失败、任务异常，以及按 transient/backoff/fatal 分类的 `shim_http_accept_errors_total`。accept 错误日志按计数的 2 次幂采样，包含 errno；暂时性网络错误不会一律停顿 100 ms。`shim_phase_seconds` 的 `http_accept_dispatch` 测量 accept 到业务任务首次运行，`http_accept_first_request` 测量 accept 到该连接第一个完整 HTTP 请求头进入服务。它们不含客户端到 accept 的时间，也不替代客户端 TTFT；keep-alive 后续请求不重复计入接入直方图。

`capacity-probe` 仅允许 loopback 地址与固定合成模型。后端默认尝试每 50 ms 发送一个内容事件，结果需同时记录实际事件率，客户端测量完整的一万条活动 SSE、首内容延迟、终态、错误数及峰值连接。使用独立 CPU 和内存配额，并在测试前后核对生产进程状态。

    cargo build --release --locked --bin capacity-probe
    capacity-probe --mode backend --listen 127.0.0.1:18082 --hold-seconds 40 --interval-ms 50
    capacity-probe --mode client --url http://127.0.0.1:18083 --concurrency 10000 --ramp-seconds 5 --input-bytes 1024 --output capacity-result.json

中间的 Rust Shim 必须使用独立配置，把 `capacity-fixture` 绑定到 loopback 后端；禁止复用模型服务配置。先验证 32 核，再依据实测决定是否扩到 48 / 64 核。吞吐验收以实际负载下持续完成的请求为准。

不同带宽、主备部署及新历史就近存储见[双机部署](asymmetric-nodes.md)。
