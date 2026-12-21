# Rust 统一入口：候选与切流

主备候选使用独立的 tokmo-shim-primary-standby.service（原通用 tokmo-shim-ingress.service 保留）、规则、密钥、TLS 证书、账本、历史目录与失败目录。安装候选之前检查每个端口和路径不与现役进程重叠；此变更不包含生产配置。A2/62 主用，A1/61 仅在回环验证或维护交接时使用；正常流量只访问主机；云侧隧道的业务目的地址可以不同于公网 VIP，须分别核对两个监听。见 [主备候选、隔离验证和维护交接](primary-standby.md)。

- 新制品仅启动 Rust，要求 SHIM_INGRESS_CALLERS_PATH、SHIM_TLS_CERT、SHIM_TLS_KEY 和可信模型绑定。TLS 默认 18443，管理端默认只在 127.0.0.1:18081 提供健康及指标。TLS 保留 Chat、Responses、Models 和最小健康探针；TLS 的 Messages 和 count_tokens 分别要求显式路径授权，Plain 保留已有路由。两者均校验实际 TCP 来源；不会信任客户端转发头。模型白名单使用规范名。证书和策略文件原子替换，配置有错时保持当前有效版本；准入额度的变化需要排空后重启。默认凭据错误 403。
- 调用方文件见 configs/ingress-callers.example.json。每条 New API 渠道用独立凭据；共用凭据的渠道会被识别为同一身份。生产使用认证凭据，密钥轮换时保持 binding key 和部署标识不变。
- 早期候选配置示例：普通请求体 16 MiB，DeepSeek 大图通道允许 128 MiB 原图、192 MiB HTTP JSON，A2 媒体链路按 1 Gb/s 估算。部署时按实际链路、调用方和下文的统一媒体额度配置。放量前用 New API、TLS 和真实 Worker 整链路验证解码、像素与模型输入限制。
- 用量账本按北京时间写 usage-YYYYMMDD.jsonl。目录由服务用户持有，建议 0750，账本权限 0640。对账同时核对 status、err 和 usage_src。必须监控写入、缺 usage 和丢弃指标；SSE 收到完整成功终态后才计为成功。失败留档见 [失败请求留档](failure-capture.md)。
- 启用 Responses 的 Shim 持久历史时使用 strict-local；A1/61 和 A2/62 各用本机历史目录和不同节点 ID，均不配置 SHIM_HISTORY_PEER_NODE、SHIM_HISTORY_PEER_URL 或 SHIM_PEER_PORT。新会话和续轮都只进入当前服务地址的拥有者；维护交接前须确认目的节点持有权威记录。迁移后用旧 ID 的原始字节在持有迁移副本的节点查询，按模型与认证渠道校验权限。ID 中的原 owner 仅标识签发节点。日志配置不改变正式流量的分配。没有可审计的根归属证据就不迁；这些请求继续用经过审核的旧兼容目标。工具仅迁移本仓库 Rust 存储的记录，后端原生 ID 继续由原后端管理。公开候选对 backend-owned Responses 只发送无存储请求；带未验证原生续轮 ID 的请求返回 404，应继续在经授权的兼容目标处理，或使用已验收的 Shim 历史绑定。对原生引擎逐个确认 cache_salt 有效；若引擎不支持，必须关闭共享缓存或使用按渠道隔离的后端后才上正式流量。

对已排空的源，用 SQLite Backup API 生成一致性快照，在隔离目录恢复校验。先备份目的库，在两端停止所有写入且确认快照无增量时，运行 deploy/history/migrate.py。传入源与目的私有目录、规则、调用方文件、绑定及集群密钥文件，以及部署标识。manifest 是私有 JSON 数组，每项包含 owner、root、old_scope、model、caller、evidence（人工验证的发行或账本证据引用）；echo、工单和 PR 禁止写实际 manifest 或密钥。先用快照演练，重复、碰撞或验证失败时事务回滚。验收旧 ID 续写及新 ID、审计迁移报告并保留一致性备份。若 A2 已接受新写入，回切时继续使用 A2 当前历史权威。恢复旧快照并让 A1 写入会丢失新增记录。

候选的标准离线回归：python3 tests/fixtures/unified_ingress_smoke.py PATH_TO_GATEWAY deploy/history/migrate.py --large --drain 65。脚本只启动回环端口、一次性证书、合成凭据与模拟后端。有本地媒体依赖时加 --media-worker，离线检查真实 Unix socket 编解码。真实 New API、GPU、历史归属、带宽和生产网络需分别验收。

### Dynamo 推理前缀：默认共享，按绑定开启 caller 隔离

Rust 统一入口只对 `dynamo-contract` 的出站 `X-Tenant-ID` 应用此策略。对 Shim 管理历史或明确无状态的绑定，普通已登记 caller 默认共享部署与 binding namespace 的前缀。键仍是原 `shim-binding/v1` HMAC（purpose 为 `cache-namespace`，输入依次为部署 tenant、binding namespace）。使用同一绑定密钥、tenant 和 namespace 时，与旧无注册表 HTTP 线路的键逐字节相同。这里只选择前缀分区，实际命中还取决于输入和引擎中是否仍有该前缀。

在 `SHIM_RULES_PATH` 的 `backend_bindings["deepseek-v4.1-flash-1017"]` **现有对象中**增加以下字段即可按 caller 隔离（示例是字段片段）：

```json
{ "isolate_prefix_cache_per_caller": true }
```

删除字段或设置 JSON 布尔值 `false` 即关闭隔离。保留其余规则，在同目录写完完整 JSON 后原子替换原文件；进程约每 2 秒检查一次。开关与同文件的 binding 配置一起校验、一起生效，已开始读请求体的推理仍使用原规则快照。类型错误（如字符串 `"false"` 或 `null`）、非法绑定等使整次更新失败，继续使用上一份有效规则；管理端 `/shim_health` 的 `rules_error` 可供检查。部署 tenant 和密钥仍是启动材料，不随这个开关轮换。

| 入口 / 原有授权 | 缺省或 `false`：前缀分区 | `true`：前缀分区 |
| --- | --- | --- |
| 普通已登记 caller（含 TLS keyed） | 当前部署 + binding namespace | 原 `ingress-channel/v1` caller tenant + binding namespace |
| 已匹配且显式批准 `legacy_binding_cache` | 原 legacy tenant、密钥与 namespace | 前缀单独改用当前 caller 的键；匿名兼容来源用原请求级 tenant |
| 匿名 `plain_source_compat`，无 legacy 授权 | 每请求独立 | 每请求独立 |
| 无注册表的固定 tenant 入口 | 原固定 tenant | 同左；无可信 caller 可再细分，不使用客户端 Bearer 或自报头作身份 |

已在旧注册 TLS 私有分区预热的内容不会搬迁或双读。若需继续命中那个分区，应使用相同密钥、部署、caller 名及 namespace 并显式设为 `true`；共享模式复用原部署的共享分区，各 caller 的私有预热仍留在原分区。单独改变 binding namespace 本来就会改变历史 contract scope，切换前缀策略本身无需改 namespace。

普通 caller 的 `X-Dynamo-Session-ID` 仍按 caller 派生；显式 legacy 的旧 session 线路及其限制也保持原样。两种模式都不改变 `bound.scope`、Conversation owner、写入/续写授权、凭证与模型 ACL。该规则不改写 Router/legacy 的 salt、媒体键或独立后端的 native history；非 Dynamo 绑定配置 `true` 会被拒绝。Dynamo 若声明或默认使用 backend 历史 owner，不会被默认切入部署共享分区；启用 Responses 的 Dynamo binding 仍必须由 Shim 管理历史。

### 公网 TLS 的连接期限

| 阶段 | 旧 Python 现役值 | 统一 Rust |
| --- | --- | --- |
| TLS 握手 | 10 秒 | 同默认值；SHIM_TLS_HANDSHAKE_S 可覆盖，须为正数。 |
| 握手后首个完整请求头 | 15 秒 | 同默认值；SHIM_TLS_FIRST_REQ_S=0 可关闭。首请求以收到完整请求头为准。 |
| HTTP/1.1 响应结束后的空闲复用 | 120 秒 | 同默认值；SHIM_TLS_KEEPALIVE 控制等待下一完整请求头的时间，设为 0 时不留空闲复用窗口。HTTP/2 保留首请求期限；此后不套用 HTTP/1.1 空闲期限。 |
| TLS 上传、推理与 SSE | 读体 300 秒；TLS 代理连上游 10 秒，代理本身无全局 SSE 总时限或读空闲时限 | 保留现有的 300 秒读体、10 秒上游连接期限、按模型绑定配置的总时限和 Kimi 900 秒上游空闲等策略。连接期限不作用于已收到完整请求头的请求、排队、推理或 SSE。统一入口关闭监听后自然排空，不继承旧 Python 停机时的强制取消期限。 |
| 连接和请求并发 | 每进程 2048、单来源 512；各 caller 分别限制 pending、在途和等待 | 连接默认额度不变，多个 TLS 地址共享；Rust 仍从握手前计数，Python 从握手成功后计数。各 caller 的并发与排队逻辑不变。 |

这些 TLS 秒数支持小数，最大 86400。Plain、管理和历史 peer 不使用这些期限。主备非监听预检也校验参数；不建立连接。

关停时停止接受新连接；握手未完或首个完整请求头尚未交给应用的连接会立即释放，首请求期限设为 0 时也一样。已交付的请求由 HTTP 协议层继续排空；单条 TLS 连接任务失败只记录并回收该任务。HTTP/2 的 GOAWAY/PING 需要对端响应，即使已无活跃流，排空也可能仍在等待。若超过 1 秒，网关会记录 `public TLS HTTP/2 drain: still waiting`，继续驱动连接，不加会中断 SSE 或丢失待发送数据的总时限。该日志表示排空仍在进行。

主备候选不做双端点分流，不在 Shim 之间转发普通请求。维护时依次暂停新请求、排空 SSE/历史/账本、停止并隔离旧 owner、交接权威数据及独占服务地址、验证新 owner 后再恢复流量；回切执行相同步骤。确认独占后再恢复服务。

## 同机替换 Python（不移动 VIP/WG）

同一主机的旧入口保持监听，新 Rust 先在独立端口运行，两者使用独立的账本、失败目录和历史写入目录。对已验收的端口，只改变**新 TCP 连接**的去向；已建立的连接、包括随后复用的请求，仍交给原进程。在途数降至零后，还需检查空闲连接是否仍可复用。持续确认旧入口不再得到新连接、可复用连接及在途均为零、SSE 已结束、账本和历史均已落盘，才可退役。回退同样只改变新连接的去向，并保留已签发历史的权威写入端。只有在另外的维护交接中才考虑转移主机角色。

私网入口可以按审核过的单个直连来源兼容旧客户端。每个来源的允许路径、模型和额度须显式列出；生产与测试使用各自的策略。不将源地址、客户端自报凭据或渠道头视作已认证的终端用户。匿名兼容仅用于无需服务器保存上下文的调用；客户端携完整上下文可发起新请求，需要靠服务端保存并按 ID 续写的客户端要单独验收。旧的 allow_keyless_src 策略会产生稳定的调用方作用域，不适用于多个不可信调用方共用的匿名出口。公网 TLS 继续使用原 caller 策略。


### 按模型和协议配置媒体输入

在对应的 `backend_bindings.<model>.media_inputs` 下按 endpoint 配置。未配置的 endpoint 延续原有能力；配置后为白名单，缺省布尔值为 false、视频模式为 off。仅支持已启用的业务 endpoint，不扩展 count_tokens。生产 Kimi K3.1 对应示例见 configs/backend-bindings.loopback.json。

    "media_inputs": {
      "chat/completions": {"image_inline":true,"image_url":true,"video_inline":"native","video_url":"native"},
      "responses": {"image_inline":true,"image_url":true,"video_inline":"frames","video_url":"frames"},
      "messages": {"image_inline":true,"image_url":true,"video_inline":"frames","video_url":"frames"}
    }

- native 仅用于 K31 Router Chat。外链视频先在隔离 Worker 重编码为 MP4。frames 是通用的画面兼容模式：每请求一个视频，按时间顺序取至多 8 张 JPEG，不含音频，可能漏掉短暂画面。可按 endpoint 将 video_url 或 video_inline 单独设为 off。仅在后端通过原生视频验收后才启用 native。
- Chat 使用 video_url.url；Responses 使用 input_video.video_url；Messages 使用 video.source（type=url、url，或 type=base64、media_type、data）。Chat/Responses 内嵌输入使用 data:video/mp4;base64,...。图片对应 image_url、input_image 和 image。外链只允许直接返回媒体的公网 HTTPS 域名，443 端口。未启用统一限额时，每请求最多 8 个图片链接，每图 16 MiB，视频链接 128 MiB。仍受下载时间、内容类型、像素与转码预算约束。
- 未启用统一限额时，K31 内嵌视频原文件最多 100 MiB，整个入口 JSON 最多 150,000,000 字节，另受调用方、前置代理和 New API 限制。外链上限仅适用于被原样转发的 URL。须开启 SHIM_MEDIA_ENABLE、SHIM_MEDIA_ENABLE_VIDEO 和 SHIM_MEDIA_REMOTE_IMAGES，并部署支持新配置的隔离 Worker。先更新 Worker，再发布新网关及规则。外链和内嵌、抽帧及原生结果各有独立缓存键。

### 统一媒体额度（Rust + 隔离 Worker）

在 rules.json 根节点配置，示例见 configs/backend-bindings.loopback.json：

    "media_limits": {"max_images":600,"max_videos":1,"image_mib":128,"video_mib":150,"total_mib":150,"body_mib":256}

- 上述数值也是可配置的最高值；max_videos 可设为 0，其他项须为正整数。使用该策略时，三款模型的每个业务 endpoint 均需显式配置 media_inputs，count_tokens 除外。DS 4.1 Flash、GLM 5.3 Flash 只开放图片，K31 另开放视频（模式见上）。GLM 保持 remote-images-worker，开启统一策略后内嵌静态图片也先交 Worker，必要时压缩为不超过 4 MiB 的 JPEG/PNG，保留合规 JPEG/PNG 字节。支持 JPEG、PNG、WebP、BMP、GIF、HEIC/HEIF、AVIF、TIFF 和 ICO。动图采样及可选的 image_output 配置见[图片输出策略](media-worker-release-smoke.md#图片输出策略)。
- 单图 128 MiB、单视频 150 MiB，每请求合计 150 MiB；按解码后文件与下载实际字节累计，重复图片逐次计数，含展开的历史。HTTP JSON 最多 256 MiB，仍取调用方和监听器限额中较小值；New API、模型上下文和后端各有独立限制。大于 100 MiB 的 K31 原视频先转码，不放宽原生直通门槛。
- 原子替换 rules.json，既有监视器每 2 秒检查元数据，变更后异步验证并整份替换。非法变更保留旧快照，已接收的请求不切换预算。先升级 Worker 和网关，再启用规则。未配置 media_limits 保持旧入口限额。线上按发布控制器同步更新持久化规则及校验记录。

### Stream mode in request logs and the usage ledger

The access line and authenticated usage ledger record `stream_input` from the
top-level JSON object at Shim ingress, before any compatibility rewrite. Its
string values are `true`, `false`, `null`, `missing`, `invalid` (other types),
or `unavailable` (no parsed object). The field contains no user-supplied text.
Older records lack this field. Treat them as unknown. A relay before Shim may
have rewritten the request.

The existing `stream` flag continues to describe the selected response mode.
On preparation failures it reflects the parsed boolean when available. Use
the status and mode together when investigating successful streams.

DeepSeek Flash 1017 and 1214 Messages with protocol compatibility enabled
treat a top-level `"stream": null` as omitted when preparing the Dynamo request.
Both default to a complete JSON response. Only the boolean `true` enables SSE.
