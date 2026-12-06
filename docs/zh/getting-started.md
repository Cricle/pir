# 快速开始

pir 是 `pi` 编程智能体的 Rust 重实现，可作为交互式 TUI、一次性打印、JSON Lines
RPC 服务，或嵌入 Rust 程序的 SDK 运行。本文带你完成第一次可验证的运行。

## 安装

发布包名是 `pir-sdk`，安装后的二进制是 `pir`。

```bash
cargo install pir-sdk
```

发布标签还附带平台压缩包：

- `pir-<tag>-windows-x86_64.zip`（MSVC）
- `pir-<tag>-linux-x86_64-musl.tar.gz`
- `pir-<tag>-macos-arm64.tar.gz`
- `pir-<tag>-macos-x86_64.tar.gz`

每个包内含 `pir` 与 `pir-phone-server`。macOS 请下载对应架构的包；单架构包约为
通用二进制的一半大小。

从源码构建需要 Rust 1.97 或更新（`Cargo.toml` 的 `rust-version` 会强制检查）：

```bash
cargo build            # 调试构建，默认 full features
cargo build --release
```

二进制最低只需要 `cli` feature；其余能力都是可选 feature，`full` 是默认值。
feature 图见 [`architecture.md`](architecture.md#features)。

## 首次运行

```bash
pir
```

首次运行会询问是否信任当前项目，然后进入 TUI。如果还没有配置 provider：

```bash
pir auth
```

`pir auth` 在未配置时显示三选一引导，已配置时显示状态报告。可以用 OAuth
（`pir auth login anthropic`）或环境变量 API key（`export OPENAI_API_KEY=...`）。
凭据保存在 `~/.pi/agent/auth.json`；存储的 OAuth 优先于存储的 API key，后者优先于
环境变量。

输入提示词并回车。常用命令：

```text
/help          全部斜杠命令
/model         选择模型
/thinking      选择思考等级
/sessions      浏览与恢复会话
/compact       压缩当前上下文
/hotkeys       当前快捷键表
```

## 一次性与脚本运行

```bash
pir print "解释这个仓库"                       # 打印模式
pir print --mode json "列出测试"               # 机器可读事件流
pir -p "修复解析器" --check "cargo test"       # 带验证的运行
```

`--check` 要求声明的命令在最后一次修改之后真正执行并成功，否则运行不算完成。
未验证的运行仍会把模型答案打印到 stdout，但退出码是 **3**：

| 退出码 | 含义 |
|---|---|
| `0` | 成功（带 `--check` 时表示已验证） |
| `1` | 请求本身失败 |
| `3` | 运行结束，但声明的检查从未满足 |

## 文件位置

| 路径 | 内容 |
|---|---|
| `~/.pi/agent/settings.json` | 设置（用户 / 项目 / 本地三层） |
| `~/.pi/agent/auth.json` | OAuth 与 API key 凭据 |
| `~/.pi/agent/models.json` | provider / 模型覆盖（JSONC） |
| `~/.pi/agent/sessions/` | JSONL 会话，每个 cwd 一个目录 |
| `~/.pi/agent/keybindings.json` | 快捷键覆盖 |
| `~/.pi/agent/themes/` | 自定义主题 JSON |
| `~/.pi/agent/skills/`、`prompts/`、`extensions/` | 用户级资源 |
| `<cwd>/.pi/settings.json` | 项目设置（受信任门控） |
| `<cwd>/.pi/skills`、`.pi/extensions` | 项目资源（受信任门控） |

`PIR_AGENT_DIR` 可整体迁移 agent 目录；`PIR_SESSION_DIR` 只迁移会话根。

## 常见流程

### 按次选择模型

```bash
pir --provider anthropic --model claude-sonnet-4
pir --models "anthropic/*,openai/gpt-*"
pir models list
```

自定义网关是 `models.json` 里的一项配置，不需要写插件，见
[`providers.md`](providers.md)。

### 添加技能或提示词模板

技能是 `SKILL.md` 目录，元数据会注入系统提示词；提示词模板是 markdown 文件，
会变成 `/` 命令。两者都从 `.pi/` 与 `~/.pi/agent/` 发现，见
[`customization.md`](customization.md)。

### 添加工具

写一个 JS/TS 扩展并用 `-e` 加载，或安装包：

```bash
pir -e ./my-ext.ts
pir install npm:@scope/pi-package
```

见 [`extensions.md`](extensions.md)。

### 运行长任务

```bash
pir task "迁移 API" \
  --phase plan="写计划" \
  --phase build="实现" \
  --check "cargo test"
```

持久任务可跨重启恢复，一个预算贯穿所有阶段，见
[`sessions-and-jobs.md`](sessions-and-jobs.md#持久任务)。

### 从其他进程驱动

```bash
pir rpc        # stdin/stdout 上的 JSON Lines
pir server     # framed CBOR 服务；需要 PIR_SERVER_AUTH_TOKEN
pir client     # 连接服务
```

见 [`remote.md`](remote.md)。

## 下一步

- [`cli.md`](cli.md) — 全部子命令与参数。
- [`settings.md`](settings.md) 与
  [`environment-variables.md`](environment-variables.md) — 配置。
- [`tui.md`](tui.md) — 终端界面。
- [`sdk.md`](sdk.md) — 在 Rust 中嵌入。
- [`architecture.md`](architecture.md) — 工作区布局与 feature 图。
