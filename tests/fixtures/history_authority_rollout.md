# History authority 滚动升级黑盒回归

在远程隔离环境中用真实的 `tokmo-gateway` 和 `tokmo-history-authority` 构建运行。需要 Python 3、OpenSSL、TCP loopback 和 Unix socket。三个进程使用同一测试 UID。若略去 `--gateway-b`，会用同一个构建启动两个独立网关进程，CI 使用这种方式；验证指定的升级组合时，请分别传入 A、B 构建，两者都要支持 UDS history。

~~~sh
python3 tests/fixtures/history_authority_rollout.py \
  --gateway-a /path/to/old/tokmo-gateway \
  --gateway-b /path/to/new/tokmo-gateway \
  --authority /path/to/tokmo-history-authority
~~~

fixture 调用一次 `tokmo-history-authority init` 创建新库，再用 `serve` 启动和重启。测试在私有临时目录中生成独立的凭据、TLS 文件、日志和存储。A/B 共用 `SHIM_HISTORY_AUTHORITY_SOCKET`，各自的 `SHIM_HISTORY_DIR` 指向不同的、原本不存在的目录。客户端用两个真实 HTTP listener 模拟切流，保留已连到 A 的 SSE 连接。只有推理上游是合成的；管理端口返回的 Rust PID 必须与启动的子进程一致。不要使用 `python3 -O`。

通过条件：

1. A 发出的 JSON root 能在 B 续写。切流前 A 已把 `response.created` 送到客户端，上游闸门仍锁着；B 可以续写已提交的 root，但查不到该 SSE turn。放行后，A 的 `response.completed` 保持同一个 ID；客户端读到终帧后立即在 B 续写。
2. B 发出独立 root 后，A 能按该 ID 续写。上游观察到按顺序展开的用户和助手消息，且收到 `store=false`，没有历史引用或调用方 bearer。两个已登记身份能各自读写，交叉引用返回 `404 response_not_found`，且不触发推理。
3. 用另一 socket 启动真实的第二个 authority，确认同库拒绝竞争写者。SIGKILL 当前 authority 后，A/B 的续写和新存储请求都返回 `503 history_unavailable`，且不触发推理；显式无状态请求仍成功。停机窗口冷启 B 也必须失败。两个网关的本地历史目录都不能出现；唯一的 SQLite 库由 authority 持有。
4. 用同一目录、owner、密钥和 socket 运行 `serve`。A 保持原进程，B 重新启动。两者都能续写崩溃前确认的分支；只读检查 SQLite 的全部 turn ID 和父子关系与客户端观察一致。

成功时最后一行输出 `{"passed": true, "checks": [...]}`。失败时退出非零并打印子进程日志尾部；请保留完整输出和构建标识。fixture 结束时回收子进程并清理临时文件。范围限于同机 UDS authority 下的网关滚动切换，未覆盖 VIP、生产负载均衡器、跨机接管或 inline 存量迁移。
