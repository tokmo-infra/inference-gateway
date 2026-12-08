# 腾讯 MaaS 第一轮：Responses usage 分轮字段

本项对应 2026-12-07 功能报告第 13 类问题，原报告锚点
`issue-13-agent-1`，报告 SHA-256 为
`2bfff54fe095f0aa21192b75decbdffb8dcbd0ec64c709901a95e76e73f9507a`。
报告关联 214 条失败记录；本次只处理这些记录中的 usage 类型问题。

## 现象与设计

后端在 `usage.input_tokens_details` 中返回 `input_tokens_per_turn`、
`cached_tokens_per_turn`，在 `usage.output_tokens_details` 中返回
`output_tokens_per_turn`、`tool_output_tokens_per_turn`。报告中的值均为
空数组，原厂对照没有这四个字段，平台因此判定 token 叶子类型不合法。

Rust 网关在 Responses 输出边界仅在这四个字段的值为空数组时省略该字段，
不把缺失的分轮统计替换为零，也不把数组相加后伪装成协议计数。GLM 等
后端已有的非空分轮数组以及其他原有值保持不变。输入、输出、总量、
缓存读写、reasoning 和工具 token 的实际计数保持原值，现有计数校验仍生效。

处理只访问响应顶层 `usage` 的两个明细对象，不递归处理正文、工具参数、
schema 或 metadata。JSON 响应在历史投影前处理；SSE 在 Router/Dynamo
分流及完成事件捕获前处理，覆盖 created、in_progress、completed、
incomplete 和 failed 中携带的 response。缺失或 null usage 保持原状。

适用范围是 `scripts/start-shim` 默认使用的 Rust 网关。Python 参考和显式
旧入口回退代码未在本次改动中调整。Chat、Messages 和缓存实现不属于本项。

## 验证入口

```sh
cargo test --workspace --locked
cargo build --locked --bins
RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway" \
  python -m pytest -q tests
```

Rust 回归覆盖字段投影、逐字节与多行 SSE、三种终止状态、可选 usage 和
原有计数校验。真实 HTTP 回归覆盖 Router/Dynamo、JSON/SSE、completed/
incomplete，以及空数组、非空数组、null、标量和缺失字段；使用合成本地
后端，并验证存储后的会话续接保留原始输出。

2026-12-07 在 Linux、Rust 1.95.0 下验证：

- 基线为 GitHub `main` 的 `b230493`；新增 JSON/SSE 回归在基线上失败，
  候选通过。完整 Rust 测试 78 项通过，包含非空分轮统计的保留检查。
- Python 全量收集执行：328 项通过，199 个子检查通过，741 项依赖额外
  后端环境的可选测试跳过；GLM 缓存用量、Chat 和其他模型回归通过。
- Python 3.12 的真实 Rust HTTP 回归 8 项通过，每项含 5 种字段形态及
  各自的历史续接，共 80 次请求。
- 从报告提取的 214 份 usage 经实际 Rust HTTP 入口回放，基线 214 项
  字段判定失败，候选 214 项通过；115 份走 JSON，99 份走 SSE。
  其中 43 份来自正文已省略的报告，只提取完整 usage 片段；回放使用
  合成请求和输出，不调用模型，不补写报告缺失内容。
- 格式检查针对本次修改的 Rust 文件，`git diff --check` 通过。
- 仓库 CI 使用的 Kimi 历史及统一入口冒烟夹具通过，覆盖 HTTP/TLS、
  跨节点历史、重启、身份隔离、计量、媒体 Worker 及 SSE 排空。

本地字段级回归不等于腾讯平台的 214 条完整业务用例通过。报告只有失败
样例且部分正文被省略；正式复测还需验证其他义务及真实模型行为。
