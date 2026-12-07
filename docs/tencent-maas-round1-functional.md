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
- 远程 image URL：按用户要求 hold；Base64 图片支持保持现状。
- 第 12 类 prompt 模板：没有模板库，hold。
- 第 8 类短前缀缓存：用户要求保留 2048-token 粒度以避免查询开销影响
  TTFT。12 条原例各重复 4 次，读写计数均为 0；Chat 输入 1622–1623 tokens、
  Responses 1622–1624、普通 Messages 1638、TTL Messages 1795，均小于
  当前匹配单位。加长前缀对照实际冷写/热读 6144，统计链路正常。
  128-token 仅做过 CPU 元数据检查，未采用、未提交引擎或线上配置改动。

## 第 4 类：Messages JSON Schema

当前引擎已将 output_config.format 转为实际约束。shim 保留完整 schema，
允许 Messages 的显式 thinking.enabled（budget_tokens >= 1024），并结合
第 5 类 disabled 修复覆盖报告中的两种模式。Chat 的 thinking 扩展不变。

85 项 Rust、56 项 Python/HTTP 检查通过。报告 10/10 组输入经候选原生
render → 现有 D 引擎 → derender，通过 JSON Schema 校验，包括嵌套对象、
必填字段、数组、类型、enum 和 additionalProperties。流式变体只复用生成
参数进行非流式模型校验；实际网关 SSE 由 HTTP 回归覆盖，未发布生产。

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

## 第 9 类：Responses top_p=0

shim 和 Python 参考策略保留 Responses 的数值 0；配套 vLLM 使用实际贪心
采样，并在公开响应保留 top_p=0。布尔 false 不作为数值 0，其他显式值
沿用既有固定采样兼容策略。不能只发布 shim，此前端参数会被旧引擎拒绝。

86 项 Rust、65 项 Python/HTTP 和 14 个子检查通过；冻结策略语料包含
20,501 条。引擎 4 项 CPU/原生检查通过，新用例在旧镜像上按预期被拒绝。
原报告 2 组输入通过候选 Responses render → 现有 D → derender，确认实际
下发 temperature=0 的贪心采样并完成生成。SSE 变体按非流式生成验证，
公开 JSON/SSE metadata 和入站参数由真实网关 HTTP 回归覆盖。

## 第 7 类：Messages defer_loading

配套引擎在 K31 Messages/count_tokens 中排除尚未加载的工具；tool_result
中的 tool_reference 或 system tool_addition 按历史顺序激活工具，之后的
tool_removal 可撤回。未知引用拒绝，其他模型不改变。转换后重建 K31 的
模板工具列表，避免序列化时丢失普通工具；使用字段别名保留 JSON Schema。

5 项引擎 CPU/原生控制检查、42 项既有转换回归通过。4 个原生 HTTP render
场景检查实际 token IDs：隐藏、引用展开、移除、重新添加的定义可见性正确。
原报告请求经候选 renderer → 现有 D → derender 正常结束，提示中仅有
ping，未调用 get_weather。旧镜像上的回归测试确认曾暴露隐藏工具。
此项为引擎修复，shim 继续传递原始工具定义和 defer_loading 标记。

## 第 1 类：长输出 600 秒超时复测

找到迁移后的 K31 Router 后，隔离候选 shim 重放原始请求：stream=true、
max_completion_tokens=16384，要求连续输出云计算架构设计说明。
HTTP 200；响应头 1.490 秒、首 token 2.435 秒、首正文 19.164 秒；
198.818 秒完整结束，finish_reason=stop，收到 [DONE]。正文 17,051 字符，
completion_tokens=11,095（其中 reasoning_tokens=1,209）。

本次未复现原 600 秒超时，没有针对未知原因加入超时或重试改动。
此结果表示原例复测通过，不能证明原始网络或 harness 根因已修复。

## 报告中未归类的 9 条失败

报告没有这 9 条的请求/响应原文。service_tier=auto 的 JSON/SSE 补充模型
检查均有正文，但不能代替缺失原例的精确重放。2 条 logprobs 检查另发现
正文概率混入推理和控制标记，已在配套引擎中修正：按实际采样 token
选择正文概率，保留每个位置的原始概率与 top candidates，不重新分词。
控制 token 可以作为正文位置的真实备选项出现，不应将其从候选分布删除。

7 项 CPU/原生控制测试通过；5 份真实 K31 生成覆盖思考开关、中文、罕见
Unicode 和工具调用，分别经过真实 Responses HTTP 路由的 JSON 与三种
SSE 分块（整段、1 token、5 tokens），20 项通过。修复前的 serving 对同一
份生成可复现混入，修复后正文和概率逐项一致，SSE 与最终正文概率一致。
外部引擎传输由验证适配器连接现有 D；这不是腾讯公网完整链路复测。

其余 5 条在原厂侧已因前序 encrypted_content 缺失、Conversation 未创建或
工具调用 HTTP 400 导致 CHAIN_ERROR，没有可比响应。记录为需要平台补齐
原始链路后复测，不据此伪造资源、加密内容或供应商成功结果。

## 本轮交付与最终检查

第 2、3、4、5、6、7、9、10、13 类已完成代码修复及相应隔离验证；第 1 类
原例复测未复现超时；第 8、11、12 类按用户要求 hold。未归类 logprobs
补充修复的 vLLM 提交为 `d54ddc0a2d`。

首次汇总时 shim 代码 `734dc17` 的 Rust 86 项通过，Python 全套 388 项通过、
199 个子检查通过、741 项因外部测试依赖等条件跳过。历史存储跨节点与
重启、HTTP/TLS 大图片、鉴权及 SSE 排空 smoke 均通过。GitHub CI 在该
提交的 Python 3.10 和 3.12 两组检查均成功。后续合入主线后的验证见下段。

shim 分支同步 GitHub/Gitea；配套引擎源码推送 GitHub vLLM 分支，精确补丁链
同步到 Gitea inference-engine 分支。未合并 main，也未部署生产。视频扩容
由其他任务独立维护，本分支未将其混入腾讯修复提交。后端补丁链需配套发布
后再进行腾讯平台全量复测；报告缺失的原例和原厂链路失败仍保留复测标记。

P59 + D89 独立测试环境准备时，本分支合入 `main eb4a368`，保留主线
100 MiB 视频、实测缓存用量和历史存储更新。此合并用于测试环境，不改变
生产 K31 的入口或路由；新的部署与回归记录保存在 model-runtime-config。
合并提交 `1bf2bd0` 的 Rust 92 项、Python/HTTP 449 项和 199 个子检查通过，
另有 741 项因依赖条件跳过；GitHub Python 3.10/3.12 两组 CI 成功。

2026-12-08，`1bf2bd0` Shim 与 `d54ddc0a2d` 引擎补丁已在独立 P59/D89
部署。15 项入口检查通过；55 条报告原请求加 2 条 logprobs 补充检查通过，
其中 usage 类抽样 4/214 条。allowed_tools 校验脚本的嵌套字段读取已修正，
对保存的原始响应重新校验通过；并行工具原例各实际产生 2–3 个调用。
原始长输出超时用例返回 200，用时 140.619 秒，此次仍未复现原始超时。
2048-token 匹配粒度保持不变，679-token 短控制不命中，7239-token 长控制
首次写入 6144、重复命中 6144。测试入口为 `192.168.17.89:19880`，模型别名
`kimi-k3.1-pro-tencent`。New API 尚待运维接入，腾讯公网完整链路尚未专测；
web_search、远程 image URL 和缺少模板库的 prompt 保持 hold。
