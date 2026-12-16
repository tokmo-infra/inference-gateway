# Shim 内网切流和滚动维护

适用范围：启用 Rust 主备模式的 Shim。62 继续持有公网 VIP；现有连接、会话权威存储和媒体 Worker 不随网关版本切换迁移。61 可部署单独的内网 Chat 灰度候选。

## 模型后端换 IP 或端口

1. 首次部署支持此功能的版本时，在主备拓扑中设置 `"allow_hot_backend_origins": true`。原有 `direct_backend_origins` 保留，继续支持已审定的静态目标。由授权运维维护规则文件；文件和父目录须由 root 控制，规则文件须为普通文件，不允许软链接。给 Shim 账号只读权限。
2. 每次切流只发布一份规则快照，同时修改 `model_routes` 和热授权。比如允许模型 `example-chat` 访问 `http://10.20.30.40:31600` 时，在规则文件加入下列对象并把相同地址写入该模型路由。调用方没有提交目标地址的接口。

```json
"hot_backend_origins": {
  "generation": 2,
  "models": {
    "example-chat": ["http://10.20.30.40:31600"]
  }
}
```

3. 用同目录临时文件写完并校验，再原子替换规则文件。约 2 秒后看本机管理口 `/shim_health` 的 `hot_backend_generation`、实际路由和 PID，发新请求验证。被拒绝的改动保留上一份快照；已经派发的请求和 SSE 继续跑原后端。回切也发布一份完整快照，使用新的 generation 便于对账；generation 用于观测版本变化，更新时仍需协调并发写入。

热授权只接受精确的 RFC1918 IPv4 地址、显式端口和 HTTP(S) 协议；逐模型授权，不接受域名、路径、凭据或目标池里的未授权成员。VIP、主备节点、已声明其他接口和当前本机地址不能作为热授权目标。外层防火墙和后端网络仍需允许该连接；此功能不写系统防火墙。

## 让 61 参与升级

在 61 以独立配置运行 `maintenance-canary`。拓扑的 `maintenance_canary` 声明唯一的内网监听地址、实际 TCP 来源、专用调用方及绑定。这一进程只监听 61 私网地址上的 TLS 和本机管理口；不持 VIP、不作为 Keepalived 接管资格。任何本机获得 VIP 的情况都会使候选关闭准入并排空。

```json
"maintenance_canary": {
  "address": "10.20.30.61",
  "source": "10.20.30.70",
  "model": "example-chat",
  "caller": "upgrade-canary",
  "binding_profile": "profile-verified",
  "binding_version": "1",
  "binding_namespace": "maintenance"
}
```

用现有 `--check-primary-standby` 和 `--primary-standby` 检查并启动，设置节点 `A1/61`、模式 `maintenance-canary`，并使用独立端口、服务和账本。只配置一个受审查的 Dynamo Chat 绑定、独立调用方令牌、与内网名称匹配的 TLS 证书；在防火墙中也限制此来源。关闭 Responses 历史、媒体和失败正文归档；不挂载原历史权限文件。专用凭据只服务一个原始租户；入口不可用该凭据合并多个客户的请求，否则它们会共享后端缓存分区和用量身份。信任的入口可以把该租户明确符合条件的**新请求**导向 61：只允许文本消息、显式输出上限、可选流式及 `store:false`。Responses、媒体、工具和其他请求仍由现网入口处理。发往 61 的生成请求若状态不明，先核对执行结果，避免重复生成。

先在 61 验证新版，可把这部分无状态流量先交给它，再在 62 用现有新连接选择器切换主入口的版本。这个方案不移动现有 TCP、不替 62 的状态服务接管，也不允许关闭 62 后仍承诺公网上全链路可用。回退时先停止向灰度入口派新请求，已有流在原进程跑完；其他入口不变。
