# 远程图片 URL

图片遇到临时故障最多尝试三次，每次建立 HTTPS 连接的预算依次为 2、3、4 秒。重试优先轮换本次请求中已校验的公网地址。排队、解析、重定向、下载和重试共用每张图片的总时限。视频仍为单次连接、3 秒连接预算。

Chat Completions 使用 `image_url.url`，Responses 使用 `input_image.image_url`，Anthropic Messages 使用 `image.source` 的 `type: "url"` 和 `url`。这些是 API 输入格式。URL 与内联图片共用 Shim worker 现有的图片输入能力判断；不另设 URL 模型名单。

网关默认关闭远程图片。启用已隔离的 16 或 64 槽媒体 worker 后，在网关设置 `SHIM_MEDIA_ENABLE=1` 和 `SHIM_MEDIA_REMOTE_IMAGES=1`，若绑定配置了 `media_inputs`，还要为对应接口设置 `image_url: true`。Worker 需显式传入 `--allow-remote-images`；仓库的独立身份 unit 已传入该参数。网关在下载前通过 Unix socket 检查 `/image/health` 的 `X-Media-Remote-Images: 1`；未声明能力的旧 worker 会被拒绝。共享 UID 的旧 64 槽 Worker 不得开启此能力；独立低权限 UID 的 64 槽 Worker 可用同一套队列、内存预算和缓存处理 URL 与内嵌图片。后端自管媒体的旧绑定不走此功能，纯文本模型和 Messages 的 token 计数接口也不会下载远程图片。

Shim 仅直连 HTTPS 443，验证证书和主机名，不使用系统代理，也不转发请求凭据。每一跳都重新检查 URL 和解析地址，再固定到校验通过的公网地址；禁止内网、保留地址和降级到 HTTP。最多跟随两次跳转。未配置 `media_limits` 时，每图最多 16 MiB，每请求最多八张远程图片。启用[统一媒体额度](unified-ingress.md)后，远程和内联图片共用图片数量和总字节预算，单图按 `image_mib` 限制。可通过 SHIM_MEDIA_REMOTE_DENY_CIDRS（逗号分隔的 CIDR）拒绝本组织的公网地址；每跳钉扎前检查全部解析地址。启用前配置出口网络策略，拒绝访问本节点、内网服务和组织内部使用的公网地址；仅凭 IP 分类无法知道自己的路由拓扑。

远程图片须通过响应类型及文件签名检查。媒体 worker 在有超时的子进程里解码，清除原始元数据，将像素重新编码成 PNG 或 JPEG；不转发原文件。损坏或伪装的图片会被拒绝。像素、动图和输出大小按模型策略检查，具体值见 `crates/gateway/src/bin/codec/image.rs` 中的 `cap` 和对应编解码器。仅在媒体 worker 以独立低权限帐号运行、无法联网且系统文件映射只读的环境启用。保持解码依赖更新；隔离用于限制解码器漏洞的影响范围。

部署候选 unit 前，将 deploy/sysusers.d/shim-media.conf 放入 sysusers.d 并运行 systemd-sysusers 创建专用 socket 组。网关只加入该附加组；worker 使用独立动态用户、私有网络、仅 AF_UNIX 和只读系统目录。媒体程序须对该用户可读可执行，spool 使用 service 管理的私有 CacheDirectory。自定义网关 unit 也需加入 shim-media-sock，网关凭据仅授权给网关服务用户，禁止授权给该组。

Responses 保存的是原请求历史；展开原始 URL 时可能重新下载。需要固定内容时传内联图片。

协议和网络参考：[OpenAI Images and vision](https://developers.openai.com/api/docs/guides/images-vision)、[Anthropic Vision](https://platform.claude.com/docs/en/build-with-claude/vision)、[RFC 9110](https://www.rfc-editor.org/rfc/rfc9110.html)、[IANA IPv4](https://www.iana.org/assignments/iana-ipv4-special-registry/iana-ipv4-special-registry.xhtml) 和 [IANA IPv6](https://www.iana.org/assignments/iana-ipv6-special-registry/iana-ipv6-special-registry.xhtml)。

## 2026-12-08 原候选验收（未部署）

以下结果仅针对合并前的候选版本 `4acdee9`，合并后需重新验证。

88 CPU 全量 tokmo-gateway：Shim 61 为 65 项、Shim 62 为 86 项，均无失败。62 隔离候选与 88 构建的二进制 SHA-256 一致：afb51e84c42fd49f4ae64b6f0c2c3d8fcb5f49b3a758c8530da94d46d42a2e28。两机间走内网 SSH。

62 用报告原图回放 038–045：Messages、Chat、Responses 共八条，含 JSON 与 SSE，全部 200。真实隔离 worker 重编码；回环测试后端解码图片并核对尺寸及 EXIF/ICC。未配置逐绑定 URL 开关；默认关闭、显式关闭及开启时的纯文本测试绑定均在派发前拒绝；HTTP、回环和非 443 端口均被拒绝。Responses 回放明确使用 store:false。GPU 生成和生产调用方需另行验收。61 未验证公网原图。

62 真实 codec 单测覆盖四种静态格式的像素与元数据清理，以及动画、类型不符、截断和非图片的拒绝。Astra high 静态复审确认 URL 路径、worker 身份隔离、混合媒体预留、工具发现和越界数值回显的阻塞均已修复。部署时仍应限制本组织公网地址的出口访问。

缓存依据下载内容、调用作用域和清洗策略；重复 URL 仍须重新下载。内嵌 PNG/JPEG 标签互换时纠正解码提示并完整执行既有 Worker 校验。远程图片按 HTTP 类型和文件签名校验，application/octet-stream 通过文件签名识别。支持的格式、抽帧和模型配置见[图片输出策略](media-worker-release-smoke.md#图片输出策略)。

原生后端若只需由 Shim 处理远程图片，可为该 legacy 绑定设置 media_owner 为 remote-images-worker。默认由后端处理内嵌媒体和视频，远程图片走隔离 Worker。GLM Flash 启用统一媒体额度后，内嵌静态图片也由 Worker 处理。
