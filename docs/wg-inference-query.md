# WG 私网推理的 URL 查询参数

启用 `plain_source_compat` 时，Chat、Responses、Messages、Messages count_tokens 四条 POST 路径保留普通查询参数的原始顺序、重复项、空值、无等号的键及百分号编码。例如 `?flag=a%2Fb&flag=c` 到达上游仍为原串。此行为与前缀缓存开关独立。已认证的普通 HTTP 和 TLS 调用只转发路径。

入口按调用方、模型和绑定端点授权，从配置选取上游。查询参数不能更改模型、目标、身份或历史权限。历史引用冲突返回 404，其他保留字段冲突返回 400，均在发送上游前结束。`store=false`、`background=false` 可以通过，其余字段逐个校验。校验会检查重复、分号分隔、结构化和多层编码的键名；参数值中的编码 URL 仍为普通数据。

[回环测试](../tests/test_wg_inference_query.py)核对上游实际收到的请求路径、模型和认证头，以及拒绝请求时上游调用次数为零。

~~~sh
cargo build --locked --offline --bin tokmo-gateway
RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway" python3 -m pytest -q tests/test_wg_inference_query.py
~~~
