# 两台 CPU 节点部署指南

两台现役节点均由 systemd 管理：内网 HTTP 服务为 llm-shim.service（shim:shim、/opt/shim、90 秒停机超时、65536 文件描述符），公网 TLS 为独立的 llm-shim-tls.service。这个发布包替换前者；TLS、账本和生产流量入口保持原部署。下方命令在隔离环境或获得发布批准后执行，提交本仓库不会触发部署。实际地址、权重、版本、监听范围和切流在 prod-config 管理。

## 安装与并行验证

1. 按 [构建指南](build.md) 生成目标系统 wheelhouse，核对哈希。安装到独立版本目录。示例使用已验证的 Python 3.10+，路径中的 REV 换成发布提交：

       release=/opt/inference-gateway/releases/REV
       python3 -m venv "$release/venv"
       "$release/venv/bin/python" -m pip install --no-index --find-links /path/to/wheelhouse 'tokmo-inference-gateway[media]==0.1.0'
       install -Dm755 scripts/start-gateway "$release/scripts/start-gateway"
       install -Dm755 scripts/start-media-worker "$release/scripts/start-media-worker"

   不启用媒体时可省略 [media]，也不用启动媒体服务。确保上述目录和脚本不允许服务用户写入。准备 current 指向发布版本；后续用同文件系统的临时软链和原子 rename 切换，保留前一版本。

2. 在 /etc/inference-gateway 安装 gateway.env、media.env 和 shim_rules.json。参考 configs/ 下的示例，复制并 review 现役规则作为第一版基线，避免漏掉模型映射、GLM 档位、Responses 工具配置和存量历史路由。规则文件仍通过 mtime 重载，采用同目录写临时文件后原子替换；配置和凭据由发布系统下发，不复制到 GitHub。候选先用 loopback 独立端口，不能与原服务抢端口。

3. 安装 deploy/systemd 下的 unit 到 /etc/systemd/system，执行 systemctl daemon-reload，再启动 inference-gateway.service。不使用媒体时无需启动 inference-media.service。候选健康检查：

       curl --fail --silent http://127.0.0.1:8080/shim_health
       journalctl -u inference-gateway.service -n 50 --no-pager

   以实际候选端口为准。再从候选打允许的模型请求，检查 Chat / Responses / Messages JSON 与 SSE、错误字段、取消、usage、授权、历史续写以及同一会话路由。健康接口默认保留原部署的路由摘要，应由内网 ACL 保护；不要直接对公网暴露新监听。已有监控需改为读取新 unit，确认日志采集与指标都正常。

## 逐台灰度与回滚

- 两台都先安装同一固定提交，老进程保持可用。先让一台候选接少量流量，另一台留在旧 Shim。历史有状态的 binding 固定到原 owner。观察成功率、400/5xx、首包和整段时间、流中断与取消、命中率和用量；媒体另看队列和进程资源。检查正常后才切下一台。
- 如需复用现有监听端口，先从上游摘掉该节点并等待在途流排空，再按生产发布程序调整监听和切换；不能同时在同一地址端口启动两套服务。有独立候选监听和流量映射时可直接切回旧监听。回滚优先恢复上一份流量配置；必要时恢复 current 与配置快照并重启候选。不要重放已开始流式返回的请求。保留独立 Worker 排空在途任务，无需随 Shim 重启。

## Worker 和分支开关

默认普通请求沿用现役规则，内网旧 Router 保有媒体所有权。对单独验证过的新 Router，在 router_contract 中按实际上游 URL 启用；先确认该实例同时关闭 VLLM_ROUTER_K31_MEDIA_WORKERS 和 VLLM_ROUTER_DS41_IMAGE_WORKERS，再设 media_owner 为 worker 且 router_media_disabled 为 true。严禁把旧 Router 写成 Worker owner。公网媒体 URL 不下载；按发布配置拒绝外链。

在已由入口隔离的单租户候选，配置 SHIM_MEDIA_ENABLE=1 以及 SHIM_MEDIA_SINGLE_TENANT 和 SHIM_MEDIA_SCOPE_KEY_FILE。后者是服务用户可读的私有随机密钥文件（至少 32 字节），两台如需相同的 scope 需使用同一发布密钥。单租户监听不能直接用于共享客户入口；共享租户标识接入可信认证之前，保持 Worker 默认关闭。视频另外设 SHIM_MEDIA_ENABLE_VIDEO=1。可在本机通过 Unix socket 检查：

    curl --fail --unix-socket /run/inference-media/jobs.sock http://localhost/image/health
    curl --fail --unix-socket /run/inference-media/jobs.sock http://localhost/video/health

模板预算为图片 16 / 视频 4 并发，队列 8 / 2；24 逻辑 CPU 的时间上限，内存软限 3 GiB、硬限 5 GiB，两个队列临时盘配额 4 / 8 GiB，预留相应可用磁盘和余量。启动前核对机器及 cgroup 限额。GLM 抽帧参考产物保持关闭；Dynamo adapter 已入仓，未接现役入口：需可信会话、历史和 SSE 用量投影后再接线。详见 [后端契约](backend-contract.md)。
