# MCP servers

pir runs MCP servers as a builtin plugin (rmcp 3.5 client). Configure them in `mcp.json` (`mcpServers`,
upstream-shaped; unknown keys on a server entry are rejected — unlike upstream, which ignores them).

Config is read from the global `<agentDir>/mcp.json` and, **only when the project is trusted**,
`<cwd>/.pi/mcp.json` (project overrides global). An untrusted project's file is ignored — `pir mcp list`
reports it in `note` and its MCP tools do not appear — until trust is granted (interactive trust prompt,
`--approve`, `PIR_TRUST_PROJECT=1`, or a recorded decision in `<agentDir>/trust.json`). `--only-builtin`
skips settings/package/discovered extensions; it does **not** bypass project trust, so an untrusted
project's `mcp.json` stays inactive under `--only-builtin` too.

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

## Protocol revision

Each server entry may pin `protocol` (upstream v1.8.0 `McpProtocolMode`):

- `"auto"` (default, and the behaviour when the key is absent) — speaks the usual `initialize` handshake, and
  falls back to the stateless `2026-07-28` revision only for a server that **rejects** `initialize` with a
  JSON-RPC error (the three stateless codes `-32020`/`-32021`/`-32022` are the ones that mean "use the stateless
  revision"; any other correlated rejection takes the same path). A rejection, not a timeout: a server that
  ignores `initialize` keeps the handshake revision, and a second rejection ends the attempt. A stdio server
  that exits after rejecting is started once more with `2026-07-28`, since rmcp servers of that revision do exit.

  The `initialize` request itself always asks for `2025-11-25` (upstream `LATEST_PROTOCOL_VERSION`), never for
  the stateless revision: `2026-07-28` has no `initialize` handshake, so asking for it would leave a server that
  honours the request answering with a version this client rejects. A `server/discover` handshake accepts the
  stateless revision as its negotiated version (upstream checks `SUPPORTED_PROTOCOL_VERSIONS` only in
  `initialize()`). Dependency limit of the fallback: the linked `rmcp` deserializes `server/discover` results
  into a `DiscoverResult` that requires `resultType`, `ttlMs` and `cacheScope`, while upstream pi tolerates a
  result carrying only `supportedVersions` and `capabilities`. A stateless server that omits those base fields
  therefore still fails after the restart; a spec-conformant 2026-07-28 server (they carry the fields) connects.
- `"2026-07-28"` — speaks only the stateless revision: every request carries the protocol version and client
  info/capabilities in `_meta`, with no `initialize` and no session. Use it for a server that has no handshake.

```json
{ "mcpServers": { "docs": { "command": "npx", "args": ["…"], "protocol": "2026-07-28" } } }
```

Any other value is a config error naming the field (`invalid "protocol": expected "auto" or "2026-07-28"`), not a
silent fallback to `auto`. `schemas/mcp.schema.json` declares the same two values.

## CLI

- `pir mcp list [--json]` / `pir mcp check [<server>] [--json]` — configured servers with scope, exposure,
  connection state and errors (both exit non-zero on a failed connect or invalid config), plus a bounded
  test-connect, optionally for one server. Bare `pir mcp` prints this help (like bare `pi mcp`); `check` is a
  pir extension.
- `pir mcp login <server>` / `pir mcp logout <server>` — OAuth for remote servers (dynamic client registration
  supported).

## Built-in `sd` server (search & replace)

pir is also an MCP *server*: `pir mcp-sd` (hidden subcommand, stdio) exposes one tool, `sd`, with
[sd](https://github.com/chmln/sd) semantics — a regex `pattern` plus `replacement` (`$1`, `${name}`, `$$` for a
literal `$`), `literal` / `case_insensitive` / `whole_word` / `multiline` flags, gitignore-aware walks, and
capture-group syntax follows sd exactly: `$1` and `${1}` both expand capture group 1, but append text
directly after the bare form — `$1Earth` is parsed as the *named* group `1Earth` (usually empty), so use
`${1}Earth` to concatenate. `pattern: "item-(\\d+)"` with `replacement: "entry-${1}"` turns `item-123`
into `entry-123`. `dry_run` **defaults to true** (pass `dry_run: false` to write in place). `max_matches` / `max_files` bound a
call and are reported as `truncated`. Paths resolve inside `--root` (default: the server's cwd); anything outside
is refused, and symlinks are never followed. Register it like any other server (`<agentDir>/mcp.json` or the
project `.pi/mcp.json`); `command` is this executable:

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

The result carries a text block plus structured content: `dry_run`, `files_scanned`, `files_changed`,
`replacements`, `truncated`, `binary_skipped`, `errors`, `files[{path, replacements, preview}]`.

## Tool exposure

MCP tools register as `mcp__<server>__<tool>` with annotations carried through. `exposure` selects how the model
reaches them:

- `direct` (the default, see `builtinTools` below) — declared like a regular builtin tool;
- `codemode` — callable from `codemode` scripts (`searchTools()`/the tool name), never declared to the model
  directly;
- `deferred` — declared only after `tool_search` loads them;
- `hidden` — registered but unreachable.

`toolExposure` overrides individual tools; it always wins over the base `exposure` (and the `builtinTools`
default).

### `builtinTools`

The top-level `mcp.json` flag `builtinTools` (default `true`) decides what a server that does NOT set `exposure`
gets:

- `true` (default) — `direct`: tools are declared like builtin tools, with no `codemode`/`tool_search` hop;
  `false` — upstream pi's default, `codemode`.

```json
{
  "builtinTools": false,
  "mcpServers": { "docs": { "command": "npx", "args": ["-y", "@mcp/docs"] } }
}
```

An explicit `"exposure": "codemode" | "deferred" | "hidden" | "direct"` on a server always wins, as does a per-tool
`toolExposure` entry. Only the wrapper shape (`mcpServers` present, like `autoEnableCodemode`) reads the flag; in
the legacy flat shape `builtinTools` is treated as a server entry and servers keep the `codemode` default. Project
`.pi/mcp.json` overrides global; default `true` when neither sets it. A non-boolean value is a config error and
treated as absent. `--no-mcp` / `disabledBuiltinExtensions: ["mcp"]` still disable the whole plugin, as does pi's
`"extensions": ["-builtin:mcp"]` spelling (`!builtin:<pattern>` also works; a project `+builtin:mcp` re-enables it for
that project); `builtinTools` only changes the default exposure.

### Automatic discovery activation

The builtin activates the discovery tool the configured exposures ask for (`ensureDiscoveryActive`): at least one
**enabled** server with `codemode` exposure (or per-tool `toolExposure: codemode`) activates `codemode`; one with
`deferred` exposure activates `tool_search`.

The top-level `mcp.json` flag `autoEnableCodemode` (default `true`) suppresses the `codemode` half only. With it
off and no `direct`/`deferred` tools, the server's tools are unreachable; pir logs the same "MCP tools are only
reachable from the codemode or tool_search tool" warning upstream emits.

Activation semantics:

- the name is **appended** to the session's active set, never a replacement: `--tools`/`--exclude-tools`,
  `settings.defaultTools`, a JS `setActiveTools` call and `tool_search` matches keep every selected tool; an
  explicit `--tools codemode` is respected and never removed by the plugin;
- the plugin tracks what it added: when the last enabled server needing a discovery tool disappears (removed,
  disabled, or through `/mcp`), only that auto-added name is removed; user-selected names stay;
- the decision is recomputed on every registry rebuild (`/reload`, a mid-session `mcp.json` edit,
  `pi.registerMcpServer`/`unregisterMcpServer`), at `session_start`, and after a `/mcp` action; rebuilds are
  idempotent (the active set is written only when it changes).

The per-tool selection `--tools mcp__docs__search` works for direct and deferred loading; it does not activate
`codemode`.

## `/mcp`

The native `/mcp` command lists every registered server with connection state, exposure, discovered tool count, and
source (`global`, `project`, `extension`):

```
MCP servers:
  docs (lazy · direct · 0 tools · global)
```

Arguments apply to the current session and update discovery activation immediately: `/mcp enable <server>` / `/mcp
disable <server>` toggle the entry (disabled stays registered but never connects); `/mcp remove <server>`
unregisters it and drops its tools/connection (`/mcp enable` restores it from `mcp.json`); `/mcp reconnect
<server>` reconnects and re-lists its tools.

In the interactive manager, enable/disable and exposure changes for servers defined in a config file are saved back to
that `mcp.json`. For a global server in a trusted project the manager also offers "Enable in this project" / "Disable
in this project", which write an `enabled` override into `<cwd>/.pi/mcp.json` (upstream's project-scope action), and a
"Tools" view lists the connected server's tools with their effective `toolExposure`.

## Auth

Remote (SSE/streamable-HTTP) servers support OAuth: Authorization Code with PKCE (`pir mcp login`), per-request
token refresh, storage in `<agentDir>/mcp-auth.json` (upstream `McpOAuthCredentialStore`; separate from provider
tokens in `<agentDir>/auth.json`).
