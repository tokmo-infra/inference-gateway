# 私网 Chat 的 store 处理

Rust 入口先解析模型别名，再按绑定的 `model_contract` 或[内置模型契约](../configs/compat-models.json)校验目标、profile 和版本。对 `plain_source_compat` 匿名请求，只有 `chat_store_noop` 匹配时，才把 `store:true` 和 `store:null` 改成 `false` 发往上游。省略时仍省略，`false` 原样保留。

| 内置模型 | target | profile | store_version |
| --- | --- | --- | --- |
| deepseek-v4.1-flash-1017 | dynamo-contract | performance-default-v1 | 20261205-t01 |
| deepseek-v4.1-flash-1214 | dynamo-contract | performance-default-v1 | 20261214-t01 |
| kimi-k3.1-pro | router-contract | official-first-v1 | 621b730-72c0214 |
| glm-5.3-flash | legacy | official-first-v1 | 72c0214 |

其余无状态绑定（例如 glm-5.3、独立 kimi-k3）只接受省略或 `false`。类型错误和 `background:true` 返回 400，非空历史引用返回 404，均在上游调用前结束。已认证的 TLS Chat 仍按其绑定处理。Responses 续写、前缀缓存、用量账本与失败留档分别按各自策略执行。

## 离线回归

按[后端对接](backend-contract.md)准备固定版本的 Dynamo、Router 和合成引擎。下列测试覆盖 1017 及两个别名、K3.1、两条 GLM 和独立 K3；验证七种字段输入、JSON/SSE、共享前缀开关、TLS 对照、实际转发次数及 SQLite 会话数。原生回环接收器只核对转发内容。

~~~sh
cargo build --locked --offline --bin tokmo-gateway
RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway" python3 -m pytest -q tests/test_chat_store_parity.py
cargo test --locked --offline --workspace chat_store_exception
~~~
