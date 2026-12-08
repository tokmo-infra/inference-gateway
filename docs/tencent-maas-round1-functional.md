# 腾讯 MaaS 第一轮逐项对齐

来源是 2026-12-07 的 Kimi 功能报告，原件 SHA-256：
`2bfff54fe095f0aa21192b75decbdffb8dcbd0ec64c709901a95e76e73f9507a`。
沿用从 `main b230493` 建立的分支，逐项验证、提交，并同步 GitHub/Gitea。
功能报告是失败样例集合；局部回归不能替代腾讯完整复测。

## 第 13 类：Responses usage 空数组

已完成，见 [设计与验证](tencent-maas-round1-usage.md)，提交 `4aafcce`。

## 第 2 类：Chat allowed_tools

请求声明 `tool_choice.type=allowed_tools` 时，校验 `mode=auto|required`、
非空允许列表及每个函数名称在原始工具列表中的唯一声明。向后端只传递
允许的原始工具定义，保留其 description 和 schema，并将 tool_choice
转换为对应 mode。未知、重复或非 function 选择器返回 400，不扩大工具
可见范围。Python Kimi 参考策略和 Rust 默认入口实现同样的转换。

验证入口：Rust `kimi_allowed_tools`；Python `test_kimi_allowed_tools.py`。
覆盖两个模式、JSON/SSE 的真实 Rust HTTP、工具调用返回及不合法选择器。
使用合成后端检查实际出站请求，未调用模型或发布生产。

第 2 类验证：80 项 Rust 测试、48 项 Python/HTTP 检查通过；提交 `3e2600e`。

## 第 6 类：Messages 内容块生命周期

默认 Rust 入口按后端 content_block_start 的顺序输出内容块。第一块仍
实时转发，后续重叠块的 start/delta/stop 暂存到前一块结束；不拼接或重写
工具参数，不伪造 stop。保留各事件的 SSE id/retry，缓冲纳入 stream 内存
统计并受既有 max_bytes 约束，每条消息最多追踪 4096 个块。错误事件
立即结束缓冲；未闭合块不能得到成功的 message_stop。

回归覆盖两/三个并行工具、顺序/逆序结束、UTF-8/CRLF 分片、工具参数
完整性、SSE 元数据、缺失 stop 和缓冲上限。入口为 Rust `messages_blocks`
及真实 HTTP `test_messages_blocks_wire.py`。

第 6 类验证：83 项 Rust 测试、30 项 Python/HTTP 检查通过；同时修正
已释放事件仍占用 held_bytes 计数的问题。尚未替代平台模型复测。

## 第 3 类：partial 预填续写

当前模型后端已支持原生 partial。shim 将最后一条 assistant 的纯文本
parts 无分隔拼接，并显式传递 continue_final_message=true、
add_generation_prompt=false、echo=false。带工具历史时保留定义，使用
tool_choice=none 继续当前文本；要求新工具调用与文本续写冲突时拒绝。
不删除生成结果的前缀，不更改前面的 assistant 历史。非末尾、非 assistant、
非文本或非布尔 partial 返回 400。Rust 和 Python 参考策略保持一致。

回归入口：Rust `kimi_partial`、Python/HTTP `test_kimi_partial.py`。

验证：85 项 Rust、60 项 Python/HTTP 通过；隔离候选 shim 接当前 K31
Router，原报告 14/14 请求全部通过。逐条校验仅续写、JSON 前缀与续写
组合后的完整对象；包括工具历史、parts、连续 assistant、中文及 SSE。
未发布到生产入口。

## 第 10 类：Responses reasoning.summary

K31 请求 auto/concise/detailed 时，将后端已公开返回的 reasoning_text
投影到 summary_text；JSON output、SSE part/delta/done、output_item.done
和最终 response 使用相同文本。未请求 summary、其他模型或已有摘要
均保持原行为。不额外生成或压缩摘要，三种模式不承诺不同输出长度。

每个输入事件仍对应一个输出事件，保留 sequence_number、SSE id/retry；
历史存储保存投影后的结果，续传使用同一 reasoning item。未完成响应
仍为 incomplete，后端错误不改为成功。

86 项 Rust、29 项 HTTP 回归通过，包含 UTF-8 分片、三种模式、历史续传、
未请求摘要和其他模型的隔离。真实模型原例验证见本地 issue10/live.jsonl。
候选 shim 接当前 Router 的 6/6 条原始请求通过，包括三种模式的 JSON 和
完整 SSE；增量拼接与最终摘要逐字相等。未发布生产入口。
