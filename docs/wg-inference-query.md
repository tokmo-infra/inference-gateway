# WG 私网：推理 query 与旧目标核对（2026-12-07）

对已有 plain_source_compat 来源，四条推理 POST 的普通 query 原样交给配置选定的 origin：Chat、Responses、Messages、Messages count_tokens。不要求字段预登记；未知字段、重复项、原顺序、空值、无等号的字段和百分号编码都可以保留。解码只用于检查控制字段，不用于重建 URL。此选择与是否启用旧前缀缓存无关，不改变源地址注册表、模型别名、绑定或网络选择器。未改任何在线服务。

**旧 Python 的目的地不是客户端传来的 URL。** 留存的 61/62 现场摘要显示：私网监听使用 catch-all；四个委派模型先到各自本机的 18080，独立 K3 走独立配置，未匹配走固定 default_route。旧转发器把选定的上游与 request.path_qs 拼接，并禁止跟随重定向。GET /v1/models 在旧 catch-all 中没有 POST 模型号，因而走固定默认目标；新入口仍从本机已授权的绑定生成模型表。

| 旧 WG 客户经 Python 可选择的路由 | 审核结论 |
|---|---|
| DeepSeek V4.1 Flash-1017（含两条旧 DS 别名）、Kimi K3.1 Pro、GLM-5.3-Flash、GLM-5.3 | 四条真实委派链；不是四个客户可直接选择的主机/端口。旧内部 binding：四模型均有 Chat/Responses，除 GLM-5.3 外还有 Messages，只有 K3.1 有 count_tokens。WG 候选四个已审目标分别为 .55:34980、.89:19762、.85:18300、.59:30000（均在 192.168.17 网段）；交付记录特别区分 K3.1 当时旧 18080 所指 .89:19774 与候选 .89:19762。本改动不为追求旧 query 而改模型目标。 |
| 独立 kimi-k3 | 旧 Python 有单独模型路由（留存规则 .55:31600；62 现场摘要确认独立 31600）。这不等于 kimi-k3.1-pro，也不在四模型 WG 候选授权中；新入口继续拒绝。 |
| 未命中旧 model_routes、缺模型或无模型的旧请求 | 旧规则默认地址是 **192.168.17.59:30000**。旧 handler 可以向这个固定服务投递；不能由此推断后端接受任意模型或路径，更不能把任意 URL、管理 API 或内网地址视为客户权限。新入口没有这个兜底。 |

“可路由”不同于“观测到实际客户成功调用”。62 的已有来源级汇总（2026-12-06 00:00–13:49 本地日志时间）中，.3 有 47,972 条 Chat、34 条 Responses，.4 有 4 条 Chat；该汇总不含 query、模型、每模型成功数，不能证明 .3/.4 使用了独立 K3、默认回退或任何管理路径。另一个 A2 窗口记录过非 canary 的 DS/K3.1 HTTP 200，但不能据此给 .3/.4 做模型归属。未读客户日志或正文。

**不照搬的行为。** 先检查已有方法、路径、调用方、模型和绑定端点，再检查 query；在历史、媒体或上游 dispatch 之前结束拒绝。名称与已保护的状态/会话、凭据/受信身份、模型/目的地或缓存作用域冲突时不把它当普通透传参数。历史引用返回 404；其余冲突返回 400，不回显值。单独的 store=false、background=false 不请求持久化，可以通过；同一个 query 中其他项仍逐项检查。校验也覆盖编码的键名、重复、分号分隔及结构化的保留键；病态多层编码的键名超过三层检查仍有歧义时返回 400。值中的普通编码 URL/分隔符不是指定转发目标的指令。

这些边界来自现有 plain_compat 的历史/会话策略、backends::bind_scoped 的认证头重建和 Rules 的模型/路由绑定；不是声称实际四个 origin 都识别上述 query 键。Rust 从配置取得主机及端口，只拼接获准的固定请求路径与 query，客户端禁止跟随重定向。TLS 和非来源兼容的已认证 plain 仍只送路径；无 caller 的内部绑定模式保持原状。健康、模型目录和管理监听不使用这段推理转发逻辑。原有私有失败留档启用时仍可包含入站 request_uri；本补丁没有把 query 加入普通诊断、账本或错误文案。

**回环证据。** 保留的旧 Python HTTP 源加实际委派 hook → 历史本机 Rust core → 记录原始 request-target 的接收器；另设两个独立回环接收器代表旧默认与独立 K3。全部凭据和请求合成，未接生产或真实模型。旧 Python 在四条路径上都保留重复项，但 aiohttp/yarl 会规范化部分编码：输入 flag=a%2Fb&flag=c 时 origin 见 flag=a/b&flag=c；新 WG 转发保留原来的 %2F。新测试还覆盖未知字段、长于 512 字节的值、普通 URL 值、缓存开关两态、多余控制项零 dispatch、模型/绑定不开放时零 dispatch，以及旧默认/K3 不能在新入口启用。旧源与 core 的固定方式及平台限制见 [GLM 旧边缘记录](glm-cache-handoff.md)：这不是生产 ELF、生产回放或后端业务语义验收。

复验（在本仓库工作树执行）：

~~~sh
cargo build --locked --offline --bin tokmo-gateway
export RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway" PYTHONPATH="$PWD/src"
export SHIM_GLM_EDGE_SNAPSHOT=/private/tmp/wg-shim-release.neaTkf/k3ref
export OLD_RUST_SHIM_BINARY=/private/tmp/plain-wire.lo1p4A/old-gateway
python -m pytest -q tests/test_wg_inference_query.py
~~~

专项 6 项通过；加既有 GLM 旧边缘、缓存与私网兼容回归共 23 项通过。历史工件缺失时旧 Python 对照明确 skip。现场依据均为已有副本：plain-chat-review-hfMJBwTr/{plain-62.txt,rules-62.txt,README.md}、wg-observed-shapes-zNz06Rh0/shim-62.json、wg-prod-7a76ac6-a2-2ASmIpXF/{DELIVERY.md,rules.json,callers.json}（均在 /Volumes/u/private-evidence）。旧固定默认/独立 K3 地址另对照 /Volumes/u/workspace/AI-Infra-Workspace/项目/shim/shim/shim_rules.json。New API 6e40d9a 的 Claude adaptor 可生成 beta=true，OpenAI adaptor 在普通模式传 RequestURLPath；均不构成只允许 beta 的理由。
