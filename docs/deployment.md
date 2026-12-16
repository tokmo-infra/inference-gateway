# 两台 CPU 节点部署指南

两台现役节点均由 systemd 管理：内网 HTTP 服务为 llm-shim.service（shim:shim、/opt/shim、90 秒停机超时、65536 文件描述符），公网 TLS 为独立的 llm-shim-tls.service。这个发布包替换前者；TLS、账本和生产流量入口保持原部署。下方命令在隔离环境或获得发布批准后执行，提交本仓库不会触发部署。实际地址、权重、版本、监听范围和切流在 prod-config 管理。

| 用途 | systemd unit | 工作目录 | 规则和配置 |
|---|---|---|---|
| 内网 Shim | llm-shim.service | /opt/shim | /opt/shim/shim_rules.json、/etc/shim/shim.env |
| 并行验收 | llm-shim-canary.service | /opt/shim-canary | /opt/shim-canary/shim_rules.json、/etc/shim/shim-canary.env |
| 独立媒体 Worker（可选） | shim-media.service | /opt/shim-media | /etc/shim-media/shim-media.env；/run/shim-media/jobs.sock |
| 现役公网 TLS | llm-shim-tls.service | /opt/shim-tls | 沿用现有部署 |

默认转发入口是 `crates/gateway/src/main.rs` 编译得到的 `tokmo-gateway`；`src/shim` 保留 Python 参考和显式回退实现。媒体 Worker 继续安装 Python wheel。启动脚本在版本目录内，current 是可独立切换的软链。

## 安装与并行验证

1. 按 [构建指南](build.md) 编译目标 Linux 的 Rust 二进制并准备媒体 wheelhouse，核对源码与产物哈希。先装到独立候选目录；REV 换成发布提交：

       release=/opt/shim-canary/releases/REV
       python3 -m venv "$release/venv"
       "$release/venv/bin/python" -m pip install --no-index --find-links /path/to/wheelhouse 'tokmo-inference-gateway==0.1.0'
       install -Dm755 /path/to/verified/tokmo-gateway "$release/bin/tokmo-gateway"
       install -Dm755 scripts/start-shim "$release/scripts/start-shim"
       ln -s "$release" /opt/shim-canary/current

   媒体 Worker 如需启用，另在 /opt/shim-media/releases/REV 安装同一 wheel 的 [media] 扩展和 scripts/start-shim-media，并准备自己的 current。生产 Shim 另在 /opt/shim/releases/REV 安装，不覆盖现役 /opt/shim/shim.py、shim_rules.json 和 venv。服务用户不可写入版本目录；首次安装后更新 current 请用同文件系统的临时软链和原子 rename。

2. 参照 configs/shim.env.example 准备 /etc/shim/shim-canary.env，将 SHIM_RULES_PATH 指向 /opt/shim-canary/shim_rules.json，SHIM_HOST=127.0.0.1、SHIM_PORT=18080（以核对后的空闲端口为准）。为每个模型提供已验证的显式 `backend_bindings`，再审查模型映射、能力、Responses 工具和历史路由；只有旧全局规则的配置会被 Rust 拒绝启动。热更新规则用同目录临时文件原子替换，生产规则和凭据由发布系统下发。

3. 只安装 deploy/systemd/llm-shim-canary.service，执行 systemctl daemon-reload 后启动候选。不要并行安装同名生产 unit：

       curl --fail --silent http://127.0.0.1:18080/shim_health
       journalctl -u llm-shim-canary.service -n 50 --no-pager

   再检查 Chat / Responses / Messages JSON 与 SSE、错误字段、取消、usage、授权、历史续写和同一会话的路由。健康接口含路由摘要，需由内网访问控制保护。保留现役 llm-shim.service 的服务名后，原日志采集无需换 unit，仍要验收日志和指标。

## 逐台灰度与回滚

- 两台都先安装同一固定提交，老进程保持可用。先让一台候选接少量流量，另一台留在旧 Shim。历史有状态的 binding 固定到原 owner。观察成功率、400/5xx、首包和整段时间、流中断与取消、命中率和用量；媒体另看队列和进程资源。检查正常后才切下一台。
- 如需复用现有监听端口，先从上游摘掉该节点并等待在途流排空，再备份原 unit、已生效的 drop-in 和启动环境，安装 llm-shim.service 模板及 /etc/shim/shim.env，保留实际监听与规则值，执行 daemon-reload 后再按生产发布程序切换；同一地址和端口只允许一个服务监听。有独立候选监听和流量映射时可直接切回旧监听。回滚优先恢复上一份流量配置；若已替换同名 unit，恢复原 unit、配置和 drop-in 后执行 daemon-reload 并重启；使用版本化 unit 时也可恢复先前的 current。已开始返回的流保持原连接，禁止自动重放。保留独立 Worker 排空在途任务，无需随 Shim 重启。

## Worker 和分支开关

Rust 使用一个进程和按 CPU 预算设置的 `SHIM_RUNTIME_THREADS`，默认 32；所有模型共享上游连接池，媒体 Worker 独立运行。不同带宽双机的初始配置见[双机部署](asymmetric-nodes.md)，运行预算和指标见[Rust 运行说明](rust-runtime.md)。仅内部绑定服务使用 --binding-only；主备服务显式使用 --primary-standby 或 --wait-primary-standby。回滚使用上一个 Rust 制品。

默认普通请求沿用现役规则，内网旧 Router 保有媒体所有权。对单独验证过的新 Router，在 router_contract 中按实际上游 URL 启用；先确认该实例同时关闭 VLLM_ROUTER_K31_MEDIA_WORKERS 和 VLLM_ROUTER_DS41_IMAGE_WORKERS，再设 media_owner 为 worker 且 router_media_disabled 为 true。严禁把旧 Router 写成 Worker owner。公网媒体 URL 不下载；按发布配置拒绝外链。

以上 backend owner 只用于未迁移的旧链路。新 `backend_bindings` 的 Router/Dynamo 路径固定由 Shim 调用媒体 Worker 预处理，再发送给下游；省略 owner 不再绕过 Worker，显式 backend 会报配置错误。媒体 Worker 和视频开关、作用域 key、Router 转码关闭要求见 [后端契约](backend-contract.md#媒体-owner)。模型 processor 的张量化与视觉 token 计算仍留在引擎侧。

在已由入口隔离的单租户候选，配置 SHIM_MEDIA_ENABLE=1 以及 SHIM_MEDIA_SINGLE_TENANT 和 SHIM_MEDIA_SCOPE_KEY_FILE。后者是服务用户可读的私有随机密钥文件（至少 32 字节），两台如需相同的 scope 需使用同一发布密钥。共享客户入口需先按调用方隔离再使用单租户监听；共享租户标识接入可信认证之前，保持 Worker 默认关闭。视频另外设 SHIM_MEDIA_ENABLE_VIDEO=1。可在本机通过 Unix socket 检查：

    curl --fail --unix-socket /run/shim-media/jobs.sock http://localhost/image/health
    curl --fail --unix-socket /run/shim-media/jobs.sock http://localhost/video/health

模板预算为图片 16 / 视频 4 并发，队列 8 / 2；24 逻辑 CPU 的时间上限，内存软限 3 GiB、硬限 5 GiB，两个队列临时盘配额 4 / 8 GiB，预留相应可用磁盘和余量。启动前核对机器及 cgroup 限额。GLM 抽帧参考产物保持关闭；Dynamo adapter 已入仓，未接现役入口：需可信会话、历史和 SSE 用量投影后再接线。详见 [后端契约](backend-contract.md)。

新版 Python 媒体 Worker 默认启用本机图片和视频缓存：两类共用每台 128 GiB 上限，默认目录为 `<spool>/image-cache`，在与临时 spool 相同的本地文件系统上；用目录配额管理，不必重分区。缓存目录仅 Worker 用户可读写（0700），生产与候选请分别配置；缓存容量按目录计算，同一节点启用多个目录时要拆分总预算。只缓存成功的 Worker 结果：静态图片仅存改动过的输出；视频包括转码结果和通过校验的原生视频。原生视频命中后仍可按现有协议返回 204。默认首次处理后保留 24 小时；每次有效命中把到期时间重设为命中时间加 24 小时，并更新 LRU。已过期的条目不会被重新激活。跨媒体类型、调用方作用域、处理策略版本或 MIME 不共用。更改编解码器产物或校验语义时，升级媒体策略版本以隔离旧结果。

容量不足时先清过期，再按最近使用时间分批淘汰，写入新条目后仍留至少 10% 的配额空间；不会从目录遍历或全表排序挑选旧图。正在读取的项跳过。磁盘剩余空间低于 16 GiB 时跳过新写入，缓存不可用时走原处理路径。缓存用量按文件分配与估计索引开销计算。临时 spool 另占空间，磁盘硬限制由文件系统配额控制。通过 `/image/health` 检查 `disk_cache_*` 的命中、容量、淘汰、超时和写入计数。可设置 `SHIM_MEDIA_IMAGE_CACHE_MAX_BYTES=0` 停用；停用不删除现存缓存，清理时应先停用并确认目录没有 Worker 使用。

磁盘命中会先检查文件大小并读取首块；缺失或读不到的文件按未命中处理，首次写入时已存在同项也不会触发淘汰。如果磁盘在响应已开始后才故障，Worker 会关闭该响应并作废对应缓存，下一次查找会重新转换。续期和 LRU 一同分批写入索引，正常停止时会刷盘；进程异常退出可能丢失尚未刷盘的续期，不影响已提交的条目。

视频缓存命中可省去 Shim 到本机 Worker 的重复上传和转码。因为 Shim 从已收到的 Base64 计算缓存键，客户端到 Shim 的上传保持原样。Kimi 的 100 MiB 原始视频还要求入口支持 Base64 后的请求体（150 MB JSON 上限）；仅更新 Worker 无法绕过旧入口的 100 MB 请求体限制。

## Responses 对话历史

历史总开关默认关闭。按[会话存储部署指南](response-history.md)为每台准备 96 GiB，接好可信租户和两台间的加密通信，再开启服务。启用后默认覆盖所有支持 Responses 的模型；隔离灰度可临时配置模型名单。生产与候选各用独立的目录、密钥、节点标识和数据库。两台均部署并启用后才可开放跨节点历史。

## 失败请求留档

默认关闭。节点本地配置、字段说明、轮转和按请求 ID 查询见[失败请求留档](failure-capture.md)。

Rust 统一入口的候选配置、历史迁移和切流闸门见 [Rust 统一入口](unified-ingress.md)。
