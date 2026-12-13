//! Diagnostic routing for host-facing notices.
//!
//! The runtime emits a handful of "something degraded but the run continues"
//! lines (a JIT backend that refused to attach, an ignored settings value, a
//! transpile fallback). An embedder decides where those go: the interactive
//! front end routes them through its own logging destination (raw `eprintln!`
//! corrupts a TUI frame), a plain CLI leaves the default, and a library user
//! that wants silence installs a sink that drops.
//!
//! The channel is a process-wide `Fn(&str)` installed once. It is the same
//! shape `pir_node::runtime::install_diag_sink` uses; this module is the
//! crate-wide one, and the node module's sink is a separate namespace on
//! purpose (the node transport wants its messages even when the host installed
//! no crate-level sink).

use std::sync::OnceLock;

type Sink = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();

/// Install the diagnostic sink (idempotent; the first install wins).
pub fn install_diag_sink(sink: Sink) {
    let _ = SINK.set(sink);
}

/// Emit one pre-formatted diagnostic line. Without an installed sink this
/// writes to stderr, the right default for a standalone runner and for tests.
pub fn diag(message: &str) {
    match SINK.get() {
        Some(sink) => sink(message),
        None => eprintln!("{message}"),
    }
}

/// `format!`-style diagnostic: `warn("npm resolve failed: {}", error)`.
pub fn warn(message: impl std::fmt::Display) {
    diag(&message.to_string());
}

/// Info-level diagnostic (the `ext_diag_info!` level).
pub fn info(message: impl std::fmt::Display) {
    diag(&message.to_string());
}

/// `diag!` for call sites that prefer the macro spelling.
#[macro_export]
macro_rules! diag {
    ($($arg:tt)*) => {
        $crate::diag::diag(&format!($($arg)*))
    };
}
/// `format!`-style diagnostic macro: `diagnostics::warn!("x {} y", a)`.
///
/// The function forms above take one pre-formatted `Display`; the macro forms
/// exist so a call site that used `ext_diag!` keeps its argument shape.
#[macro_export]
macro_rules! diag_warn {
    ($($arg:tt)*) => {
        $crate::diagnostics::diag(&format!($($arg)*))
    };
}

/// `format!`-style info diagnostic; see [`diag_warn`].
#[macro_export]
macro_rules! diag_info {
    ($($arg:tt)*) => {
        $crate::diagnostics::diag(&format!($($arg)*))
    };
}
