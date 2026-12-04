# 构建与离线发布

不需要编译网关，Python 安装产物是 wheel。常用开发环境：

    python3 -m venv .venv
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
