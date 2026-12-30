# Workspace architecture

pir is a small Cargo workspace. The engine, the terminal front end, and the
public facade are separate crates so another UI can be added without touching
the engine — while embedders keep depending on exactly one crate.

## Crates

| Crate | Directory | What it owns |
|---|---|---|
| `pir-sdk` (lib `pir`, bins `pir`/`pir-minimal`) | `src/` | The facade re-exporting the engine at the historical `pir::...` paths, the `pir` binary + CLI/pre-flight code, and the `pir-minimal` profile. |
| `pir-core` (lib `pir_core`) | `crates/pir-core/src/` | UI-agnostic engine: agent loop, providers, tools, config, plugins, extension runtime, protocol. No terminal or clipboard dependency. Re-exports `pir-ai-types`, `pir-telemetry`, `pir-js-runtime` (as `pir_node`) and — behind the `durable` feature — `pir-durable` at their historical paths, and always re-exports `pir-session` as `session_manager`/`compaction`. |
| `pir-session` | `crates/pir-session/src/` | Conversation storage: the append-only JSONL session tree, its projections, branch/session search, retention, the `memmap2` tail-page reader, and the compaction algorithms built on them. Depends only on `pir-ai-types`; the `session` feature drops the persistence plane (an in-memory manager remains). See `docs/crate-extraction.md`. |
| `pir-tui` (lib `pir_tui`) | `crates/pir-tui/src/` | The terminal front end: crossterm event loop, renderers, editor, themes, clipboard. Depends on `pir-core`; the engine never depends on it. |
| `pir-phone-server` | `crates/pi-phone-server/` | Standalone multi-user relay for pi-phone sessions. Does not depend on the agent engine. |
| `pir-plugin-api` | `crates/pir-plugin-api/` | Engine-free builtin identity helpers: the name table, `builtin:<name>` path helpers and the narrow `SessionContextSnapshot`. It depends on no workspace crate. |
| `pir-keymap` | `crates/pir-keymap/` | Engine-free keybinding policy: the one chord grammar, binding definitions/scopes with platform defaults, layer resolution (`defaults → keybindings.json → settings → plugin contributions`), conflict diagnostics and immutable snapshots. It depends on no workspace crate; the TUI converts its own key events into `KeyChord` values. |
| `pir-protocol` | `crates/pir-protocol/` | The wire protocol: the strict CBOR subset codec, the four-byte length-prefixed framing and the schema validators for every client/server envelope. Pure `serde` + `serde_json` + `ciborium` + `thiserror`; no engine types and no workspace dependencies. `pir-core` re-exports it as `pub use pir_protocol as protocol;`, so `crate::protocol::…` and `pir::protocol::…` are unchanged. Optional `server` feature (forwarded by `pir-core`'s same-named feature) for the typed-encoder helpers the RPC dispatch uses. |
| `pir-telemetry` | `crates/pir-telemetry/` | Vendor-neutral observability core: spans, attributes, counters/histograms, W3C propagation, and the portable trace store. Pure `std` + `serde_json` + `uuid`; no engine types. `pir-core` re-exports it as `pir::telemetry` (and `crate::telemetry` internally). Optional `store` (default) and `testing` (test-only) features. |
| `pir-ai-types` | `crates/pir-ai-types/` | Provider-neutral AI value types (`Message`, `Model`, `Usage`, `StreamOptions`, the assistant event stream), the AI error, the provider HTTP transport *seam*, the text truncation helpers, the on-disk session record types and summary constants, and the streaming tool-argument mirror. `pir-core` re-exports each at its historical `crate::ai::{types,error,transport,util,event_stream}`, `crate::text`, and `crate::session_manager::types` path (`projection` stayed in the engine: it is coupled to `SessionManager`). |
| `pir-durable` | `crates/pir-durable/` | Durable conversation/task/document runtime (native port of `@earendil-works/pi-durable`): JSONL + memory + SQLite storage, the session kernel, the harness/scheduler and the pi-format bridge. Depends only on `pir-ai-types`/`pir-telemetry` — never on the engine — and is re-exported at `crate::durable` by the default-on `durable` feature. Own `sqlite` feature (default). |
| `pir-builtins` | `crates/pir-builtins/` | The builtin metadata table: registration order, default-enable flags and the host-feature mapping in one `KNOWN_BUILTINS` array. It depends only on `pir-plugin-api`, not on `pir-core` or any implementation crate. |
| `pir-builtin-*` | `crates/pir-builtin-*/` | Independent builtin implementation packages. They depend on `pir-plugin-api` and third-party crates only; they do not depend on `pir`, `pir-sdk`, `pir-core` or `pir-tui`. |
| `pir-native-shell` | `crates/pir-native-shell/` | Optional Native Shell/NSH front end. Its headless reducer/bridge depends on `pir-core`; `desktop` adds the GPUI window host; `mobile` exposes target-gated iOS UIKit/Android JNI adapter boundaries that reuse the same JSON state/command contract. |

Dependency direction is one-way:

```text
pir-sdk ──▶ pir-core ──adapts──▶ pir-plugin-api
   │            │                     ▲
   │            ├──▶ pir-telemetry ───┤
   │            │        ▲            │
   │            ├──▶ pir-ai-types ────┤   (text, session types, partial mirror)
   │            │        ▲            │
   │            ├──▶ pir-session ─────┤   (JSONL tree + compaction)
   │            │        ▲            │
   │            ├──▶ pir-durable ─────┤   (the whole durable runtime)
   │            ├──▶ pir-protocol     │
   │            └──▶ pir-builtins     (metadata only)
   └──▶ pir-tui ──▶ pir-core
```

The `pir-telemetry → pir-ai-types → {pir-session, pir-durable}` chain is
strictly one-way (each builds only on the ones above it); `pir-protocol` is a
leaf with no workspace dependency. `pir-keymap` is likewise a leaf: `pir-core`
and `pir-tui` both depend on it, and it never depends on either. `pir-core`
re-exports each crate at its historical paths, so no consumer sees the split. `pir-session`'s own
`session` feature drops only the JSONL persistence plane; the in-memory
session manager remains, so a `--no-default-features` build is still a
runnable agent.

No extracted crate depends on the engine: the direction is always
`extracted ──▶ third party (+ pir-plugin-api)`, never `extracted ──▶ pir-core`.
Only `pir-tui` and `pir-native-shell` point at `pir-core`, and they are front
ends rather than extracted halves of it. `tests/version_consistency.rs`'s
`extracted_crates_never_depend_on_the_engine` enforces this, so a new
extraction cannot quietly take a back edge that would recreate the monolith
and invert the publish order.

`pir-core` re-exports `pir-telemetry` at the historical `crate::telemetry`
path (`pub use pir_telemetry as telemetry;`), so no internal call site and no
`pir::telemetry` consumer changed when the code moved out. The crate's optional
`store` (default) and `testing` (test-only) features decide whether the trace
store and the in-memory recorder compile.

`pir-core` depends on the `pir-builtin-*` crates for their PURE logic (the
repair pipeline, the todo domain, the BM25 ranker, the mode/plan state, the
fetch/chunk helpers, the MCP naming rules, agent discovery and result
formatting). The runtime halves — QuickJS, SQLite/FTS5, rmcp transports,
`AgentSession`, tool registration — stay in `pir-core`. `pir-core` re-exports
each crate's modules at their historical `pir::plugins::...` paths, so no
embedder had to change.

The two layers meet at runtime only through `pir-core`'s own `AgentPlugin`
factories — there is no protocol-level plugin adapter. `pir_plugin_api` keeps
the shared identity helpers (`builtin_names`, `builtin:<name>` path helpers,
`SessionContextSnapshot`), and the pure crates expose plain functions and
state; the engine wrapper owns the host surface. There is one builtin catalog:
`pir_builtins::KNOWN_BUILTINS` owns every metadata fact (order, default-enable,
replaceable, host feature) and `pir-core`'s `BUILTIN_EXTENSION_FACTORIES`
supplies only the factory and rewire hooks for the compiled-in rows. Both read
their names from `pir_plugin_api::builtin_names`, so a rename is a single edit
rather than a set of coordinated string changes. The remaining host↔builtin needs
(`mcp`'s manager handle, `phone`'s session bridge, `tool-repair`'s config) are
expressed as capability traits in `plugins/capabilities.rs`, reached through
defaulted `AgentPlugin` accessors — never a concrete downcast.

`pir-core` must never name `pir-tui`, `pir-native-shell`, a renderer, or a terminal crate. The few
engine paths with a natural UI half go through `pir_core::host_hooks`.

## Keeping the single-crate import

External code and the repository's integration tests still write
`use pir::...`:

```toml
# Cargo.toml of a consumer
[dependencies]
pir-sdk = "0.3"
```

```rust
use pir::sdk::AgentBuilder;
use pir::tui::TuiOverrides; // only with the `tui` feature
```

The facade (`src/lib.rs`) does `pub use pir_core::*;` and, behind `tui`,
`pub use pir_tui as tui;`. Feature names on `pir-sdk` are unchanged and are
forwarded to the owning crate (`session = ["pir-core/session",
"pir-tui?/session"]`, and so on), so every documented `cargo build
--features ...` command keeps working.

The facade also folds the terminal-only modules back into their historical
paths:

- `pir::coding_agent::session_pick` / `pir::coding_agent::bug_report` — the
  implementations live in `pir-tui`, re-exported by the facade's
  `coding_agent` module.
- `pir::sdk::run_interactive_mode`, `InteractiveModeOptions`, `Keybindings`,
  theme helpers — the engine owns the non-terminal SDK; `pir_tui::sdk_parity`
  supplies the terminal half and the facade re-exports it.

## Adding another UI

A new front end is a new workspace crate. Nothing in the engine changes.

1. Create `crates/pir-web` (or `pir-gui`, `pir-remote`, …):

   ```toml
   [package]
   name = "pir-web"
   # Inherit the workspace single-source version/edition and the one declared
   # `pir-core` alias (version + `default-features = false`), so the new member
   # spells no version itself and a release bump touches none of it.
   version.workspace = true
   edition.workspace = true
   rust-version.workspace = true

   [dependencies]
   pir-core = { workspace = true }
   ```

   Then add the directory to `[workspace] members`. Every intra-workspace edge
   is already declared once in `[workspace.dependencies]`, so a new member
   inherits the versioned alias instead of hand-writing a path+version pair.

2. Drive the engine through its public surface:
   - `pir_core::sdk` — the curated embedding API (`AgentBuilder`, `Agent`,
     `SdkEvent`), same as any external embedder.
   - `pir_core::agent_session` / `agent` / `ai` — lower-level session and
     event APIs when the UI needs direct control.
   - Read-only host data (`SessionManager`, settings, extension handles) is
     public; UI code does not reach into engine internals through `pub(crate)`
     shims.

3. If the UI should participate in the engine's optional host hooks, install
   them at startup:

   ```rust
   use pir_core::host_hooks::{set_export_palette_provider, set_theme_registrar};

   pub fn install_host_hooks() {
       set_export_palette_provider(my_palette);       // session → HTML export colors
       set_theme_registrar(my_theme_registrar);       // contributed theme files
       set_keypress_waiter(my_keypress_wait);         // CLI migration pause
   }
   ```

   Hooks are optional; every core path has a documented headless fallback.

4. To expose the UI as `pir::web` (or similar) through the single SDK crate,
   add an optional dependency + feature to `pir-sdk` and re-export the crate
   in `src/lib.rs`:

   ```toml
   [features]
   web = ["dep:pir-web"]
   ```

   ```rust
   #[cfg(feature = "web")]
   pub use pir_web as web;
   ```

   That step is only needed for convenience; a UI crate is usable on its own.

The existing `pir-native-shell` crate follows this pattern: `--no-default-features` exposes its platform-neutral `GuiState`/`NativeShellBridge` reducer for tests and embedding; `--features desktop` adds Native Shell/NSH + GPUI windowing. The reducer consumes `pir_core::sdk::SdkEvent` and emits JSON-safe state snapshots, while the desktop adapter owns only the Native Shell window and `nsh/host` message boundary. Its publisher uses a latest-wins `watch` channel so a slow GUI consumer cannot backpressure the agent; terminal settlement is authoritative, and every run carries a monotonically increasing id to reject stale events.

## Host hooks (engine → UI seams)

`pir_core::host_hooks` is the only place the engine names a UI concern:

| Hook | Engine use | Headless fallback |
|---|---|---|
| `ExportPaletteProvider` | session → HTML export theme colors | built-in dark stylesheet colors |
| `ThemeRegistrar` | `register_theme_files` (package/extension themes) | diagnostic: "loaded but not registered" |
| `KeypressWaiter` | migration notice "press any key" | return immediately |

`pir_tui::install_host_hooks()` provides the terminal implementations; the
`pir` binary calls it before dispatch (and `pir_tui::run` calls it again
defensively). `ImageResizeOptions`/`resize_image` moved to the engine behind
`image-resize` (implied by `image-tools`, and enabled by the `tui` feature) so
the TUI's image path no longer needs the engine to know about the TUI.

## Feature ownership

- Engine features live in `crates/pir-core/Cargo.toml` (same names as before,
  minus `tui`/`image-protocol`). Two internal capability features make
  front-end support explicit without pulling a front end into the engine:
  `image-resize` (the `image` codec) and `ui-support` (the edit-preview engine
  and confinement helpers).
- Terminal features live in `crates/pir-tui/Cargo.toml`: `image-protocol`,
  plus `session`/`extensions` forwarding to core.
- `pir-sdk` owns the user-facing feature names and forwards them; no feature
  changes meaning for consumers.

## Features

`default = ["full"]`. The agent loop and its direct plumbing are always
compiled; every other surface is a cargo feature. A feature-off build must stay
usable: the command is absent or returns the documented off-error
(``this build was built without the `X` feature``), never a panic or a silent
no-op. Two fallbacks are deliberate silent swaps: `pir grep|sed` runs the system
binary when the feature is off, and the `bash` tool spawns the external shell
without `brush`. `otel` off is not a swap: requests simply leave without trace
headers.

| Feature | Gates |
|---|---|
| `cli` | clap argv; the binary minimum; implies `print`/`rpc`/`export-html`, not `tools` |
| `tui` | terminal UI: loop, editor, renderers, clipboard, themes |
| `session` | `pir-session`'s JSONL persistence, tail-page reader, discovery; off, the in-memory session manager remains. `compaction` is an alias of this switch — see `docs/crate-extraction.md` |
| `skills` | skill discovery/loading |
| `extensions` | QuickJS, JS/TS + SWC, `node:*`, hooks/widgets (implies `codemode`) |
| `codemode` | the `codemode` sandbox alone: minimal QuickJS, no SWC/node:sqlite/node:zlib |
| `context-mode` | `ctx_*` Code Mode + FTS5/BM25 (implies `extensions`) |
| `mcp` / `mcp-sd` | MCP client + builtin / `pir mcp-sd` stdio server |
| `server` / `client` | in-tree server / remote client |
| `subagent` | native `subagent` builtin + `/subagents` overlay |
| `mode` | the mode host (`/mode`, `/approvals`, lane sizing, band/panel); implies `foreman` + `plan` |
| `foreman`, `plan` | the two builtin mode plugins; each registers a `ModeDefinition` (see `plugins/mode_registry.rs`) |
| `todo`, `memory`, `tool-search`, `tool-repair`, `phone` | the matching builtin |
| `jobs` | `pir jobs` + detached supervisor; implied by `cli` |
| `checkpoint-cli` | the `pir checkpoint` argv surface; implied by `cli` |
| `provider-openai`, `provider-anthropic`, `provider-google`, `provider-bedrock`, `provider-mistral` | the named wire adapters. `provider-openai` is also what builds the plain OpenAI-compatible chat adapter from `models.json`/the catalog for the normal binary; its *type* is core so `pir-minimal` streams with no `provider-*` feature |
| `catalog` | the embedded provider catalog; implied by `sdk` |
| `tools` | the seven `tool-*` leaves (`read`, `bash`, `powershell`, `edit`, `write`, `ls`, `background`) |
| `grep-find` | in-process ripgrep `grep`/`find`; an independent leaf, not implied by `tools` |
| `image-tools` / `image-protocol` | inline images in `read` / TUI half-block previews |
| `brush` | embedded bash-compatible shell for the `bash` tool (`pir __brush`); off, the tool spawns the external shell |
| `env` | file-watch dependencies only (`notify`, `ignore`); no surface of its own |
| `env-daemon` | `pir env-daemon` file-op workers (implies `env`) |
| `js-jit` | QuickJS JIT backend for extensions; off by default, and even on it attaches nothing until `PIR_EXT_JIT=1` picks a policy |
| `otel` | W3C trace-context injection on provider requests; no extra dependency |
| `mimalloc-alloc` | swap the process allocator to mimalloc (the perf harness's A/B) |
| `durable` | the `pir-durable` conversation/task/document runtime re-exported at `crate::durable`; default-on, and a slim embed can leave it off |
| `sdk` | `pir::sdk` facade |
| `sdk-testkit` | offline SDK test doubles (`pir::sdk::testing`); opt-in, not part of `full` |
| `telemetry-testing` | test-only telemetry hooks (never a shipping surface); not part of `full` |
| `full` | all shipping features; excludes `sdk-testkit`, `otel`, `js-jit`, `telemetry-testing` and `mimalloc-alloc` |

**Default tool loadout.** A full build with no `--tools` / `defaultTools`
declares exactly upstream pi's four tools: `read`, `bash`, `edit`, `write`.
The other core built-ins (`grep`, `find`, `ls`, `bg_status`, `bg_abort`,
`powershell`) stay registered and callable but are not declared; no builtin
plugin is loaded by default. An explicit `--tools` / `defaultTools` /
`+name`/`-name` list wins, and `--tools <tool>` names the builtin owning that
tool. `--perf-profile efficient` adds bounded output/turn budgets on top of
the same four-tool surface.

**Slim profiles:**

| Profile | Feature set |
|---|---|
| `full` | `default = ["full"]` |
| `minimal` | `--no-default-features` (there is no feature of this name); builds `pir-minimal` (one OpenAI-compatible provider, `read_file`, in-memory session) |
| `no-js` | `cli,tui,env,env-daemon,server,client,subagent,tool-repair,tool-search,todo,memory,context-mode,phone,provider-*,tools,grep-find,image-tools,session,skills` |
| `tui-slim` | `cli,tui,tools,provider-openai,provider-anthropic,session,skills` |
| `sdk-headless` | bare + the needed `provider-*` / `sdk` |

**Verification.** `bash scripts/feature_matrix.sh` asserts 136 cargo
invocations: 96 root-package rows (67 library, 19 binary, 2 SDK-consumer,
8 runtime-smoke) and 40 support-crate rows. Every selectable root-package
feature except `default`/`full` has its own
`cargo check --lib --no-default-features --features <f>` row, apart from
`js-jit` (covered by the `all-features` row), the test-only
`telemetry-testing` and the opt-in test-double add-on `sdk-testkit`
(the bare `minimal` row is the `--no-default-features` profile);
`mimalloc-alloc`'s switch lives in `src/main.rs`, so its row is
`bin(cli,mimalloc-alloc)`.

The rows run across `MATRIX_JOBS` parallel shards (default 4), each with its
own target dir; the row set, flags and assertions are identical to a serial
run. A single row costs 22–26 s even warm because a different feature set
rebuilds `pir-core`, so overlapping rows is the only lever (`MATRIX_JOBS=1`
restores serial).

The Windows CI test job applies the same idea: eight parallel matrix jobs, one
group each, instead of eight sequential groups on one runner. Group `N` owns the
same `i % 8 == N-1` slice of `pir-sdk`'s integration targets that its sequential
slot used to, and the nineteen workspace crates are partitioned by that rule as
well — sharding only the integration step would have left every runner executing
all nineteen crates, so the slowest crate would still have set the wall time.
`CI_FULL_SERIAL=1` collapses the matrix to a single job that loops the same group
list, so the serial fallback is the same code rather than a second copy of the
job.

## Test and script paths

`tests/*.rs` and `tests/suites/*.rs` are not one cargo target each: `autotests = false`
disables discovery, and the generated `tests/zz_merged_N.rs` harnesses pull files in
with `#[path = "..."] mod ...;`. `scripts/which_harness.sh <suite|tests/path.rs>` prints the
harness and a ready-to-run `cargo nextest` filter for one file; the generator
(`scripts/gen_merged_tests.ps1`) is the source of truth for the mapping, so it is
not restated in prose here.

`python -I scripts/check_docs.py` verifies the handbook against the code
(links, anchors, settings/env coverage, protocol version, catalog counts, CLI
surface, and zh/en structural parity).

`python -I scripts/check_pwa.py` covers the phone PWA, which has no bundler and
no build step: it resolves every relative import against the exporting module
and checks bracket balance with a tokenizer that understands regex literals and
`${...}` template expressions. It exists because there is no node on the build
hosts, so an import typo is otherwise a `SyntaxError` that only a browser finds.

`python -I scripts/check_site.py` covers the site. It replays
`site/server/src/nav.rs::parse` against both handbook indexes and prints the
layers the sidebar will show (the markdown index *is* the navigation, and that
parser has no Rust tests), checks that the landing page's doc-entry block names
the same layers, and does a bracket-balance smoke test on the TS/Vue files the
site build would otherwise be the only thing to check.


The gates that used to walk `src/` know the new roots:

- `tests/unsafe_gate.rs` walks every workspace source root (facade, engine,
  TUI, the extracted crates, the builtins, and the unpublished relay/shell),
  using full workspace-relative allowlist keys. `pir-js-runtime/src` is
  registered here too — its QuickJS FFI is reviewed block by block.
- `tests/suites/source_hygiene.rs` applies the same no-inline-tests and
  file-kind rules to all of those roots, including the extracted crates.
- Source-reading tests use `crates/pir-core/src/...` / `crates/pir-tui/src/...`
  explicitly.
- Compiled-in assets stay with the engine at `crates/pir-core/assets/`; the
  engine's `include_bytes!`/`include_str!` paths are package-local.

## File size: existing debt and a rule for new work

The nine source files that used to be over 5,000 lines have been split into
module trees. Each file keeps its historical path as a facade that holds the
types, constants and imports and re-exports its children with
`pub use <child>::*` (the same layout as `markdown.rs` + `markdown/` and
`agent_session.rs` + `agent_session/`); the child modules live in the
same-named directory and start with `use super::*`. No `crates/*/src` file is
above 5,000 lines as of this split. The former giants are now:
`pir-tui/src/terminal.rs` 34.5k → 3.7k + 35 modules,
`pir-core/src/plugins/builtin/mode/mod.rs` 7.9k → 1.8k + 29,
`pir-core/src/coding_agent/print.rs` 7.8k → 1.5k + 16,
`pir-session/src/session_manager/mod.rs` 7.7k → 0.5k + 32,
`pir-core/src/plugins/builtin/mcp.rs` 5.7k → 0.5k + 23,
`pir-tui/src/messages.rs` 5.8k → 1.0k + 15,
`pir-tui/src/core.rs` 5.5k → 1.4k + 20,
`pir-core/src/agent/agent_loop.rs` 5.5k → 2.9k + 13 and
`pir-tui/src/altscreen_search.rs` 5.3k → 1.0k + 17.

Four source files are still over 3,000 lines (measured on this tree;
`wc -l` over `crates/*/src` and `src`):
`pir-tui/src/terminal/event_loop.rs` (4.3k, one `run` function),
`pir-tui/src/terminal.rs` (3.7k),
`pir-tui/src/editor.rs` (3.6k) and
`pir-core/src/plugins/host.rs` (3.2k). Each is a single giant function or
inherent `impl`; splitting those is a separate, behaviour-sensitive change and
is deliberately deferred rather than mixed into this mechanical pass.

The later split passes took the next tier behind the same facade pattern:
`pir-core/src/agent_session/plugin_services.rs` 3.5k → 0.4k + 6,
`pir-core/src/plugins/builtin/context_mode/index.rs` 3.5k → 0.1k + 8,
`pir-core/src/coding_agent/tools/shell_pool.rs` 3.3k → 0.2k + 5,
`pir-tui/src/stdin_buffer.rs` 3.4k → 0.3k + 6,
`pir-core/src/mcp/oauth.rs` 3.0k → 0.1k + 6,
`pir-core/src/agent_session/providers.rs` 3.3k → 0.02k + 6,
`pir-core/src/agent_session/session_ctx.rs` 3.3k → 0.05k + 6,
`pir-core/src/agent_session/prompt_loop.rs` 3.3k → 0.04k + 10,
`pir-durable/src/harness/generation.rs` 3.1k → 0.2k + 6,
`pir-durable/src/harness/engine/mod.rs` (public path `harness::harness`)
3.1k → 0.9k + 6,
`pir-durable/src/harness/scheduler/mod.rs` 3.4k → 0.2k + 17,
`pir-core/src/mcp/manager.rs` 3.1k → 0.1k + 6,
`pir-core/src/plugins/builtin/mcp.rs` 3.2k → 0.5k + 23,
`pir-session/src/session_manager/mod.rs` 3.2k → 0.5k + 32,
`pir-core/src/plugins/codemode/settings.rs` 2.0k → 0.01k + 4,
`pir-core/src/plugins/codemode/worker.rs` 1.8k → 0.09k + 4 and
`pir-core/src/plugins/codemode/extension_route.rs` 1.1k → 0.03k + 8.

**The rule for new work: do not add to these files.** Put new code in a new
module and keep the large file down to the moved-out call sites. A few lines
that keep an existing `impl` coherent are the narrow exception.

**Splitting further is deliberately not scheduled here.** A split is a large
mechanical change and would swamp any review that lands alongside it. When one
is done, split one file per change and keep public paths stable with the facade
pattern above; do not mix in behaviour changes.

## Verifying the split

```sh
# Engine only (no terminal dependency)
cargo check -p pir-core --no-default-features --features sdk

# Engine + terminal UI
cargo check -p pir-tui

# The single-crate consumer surface (library)
cargo check -p pir-sdk --lib --no-default-features --features "tui,sdk"

# The binary
cargo check -p pir-sdk --bin pir
```
