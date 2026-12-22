# GLM-5.3-Flash 处理链路

使用专属 binding、namespace 和后端地址。配置的 endpoints 控制 Chat、Responses 和 Messages 的开放范围。绑定里的 `target=legacy` 表示后端使用原生 HTTP 接口，入口和媒体处理都由 Rust 执行。

`official-first-v1` 识别 low、high、max，缺省 max。公开字段 none 映射到 low，其他不支持的档位回退 max。转换后的档位写入协议字段和模板。显式采样参数继续传给后端。

图片格式、动图取帧与缓存复用见[媒体发布验证](media-worker-release-smoke.md)。缓存分区及流式用量见[前缀缓存说明](glm-cache-handoff.md)。
