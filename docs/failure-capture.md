# 失败请求留档

Rust 统一入口默认开启，可设 SHIM_FAILURE_LOG_ENABLE=0 关闭。Rust Gateway 记录已进入 Chat、Responses、Messages 和 Count Tokens handler 的非 200 请求，以及 HTTP 200 后发生的 SSE 失败或取消。`http_status` 是响应状态；`status` 是最终结果，499 表示取消。旧 HTTP/TLS 入口也可独立采集，覆盖 Rust 未接到请求的连接失败和旧入口观察到的断流。

两层看到同一次失败时会各记一条，不可将行数当成去重后的客户失败数。旧入口的 `upstream_request_id` 可关联 Rust 的 `request_id`；连不上上游时没有上游 ID。两个进程都没收到的请求仍需查入口代理或 New API。

## 每台独立配置

以下供日后在隔离候选上验证。61、62 各自指定节点值，目录仅写本机磁盘，不使用共享存储。

| 进程 | 本机目录示例 | 配置 | 默认轮转与上限 |
| --- | --- | --- | --- |
| Rust Gateway | `/var/log/shim-failures/rust` | `SHIM_FAILURE_LOG_DIR`、`SHIM_FAILURE_LOG_NODE` | 5120 MiB × 8，40 GiB；独占时 8192 MiB × 8，64 GiB |
| 旧 HTTP | `/var/log/shim-failures/http` | `SHIM_EDGE_FAILURE_LOG_DIR`、`SHIM_EDGE_FAILURE_LOG_NODE` | 1536 MiB × 8，12 GiB |
| 旧 TLS | `/var/log/shim-failures/tls` | 同旧 HTTP，用单独目录 | 1536 MiB × 8，12 GiB |

目录由对应服务用户持有，权限 0700；文件 0600。日志包括当前文件和 7 个轮转文件。每台机器三个写入者共存时，合计最多 64 GiB（40 + 12 + 12）。待旧写入者停用且历史移出预算目录后，才能把 Rust 独占额度调到 64 GiB。候选和正式共存时也要划分同一节点预算；上线前用节点专用项目配额兜底（覆盖文件系统开销和人工操作）。降低配置前先归档超额文件；Rust 最迟在超过保留期限后的下一次扫描删除分段，包括空闲时的当前分段，扫描间隔 30 秒。容量到顶先淘汰最旧分段，不能保证每条都存满七天。旧可选写入器只作回退兼容，继续按大小轮转；如果使用它，退役前需独立清理超龄文件。不要对活跃文件应用外部 logrotate。

Rust 参数见 configs/shim.env.example。统一入口默认 512 MiB 独立正文排队预算；旧入口沿用 SHIM_EDGE_FAILURE_LOG_* 和默认 64 MiB 内存预算。根据旧入口源码快照生成候选（已安装 delegation 也可尝试，锚点不匹配时命令报错），并将 `failure_capture.py` 随候选服务放到同目录：

    python3 deploy/legacy_edge/patch_failure_capture.py http /path/to/http/shim.py /path/to/http-candidate/shim.py
    python3 deploy/legacy_edge/patch_failure_capture.py tls /path/to/tls/shim.py /path/to/tls-candidate/shim.py

按[并行验证和切流](deployment.md#逐台灰度与回滚)发布。Rust 保留原有日志格式，并新增 `shim_failure_log_*_total` 指标，统计写入、丢弃、写入错误和因容量省略正文的次数。旧入口对采集故障向 stderr 输出限频提示。采集在独立线程写盘；队列满、写盘失败、进程强杀或掉电可能丢记录，不阻塞线上请求等待写盘。

## 字段和查询

- 时间、节点、层、路径、模型、请求 ID、上游请求 ID、耗时、状态和失败阶段。`request_body` 保存收到的适配前 JSON，涵盖消息、工具、采样参数和内联媒体。`upstream_body` 保存可解析的上游 JSON 错误体；旧入口还记录返给调用方的 JSON 错误体（如有）。SSE 不保存已成功下发的生成内容。
- Rust 统一入口按获授权的各渠道 HTTP 上限保留完整可安全解析的失败 JSON（大图通道最多 192 MiB），没有额外的 32 MiB 截断。内部绑定兼容模式与旧写入器仍采用旧配置。过大、畸形或非 JSON、未读体或内存预算不足时，只保留诊断字段和 `request_body_capture` 原因。Rust 对上游错误体最多读取 64 KiB，旧入口沿用其现有读取上限。不会为了补日志再读取未被 handler 接收的正文。请求内容保留为 JSON 值，不承诺逐字节保留格式或重复键。
- 不收集 Authorization、Cookie、API key 请求头。已识别的 JSON 凭据字段会被替换，URL 值里的查询和 fragment 会移除。**提示词、媒体和自由文本仍可能含客户数据或密钥**；只允许授权排障人员在本机查看。
- New API 请求 ID、渠道、重试链路、令牌**名称**、分组、原生格式和计费来源，只有上层通过以下头传递时才可记录：`X-New-Api-Request-Id`、`X-Channel-Id`、`X-Channel-Name`、`X-Retry-Chain`、`X-Token-Name`、`X-Group`、`X-Native-Format`、`X-Billing-Source`。也保留关联用 `X-Request-Id` 和 `X-Correlation-Id`。这些是排障线索，不用于授权或账单；缺失的字段不能从 Shim 推断。旧入口看到的额外头不会因采集而转发给 Rust。

    request_id='202612051654291855110008268d9d60OxU4Qtc'
    sudo find /var/log/shim-failures -type f -name 'failures.jsonl*' -exec jq -c --arg id "$request_id" '
      select(.request_id == $id or .upstream_request_id == $id or
             (((.request_headers["x-new-api-request-id"] // []) +
               (.request_headers["x-request-id"] // []) + (.request_headers["x-oneapi-request-id"] // []) +
               (.request_headers["x-correlation-id"] // [])) | index($id))) |
      {node,layer,timestamp,request_id,upstream_request_id,path,model,stage,status,http_status,upstream_status,error_class,error}' {} +

先查元数据定位记录；需要复现时再单独查看该条 `request_body` 或 `upstream_body`，不要把整份日志贴到工单或聊天。
