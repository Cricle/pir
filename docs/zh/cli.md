# CLI 参考

不带子命令的 `pir` 会启动交互式 TUI。其他任何内容都是子命令或全局参数。
由 clap 在 `crates/pir-core/src/coding_agent/cli.rs` 中解析；每个命令的主体
位于 `src/main_cli/`。

```bash
pir                          # interactive TUI agent
pir print "<prompt>"         # non-interactive single run
pir print --mode json "<p>"  # JSONL event stream
pir -p "<prompt>"            # --print shorthand; `-p a -p b` runs a then b
```

## 一览

| 命令 | 用途 |
|---|---|
| [`interactive`](#interactive) | 显式写出的 TUI |
| [`print`](#print) | 一次非交互式运行 |
| [`task`](#task) | 持久化多阶段目标 |
| [`rpc`](#rpc-与-server) | 基于 stdio 的 JSON Lines RPC |
| [`server` / `client`](#rpc-与-server) | 远程 session 服务器及其客户端 |
| [`auth`](#auth) | provider 登录、登出、状态 |
| [`models`](#models-与-session) | 解析后的模型注册表 |
| [`session` / `sessions`](#models-与-session) | session 存储状态与清理 |
| [`jobs`](#jobs) | 脱离式后台任务 |
| [`checkpoint`](#checkpoint) | 按 session 的文件 checkpoint |
| [`foreman`](#foreman) | 脱离式 foreman 运行与审批 |
| [`mcp`](#mcp) | MCP 服务器管理 |
| [`install` / `remove` / `list` / `update` / `config`](#包管理) | 包管理 |
| [`grep` / `sed`](#grep-与-sed) | 原生 grep 与 sed |
| `version` | 打印版本信息 |

## 退出码

三个值，含义各不相同：

| 退出码 | 含义 |
|---|---|
| `0` | 运行正常结束 |
| `1` | 请求本身失败 —— 终态错误、最终回答被截断，或宿主不得不放弃的后台工具调用 |
| `3` | 运行完成，但 `--check` 门禁结果为 UNVERIFIED |

`3` 只来自 `pir print`，且是在 `1` 之后判定的：失败的运行优先于仅仅“完成但未证明”的运行，因此
失败永远不会被报成 `3`。以 `3` 退出时，stdout 上的回答是模型的声明，而不是已验证的结果 ——
这就是 stderr 上一行说明指出失败之处的原因。

`--mode json` 保持自己的约定：退出码 `0`，中止帧与错误帧随事件流就地传递。

## Interactive

显式写出的交互式 TUI。当 stdin/stdout 是 TTY 时，裸 `pir` 会进入同一模式；
该子命令是为无法依赖这一推断的调用方而存在的。需要 `tui` feature。

## Print

非交互式运行。

- 每个位置参数 prompt 各自成为独立的一轮，按顺序执行。
- prompt 中的 `@file` 会作为文件引用读取。
- 省略 prompt 或传入 `-` 时读取 stdin。
- `--mode json` 把 stdout 切换到 JSONL 事件流；默认的 `text` 模式把最终回答作为纯文本输出。

## Task

`pir task <OBJECTIVE>` 是持久化的多阶段运行：

- 每个阶段重复一次 `--phase NAME=INSTRUCTION`。
- `--budget-turns` / `--budget-tokens` 设置任务范围的预算。
- 声明的校验命令重复 `--check`。
- `--task-store` 选择存储；`--task-id` 恢复先前的任务。
- `--json` 输出 JSON 摘要而不是文本。

需要 `durable` 与 `session` 两个 feature（都包含在 `full` 中）。

声明的 checks 在最后一个阶段之后按顺序、fail-fast 运行。最后一个阶段的 prompt 会列出它们，
以便模型自我验证；失败的 check 会得到一次修复轮次，之后才被记录为失败。

任务的轮次/token 预算优先于所选 performance profile 的隐式上限 —— 更小的显式 profile 上限仍会被保留。

**恢复。** 被取消的阶段是 `PhaseStatus::Cancelled`，而不是 provider 失败，且被中断的阶段仍处于待偿
状态：杀死进程（Ctrl+C、`SIGTERM`）会留下可通过 `--task-id` 恢复的记录。显式调度器 `abort()`
则以另一种方式收尾为 `Terminal/Aborted`，并把它的 checkpoint 保留为只读记录，因此之后的
`--task-id` 会报告该终态，而不是重跑阶段。

被崩溃循环防护停下的任务（默认 5 次无进展重启）不会自行推进：`--task-id ID --retry` 会清除计数并
再次运行它。

`--task-id` 会拒绝新的 objective，也会拒绝 `--check`；恢复前会检查 transcript 身份。无上限的剩余
预算在文本中打印为 `unlimited`，在 JSON 中为 `null`。

除非使用 `--no-extensions` / `--no-mcp`，TaskHost 会加载 extensions 与 MCP，应用环境自带的和自定义的
`--skill` / `--prompt-template` 资源以及 `--append-system-prompt`，并将 `--tools` 解析到最终合并
后的注册表。它会在 checkpoint 中记录一个建议性的 `lane` 标签 —— 仅为元数据，没有 mode-plugin
lane。见 [durable-spec.md](durable-spec.md)。

## RPC 与 server

`rpc` 在 stdin/stdout 上讲 JSON Lines RPC（[remote.md](remote.md#rpc)）。

`server` 是远程 session 服务器。它需要 `PIR_SERVER_AUTH_TOKEN`；`--unix <path>` 绑定 Unix
socket，`--allow-unauthenticated` 仅是本地开发用的逃生口（[remote.md](remote.md#安全模型)）。

`client` 连接远程服务器并打印其 session 数量。

## Auth

未配置任何内容时，`auth` 显示三选项选择器：订阅登录、环境变量 key、或完整状态。否则打印与 `status`
相同的按 provider 报告。

子命令：`status`、`login <provider>`、`logout <provider>`、`check`、`print-api-key`
（[providers.md](providers.md)）。

## Models 与 session

`models` 用 `list` 打印解析后的注册表，或打印已配置的模型。

`session` 打印 session 存储状态。

`sessions prune` 删除超出保留边界的 session：`--dry-run`、`--max-age-days`、
`--max-sessions`、`--max-bytes`、`--all`、`--json`。

清理对仍被引用的内容刻意保守：

- 被 `.task-session-path` 引用的 transcript 会按 path 作用域跳过（相对值以指针自身目录为基准解析），
  且不消耗保留边界。
- durable task-store 根（`.task.lock` / `main.jsonl`）会被整体跳过，其下的
  `main.jsonl` / `ids.jsonl` 和任务 transcript 亦如此。
- 删除 transcript 会移除其 `.checkpoints` / `.mode.json` / `.checks.json` / `.lane.json` /
  `.attempts.json` 附属文件和写入锁。
- `--json` 会在 `errors` 中报告真正的失败，在 `notices` 中报告被跳过或无用的文件。

## Jobs

`pir jobs` 是 pir 原生的 —— 上游没有 `jobs` 命令。子命令：`start`、`list`、`status`、
`wait`、`log`、`reap`、`kill`、`clean`。

每个 job 位于 `<agent-dir>/jobs/<job-id>/`，包含一个 `meta.json` 和一个上限 256 MiB 的
`output.log`，由脱离式 supervisor 写入。`start` 接受 `--cwd <dir>` 与 `--shell <path>`
（需要 `-c` 形式的 shell），命令必须放在 `--` 之后。

`wait` 在 job 到达终态时退出 `0`，在 `--timeout` 先到期时退出 `1`。两种情况下状态报告都留在
stdout 上，因此 `pir jobs wait ID && next` 只在 job 真正结束后才继续。

## Checkpoint

按 session 的文件 checkpoint：`list`、`restore`。

## Foreman

脱离式 foreman 运行与审批：`run`、`status`、`logs`、`abort`、`approve`、`deny`、
`resume`、`clean`（[foreman.md](foreman.md)）。

## MCP

MCP 服务器管理：`add`、`remove`、`check`、`login`、`logout`（[mcp.md](mcp.md)）。

## 包管理

`install` / `remove` / `uninstall` 接受一个包来源 —— git URL、`npm:<name>` 或本地路径。
`-l` / `--local` 写入项目 settings 而不是用户 settings（[customization.md](customization.md#包)）。

`list` 列出用户和项目 settings 中已安装的包。`update` 刷新它们：`--models`、
`--extensions`、`--all`、`--self`、`--force`。

`config` 是包与资源列表（`--json`），带 `--enable` / `--disable KIND:PATTERN` 和
`--source`。

## Grep 与 sed

原生 `grep` 与 `sed`。不支持的语法会以原始 argv exec 系统工具；`--no-fallback` 或
`PIR_NATIVE_FALLBACK=0` 可禁用该回退。

## 全局参数

每个子命令都接受（`global = true`）。

### Session 选择

| 参数 | 作用 |
|---|---|
| `-c`, `--continue` | 继续最近的 session |
| `-r`, `--resume` | 恢复选择器 |
| `--session <id\|path>` | 打开指定的 session |
| `--session-id <uuid>` | 打开精确的 id |
| `--fork <id\|path>` | 分叉一个 session |
| `--no-session` | 临时：不持久化任何内容 |
| `--session-dir <dir>` | 覆盖 session 根目录 |
| `--name <NAME>` | session 名称 |
| `--no-context-files` | 跳过 AGENTS.md / CLAUDE.md |

### 模型与 prompt

| 参数 | 作用 |
|---|---|
| `--provider <NAME>` / `--model <PATTERN>` | 选择 provider / 模型 |
| `--models <pattern>` | 模型范围（settings 的 `enabledModels`） |
| `--list-models [search]` | 列出解析后的注册表，可按模糊过滤 |
| `--api-key <key>` | 显式凭据 |
| `--thinking <LEVEL>` | 思考级别 |
| `--system-prompt <TEXT>` / `--append-system-prompt <TEXT>` | 覆盖 / 追加系统提示 |
| `--perf-profile <name>` | `balanced`（默认）或 `efficient`（[settings.md](settings.md#性能预设)） |
| `--check <CMD>` | 一条运行必须真正执行的校验命令 —— 退出 0，且在最后一次编辑之后 —— 才能声明完成。可重复，按字面匹配。随普通 session 持久化。对 `pir task` 而言，checks 存放在 durable checkpoint 中，且 `--check` 不能与 `--task-id` 组合（[foreman.md](foreman.md)） |

### 工具与扩展

| 参数 | 作用 |
|---|---|
| `--tools <TOOLS>` / `--exclude-tools <TOOLS>` | 显式的工具选择 / 排除 |
| `--no-tools` / `--no-builtin-tools` | 丢弃全部工具 / 只保留内建工具 |
| `-e`, `--extension <PATH>` | 加载 JS/TS 扩展（可重复） |
| `--no-extensions`（别名 `--ne`） | 跳过发现 |
| `--only-builtin` | 只加载 Rust 内建（不扫描 settings/包，不启用 QuickJS/SWC） |
| `--no-mcp` | 跳过 MCP 服务器 |
| `--help-extensions` | 加载扩展并列出它们注册的参数 |

没有任何选择参数时，运行只声明上游 pi 的四个工具——`read`、`bash`、`edit`、
`write`——且不加载任何 builtin 扩展。其余能力都需显式开启：`-e builtin:<名称>`
加载一个 builtin（如 `-e builtin:todo` 或 `-e builtin:mode`），`--tools <名称>`
选择工具并自动带上注册它的 builtin（`--tools todo`），`--exclude-tools` 从默认
四个中减去。

`--help` 从不执行扩展代码；只有 `--help-extensions` 会加载它们。

### 资源

| 参数 | 作用 |
|---|---|
| `--skill <PATH>` / `--no-skills` | 技能路径 / 关闭发现（[customization.md](customization.md#技能)） |
| `--prompt-template <PATH>` / `--no-prompt-templates` | prompt 模板（[customization.md](customization.md#提示词模板)） |
| `--theme <PATH>` / `--use-theme <NAME>` / `--no-themes` | 主题（[tui.md](tui.md#主题)） |
| `--mode <MODE>` | 运行/输出宿主：`text`（默认 print）、`json`（JSONL 事件流）或 `rpc` |
| `--tui-mode <MODE>` | TUI 布局模式 |

`--mode` 选择的是宿主，不是智能体模式。Foreman、plan 和 normal 是 TUI 的 `/mode` 命令，
不是该参数的取值。

### 信任、输出与杂项

| 参数 | 作用 |
|---|---|
| `-a`, `--approve` | 本次运行信任项目本地文件 |
| `-na`, `--no-approve` | 本次运行忽略项目本地文件 |
| `--export <...>` | 把 session 渲染为 HTML |
| `--offline` | 禁用启动时的网络操作（等同于 `PI_OFFLINE=1`） |
| `--verbose` | 详细日志 |

## `pir image`

根据提示词生成图片，或查看目录中的图片模型。凭据走常规链路（`auth.json`，然后是提供方的环境变量）；除此之外不读取代理目录。

```text
pir image models
pir image generate --prompt "a koi pond" --out koi.png
pir image generate --prompt "a koi pond" --model google/imagen-4.0-generate-001
```

| 参数 | 作用 |
|---|---|
| `--prompt <TEXT>` | 要画什么（`generate` 必填） |
| `-o`, `--out <PATH>` | 输出文件。省略时为 `image-<unix-millis>.<ext>`，扩展名跟随返回的 MIME 类型。`--n > 1` 时按主干命名（`out-1.png`、`out-2.png`） |
| `--model <provider/id>` | 目录中的图片模型，优先于 `PIR_IMAGE_MODEL` |
| `--size <WxH>` | 像素尺寸；只接受宽高比的提供方会做换算 |
| `--n <COUNT>` | 生成几张，每张写一个文件 |
| `--quality` / `--background` / `--negative` / `--seed` | 提供方参数，在其 API 支持时转发 |
| `--dry-run` | 打印解析后的提供方、模型、base URL 与参数后退出，**不发请求**（离线检查配置） |

进度写入 stderr；写入路径、字节数与 MIME 类型写到 stdout，每张图一行。`pir image models` 会列出目录中每个图片模型并标注 `key: yes` / `key: no`，这是判断一次运行会不会失败最快的方式。

## 参见

- [`settings.md`](settings.md) —— 这些参数背后的 settings.json 面
- [`environment-variables.md`](environment-variables.md) —— 每一个 `PI_*`/`PIR_*` 变量
- [`remote.md`](remote.md#安全模型) —— 服务器认证、信任与远程执行默认值
