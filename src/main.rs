use std::io::IsTerminal;

use pir::coding_agent::cli::{
    lossy_arg, preprocess_args, AppMode, AuthCommand, Cli, Command, Mode, ModelsCommand,
};
use pir::coding_agent::session_resolve::{resolve_session_plan, SessionPlan};
use pir::coding_agent::{OutputMode, PrintOptions};
use pir::config::settings::SettingsManager;
use pir::config::trust::{resolve_run_trust, ProjectTrustStore};
use pir::Result;

#[path = "main_cli/cli_commands.rs"]
mod cli_commands;
// PIR-TUI-020: the instrumented global allocator is registered in this *bin*
// crate, never in the library — see `main_alloc.rs`.
#[path = "main_cli/cli_preprocess.rs"]
mod cli_preprocess;

// Allocator A/B switch (`--features mimalloc-alloc`, OFF by default). A
// binary can declare exactly one `#[global_allocator]`, so enabling mimalloc
// replaces `main_alloc.rs`'s tracing allocator for this build; the default
// build is unchanged. Registering the allocator is safe code — only the
// `GlobalAlloc` implementation lives in the crate.
#[cfg(feature = "mimalloc-alloc")]
#[global_allocator]
static GLOBAL_ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(feature = "tui", not(feature = "mimalloc-alloc")))]
#[path = "main_alloc.rs"]
mod main_alloc;
// `pir js` runs scripts on the embedded QuickJS runtime, so the whole module
// (and its `include_str!` of the script boot overlay) is an `extensions`-only
// surface. `run_mode` reports the missing feature at runtime instead.
// `pir foreman` follows its mode plugin (`foreman`), not the `subagent` tool
// it delegates through — see the `Commands::Foreman` gate.
#[cfg(feature = "foreman")]
#[path = "main_cli/foreman_mode.rs"]
mod foreman_mode;
#[cfg(feature = "sdk")]
#[path = "main_cli/image_mode.rs"]
mod image_mode;
#[cfg(feature = "extensions")]
#[path = "main_cli/js_mode.rs"]
mod js_mode;
#[path = "main_cli/print_mode.rs"]
mod print_mode;
#[path = "main_cli/run_mode.rs"]
mod run_mode;
#[cfg(all(feature = "durable", feature = "session"))]
#[path = "main_cli/task_mode.rs"]
mod task_mode;
#[path = "main_cli/tui_trace.rs"]
mod tui_trace;

// Internal cross-module helpers (private to this crate root tree).
use cli_commands::{run_export, run_list_models};
use cli_preprocess::{
    resolve_extension_paths, resolve_project_trust_for_run, resolve_run_session_plan,
    resolve_session_dir,
};
#[cfg(feature = "tui")]
use print_mode::resolve_interactive_tool_selection;
use print_mode::{run_print_mode, PrintModeRequest};
use run_mode::run;
use tui_trace::{rotate_tui_trace_log, validate_tui_mode, TUI_TRACE_LOG_MAX_BYTES};

/// Feature-off runtime diagnostic shared by `main_cli/run_mode.rs`'s
/// `#[cfg(not(feature = "..."))]` arms. The default `full` feature set
/// compiles every call site out, so this is only reachable in trimmed builds.
#[allow(dead_code)]
pub(crate) fn missing_feature(name: &str, feature: &str) -> anyhow::Error {
    anyhow::anyhow!("`{name}` is unavailable: this build was built without the `{feature}` feature")
}

/// Windows gives the main thread a 1 MiB stack, and the clap command tree
/// (`Cli`'s 60+ flags plus the subcommand trees) overflows it in debug
/// builds, where unoptimized stack frames are much larger. Run the whole
/// program on a thread with a generous stack instead of on the main thread.
/// The budget is shared with `pir js`'s script thread
/// (`env_daemon::stack_budget_bytes`), so the two deeply-recursive entry
/// points cannot drift apart.
fn main() -> Result<()> {
    // A deleted working directory must not crash startup with an opaque OS
    // error (upstream main.ts:591-603).
    pir::coding_agent::cli::check_startup_cwd(std::env::current_dir())?;
    // The engine owns no renderer: install the terminal front end's hooks so
    // theme-aware `--export`, contributed theme files and the migration
    // keypress pause keep working in `pir` (the TUI itself installs them again
    // defensively when it starts).
    #[cfg(feature = "tui")]
    pir::tui::install_host_hooks();
    let worker = std::thread::Builder::new()
        .name("pir-main".to_owned())
        .stack_size(pir::env_daemon::stack_budget_bytes(cfg!(debug_assertions)))
        .spawn(run_on_worker)?;
    match worker.join() {
        Ok(result) => result,
        // The panic hook already reported the panic on the worker thread;
        // resume it here so the process exits with the panic status.
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// The program body on the big-stack worker thread: the `#[tokio::main]`
/// default runtime, driven by the worker thread itself.
///
/// The runtime is capped for small devices: worker count is tokio's own
/// one-per-core default unless `PIR_TOKIO_WORKERS` overrides it, and the
/// blocking pool (tokio's default 512 threads x 2 MiB of reserved stack) is
/// sized from the core count with `PIR_TOKIO_MAX_BLOCKING` as the override.
fn run_on_worker() -> Result<()> {
    // Publish the CLI flag → environment handoff while this is still the only
    // live thread: `std::env::set_var` is unsound once another thread may call
    // `getenv`, and `builder.build()` starts the runtime's workers. The main
    // thread is parked in `join()` here, so nothing reads the environment
    // concurrently.
    run_mode::apply_startup_env();
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    if let Some(workers) = pir::env_daemon::tokio_worker_count() {
        builder.worker_threads(workers);
    }
    builder.max_blocking_threads(pir::env_daemon::tokio_max_blocking_threads());
    builder.build()?.block_on(run())
}
