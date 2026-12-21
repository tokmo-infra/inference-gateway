# 构建与离线发布

在目标 Linux 架构使用 Rust 1.95 和 Cargo.lock。运行服务包括 tokmo-gateway、tokmo-history-authority、shim-media 和 shim-codec。shim-rules 用于离线配置转换。网关和 Worker 都使用 Rust；媒体编解码还要安装 ImageMagick（convert、identify，带 HEIC/HEIF、AVIF、WebP、GIF、PNG、JPEG、BMP、TIFF、ICO 支持）、FFmpeg（含 libx264）和 FFprobe。

    cargo build --release --locked --bins --features wan-zstd
    cargo test --workspace --locked --features wan-zstd
    sha256sum target/release/{tokmo-gateway,tokmo-history-authority,shim-media,shim-codec,shim-rules}

网关沿用部署的 feature 集。启用 wan-zstd 时准备 libzstd 静态库。隔离编译可提前运行 cargo vendor --locked 并在构建机配置源替换，构建命令加 --offline。记录源码、工具链和镜像摘要，校验目标 GLIBC、编码器版本及配置。两节点用同一构建。离线回归使用 Python 3.12 和 pip install -e '.[media,test]'，参见[发布验收](media-worker-release-smoke.md)。
