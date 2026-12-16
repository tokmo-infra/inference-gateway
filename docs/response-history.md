# Responses 会话存储

本页介绍 `responses_history=shim` 的持久会话。先检查模型绑定：`stateless` 使用无状态请求，`backend` 由后端管理历史，`shim` 才由网关管理历史。Shim 保存成功生成的对话，并在下一轮发往后端前展开历史。后端收到 store:false，不会再保存一份。模型本身仍需支持 Responses 和相关工具或媒体类型；本功能不增加 GET、DELETE 或后台生成接口。

| 请求或场景 | 行为 |
|---|---|
| 不传 store，或传 true | 默认存储。JSON 返回前、SSE 发 response.completed 前完成写盘。 |
| store:false | 不保存当前轮；可读取指定的旧响应来续轮。无续轮 ID 的请求可直接无状态执行。 |
| previous_response_id | 按原顺序回放输入、助手输出和工具结果；可从同一旧响应开分支。旧 instructions 不继承。 |
| 未知、过期或不属于当前租户/模型的 Shim ID | 返回 404 response_not_found，且不尝试转发到后端历史。 |
| 已发出的 DeepSeek 原生续轮 ID | 仍按原 route 交给旧 Router，不导入 Shim，也不双写。发布时保留原历史节点映射。其他未接管的旧 ID 可改发完整 input。 |
| 所属节点下线、写入失败或已满 | 返回 503 或 507；流已开始时发 error 事件，不发送成功终态，不自动换节点重写。 |

统一入口使用 `SHIM_HISTORY_PLACEMENT=strict-local`，新建和续写都走本机。主备切换前先交接最新数据。同机蓝绿更新让两个网关连接同一历史服务，见[滚动升级](history/rolling-upgrade.md)。

## 旧版双机分片模式

配置 peer 的独立绑定入口默认均匀分配新会话，也可设置 `SHIM_HISTORY_PLACEMENT=local` 优先选择接入节点，适用于节点间链路较慢的部署。此设置不改变旧 ID 的 owner。目标接近容量上限或暂不可访问时，优先在能写入的另一台创建。后续轮次和分支固定在原节点。另一台可经加密链路访问该分片；不复制、不写第二份。数据库只存当轮新增输入和输出。每次成功存储把该会话的空闲过期时间续到 24 小时；读取和 store:false 不续期。过期行会清理，释放的 SQLite 页供后续写入。失败、未完成的生成不存。

两种模式共用会话预算。`SHIM_HISTORY_SESSION_MIB` 默认和最高均为 128 MiB；`SHIM_HISTORY_SESSION_TURNS` 控制展开历史链的轮数，默认 8192，最高 65536。网关和独立历史服务使用相同配置。模型上下文另按 token 计算。

## 双机分片模式的配置步骤

1. 每台在 /var/lib/shim-history 提供独立的 **96 GiB** 文件系统或目录定额，合计 **192 GiB**，权限 shim:shim 0700。建议采用独立挂载或项目配额；只建立目录不会自动预留磁盘。SQLite 数据库页按每台 **95 GiB** 封顶，额外 **1 GiB** 留给事务日志等开销；两台节点分别写入各自的本地分片。活动会话不提前淘汰，所属节点已满时写入会失败。
2. 两台都安装同一版本。给节点配置不同的 SHIM_HISTORY_NODE，并互填 SHIM_HISTORY_PEER_NODE 和 SHIM_HISTORY_PEER_URL。互访地址使用校验证书的 HTTPS，或通过经批准的加密隧道绑定环回地址。两台保持时间同步。只允许可信节点访问 /_shim/internal/response-history/v1；公网入口应屏蔽该路径。内部通信的 HMAC 密钥通过 SHIM_HISTORY_CLUSTER_KEY_FILE 提供，且两台相同。
3. 使用默认的 signed 身份模式。认证入口先验证客户身份，删除客户自填的 X-Shim-History-Tenant 和 X-Shim-History-Proof，然后注入稳定的租户标识和独立密钥签名。Proof 为十六进制 HMAC-SHA256，消息为 ASCII 前缀 shim-history-tenant/v1、一个零字节和租户标识的字节串。Shim 用 SHIM_HISTORY_IDENTITY_KEY_FILE 读同一身份签名密钥；它与节点通信密钥分开保管，仅供网关使用，禁止传给后端。只有入口确实保留每租户独立且已鉴权的 Bearer 才能使用 tenant-bearer 模式；多租户共用的上游令牌不适用。
4. 先在隔离候选上启用 SHIM_HISTORY_ENABLE=1；两台可互相读写后，再由生产发布配置逐步放量。验收分别从两台发初始请求和续轮，检查流式、工具回填、跨租户 404、过期和只有一个节点存在记录。单节点故障时它拥有的历史暂不可用；未配置复制，磁盘损坏可能丢失该分片。升级和回滚保留两个节点标识与私有卷，旧版不识别新 ID。

SHIM_HISTORY_MODELS 默认是 *；灰度可临时设成逗号分隔的模型名单，只限制新建会话，已生成的 Shim ID 仍可续用。若旧配置显式写了 glm-5.3-flash，清掉该项或改为 * 即可覆盖全部模型。旧版 Python 入口还使用 `SHIM_HISTORY_LEGACY_MODELS` 控制原生 ID 过渡期。

## 新 Router / Dynamo binding

`backend_bindings` 的 `responses_history=shim`、`history_store=shared` 已接入以上存储。沿用 `SHIM_HISTORY_*` 配置，只有双机分片模式需要 peer 端点；`SHIM_HISTORY_MODELS` 同样生效。仅配置 `SHIM_HISTORY_ENABLE` 不会改变 Kimi binding 默认的 stateless owner。

独立绑定模式使用入口已隔离的 `SHIM_BINDING_TENANT`。统一入口根据调用方策略确定身份。历史作用域还包含 namespace、profile、version 和 binding ID。历史身份头在去往后端时剥离。变更绑定版本或命名空间会创建新作用域。旧历史需显式迁移，迁移后由接管数据的历史服务校验访问权限。

### Kimi 与旧入口的调用方隔离

K31 可显式配置 `responses_history=shim`、`history_store=shared` 和
`history_require_identity=true`，使用与其他模型相同的持久化历史策略。
ID 续轮由本服务在官方无状态 Responses 接口之上提供。
省略 `store` 或传 `true` 会保存；`store=false` 可以读取父轮但不保存当前轮。
无父轮的 `store=false` 保持无状态，Chat / Messages 不使用 Responses 历史。

`history_require_identity` 要求 signed 身份模式，验证旧 HTTP/TLS 入口签发的
`X-Shim-History-Tenant` / `X-Shim-History-Proof`，再与绑定作用域组合。
统一 Rust 认证入口已将认证调用方纳入绑定作用域，无需再依赖旧入口签名。
不同调用方即使持有同一个响应 ID 也得到 404；缺失或伪造签名得到 401。
入口继续负责认证和剥离客户伪造的内部头；私网匿名调用仍按直连来源区分，
共享 NAT 地址下的多个租户需要独立的身份凭据。该选项默认关闭，既有固定租户历史的
作用域保持原样；已签发 ID 的绑定先规划历史交接，再调整开关。

验证使用真实 Rust HTTP 入口及 HTTPS peer、合成后端：
`python3 tests/fixtures/kimi_history_smoke.py target/debug/tokmo-gateway`。
覆盖 JSON/SSE、双节点续轮、调用方隔离、工具结果、store=false、owner 重启及
不可用时明确失败。真实模型、媒体和逐台切换仍须单独验收。

Dynamo 的真实 usage 投影、工具恢复和流终态校验先完成，再提交历史。提交失败时 JSON 返回明确错误，SSE 只发送 error，不制造 completed 或 `[DONE]`；已经生成的增量不回收。无状态请求不写库；续轮 `store=false` 可读父记录，但新 ID 不可再次续接。

## Recover using a client-held transcript

On a definite HTTP 404 with error.code=response_not_found and error.param=previous_response_id, a caller that retained the conversation can start a fresh root. Send the original instructions and model, omit previous_response_id, and provide the complete ordered input, including prior assistant outputs, tool calls, matching call IDs/results, and the current turn once. Set store=true to allow later continuation. Persist the new response ID only on successful completion. This is a new generation, not a transparent restoration of the old ID. Do not retry automatically on an ambiguous timeout or partial stream; do not re-execute tools to reconstruct their outputs. A caller without the transcript must stay on the authorized legacy path or start over.

## Tokmo Conversations 候选

调用协议、启用条件和恢复方式见 [Tokmo Conversations 联调](tokmo-conversations.md)。这组路径使用同一个历史权威进程；原有 Responses 的 previous_response_id 流程仍按上述约定工作。
