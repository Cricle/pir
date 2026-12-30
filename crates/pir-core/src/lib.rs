//! Pi Rust (pir) — UI-agnostic engine crate
//!
//! Modules are organized by functional domain, following the upstream
//! TypeScript package structure but adapted for Rust idioms. The terminal UI
//! lives in the `pir-tui` crate; the `pir-sdk` facade re-exports this crate at
//! the historical `pir_core::...` paths. Nothing here may name a renderer or
//! terminal library: front ends depend on the engine, never the reverse.
//!
//! # Feature model (engine)
//!
//! The crate is a Rust *library* first: the core (agent loop, providers,
//! session management, config, prompt/skills) has no heavy dependencies and
//! builds with `--no-default-features`. Everything above that is an opt-in
//! cargo feature, so a consumer can embed the framework and leave the embedded
//! QuickJS runtime, MCP and the platform watchers out of the dependency graph
//! entirely:
//!
//! - **tools** — a meta-feature over the seven per-tool leaves `tool-read`,
//!   `tool-bash`, `tool-powershell`, `tool-edit`, `tool-write`,
//!   `tool-ls` and `tool-background` (the background-call
//!   controls). `grep`/`find` stay under `grep-find` in this
//!   tranche. Off (or with individual leaves off):
//!   `register_core_tools` registers exactly the enabled leaves
//!   and `CORE_TOOL_NAMES` lists exactly those names (empty with
//!   none); the session's out-of-loop bash path, the shell pool,
//!   the shell resolution and the `@file` image sniffer stay
//!   core. Deliberately not implied by `cli`, so `--features cli`
//!   is a real toolless binary and `--tools read` reports the
//!   compiled-out `tool-read` diagnostic.
//! - **extensions** — embedded QuickJS extension runtime (rquickjs + swc), including
//!   the SQLite-backed shims (rusqlite rides this feature — there is
//!   no separate `sqlite` feature)
//! - **mcp** — MCP client + the `mcp` builtin (rmcp)
//! - **env** — the env daemon's watch/list backend (`notify` + the `ignore`
//!   walker); `env-daemon` implies it. The daemon's wire data plane
//!   (`frame`/`decode`) and the remote-env client stay core.
//! - **env-daemon** — the built-in pi-env protocol-v1 daemon (`pir env-daemon`):
//!   server, exec/pty/file/list/watch ops, platform `sys` layer.
//!   Off: the command reports the missing feature; the wire data
//!   plane and the remote-env client still compile.
//! - **server** — in-tree TCP/Unix server + client presets
//! - **session** — session *persistence*: the upstream-format JSONL reader/writer,
//!   the tail-page memory-mapped reader (`memmap2`) and session
//!   discovery. The session data plane (`types`, `projection`) and
//!   the in-memory manager stay core, so an agent still runs with
//!   no transcript persistence when this is off.
//! - **skills** — skill discovery/loading (`skills.rs`): filesystem walks,
//!   frontmatter validation, the prompt XML. The `SkillInfo` type
//!   and the pure frontmatter helpers stay core (the prompt
//!   renderer needs them).
//! - **compaction** — now owned by `pir-session` (re-exported here at the
//!   historical path) and compiled alongside session storage. The
//!   `compaction` cargo feature is a marker alias of `session`: the engine's
//!   `agent_session::compact` glue drives the algorithms directly and is too
//!   entangled with the prompt loop to stub independently, so the two share
//!   one switch. The settings/result data types live in `pir-ai-types` and
//!   remain available in every build. See `docs/crate-extraction.md`.
//! - **telemetry** — core today, *not* a cargo feature: the portable
//!   span/metric/propagation module compiles unconditionally. The
//!   no-op path is reached through `Telemetry::noop()`, not
//!   through `cfg` (there is no `telemetry` feature).
//! - **sdk** — the curated embedding facade [`sdk`]. Off: the module is not
//!   compiled at all (no stub); embedders enable `sdk`.
//! - **client** — the remote TCP protocol client (`pir_core::client`). Off: the
//!   module is not compiled (no stub); the command reports the
//!   missing feature at runtime.
//! - **minimal** — not a gate but the zero-optional profile: [`minimal`] is
//!   compiled unconditionally, so `--no-default-features` still yields a
//!   runnable agent (one OpenAI-compatible provider, one `read_file` tool,
//!   in-memory session). The `pir-minimal` binary that drives it belongs to
//!   the root `pir-sdk` package, not this crate.
//! - **image-resize** — the `image` codec used by the model-facing resize pipeline
//!   (implied by `image-tools`; a UI can enable it alone).
//! - **ui-support** — the edit-preview engine and confinement helpers a front end
//!   renders without registering the edit tool.
//! - **full** — default; all of the above (the engine half of the `pir`
//!   binary; the facade adds `tui`).
//!
//! The full matrix (providers, the builtin plugins, `cli`, `tools`,
//! `grep-find`, `image-tools`, `mcp-sd`, `client`) lives in `Cargo.toml`;
//! `scripts/feature_matrix.sh` compiles every documented configuration.
//!
//! Design and acceptance criteria: `docs/architecture.md`.

// Unsafe-code gate: no new `unsafe` may enter the crate. The only exceptions
// are platform/FFI boundaries, each of which opts in at its module with a
// documented `#[allow(unsafe_code)]` and a `// SAFETY:` note on every block:
// the env daemon's `sys`/`pty`/`watch` backends, [`file_identity`] (Win32
// volume-serial/file-index probes), [`jobs`] (detached supervisor creation,
// process liveness and start tokens), the confinement, shell-pool and spill
// Win32/libc layers, the QuickJS raw-buffer accessors
// (`extensions::runtime::host_functions::buffer_ops`), the extension kill
// calls, and the session tail map (`session` feature). The `pir-tui` crate
// carries its own equivalent gate for its native-key/console helpers.
// Cargo's `[lints.rust] unsafe_code = "deny"` already enforces the same level
// for every target; this attribute keeps the rule visible in the crate root
// and independent of manifest configuration. Because a module- or
// function-level `#[allow(unsafe_code)]` switches the lint off for everything
// inside its scope, the block-level inventory of every `unsafe {`, `unsafe fn`
// and `unsafe impl` under `src/` is additionally pinned per file by
// `tests/unsafe_gate.rs` against `tests/unsafe_gate_allowlist.txt`: adding a
// block to an already-allowed file fails that gate, so an U1 allow cannot hide
// a new unsafe block.
#![deny(unsafe_code)]
// Front-end crates (`pir-tui`, future UIs) consume engine items that used to
// be crate-private. Widening those items also widens a few signatures whose
// helper types stay internal; they are not part of the stable SDK surface (the
// `pir-sdk` facade only re-exports the documented API), so the leak lint is
// allowed here instead of making every front-end helper a stable public type.
#![allow(private_interfaces, private_bounds)]
// Documentation gate: intra-doc links are checked. This crate carries
// thousands of ``[`crate::...`]`` references; without the lint a rename leaves
// them silently dangling in the rendered docs. Kept at `warn` rather than
// `deny` because the check has not yet been exercised in CI — see
// `docs/rustdoc.md`. Tighten to `deny` once `cargo doc` is clean.
#![warn(rustdoc::broken_intra_doc_links)]

// TLS backend selection. Cargo features are purely additive, so "exactly one
// of `tls-native` / `tls-rustls`" can only be enforced with these guards. The
// default profile carries `tls-native`; `tls-rustls` is an explicit opt-in
// that drops OpenSSL entirely (see the manifest comment for the mapping).
#[cfg(all(feature = "tls-native", feature = "tls-rustls"))]
compile_error!(
    "pir-core: features `tls-native` and `tls-rustls` are mutually exclusive. \
     Enable exactly one: `tls-native` (default: OpenSSL/SChannel/Security.framework) \
     or `tls-rustls` (rustls + aws-lc-rs, no OpenSSL)."
);
#[cfg(not(any(feature = "tls-native", feature = "tls-rustls")))]
compile_error!(
    "pir-core: no TLS backend selected. Enable exactly one of `tls-native` \
     (default) or `tls-rustls`. With `--no-default-features`, add it explicitly, \
     e.g. `--no-default-features --features tls-rustls`."
);

pub mod agent;
pub mod agent_session;
pub mod ai;
pub mod cache_warmer;
// The CLI `--check` handoff: one process-global value consumed by exactly one
// session without mutating the process environment (see the module docs).
pub mod check_handoff;
// File-level checkpoint / undo for mutating tools (P0-3): per-session
// content-addressed snapshots under `<session>.jsonl.checkpoints/`.
pub mod checkpoints;
// The remote protocol client (`pir client`). Feature-gated, not stubbed: when
// `client` is off the module does not exist and `src/main_cli/run_mode.rs`
// reports the missing feature for the command instead of failing to compile.
#[cfg(feature = "client")]
pub mod client;
pub mod coding_agent;
// The context-compaction algorithms: the trigger predicate, projected cut
// points, the summarizers and paged/branch compaction.
//
// Own crate since this round (`pir-session`, together with
// `session_manager`): the two are one subsystem — compaction calls seven
// `SessionManager` methods and imports eight projection helpers, and the
// reverse edge is three small metadata types. Splitting them into separate
// crates would have recreated the cycle at the crate level.
//
// Behind the `compaction` feature, which implies `session`. Re-exported at the
// historical path, so every `crate::compaction::…` use resolves unchanged; a
// build without the feature gets a stub module holding the data types
// (`CompactionConfig`, `CompactionResult`, `CompleteFn`) so an
// `AgentSessionConfig` literal still compiles.
// The compaction algorithms are always compiled (the engine's
// `agent_session::compact` glue names the whole API and is not a separate
// package boundary). `pir-core`'s `compaction` feature is a marker alias of
// `session` for feature-name parity; it does not strip this module.
pub use pir_session::compaction;
pub mod config;
// Per-run timing breakdown (provider wait / stream / tools / tokens), fed from
// the existing agent-loop event stream by the hosts that already consume it.
pub mod diagnostics;
// Optional front-end hooks (export palette, theme registration, keypress
// pause). Core paths never name a UI; a front-end crate installs these.
pub mod host_hooks;
// Durable conversation/task/document runtime (the upstream
// `@earendil-works/pi-durable` entries + JSONL storage core): append-only
// commit log with atomic batches, cross-reopen id minting, record scans.
//
// Own crate since 2026-11-25 (`pir-durable`), behind the default-on `durable`
// feature. Re-exported at the historical path, so `crate::durable::…` and
// `pir::durable::…` resolve unchanged; a `--no-default-features` build without
// `durable` skips its 56k lines entirely.
#[cfg(feature = "durable")]
pub use pir_durable as durable;
// The built-in pi-env protocol-v1 daemon (`pir env-daemon serve --token`,
// upstream `packages/env/daemon`): the Rust end of the `@earendil-works/pi-env`
// wire that the `pi-env` JS shim and upstream clients deploy.
// The wire data plane (`frame`/`decode`, shared with the remote-env client)
// and `DAEMON_SUBCOMMAND` stay core; the daemon half (the server and its ops)
// compiles only with the `env-daemon` feature, which implies `env` (its
// `notify`/`ignore` watch/list backend).
pub mod env_daemon;
// The client half of the same wire (upstream `packages/env/src`): connection +
// handshake, `RemoteExecutionEnv`, `RemoteWatcher`, the SSH deployment surface,
// and the tool layer's local-vs-remote selection (`selection`).
// The remote-env *client* is dependency-free and is called from the
// core tool implementations; the daemon half of the wire is behind
// `env-daemon` (which implies `env` for its `notify`/`ignore` backend).
pub mod env_client;
// OS-level file identity (Unix `dev`/`ino`, Win32 volume serial + file index):
// the one question `std` cannot answer portably, shared by the session append
// cache's staleness check and the spill-file exception in the coding agent.
//
// Owned by `pir-session` since this round (it travels with the session
// manager); re-exported at the historical path so the spill exception and the
// tool layer keep resolving. Always compiled — the spill exception needs it
// even when session persistence is off.
pub use pir_session::file_identity;
// Cross-platform process identity probes (start token + liveness). Shared by
// the session lock and the `jobs` supervisor, so it stays in the always-on
// core: a recycled pid must never be signalled, and the session lock needs
// that guarantee even when the `jobs` feature is off.
//
// Owned by `pir-session` since this round (the session lock's retention sweep
// and the jobs supervisor both call it); re-exported at the historical path.
pub use pir_session::process_probe;
// Persistent cross-process background jobs (P0-2): a detached supervisor
// records command/status/pid/exit-code under `<agent-dir>/jobs/<job-id>/`.
// Feature-gated: `pir jobs` and the supervisor half go away without it, while
// the shared start-token probe above keeps the session lock intact.
#[cfg(feature = "jobs")]
pub mod jobs;
// The structured Node/npm runtime surface (C-ABI bridge host ops). It lives in
// the standalone `pir-js-runtime` crate (a workspace member that depends on no
// other member), and is re-exported here so `crate::pir_node::…` keeps
// resolving at its historical path.
#[cfg(feature = "extensions")]
pub use pir_js_runtime::pir_node;
// Extension *data* types ([`extensions::types`]) are always compiled; the JS
// engine inside is behind the `extensions` feature.
pub mod extensions;
// Diagnostic routing for host-facing extension/agent notices: raw `eprintln!`
// would corrupt the interactive TUI's frame, so they are routed through the
// host's logging destination (see the module docs).
pub mod logging;
// The zero-optional-feature minimal agent profile (`pir-minimal`): core
// `AgentSession` + one OpenAI-compatible provider + one `read_file` tool +
// an in-memory transcript. Compiled unconditionally so
// `--no-default-features` is still a runnable agent, while the default `full`
// build keeps every existing surface. Design: docs/architecture.md#features.
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod minimal;
// `pir grep` / `pir sed`: the standalone native command surface
// (its clap subcommands live in `coding_agent::cli`, gated by `cli`).
/// Detached foreman CLI bridge (journal/sidecar reads and approval writes).
#[cfg(feature = "subagent")]
pub mod foreman;
#[cfg(feature = "cli")]
pub mod native_cli;
pub mod plugins;
// Wire protocol, now its own crate (`pir-protocol`): the strict CBOR subset,
// the length-prefixed framing and the schema validators, over pure
// serde/ciborium with no engine types. Re-exported at the historical path so
// every `crate::protocol::…` use and the public `pir::protocol::…` surface
// resolve unchanged. Always compiled — the crate's optional `server` feature
// (forwarded by this crate's same-named feature) only adds the typed-encoder
// helpers the RPC server uses.
pub use pir_protocol as protocol;
// The curated embedding facade (`pir_core::sdk`). Feature-gated, not stubbed: when
// `sdk` is off the module does not exist, so an embedder that uses it enables
// the feature (the consumer pins `tests/sdk_consumer_*.rs` compile with
// `--no-default-features --features sdk`).
#[cfg(feature = "sdk")]
pub mod sdk;
#[cfg(feature = "server")]
pub mod server;
// Conversation storage: the append-only JSONL session tree, its projection,
// discovery/search/retention, and the `memmap2` tail-page reader.
//
// Own crate since this round (`pir-session`), behind the `session` feature.
// Re-exported at the historical path, so every `crate::session_manager::…` use
// and every `pir::session_manager::…` consumer resolves unchanged. With the
// feature off the module is a stub: `SessionManager` still exists as a working
// in-memory session, so no `AgentSessionConfig` literal and no call site
// changes shape — only the file-backed constructors report
// `SESSION_PERSISTENCE_DISABLED`.
// Always re-exported. `pir-session` has its own `session`-off stubs (the
// in-memory data plane still works; only file-backed constructors report
// `SESSION_PERSISTENCE_DISABLED`), so there is no engine-side stub module.
pub use pir_session::session_manager;
// Embedded bash-compatible shell for the bash tool (`pir __brush`), behind
// the `brush` feature; without it the tool spawns the external shell.
#[cfg(feature = "brush")]
pub mod shell_embed;
pub mod skills;
pub mod system_prompt;
// Shared lowercase-hex / SHA-256 helpers (one implementation instead of a
// private copy in checkpoints, bedrock, the catalog and the SSH client).
pub mod util;

// Portable telemetry core, now its own crate (`pir-telemetry`): vendor-neutral
// spans/metrics/propagation/trace-store over pure std + serde_json, with no
// engine types. Re-exported at the historical path so every internal
// `crate::telemetry::…` use and the public `pir::telemetry` surface resolve
// unchanged. Always compiled — there is no `telemetry` feature and no
// cfg-stubbed variant; the disabled path is `Telemetry::noop()`, so no
// consumer signature forks.
pub use pir_telemetry as telemetry;

// Terminal-text helpers shared by the core and the UI crates. Owned by
// `pir-ai-types` so `pir-durable` can use them without depending on the engine.
pub use pir_ai_types::text;

/// Convenience alias for application-level results.
pub type Result<T> = std::result::Result<T, anyhow::Error>;
