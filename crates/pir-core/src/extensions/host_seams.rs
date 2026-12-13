//! Install the host-side seams the standalone runtime asks for.
//!
//! `pir-js-runtime` deliberately has no agent: it implements the JS engine and
//! the Node surface, and asks the front end for the few answers only the front
//! end knows. Each seam has a null default, so a bare embedder works; a pir
//! process installs the real implementations here, once, before the first
//! runtime is built.
//!
//! What is installed:
//! - the system-prompt renderer (`ctx.getSystemPromptOptions`,
//!   `before_agent_start.systemPromptOptions`),
//! - the `models.json` load-error answer (`ctx.modelRegistry.getError()`),
//! - the extra `__pir_host` entries that need the agent
//!   ([`crate::extensions::host_ext`]).
//!
//! Installation is process-wide and first-install-wins, so calling
//! [`install`] from more than one entry point (CLI, TUI, SDK, tests) is safe.

use std::sync::Arc;

use pir_js_runtime::host_seams;

use crate::extensions::system_prompt_options;

/// Render this host's system prompt from the serialized options object.
struct PirSystemPromptRenderer;

impl host_seams::SystemPromptRenderer for PirSystemPromptRenderer {
    fn render_json(
        &self,
        value: &serde_json::Value,
        package_dir: Option<&std::path::Path>,
    ) -> Option<String> {
        system_prompt_options::render_json(value, package_dir)
    }
}

/// Route the runtime's diagnostics into this host's logging layer.
///
/// `pir-core::logging` is the one place a diagnostic becomes a `tracing`
/// record (repeat-collapsed, file-backed in the TUI). Before the runtime moved
/// out, `ext_stdio` called it directly; the seam keeps the destination — and
/// the `[ext] stdout: …` line's severity — unchanged.
struct PirDiagnosticSink;

impl host_seams::DiagnosticSink for PirDiagnosticSink {
    fn info(&self, message: &str) {
        crate::logging::ext_info(message);
    }

    fn warn(&self, message: &str) {
        crate::logging::ext_warn(message);
    }

    fn debug(&self, message: &str) {
        crate::logging::ext_debug(message);
    }
}

/// Answer `ctx.modelRegistry.getError()` with the loader's recorded error.
struct PirModelsJsonError;

impl host_seams::ModelsJsonErrorProvider for PirModelsJsonError {
    fn models_json_load_error(&self) -> Option<String> {
        crate::ai::providers::models_json_load_error()
    }
}

/// Register this host's setup with the runtime crate.
///
/// Called once per process (from `pir-core`'s first runtime construction and
/// from the CLI/TUI entry points). The runtime crate runs the registered setup
/// inside its constructor, so a test or embedder that calls
/// `ExtensionRuntime::new` directly still gets the real seams.
pub fn register() {
    pir_js_runtime::host_seams::install_host_setup(Arc::new(install));
}

/// Install every seam this host provides.
///
/// Idempotent: the runtime crate keeps the first implementation installed and
/// ignores later calls, so a second invocation costs one `OnceLock::set` miss.
#[cfg(feature = "extensions")]
pub fn install() {
    host_seams::install_system_prompt_renderer(Arc::new(PirSystemPromptRenderer));
    host_seams::install_models_json_error_provider(Arc::new(PirModelsJsonError));
    host_seams::install_diagnostic_sink(Arc::new(PirDiagnosticSink));
    crate::extensions::host_ext::install();
    install_limits_source();
}

/// The engine-free half: a build without `extensions` still answers the
/// prompt/models seams (they are pure data), it just has no JS runtime to ask.
#[cfg(not(feature = "extensions"))]
pub fn install() {
    host_seams::install_system_prompt_renderer(Arc::new(PirSystemPromptRenderer));
    host_seams::install_models_json_error_provider(Arc::new(PirModelsJsonError));
    host_seams::install_diagnostic_sink(Arc::new(PirDiagnosticSink));
    install_limits_source();
}

/// Feed the runtime the `extensionLimits` section of the global settings.
///
/// The runtime resolves its own resource limits and must not know where a host
/// keeps settings; this hands it the reader. `SettingsManager::load` is called
/// per resolution (runtime construction is not a hot path) so a settings edit
/// is picked up by the next runtime without any invalidation protocol.
fn install_limits_source() {
    pir_js_runtime::limits::install_global_limits_source(Arc::new(|| {
        Some(crate::extensions::limits::global_settings_from_dir(
            &crate::ai::providers::agent_dir(),
        ))
    }));
}
