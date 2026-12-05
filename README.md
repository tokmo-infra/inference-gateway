# inference-gateway · Shim / Router / Dynamo

按 2026-12-05 用户最新明确的职责，本仓统一保存 Shim、Router、Dynamo 实现和各自构建/组件测试；inference-engine 保存镜像构建相关内容，model-runtime-config 保存模型参数。只向这三个内网仓库提交。本次不向 inference-tests 或 prod-config 推送；验收与正式节点配置保留本机生产目录。

main 是组件目录；production/<组件> 长期分支保留独立源项目的 Git 历史，每次验收使用 prod/<组件>/YYYYMMDD 标签。组件分支独立 checkout，不能相互合并。源码与 GitHub 保持同一提交 SHA。

| 组件 | 生产分支 | 固定标签 | 提交 |
| --- | --- | --- | --- |
| Shim | production/shim | prod/shim/20261205 | 72c0214c051c3ea490eecd027c20c8b186936ddc |
| Router | production/tokmo-vllm-router | prod/router/20261205 | 621b7304a5b5454d6c2978d448b7e1c3a70bacba |
| Dynamo | production/tokmo-dynamo | prod/dynamo/20261205 | c3341d9fc10b3e3c3b755ecd243e58e0a5ea87c7 |

GitHub 对应 Shim main、Router tokmo-vllm-router、Dynamo tokmo-dynamo。参数模板见 model-runtime-config 当前 main；镜像构建输入和现役镜像摘要见 inference-engine 当前 main。本次是既有基础镜像加固定二进制的部署，没有新 Zot 镜像发布。
