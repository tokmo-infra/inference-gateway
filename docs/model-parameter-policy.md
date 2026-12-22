# 按模型热更新参数

在 `SHIM_RULES_PATH` 指向的规则文件里，给相应的 `backend_bindings.<模型名>` 增加 `parameter_policy`。每个绑定独立生效；别名和 `model_forwarding` 使用解析后的上游模型绑定。不同版本若需要不同策略，请分别建绑定。多个别名指向同一个绑定时共享策略。

首次需要运行包含这项功能的网关版本。随后把完整规则文件写到同目录临时文件，保留属主和权限，原子替换。现有监视器每 2 秒检查文件元数据，发现变更才在后台解析。验证成功后新请求使用新快照，在途请求与 SSE 保持原策略。非法规则保留上一份有效快照。删除单项或整个 `parameter_policy` 即回到该绑定的原有行为。

**例：**某个模型的温度由客户优先决定，缺省时补 0.2。该模型的 top_k 固定为 40。下面的片段放进已有绑定，保留其他绑定字段。新增模型也使用同一套规则。

```json
{
  "parameter_policy": {
    "sampling": {
      "temperature": {"default": 0.2},
      "top_k": {"force": 40}
    }
  }
}
```

每个字段选一种策略。两列结果指 Shim 发给后端的请求，模型适配器的固定值也会被所选规则覆盖。

| temperature 的策略 | 客户省略 | 客户传了 0.6 |
| --- | --- | --- |
| `{"default": 0.2}` | 0.2 | 0.6 |
| `{"force": 0.2}` | 0.2 | 0.2 |
| `"preserve"` | 沿用模型行为 | 0.6 |
| `{"replace": 0.2}` | 沿用模型行为 | 0.2 |

显式 0 和 `null` 都算已提供。`default` 和 `preserve` 保留显式 `null`，其他显式值按字段校验。`force` 会替换传给采样适配器的值，包括类型错误的值。采样字段省略时，先由模型选择原来的思考和默认档位，再补配置值。Responses 开启 `responses_echo_controls` 时仍可回显客户原值，核对实际改写请看出站请求。

| 可配置字段 | 规则值范围 |
| --- | --- |
| temperature | 0 至 2 |
| top_p、min_p | 0 至 1。DeepSeek performance-default-v1 绑定启用 Chat 时 top_p 需大于 0 |
| top_k | 整数 −1 至 2147483647。后端决定是否接受 −1 和 0 |
| frequency_penalty、presence_penalty | −2 至 2 |
| repetition_penalty | 大于 0 |
| seed | 64 位有符号整数 |

Chat 和 Responses 可配置表中全部字段。Messages 仅应用 temperature、top_p 和 top_k。DeepSeek Messages 默认忽略 top_k，显式策略可以把该字段写回出站请求。实际采样以对应后端支持为准。Count Tokens 跳过所有采样策略。

**例：**只让 Kimi 某个版本保留显式温度和 top_p，其他行为沿用原配置。

```json
{"parameter_policy":{"sampling":{"temperature":"preserve","top_p":"preserve"}}}
```

| 字段 | 取值与语义 |
| --- | --- |
| `sampling` | 各采样字段独立选择上表中的策略。 |
| `none_effort` | 公开 effort 字段显式为 none 时，可映射到 low、high、max，或 reject 返回带字段的 400。默认 model，按原模型逻辑，例如 GLM 5.3 Flash官方适配将 none 映射到 low。 |
| `unsupported_effort` | low、high、max、reject 或 model；只处理显式不支持的档位。默认 model：现有 DeepSeek、Kimi 3.1、官方 GLM 适配沿用 max 回退，普通模型沿用透传。缺省档位、父字段的类型和控制冲突仍由模型适配器处理。 |
| `supported_efforts` | 普通模型自定义可用档位，最多 32 个。设置非法档位回退或拒绝时需声明；回退目标必须在列表内。已有专用适配器使用各协议各自的档位表。 |
| `background` | model、synchronous、reject。满足下述内联条件时对 true 生效，同步兼容会同时设置 store:false。 |
| `prompt` | model、ignore、reject。仅对空模板注册表下、结构合法且只有 id 和可选 version 的内联引用生效。忽略引用时同时设 store:false。 |

后两个选项只适用于 Responses 有非空内联 input，store 省略或 false，且没有历史引用、会话、加密推理输入或输出的情形。默认 model 沿用原来的 deepseek_stateless_compat。已注册模板继续按原权限解析。

思考字段分别是 Chat 的 reasoning_effort、Responses 的 reasoning.effort 和 Messages 的 output_config.effort。模板内部的非法档位按原适配器支持的模板字段处理。Count Tokens 跳过档位和采样改写。同一个绑定的 temperature 与 default_temperature、sampling_canary 互斥。后端仍按自己的能力校验和执行。

管理端 `GET /shim_health` 的 `model_policies` 展示已加载策略、模型档案和相关旧开关。先确认选中绑定和原有策略，再用固定请求比较出站字段。测试参考 `tests/test_rust_runtime.py::test_binding_parameter_reload_is_atomic_and_model_local` 和 `crates/gateway/tests/shim_regressions.rs`。
