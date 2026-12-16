# Session sampling canary

The optional backend binding field below selects 1% of eligible short text
sessions that carry a valid session header. Remove the field to restore the
original policy. Each canonical binding is independently configured. Aliases
use that binding. Deploy and verify both temperature settings on **all** K31
prefill and decode workers before enabling the K31 binding. Disable the
gateway canary and drain outstanding requests before reverting the workers.

```json
{
  "sampling_canary": {
    "endpoints": ["chat/completions", "messages", "responses"],
    "stage": "short_text",
    "cohort": {"mode": "sessions", "percent": 1}
  }
}
```

Session selection uses a separate keyed hash of tenant, namespace and the
configured logical session header (default X-Session-ID). Registered source-compatible
relays use a separate keyed hash domain scoped to the deployment, namespace
and logical session because their request tenants rotate on every request.
This assignment cannot grant any authorization or cache/history access.
Missing and ambiguous sessions keep their existing policy. A fixed percentage keeps
membership stable across retries and replicas sharing the binding key.
The per-turn sampling controls and risk checks still apply. The isolated
cohort mode is for a dedicated test listener only. It selects all requests
in the configured stage, including those without a session ID.

Short text accepts at most 8192 request bytes, a string input or one plain
user message, and no explicit complex controls, tools or history references.
The extended_text stage also admits long text and higher effort. The all
stage includes tools, media and multi-turn input. Enable later stages only
after quality checks. Token counting is never selected.

For selected requests the gateway sets the upstream temperature to 0.1
only for omitted temperature or an explicit 0.1 (float32 tolerance 1e-8).
Explicit null, other temperatures and top_p zero keep the original profile.
Validation, reasoning, top_p and cache keys are unchanged. The label
sampling:low-0.1 records the override. For DS Responses, explicit controls
remain client echo values. On omitted temperature, only the exact widened
float32 representation of 0.1 is shortened in the backend metadata. K31
continues to use native metadata, including the zero top_p greedy path.

Validate JSON and every SSE response object against the historical control
cases and check the actual forwarded settings independently. Stop promotion
on any new rejection, metadata mismatch or change to explicit 1.0.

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
