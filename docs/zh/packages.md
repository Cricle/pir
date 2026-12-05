# Packages

`pir install <source>` 安装一个 extension package 并将其记录到 settings 中；这些条目在每次
启动时被消费（对应上游 `DefaultPackageManager.resolve()` + `collectPackageResources`）。

## 来源

- `npm:<name>[@version]` —— 使用配置的 `npmCommand` 安装到 `<agentDir>/npm/node_modules/<name>`
  （项目作用域：`<cwd>/.pi/npm/...`）。
- `git@host:path` / `https://host/path.git` / `git:host/path` —— 克隆到 `<agentDir>/git/<host>/<path>`
  （项目作用域：`<cwd>/.pi/git/...`）。
- 本地目录路径（相对于作用域基准目录记录）。

## 作用域

用户作用域写入 `~/.pi/agent/settings.json`；项目作用域写入 `<cwd>/.pi/settings.json`（受 trust 门控）。
按来源标识比较时，项目条目优先于全局条目。`pir list` 显示两者；`pir remove <source>` 删除条目
及副本；`pir update [source]` 重新克隆/刷新。

## Package 贡献的内容

启动时，会对每个已记录 package 的安装目录进行扫描，查找：

1. `package.json` 中的 `"pi"` manifest：
   ```json
   { "pi": { "extensions": ["ext/*.ts"], "skills": ["skills/"], "prompts": ["prompts/"], "themes": ["theme.json"] } }
   ```
   路径/glob 相对于 package 根目录（`*` 匹配单段，`**` 跨段）。
2. 否则使用约定目录：`extensions/`、`skills/`、`prompts/`（递归 `*.md`）、`themes/`
   （递归 `*.json`）。

优先级：package 贡献的资源低于 settings/自动路径，高于 builtin；CLI 的 `-e`/`--skill`
路径仍然最优先。缺失的安装会被跳过并记录一行日志（运行 `pir install`）。Package extension 在
QuickJS 下运行——依赖 Node 内置模块（`node:fs` 等）的 package 无法加载，会以警告形式报告，绝不会
阻塞启动。

## 虚拟 SDK 模块

导入 pi SDK 的 package 会解析到内置 shim——无需复制 `node_modules`：

- `@earendil-works/pi-coding-agent`、`@earendil-works/pi-agent-core`、`@earendil-works/pi-tui`、
  `@earendil-works/pi-ai` —— 为 QuickJS 运行时移植的 SDK 接口面。
- `@earendil-works/pi-codemode`（子路径 `/declarations`、`/source`、`/worker`、`/portable`、`/cloudflare`）——
  declarations/renderers 已移植；沙箱 `execute()`/`start()` 路由到宿主的原生 QuickJS 沙箱。
- `@earendil-works/pi-env` —— 基于内置 protocol-v1 daemon（`pir env-daemon`）的 env 客户端：
  `Connection`、`RemoteExecutionEnv`、`RemoteWatcher`、终端辅助函数，以及 SSH 部署（系统 `ssh`）。其
  `ok`/`err`/`FileError`/`ExecutionError`/`StreamDecoder` 来自 `@earendil-works/pi-durable/env`。
- `@earendil-works/pi-durable` —— durable SDK 的薄接口层。**真实**的子路径：`/tools`
  （read/write/edit/bash/powershell 工厂）、`/env` + `/env/node`（`ExecutionEnv`、`NodeExecutionEnv`）、
  `/tool-search`、`/codemode`（基于宿主沙箱的 tool/extension）、`/storage/memory`、`/storage/jsonl`
  （+`/node`）、`/storage/sqlite`（+`/node`，基于 `node:sqlite`），以及根入口的真实部分
  （`defineTool`/`defineExtension`/`section`/`wrapTool`、`defineDoc`/`defineDocFamily`、entry/error 值、
  `createSession`、`MemoryStorage`）。**会抛出**（`<api> is not supported by the pir extension runtime`，
  `ERR_NOT_SUPPORTED`）：根级 `Harness`/`createRegistry`/`watchEvents`、`/images`、`/images/node`、
  `/images/cloudflare`、`/testing`、`/storage/sqlite/cloudflare`。它自身不需要 `node_modules`。

这些 package 中运行时不受支持的部分遵循三级纪律：名称存在，调用会抛出带 `code` 的
`<api> is not supported by the pir extension runtime`。
