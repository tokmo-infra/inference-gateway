# Rust 统一入口：候选与切流

主备候选使用独立的 tokmo-shim-primary-standby.service（原通用 tokmo-shim-ingress.service 保留）、规则、密钥、TLS 证书、账本、历史目录与失败目录。安装候选之前检查每个端口和路径不与现役进程重叠；此变更不包含生产配置。A2/62 主用，A1/61 仅在回环验证或维护交接时使用；正常流量只访问主机；云侧隧道的业务目的地址可以不同于公网 VIP，须分别核对两个监听。见 [主备候选、隔离验证和维护交接](primary-standby.md)。

- 新制品默认 SHIM_INGRESS_IMPLEMENTATION=rust，要求 SHIM_INGRESS_CALLERS_PATH、SHIM_TLS_CERT、SHIM_TLS_KEY 和可信模型绑定。TLS 默认 18443，管理端默认只在 127.0.0.1:18081 提供健康及指标。TLS 保留 Chat、Responses、Models 和最小健康探针；TLS 的 Messages 和 count_tokens 分别要求显式路径授权，Plain 保留已有路由。两者均校验实际 TCP 来源；不会信任客户端转发头。模型白名单使用规范名。证书和策略文件原子替换，配置有错时保持当前有效版本；准入额度的变化需要排空后重启。默认凭据错误 403。
- 调用方文件见 configs/ingress-callers.example.json。每条 New API 渠道用独立凭据；不能用同一份凭据承诺对两个渠道隔离。生产不要使用免密，并保持 binding key 和部署标识在密钥轮换期间不变。
- 普通 body 缺省 16 MiB；授权 DeepSeek 大图通道允许最大 128 MiB 原图（现有媒体 Worker 限制）、192 MiB HTTP JSON。A2 应从现有 1 Gb/s 媒体预算开始。授权媒体不替代 Worker 的解码、像素和模型输入限制。只有测过 New API、TLS 和真实 Worker 整链路才能放行该档。
- 用量账本按北京时间写 usage-YYYYMMDD.jsonl。目录由服务用户持有，建议 0750，账本权限 0640。对账同时核对 status、err 和 usage_src。必须监控写入、缺 usage 和丢弃指标；丢失或截断的 SSE 不算完整成功。失败留档见 [失败请求留档](failure-capture.md)。
- 启用 Responses 的 Shim 持久历史时使用 strict-local；A1/61 和 A2/62 各用本机历史目录和不同节点 ID，均不配置 SHIM_HISTORY_PEER_NODE、SHIM_HISTORY_PEER_URL 或 SHIM_PEER_PORT。新会话和续轮都只进入当前服务地址的拥有者；维护交接前须确认目的节点持有权威记录。原 owner 不是迁移后的路由证明：旧 ID 按原字节在持有迁移副本的节点查询，底层仍按模型与认证渠道验证授权。日志配置不改变正式流量的分配。没有可审计的根归属证据就不迁；这些请求继续用经过审核的旧兼容目标。工具只支持本仓库的 Rust 存储，不能迁移模型后端原生 ID。公开候选对 backend-owned Responses 只发送无存储请求；带未验证原生续轮 ID 的请求返回 404，应继续在经授权的兼容目标处理，或使用已验收的 Shim 历史绑定。对原生引擎逐个确认 cache_salt 有效；若引擎不支持，必须关闭共享缓存或使用按渠道隔离的后端后才上正式流量。

对已排空的源，用 SQLite Backup API 生成一致性快照，在隔离目录恢复校验。先备份目的库，在两端停止所有写入且确认快照无增量时，运行 deploy/history/migrate.py。传入源与目的私有目录、规则、调用方文件、绑定及集群密钥文件，以及部署标识。manifest 是私有 JSON 数组，每项包含 owner、root、old_scope、model、caller、evidence（人工验证的发行或账本证据引用）；echo、工单和 PR 禁止写实际 manifest 或密钥。先用快照演练，重复、碰撞或验证失败时事务回滚。验收旧 ID 续写及新 ID、审计迁移报告并保留一致性备份。若 A2 已接受新写入，回切必须继续使用 A2 当前历史权威，不能恢复旧快照并让 A1 写入。

候选的标准离线回归：python3 tests/fixtures/unified_ingress_smoke.py PATH_TO_GATEWAY deploy/history/migrate.py --large --drain 65。脚本只启动回环端口、一次性证书、合成凭据与模拟后端。有本地媒体依赖时加 --media-worker，离线检查真实 Unix socket 编解码。它不能证明真实 New API、GPU、历史权属、带宽或生产网络已验收。

主备候选不做双端点分流，不在 Shim 之间转发普通请求。维护时依次暂停新请求、排空 SSE/历史/账本、停止并隔离旧 owner、交接权威数据及独占服务地址、验证新 owner 后再恢复流量；回切执行相同步骤。不能证实独占时保持停服。

## 同机替换 Python（不移动 VIP/WG）

同一主机的旧入口保持监听，新 Rust 先在独立端口运行，两者使用独立的账本、失败目录和历史写入目录。对已验收的端口，只改变**新 TCP 连接**的去向；已建立的连接、包括随后复用的请求，仍交给原进程。不得据一次在途数为零就停止它。持续确认旧入口不再得到新连接、可复用连接及在途均为零、SSE 已结束、账本和历史均已落盘，才可退役。回退同样只改变新连接的去向，并保留已签发历史的权威写入端。只有在另外的维护交接中才考虑转移主机角色。

私网入口可以按审核过的单个直连来源兼容旧客户端。每个来源的允许路径、模型和额度须显式列出；生产与测试使用各自的策略。不将源地址、客户端自报凭据或渠道头视作已认证的终端用户。匿名兼容仅用于无需服务器保存上下文的调用；客户端携完整上下文可发起新请求，需要靠服务端保存并按 ID 续写的客户端要单独验收。旧的 allow_keyless_src 策略会产生稳定的调用方作用域，不适用于多个不可信调用方共用的匿名出口。公网 TLS 继续使用原 caller 策略。
