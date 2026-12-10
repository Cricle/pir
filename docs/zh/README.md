# pir 文档

pir 是 `pi` 编程智能体的 Rust 重实现。这是中文手册，英文版在 [`../`](../)。
大多数页面有中文对应；少数页面目前只有英文版（例如 `hooks.md`，其事件矩阵与
机器校验内容更新频繁），这种情况下中文读者直接阅读英文页。`python -I
scripts/check_docs.py` 会校验每个成对页面的导航行仍然一致，所以中文导航不会悄悄
少掉一页。

## 从这里开始

| 页面 | 内容 |
|---|---|
| [getting-started.md](getting-started.md) | 安装、首次运行、认证、常见流程、文件位置 |
| [cli.md](cli.md) | 全部子命令、全局参数与退出码 |
| [sessions-and-jobs.md](sessions-and-jobs.md) | 会话、检查点、后台任务、持久任务 |

## 使用指南

| 页面 | 内容 |
|---|---|
| [providers.md](providers.md) | 模型解析、`models.json`、适配器、凭据、虚拟模型 |
| [extensions.md](extensions.md) | JS/TS 扩展、`pi`/`ctx` API、Code Mode、资源限制 |
| [hooks.md](../hooks.md) | 全部钩子/事件：两个面、载荷、派发预算、机器校验矩阵（英文，暂无中文版） |
| [customization.md](customization.md) | 技能、提示词模板、包 |
| [builtins.md](builtins.md) | 每个 builtin 及其 cargo feature，以及模式族（`mode`、`foreman`、`plan`） |
| [mcp.md](mcp.md) | MCP 配置、`pir mcp`、内置 `sd` 服务、工具暴露 |
| [remote.md](remote.md) | RPC、server/client、安全模型、手机中继 |
| [foreman.md](foreman.md) | 任务分道、委派、审批、worktree、`--check` |
| [tui.md](tui.md) | 终端界面、快捷键、主题 |

## 参考

| 页面 | 内容 |
|---|---|
| [settings.md](settings.md) | 68 个 `settings.json` 键与性能预设 |
| [environment-variables.md](environment-variables.md) | 全部 `PI_*` / `PIR_*` 变量 |
| [architecture.md](architecture.md) | 工作区 crate、feature 图、测试路径 |
| [durable-spec.md](durable-spec.md) | 持久化内核：记录、存储、任务 |
| [sdk.md](sdk.md) | Rust SDK：Builder、事件、嵌入、打包 |

## 项目

| 页面 | 内容 |
|---|---|
| [`../../README.md`](../../README.md) | 安装、状态、发布门禁、安全摘要 |
| [`../../RESULTS.md`](../../RESULTS.md) | 当前状态、门禁、性能、遗留项 |
| [`../../MAPPING.md`](../../MAPPING.md) | 逐模块 TS → Rust 移植映射 |
| [`../../UPDATING.md`](../../UPDATING.md) | 吸收一次上游新版本的流程 |
| [`../archive/README.md`](../archive/README.md) | 历史计划、审计与被合并的旧页 |
| [`../archive/upstream-drift-status-v1.8.md`](../archive/upstream-drift-status-v1.8.md) | `v1.5.2..v1.8.0` 的逐提交审计（历史，英文） |

## 维护文档

在仓库根运行 `python -I scripts/check_docs.py`。它会检查相对链接、每个
`settings.json` 键与 `PI_*`/`PIR_*` 变量是否都有文档、协议版本、目录计数、
CLI 子命令覆盖，以及中英文成对页面的导航行是否一致。归档页是历史材料，不检查准确性。
