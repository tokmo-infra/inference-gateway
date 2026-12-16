# 把同版媒体 Worker 放进候选测试包

发布版网关的统一入口测试使用随包 Worker。即使 Python 包版本相同，也要逐项核对 DeepSeek 源图策略、任务摘要和 codec。测试用 venv 只提供解释器及项目声明的 media 依赖，不在宿主安装或升级项目包。

1. 从构建记录取得完整 Git 提交 ID 和已审阅的二进制摘要。在可执行网关的 Linux 环境，tokmo-gateway --version 的最后一项必须与该提交相同。以旧制品对应的提交为准。
2. 在打包机的仓库根目录运行以下命令。PACKAGE_DIR 是内含候选网关的独立目录，REVISION 是上一步的完整提交。生成器只读取该提交中的 src/shim_media，并把网关 SHA-256 记录在归档中。使用新的输出文件，不覆盖既有归档。

       python3 scripts/pack_smoke_media_worker.py --revision "$REVISION" \
         --binary "$PACKAGE_DIR/tokmo-gateway" \
         --output "$PACKAGE_DIR/smoke-media-worker.zip" > "$PACKAGE_DIR/smoke-media-worker.sha256"
       mkdir -p "$PACKAGE_DIR/tests/fixtures"
       cp tests/fixtures/unified_ingress_smoke.py "$PACKAGE_DIR/tests/fixtures/"

3. 在包的文件清单中包含 tokmo-gateway、binary.sha256、smoke-media-worker.zip、smoke-media-worker.sha256、更新后的 tests/fixtures/unified_ingress_smoke.py 及 deploy/history/migrate.py。若 tar/SSH 传输使用固定文件列表，也要显式加入两个 smoke-media-worker.* 文件。将摘要记入独立审阅的交付记录；同包校验和不是制品签名。
4. 仅在获准的隔离 Linux 网络、私有临时目录和回环后端中执行：

       cd "$PACKAGE_DIR"
       sha256sum -c binary.sha256 smoke-media-worker.sha256
       "$MEDIA_PYTHON" -B tests/fixtures/unified_ingress_smoke.py \
         ./tokmo-gateway ./deploy/history/migrate.py --media-worker

测试为 Worker 和它派生的 codec 指定同一个 ZIP 作为 Python 模块来源；来源、摘要、提交、网关摘要不符即停止，不回退到宿主安装。无发布提交的 development 二进制仅用于源码树内开发验收，使用同一 checkout 的 src，不作发布证明。

通过标准：启用 deepseek_large_media 的合成调用方分别通过 TLS 和 HTTP 发送一张 8192×8192、源文件大于 40 MiB 的 PNG；均返回 200、仅一次上游分发，上游图尺寸缩小且不超过 4 MiB。普通 TLS 调用方声明 16 MiB + 1 的请求体仍在入口返回 413；普通 Worker profile 声明 40 MiB + 1 的源图仍返回 413。这两项通过长度准入检查触发拒绝，测试省略了完整超限正文的上传。此项在独立环境验证功能，生产 socket、并发和调用方授权保持原样；生产负载另测。
