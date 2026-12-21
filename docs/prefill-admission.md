# Prefill 分桶路由与准入

## Shim 热更新

在 `SHIM_RULES_PATH` 的 `backend_bindings.<模型名>` 内合并以下字段。端点必须与该模型的 `model_routes` 地址完全一致。示例吞吐仅演示格式，部署时填入实测值，`block_size` 须与 Conductor 注册值一致。

```json
{
  "prefill_admission": {
    "http://127.0.0.1:18001": {
      "hardware": "B300",
      "mode": "shadow",
      "unc_tps_per_rank": 30000,
      "block_size": 16,
      "unc_bounds": [2048, 8192, 65536]
    }
  }
}
```

- DS V4.1 Flash、K31 在 B300 上默认排队阈值为 **60 秒**。GLM-5.3 Flash 在 `6000D` 上暂定 **180 秒**。按硬件取默认值，可加 `"max_wait_s": 90` 覆盖。等待阈值由服务预算确定。
- 保留其余字段，写入同目录临时文件后原子替换规则文件。新请求使用新配置。校验失败保留上一版。未配置或设为 `off` 时走原路由。
- 配置后默认 `shadow`，记录预测并跟踪实际派发的 Rank。检查 Router 日志 `prefill admission` 中的 `bucket`、`wait_s`、`would_reject`，核对真实排队时间和客户端超时后，才切 `enforce`。可用 `enforce_percent` 限定执行比例，范围 0 至 100，省略时为 100。`shadow` 下不会执行新决策。

## Router 接入

1. 仅对可信 Shim 开放 Router。Shim 丢弃外部同名请求头，内部用 `x-dynamo-meta-tokmo-prefill-v1` 传策略和 Rank 列表。Dynamo 保持默认元数据前缀。
2. Router 启动时设置 `TOKMO_PREFILL_CONDUCTOR_URL` 为 Conductor HTTP 根地址。通过 `GET /services` 核对每个 P 的 GPU 事件和 Mooncake Store 事件均已注册，模型、租户、块大小及哈希配置一致。`POST /query` 使用 MessagePack，须按实例及 DP Rank 返回四个累计前缀字段。可用 `TOKMO_PREFILL_MODEL`、`TOKMO_PREFILL_TENANT` 覆盖请求模型名及默认租户 `default`。
3. 默认实例名取直连 P 的基础 URL 或 Dynamo 的十进制 worker ID。与注册名不一致时在 Router 设 `TOKMO_PREFILL_INSTANCES='{"http://p-a:8000":"p-a","123":"p-b"}'`。同实例的多个 DP Rank 共用实例名。
4. Dynamo KV 路由复用预处理结果。直连 PD 调用原生 `/v1/…/render`，默认使用可用 P，也可用 `TOKMO_PREFILL_RENDER_URL` 指向相同模型及模板的内网渲染服务。vLLM 可用独立 `launch render` 或在受保护的 P 上开启 `--enable-scale-out`。无需改引擎代码。

## 短 Profile

在只指向待测端点的隔离 Shim 上运行。三个参数依次为 Shim 根地址、模型名和 Router 根地址。鉴权可用 `SHIM_PROFILE_API_KEY`。

```sh
cargo run --locked --example prefill_profile -- \
  http://127.0.0.1:8000 kimi-k3.1-pro http://127.0.0.1:18001
```

工具核对 Rank，在两档并发（Rank 数 × 2、× 4）各发约 60 秒随机前缀的请求，最多输出 1 token。按 `(prompt_tokens - cached_tokens) 总和 ÷ 实际耗时 ÷ Rank 数` 输出较高一档吞吐供填入 JSON。两档相差超过 15% 时提示核对饱和度，测试阶段合计最长 180 秒。缺少缓存计数、请求失败或前后 Rank 不一致时不出建议。工具不会写配置。

## 边界与降级

- 启动及规则重载时查一次 `/workers`，按健康 P 地址及 `@rank` 去重，DCP8 的一个 P 计 1 个 Rank。返回 404 时从 `/metrics` 按已注册的 `(router_worker_id, dp_rank)` 统计 Prefill。扩缩容后重新加载规则，暂不定时刷新。
- UNC = 输入 token 数 − 该 Rank 最长连续命中前缀。校验 `device ≤ cpu_local ≤ cpu_share ≤ disk`，只减一次 `disk`。有 S/M 时优先命中最长的 Rank，跳过新策略的 429。仅 L/XL 时，在 `已有积压 / 吞吐 ≤ 阈值` 的 Rank 中按 `(已有积压 + 本次 UNC) / 吞吐` 选最短，全部超限才返回 429。
- 积压只覆盖当前 Router 进程参与策略的请求。派发前原子预占，按单 Rank 吞吐和经过时间扣减，Prefill 结束、失败或取消时释放。多 Router 共用 Rank 或有旁路流量时可能低估。Conductor 命中依赖事件完整性。若事件中断但仍返回合法的零命中，Router 无法从该数值识别异常。
- Rank 不一致、数据缺失、渲染或查询失败时回到原路由。单次查询超时 500 ms，并发查询上限 16。多模态、批量渲染和显式指定目标等不适用的请求沿用原行为。K31 新版在健康配对中轮询，保留 vLLM 短请求调度，不再运行旧 Router 分桶或旧预测 429。

## K31 按 1P1D 分组灰度

**先发兼容的 Shim，再按组切 Router。** 2026-12-21 核对过的基线为 61 热备、62 持 VIP。K31 现有地址 `192.168.17.89:19762` 经两台 Shim 的 DNAT 到 `192.168.17.92:19762`。两者是同一入口，不能用作两个分流地址。发布前按《Shim 生产更新手册》复核运行代号、开机选版和实际后端。

| 阶段 | 操作与验证 |
|---|---|
| Shim 蓝绿 | 88 构建回归，先更 61 并验热备，再在 62 用本次控制器并行启动受保护候选。先保留原 K31 路由，不配新准入。验 Chat、Messages、Responses 的 JSON/SSE、缓存、历史、媒体和账本。取得回执后切新 TCP，确认 `new_tcp == boot`、VIP、防护及 63 监控。旧连接自然排空，确认旧代不再向原 Router 派发。 |
| Router 隔离 | 在独立受保护端口启动两个 1P1D。建议 A 用旧版 P92→D93 并接 P92 的单组反馈，B 用新版 P57→D90。新旧保留各自的鉴权、Mooncake bootstrap、缓存空间和现有 P/D。核对各自 `/workers` 仅有一对且都健康，先直接验收候选。原 2P2D 保持可回切。 |
| 第一组 | 将 K31 的 `model_routes` 热切至两个独立地址，开启按请求分流，仅给 B 配 `shadow`。原 2P2D 只排空旧请求。核实无其他入口再给同一 P 派发、两组实际流量和积压合理后，将 B 逐步升到 `enforce` 的 10%、50%、100%。 |
| 第二组 | B 稳定后用另一个新版单组端口接替 A，先观测再执行。切换时把 A 的路由地址和策略键一起改，B 保持不变。 |
| 合回 2P2D | 启动单个新版 Router，按原顺序固定 P/D 配对。更新 K31 为该单地址和对应策略，去掉 `route_by_request`。单组排空后确认发现 2 个 P Rank，复测高命中选路、一忙一闲、两边均超限、配对故障与恢复，再放量。 |

下方是合并片段，端口及吞吐为示例。先给两端授权并验证 61、62 均可达，检查 `hot_backend_origins` 及防火墙。保留绑定的其他字段。显式的 `model_forwarding` 直接指定单地址，须单独核对。

```json
{
  "model_routes": {
    "kimi-k3.1-pro": ["http://192.168.17.92:20001", "http://192.168.17.92:20002"]
  },
  "backend_bindings": {
    "kimi-k3.1-pro": {
      "route_by_request": true,
      "prefill_admission": {
        "http://192.168.17.92:20002": {
          "hardware": "B300",
          "mode": "shadow",
          "enforce_percent": 10,
          "unc_tps_per_rank": 30000,
          "block_size": 16
        }
      }
    }
  }
}
```

- `route_by_request` 仅供 `router-contract`，使用 Shim 生成的请求 ID 将流量近似均分。双地址各约 50%，不保证 UNC 工作量相同。B 改成 `enforce` 后，10% 表示该端点可估算请求中约十分之一执行新策略。未选中的仍观测并计入本机积压。有有效会话标识时按租户、命名空间和会话固定策略组，否则按请求抽样。此开关与温度采样无关。
- 每次先核对备份及散列，离线执行 `--check-primary-standby`，61 另验 `--standby-ready`。先备后主原子替换，按手册同步 62 的 `release.json` 规则摘要和持久化发布源。检查 `/shim_health` 的 `rules_error`、`hot_backend_generation`、PID 和两端实际请求。
- 每档对比两组请求量、UNC 量、高命中 TTFT、长请求排队、预测和实际 429、5xx、断流及 P/D 传输。新 Router 用 `vllm_router_prefill_admission_total` 区分决策。出现 S/M 预测拒绝、配对错误、异常降级、TTFT 或错误率持续恶化时停止放量。
- **回退时**，调到 `shadow` 或 `enforce_percent: 0` 只停新决策，仍需渲染与查询。设 `off` 可一并停查询。新版不含旧 60 秒保护。单组只有一个 P 可选，会出现另一组空闲、本组超限的情况，按请求分流也不会自动剔除失效的 Router。故障时原子恢复已验证的旧 2P2D 路由和规则，排空候选，不重放在途请求。若涉及 Shim 二进制，按手册单独回滚 62 选版并复核监控和热备。
