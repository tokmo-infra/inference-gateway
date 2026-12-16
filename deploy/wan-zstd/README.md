# New API 到 Shim 的请求压缩

此目录用于回源链路。部署状态由实际运行的版本和云端开关决定。默认构建不启用解压。接收端先就绪，发送端再逐个渠道启用。关闭时顺序相反。

## 接收端

在 88 的 Rust 1.95 Linux x86_64 构建容器内使用 `cargo build --locked --offline --release --features wan-zstd --bin tokmo-gateway`。按日常流程传入完整的 `SHIM_GIT_COMMIT`。静态链接构建镜像的 libzstd.a，默认搜索 /usr/lib/x86_64-linux-gnu，也可以显式给 SHIM_ZSTD_LIB_DIR。发布前确认构建镜像和归档已通过内部版本审查。按 Shim 蓝绿手册，先备机再主机，核实所有接流进程、开机选版，以及可能接管或保有旧连接的进程。旧版尚有云端可复用连接时不能开启压缩。

只对经原有 plain_source_compat 认证且实际对端为 10.98.0.2 或 10.98.0.3 的内部请求，以及通过 hk_https_backhaul 认证的香港 HTTPS 回源启用。来源由连接识别，沿用调用方、路径与模型权限。压缩体和解压后正文都遵守原路由的请求体上限，取调用方、媒体规则和维护入口适用限额中的最小值。压缩不再另设 8 MiB 上限。TLS 按展开体积检查预算。接收端在进入 CPU 池前为压缩体和展开正文一起预留内存，沿用上传阶段的等待预算。拒绝多帧、尾随字节、未知解压长度、解压比超过 64 和摘要不一致的输入。上游请求仍走原有 JSON 解析、缓存、路由、鉴权与计量逻辑。

## 发送端

广州生产发送器在 tokmo-mass 的 relay/channel。先确认主备和所有可复用连接都支持大请求，再开启 SHIM_ZSTD_LARGE_ENABLED。回退时先关闭该开关并排空大帧。

[Go 组件](newapi/wanbody.go) 是可独立测试的参考实现，需由维护 New API 的团队接入实际 HTTP 请求构造处。示例模块的 Go 版本为 1.25。先核对线上 Go 版本和依赖，再按项目既有方式引入。每个进程初始化一次 `pool, err := wanbody.New()`，处理错误并保持关闭。两套编码器均单线程，繁忙时原样发送。

以下片段用于最终上游 JSON 已序列化、渠道已选定且尚未生成最终签名的请求。headers 是服务端生成的上游头。请在入口丢弃客户端同名的内部摘要字段。启用条件只读服务端可信渠道、模型和灰度开关。只给原有回源路径应用此逻辑，不改变重试、超时、连接池或客户端参数。

```go
reader, h, packed := pool.Prepare(enabled, upstreamURL, http.MethodPost, headers, raw)
req, err := http.NewRequestWithContext(ctx, http.MethodPost, upstreamURL.String(), reader)
if err != nil {
    return nil, err
}
req.Header = h
// 此处保留原有鉴权和会话头。只记 packed、len(raw)、req.ContentLength 与耗时。
// bytes.Reader 已使 net/http 按实际发送长度生成 Content-Length。
_ = packed
```

- 仅向 http://10.98.0.1:8080 的 Chat、Responses、Messages、Count Tokens 或 beta Chat 地址发送。此目录的旧版参考发送器只对 32 KiB 至 8 MiB 的 application/json POST 尝试，和模型名称无关。压缩节省不足 10%、压缩比超过 64、原有编码或签名等情况保留原文。流式上传、已有签名和二进制媒体继续走原有路径。
- 请求正文为一个含原始长度的标准 Zstd 帧。保留 Content-Type，设置 Content-Encoding 为 zstd。X-Tokmo-Body-Sha256 为最终原始 JSON 字节的 SHA-256 小写十六进制摘要，用于一致性校验。保留 Authorization 和 X-Session-ID。不得继承原始 Content-Length、重复编码或使用分块传输发送压缩体。不改 Accept-Encoding 与 SSE，不设置自动失败重放。
- 请求已发出后遇到错误时禁止额外重发一份原始请求，以免重复执行或计费。关闭发送端开关只影响后续请求。排空已发送的压缩请求后才可回退接收端。
- Shim 管理指标 `shim_wan_zstd_{decoded_total,invalid_total,wire_bytes_total,decoded_bytes_total,decode_microseconds_total}` 为进程累计量。按同一进程、同一窗口计算增量。解压计时含 CPU 调度，read_body 在解压前结束。invalid 计协议或数据错误，资源超限还需看 413、429、503。未带压缩的请求不在压缩字节统计里。

## 联调自检

测试仅生成合成数据，在环回地址启动临时模拟后端。可在各端共享同一临时目录，或分开运行并仅传送三个模型的合成样本。不要保存用户请求。

```sh
export WAN_FIXTURE_DIR="$(mktemp -d)"
(cd deploy/wan-zstd/newapi && go mod verify && go vet ./... && go test -count=1 -race ./...)
cargo test --locked --offline --features wan-zstd --test wan_zstd
cargo test --locked --offline --features wan-zstd --workspace
cargo test --locked --offline --workspace
```

测试中的 WAN_FIXTURE_DIR 必须是合成数据专用目录。不设置时只运行 Rust 参考帧测试。跨语言路径覆盖 1214、1017 和 K3.1 的 Chat。Responses、Messages、有图像或工具结果的多轮请求仍要在目标渠道做端到端验收。每个阶段同时核对原文可用性、流式终态、usage、缓存与会话绑定、CPU、队列和错误。所有模型共享能力，按渠道渐进启用。
