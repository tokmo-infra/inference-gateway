# 旧 HTTP Chat 的 store 兼容范围

在匿名私网策略（plain_source_compat）下，只有下表已核验的 Chat 绑定接受显式 true 或 null，并在访问 worker 前改成 false。客户端省略字段时仍省略，false 原样通过。未知模型、目标、profile 或版本不继承例外。这个表按配置声明的绑定版本匹配；更换实际后端时必须同步更新版本并重新验证。

| Canonical model / target / profile / version | 旧路径证据 | 新匿名 Chat |
|---|---|---|
| deepseek-v4.1-flash-1017 / dynamo-contract / performance-default-v1 / 20261205-t01 | Python→旧 core→真实 Dynamo 合成引擎。省略与 null 解析为未设置，true/false 可传，非布尔非 null 为 400。Chat 没有 Responses 的历史写入路径。 | true/null → false；包含解析到此模型的两个 DeepSeek 别名。 |
| kimi-k3.1-pro / router-contract / official-first-v1 / 621b730-72c0214 | 真实 Router 把 Chat extras 转给合成 P/D。核对旧 vLLM Chat 的最终请求类和生成入口：接受 extra，store 不参与生成或历史保存。 | true/null → false。 |
| glm-5.3-flash / legacy / official-first-v1 / 72c0214 | Python→旧 core→回环端记录实际 wire；另审阅旧 vLLM Router 的 route_chat 及 P/D 清单匹配的 Chat handler。该 handler 接受未用的 extra，没有 Chat 存储分支。 | true/null → false。 |
| glm-5.3 / legacy；独立 kimi-k3 / legacy | 全量 GLM 走 SGLang，旧 K3 由 Python 直连单独目的，不经过委派 core。见证端确认字段原样转发并返回 200，最终存储行为待核实。 | 仍只接受省略或 false；true/null 为 400，零上游调用。 |

布尔兼容仅接受 true、false 和 null。字符串、数字和对象按类型错误处理。对新放行的请求，无论是否启用前缀缓存兼容，非空历史引用返回 404，background:true 返回 400，不派发。不改 Responses.store、TLS 已认证调用的字段或任何 writer；诊断、用量和前缀缓存独立于可检索的 Chat 历史。这里的 false 也不绕过运维侧独立留证策略。

## 离线依据与复验

- Dynamo 用 backend-contract 的 c3341d9f CPU HTTP fixture，验证 JSON 与 SSE。其 Chat schema 的 store 是可选布尔；request_trace/payload.rs 的 create_handle_with_config 由服务端 capture 和 payload-record 两个开关控制，并有 store=false 可记录、store=true 也可不记录的对照。Chat 的记录行为以这两个开关为准。
- K3.1 Router 固定 621b7304，P/D 用合成响应。另核对 Kimi vLLM 源码 dbbc9e310：OpenAIBaseModel 接受 extra，chat_completion/protocol.py 的 to_sampling_params 不使用 store，chat_completion/serving.py 不查此字段或创建可取回的 Chat。GLM Flash 审阅 vLLM 09852e67，同一提交的 integrations/glm53flash/1p1d/release/live-{p,d}-python.sha256 中，Chat 的 api_router.py、protocol.py、serving.py 和公共 serve/engine/protocol.py 均与源码摘要一致。未启动实际 GPU worker；回环测试覆盖转发，存储行为依据上述源码核对。旧快照与本机构建的来源边界见 [GLM 旧入口对照](glm-cache-handoff.md)。
- tests/test_chat_store_parity.py 覆盖五个 canonical、两个别名、七种输入、JSON/SSE、两种匿名策略，以及认证 TLS 对照。成功案例核对实际生成响应和单个 decode/引擎/原生见证请求；失败时检查没有执行；旧和新进程的独立临时 SQLite 都开启，最后 sessions 均为零。普通 cargo test 另覆盖未审版本、模型、profile、target 不继承例外。

在 [backend-contract](backend-contract.md) 所述固定 Dynamo/Router 离线环境里，额外设置历史 fixture 后运行：

~~~sh
cargo build --locked --offline --bin tokmo-gateway
export RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway" PYTHONPATH="$PWD/src"
export OLD_RUST_SHIM_BINARY=/path/to/sealed/local/old-gateway
export SHIM_GLM_EDGE_SNAPSHOT=/path/to/pinned/edge-snapshot
python -m pytest -q tests/test_chat_store_parity.py
cargo test --locked --offline --workspace
~~~
