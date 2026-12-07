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

## 第 5 类：关闭思考

Chat/Responses 的显式 none 保留到引擎；Messages 接受 thinking.disabled，
其效果优先于 effort。引擎校验同时允许 none，并将 Messages disabled 转为
none；原生 tokenizer 在生成提示末尾打开 response 通道，不是删除已经
生成的思考内容。此项依赖配套 vLLM 改动，单独发布 shim 仍会被旧后端拒绝。

验证：85 项 Rust、58 项 Python/HTTP、生产镜像中的 3 项 CPU/原生 tokenizer
检查通过。报告 9 组输入经隔离候选 renderer → 当前 D 引擎 → 候选 derender
均无思考输出；SSE 变体使用相同生成参数的非流式模式，因此不是公网 SSE
完整复测。PD Router 的独立 generate 路径缺少 P 缓存统计元数据，故本次
模型验证直接请求 D；生产 Chat/Messages/Responses 路由未改。

## 暂缓项（用户 2026-12-07 明确要求）

- 第 11 类 web_search：暂无实际搜索服务，hold。
- 第 12 类 prompt 模板：没有模板库，hold。

## 第 4 类：Messages JSON Schema

当前引擎已将 output_config.format 转为实际约束。shim 保留完整 schema，
允许 Messages 的显式 thinking.enabled（budget_tokens >= 1024），并结合
第 5 类 disabled 修复覆盖报告中的两种模式。Chat 的 thinking 扩展不变。

85 项 Rust、56 项 Python/HTTP 检查通过。报告 10/10 组输入经候选原生
render → 现有 D 引擎 → derender，通过 JSON Schema 校验，包括嵌套对象、
必填字段、数组、类型、enum 和 additionalProperties。流式变体只复用生成
参数进行非流式模型校验；实际网关 SSE 由 HTTP 回归覆盖，未发布生产。
