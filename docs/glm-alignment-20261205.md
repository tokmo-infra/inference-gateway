# GLM 5.3 模型处理链路

GLM-5.3 与 GLM-5.3-Flash 选择各自的模型 binding、namespace 和 backend URL。`official-first-v1` 在新 Shim 中独立校验：原生 effort 为 low/high/max、缺省 max。为兼容旧客户端，Chat 的 `reasoning_effort`、Responses 的 `reasoning.effort` 和 Messages 的 `output_config.effort` 可传 `none`，Shim 会将它转成 `low`，仍然保留思考。显式关闭思考或通过模板参数关闭会在调度前拒绝。`thinking.clear_thinking` 映射到原生模板字段；显式采样参数保留，不套用 Kimi 固定采样值。Responses 与 Chat 的 developer 消息交给后端前映射为 system。

依据：[GLM-5.3](https://docs.z.ai/guides/llm/glm-5.3.md)、[GLM-5.3-Flash](https://docs.z.ai/guides/vlm/glm-5.3-flash.md)、[思考模式](https://docs.z.ai/guides/capabilities/thinking-mode)。官方说明两者默认 max，且始终开启思考；GLM-5.3 为纯文本，Flash 支持视觉输入。

本页记录 2026-12-05 的后端媒体配置。当前 Flash 的 Worker 路径及格式见[统一媒体额度](unified-ingress.md#统一媒体额度rust--隔离-worker)。当时的配置使用 `target=legacy`、`media_owner=backend`，legacy 指新 Shim 直连的旧版后端协议。后端自行处理图片 URL/内联媒体；新 Shim 不获取 URL，也不生成尚无接收端的 GLM 参考视频 artifact。纯文本 GLM-5.3 对视觉输入报错，不静默删除图片。

2026-12-05 迁移前实测，Flash 后端支持 Chat/Responses/Messages；GLM-5.3 后端支持 Chat/Responses，Messages 路径在旧、新 Shim 下均为 404。本地 Messages 支持范围以已接入的后端为准。Binding 的 endpoints 应如实声明实际验证的接口。Responses 使用已核实的无状态历史策略；DS 的共享有状态历史不会应用到 GLM 或 K31。

12 月 5 日核验的 GLM-5.3 Responses schema 不能表示 `max`。该 binding 设置 `responses_effort_in_template=true`：Shim 先按官方校验并将真实档位写入 `chat_template_kwargs.reasoning_effort`，再移除后端不支持的 `reasoning.effort` 字段，不将 max 降为 high。Flash 后端不启用此开关。12 月 7 日只读核对的实际运行栈为 GLM-5.3 的 SGLang、Flash 的 vLLM PD；现行的盐策略与用量核对见[前缀缓存说明](glm-cache-handoff.md)。
