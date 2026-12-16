# Tokmo Conversations 联调

专用 TLS 入口提供 POST /v1/conversations、GET /v1/conversations/{id} 和带非空 conversation 的 POST /v1/responses。省略 conversation 或传 null 仍使用原有 Responses 路径。会话续接接收内联文本；文件、媒体、工具、Items、Compact 与 WebSocket 不在本版本内。支持 Shim 持有历史且确实返回 Responses 用量的绑定；无需按模型名字授权协议行为。模型 ACL 仍由调用方配置决定。

两台 Tokmo 都指向同一专用 HTTPS 源和同一个会话权威。先升级历史权威，再启动引用同一 UDS 的候选 Shim，使用 SHIM_HISTORY_ENABLE=1、SHIM_HISTORY_PLACEMENT=strict-local 和 SHIM_HISTORY_AUTHORITY_SOCKET。回退时继续使用原数据库。开启入口前，使用独立调用方 Bearer、准确源 CIDR、三个精确的 paths（含字面量 /v1/conversations/{id}）以及绑定的模型清单。Tokmo 在边缘验证原始账号与会话归属；Shim 以认证渠道为存储主体，不从客户端自填的租户头推断身份，也不把渠道凭据或幂等键传给模型。先在专用候选配置登记该身份，由 prepare_ingress_candidate.py 校验并产出独立 callers.json。现网固定调用方集合发布器不接受这份候选身份；已有调用方不会自动获权。

创建参数最多 32 KiB；只支持空 JSON 对象或 metadata。创建可附带 64 位小写十六进制幂等键。同一渠道、同一键、同一语义 metadata 返回原 ID；不同 metadata 返回 409。续接必须携带这一形状的键，支持字符串 ID 和只含 id 的对象。续接请求受入口和调用方的请求体限制，另按 `SHIM_HISTORY_SESSION_MIB` 检查请求大小和累计历史（默认 128 MiB）。历史服务接收的单轮输出 JSON 上限为 16 MiB。给已有历史和本轮回复留出空间，超限的轮次会在提交前被拒绝。JSON 响应和 SSE 成功终态都必须包含真实 input_tokens 和 output_tokens；Shim 会在提交历史成功后才返回该轮成功结果。

会话从创建起有 24 小时空闲期限。获准读取、接纳一轮、成功提交各自更新期限；失败的模型轮次不会追加，但若已接纳会保留本次访问刷新和用掉的键。其他渠道、冲突、拒绝和过期读取不续期。键记录跟随会话生命周期清理。同一会话只允许一个在途轮次。不同键的并发冲突在 SSE 前返回 conversation_busy，重复键返回 idempotency_conflict，沿用原执行记录。专用 Shim 直连的 409 error.message 可区分已提交和已接纳但尚无提交记录；后者可能仍在执行，应保留原键并先确认结果。重发前先核对状态：若历史服务尚未收到该键，重发可能开始新一轮推理。若 Tokmo 不透传这条文字，使用请求与轮次关联给运维对账，不增加第四个公网路由。

验收先在隔离环境运行真实 TLS + UDS 双进程夹具：

    python3 tests/fixtures/history_authority_rollout.py --gateway-a target/debug/tokmo-gateway --authority target/debug/tokmo-history-authority --conversations

生产开通前，还需 Tokmo 两节点共用归属/幂等状态、稳定的渠道身份、获准测试账号及模型映射。通过实际 Tokmo HTTPS 重跑创建、读取、JSON 和 SSE 续接，核对断流、用量及账单；这一步需要真实 Tokmo 测试侧配合。回滚时先暂停新 Conversations 流量并排空，已发行会话保留原写入点。普通 Responses 继续使用原协议。
