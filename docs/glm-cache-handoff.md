# GLM 前缀复用与用量核对

同一模型的请求要复用已驻留的前缀，输入前缀和缓存分区都要一致。GLM Flash 绑定中的 `target=legacy` 是后端协议名称。前缀共享、调用权限和 Responses 历史各自校验。

| 调用策略 | 发送给 GLM 的 cache_salt |
| --- | --- |
| 默认已认证调用 | 由调用方和模型命名空间派生；客户提供的非空字符串盐形成子分区 |
| 默认匿名 `plain_source_compat` | 每个请求单独派生 |
| 显式启用 `legacy_binding_cache` 的兼容策略 | 省略时保持缺省，提供字符串时保留原值；保留 `prompt_cache_key` |

共享策略由调用方表控制，进程还需配置 `SHIM_LEGACY_CACHE_BINDING_TENANT` 与 `SHIM_LEGACY_CACHE_BINDING_KEY_FILE`。滚动切换时核对该策略及绑定命名空间。开启共享前缀的匿名来源仍会清除后端路由提示。匿名无状态来源的历史引用在访问模型前返回 404。

## 上游计数与账本

| 协议 | 读取位置 |
| --- | --- |
| Chat | `usage.prompt_tokens_details.cached_tokens`，流式检查尾部用量和 `[DONE]` |
| Responses | `usage.input_tokens_details.cached_tokens`，流式检查 `response.completed` 中的用量 |
| Flash Messages | `usage.cache_read_input_tokens`，合并开始和增量事件；总输入包含未缓存、读缓存与创建缓存的 token |

账本 `cached_measured` 分别记录正数、显式 0 或缺失时的 null。兼容列 `cached` 在缺失时也写 0。整体用量缺失时看 `usage_src=missing`。只有上游提供的计数能区分实测与未知。

## 回环验证

[测试](../tests/test_glm_cache_wire.py)在相同前缀上检查首次与重复请求、显式盐与缺省盐、TLS 调用方隔离、JSON/SSE 和账本。回环后端用 0 和 9 表示两次请求的合成读数。可选的 `GLM_CACHE_KEY_FIXTURE` 指向[键函数加载器](../tests/glm_origin_keys.py)校验的源码目录。历史迁移数据可在 Git 提交 `67304bf` 的同名文档中查阅。

~~~sh
cargo build --locked --offline --bin tokmo-gateway
RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway" python3 -m pytest -q tests/test_glm_cache_wire.py tests/test_tls_legacy_binding_cache.py
~~~
