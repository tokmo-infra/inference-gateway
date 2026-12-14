# Chat 文本审核：按业务模型热更新

将以下字段合并进 SHIM_RULES_PATH 指向的 JSON。示例用于与执行器同机的独立测试实例；生产主备模式不能使用回环地址。

```json
{
  "moderation_routes": {
    "deepseek-v4.1-flash-1017": {
      "origin": "http://127.0.0.1:23881",
      "model": "shieldstral-3b",
      "aliases": ["omni-moderation-latest"]
    }
  }
}
```

- 字典的键就是名单。model_alias 按解析后的规范名匹配；model_forwarding 新发布的名字必须单独列入。缺省或空字典不开放。上例只开放 DS；客户端可传审核模型名或配置的别名。别名只映射到本地 Shieldstral，不代表调用第三方服务。
- origin 只接受内网 IPv4 和端口，路径固定为 /v1/chat/completions。执行器需兼容 Shieldstral 对固定安全策略的单 token yes/no 分类。客户端的认证头、路由和采样参数不会转交审核器。
- 生产部署先准备仅允许 Shim 访问的审核监听器。主备模式使用已批准地址，或按对应业务 binding 把审核地址加入现有 hot_backend_origins.models 并递增 generation，保留已有 Router 地址。若审批在独立 forwarding 文件中，先增加审批、再切路由、最后移除旧审批。不要把审核地址加入业务 model_routes。
- 在每个副本同目录写临时文件、保持原权限和所有者、原子 rename。约每 2 秒检查一次；无效更新保留旧快照。请求两次审核用同一快照。删除键即可关闭该业务模型的审核能力。合法但不可达的地址会令显式审核请求返回 503，切换前先验证服务。

## 调用与验收

POST /v1/chat/completions：

```json
{"model":"deepseek-v4.1-flash","messages":[{"role":"user","content":"请给出一条反诈提示。"}],"moderation":{"model":"omni-moderation-latest","policy":{"input":{"mode":"block"},"output":{"mode":"block"}}},"stream":true,"stream_options":{"include_usage":true}}
```

省略 policy 也检查输入和输出。仅支持单一候选的纯文本 Chat，不支持工具、媒体或 logprobs。单次审核文档最多 30,000 字节（含角色和换行），不截断；超长输入 400，无法审完的输出不发送。每进程最多并发 64 次审核，单次超时 8 秒。未传 moderation 的普通请求保持原路径和流式行为。

输入被拦时不调用业务模型，返回 200、拒答正文、finish_reason=content_filter，业务用量为零。输出被拦时保留实际业务用量，替换整个回复。审核流式请求等待完整输出审完再发 SSE 和 [DONE]，因此首包会变慢。未授权模型或策略返回 400；审核服务离线或结果不明确返回 503。
