# inference-gateway · 推理网关

维护对外推理网关和 shim。开发完成后，以固定版本向 `tokmo/prod-config` 提交上线申请。

## 放入的内容

- Chat Completions、Messages、Responses 协议转换、模型名规范化。
- 流式、工具调用、取消传播、usage 和错误处理。
- 跨模型/引擎选路、负载均衡、缓存亲和算法及配置 schema。
- 网关构建文件、单元测试和组件测试。

## 与其他仓库的边界

运行参数模板及候选值在 `model-runtime-config`；跨协议黑盒回归在 `inference-tests`；引擎内部 GPU 调度、KV、PD 执行实现及引擎镜像构建在 `inference-engine`。

生产 IP、实际节点权重、切流比例及启用版本由 `prod-config` 唯一维护。网关代码不硬编码生产地址，仓库不保存 token、密码、私钥或客户原始请求。

## 发布

固定源码 commit，完成组件测试和跨协议回归，将版本、测试结果、目标机器、验收及回滚方案提交到 `prod-config` 的发布 PR。按现有生产审批和上线流程执行；开发仓合并不会自动部署生产。

2026-12-04：由原私有空仓 `model-gateway` 原地改名，仓库 ID 8 保持。本次只初始化职责说明，现有生产代码尚未迁入，自动构建/部署流水线尚未建立。

AI 署名：OpenAI Codex（按 wynn 授权初始化）。

## 2026-12-05 正式代码版本

`main` 保存仓库职责与组件目录；实现以 `production/<组件>` 长期分支保存原始 Git 历史，每次验收用 `prod/<组件>/YYYYMMDD` 固定标签。每个实现分支可独立 checkout 和构建，不能把组件分支相互合并。

| 组件 | 生产分支 | 固定标签 | 来源提交 | GitHub |
| --- | --- | --- | --- | --- |
| Shim | `production/shim` | `prod/shim/20261205` | `72c0214c051c3ea490eecd027c20c8b186936ddc` | https://github.com/tokmo-infra/inference-gateway/tree/main |
| Router | `production/tokmo-vllm-router` | `prod/router/20261205` | `621b7304a5b5454d6c2978d448b7e1c3a70bacba` | https://github.com/tokmo-infra/router/tree/tokmo-vllm-router |

本次源码与 GitHub 保持同一提交 SHA。参数模板见 `model-runtime-config` 的 `prod/runtime/20261205`，跨组件验收见 `inference-tests` 的 `prod/tests/20261205`。本次按用户要求不向 `prod-config` 推送，正式节点绑定、二进制摘要、部署和回滚回执保存在本机 K31/DS 生产交付目录。没有将本次二进制挂载部署描述成新 Zot 镜像发布。
