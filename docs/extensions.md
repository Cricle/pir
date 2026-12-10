# Extensions

Extensions are JS/TS modules that add tools, slash commands, UI, providers, and
event handlers. pir runs them on an embedded QuickJS runtime with SWC
transpilation — no Node, no npm at runtime — and implements the Node surface
they use (`node:fs`, `node:path`, `child_process`, `zlib`, `http`, `sqlite`, …)
in Rust.

### JIT status

The engine is the `quickjs-jit` distribution, which carries the versioned JIT
ABI but runs its QuickJS-NG interpreter by default. A compiling backend exists
and works: the `js-jit` cargo feature builds it in, and `PIR_EXT_JIT=1` enables
it for a process. Both are off in a default build.

**The comparison that matters for a migrating user is Node**, since upstream pi
runs extensions on Node/V8. Measured on this host by installing a real plugin
(`pi-tool-repair` 0.3.10, via `pir install`) and driving one scripted turn
against a mock provider (warm, 3-rep median; peak RSS sampled from the child's
`PeakWorkingSetSize`):

| engine | peak RSS | startup → first output | 2-turn settle |
|---|---|---|---|
| Node (pi, V8 + jiti) | 133.2 MB | 933 ms | 1198 ms |
| **pir (QuickJS interpreter)** | **86.0 MB** | **257 ms** | **414 ms** |
| pir (QuickJS + JIT) | 90.9 MB | 288 ms | 472 ms |

pir is about 35% lighter and roughly 3× faster to start and to run a turn than
Node on the same plugin, because it never pays V8's heap or jiti's compile. The
JIT adds only ~5 MB of code cache — but on extension code it is a small net
*loss* on time, which is why it stays opt-in.

Within QuickJS, what JIT costs and earns (same host, one compile worker, against
the same crate as a plain interpreter):

| workload | interpreter | JIT | |
|---|---|---|---|
| pure arithmetic loop | 12.5 ms | 10.0 ms | 1.24x |
| very long single loop | 12.0 ms | 4.9 ms | **2.44x** |
| extension-style driver calling short helpers | 97.6 ms | 100.7 ms | ~1.0x |

The split is the point. A native call from compiled code goes through the
generic CALL bridge — about ten interpreter calls of bookkeeping — and a loop
only amortizes that across *unboxed* work. Extension modules are the other
shape: wrapper loops that call short helpers every iteration, so the fork
refuses to compile any function that contains a JS call, and the default stays on
the interpreter.

What the fork fixed, each verified rather than assumed (see the patch comment in
the workspace `Cargo.toml`):

- **Teardown could abort the process.** A panic while the runtime lock was held
  poisoned it, and the guard's `Drop` re-unwrapped that poison inside a
  destructor — non-unwinding, so the process aborted (`jit` exit 101 where the
  interpreter exits 0). The lock is now poison-tolerant and the detach is
  non-blocking.
- **A compiler panic burned the retry budget.** A Cranelift panic is a backend
  bug, identical on every attempt; the function is now blacklisted on the first
  one instead of after four.
- **`BaselineOnly` compiled functions that lose.** Two holes: a function with no
  loop or no call was compiled though it cannot repay the native call bridge
  (captured arrows 0.15x, wrappers 0.66x), and a function whose *body* is shorter
  than its entry bookkeeping stayed compiled because the entry-dominated check
  lived only in the Tier 2 scan this policy never runs (a helper called as
  `leaf(3)` measured 0.60x). The first is now refused before the queue; the
  second is demoted back to the interpreter once its measured per-entry time
  proves the overhead dominates — the same `ENTRY_DOMINATED_BASELINE_NS` rule
  upstream has, wired onto the `BaselineOnly` maintenance path.

The attach itself is new: upstream's `Jit::attach` takes the synchronous
`Runtime`, and no public API reached the one an `AsyncRuntime` owns, so a host
like this one could never attach a backend at all. `AsyncRuntime::attach_jit_backend`
is part of the core fork.

An extension author needs to do nothing: extensions run on the interpreter by
default, and the shipped binary does not enable `js-jit`.

### Ahead-of-time boundary

Two different things are called "AOT" and only one transfers to a plugin host:

- **Compiling plugin source to native code** does not. Perry (`PerryTS/perry`)
  is the closest real implementation — SWC → LLVM, no runtime or JIT in the
  output binary, hello world ~300 KB — but its plugin model is a different
  ecosystem, not a faster pi. Perry plugins are Perry-compiled
  `.dylib`/`.so` files exporting `plugin_activate(api_handle)`; the host must
  be a Perry program (plugin dylibs leave `perry-runtime` symbols unresolved:
  "One GC, one arena, one runtime"). pi plugins are npm TS modules calling
  `pi.on`/`pi.registerTool` on a JS object. Bridging would mean rebuilding the
  pi ExtensionAPI as a Perry library and recompiling every plugin, which is the
  opposite of "zero changes to pi plugins". The language layer blocks most real
  plugins before that: Perry documents no `eval()`, no dynamic
  `require()`/`import()`, and `pi-tool-repair` depends on TypeBox, whose
  compiler builds validators with `globalThis.Function(...)` at run time. Perry's
  own answer to that is `--enable-js-runtime`, which links QuickJS back in and
  is documented as "on par with adding a JIT to the binary" — i.e. the runtime
  compiler cannot leave the process if arbitrary code can arrive at run time.
  Compiling on the user's machine instead needs a 178 MB compiler package plus
  LLVM/linker (~1.5 GB on Windows), which breaks plugin-install-friction. One
  of the three constraints (no compiler in-process / zero plugin changes /
  frictionless install) has to give, and Perry does not change that.
- **Compiling JS to QuickJS bytecode out of band** does. That is what the
  extension runtime already does, and install now moves it to the right moment:
  `pir install` / `pir update` compile a package's extension modules and their
  relative imports into the bytecode cache, so the first session after an
  install loads bytecode instead of paying SWC + engine compile. The pass
  compiles only (`Module::declare` never runs plugin code), is bounded, and can
  never fail an install; `PIR_EXT_WARM=0` disables it.

Measured, in-place (no dir copies, which on Windows adds a first-read cost to
whichever side is measured second), `--help-extensions` over 40 modules:

| module size | cache on (load blob) | cache off (compile) | effect |
|---|---:|---:|---|
| ~0.5 KiB | 121 ms | 127 ms | none — below the 1 KiB cutoff |
| 32 KiB | 109 ms | 194 ms | 1.8x faster |

A blob carries the module record plus its debug table and is ~2x the source, so
below 1 KiB the extra read costs more than the compile it replaces. Sources
under `MIN_CACHE_SOURCE_BYTES` are therefore never cached; real plugins (12–81
KB blobs for `pi-tool-repair`) sit well above it.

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
Rust-backed `node:fs` surface, `child_process`, network-capable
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

`pi.on(event, handler)` accepts the dispatched event names (see
[Hooks](#hooks)); a non-string or empty name is a load-time `TypeError`. A
string that is not in the dispatch registry still registers (so an extension
built against a newer SDK loads), with a one-time `console.warn` — the handler
then never fires. Custom events use `pi.events.on` instead.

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
  request-level `timeout`; `opts.signal` is NOT supported — a dialog stays open
  until it times out and the prelude warns once when a caller passes one),
  `notify`, `setTitle`, `setWidget`, `setStatus`,
  `getEditorText`, `setEditorText`, `setFooter`, `setHeader`, `setTheme`,
  `onTerminalInput`, `custom` overlays.
- `ctx.newSession` / `fork` / `navigateTree` / `switchSession` / `reload` /
  `waitForIdle`.
- `ctx.executeTool(name, params, { background: true })` — a nested,
  depth-capped tool call. With `background`, the awaited envelope is a
  placeholder carrying the call id; the real result arrives later as a
  `tool_result` event with the same `toolCallId`.
- `ctx.compact(options)`, `ctx.abort()`.
- `ctx.sessionManager` — scalar getters (`getSessionId`, `getSessionPath`,
  `getCwd`, `getLeafId`, `getHeader`, `getLabel`, `getSessionDir`) are cheap;
  collection getters (`getEntries`, `getTree`, `getBranch`, `getSessions`, …)
  parse the full snapshot, cached by session fingerprint.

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
| Synthetic (pir routes upstream's `AgentSessionEvent` names to `pi.on` too) | `entry_appended`, `thinking_level_changed`, `history_trimmed`, `summarization_retry_scheduled`, `summarization_retry_attempt_start`, `summarization_retry_finished`, `run_failed`, `provider:refreshModels` |
| Native-only (headless projection of `ctx.ui.*`; no upstream `on` counterpart) | `status`, `extension_ui_request` |

`pi.on("status", …)` / `pi.on("extension_ui_request", …)` are accepted for
native plugins; on the JS face they describe notifications the runtime itself
produced, so a JS handler there sees nothing.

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
upstream are machine-checked by `tests/hook_coverage.rs` and documented in
[`hooks.md`](hooks.md).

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
  (`openrouter-chat-images` for OpenRouter's chat-completions image models,
  `openrouter-images` for its dedicated `POST /images` endpoint,
  `typesafe-system-one`, `openai-decisions`,
  `cloudflare-workers-ai-system-one`); `models.generateImages` /
  `models.classify` are callable from extensions. The two OpenRouter image
  APIs were split in upstream v1.8.0 — a saved catalog written before the
  split is migrated to `openrouter-chat-images` on load.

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
  Sources below 1 KiB skip it entirely: a blob is ~2x its source, so a tiny
  module is cheaper to recompile than to reload.
- `PIR_EXT_WARM=0` disables the install-time warm pass (`pir install` /
  `pir update` compile the package's modules ahead of the next start).
- `/reload` re-executes extensions after removing old tools and renderers.

The internals — native bridge, bytecode cache, module resolution, queue bounds —
are archived at [`archive/superseded/extensions.md`](archive/superseded/extensions-internals.md).

## See also

- [`customization.md`](customization.md) — skills, prompt templates, packages.
- [`providers.md`](providers.md) — custom providers and virtual models.
- [`builtins.md`](builtins.md) — the native ports.
- [`sdk.md`](sdk.md) — embedding the agent in Rust.
