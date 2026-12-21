# DS 修复的通用协议边界（Rust Shim）

通用兼容默认作用于相应的 Dynamo 协议绑定，不需要模型名单。在规则文件（SHIM_RULES_PATH）某个 backend_bindings.<模型名> 对象内加上 **"protocol_compat": false**，可让该绑定绕过下表中通用的 Chat 兼容、Responses 回显和客户端函数上限兼容；删掉该字段或改回 true 即恢复。用同目录临时文件写完后原子替换规则文件：正常约 2 秒自动加载，错误配置保留上次有效版本。正在执行的请求保留其开始时的规则。这个开关不变更鉴权、媒体安全、租户/历史隔离、模型采样策略或下游能力。

| 样本 | 行为和启用条件 |
| --- | --- |
| 017–020 | Dynamo Chat 按请求是否使用旧函数格式决定双向转换，JSON 和 SSE 都恢复调用方格式。后续模型策略仍可拒绝指定函数；Router 和原生入口继续按自己的协议处理。诊断标签改为 `chat-legacy-functions`。 |
| 021–030 | Dynamo Chat 统一校验 `prompt_cache_retention` 和 `verbosity`。合法值（包括 null）在普通绑定原样传递。原有已核对的 DS 绑定仍移除这些字段；不是缓存 TTL 或生成详细程度的实现。 |
| 046–072 | `responses_echo_controls` 按绑定控制公开 JSON 和 SSE response 对象对显式 temperature、top_p、受理的 reasoning.effort 的投影。缺省或 null 不补值。在 Dynamo Responses 上默认启用；可用该字段或 protocol_compat 显式关闭。其他后端保持原行为，必须显式启用回显。回显记录调用方选择的选项，实际采样值需在引擎侧核对；OpenAI 的字段定义也不能作为强制回显改写值的依据。 |
| 073–076 | `responses_encrypted_reasoning` 允许有证据的其他绑定启用 Shim 密文；要求能返回 reasoning_text、消费恢复后的 inline history，且历史由 Shim 管理或无状态。默认保留原 DS 绑定，可显式关闭。签发和恢复使用[加密推理规则](responses-encrypted-reasoning.md#request-contract)：请求使用内联历史，缺省 `store` 补 `false`，显式 `true` 返回 400。密文按解析后的模型和 item ID 校验，严格模式额外绑定调用方与绑定作用域。只有已验证的 DS 渲染器收到原来的保留思考控制。其他绑定的原生密文不因这个能力的存在而自动与 Shim 密文互通。 |
| 077–079 | `responses_rejects_max_tool_calls` 在 Dynamo Responses 上默认启用；需要原样传递时将该字段设为 false。只有非空且全为顶层客户端 function 的列表才移除上限；有搜索输出、未展开引用、混合或托管工具等保留给后端。保持已有正 u32 校验，不把上限解释为客户端函数调用上限。 |
| 120–125（非媒体） | `responses_search_history` 仅用于已验证能校验搜索历史、配对客户端搜索结果并处理发现函数的 Dynamo Responses 绑定，要求启用工具兼容。可传历史 web/tool search 项；这不声明或执行托管工具。computer 历史仍使用原有边界。普通绑定缺省不开启；原 DS 绑定保留兼容。 |

官方依据：[OpenAI Chat 请求类型](https://github.com/openai/openai-python/blob/main/src/openai/types/chat/completion_create_params.py)、[Responses 请求类型](https://github.com/openai/openai-python/blob/main/src/openai/types/responses/response_create_params.py)、[Response 对象](https://github.com/openai/openai-python/blob/main/src/openai/types/responses/response.py)、[推理指南](https://developers.openai.com/api/docs/guides/reasoning/)、[工具搜索](https://developers.openai.com/api/docs/guides/tools-tool-search/)、[DeepSeek Chat](https://api-docs.deepseek.com/api/create-chat-completion)。这些来源定义请求和响应格式，具体行为由绑定的渲染器或执行器决定。

031 的 prefix 为 DeepSeek beta 协议。真实采样和思考档位、模型特有的缓存计量、能否按指定函数生成、密钥和历史授权均保留；62 既有 WG 历史通道仍限已审核的凭证、绑定与隔离分区。080–119 需要托管工具执行器；token 分数由引擎提供，Shim 只转发实测值。模板和媒体的启用条件见各自文档。

用 cargo test -p tokmo-gateway --test dynamo_protocol_scope --test ds41_options --test tls_messages 验证。TLS 用例在同一进程上原子替换规则并验证重新启用，同时核对模型 ACL 不变。

DeepSeek 的 performance-default-v1 绑定可设置 `default_thinking_off: true`。只在调用方未指定思考时，Chat/Responses 向模板传递两个 false 开关，Responses 另传 reasoning.effort=none，Messages 传 thinking.type=disabled。显式档位、模板控制和已有推理预算优先；思考模式与采样参数分别控制。省略或关闭该开关恢复原行为。此规则不更改缓存命名空间。

第 11 轮补充：启用协议兼容的 Dynamo 绑定将 Chat 的 safety_identifier 映射为旧接口的 user（两个标识不同则拒绝），空 prompt_cache_options 使用现有自动前缀缓存。两者均不作为租户、路由或缓存分区。带 TTL/模式的缓存要求以及输入/输出审核策略不能由这个适配器执行。Messages 和 CountTokens 以相同方式接收空 container 与内联 text/plain 文档；source.type=text 的 data 是字面文本，不猜测 base64。文档仍位于原 user 消息的位置。结构化引用、执行容器和技能不在此适配范围。Responses 把弃用的 reasoning.generate_summary 转为 summary；拒绝同时指定互相矛盾的值。

DeepSeek performance-default-v1 的 default_thinking_off 仅决定**省略**思考控制时的行为。显式 Responses reasoning 对象（包括空对象）不被默认关闭覆盖，显式禁用和 effort=none 仍优先。要让省略参数的验收请求也按官方默认思考，使用单独的模型绑定并设 default_thinking_off=false，避免改变其他使用方。三种详略选项都返回原始 reasoning_text。
