//! `pir-js-runtime` — the embedded QuickJS + Node-compatible JS runtime.
//!
//! This crate is the whole "run JavaScript with a Node surface" stack, carved
//! out of `pir-core` so it can be used without the agent:
//!
//! - [`pir_node`] — every Node builtin implementation (`fs`, `path`, `crypto`,
//!   `child_process`, `sqlite`, `http`, …) as pure Rust over
//!   `serde_json::Value`, with host state behind [`pir_node::NodeContext`] /
//!   [`pir_node::NodeHooks`]. It has no dependency on the rest of this crate.
//! - [`types`] — the engine-free data shapes (`ToolDef`, `ExtensionConfig`,
//!   `LoadedExtension`, …) the host and the JS layer speak.
//! - [`limits`] — QuickJS resource limits: env/`extensionLimits` resolution and
//!   the host-injected global-settings source.
//! - [`paths`] — the agent-dir resolution the npm root and the bytecode cache
//!   anchor on.
//! - `api` — the embedded JS shims (Node builtin modules, the CJS runtime, the
//!   `Buffer`/`process`/`fetch` globals) and the boots that install them.
//! - `loader` (with `loader::npm_resolve` and `loader::cjs_lexer`), `transpile`,
//!   `esm_cjs` — module resolution and the TypeScript strip / ESM→CJS transform.
//! - `runtime` — the QuickJS host: the async engine, the C-ABI value bridge,
//!   hook dispatch and the JS-visible `process`/stdio routing.
//!
//! `pir-core` depends on this crate and re-exports what it used to own, so
//! `use pir::extensions::…` and `crate::pir_node::…` keep resolving unchanged.

// TLS backend selection (mirrors the `pir-core` guard): Cargo features are
// additive, so "exactly one of `tls-native` / `tls-rustls`" needs this check.
#[cfg(all(feature = "tls-native", feature = "tls-rustls"))]
compile_error!(
    "pir-js-runtime: features `tls-native` and `tls-rustls` are mutually \
     exclusive. Enable exactly one; `pir-core` forwards its own choice here."
);
#[cfg(not(any(feature = "tls-native", feature = "tls-rustls")))]
compile_error!(
    "pir-js-runtime: no TLS backend selected. Enable exactly one of \
     `tls-native` (default) or `tls-rustls`; `pir-core` forwards its choice."
);

pub mod diagnostics;
pub mod event_coverage;
pub mod host_seams;
pub mod json_depth;
pub mod limits;
pub mod limits_settings;
pub mod message_update;
pub mod paths;
pub mod pir_node;
pub mod strip_jsonc;
pub mod timings;
pub mod types;
pub mod user_bash_sink;

// The module-loader stack. Everything here needs the engine (rquickjs's module
// loader is the resolver seam) and SWC for TypeScript/ESM→CJS, so it lives
// behind `js-engine`. `types`/`limits`/`paths`/`pir_node` stay unconditional:
// a pure `pir-node` embedder or the engine-free host layer can take them alone.
#[cfg(feature = "js-engine")]
pub mod aot;
#[cfg(feature = "js-engine")]
pub mod api;
#[cfg(feature = "js-engine")]
pub mod bytecode_cache;
#[cfg(feature = "js-engine")]
pub mod esm_cjs;
#[cfg(feature = "js-engine")]
pub mod loader;
// Two-tier like the module it replaces: the data-only half (`RuntimeState`,
// `EventBacklog`, the dispatch epoch, the build watch) is always compiled; the
// engine half behind `js-engine`. A minimal SDK build keeps the former.
pub mod runtime;
// The per-runtime streaming cell: the `waitForIdle`/`isIdle` host fns (engine)
// read it, and the agent session pushes into it — so the table must exist in
// every build, exactly like `runtime`.
#[cfg(feature = "js-engine")]
pub mod script;
pub mod session_stream;
#[cfg(feature = "js-engine")]
pub mod tool_arg_baselines;
#[cfg(feature = "js-engine")]
pub mod transpile;
#[cfg(feature = "js-engine")]
pub mod warm;

pub use diagnostics::{diag, install_diag_sink};
pub use limits::ExtensionLimits;
pub use limits_settings::ExtensionLimitsSettings;
