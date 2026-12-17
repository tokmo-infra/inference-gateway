# K31 and DeepSeek Flash sampling

For production, configure the canonical bindings of Kimi K3.1 Pro and
DeepSeek V4.1 Flash 1017 and 1214 as follows. Aliases use the same binding.

```json
{
  "sampling_canary": {
    "endpoints": ["chat/completions", "messages", "responses"],
    "stage": "all",
    "cohort": {"mode": "all"}
  }
}
```

The stage includes all request shapes, including long context, tools, media,
history and high or max effort. The cohort includes all callers, even
without a session header. Neither setting affects authentication, history,
cache partitioning or validation. Deploy the gateway version supporting this
cohort before using it. Verify that all K31 prefill and decode workers accept
both temperatures. Restore the prior policy and drain requests before
rolling back those workers.

For selected requests the gateway sets the upstream temperature to 0.1
only for omitted temperature or an explicit 0.1 (float32 tolerance 1e-8).
Explicit null, other temperatures and top_p zero keep the original profile.
Validation, reasoning, top_p and cache keys are unchanged. The label
sampling:low-0.1 records the override. For DS Responses, explicit controls
remain client echo values. On omitted temperature, only the exact widened
float32 representation of 0.1 is shortened in the backend metadata. K31
continues to use native metadata, including the zero top_p greedy path.

Verify forwarded requests separately from Responses metadata. Cover JSON
and SSE and confirm that zero top_p and unsupported inputs keep their
protocol-specific behavior.

The legacy sessions cohort requires a stable session ID. The isolated
cohort is reserved for a dedicated test listener. Production uses all.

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
