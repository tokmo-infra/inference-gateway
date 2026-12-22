# Responses 会话存储

本页介绍 `responses_history=shim` 的持久会话。先检查模型绑定：`stateless` 使用无状态请求，`backend` 由后端管理历史，`shim` 才由网关管理历史。Shim 保存成功生成的对话，并在下一轮发往后端前展开历史。后端收到 store:false，不会再保存一份。模型本身仍需支持 Responses 和相关工具或媒体类型；本功能不增加 GET、DELETE 或后台生成接口。

| 请求或场景 | 行为 |
|---|---|
| 不传 store，或传 true | 默认存储。JSON 返回前、SSE 发 response.completed 前完成写盘。 |
| store:false | 不保存当前轮；可读取指定的旧响应来续轮。无续轮 ID 的请求可直接无状态执行。 |
| previous_response_id | 按原顺序回放输入、助手输出和工具结果；可从同一旧响应开分支。旧 instructions 不继承。 |
| 未知、已淘汰或不属于当前租户/模型的 Shim ID | 返回 404 response_not_found，且不尝试转发到后端历史。 |
| 历史 ID 的归属 | Shim 托管的绑定按节点和作用域验证 ID；后端原生历史按其绑定处理。无法续写时可去掉旧 ID，在 input 中重发完整上下文。 |
| 所属节点下线、写入失败或回收后仍无空间 | 返回 503 或 507；流已开始时发 error 事件，不发送成功终态，不自动换节点重写。 |

统一入口使用 `SHIM_HISTORY_PLACEMENT=strict-local`，新建和续写都走本机。主备切换前先交接最新数据。同机蓝绿更新让两个网关连接同一历史服务，见[滚动升级](history/rolling-upgrade.md)。

## 普通响应链：容量与淘汰

`previous_response_id` 对应的普通会话按容量保留。创建、成功续写和授权读取都会更新整条链的最近使用时间，包括携带父 ID 的 `store:false` 读取。无效 ID、错误模型或越权读取不会刷新记录。无父 ID 的 `store:false` 请求不创建会话。

- 独立历史服务每个实例默认共 36 GiB，普通 Responses 占 32 GiB（数据页 31 GiB，事务日志等 1 GiB），加密推理 ID 索引占 4 GiB（标准页布局下含 256 MiB 日志等开销）。两库各自写入、各自回收，按需占用磁盘。显式 `SHIM_HISTORY_AUTHORITY_CAPACITY_BYTES` 设置的是总额，索引最多用总额的八分之一且不超过 4 GiB。首次接入时优先给已有历史留出写入空间，必要时缩小或停用索引。内嵌历史模式沿用原有整库额度。
- 两库平时每秒检查一次页计数。任一库的有效数据页使用率达到 80% 时，该库按最近使用顺序分批回收，目标腾出数据页总额度的约 20%（默认普通历史约 6.2 GiB，索引约 0.75 GiB）。SQLite 优先复用空闲页，文件大小可能保持不变。普通历史突发写满仍可能返回 507。
- 索引只记录密文摘要与原始 ID 的映射及配额。验签成功才刷新使用顺序，同一网关对同一映射的高频刷新在 5 分钟内合并。清理按行号索引每批最多删 128 条，本轮开始后写入或刷新的记录留到下一轮。索引写锁繁忙时稍后再试，批次之间释放锁，读取使用独立连接。
- 后台按最近使用时间索引从冷到热选取会话，跳过本轮开始后读写的根。历史读写与清理按排队顺序执行，每次最多排一个清理批次。普通历史和托管 Conversations 轮流回收。每批最多 32 条记录，达到约 512 KiB 或 0.5 ms 后停止追加，占用低于 90%、达到 90%、达到 95% 时，分别在释放锁后等待 100、25、10 ms 再处理下一批。单条记录、同一批最后一次删除和磁盘提交可能超过软预算。分批删除的会话从第一批提交起整根不可见，重启后继续收尾。
- 数据库保留原表结构，`sessions.expires` 索引里的新值为最近使用时间（Unix 微秒），旧程序按秒读取时视为有效。首次打开时按旧 24 小时策略换算仍有效记录的顺序，已经失效的旧记录不恢复。回退旧程序后，其后续写入仍按旧版策略处理。
- 独立历史服务持有数据库。升级时先排空并核对写入端，再按[滚动升级](history/rolling-upgrade.md)交接。仅更新网关不会改变独立写入端的策略。[托管 Conversations](tokmo-conversations.md)、[加密推理](responses-encrypted-reasoning.md)与媒体缓存各有独立的保留规则。

## 旧版双机分片模式

配置 peer 的独立绑定入口默认均匀分配新会话，也可设置 `SHIM_HISTORY_PLACEMENT=local` 优先选择接入节点，适用于节点间链路较慢的部署。此设置不改变旧 ID 的 owner。目标接近容量上限或暂不可访问时，优先在能写入的另一台创建。后续轮次和分支固定在原节点。另一台可经加密链路访问该分片；不复制、不写第二份。数据库只存当轮新增输入和输出。各分片独立核算容量，按上述 LRU 规则管理普通响应链。

两种模式共用会话预算。`SHIM_HISTORY_SESSION_MIB` 默认和最高均为 128 MiB；`SHIM_HISTORY_SESSION_TURNS` 控制展开历史链的轮数，默认 8192，最高 65536。网关和独立历史服务使用相同配置。模型上下文另按 token 计算。

## 双机分片模式的配置步骤

1. 每台为 /var/lib/shim-history 准备持久化存储，目录权限 0700、所有者 shim:shim。按每库预算预留空间，建议使用独立挂载或项目配额。
2. 两台都安装同一版本。给节点配置不同的 SHIM_HISTORY_NODE，并互填 SHIM_HISTORY_PEER_NODE 和 SHIM_HISTORY_PEER_URL。互访地址使用校验证书的 HTTPS，或通过经批准的加密隧道绑定环回地址。两台保持时间同步。只允许可信节点访问 /_shim/internal/response-history/v1；公网入口应屏蔽该路径。内部通信的 HMAC 密钥通过 SHIM_HISTORY_CLUSTER_KEY_FILE 提供，且两台相同。
3. 使用默认的 signed 身份模式。认证入口先验证客户身份，删除客户自填的 X-Shim-History-Tenant 和 X-Shim-History-Proof，然后注入稳定的租户标识和独立密钥签名。Proof 为十六进制 HMAC-SHA256，消息为 ASCII 前缀 shim-history-tenant/v1、一个零字节和租户标识的字节串。Shim 用 SHIM_HISTORY_IDENTITY_KEY_FILE 读同一身份签名密钥；它与节点通信密钥分开保管，仅供网关使用，禁止传给后端。只有入口确实保留每租户独立且已鉴权的 Bearer 才能使用 tenant-bearer 模式；多租户共用的上游令牌不适用。
4. 先在隔离候选上启用 SHIM_HISTORY_ENABLE=1；两台可互相读写后，再由生产发布配置逐步放量。验收分别从两台发初始请求和续轮，检查流式、工具回填、跨租户 404、容量淘汰和只有一个节点存在记录。单节点故障时它拥有的历史暂不可用；未配置复制，磁盘损坏可能丢失该分片。升级和回滚保留两个节点标识与私有卷，旧版不识别新 ID。

SHIM_HISTORY_MODELS 默认是 *；灰度可临时设成逗号分隔的模型名单，只限制新建会话，已生成的 Shim ID 仍可续用。若旧配置显式写了 glm-5.3-flash，清掉该项或改为 * 即可覆盖全部模型。

## 新 Router / Dynamo binding

`backend_bindings` 的 `responses_history=shim`、`history_store=shared` 已接入以上存储。沿用 `SHIM_HISTORY_*` 配置，只有双机分片模式需要 peer 端点；`SHIM_HISTORY_MODELS` 同样生效。仅配置 `SHIM_HISTORY_ENABLE` 不会改变 Kimi binding 默认的 stateless owner。

独立绑定模式使用入口已隔离的 `SHIM_BINDING_TENANT`。统一入口根据调用方策略确定身份。历史作用域还包含 namespace、profile、version 和 binding ID。历史身份头在去往后端时剥离。变更绑定版本或命名空间会创建新作用域。旧历史需显式迁移，迁移后由接管数据的历史服务校验访问权限。

### Kimi 的历史作用域

K31 可显式配置 `responses_history=shim`、`history_store=shared` 和
`history_require_identity=true`，使用与其他模型相同的持久化历史策略。
ID 续轮由本服务在官方无状态 Responses 接口之上提供。
省略 `store` 或传 `true` 会保存；`store=false` 可以读取父轮但不保存当前轮。
无父轮的 `store=false` 保持无状态，Chat / Messages 不使用 Responses 历史。

`history_require_identity` 要求 signed 身份模式，在独立签名入口下验证可信代理签发的
`X-Shim-History-Tenant` / `X-Shim-History-Proof`，再与绑定作用域组合。
统一 Rust 认证入口已将认证调用方纳入绑定作用域，直接使用该作用域。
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
