# 61/62：Keepalived 冷启动与逐台维护（离线候选）

**结论：**现有脚本和 Rust 单独搭配有冷启动循环：无 VIP 时 Rust 不监听，脚本就失败；硬健康检查失败又使该节点不能取得 VIP。候选实现沿用两机已有的 Keepalived，在无 VIP 时检查真实待命进程，在有 VIP 时检查真实业务 HTTP。它可以在健康 owner 不动的情况下更新另一台；**它不能保证当前 owner 停机任意时长仍保住 VIP**。不需要外部租约、定时续租或新的选主服务。

## 现网只读取证

2026-12-06 22:36:31 上海时间（14:36:31 UTC），61、62 的 Keepalived 均为 active，包版本均为 `1:2.2.4-0.2build1`。仅核对默认配置与检查脚本的相关元数据；未请求生产 HTTP、未读取客户请求、未执行通知钩子，未变更任何服务、地址或网络。以下是配置状态，不标识当时哪台是 MASTER。

| 项目 | 61 | 62 |
| --- | --- | --- |
| VRRP 实例、VRID、通告周期 | VI_SHIM，62，1 秒 | 相同 |
| 初始状态、抢占 | BACKUP，nopreempt | 相同 |
| priority | 150 | 100 |
| chk_shim | interval 2 / fall 3 / rise 2 | 相同 |

两端都只配置一个服务 VIP；脚本和跟踪处均未设权重，默认 weight 0 为硬约束，持续失败进入 FAULT。原脚本有效命令为 `exec /usr/bin/curl -sf -m 2 -o /dev/null http://127.0.0.1:8080/shim_health`；两份 SHA-256 均为 `e77b7a239c36047de79bb83ae04d1befd2dccc9be8b4ebd1cc794583eaa81882`。两台有通知钩子，但未验证其启动 Rust、同步状态或隔离旧 owner 的能力。

同时冷启时这些优先级偏向 61；启动顺序、健康采样和通告也影响结果。两个 BACKUP 加 nopreempt 不会让迟来的高优先级节点抢走健康 owner，不能把 62 的 Rust 模式名 `primary` 当成选举策略。如果冷启必须先选 A2/62，可以在确认没有其他 owner 后先只准入 62，等其业务验证通过再纳入 61；永久优先级调整另行评审。本补丁不改选举配置。

## 候选实现和接法

原有 `--primary-standby` 保留严格的“无 VIP 即启动失败”语义。[可选 systemd drop-in](../deploy/systemd/tokmo-shim-primary-standby.service.d/keepalived.conf) 为现有 Rust ingress unit 选择 `--wait-primary-standby`，沿用原用户和 EnvironmentFile。等待进程每 200 ms 检查接口，直到唯一且 up 的 VIP 出现才进入原 serving 路径；启动前重新读取请求策略和密钥，并保留绑定前后校验、失去地址后的关监听与排空。等待期间不打开业务或管理 TCP 端口，不启动 history、ledger 或失败日志写入器。systemd 可按原 unit 声明创建目录。仅有私有的 Unix 检查 socket；停止该进程即失去候选资格，无需另外的 agent 或 notify 启动器。

| Rust 本地状态 | Keepalived 检查看什么 | 何时成功 |
| --- | --- | --- |
| 等待，无 VIP | 这个进程的私有 socket；复查本机独有身份、无对端身份、其余审定地址 up 且唯一、后端地址不在本机；读取规则、调用方策略、绑定密钥、TLS 密钥对，启用 history 时检查节点名与必需密钥 | 均通过，且复查时 VIP 仍不存在。离线 CLI `scripts/start-shim --standby-ready` 也只在这种条件下成功；CLI 本身不会使 Keepalived 健康。 |
| VIP 已出现，尚未绑定全部端口 | 无合格的 owner | 失败；不能退回待命回答。若端口被 Python 占用，Rust 不会为它报告健康。 |
| 已接业务 | 全部本机地址仍符合原门控，并在审定的 IPv4 业务回环地址发起真实 `GET /shim_health` | 1 秒内收到 Rust 约定的 200 和响应体。无代理、无重定向、无重试；管理端口正常不足以通过。 |
| VIP 丢失、排空、进程退出或 socket 不可达 | 本地 checker | 失败；旧进程不会因 VIP 回来就重新接单。正常退出/重启后由 systemd 清理私有目录并建立新 socket。 |

拓扑与监听清单跟随本进程固定至重启。待命检查不占用业务端口；它不能证明未来绑定必定成功、历史盘可写、所有日志锁可取、证书被客户端信任、后端推理可用或数据已同步。只有真实 owner 完成启动才能通过业务检查。若从获得 VIP 到首次健康超过原故障采样窗口，Keepalived 仍可正常卸下 VIP；没有伪造启动宽限。

**安装评审（此处未执行）：** 将配套二进制、launcher 和 drop-in 作为同一版交付；两端 version 3 审定清单均需显式 `loopback.http=true`，实际 IPv4 业务端口应为 8080。运行时目录由 systemd 创建为 shim 所有、0700。采用固定、root 所有且不可由 shim 改写的[候选检查脚本](../deploy/keepalived/chk_shim_candidate.sh)，使 `chk_shim` 以 `user shim shim` 访问私有 socket。只把精确 204 当作成功，curl 总上限 1.5 秒；脚本不需要读取密钥或复制 unit 的环境。示例仅为现有脚本块的候选内容，不替换实例和已有 notify：

```text
vrrp_script chk_shim {
    script "/etc/keepalived/chk_shim_candidate.sh"
    user shim shim
    interval 2
    fall 3
    rise 2
    init_fail
}
```

`init_fail` 是候选设置，要求初始检查恢复后才准入；不是对生产现状的推断。保留原 weight 0、track_script、VIP、priority、nopreempt。真实 Linux 预演应以相同版本验证配置解析、脚本安全策略/UID、curl 的 Unix socket 支持、unit 的实际 RuntimeDirectory/重启清理、通知钩子兼容性、满规模配置的检查耗时，以及从选举、加 VIP 到业务端口可用的连续采样。命令行离线预检和单次成功都不能代替这一步。

## 逐台维护与回退

1. **先维护不持 VIP 的节点。** 先独立核实当前唯一 owner、原进程及实际路径；不能根据 61/62 的角色名猜。保持健康 owner 与其脚本原样。在已退出候选资格的备机上排除旧 Python 监听和自动重启冲突，部署候选，核对状态与配置。在未纳入 VRRP 时以实际 shim 用户验证其待命检查、私有 checker 和“业务端口仍关闭”，确认可接管才将其纳入原实例。以后只停启该备机 Rust 服务，私有探针即失败/恢复；对端健康且通告正常时，nopreempt 不要求移动 VIP。
2. **再维护当前 owner。** 保留原 Python、原检查脚本和可回退版本。先在独立端口/状态路径验证候选并停掉 stage；协调入口暂停新请求和重试，核实 HTTP/SSE 排空、history 与 ledger 完成、无旧 writer 或重启竞争。原地切换只在实际健康采样未达到 fall 门槛时可能保持 VIP；不可将 `3 × 2 秒` 当作停机预算，采样相位、超时、负载及排空时间均有影响。不要先在唯一健康 owner 上启用一个还没有对应 Rust socket 的脚本。若要求严格不漂且不能证明健康连续，保持该 owner 原路径，暂缓其切换；若允许漂移，按[受控交接](primary-standby.md)安排。停掉备机也阻止不了故障 owner 自己卸 VIP。
3. **数据与回退。** 本地健康不是“旧 writer 已停且最新状态在本机”的证据。对于有严格本地 history/ledger 连续性要求的路径，备机未具备可接管数据或旧进程仍在排空时不得开放接管写入；无法协调入口/旧 writer 时保持该路径原状。回退同样先暂停、排空并核对权威状态，然后成对恢复旧服务与原脚本，确认真实业务健康后再开放；不要让两个实现同时持有端口或写同一状态。两机长期互不可见时，VRRP 和本地地址检查均不能证明全局唯一 owner，本方案不声称提供分区隔离。

## 离线复现与结果

基线 `da7e370338d23de4e5352fb0802c6a7a95f5efa0`，macOS。下例在本地已缓存 Cargo 依赖、openssl、curl、Python 的仓库根目录执行，仅用临时目录、真实 loopback TCP/Unix socket 和合成接口清单。接口注入仅在 Rust 测试二进制内编译，正常二进制仍检查实际接口。

```sh
cargo build --bin tokmo-gateway --locked --offline
cargo test --bin tokmo-gateway --locked --offline
export RUST_SHIM_BINARY="$PWD/target/debug/tokmo-gateway"
RUST_SHIM_TEST_BINARY="$(cargo test --bin tokmo-gateway --locked --offline --no-run --message-format=json |
  python3 -c 'import json,sys; print(next(x["executable"] for x in map(json.loads,sys.stdin) if x["reason"]=="compiler-artifact" and x["target"]["name"]=="tokmo-gateway" and x["executable"]))')"
export RUST_SHIM_TEST_BINARY
python3 -B tests/test_keepalived_cold_start.py -v
python3 -B tests/test_primary_standby.py -v
```

记录：新集成 **5/5**，原主备集成 **17/17**，本平台 gateway binary 单元 **3/3**。旧 curl 在两种角色无 VIP 时均为 exit 7 / HTTP 000；新的待命探针成功，所有业务/管理 TCP 端口关闭。一次配套运行从写入合成 VIP 到真实业务 200 且 checker 成功：62 为 0.185 秒，61 为 0.180 秒。测试还复现了业务连接耗尽但管理正常时不合格、晚绑定冲突、拒绝无效身份/ACL/密钥、丢 VIP 后排空中的进程不重新获准，以及保持同一健康 owner 时停启另一台待命进程。时间只描述小型本机夹具；未运行 Linux Keepalived/systemd 或实际双机选举，未移动真实 VIP，不能据此推断生产切换时延、通知行为、分区安全或给出上线许可。
