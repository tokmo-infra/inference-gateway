# Rust 入口失败请求留档

Rust 统一入口默认开启，设 SHIM_FAILURE_LOG_ENABLE=0 可关闭原始留档。公网请求返回非 200 时记录，包括路由 404/405 和鉴权拒绝；HTTP 200 后发生的 SSE 失败或取消也保留。正常完成的 200 不落盘。请求若没到 Rust，需查 New API 或入口代理。

先看是否配置 `SHIM_SHARED_DIAGNOSTIC_DIR`。启用时，原文 raw 和摘要 reasons 共享每节点 32 GiB 的池，扣除同目录 `legacy-reserved-bytes` 记录的预留量。例如预留 10 GiB，实际可用 22 GiB。两个写入器各自从就绪队列批取最多 32 条，累计约 512 KiB 时提前提交，大条原文单独提交。磁盘工作由后台日志线程执行，业务请求通过非阻塞队列提交。持有跨进程文件锁时核对两个可追加文件的长度；目录变化、到期、容量紧张或距上次完整对账 30 秒时重建统计。按每段首条记录计时，满 7 天清理，读取不延长保留期。预计超出实际可用额度时优先清过期段，其余按文件系统记录的访问时间淘汰，连同新写入回收到约 80%（22 GiB 池约保留 17.6 GiB）。文件系统不更新访问时间时按段时间判断，回收量按完整文件取整。

管理口 `/metrics` 中 `shim_diagnostic_pool_{cap,reserved,effective,used}_bytes` 分别展示总额、预留、可用上限和最近一次对账的占用估计。使用共享池时两个单独写入器的 max_bytes 都指同一份总额，无需相加。

未启用共享池时，默认按下表分别管理：

| 每台节点独立目录 | 内容 | 容量 |
| --- | --- | --- |
| /var/log/shim-failure-reasons | 结构化摘要，按 request_id 与正文关联 | 1 GiB |
| /var/log/shim-failure-requests | 原始请求、调用方响应及可见的上游响应 | 7 GiB，当前文件及 7 个各 ≤896 MiB 的分段 |

61、62 分别配置自己的 SHIM_FAILURE_LOG_NODE，使用各自 879G 根分区上的目录。目录由服务用户持有且权限为 0700，文件为 0600。两套写入器各自独占目录，合计 **8 GiB 日志文件预算、最多 7 天**。容量先到时按最近使用情况回收约 20% 分段；按分段最早的记录计时，30 秒内完成正常过期扫描，停机期间待下次启动清理。该预算不含其他进程、备份或文件系统元数据。启用多套写入器前应给同机候选划出独立预算；这里的正式目录只供一个入口使用。配置变更前处理超过新额度的旧分段，勿对活跃文件再用 logrotate。

JSONL 档案使用 schema_version 2：

- request_uri、method、request_http_version，以及 request_headers_b64、response_headers_b64、upstream_headers_b64。头值按字节以 Base64 存储，同名多值分别保留。字段名、顺序和内容是 Rust HTTP 库解析后的视图；不保留 TLS 密文、HTTP 分帧、原始头名的大小写、框架后加的头或 trailers。
- request_body_b64、response_body_b64、upstream_body_b64 解码后是 Rust 已读取或生成的正文原始字节。不脱敏，不重排 JSON；畸形 JSON、非 UTF-8 和二进制同样可以保留。上游错误体沿用现有最多读取 64 KiB 的限制。调用方响应存 Rust 返回的错误体或 SSE 已产生的字节；连接断开时，客户端实际收到的字节数可能更少。不为留档继续读取本来会在路由、认证、大小限制或断开处拒绝的请求。
- 关注相应的 *_body_capture。captured 表示保存了进程已读或产生的正文；not_read 表示没读到；partial_read、read_limit、over_limit、memory_limit 或 record_over_limit 表示部分保留或省略。采集共用独立有界内存预算，队列满或写盘失败会计数并跳过，不等待磁盘。默认统一入口每个正文最多 192 MiB；老绑定模式默认 32 MiB，可单独配置。
- http_status 是 Shim 的 HTTP 响应状态；status 是最终结果；upstream_status 是上游状态。HTTP 200 后失败的 SSE 仍可见，499 表示取消。New API 的渠道、请求 ID、重试链路、令牌名称、分组、原生格式和计费来源只有在上层传头时才可用。request_headers 提供常用查询头；完整值在 request_headers_b64。

**原始档案可能含 Authorization、Cookie、客户提示词、图片和上游密钥，Base64 不是加密。** 仅由获授权人员在节点本机读取；禁止上传原始档案到 GitHub、工单或聊天。需要复现时以单条摘要定位记录，在隔离测试中使用替换过的凭据。

检查 /metrics 的 shim_failure_log_unavailable、shim_failure_log_*_total 及两套写入器的 *_retention_seconds、*_max_bytes。验证参考 tests/fixtures/unified_ingress_smoke.py；使用回环监听、合成凭据和模拟上游，覆盖逐字节还原、非 200、断流、成功不写盘和目录故障降级。
