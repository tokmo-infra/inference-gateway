# 旧入口按模型交给新 Shim

迁移时，旧 HTTP/TLS 入口仍负责已有的网络边界、调用方认证、模型权限和用量账本。`delegated_models` 中的模型跳过旧参数默认值、thinking 和工具协议适配，由新 Rust Shim 完整处理。未列出的模型继续原有代码路径。TLS 的流式用量收集规则保留。

`patch.py http|tls 源文件 候选文件` 只生成候选源码；锚点不匹配或已经安装时拒绝覆盖。`delegation.py` 与候选源码放在同一目录。候选文件请用其他名称，`http.py` 会遮蔽 Python 标准库。历史 HTTP 入口从源码同目录读取 `shim_rules.json`；TLS 入口使用 `SHIM_RULES`。

运行环境设置 `SHIM_DELEGATION_IDENTITY_KEY_FILE`，内容与目标 Rust Shim 的 `SHIM_HISTORY_IDENTITY_KEY_FILE` 一致，文件仅服务用户可读。TLS 使用已经认证的调用方签发历史租户证明；私网 HTTP 使用凭据摘要，匿名请求退回直连来源地址，不信任客户端的转发来源和内部路由头。私网模式沿用原网络信任边界，终端用户认证仍由原有系统负责。更换该密钥需要重启入口并同步新 Shim。

同时更新三个配置项：公开别名、所选模型的 `model_routes`、`delegated_models`。将模型路由指向新 Shim 入口，由它对接 Dynamo 或引擎。原始默认值缺省状态与显式参数必须保留；直接转发原始请求，跳过旧适配逻辑。公开 `X-Session-ID` 保留，客户端伪造的内部会话/租户头和调用方密钥不会传至后端。

先在隔离端口验证真实模型的 JSON/SSE、别名、历史续写、错误后恢复和原模型策略一致性，再逐台排空并更新入口；最后原子热更新模型路由。现役 TLS 的路径白名单保持原样，本补丁不会扩展其公开 API。原始文件和配置应保留备份；回退时只恢复本次变更的模型配置，保留其他模型的后续变更。

历史兼容性检查见 tests/test_glm_cache_legacy.py。仅在提供独立的历史快照及旧二进制时运行。
