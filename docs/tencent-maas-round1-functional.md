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
