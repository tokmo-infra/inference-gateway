# 构建与离线发布

不需要编译网关，Python 安装产物是 wheel。媒体依赖新增与线上一致的 PyAV 19.0.2，K31 原生 MP4 探测/准入在独立 Worker 运行。**网关本身支持 Python 3.10+；媒体 extra 中 PyAV 19.0.2 要求 Worker 使用 Python 3.12+。** 两个进程可使用独立 venv。完整开发环境请使用 Python 3.12+：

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
