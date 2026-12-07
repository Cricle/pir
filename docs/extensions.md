# Extensions

Extensions are JS/TS modules that add tools, slash commands, UI, providers, and
event handlers. pir runs them on an embedded QuickJS runtime with SWC
transpilation — no Node, no npm at runtime — and implements the Node surface
they use (`node:fs`, `node:path`, `child_process`, `zlib`, `http`, `sqlite`, …)
in Rust.

Load an extension with `-e <path>` (file or directory). Discovery also reads:

- `<agentDir>/extensions`
- `<cwd>/.pi/extensions` (trust-gated)
- installed packages (see [`customization.md`](customization.md#packages))

`--no-extensions` disables all discovery; an explicit `-e` path still loads.
`--only-builtin` is the fast path between default discovery and
`--no-extensions`: it loads only Rust builtins (plus explicitly named
`builtin:<name>` entries), with no QuickJS runtime at all.

## Trust boundary

An extension is not an OS sandbox. A loaded JS/TS extension can use the
Rust-backed `node:fs` surface, `child_process`/`ctx.exec`, network-capable
modules, and `resources_discover`; those operations are not a substitute for
an allow-list or container boundary. Do not auto-load untrusted packages in a
process that has credentials or access to sensitive files. Use
`--no-extensions`/`--only-builtin` for untrusted prompts, and treat
`resources_discover` paths as extension-provided input rather than trusted
workspace paths. The runtime limits below bound selected allocations and call
budgets, but they do not revoke OS permissions or make blocking host syscalls
cancellable.

## Shape

```ts
export default function (pi) {
  pi.registerTool({
    name: "roll",
    description: "Roll a die",
    parameters: {
      type: "object",
      properties: { sides: { type: "number", description: "sides" } },
      required: ["sides"],
    },
    async execute(_id, params, signal, onUpdate, ctx) {
      const value = 1 + Math.floor(Math.random() * params.sides);
      return { content: [{ type: "text", text: String(value) }] };
    },
  });

  pi.registerCommand("roll", { handler: async (args, ctx) => { /* ... */ } });

  pi.on("before_provider_request", async (event, ctx) => { /* mutate payload */ });
  pi.on("session_start", async (_event, ctx) => {
    await ctx.ui.notify("hello", "info");
  });
}
```

Tool parameter schemas are validated at load. `pi.on(event, handler)` is
fail-closed against the known-event registry: an unknown name is a load-time
`TypeError`. Custom events use `pi.events.on` instead.

## The `pi` API

| Method | Purpose |
|---|---|
| `registerTool` | add a model-facing tool (`defaultActive`, `exposure`) |
| `registerCommand` | add a slash command, optionally with flags |
| `registerMessageRenderer` / `registerEntryRenderer` / `registerMarkdownTransformer` | customize transcript rendering |
| `registerProvider` / `registerVirtualModel` | add or route models (see [`providers.md`](providers.md#virtual-models)) |
| `registerShortcut` | bind a keybinding |
| `registerFlag` | add a CLI flag; listed by `pir --help-extensions`, never executed by plain `--help` |
| `registerMCPServer` | add an MCP server |
| `events.on` / `events.emit` | JS-runtime-only event bus |

`pi.events` is separate from the native Rust event service: JS emissions do not
reach native subscribers and vice versa.

## The `ctx` API

- `ctx.model`, `ctx.thinkingLevel`, `ctx.hasUI`, `ctx.isProjectTrusted()`.
- `ctx.ui.*` — `select` / `confirm` / `input` / `editor` dialogs (optional
  request-level `timeout`), `notify`, `setTitle`, `setWidget`, `setStatus`,
  `getEditorText`, `setEditorText`, `setFooter`, `setHeader`, `setTheme`,
  `onTerminalInput`, `custom` overlays.
- `ctx.newSession` / `fork` / `navigateTree` / `switchSession` / `reload` /
  `waitForIdle`.
- `ctx.executeTool(name, params, { background: true })` — a nested,
  depth-capped tool call. With `background`, the awaited envelope is a
  placeholder carrying the call id; the real result arrives later as a
  `tool_result` event with the same `toolCallId`.
- `ctx.compact(options)`, `ctx.abort()`, `ctx.exec` (host-backed exec with
  abort).
- `ctx.sessionManager` — scalar getters (`getSessionId`, `getSessionPath`,
  `getCwd`, `getLeafId`, `getHeader`, `getLabel`) are cheap; collection getters
  (`getEntries`, `getTree`, `getBranch`, `getChildren`, `getSessions`, …) parse
  the full snapshot, cached by session fingerprint.

`setEditorComponent` is bookkeeping-only: pir's editor is a native Rust
component with no byte-level editor factory seam.

## Hooks

Hooks receive `(event, ctx)` and run in registration order. The host has two
faces — JS (`pi.on`) and native Rust plugins — and most events are delivered to
both. The capabilities are:

- **O** observe, **M** mutate payload in place, **T** transform the result the
  host applies, **B** block/cancel, **R** replace the request payload.

Common events, grouped:

| Area | Events |
|---|---|
| Session lifecycle | `session_start`, `session_info_changed`, `session_before_switch`, `session_before_fork`, `session_before_compact`, `session_compact`, `session_compact_failed`, `session_shutdown`, `session_before_tree`, `session_tree` |
| Context and prompt | `context`, `context_with_system`, `before_agent_start`, `input`, `before_provider_request`, `before_provider_headers`, `after_provider_response`, `provider_stream_event`, `cache_warming_decision` |
| Agent and turn | `agent_start`, `agent_end`, `agent_before_settle`, `agent_settled`, `turn_start`, `turn_end`, `message_start`, `message_update`, `message_end` |
| Tools | `tool_execution_start`, `tool_execution_update`, `tool_execution_end`, `tool_call`, `tool_result`, `user_bash` |
| Models and UI | `model_select`, `thinking_level_select`, `terminal_input`, `ui_prompt_start`, `ui_prompt_end` |
| Session bridge | `queue_update`, `compaction_start`, `compaction_end`, `auto_retry_start`, `auto_retry_end`, `bash_execution_update`, `background_tool_end` |
| Resources | `project_trust`, `resources_discover`, `mcp_servers_change` |

Delivery limits:

- `SessionEvent` bridge: one ordered queue per session (64 entries; overflow
  drops the newest, dispatch capped at 10 s).
- `message_update`: a separate bounded queue per face (16 deltas); a failed
  dispatch is logged and skipped.
- `ui_prompt_start` / `ui_prompt_end` are per-face and once per dialog on the
  owning face.
- `before_agent_start` uses a shorter budget (default 10 s); on expiry the run
  proceeds with a warning and the reply is discarded.

The full event matrix, exact capabilities, and the intentional deviations from
upstream are machine-checked by `tests/hook_coverage.rs` and archived at
[`archive/superseded/hooks.md`](archive/superseded/hooks.md).

## Code Mode

The `codemode` builtin gives the model a sandboxed QuickJS script whose only
bridge is `await executeTool(name, params)`. The nested call goes through the
same hooks, scheduler, mutation locks, abort signal, and depth cap as a normal
tool call.

- Runs in a `pir __codemode-worker` child process by default (crash isolation);
  `PIR_CODEMODE_WORKER=0` uses a thread.
- Limits: `PIR_CODEMODE_TIMEOUT_MS`, `PIR_CODEMODE_MAX_OUTPUT_CHARS`,
  `PIR_CODEMODE_MAX_OUTPUT_ITEMS`, and `codemode.sandboxMemoryMb` (default
  128 MiB, `PIR_CODEMODE_MEMORY_MB`, `0` = no cap).
- Upstream helper globals (`ALL_TOOLS`, `searchTools()`, `describeTool()`,
  `store()`, `load()`) are not exposed yet.
- `pi.registerProvider` also registers classifier and image models
  (`openrouter-images`, `typesafe-system-one`, `openai-decisions`,
  `cloudflare-workers-ai-system-one`); `models.generateImages` /
  `models.classify` are callable from extensions.

## Resource limits

Extensions share one QuickJS runtime. pir caps resources so a runaway extension
fails its own call instead of taking down the host:

| Setting (`extensionLimits`) | Env override | Default | Meaning |
|---|---|---|---|
| `memoryMb` | `PI_EXT_MEMORY_MB` | 128 MiB | QuickJS heap cap; `0` disables |
| `stackMb` | `PI_EXT_STACK_MB` | 16 MiB | JS stack; values above 16 clamp to 16 |
| `gcThresholdMb` | `PI_EXT_GC_THRESHOLD_MB` | QuickJS default | GC threshold |
| `callTimeoutMs` | `PI_EXT_CALL_TIMEOUT_MS` | 30000 | Per-call timeout of event dispatch and tool execution |
| `hookTimeoutMs` | `PI_EXT_HOOK_TIMEOUT_MS` | 1800000 | Timeout of reserved-prefix hook calls |
| `beforeAgentStartTimeoutMs` | `PI_EXT_BEFORE_AGENT_START_TIMEOUT_MS` | 10000 | `before_agent_start` budget; a timed-out dispatch is abandoned and the run proceeds |

**Global scope only.** The engine reads `<agentDir>/settings.json` plus
`PI_EXT_*`; a project `.pi/settings.json` can never loosen these limits, trusted
or not. Limits are re-applied on `/reload`. `pir js` is the exception: it uses
`PIR_JS_MEMORY_MB` and does not read `extensionLimits`.

A runaway handler cannot hold the host: per-call timeouts abort JS execution,
background promise continuations are preempted ~100 ms after a host command is
queued, and `/reload` releases child processes, worker threads, in-flight
fetches, servers, sockets, watchers, and file descriptors from the discarded
generation.

## Native-first precedence

When both a Rust builtin and the JS package are on the load plan for
`subagent`, `mcp`, `codemode`, `tool-search`, `todo`, or `context-mode`, the JS
entry is dropped and only the Rust implementation runs. `tool-repair` and
`phone` have single-face rules for the same reason: two copies would
double-apply. `PIR_PREFER_NATIVE=0` restores upstream first-wins behavior for
the six full-port pairs.

`@malinamnam/pi-phone` is installed and listed but **skipped by default**: it
starts a local web server and costs ~14 MB of QuickJS heap per startup. Opt in
with `defaultDisabledPackagesEnabled: true` in **global** settings, or name the
package explicitly with `-e`.

## Debugging

- `PI_TIMING=1` logs one `pir-timing: <phase>: <ms>ms` line per startup phase
  to stderr.
- `PIR_EXT_BYTECODE=0` forces shims through the source path instead of the
  embedded ahead-of-time bytecode blob — use it while editing a shim.
- `PIR_EXT_SHIM_SRC=1` reads virtual shim source from the checkout; combine
  with `PIR_EXT_BYTECODE=0` for the edit loop.
- `PIR_EXT_BYTECODE_CACHE=0` disables the on-disk transpiled-module cache.
- `/reload` re-executes extensions after removing old tools and renderers.

The internals — native bridge, bytecode cache, module resolution, queue bounds —
are archived at [`archive/superseded/extensions.md`](archive/superseded/extensions-internals.md).

## See also

- [`customization.md`](customization.md) — skills, prompt templates, packages.
- [`providers.md`](providers.md) — custom providers and virtual models.
- [`builtins.md`](builtins.md) — the native ports.
- [`sdk.md`](sdk.md) — embedding the agent in Rust.
