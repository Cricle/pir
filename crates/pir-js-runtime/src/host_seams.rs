//! Host seams the runtime needs but must not depend on.
//!
//! `pir-js-runtime` implements the JS engine and the Node surface. A few host
//! functions reach into policy that belongs to a *front end* (how a system
//! prompt renders, which npm roots exist), and the runtime must work without
//! one. Those seams live here: a host installs an implementation, and every
//! method has a null default that answers "not available".
//!
//! The pattern mirrors [`crate::pir_node::NodeHooks`]: the runtime calls the
//! trait, never the host, and a standalone embedder keeps the defaults.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value as JsonValue;

/// System-prompt rendering policy (`ctx.getSystemPromptOptions` /
/// `before_agent_start.systemPromptOptions`).
///
/// Rendering applies session-specific rules (the performance profile, prompt
/// sections, skill injection) that only the agent front end knows. The default
/// implementation returns `None`, which the host function turns into "no
/// rendered prompt" rather than a wrong one.
pub trait SystemPromptRenderer: Send + Sync {
    /// Render one serialized `BuildSystemPromptOptions` object into the prompt
    /// text the session would use, or `None` when the shape is not an object.
    fn render_json(&self, value: &JsonValue, package_dir: Option<&Path>) -> Option<String>;
}

/// The default render: no front end, so there is nothing to render.
pub struct NullSystemPromptRenderer;

impl SystemPromptRenderer for NullSystemPromptRenderer {
    fn render_json(&self, _value: &JsonValue, _package_dir: Option<&Path>) -> Option<String> {
        None
    }
}

type RendererSlot = std::sync::OnceLock<Arc<dyn SystemPromptRenderer>>;

static SYSTEM_PROMPT_RENDERER: RendererSlot = std::sync::OnceLock::new();

/// Install the system-prompt renderer (idempotent; the first install wins).
pub fn install_system_prompt_renderer(renderer: Arc<dyn SystemPromptRenderer>) {
    let _ = SYSTEM_PROMPT_RENDERER.set(renderer);
}

/// Render through the installed renderer, or the null default.
#[cfg_attr(not(feature = "js-engine"), allow(dead_code))]
pub(crate) fn render_system_prompt_json(
    value: &JsonValue,
    package_dir: Option<&Path>,
) -> Option<String> {
    SYSTEM_PROMPT_RENDERER
        .get()
        .map(|renderer| renderer.render_json(value, package_dir))
        .unwrap_or(None)
}

/// Extra host-function registration a front end appends to `__pir_host`.
///
/// The base registration (node builtins, stdio, js-jit, context/tool/module
/// read surfaces) lives in the runtime. A few entries are session- or
/// plugin-shaped — `executeTool` (the nested-tool executor), the codemode
/// sandbox bridge, the SDK session-manager ops — and cannot be implemented
/// without the agent. A front end that has those installs an extension; the
/// standalone runtime installs none and the JS side sees the prelude's
/// fallbacks.
///
/// Called once per runtime, on the actor thread, after the base entries exist.
#[cfg(feature = "js-engine")]
pub trait HostFnExtension: Send + Sync {
    /// Register the front end's entries on `host`.
    ///
    /// `fence` is the runtime's own path fence: the effective roots a sandbox
    /// may touch plus the allow-list they came from. A front end whose host
    /// functions open files (the SDK session-manager ops do) must build its
    /// checks from these, so opening a transcript can never become a side door
    /// around the runtime path fence.
    fn register(
        &self,
        ctx: &rquickjs::Ctx<'_>,
        host: &rquickjs::Object<'_>,
        state: &std::sync::Arc<std::sync::Mutex<crate::runtime::RuntimeState>>,
        fence: HostPathFence,
    ) -> rquickjs::Result<()>;
}

/// The runtime's path fence, handed to a [`HostFnExtension`].
#[cfg(feature = "js-engine")]
#[derive(Clone)]
pub struct HostPathFence {
    /// Roots a sandbox may read/write (configured roots, agent dir, temp, cwd).
    pub effective_roots: std::sync::Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>,
    /// The allow-list those roots were derived from.
    pub allowed_roots: std::sync::Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>,
    /// The runtime's working directory.
    pub cwd: std::path::PathBuf,
}

#[cfg(feature = "js-engine")]
type HostFnSlot = std::sync::OnceLock<std::sync::Arc<dyn HostFnExtension>>;

#[cfg(feature = "js-engine")]
static HOST_FN_EXTENSION: HostFnSlot = std::sync::OnceLock::new();

/// Install the host-function extension (idempotent; the first install wins).
#[cfg(feature = "js-engine")]
pub fn install_host_fn_extension(extension: std::sync::Arc<dyn HostFnExtension>) {
    let _ = HOST_FN_EXTENSION.set(extension);
}

/// Run the installed extension, when there is one.
#[cfg(feature = "js-engine")]
pub(crate) fn apply_host_fn_extension(
    ctx: &rquickjs::Ctx<'_>,
    host: &rquickjs::Object<'_>,
    state: &std::sync::Arc<std::sync::Mutex<crate::runtime::RuntimeState>>,
    fence: HostPathFence,
) -> rquickjs::Result<()> {
    match HOST_FN_EXTENSION.get() {
        Some(extension) => extension.register(ctx, host, state, fence),
        None => Ok(()),
    }
}

/// The package dir a host is installed at (`PI_PACKAGE_DIR`, upstream
/// `getPackageDir`): the anchor of the default prompt's package docs.
///
/// `None` means "not installed as a package", which every consumer already
/// handles. Defaults to the same env lookup the CLI uses, so a standalone
/// embedder inherits the behaviour without wiring anything.
pub fn package_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("PI_PACKAGE_DIR")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
}
/// The models.json load error the most recent loader call recorded, if any.
///
/// The model catalog belongs to the agent, so the runtime cannot read the
/// error itself; `pir-core` installs a provider that reports what its loader
/// saw, and the JS `ctx.modelRegistry.getError()` host fn asks here. A
/// standalone runtime has no catalog and answers `None`.
pub trait ModelsJsonErrorProvider: Send + Sync {
    fn models_json_load_error(&self) -> Option<String>;
}

type ModelsErrorSlot = std::sync::OnceLock<std::sync::Arc<dyn ModelsJsonErrorProvider>>;

static MODELS_JSON_ERROR: ModelsErrorSlot = std::sync::OnceLock::new();

/// Install the provider (idempotent; the first install wins).
pub fn install_models_json_error_provider(provider: std::sync::Arc<dyn ModelsJsonErrorProvider>) {
    let _ = MODELS_JSON_ERROR.set(provider);
}

/// The installed provider's answer, `None` when nothing is installed.
pub fn models_json_load_error() -> Option<String> {
    MODELS_JSON_ERROR
        .get()
        .and_then(|provider| provider.models_json_load_error())
}

/// A front end's one-time setup, run before the first runtime is built.
///
/// [`install_host_fn_extension`], the prompt renderer and the models-error
/// provider are process-wide slots a host fills before constructing a runtime.
/// A host cannot rely on every construction path passing through its own
/// initializer — tests and embedders call `ExtensionRuntime::new` directly —
/// so it registers its setup here instead, and the runtime runs it once
/// inside `new_with_state`. Idempotent: the installer runs at most once per
/// process, and each slot keeps its own first-install-wins rule.
pub type HostSetup = std::sync::Arc<dyn Fn() + Send + Sync>;

type SetupSlot = std::sync::OnceLock<HostSetup>;
#[cfg_attr(not(feature = "js-engine"), allow(dead_code))]
type SetupRan = std::sync::OnceLock<()>;

// The installer that runs them is engine-only (`run_host_setup_once` is
// `js-engine`); an engine-free build keeps the slots registered so a host's
// `install_host_setup` still validates, but nothing reads them.
#[cfg_attr(not(feature = "js-engine"), allow(dead_code))]
static HOST_SETUP: SetupSlot = std::sync::OnceLock::new();
#[cfg_attr(not(feature = "js-engine"), allow(dead_code))]
static HOST_SETUP_RAN: SetupRan = std::sync::OnceLock::new();

/// Register the front end's setup (first install wins).
pub fn install_host_setup(setup: HostSetup) {
    let _ = HOST_SETUP.set(setup);
}

/// Run the registered setup, at most once per process. Called by the runtime
/// constructor before it registers any host function.
#[cfg(feature = "js-engine")]
pub(crate) fn run_host_setup_once() {
    let Some(setup) = HOST_SETUP.get() else {
        return;
    };
    if HOST_SETUP_RAN.set(()).is_ok() {
        setup();
    }
}

/// Where routed extension/plugin diagnostics go.
///
/// A host with a logging layer (pir's `logging` module: one `tracing`
/// subscriber, repeat-collapse, a file in the TUI) owns the destination; the
/// standalone runtime falls back to stderr. Levels match the host's
/// `DiagnosticLevel`, so a routed `process.stdout.write` keeps the severity
/// it had before the runtime moved out.
pub trait DiagnosticSink: Send + Sync {
    /// Informational diagnostic (extension `stdout`, `[ext] stdout: …`).
    fn info(&self, message: &str);
    /// Warning diagnostic (extension `stderr`, `[ext] stderr: …`).
    fn warn(&self, message: &str);
    /// Debug diagnostic (host-op chatter under `PIR_EXT_DIAG`).
    fn debug(&self, message: &str);
}

type DiagnosticSlot = std::sync::OnceLock<Arc<dyn DiagnosticSink>>;

static DIAGNOSTIC_SINK: DiagnosticSlot = std::sync::OnceLock::new();

/// Install the host's diagnostic sink (first install wins).
pub fn install_diagnostic_sink(sink: Arc<dyn DiagnosticSink>) {
    let _ = DIAGNOSTIC_SINK.set(sink);
}

/// Route one informational diagnostic through the installed sink, else stderr.
pub fn diag_info(message: &str) {
    match DIAGNOSTIC_SINK.get() {
        Some(sink) => sink.info(message),
        None => eprintln!("{message}"),
    }
}

/// Route one warning diagnostic through the installed sink, else stderr.
pub fn diag_warn(message: &str) {
    match DIAGNOSTIC_SINK.get() {
        Some(sink) => sink.warn(message),
        None => eprintln!("{message}"),
    }
}

/// Route one debug diagnostic through the installed sink, else nothing.
pub fn diag_debug(message: &str) {
    match DIAGNOSTIC_SINK.get() {
        Some(sink) => sink.debug(message),
        None => {}
    }
}
