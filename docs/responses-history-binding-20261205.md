# 2026-12-05 Responses 持久化历史与后端 binding 接入

合入 upstream main `1b65aab75ecf0184fbef0ea01852a3afe7a04c3d`，保留 develop 分支既有协议、K31 媒体稳定性和模型分流修复。上游重写过主分支历史，冲突按原内容基线 `8ff6dc07dec903c72e71deca0da83c4f75bf5273` 三方合并，没有以旧版覆盖新模块。

新 Router/Dynamo binding 使用与旧转发路径相同的 HistoryCluster/HistoryTurn/HistoryEvents 实现；固定租户与 binding 作用域隔离，跨节点读写使用已有签名 peer API。模型准入、原生 usage 与工具恢复完成后才提交历史，JSON 或 SSE 成功终态只能在提交成功后返回。历史访问纳入显式请求总超时；客户端历史身份头不转发、不覆盖可信固定租户。

## 验证

- Python 3.14 完整回归：449 passed、2 skipped、169 subtests passed。Dynamo 使用 a9c2e227 的真实 HTTP frontend，Router 使用 b14e8e9 的实际二进制；引擎/P/D 是合成 fixture，无 GPU 推理结论。两项跳过是 Linux 专项。
- Python 3.10 历史专项：12 passed。
- 新增跨节点读取/写入、owner 数据库重开、JSON/SSE ID 一致、工具调用续轮、store=false 不保存、租户/策略隔离、owner 不回退、落盘失败不返回 completed、历史查找总超时回归。
- 全量回归的第一次执行因本机 PATH 未包含隔离 Rust 工具链而失败；修正测试环境后完整重跑通过。

## 部署边界

本轮更新实验候选包，不改线上 A1/A2 的 Shim。持久化历史没有副本，原 shard 不可用时明确失败；不存在自动故障接管或旧 Router ID 迁移。Kimi 默认 stateless 未改变。真实模型、缓存和吞吐仍须在 55/91 候选验收，不能把以上 CPU 结果当作压测通过。
