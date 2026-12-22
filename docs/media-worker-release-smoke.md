# Rust Shim：隔离验证与同机灰度

## 发布包

同一版本的 bin 目录放 tokmo-gateway、shim-media、shim-codec、shim-rules。历史服务沿用当前单写进程。Worker 从同目录启动 codec，按 SHIM_MEDIA_CONVERT、SHIM_MEDIA_IDENTIFY、SHIM_MEDIA_FFMPEG、SHIM_MEDIA_FFPROBE 选取工具；未配置时走 PATH。运行用户、Unix socket 权限、只读系统盘、禁止外网和资源配额沿用部署配置。

隔离验收使用 FFmpeg 9.0.2。发布前用候选路径运行下方动图用例，确认包含 gif、webp_anim、apng、mov 解复用器，framecrc 输出及 libx264、mjpeg、png 编码器。64 路候选配置中的 SHIM_MEDIA_IMAGE_WINDOW=32、SHIM_MEDIA_SHARED_IMAGE_WINDOW=4 仅影响网关预取。先并行处理 4 张，独占时扩至 32 张；有其他多图请求时，后续补位回到 4 张。已有的在途任务正常结束。

    SHIM_CODEC_BIN=bin/shim-codec python tests/fixtures/remote_image_codec_cpu.py

## 模型配置与验证

旧规则可直接加载。新规则参考 [model-registry.example.json](../configs/model-registry.example.json)。common 保存别名、资源预算、审批和公用设置。models 每项独立声明 route 和 binding，用 extends 引用模板；相同字段以子项为准。数组、model_contract 和单个 sampling 字段整体替换，其他对象逐字段合并。default 只补缺省，force 覆盖显式值。授权、转发清单、签名密钥仍使用独立文件。

    bin/shim-rules migrate old/rules.json > candidate/rules.json
    bin/shim-rules check candidate/rules.json
    python tests/fixtures/history_authority_rollout.py --gateway-a old/bin/tokmo-gateway --gateway-b bin/tokmo-gateway --authority old/bin/tokmo-history-authority --conversations
    python tests/fixtures/unified_ingress_smoke.py bin/tokmo-gateway deploy/history/migrate.py --large --media-worker --drain 3

单文件校验后，用实际启动参数和隔离资源核对独立转发、目标审批、身份和 TLS。按现网文件和二进制指纹核对变更；仅用已审核的节点配置生成制品。热更新通过同目录原子 rename；检查新请求结果和监控加载状态，加载失败沿用原快照。老版本回退使用 old/rules.json。

## 图片输出策略

Chat、Messages、Responses 按绑定的 media_inputs 开放内联和 HTTPS 图片。输入共用 JPEG、PNG、WebP、GIF、BMP、AVIF、HEIC、HEIF、TIFF、ICO 格式清单。TIFF 取第一页，ICO 优先取面积最大的图层。application/octet-stream 按文件签名识别。请求声明、内容签名和实际解码仍须通过检查。

只支持静态输入的路径按帧序号处理 GIF、WebP、APNG 和动画 AVIF。1–5 帧取首帧；6 帧及以上取首帧、25%、50%、75%、末帧，按最近序号取整，正好一半取后一帧。例如 6 帧取第 1、2、4、5、6 帧。图片在原位置展开，可能增加模型的输入 token。启用原生视频的 Kimi Chat 继续将动态 GIF、WebP 转成视频。

以下为可选的 binding 片段，仅演示如何收紧输出。在配置了 media_limits 的模型注册表中，可以在模板设置，再由各模型覆盖。省略 image_output 沿用原格式、尺寸和预算。各字段独立可选。

```json
{
  "image_output": {
    "native_formats": ["image/jpeg", "image/png"],
    "max_width": 2048,
    "max_height": 2048,
    "max_output_bytes": 2097152
  }
}
```

native_formats 取模型支持的直传格式子集，至少保留 JPEG 或 PNG 作为转换目标。尺寸和单张输出字节数使用正整数，原有模型和整包预算仍生效。远程图片仍重新编码。网关、Worker、codec 按版本配套，先校验再原子替换规则。已接收的请求沿用原策略；校验失败保留上一份有效配置。有效策略改变时缓存分开，回退可以复用仍有效的原缓存。旧版只保留首帧的动图需重新生成。重复 HTTPS 请求仍要先获取文件内容。

## 缓存回收与请求延迟

图片和视频共享磁盘索引，默认 128 GiB。命中后到期时间重置到本次访问后 24 小时。命中时间去重后按先进先出顺序写入。查询使用独立只读连接，后台写入端负责持久化命中时间、删除和目录同步。每批最多更新 64 条命中记录、删除 16 个缓存文件。先处理已失效或过期项，再按最久未用顺序回收到 80% 容量；正在读的文件和等待提交命中时间的有效项会跳过。遇到持续写入压力时，缓存保存可跳过，已生成的媒体结果仍可返回。临时任务按完成时间排队，批量清理时先移出任务表，再释放目录。

隔离验证时，一组持续读取已缓存的图片和视频，另一组触发冷数据淘汰。比较两组查询的 P99，核对 disk_cache_hits、disk_cache_lookup_timeouts、disk_cache_errors 和 disk_cache_evicted_bytes。Worker 的查询耗时只覆盖媒体阶段。

## 61 备、62 主

1. 先在 61 独立 slot 验证，保持备用等待和原有主备关系。62 保持 VIP、WG 和旧入口；新入口另用一组已审核的 HTTP、TLS、管理和监控端口。socket、spool、缓存索引、账本和失败日志各自独立；新旧日志并行采集。复用同一节点当前历史 authority、历史身份和缓存作用域密钥。保留旧版本完整目录。
2. 以 Worker 用户执行 python deploy/ingress/seed_media_cache.py OLD_CACHE NEW_CACHE。目标目录须不存在，同一文件系统。它复制 SQLite 索引并硬链接已发布的不可变文件。源仍服务，快照后的新条目在候选首次到达时可能冷处理。核对命中、空间及两份索引预算；两目录之间禁止原地修改文件。新旧环境必须属于同一个可信缓存域。
3. 通过既有生产审核的切换工具仅调整新建连接，在 62 同机先小流量再逐步扩大。旧连接继续服务。逐步核对 HTTP/TLS、鉴权、首字、取消、终帧、非预期错误、缓存读写、账本、失败原文、历史续写、监控和资源水位；偏离基线立即把新连接导回旧入口。先核对维护窗口内没有主备切换或其他人同时操作。
4. 每次切换都等退出方不再收新连接，连续核实连接、在途、SSE、后台历史写入和媒体任务为零，账本和日志已落盘，再停退出的入口、最后停其 Worker。失去监测数据时暂停退出。回退沿用最新历史，不用旧快照覆盖。保留双方日志及缓存至回退期结束。确认 63 采集当前主入口、61 仍备用、62 仍持有 VIP。

离线测试通过回环监听、模拟目标和模拟切流验证；真实 VIP、防火墙、客户流量、GPU 和监控切换属于发布阶段。
