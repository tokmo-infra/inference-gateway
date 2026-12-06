# 构建与离线发布

Rust 核心使用 Rust 1.95+ 和仓库 `Cargo.lock` 构建。HTTP 转发不依赖 Python 解释器。媒体 Worker 和 Python 回退入口仍发布 wheel；媒体 extra 中 PyAV 19.0.2 要求 Python 3.12+。

CI 在 Python 3.10 安装核心与测试依赖，验证协议、绑定、诊断、投影及历史存储；完整媒体测试和 wheel 构建使用 Python 3.12。不要在 3.10 的环境中安装 `.[media]`，也不要为兼容 CI 降低生产锁定的 codec 版本。

    cargo test --workspace --locked
    SHIM_GIT_COMMIT="$(git rev-parse HEAD)" cargo build --release --locked --bin tokmo-gateway
    install -m 0755 target/release/tokmo-gateway /path/to/release/bin/tokmo-gateway

Linux 离线构建可在联网构建机执行 `cargo vendor --locked /path/to/vendor`，按输出配置源替换，再于目标架构的隔离构建容器执行 `cargo build --release --locked --offline`。保存源码和依赖哈希、容器镜像摘要、编译器版本、二进制 SHA256；检查所需 GLIBC 版本不高于部署机器。不要把 vendor、编译缓存或本机二进制提交源码仓库。

媒体和回退环境：

`media` extra 包含固定版本的 `imageio-ffmpeg` 及其可执行文件。视频/动图转换在未设置 `SHIM_MEDIA_FFMPEG` 时使用该随包程序，不依赖 systemd 的 PATH 中存在系统 FFmpeg；显式路径仍优先。Kimi 原生视频的 PyAV 路径保持不变。GLM 参考抽帧仍需独立 FFprobe 与其原有运行条件。

    python3.12 -m venv .venv
    . .venv/bin/activate
    python -m pip install -e '.[media,test]'
    python -m pytest -q
    python -m pip install build
    python -m build --wheel

在**与目标一致的 Linux 架构/Python ABI** 构建机生成离线 wheelhouse（两台 CPU 节点无需访问互联网）。映像、wheelhouse 和二进制走内部制品渠道，不随源码提交：

    mkdir -p wheelhouse
    cp dist/*.whl wheelhouse/
    python -m pip download --only-binary=:all: --dest wheelhouse --find-links wheelhouse 'tokmo-inference-gateway[media]==0.1.0'
    (cd wheelhouse && sha256sum -- *.whl > SHA256SUMS)
    (cd wheelhouse && sha256sum -c SHA256SUMS)

从空的 venv 执行部署指南中的 --no-index 安装，检查 pip check、启动两个入口并跑本地合成媒体探针。归档固定提交、目标 Python/OS、wheel 哈希和测试结果。若需要系统 ffmpeg/ffprobe，用已批准制品分发路径；参考抽帧需要支持 seekable fd: 的工具，不是内网替换的启动依赖。

跨解释器验证时可设置 `SHIM_TEST_MEDIA_PYTHON=/absolute/path/to/worker/python`，让 Python 3.10 网关测试调用独立的 3.12+ Worker。两台 Worker 必须锁定相同 Python/codec wheel 版本，不能混用编解码环境来承诺媒体字节稳定。
