# K31 and DeepSeek Flash sampling

Production policy as of 2026-12-17 applies to the canonical bindings and
their aliases on Chat Completions, Responses and Messages. Omit
`sampling_canary` on all three bindings. The previous low-temperature
experiment has ended.

- Kimi K3.1 Pro uses `official-first-v1` with no `default_temperature`.
  The engine defaults to 1.0. The existing adapter normalizes explicit
  temperatures to 1.0 and preserves the Responses zero top_p exception.
- DeepSeek V4.1 Flash 1017 and 1214 use `performance-default-v1` with
  `"default_temperature": 1.0` on each binding. Omitting both settings
  would reactivate the legacy 0.1 preset on requests with no controls.
  Thinking uses temperature 1.0, including for max effort. Non-thinking
  honors valid explicit temperatures. Validate JSON and SSE metadata
  separately from the upstream body. Responses echoes explicit controls.
- Token counting and other model bindings retain their existing policies.

Verify with the Tencent Responses regression cases and synthetic loopback
captures. Keep the release manifest in sync with the updated rules file.
A session-independent `all` cohort remains available for opt-in experiments.
It overrides omitted or explicit 0.1 after model normalization, and is
mutually exclusive with `default_temperature`. Do not enable it in the
production bindings above.

## 按模型热更新缺省温度

在当前 `SHIM_RULES_PATH` 的 `backend_bindings["glm-5.3-flash"]` 内设置
`"default_temperature": 0.1`。按模型独立配置，数值范围 0–2，与同一绑定的
`sampling_canary` 互斥。省略该配置即恢复原行为。使用同目录临时文件原子替换，
保留原属主和权限；规则约每两秒重载，校验失败沿用上一份有效快照。发布目录若有
启动校验清单，应同步更新对应摘要，以便重启后继续生效。

对 Chat、Responses、Messages 生效，不依赖会话头，不修改 count_tokens。
只在请求缺少 temperature 时补值；显式 0、其他数值或 null 均交给原有模型规则处理。
模型自身的强制采样约束仍优先。别名和转发使用上游模型绑定。应用时的诊断标签为
`sampling:default-temperature`。
