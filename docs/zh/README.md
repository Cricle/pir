# pir 文档

pir 是 `pi` 编程智能体的 Rust 重实现。这是中文手册，英文版在 [`../`](../)。

手册按「你接下来要做的事」排序。每一层只假设你读过上面几层，所以任务一被覆盖
就可以停下——前三层已经够日常使用。

## 1. 先跑起来

装上它、认识这唯一一个二进制的全部入口、看终端界面能做什么。

| 页面 | 内容 |
|---|---|
| [getting-started.md](getting-started.md) | 安装、首次运行、认证、常见流程、文件位置 |
| [cli.md](cli.md) | 全部子命令、全局参数与退出码 |
| [tui.md](tui.md) | 终端界面、快捷键、主题 |

## 2. 会话与长任务

进程结束之后还剩下的东西：会话文件、检查点、后台任务、持久任务，以及把长任务
委派给 worker 的模式。

| 页面 | 内容 |
|---|---|
| [sessions-and-jobs.md](sessions-and-jobs.md) | 会话、检查点、后台任务、持久任务 |
| [foreman.md](foreman.md) | 任务分道、委派、审批、worktree、`--check` |

## 3. 配置它

每一个开关、每一个变量，以及模型是如何被解析出来的。

| 页面 | 内容 |
|---|---|
| [settings.md](settings.md) | 68 个 `settings.json` 键与性能预设 |
| [environment-variables.md](environment-variables.md) | 全部 `PI_*` / `PIR_*` 变量 |
| [providers.md](providers.md) | 模型解析、`models.json`、适配器、凭据、虚拟模型 |

## 4. 扩展它

不改源码就加行为：JS/TS 模块、钩子、MCP 服务、技能，以及已经编译进来的 builtin。

| 页面 | 内容 |
|---|---|
| [extensions.md](extensions.md) | JS/TS 扩展、`pi`/`ctx` API、Code Mode、资源限制 |
| [hooks.md](../hooks.md) | 全部钩子/事件：两个面、载荷、派发预算、机器校验矩阵（英文，暂无中文版） |
| [mcp.md](mcp.md) | MCP 配置、`pir mcp`、内置 `sd` 服务、工具暴露 |
| [customization.md](customization.md) | 技能、提示词模板、包 |
| [builtins.md](builtins.md) | 每个 builtin 及其 cargo feature，以及模式族（`mode`、`foreman`、`plan`） |

## 5. 嵌入它

把这个 crate 当库用，或者直接在持久化内核上构建。

| 页面 | 内容 |
|---|---|
| [sdk.md](sdk.md) | Rust SDK：Builder、事件、嵌入、打包 |
| [architecture.md](architecture.md) | 工作区 crate、feature 图、测试路径 |
| [crate-extraction.md](crate-extraction.md) | 为何抽取 `pir-session`、压缩/session 的 feature 限制 |
| [durable-spec.md](durable-spec.md) | 持久化内核：记录、存储、任务 |

## 6. 带到手机上

跑一个中继、配一台设备、用 PWA 驱动会话。

| 页面 | 内容 |
|---|---|
| [phone.md](phone.md) | 中继部署、设备配对、`/phone-*` 命令、PWA |
| [remote.md](remote.md) | RPC、server/client、安全模型、线协议 |

## 7. 看证据

真网关上一次真实运行到底产出了什么：产物、成本、缓存命中率、屏幕，以及能复现
它们的 harness。

| 页面 | 内容 |
|---|---|
| [field-verification.md](field-verification.md) | 实战战役：准确率、token 成本、缓存曲线、UI 逐帧、质量 A/B |

## 项目

| 页面 | 内容 |
|---|---|
| [`../../README.md`](../../README.md) | 安装、状态、发布门禁、安全摘要 |
| [`../../RESULTS.md`](../../RESULTS.md) | 当前状态、门禁、性能、遗留项 |
| [`../../MAPPING.md`](../../MAPPING.md) | 逐模块 TS → Rust 移植映射 |
| [`../../UPDATING.md`](../../UPDATING.md) | 吸收一次上游新版本的流程 |
| [`../archive/README.md`](../archive/README.md) | 历史计划、审计与被合并的旧页 |
| [`../archive/upstream-drift-status-v1.8.md`](../archive/upstream-drift-status-v1.8.md) | `v1.5.2..v1.8.0` 的逐提交审计（历史，英文） |

英文版是权威版本。中文页不存在时，站点回退显示英文；[`hooks.md`](../hooks.md)
是刻意只保留英文的页面（它的事件矩阵由机器校验，翻译只会让它更快腐烂）。

## 维护文档

在仓库根运行 `python -I scripts/check_docs.py`。它会检查相对链接与锚点、每个
`settings.json` 键与 `PI_*`/`PIR_*` 变量是否都有文档、协议版本、目录计数、CLI
子命令覆盖，以及中文树是否与英文树拥有同样的页面、导航行与章节。归档页是历史
材料，不检查准确性。

新增一页的做法：建 `docs/<name>.md` **并且**建 `docs/zh/<name>.md`，两边用相同
的 `##` 标题；在**两个**索引里各自加到所属层级的那张表；然后跑校验。站点导航
就是从这份文件解析出来的，所以没在这里被链接的页面，侧边栏也显示不出来——
`python -I scripts/check_site.py` 会重放那个解析器并打印它推出的层级，若首页的
文档入口区块列出的是另一套，它会失败。