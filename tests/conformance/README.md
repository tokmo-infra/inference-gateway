# 网关协议基准

这里的压缩样本是固定输入和预期输出。Rust 测试直接读取样本，覆盖模型策略、工具、错误、用量与 SSE。更新网关后先运行 cargo test --workspace --locked。新增行为优先在 crates/gateway/tests 加独立用例。

历史 Python 参考实现和生成器保留在 Git 提交 7e12362 中。需要追溯时在单独工作树中查看该版本的 src/shim 和 tests/conformance，参考来源见本目录的 provenance 文件。保留基准输出独立于当前网关实现。
