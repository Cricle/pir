# MCP servers

pir 以 builtin 插件的形式运行 MCP servers（rmcp 3.5 客户端）。在 `mcp.json` 中配置它们（`mcpServers`，
与上游结构一致；server 条目上的未知键会被拒绝——这一点与上游不同，上游会忽略它们）。

配置从全局 `<agentDir>/mcp.json` 读取，并且**仅在项目受信任时**才读取
`<cwd>/.pi/mcp.json`（项目配置覆盖全局配置）。不受信任项目的文件会被忽略——`pir mcp list`
会在 `note` 中报告该情况，其 MCP 工具也不会出现——直到授予 trust 为止（交互式 trust 提示、
`--approve`、`PIR_TRUST_PROJECT=1`，或 `<agentDir>/trust.json` 中已记录的决策）。`--only-builtin`
会跳过 settings/package/已发现的 extensions；它并**不会**绕过项目 trust，因此在 `--only-builtin` 下，
不受信任项目的 `mcp.json` 同样保持不生效。

```json
{
  "mcpServers": {
    "docs": {
      "type": "stdio",
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/docs"]
    }
  }
}
```

## 协议版本

每个 server 条目可固定 `protocol`（上游 v1.8.0 `McpProtocolMode`）：

- `"auto"`（默认，键缺失时也是此行为）——走常规 `initialize` 握手，仅对以 JSON-RPC 错误**拒绝**
  `initialize` 的 server 回退到无状态 `2026-07-28` 版本（三个无状态码
  `-32020`/`-32021`/`-32022` 是"改用无状态版本"的明确信号，其他相关的拒绝走同一条路径）。
  是拒绝，不是超时：忽略 `initialize` 的 server 保持握手版本，第二次拒绝即终止尝试。
  拒绝后即退出的 stdio server 会用 `2026-07-28` 再启动一次，因为该版本的 rmcp server 确实会退出。
  `initialize` 请求本身始终请求 `2025-11-25`（上游 `LATEST_PROTOCOL_VERSION`），绝不要无状态版本：
  `2026-07-28` 没有 `initialize` 握手，请求它会让遵守请求的 server 回一个本客户端拒绝的版本。
  `server/discover` 握手则接受无状态版本作为协商结果（上游只在 `initialize()` 中检查
  `SUPPORTED_PROTOCOL_VERSIONS`）。回退的依赖限制：链接的 `rmcp` 把 `server/discover` 结果反序列化为
  `DiscoverResult`，要求 `resultType`、`ttlMs`、`cacheScope`；上游 pi 容忍只带 `supportedVersions` 与
  `capabilities` 的结果。省略这些基础字段的无状态 server 因此重启后仍会失败；符合规范的 2026-07-28
  server（带这些字段）可以连接。
- `"2026-07-28"`——只使用无状态版本：每个请求在 `_meta` 中携带协议版本与客户端信息/能力，
  没有 `initialize`，也没有 session。用于没有握手流程的 server。

```json
{ "mcpServers": { "docs": { "command": "npx", "args": ["…"], "protocol": "2026-07-28" } } }
```

其他取值是配置错误，并会点名该字段（`invalid "protocol": expected "auto" or "2026-07-28"`），
而不是静默回退到 `auto`。`schemas/mcp.schema.json` 声明同样的两个取值。

## CLI

- `pir mcp list [--json]` / `pir mcp check [<server>] [--json]` —— 列出已配置的 servers 及其作用域、exposure、
  连接状态和错误（list 与 check 都在连接失败或配置无效时以非零码退出），并执行一次有界的
  测试连接，可选择只针对一个 server。直接运行 `pir mcp` 会打印该帮助（同 `pi mcp`）；`check` 是
  pir 的 extension。
- `pir mcp login <server>` / `pir mcp logout <server>` —— 远程 server 的 OAuth（支持动态客户端注册）。

## 内置 `sd` server（搜索与替换）

pir 同时也是一个 MCP *server*：`pir mcp-sd`（隐藏子命令，stdio）暴露一个工具 `sd`，语义遵循
[sd](https://github.com/chmln/sd) —— 一个正则 `pattern` 加 `replacement`（`$1`、`${name}`、`$$` 表示
字面量 `$`），`literal` / `case_insensitive` / `whole_word` / `multiline` 标志，遵循 gitignore 的遍历，以及
捕获组语法与 sd 完全一致：`$1` 和 `${1}` 都展开捕获组 1，但如果直接在裸形式后拼接文本——
`$1Earth` 会被解析为*命名*组 `1Earth`（通常为空），因此要拼接请使用
`${1}Earth`。`pattern: "item-(\\d+)"` 搭配 `replacement: "entry-${1}"` 会把 `item-123`
变成 `entry-123`。`dry_run` **默认为 true**（传入 `dry_run: false` 才会原地写入）。`max_matches` / `max_files` 用于限定一次
调用的规模，超出时以 `truncated` 报告。路径在 `--root` 内解析（默认：server 的 cwd）；超出范围的
一律拒绝，且从不跟随符号链接。像其他 server 一样注册它（`<agentDir>/mcp.json` 或
项目 `.pi/mcp.json`）；`command` 指向本可执行文件：

```json
{
  "mcpServers": {
    "sd": {
      "type": "stdio",
      "command": "C:/path/to/pir.exe",
      "args": ["mcp-sd", "--root", "C:/path/to/project"]
    }
  }
}
```

结果包含一个文本块以及结构化内容：`dry_run`、`files_scanned`、`files_changed`、
`replacements`、`truncated`、`binary_skipped`、`errors`、`files[{path, replacements, preview}]`。

## 工具暴露方式

MCP 工具以 `mcp__<server>__<tool>` 的形式注册，annotations 会一并传递。`exposure` 决定模型
如何访问它们：

- `direct`（默认，见下方 `builtinTools`）—— 像普通 builtin 工具一样声明；
- `codemode` —— 可从 `codemode` 脚本调用（`searchTools()`/工具名），从不直接向模型
  声明；
- `deferred` —— 仅在 `tool_search` 加载后才声明；
- `hidden` —— 已注册但不可达。

`toolExposure` 可覆盖单个工具；它总是优先于基础 `exposure`（以及 `builtinTools`
默认值）。

### `builtinTools`

顶层 `mcp.json` 标志 `builtinTools`（默认 `true`）决定未设置 `exposure` 的 server 得到什么：

- `true`（默认）—— `direct`：工具像 builtin 工具一样声明，不经过 `codemode`/`tool_search` 中转；
  `false` —— 上游 pi 的默认值，`codemode`。

```json
{
  "builtinTools": false,
  "mcpServers": { "docs": { "command": "npx", "args": ["-y", "@mcp/docs"] } }
}
```

在 server 上显式指定的 `"exposure": "codemode" | "deferred" | "hidden" | "direct"` 总是优先，按工具设置的
`toolExposure` 条目同理。只有 wrapper 形态（存在 `mcpServers`，同 `autoEnableCodemode`）才读取该标志；在
legacy 扁平形态下，`builtinTools` 会被当作 server 条目，servers 保持 `codemode` 默认值。项目
`.pi/mcp.json` 覆盖全局；两者都未设置时默认为 `true`。非布尔值属于配置错误，会
被视为未设置。`--no-mcp` / `disabledBuiltinExtensions: ["mcp"]` 仍会禁用整个插件，pi 的
`"extensions": ["-builtin:mcp"]` 写法也一样（`!builtin:<pattern>` 也可用；项目级的 `+builtin:mcp` 会为该
项目重新启用）；`builtinTools` 只改变默认 exposure。

### 自动发现激活

builtin 会激活所配置 exposure 所需的发现工具（`ensureDiscoveryActive`）：至少一个
**已启用**且带 `codemode` exposure 的 server（或按工具设置 `toolExposure: codemode`）会激活 `codemode`；带
`deferred` exposure 的 server 会激活 `tool_search`。

顶层 `mcp.json` 标志 `autoEnableCodemode`（默认 `true`）仅抑制 `codemode` 这一半。关闭它
且没有 `direct`/`deferred` 工具时，该 server 的工具将不可达；pir 会记录与上游相同的
"MCP tools are only reachable from the codemode or tool_search tool" 警告。

激活语义：

- 名称会**追加**到 session 的活动集合中，而非替换：`--tools`/`--exclude-tools`、
  `settings.defaultTools`、JS 的 `setActiveTools` 调用和 `tool_search` 匹配结果都会保留每个已选工具；
  显式的 `--tools codemode` 会被尊重，绝不会被插件移除；
- 插件会跟踪自己添加的内容：当最后一个需要发现工具的已启用 server 消失时（被移除、
  被禁用，或经由 `/mcp`），只会移除那个自动添加的名称；用户选择的名称会保留；
- 该决策会在每次 registry 重建时重新计算（`/reload`、会话中途编辑 `mcp.json`、
  `pi.registerMcpServer`/`unregisterMcpServer`）、在 `session_start` 时，以及 `/mcp` 操作之后；重建是
  幂等的（仅在活动集合发生变化时才写入）。

按工具选择 `--tools mcp__docs__search` 适用于 direct 和 deferred 加载；它不会激活
`codemode`。

## `/mcp`

原生 `/mcp` 命令会列出每个已注册的 server 及其连接状态、exposure、已发现工具数，以及
来源（`global`、`project`、`extension`）：

```
MCP servers:
  docs (lazy · direct · 0 tools · global)
```

参数作用于当前 session，并立即更新发现激活状态：`/mcp enable <server>` / `/mcp
disable <server>` 切换条目（被禁用者仍保持注册但从不连接）；`/mcp remove <server>`
注销它并移除其工具/连接（`/mcp enable` 会从 `mcp.json` 恢复）；`/mcp reconnect
<server>` 重新连接并重新列出其工具。

在交互式管理器中，对于配置文件里定义的 server，enable/disable 和 exposure 变更会被保存回
那个 `mcp.json`。对于受信任项目中的全局 server，管理器还会提供 "Enable in this project" / "Disable
in this project"，它们会把 `enabled` 覆盖项写入 `<cwd>/.pi/mcp.json`（上游的项目作用域操作），
"Tools" 视图则会列出已连接 server 的工具及其生效的 `toolExposure`。

## 认证

远程（SSE/streamable-HTTP）server 支持 OAuth：带 PKCE 的 Authorization Code（`pir mcp login`）、
按请求刷新 token、存储于 `<agentDir>/mcp-auth.json`（对应上游 `McpOAuthCredentialStore`；与
`<agentDir>/auth.json` 中的 provider tokens 相互独立）。
