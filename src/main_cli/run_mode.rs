use super::*;

// CLI output must not panic when a pipe consumer goes away. Rust's
// `println!`/`eprintln!` panic on `BrokenPipe`; these shadowing macros write
// fallibly instead. stdout ends the process quietly on a closed pipe (the
// conventional `| head` behavior); stderr diagnostics are dropped when their
// stream is gone.
macro_rules! println {
    ($($arg:tt)*) => {{
        if let Err(error) = pir::coding_agent::output::write_stdout_line(&format!($($arg)*)) {
            pir::coding_agent::output::exit_stdout_error(error);
        }
    }};
}

macro_rules! print {
    ($($arg:tt)*) => {{
        if let Err(error) = pir::coding_agent::output::write_stdout_text(&format!($($arg)*)) {
            pir::coding_agent::output::exit_stdout_error(error);
        }
    }};
}

macro_rules! eprintln {
    ($($arg:tt)*) => {{
        let _ = pir::coding_agent::output::write_stderr_line(&format!($($arg)*));
    }};
}

/// The environment a parsed CLI publishes to the rest of the process.
///
/// Split out of [`apply_startup_env`] so the flag mapping is testable without
/// mutating the process environment.
#[derive(Debug, Default, PartialEq, Eq)]
struct StartupEnv {
    perf_profile: Option<String>,
    check: Option<String>,
    offline: bool,
    verbose: bool,
    no_context_files: bool,
}

/// `pir task` carries its checks through the durable `CheckSpec`, never the
/// mode plugin's `PIR_CHECK` floor. `Command::Task` only exists with
/// `durable + session`, so the match must be gated the same way (an ungated
/// arm breaks the slim `--features cli` build).
fn task_run_owns_checks(cli: &Cli) -> bool {
    #[cfg(all(feature = "durable", feature = "session"))]
    {
        matches!(cli.command, Some(Command::Task { .. }))
    }
    #[cfg(not(all(feature = "durable", feature = "session")))]
    {
        let _ = cli;
        false
    }
}

fn startup_env(cli: &Cli) -> StartupEnv {
    StartupEnv {
        perf_profile: cli.perf_profile.clone(),
        // Newline-joined so a command containing spaces survives the trip
        // without a second encoding (the mode plugin splits on `\n`).
        check: (!cli.check.is_empty() && !task_run_owns_checks(cli)).then(|| cli.check.join("\n")),
        offline: cli.offline,
        verbose: cli.verbose,
        no_context_files: cli.no_context_files,
    }
}

/// Internal child-process entries `run()` handles on the RAW argv before clap
/// (`js`, `env-daemon`, `mcp-sd`, `__brush`, `__jobs-supervise`,
/// `__codemode-worker`, native `grep`/`sed`) plus the node-style
/// `pir <script.js>` spelling.
///
/// They own their argv/stdio, never parse the flag surface, and historically
/// never observed `--offline`/`--verbose`/… through the environment, so
/// [`apply_startup_env`] leaves their environment alone.
fn raw_entry_owns_argv(raw_args: &[String]) -> bool {
    let Some(first) = raw_args.first().map(String::as_str) else {
        return false;
    };
    if matches!(
        first,
        "__jobs-supervise"
            | "js"
            | "env-daemon"
            | "mcp-sd"
            | "__brush"
            | "__codemode-worker"
            | "grep"
            | "sed"
    ) {
        return true;
    }
    #[cfg(feature = "extensions")]
    if crate::js_mode::node_style_invocation(raw_args).is_some() {
        return true;
    }
    false
}

/// Publish the CLI flag → environment handoff BEFORE the multi-thread runtime
/// exists.
///
/// `std::env::set_var` is documented as unsound while another thread may call
/// `getenv` (Rust 2024 marks it `unsafe`). `run()` used to mutate the
/// environment after `run_on_worker` had already built the Tokio runtime, with
/// every worker thread live. The values are now applied on the `pir-main`
/// worker thread before `Builder::build`, while the main thread is parked in
/// `join()` — no other thread that reads the environment is running.
///
/// `run()` still *validates* `--check` values (empty/newline) before anything
/// reads `PIR_CHECK`, but it no longer mutates the environment.
pub(super) fn apply_startup_env() {
    // Upstream `cli/setup.ts:6-7` / `rpc-entry.ts:7-8`: extensions, hooks and
    // child tools detect that they run under the coding agent. Set before any
    // resource or extension load so first-turn scripts observe it too.
    std::env::set_var("PI_CODING_AGENT", "true");
    std::env::set_var("AI_AGENT", "pi");

    let raw_args: Vec<String> = std::env::args_os().skip(1).map(lossy_arg).collect();
    if raw_entry_owns_argv(&raw_args) {
        return;
    }
    // The same preprocessing + parse `run()` performs, read only for the
    // flags. A parse failure (help, version, bad flag) is reported by `run()`
    // through the upstream exit path, so there is nothing to publish here.
    let (args, _unknown_flags) = preprocess_args(raw_args);
    let mut args = args;
    // clap's parse_from expects argv[0] first.
    args.insert(
        0,
        std::env::args_os()
            .next()
            .map(lossy_arg)
            .unwrap_or_else(|| "pir".to_string()),
    );
    let Ok(cli) = pir::coding_agent::cli::parse_cli(&args) else {
        return;
    };
    let env = startup_env(&cli);
    if let Some(profile) = env.perf_profile {
        // Process-local only; the settings file is never rewritten.
        std::env::set_var("PIR_PERF_PROFILE", profile);
    }
    if let Some(check) = env.check {
        std::env::set_var("PIR_CHECK", check);
    }
    if env.offline {
        std::env::set_var("PI_OFFLINE", "1");
    }
    if env.verbose {
        if std::env::var_os("RUST_LOG").is_none() {
            std::env::set_var("RUST_LOG", "debug");
        }
        std::env::set_var("PIR_VERBOSE", "1");
    }
    if env.no_context_files {
        std::env::set_var(pir::coding_agent::context::NO_CONTEXT_FILES_ENV, "1");
    }
}

pub(super) async fn run() -> Result<()> {
    // This process is the `pir` binary: the shell tools may spawn it as the
    // embedded shell (`__brush`). Library hosts never set this, so a test or
    // SDK embedder keeps spawning the external shell instead of handing
    // `__brush` to a program that does not understand it.
    #[cfg(feature = "brush")]
    pir::shell_embed::mark_host_binary();
    // Upstream-style argv preprocessing: bundled short flags, unknown
    // `--flag[=value]` collection for extensions. `args_os` + lossy
    // conversion: `env::args` panics on non-UTF-8 argv.
    let mut benchmark = pir::config::timings::StartupTimings::new();
    let raw_args: Vec<String> = std::env::args_os().skip(1).map(lossy_arg).collect();
    // `pir __jobs-supervise`: the detached supervisor spawned by
    // `JobStore::spawn`. Intercepted on the RAW argv before settings/tracing
    // setup: it owns the job's log and must not contend for the parent's
    // terminal or config locks.
    #[cfg(feature = "jobs")]
    if raw_args.first().map(String::as_str) == Some("__jobs-supervise") {
        std::process::exit(pir::jobs::run_supervisor(&raw_args[1..]));
    }
    // `pir js <file> [args...]`: the subprocess script runner (node-compat
    // roadmap item B). Intercepted BEFORE argv preprocessing — script
    // arguments are verbatim `process.argv` material, so an unknown
    // `--flag=value` must reach the script rather than the extension-flag
    // collector (the same reason the hidden codemode worker intercepts
    // early). No settings/trust/migrations/tracing setup and no extension
    // loading: a script run owns the process stdio and only loads its own
    // entry file (see `js_mode.rs`).
    if raw_args.first().map(String::as_str) == Some("js") {
        #[cfg(feature = "extensions")]
        {
            let code = crate::js_mode::run(&raw_args[1..]);
            std::process::exit(code);
        }
        #[cfg(not(feature = "extensions"))]
        {
            eprintln!(
                "Error: `pir js` is unavailable: this build was built without the `extensions` feature"
            );
            std::process::exit(1);
        }
    }
    // `pir [node flags] <script>` / `pir <script>`: the same script runner
    // reached through Node's respawn shape (`spawn(process.execPath, …)`),
    // which test harnesses and worker pools use. `node_style_invocation` returns
    // `Some` only when every leading option is a V8-only no-op here and the
    // first positional is an existing JS/TS file, so prompts and the pi
    // subcommand grammar are untouched.
    #[cfg(feature = "extensions")]
    if let Some((exec_argv, argv)) = crate::js_mode::node_style_invocation(&raw_args) {
        let code = crate::js_mode::run_with_exec_argv(&argv, &exec_argv);
        std::process::exit(code);
    }
    // `pir env-daemon serve --token <hex>`: the built-in pi-env protocol-v1
    // daemon (upstream `packages/env/daemon`, argv shape preserved). The env
    // SDK shim spawns `<current_exe> env-daemon …` and speaks the framed v1
    // protocol over stdio; upstream pi-env clients can deploy pir as their
    // daemon the same way. Intercepted on the RAW argv — like `js`, before
    // argv preprocessing — so `--token <hex>` is never swallowed by the
    // unknown-flag collector, and before clap so the subcommand stays out of
    // `--help`. See `pir::env_daemon`.
    if raw_args.first().map(String::as_str) == Some(pir::env_daemon::DAEMON_SUBCOMMAND) {
        #[cfg(feature = "env-daemon")]
        {
            std::process::exit(pir::env_daemon::run_main(&raw_args[1..]));
        }
        // The daemon half is a feature, but the subcommand is intercepted
        // before clap in every profile: report the documented missing-feature
        // error instead of an unrecognized subcommand (the `pir js` pattern).
        #[cfg(not(feature = "env-daemon"))]
        {
            eprintln!(
                "Error: `pir env-daemon` is unavailable: this build was built without the `env-daemon` feature"
            );
            std::process::exit(1);
        }
    }
    // `pir mcp-sd [--root <dir>]`: the built-in `sd` (search & replace) MCP
    // server hosted by this same executable (single-binary policy; rmcp's
    // server half). Intercepted on the RAW argv like `js`/`env-daemon`: the
    // MCP client that spawns it owns stdout, so the process must write
    // nothing there but JSON-RPC frames, and starting before argv
    // preprocessing/clap keeps the subcommand out of `--help` and keeps
    // settings, trust, migrations, extension loading and tracing setup from
    // touching this process's stdio. See `pir::mcp::server`.
    #[cfg(feature = "mcp-sd")]
    if raw_args.first().map(String::as_str) == Some(pir::mcp::server::SUBCOMMAND) {
        std::process::exit(pir::mcp::server::run_main(&raw_args[1..]).await);
    }
    // `mcp` is on but the built-in server is not: `pir::mcp::server` is gated
    // on `mcp-sd`, so the arm above is not compiled here. Keep the exact
    // missing-feature diagnostic instead of a clap "unrecognized subcommand".
    #[cfg(all(feature = "mcp", not(feature = "mcp-sd")))]
    if raw_args.first().map(String::as_str) == Some("mcp-sd") {
        eprintln!(
            "Error: `pir mcp-sd` is unavailable: this build was built without the `mcp-sd` feature"
        );
        std::process::exit(1);
    }
    // No MCP client either: the subcommand is intercepted before clap in every
    // profile, so report the missing feature rather than letting an
    // unrecognized subcommand error out on argv that is valid in `full`.
    #[cfg(not(feature = "mcp"))]
    if raw_args.first().map(String::as_str) == Some("mcp-sd") {
        eprintln!(
            "Error: `pir mcp-sd` is unavailable: this build was built without the `mcp` feature"
        );
        std::process::exit(1);
    }
    // `pir __brush [-c <script>]`: the embedded brush shell the shell pool
    // spawns instead of Git Bash. Intercepted on the RAW argv (like
    // `__codemode-worker`): it is an internal child-process entry, and the
    // pooled member owns its stdio, so nothing may run before it.
    #[cfg(feature = "brush")]
    if raw_args.first().map(String::as_str) == Some("__brush") {
        let code = match pir::shell_embed::run_brush_main(&raw_args[1..]) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("pir __brush: {error}");
                1
            }
        };
        std::process::exit(code);
    }
    #[cfg(not(feature = "brush"))]
    if raw_args.first().map(String::as_str) == Some("__brush") {
        return Err(missing_feature("pir __brush", "brush"));
    }
    // Native `grep`/`sed`: standalone commands that own their argv
    // and stdio (see `native_cli`). Intercept them on the RAW argv — like
    // `js`/`env-daemon` — so a grep invocation neither parses the 60+ flag
    // CLI surface nor runs migrations/settings/trust/package discovery before
    // doing its one job. The clap arms below still serve the
    // global-flags-before-subcommand spelling (`pir --verbose grep …`).
    if let Some(command) = raw_args.first().map(String::as_str) {
        let native = match command {
            "grep" => Some(pir::native_cli::run_grep as fn(&[String]) -> pir::Result<()>),
            "sed" => Some(pir::native_cli::run_sed as fn(&[String]) -> pir::Result<()>),
            _ => None,
        };
        if let Some(run) = native {
            if let Err(error) = run(&raw_args[1..]) {
                eprintln!("pir {command}: {error}");
                std::process::exit(1);
            }
            std::process::exit(0);
        }
    }
    let (mut args, unknown_flags) = preprocess_args(raw_args);
    // clap's parse_from expects argv[0] first.
    args.insert(
        0,
        std::env::args_os()
            .next()
            .map(lossy_arg)
            .unwrap_or_else(|| "pir".to_string()),
    );
    // Hidden codemode worker entry (upstream worker-process isolation): the
    // codemode plugin spawns `<current_exe> __codemode-worker` and drives a
    // versioned JSON-lines sandbox protocol over stdio. Intercepted BEFORE
    // clap parsing so the subcommand stays out of `--help` (and never
    // collides with the public subcommands); see
    // `pir::plugins::codemode::worker`.
    #[cfg(feature = "codemode")]
    if args.len() == 2 && args[1] == pir::plugins::codemode::worker::WORKER_SUBCOMMAND {
        return pir::plugins::codemode::worker::run_worker_main();
    }
    // The worker is an internal child-process entry only the codemode plugin
    // spawns; without `codemode` there is no plugin to spawn it. Keep the
    // name out of clap's error path with the same explicit missing-feature
    // message the other compiled-out entry points use.
    #[cfg(not(feature = "codemode"))]
    if args.len() == 2 && args[1] == "__codemode-worker" {
        return Err(missing_feature("pir __codemode-worker", "codemode"));
    }
    // Parse with explicit exit-code control (upstream main.ts): `--help`
    // exits 0, parse errors exit 1 (upstream prints `Unknown option: …` and
    // exits 1), and `-v`/`--version` prints ONLY the semver (main.ts:634-637).
    //
    // The parse goes through `pir::coding_agent::cli::parse_cli`, which applies
    // the upstream print-surface grammar: when `--print`/`-p` or
    // `--mode json|text` explicitly selects the print host, a positional that
    // spells a subcommand stays a PROMPT (PIR-BIN-030). Bare `pir version`,
    // `pir config …`, `pir models`, `pir print "<prompt>"` and `--mode rpc`
    // keep the normal subcommand grammar.
    let mut cli = match pir::coding_agent::cli::parse_cli(&args) {
        Ok(cli) => cli,
        Err(error) => {
            use clap::error::ErrorKind;
            match error.kind() {
                ErrorKind::DisplayVersion => {
                    println!("{}", env!("CARGO_PKG_VERSION"));
                    std::process::exit(0);
                }
                ErrorKind::DisplayHelp => {
                    let _ = error.print();
                    std::process::exit(0);
                }
                _ => {
                    let _ = error.print();
                    std::process::exit(1);
                }
            }
        }
    };
    cli.unknown_flags = unknown_flags;
    // `--perf-profile` was published to `PIR_PERF_PROFILE` by
    // `apply_startup_env` before the runtime started (process-local only; the
    // settings file is never rewritten).
    // Task checks travel through the durable `CheckSpec`, never the mode
    // plugin's verification floor, so the process-wide handoff is never armed
    // for `pir task`. Skipping the set is stronger than the task host
    // removing it later: nothing between parse and `task_mode` (an extension
    // observing the environment included) can see a stale `--check` lease.
    let task_owns_checks = task_run_owns_checks(&cli);
    if !cli.check.is_empty() && !task_owns_checks {
        // `PIR_CHECK` (like `PIR_PERF_PROFILE`) is published by
        // `apply_startup_env` before the runtime starts; the mode plugin reads
        // it when it arms the verification floor. Newline-joined so a command
        // containing spaces survives the trip without a second encoding.
        //
        // PIR-BIN-123: validate the values here, BEFORE the encoding turns
        // them into something else. `PIR_CHECK` separates commands with `\n`
        // and the mode plugin drops blank lines, so an empty value would be
        // filtered out and the flag would silently become a no-op while the
        // run still reports success; a value containing a newline would
        // round-trip as several commands, and a model running only one of
        // them could satisfy the gate. Both are silent reinterpretations of
        // a user-declared correctness gate, so refuse them with the fix in
        // the message. (`pir task` is exempt: its checks travel through
        // `CheckSpec` and are executed as one script each.)
        if let Some(index) = cli
            .check
            .iter()
            .position(|command| command.trim().is_empty())
        {
            eprintln!(
                "Error: --check value #{} is empty; a declared check must be a command that can \
                 run and exit 0 (omit the flag if you do not want a check)",
                index + 1
            );
            std::process::exit(1);
        }
        if let Some(index) = cli
            .check
            .iter()
            .position(|command| command.contains('\n') || command.contains('\r'))
        {
            eprintln!(
                "Error: --check value #{} contains a newline, which the check handoff uses as \
                 its command separator; pass each command as its own --check, or join them with \
                 `&&` / a script file so one value stays one command",
                index + 1
            );
            std::process::exit(1);
        }
        // The value itself was published to `PIR_CHECK` by
        // `apply_startup_env` before the runtime started; validation stays
        // here so nothing reads the handoff before the value is known-good.
    }

    // Upstream main.ts post-parse validation: every failure prints
    // `Error: …` and exits 1 before any mode work starts. (The provider rule
    // internally exempts `auth` subcommands, which own their --provider.)
    if let Err(message) = pir::coding_agent::cli::validate_parsed_flags(&cli) {
        eprintln!("Error: {message}");
        std::process::exit(1);
    }
    benchmark.time("parseArgs");

    // `--offline` published `PI_OFFLINE=1`, and `--verbose` published
    // `PIR_VERBOSE=1` (plus `RUST_LOG=debug` when it was unset), in
    // `apply_startup_env` — before the runtime existed, so nothing is mutated
    // here. The variables still disable startup network operations and force
    // verbose startup tracing / the `quietStartup` override
    // (upstream `options.verbose`).

    // F16: when the interactive TUI is about to run, tracing must not write
    // stderr — the TUI owns the terminal surface and stray records
    // (--verbose debug output, catalog-refresh warnings) corrupt the
    // fullscreen/regular frames. Route tracing into `<agentDir>/pir.log`
    // (size-capped at startup, one rotated generation). json/rpc/print modes
    // keep stderr: json/rpc speak the protocol over stdio and a stray record
    // on stdout would corrupt the stream; print surfaces errors on stderr.
    let app_mode_tui = {
        let stdin_tty = std::io::stdin().is_terminal();
        let stdout_tty = std::io::stdout().is_terminal();
        cli.entry_plan(stdin_tty, stdout_tty).app_mode
            == pir::coding_agent::cli::AppMode::Interactive
    };
    // The embedded JS runtime logs through the host tracing destination.
    // exception at INFO (`Exception raised: PyBaseException`) — normal
    // control flow inside the frozen stdlib, and pure noise on the CLI's
    // stderr. `rmcp=warn` likewise keeps the MCP client's expected lifecycle
    // ("Service initialized as client", "task cancelled") off every
    // `mcp list` / prompt invocation unless the user opts into RUST_LOG.
    // Warnings and errors still surface in both cases.
    let log_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,rmcp=warn"));
    if app_mode_tui {
        let log_path = pir::coding_agent::context::agent_dir().join("pir.log");
        rotate_tui_trace_log(&log_path, TUI_TRACE_LOG_MAX_BYTES);
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            Ok(log_file) => {
                tracing_subscriber::fmt()
                    .with_env_filter(log_filter)
                    .with_writer(std::sync::Arc::new(log_file))
                    .init();
            }
            Err(error) => {
                // No usable log file (read-only agent dir?): stderr is the
                // lesser evil over losing tracing entirely.
                eprintln!(
                    "pir: tracing to stderr (cannot open log {}: {error})",
                    log_path.display()
                );
                tracing_subscriber::fmt()
                    .with_env_filter(log_filter)
                    // Swallow writer errors: the subscriber reacts to a
                    // failed write with its own `eprintln!`, which panics
                    // when stderr is a closed pipe.
                    .with_writer(pir::coding_agent::output::lossy_stderr_writer)
                    .init();
            }
        }
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(log_filter)
            // See the TUI fallback above: never let a closed stderr turn a
            // diagnostic into a panic inside tracing-subscriber.
            .with_writer(pir::coding_agent::output::lossy_stderr_writer)
            .init();
    }

    // `--list-models [search]` metadata fast path. Model metadata lives in
    // `settings.json`/`models.json`/the built-in catalog; nothing below this
    // point is needed to print it. In particular the normal startup path would
    // resolve the extension plan (which scans settings/discovery directories
    // and can spawn `npm install`/`git clone` for configured packages), run
    // the trust-extension bootstrap, validate every extension, and install
    // packages before reaching the `--list-models` arm. Metadata commands
    // must never pay those costs. Trust is still resolved through the
    // metadata policy (stored/default decision, never a selector) so a
    // trusted project's `models.json` provider settings stay visible, and
    // the settings diagnostics the command reports on stderr are preserved.
    //
    // `--help-extensions` inherently loads extensions (it prints what they
    // registered) and `--export` needs the resolved session directory, so
    // both keep the regular path.
    if cli.list_models.is_some() && !cli.help_extensions && cli.export.is_none() {
        let agent_dir = pir::coding_agent::context::agent_dir();
        let project_dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        // pi-compatible agent-dir bootstrap (upstream `core/auth-storage.ts`
        // `ensureFileExists` + `core/models-store.ts`): a normal startup leaves
        // `auth.json` and `models-store.json` as `{}`. Upstream runs the
        // legacy-credential migration BEFORE the credential store creates
        // `auth.json` (main.ts `runMigrations` before `createRuntime`), so the
        // metadata fast path migrates `oauth.json`/settings `apiKeys` first:
        // a fresh empty `auth.json` would otherwise suppress that migration.
        pir::config::migrations::migrate_auth_to_auth_json(&agent_dir);
        pir::coding_agent::agent_bootstrap::bootstrap_agent_dir(&agent_dir);
        let project_trusted = cli.trust_override().unwrap_or_else(|| {
            pir::extensions::project_trust::resolve_project_trust(&project_dir, &agent_dir)
        });
        let mut settings = SettingsManager::load(
            &agent_dir,
            &project_dir.join(".pi"),
            &project_dir,
            project_trusted,
        );
        // The normal startup path's full list (see line ~557): load errors
        // plus the PIR-BIN-072 per-field tolerant-parse warnings, deduplicated.
        // PIR-BIN-085: without `collect_settings_warnings` here,
        // `--list-models` silently dropped a typo'd settings leaf that
        // `pir models` (and every other host) reports for the same file.
        for diagnostic in pir::config::settings::deduplicate_diagnostics(
            pir::config::settings::collect_settings_diagnostics(&mut settings)
                .into_iter()
                .chain(pir::config::settings::collect_settings_warnings(&settings))
                .collect(),
        ) {
            eprintln!("{}", diagnostic.stderr_line());
        }
        let search = cli
            .list_models
            .as_deref()
            .filter(|search| !search.is_empty());
        return run_list_models(search, &settings);
    }

    let mut config = pir::config::Config::from_env();

    // `--no-context-files` published `PIR_NO_CONTEXT_FILES=1` in
    // `apply_startup_env` (before the runtime started); the shared facade
    // reads the same switch, so discovery stays disabled process-wide.

    let mode = cli.mode();
    let agent_dir = pir::coding_agent::context::agent_dir();
    let project_dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));

    // One-time startup migrations (upstream main.ts:668 `runMigrations(cwd)`):
    // legacy auth storage → `auth.json`, stray agent-root session files into
    // the per-cwd session directories, managed binaries `tools/` → `bin/`,
    // and `commands/` → `prompts/` plus deprecation-warning collection.
    // pir's `keybindings.json` migration stays in its loader
    // (src/config/keybindings.rs) — not duplicated here.
    // The collected deprecation warnings are shown by the interactive hosts
    // only; a build without `tui` runs the migrations for their side effects
    // and never reads the result.
    #[cfg_attr(not(feature = "tui"), allow(unused_variables))]
    let migrations = pir::config::migrations::run_migrations(&project_dir);
    benchmark.time("runMigrations");

    // pi-compatible agent-dir bootstrap (upstream `core/auth-storage.ts`
    // `ensureFileExists` + `core/models-store.ts`): a normal startup leaves
    // `<agentDir>/auth.json` and `<agentDir>/models-store.json` as `{}`.
    // Runs AFTER migrations for the same reason upstream does: a fresh
    // `auth.json` would otherwise suppress the legacy-credential migration.
    if bootstraps_agent_dir(&cli) {
        pir::coding_agent::agent_bootstrap::bootstrap_agent_dir(&agent_dir);
    }

    // Fatal-panic persistence (upstream `core/crash-log.ts`): every panic —
    // including the TUI host's, whose hook chains into this one — appends a
    // bounded record to `<agentDir>/crashes.json` before the panic message
    // prints. The hook re-resolves the agent dir at panic time, matching the
    // crash notice's own live resolution (`take_unnotified_crash`), so the
    // two can never name different directories.
    pir::coding_agent::crash_log::install_hook();

    // Upstream entry contract (main.ts `resolveAppMode` + `parseArgs`):
    // resolve the app mode from the TTY state and the `-p/--print` flag, and
    // split the positional messages from `@file` arguments. `@file` + RPC is
    // a hard error (upstream main.ts:659).
    let stdin_tty = std::io::stdin().is_terminal();
    let stdout_tty = std::io::stdout().is_terminal();
    let entry = cli.entry_plan(stdin_tty, stdout_tty);
    if let Err(message) =
        pir::coding_agent::cli::validate_rpc_file_args(entry.app_mode, &entry.file_args)
    {
        eprintln!("Error: {message}");
        std::process::exit(1);
    }

    // Project trust (upstream `resolveProjectTrusted`) decides whether the
    // `.pi` settings/resources of this checkout load at all. Trust resolves
    // with the pre-stdin app mode (upstream runs the trust context before
    // `readPipedStdin`).
    let interactive = match &cli.command {
        Some(Command::Interactive) => entry.app_mode != AppMode::Rpc,
        Some(_) => false,
        None => entry.app_mode == AppMode::Interactive,
    };
    // The headless host's OUTPUT mode is part of its extension runtime
    // config (`"print"` vs `"json"`), not just how stdout is formatted:
    // `ctx.mode` and the runtime's protocol-safe stdio routing depend on it.
    // The strict validation parks its runtime for the print host, and the
    // handoff rejects any construction-field mismatch — so the validation
    // (and pre-trust bootstrap) config must derive this from the same host
    // decision the print path makes. `AppMode::Json` is set by `--mode json`
    // for both the bare entry shape and `pir print`.
    let print_output = super::cli_preprocess::headless_output_mode(entry.app_mode);
    // First-run setup (upstream main.ts:675-680): the experimental
    // theme/analytics dialog runs before the trust decision and before the
    // real settings load, so the chosen values apply to this same run. The
    // gate needs a real interactive TTY (`entry.app_mode`, not `interactive`:
    // `pir interactive` with piped stdin must not block on a prompt) and never
    // fires for a metadata command (`--list-models`/`--export`/
    // `--help-extensions`).
    if entry.app_mode == AppMode::Interactive
        && matches!(cli.command, None | Some(Command::Interactive))
        && !cli.is_metadata_command()
    {
        run_first_time_setup_if_needed(&agent_dir, &project_dir);
    }
    // Metadata commands (`--list-models`/`--export`/`--help-extensions`)
    // resolve trust through the stored/default decision even on a TTY:
    // upstream `trustPromptMode` is "print" for them, and a selector must
    // never appear before their output.
    //
    // Extensions are the FIRST trust input after the explicit CLI override
    // (upstream `resolveProjectTrusted`, project-trust.ts:47-71): run the
    // pre-trust pass over the user/global/CLI plan so a `project_trust`
    // handler can grant or deny the project before the store/policy decides.
    // This mirrors `ResourceLoader.loadProjectTrustExtensions`: project
    // settings and project extension paths stay out of the bootstrap plan,
    // and the runtime is disposable.
    // Only the mode hosts that actually load extensions resolve the plan
    // (print/interactive/rpc, plus the no-subcommand entry). Subcommands —
    // including `--export`, whose upstream path runs before extension
    // loading — must not scan settings/discovery directories or install
    // configured packages on the way to their own work.
    #[cfg(all(feature = "durable", feature = "session"))]
    let task_loads_extensions = matches!(cli.command, Some(Command::Task { .. }));
    #[cfg(not(all(feature = "durable", feature = "session")))]
    let task_loads_extensions = false;
    let host_loads_extensions = (matches!(
        cli.command,
        None | Some(Command::Interactive) | Some(Command::Print { .. }) | Some(Command::Rpc)
    ) || task_loads_extensions)
        && cli.export.is_none();
    let rpc_command = mode == Some(Mode::Rpc) || matches!(cli.command, Some(Command::Rpc));
    let mut bootstrap_settings: Option<SettingsManager> = None;
    // The pre-trust pass's live runtime: adopted below as the host runtime
    // when the final extension plan is identical (upstream reuses
    // `preTrustExtensions.runtime`), otherwise dropped after strict validation.
    let mut pre_trust_runtime: Option<(
        pir::extensions::ExtensionConfig,
        pir::extensions::ExtensionHandle,
    )> = None;
    if host_loads_extensions
        && cli.trust_override().is_none()
        && pir::extensions::project_trust::env_override_decision().is_none()
        && pir::config::trust::has_trust_requiring_project_resources(&project_dir)
    {
        let settings =
            SettingsManager::load(&agent_dir, &project_dir.join(".pi"), &project_dir, false);
        let config = super::cli_preprocess::extension_runtime_config(
            rpc_command,
            interactive,
            print_output,
            &project_dir,
        );
        // `load_extension_runtime_bootstrap` enables the UI fail-fast flag
        // around its `project_trust` dispatch (P2-EVENT3-02), so a handler's
        // `ctx.ui.select` cannot park on the 600 s dialog TTL without a sink.
        pre_trust_runtime = super::cli_preprocess::bootstrap_project_trust_extensions(
            &cli,
            &settings,
            config,
            entry.app_mode,
        )
        .await;
        // Reused below when the extension pass leaves the project untrusted:
        // it is exactly the manager the final trust state asks for.
        bootstrap_settings = Some(settings);
    }
    let project_trusted = resolve_project_trust_for_run(
        &cli,
        &agent_dir,
        cli.trust_prompt_has_ui(interactive) && stdin_tty && stdout_tty,
    );
    // Freeze this run's decision for every later consumer in the process:
    // `--approve`/`--no-approve` and the startup selector's session-only rows
    // have no other carrier, and the final extension load (which includes
    // project extensions once trust is granted) must not overwrite the
    // decision the gate used.
    pir::extensions::project_trust::pin_decision(&project_dir, project_trusted);

    let mut settings_manager = if project_trusted {
        // Trust granted between the bootstrap and the final read (an
        // extension decision or the selector): reload so the project scope
        // takes effect for this run.
        SettingsManager::load(&agent_dir, &project_dir.join(".pi"), &project_dir, true)
    } else {
        bootstrap_settings.unwrap_or_else(|| {
            SettingsManager::load(&agent_dir, &project_dir.join(".pi"), &project_dir, false)
        })
    };
    benchmark.time("loadSettings");
    // Upstream `collectSettingsDiagnostics` + `deduplicateDiagnostics`
    // (core/settings-diagnostics.ts, main.ts): every recorded settings load
    // failure becomes a warning diagnostic naming the file, and duplicates
    // (the startup and runtime managers can report the same file) collapse to
    // their first occurrence. Non-interactive paths print
    // `Warning: <message>` to stderr; the interactive TUI receives the same
    // list and shows one warning notice per diagnostic instead (upstream
    // interactive `showWarning`), so the stderr lines are not duplicated under
    // the alternate screen.
    //
    // The per-field tolerant-parse warnings ride the same list (PIR-BIN-072):
    // a wrong-typed leaf already fell back to its default, so the document
    // loaded and the run continues, but the user must be told that the value
    // they wrote is not in effect. They are a pir-only superset (upstream
    // reads every field independently and validates only the compaction token
    // settings), deduplicated with the load errors so a single bad file
    // reports each problem once.
    let startup_settings_diagnostics = pir::config::settings::deduplicate_diagnostics(
        pir::config::settings::collect_settings_diagnostics(&mut settings_manager)
            .into_iter()
            .chain(pir::config::settings::collect_settings_warnings(
                &settings_manager,
            ))
            .collect(),
    );
    if !interactive {
        for diagnostic in &startup_settings_diagnostics {
            eprintln!("{}", diagnostic.stderr_line());
        }
    }
    config.session_dir = resolve_session_dir(&cli, &settings_manager, &config.session_dir);

    // `--export <session> [output]`: render the session to a self-contained
    // HTML page and exit before any host/model/extension work (upstream
    // `main.ts` handles `parsed.export` before starting a mode). This runs
    // before the tool-selection snapshot because it needs nothing from it.
    if cli.export.is_some() {
        return run_export(&cli, &config);
    }

    // The global tool-selection inputs, snapshotted ONCE for every host that
    // resolves them later. RPC resolves against its loaded core + builtin +
    // JS registry; the server resolves against its policy-filtered core
    // registry (upstream has no server host, so this is pir's consistency
    // rule: the same CLI/settings contract as print and the TUI).
    let tool_selection_request = cli.tool_selection_request(&settings_manager);

    // `--tui-mode` is consumed by the interactive host; validate early so a
    // typo errors before any work happens.
    validate_tui_mode(&cli)?;

    // Only hosts that actually load the extension runtime resolve the plan;
    // every subcommand keeps the default (empty) plan, so no settings,
    // discovery or package scan runs on the way to its own work.
    let extension_plan = if host_loads_extensions {
        resolve_extension_paths(&cli, &settings_manager, project_trusted, entry.app_mode)
    } else {
        super::cli_preprocess::ResolvedExtensionPaths::default()
    };
    let extension_paths = extension_plan.paths;
    let default_disabled_skips = extension_plan.default_disabled_skips;
    let only_builtin_ignored = extension_plan.only_builtin_ignored;
    // Package-contributed resources (settings.packages): the SAME scan the
    // extension plan just performed — the strict gate classifies package
    // extension failures against its `extensions`, and the TUI's theme load
    // consumes its `themes` without a second walk of the package tree.
    let package_resources = extension_plan.package_resources;
    // No JS engine in this build: on-disk extensions cannot load, and keeping
    // them on the plan would make the strict validation below fail startup
    // with the runtime's "no JS extension runtime" error. Drop them with one
    // diagnostic instead; `builtin:<name>` entries are Rust plugins and stay
    // (a builtin-only plan runs on the plan-only handle).
    #[cfg(not(feature = "extensions"))]
    let extension_paths = {
        let (builtins, ignored) = pir::plugins::filter_builtin_paths(&extension_paths);
        if !ignored.is_empty() {
            eprintln!(
                "pir: this build has no JS extension runtime (the `extensions` feature is off); \
                 ignoring {} on-disk extension path(s)",
                ignored.len()
            );
        }
        builtins
    };

    // `--check` has no owner outside the `mode` builtin, and the documented
    // invocation (`pir -p "..." --check "cargo test"`) does not name it.
    // `mode` is not default-enabled (its tool/hook surface costs schema on
    // every request), so add it to the plan HERE for exactly the runs whose
    // contract depends on it. `--no-extensions`, an explicit
    // `disabledBuiltinExtensions: ["mode"]`, a build without the plugin, or an
    // extension that replaces it all keep their refusal below: the disabled
    // filter runs again after the append so this can never resurrect a
    // disabled builtin.
    //
    // acc2 F1: a headless resume has the SAME dependency without `--check`.
    // `pir print --session <foreman session>` used to start with no builtin at
    // all: the mode host never loaded, the `.mode.json`/journal state was
    // ignored, and the model resumed with the normal write tools while the
    // journal froze at its last phase (exit 0, no evidence). A target session
    // whose sidecar/journal says foreman gets the exact builtin trio
    // `pir foreman run` spawns with, so `session_start` restores the
    // definition, allowlist and gate.
    let needs_mode_host = !cli.no_extensions
        && !cli.is_metadata_command()
        && !task_owns_checks
        && !cli.check.is_empty()
        && pir::plugins::instantiate_builtin("mode").is_some();
    let resumed_foreman =
        if host_loads_extensions && !cli.no_extensions && !cli.is_metadata_command() {
            resume_target_path(&cli, std::path::Path::new(&config.session_dir))
                .filter(|path| session_restores_foreman(path))
        } else {
            None
        };
    let extension_paths = if host_loads_extensions && (needs_mode_host || resumed_foreman.is_some())
    {
        let mut paths = extension_paths;
        let mut push_builtin = |name: &str| {
            let path =
                std::path::PathBuf::from(format!("{}{name}", pir::plugins::BUILTIN_PATH_PREFIX));
            if !paths.contains(&path) {
                paths.push(path);
            }
        };
        if resumed_foreman.is_some() {
            // The mode host alone cannot define a label it cannot resolve: the
            // foreman definition lives in `builtin:foreman` and every mutation
            // goes through `builtin:subagent`.
            for builtin in ["mode", "foreman", "subagent"] {
                if pir::plugins::instantiate_builtin(builtin).is_some() {
                    push_builtin(builtin);
                }
            }
        } else if pir::plugins::instantiate_builtin("mode").is_some() {
            push_builtin("mode");
        }
        let disabled = settings_manager
            .disabled_builtins_with_flags(&pir::plugins::disabled_from_flags(cli.no_mcp));
        pir::plugins::filter_disabled_builtins(&paths, &disabled)
    } else {
        extension_paths
    };

    // PIR-BIN-122: `--check` has no owner outside the `mode` builtin. The CLI
    // hands the declared commands over through `PIR_CHECK`, and only the mode
    // plugin's `session_start` consumes it (`take_declared_checks_from_env`)
    // before arming the verification floor at the next prompt boundary. A
    // plan that excludes `builtin:mode` — `--no-extensions` drops every
    // builtin, `disabledBuiltinExtensions: ["mode"]` removes this one, and a
    // build without the `subagent` feature has no mode plugin at all — would
    // otherwise run, ignore the flag and exit 0: a caller reading the exit
    // status would record "claimed done" for a check that never ran. Refuse
    // the combination before any host starts and name both ways to make the
    // gate available. `pir task` is exempt: its checks travel through the
    // durable `CheckSpec`, not this floor (see `task_owns_checks` above).
    // Metadata commands (`--list-models` / `--help-extensions`) never run a
    // prompt or claim work is verified, so a stray `--check` there is not a
    // gate that could be lost; they keep their output path.
    if host_loads_extensions
        && !task_owns_checks
        && !cli.is_metadata_command()
        && !cli.check.is_empty()
    {
        let has_mode_builtin = extension_paths
            .iter()
            .any(|path| pir::plugins::builtin_name(&path.to_string_lossy()) == Some("mode"));
        if !has_mode_builtin {
            eprintln!(
                "Error: --check requires the `mode` builtin, which owns the verification \
                 floor, but this run's extension plan does not include it: the declared check \
                 could never run and the run would report success. Load it explicitly with \
                 `-e builtin:mode`, or drop `--no-extensions` / remove `mode` from \
                 `disabledBuiltinExtensions`."
            );
            std::process::exit(1);
        }
    }

    // Upstream `loadExtensionPaths` failure semantics: an extension that
    // fails to load is a hard error with a `-ne` hint, before any mode starts.
    // The validating load is not thrown away: the runtime that proved the set
    // loads is parked for the mode host and consumed there (single discovery,
    // transpile and evaluation — upstream shares one runtime across its
    // pre-trust and final passes, resource-loader.ts:769). To make that
    // handoff work for every host, the validation runs under the EXACT
    // `ExtensionConfig` the effective host will request. Only hosts that
    // actually load the extension runtime validate eagerly: the
    // print/interactive/rpc mode hosts. Everything else (subcommands like
    // `list`/`install`, and the Server/Client hosts which load no extensions)
    // skips the load entirely — upstream subcommands never touch extensions.
    // Default-disabled packages (`@malinamnam/pi-phone`): one `[ext]`
    // diagnostic naming the exact opt-in, emitted only by hosts that load
    // extensions (subcommands stay quiet). The paths were already removed
    // from `extension_paths` before any runtime could start.
    if host_loads_extensions {
        pir::plugins::emit_default_disabled_package_diagnostics(&default_disabled_skips);
        // `--only-builtin` ignores on-disk `-e` paths (and every settings/
        // package extension). One diagnostic naming them, so a flag that
        // silently changes a user's plan is never silent. Builtin `-e`
        // entries are on the plan and are not reported.
        if !only_builtin_ignored.is_empty() {
            let ignored = only_builtin_ignored
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            pir::ext_diag!(
                "[ext] --only-builtin ignores {} on-disk extension path(s): {}",
                only_builtin_ignored.len(),
                ignored
            );
        } else if cli.only_builtin && !cli.no_extensions {
            // No on-disk `-e` path to name, but settings/package/discovered
            // extensions were still skipped by the flag: say so once.
            pir::ext_diag!(
                "[ext] --only-builtin: loading only the Rust builtin extensions; settings, \
                 package and discovered extensions are skipped"
            );
        }
    }
    // The interactive tool-selection resolver runs after this validation load
    // but before the TUI worker builds its session, so it must see the on-disk
    // extension tools the runtime just registered: resolving against a
    // core+builtin-only set dropped every name an on-disk extension declared
    // (`--tools my_js_tool` matched nothing and left an empty active override,
    // D10). Keep a clone of the parked runtime for that resolution; the TUI
    // host still consumes the parked handle, so the extension set is
    // evaluated once.
    #[cfg(feature = "tui")]
    let mut interactive_extension_runtime: Option<pir::extensions::ExtensionHandle> = None;
    // `--help-extensions`: captured from the validated runtime BEFORE it is
    // parked (the parked handle is consumed by the mode host, which this
    // metadata command never starts).
    let mut help_extension_flags: Vec<(pir::extensions::FlagDef, Option<String>)> = Vec::new();
    // Upstream `applyExtensionFlagValues` diagnostics (`runtime.diagnostics`):
    // an unregistered `--flag` or a string flag without a value is an ERROR
    // that aborts startup. Collected here so `--help-extensions` /
    // `--list-models` can print them and still exit 0 (upstream main.ts:881-895).
    let mut cli_flag_diagnostics: Option<Vec<pir::agent_session::CliExtensionFlagDiagnostic>> =
        None;
    if host_loads_extensions && !extension_paths.is_empty() {
        let validation_config = super::cli_preprocess::extension_runtime_config(
            rpc_command,
            interactive,
            print_output,
            &project_dir,
        );
        // Package-contributed paths are warn-only: a package extension pir's
        // runtime cannot load (Node APIs, deeper bundler layouts) must not
        // brick startup. The strict gate still hard-fails the user's own
        // paths (`-e`, settings) with the upstream messaging.
        //
        // No model catalog here by design: this validation runs before any
        // provider environment is resolved (a broken models.json must not be
        // able to block extension validation), so the strict load passes
        // `None`. The host that consumes the parked runtime applies its
        // catalog via `load_extension_runtime_with_catalog`; only a factory
        // that resolves models during THIS first validation load can observe
        // the empty catalog, and every later load (child runtimes included)
        // pushes it pre-load.
        let package_paths = &package_resources.extensions;
        let validation = pir::agent_session::load_extension_runtime_strict(
            &extension_paths,
            validation_config.clone(),
        )
        .await;
        let validated = match validation {
            Ok((runtime, failures)) => {
                let mut fatal = false;
                for failure in &failures {
                    let is_package = failure
                        .path
                        .as_ref()
                        .is_some_and(|path| package_paths.contains(path));
                    fatal |= !is_package;
                    eprintln!("{}", failure.message);
                }
                if fatal {
                    eprintln!("Hint: Start without extensions using \"pir -ne\"");
                    std::process::exit(1);
                }
                runtime
            }
            Err(error) => {
                eprintln!("Error: {error}");
                std::process::exit(1);
            }
        };
        // Prefer the pre-trust runtime as the LIVE one when the final plan is
        // exactly the plan it loaded (same ordered paths + construction
        // config). It already dispatched `project_trust`, so the handler's
        // module/closure state and queued `ctx.ui` notifications continue
        // into `session_start`/the session, matching upstream's reuse of
        // `preTrustExtensions.runtime`. The strict load above still owns the
        // fatal/warn classification of every final-plan path; its duplicate
        // runtime is disposed silently. When the final plan adds project
        // resources (trust granted) the bootstrap instance cannot be extended
        // in place: it is dropped (disposable, no shutdown event) and the
        // strict runtime serves the host — the documented residual.
        let validated = match (validated, pre_trust_runtime.take()) {
            (strict, Some((bootstrap_config, bootstrap)))
                if bootstrap.path_plan() == extension_paths
                    && pir::agent_session::extension_config_matches_for_handoff(
                        &bootstrap_config,
                        &validation_config,
                    ) =>
            {
                if let Some(strict) = strict {
                    pir::agent_session::discard_extension_runtime(strict);
                }
                Some(pir::agent_session::adopt_pre_trust_extension_runtime(
                    bootstrap,
                ))
            }
            (strict, bootstrap) => {
                drop(bootstrap);
                strict
            }
        };
        if let Some(runtime) = validated {
            // Validate the collected `--flag[=value]` arguments against the
            // loaded registrations. The values were already applied by the
            // strict load; re-applying is idempotent and lets this entry point
            // own the diagnostics.
            cli_flag_diagnostics = Some(pir::agent_session::apply_cli_extension_flags(Some(
                &runtime,
            )));
            if cli.help_extensions {
                help_extension_flags = runtime
                    .flags()
                    .into_iter()
                    .map(|flag| {
                        let owner = runtime.extension_identity(flag.ext_id);
                        (flag, owner)
                    })
                    .collect();
            }
            // The interactive resolver must see these tools' names/facts
            // (`runtime_available_tools`) before the TUI worker builds its
            // session; the parked clone below is the same runtime the host
            // consumes, so this adds no second load.
            #[cfg(feature = "tui")]
            {
                interactive_extension_runtime = Some(runtime.clone());
            }
            // Park the validated runtime: the host's own load call consumes
            // it (matching paths + config), so the extension set executes
            // once instead of twice.
            pir::agent_session::stash_validated_extension_runtime(
                &extension_paths,
                validation_config,
                runtime,
            );
        }
    }

    // The pre-trust pass was never needed (empty filtered plan) or was not
    // adopted: dropping the disposable handle is silent by construction.
    drop(pre_trust_runtime);

    // Upstream `applyExtensionFlagValues` runs even when no extension plan was
    // loaded (no `-e`, `--no-extensions`, only builtins filtered away): every
    // collected `--flag` is then unregistered. The empty-plan case never
    // reaches `apply_cli_extension_flags(Some(..))` above.
    if cli_flag_diagnostics.is_none() && host_loads_extensions {
        cli_flag_diagnostics = Some(pir::agent_session::apply_cli_extension_flags(None));
    }
    let cli_flag_diagnostics = cli_flag_diagnostics.unwrap_or_default();
    let cli_flag_error = cli_flag_diagnostics
        .iter()
        .any(|diagnostic| diagnostic.error);
    // `--help-extensions` / `--list-models` report the diagnostics and still
    // exit 0 (upstream `reportDiagnostics` before `printHelp` / `listModels`);
    // every mode host treats an error diagnostic as fatal (main.ts:918-926).
    if cli_flag_error || cli.help_extensions || cli.list_models.is_some() {
        for diagnostic in &cli_flag_diagnostics {
            eprintln!("Error: {}", diagnostic.message);
        }
    }

    // `--help-extensions`: the dynamic half of upstream's help (the flags the
    // loaded extensions registered). clap's `--help` exits before this point
    // and therefore never executes extension code; this opt-in command does,
    // by design (upstream's `--help` loads them too).
    if cli.help_extensions {
        return super::cli_commands::run_help_extensions(&help_extension_flags);
    }

    // `--list-models [search]`: print available models and exit. Reached only
    // when another metadata flag forced the regular path; the common case
    // returned from the fast path above.
    if let Some(search) = cli.list_models.as_deref() {
        return run_list_models(
            if search.is_empty() {
                None
            } else {
                Some(search)
            },
            &settings_manager,
        );
    }

    if cli_flag_error {
        std::process::exit(1);
    }

    // Startup phase report (PI_STARTUP_BENCHMARK=1 / PI_TIMING=1, upstream
    // main.ts:932 + core/timings.ts) — printed to stderr before the mode
    // host starts. Upstream's subcommands exit before `printTimings`
    // (main.ts:596-624), so the report (and the benchmark gate below) only
    // covers the mode-host commands.
    benchmark.time("startupSetup");
    let mode_host_command = matches!(
        cli.command,
        None | Some(Command::Interactive)
            | Some(Command::Print { .. })
            | Some(Command::Rpc)
            | Some(Command::Server { .. })
            | Some(Command::Client)
    );
    if mode_host_command {
        benchmark.print_to_stderr();
        // Upstream main.ts:932-934: PI_STARTUP_BENCHMARK only drives the
        // interactive init-then-stop cycle; any other mode is a hard error.
        let benchmark_interactive = match cli.command {
            None => entry.app_mode == AppMode::Interactive,
            Some(Command::Interactive) => mode != Some(Mode::Rpc),
            _ => false,
        };
        if pir::config::timings::startup_benchmark_enabled() && !benchmark_interactive {
            eprintln!("Error: PI_STARTUP_BENCHMARK only supports interactive mode");
            std::process::exit(1);
        }
    }

    match cli.command.clone() {
        Some(Command::Version) => {
            println!("pir {}", env!("CARGO_PKG_VERSION"));
            println!("Rust edition: 2021");
            println!("Protocol version: {}", pir::protocol::PROTOCOL_VERSION);
            println!(
                "Tool execution mode: {}",
                match config.tool_execution {
                    pir::config::ToolExecutionMode::Parallel => "parallel",
                    pir::config::ToolExecutionMode::Sequential => "sequential",
                }
            );
            println!("Max parallel tools: {}", config.max_parallel_tools);
            Ok(())
        }
        Some(Command::Config {
            local,
            json,
            enable,
            disable,
            source,
        }) => pir::coding_agent::package_manager::run_package_command_with_trust(
            &pir::coding_agent::package_manager::PackageCommand::Config {
                local,
                json,
                enable,
                disable,
                source,
            },
            cli.trust_override(),
        ),
        Some(Command::Install { source, local }) => {
            pir::coding_agent::package_manager::run_package_command_with_trust(
                &pir::coding_agent::package_manager::PackageCommand::Install { source, local },
                cli.trust_override(),
            )
        }
        Some(Command::Remove { source, local }) | Some(Command::Uninstall { source, local }) => {
            pir::coding_agent::package_manager::run_package_command_with_trust(
                &pir::coding_agent::package_manager::PackageCommand::Remove { source, local },
                cli.trust_override(),
            )
        }
        Some(Command::Update { .. }) => {
            // Upstream `pi update` resolves an UpdateTarget from the
            // `--models`/`--extensions`/`--all`/`--self`/`--extension` flags
            // and the positional source (package-manager-cli.ts:442-584);
            // the conditional conflicts (e.g. `self --extensions` is allowed
            // but `npm:foo --extensions` is not) are validated here and exit
            // 1 exactly like upstream's `conflictingOptions`.
            match cli.resolve_update_plan() {
                Ok(Some(plan)) => {
                    let target =
                        pir::coding_agent::package_manager::UpdateTarget::from(plan.request);
                    pir::coding_agent::package_manager::run_package_command_with_trust(
                        &pir::coding_agent::package_manager::PackageCommand::Update {
                            target,
                            force: plan.force,
                            show_extensions_skipped_note: plan.show_extensions_skipped_note,
                        },
                        cli.trust_override(),
                    )
                }
                Ok(None) => Ok(()),
                Err(message) => {
                    eprintln!("{message}");
                    eprintln!(
                        "Usage: pir update [source|self|pi] [--self|--extensions|--models|--all] [--extension <source>] [--approve|--no-approve] [--force]"
                    );
                    std::process::exit(1);
                }
            }
        }
        Some(Command::List) => pir::coding_agent::package_manager::run_package_command_with_trust(
            &pir::coding_agent::package_manager::PackageCommand::List,
            cli.trust_override(),
        ),
        Some(Command::Models { command }) => match command.unwrap_or(ModelsCommand::List) {
            ModelsCommand::List => {
                let configured = pir::ai::providers::load_pi_config()?;
                // PIR-BIN-085 finding B: a malformed `models.json` degrades to
                // the catalog-only view with pi's warning
                // (`Warning: errors loading models.json: …`) and exit 0,
                // instead of aborting with a mislabeled authentication error.
                if let Some(warning) = pir::ai::providers::take_models_json_load_warning() {
                    eprintln!("{warning}");
                }
                match configured {
                    Some(configured) => {
                        println!(
                            "{}:{} ({})",
                            configured.model.provider, configured.model.id, configured.model.name
                        );
                    }
                    None => {
                        // The path is the one the loader above actually reads
                        // (`agent_dir()` honors PIR_AGENT_DIR /
                        // PI_CODING_AGENT_DIR), never the default `~/.pi` path
                        // a redirected install does not use.
                        println!(
                            "No models configured. Add {}.",
                            pir::ai::providers::agent_dir()
                                .join("models.json")
                                .display()
                        );
                    }
                }
                Ok(())
            }
        },
        Some(Command::Interactive) => {
            // Upstream `--mode rpc` switches the default command to RPC; RPC
            // is core, so it stays available in a build without the TUI.
            if mode == Some(Mode::Rpc) {
                maybe_prune_before_rpc(&settings_manager, &config, &cli)?;
                return pir::coding_agent::rpc::run_rpc_with_options(
                    &extension_paths,
                    tool_selection_request.clone(),
                    rpc_overrides(&cli, &config)?,
                )
                .await;
            }
            // The interactive host is the terminal TUI; without that feature
            // the command parses but fails with the missing-feature error.
            #[cfg(not(feature = "tui"))]
            {
                Err(missing_feature("interactive mode", "tui"))
            }
            #[cfg(feature = "tui")]
            {
                // Upstream shows the collected deprecation warnings only in
                // interactive mode, before the TUI takes over the terminal.
                pir::config::migrations::show_deprecation_warnings(
                    &migrations.deprecation_warnings,
                );
                let plan = resolve_run_session_plan(&cli, &config, true)?;
                if plan == SessionPlan::Pick {
                    // The user cancelled the resume picker; nothing to attach.
                    return Ok(());
                }
                maybe_prune_sessions_on_startup(&settings_manager, &config, &plan);
                // `startup_settings_diagnostics` moves into the TUI as chat
                // warning notices; interactive mode intentionally does not
                // print them to stderr (see the collection site above).
                // The CLI model/credential/prompt/theme flags are resolved by
                // the TUI host itself (it owns the full model environment).
                pir::tui::run(pir::tui::TuiRunOptions {
                    extension_paths,
                    theme: cli.use_theme.clone(),
                    session: plan,
                    session_dir: config.session_dir.clone(),
                    resource_paths: pir::coding_agent::resources::ResourcePathOptions {
                        skill_paths: cli.skill.clone(),
                        prompt_paths: cli.prompt_template.clone(),
                        no_skills: cli.no_skills,
                        no_prompt_templates: cli.no_prompt_templates,
                    },
                    initial_messages: Vec::new(),
                    tool_selection: resolve_interactive_tool_selection(
                        &cli,
                        &settings_manager,
                        interactive_extension_runtime.as_ref(),
                    )?,
                    cli_tui_mode: cli.tui_mode.clone(),
                    settings: &settings_manager,
                    package_themes: &package_resources.themes,
                    settings_diagnostics: startup_settings_diagnostics,
                    overrides: interactive_overrides(&cli)?,
                })
            }
        }
        Some(Command::Print { prompts }) => {
            // Upstream `--mode rpc` starts the RPC loop instead of printing.
            if mode == Some(Mode::Rpc) {
                maybe_prune_before_rpc(&settings_manager, &config, &cli)?;
                return pir::coding_agent::rpc::run_rpc_with_options(
                    &extension_paths,
                    tool_selection_request.clone(),
                    rpc_overrides(&cli, &config)?,
                )
                .await;
            }
            // `pir print` accepts the prompt as stdin like the top-level form:
            // a missing positional or explicit `-` reads piped input. Extra
            // positionals run as additional turns, matching the top-level
            // `--print` path and upstream `runPrintMode` (PIR-BIN-029).
            let mut prompts = prompts;
            let first = prompts.first().cloned();
            let prompt = match first.as_deref() {
                Some(prompt) if prompt != "-" => prompts.remove(0),
                Some(_) => {
                    prompts.remove(0);
                    match pir::coding_agent::cli::read_piped_input(stdin_tty, std::io::stdin()) {
                        Some(prompt) => prompt,
                        None => {
                            return Err(anyhow::anyhow!(
                                "pir print requires a prompt (pass an argument or pipe stdin)"
                            ))
                        }
                    }
                }
                None => match pir::coding_agent::cli::read_piped_input(stdin_tty, std::io::stdin())
                {
                    Some(prompt) => prompt,
                    None if (cli.continue_session || cli.resume)
                        && pir::coding_agent::print::resume_on_error_enabled() =>
                    {
                        // Opt-in breakpoint continuation: an explicit resume
                        // with no prompt is valid; run_print injects the
                        // synthetic continuation turn (error-aware wording).
                        // Ordinary resume still requires a prompt and keeps
                        // the upstream error above.
                        String::new()
                    }
                    None => {
                        return Err(anyhow::anyhow!(
                            "pir print requires a prompt (pass an argument or pipe stdin)"
                        ))
                    }
                },
            };
            let additional_messages = prompts;
            // Headless resolution never yields the picker plan: `--resume`
            // selects this project's most recent session instead.
            let plan = resolve_run_session_plan(&cli, &config, false)?;
            maybe_prune_sessions_on_startup(&settings_manager, &config, &plan);
            run_print_mode(PrintModeRequest {
                cli: &cli,
                config: &config,
                settings_manager: &settings_manager,
                extension_paths: &extension_paths,
                prompts: pir::coding_agent::cli::PrintPrompts {
                    initial_message: Some(prompt),
                    additional_messages,
                },
                images: Vec::new(),
                plan,
                json_output: mode == Some(Mode::Json),
            })
            .await
        }
        Some(Command::Rpc) => {
            maybe_prune_before_rpc(&settings_manager, &config, &cli)?;
            pir::coding_agent::rpc::run_rpc_with_options(
                &extension_paths,
                tool_selection_request.clone(),
                rpc_overrides(&cli, &config)?,
            )
            .await
        }
        #[cfg(not(feature = "server"))]
        Some(Command::Server { .. }) => Err(missing_feature("pir server", "server")),
        #[cfg(feature = "server")]
        Some(Command::Server {
            unix,
            allow_unauthenticated,
        }) => {
            // C2-04: the historical default (loopback, no token) trusted every
            // local process, but loopback TCP is not a user boundary. Require
            // a token unless the operator explicitly opts into an
            // unauthenticated local-development server. The bind layer repeats
            // this check so library callers cannot bypass it.
            if allow_unauthenticated && config.server_auth_token.is_some() {
                anyhow::bail!(
                    "--allow-unauthenticated cannot be combined with PIR_SERVER_AUTH_TOKEN; \
                     the token already enables authenticated access"
                );
            }
            if config.server_auth_token.is_none() && !allow_unauthenticated {
                anyhow::bail!(
                    "refusing to start `pir server` without authentication: set \
                     PIR_SERVER_AUTH_TOKEN, or pass --allow-unauthenticated for local \
                     development (loopback does not isolate other local users)"
                );
            }
            if config.server_auth_token.is_none() {
                eprintln!(
                    "warning: pir server is running WITHOUT authentication \
                     (--allow-unauthenticated). Any local user or process can create \
                     sessions, run prompts with the server's model credentials, and \
                     read/write files under the server's working directory. Loopback \
                     is not user isolation."
                );
            }
            let security = pir::server::ServerSecurityConfig {
                auth_token: config.server_auth_token.clone(),
                allow_unauthenticated,
                max_connections: config.server_max_connections,
                max_request_body_bytes: config.server_max_request_body_bytes,
                max_connection_body_bytes: config.server_max_connection_body_bytes,
                max_sessions: pir::server::ServerSecurityConfig::default().max_sessions,
                max_subscriptions: pir::server::ServerSecurityConfig::default().max_subscriptions,
                idle_timeout: pir::server::ServerSecurityConfig::default().idle_timeout,
                allow_remote_bash: config.allow_remote_bash,
                allow_remote_agent: config.allow_remote_agent,
                // The CLI keeps the environment-driven allowlist.
                allowed_roots: Vec::new(),
            };
            // The global selection is resolved against the server's OWN
            // policy-filtered core registry (shell tools removed when
            // `allow_remote_bash` is off). Upstream has no server host, so
            // this is pir's consistency rule, not upstream parity.
            let tool_selection = pir::server::resolve_server_tool_selection(
                &tool_selection_request,
                config.allow_remote_bash,
            )
            .map_err(anyhow::Error::msg)?;
            // The server handshake creates sessions, but prompt runs need the
            // host's provider registry: `ServerState::default()` starts with
            // an empty one and every remote prompt then fails with a generic
            // `internal_error` before any model request. Load the same
            // environment print/RPC/TUI use.
            let environment = pir::ai::providers::load_pi_environment(Some(
                &std::env::current_dir().unwrap_or_default(),
            ))?;
            let registry = std::sync::Arc::new(environment.registry);
            let default_model = environment
                .settings
                .default_provider
                .as_ref()
                .zip(environment.settings.default_model.as_ref())
                .map(|(provider, id)| pir::protocol::ModelRef {
                    provider: provider.clone(),
                    id: id.clone(),
                });
            // PIR-BIN-028: resolve the settings `compaction` block (upstream
            // `SettingsManager.getCompactionSettings`) so the server's
            // sessions honor `settings.compaction` like print/RPC/TUI. The
            // override key follows the model the sessions will route to by
            // default (the state's `default_model`); a registry miss falls
            // back to the first catalog model. With no resolvable model at all
            // there is no per-model override to apply, so the resolver runs
            // against the caller's model and yields the ordinary settings —
            // the server itself reports the missing model when a prompt runs,
            // which is where upstream surfaces it too.
            let routed_model = default_model
                .as_ref()
                .and_then(|model_ref| registry.get_model(&model_ref.provider, &model_ref.id))
                .or_else(|| registry.get_models().into_iter().next());
            let compaction_config = routed_model.as_ref().and_then(|routed_model| {
                pir::agent_session::settings_compaction_config(
                    &environment.settings,
                    &pir::agent_session::threshold_model_for(&registry, routed_model),
                )
            });
            if let Some(socket_path) = unix {
                #[cfg(unix)]
                {
                    // Persist sessions under the CLI-resolved session directory
                    // so a Unix-host restart reopens them instead of starting
                    // empty (upstream SessionRouter over a persisted ServerHost).
                    let state = pir::server::ServerState::default()
                        .with_registry(std::sync::Arc::clone(&registry))
                        .with_default_model(default_model.clone())
                        .with_session_dir(config.session_dir.clone())
                        .with_tool_selection(tool_selection.clone())
                        .with_compaction(compaction_config.clone());
                    let server = pir::server::UnixServer::bind_with_state_and_security(
                        std::path::PathBuf::from(&socket_path),
                        state,
                        security,
                    )
                    .await
                    .map_err(|error| {
                        // The raw io text names neither the socket nor the
                        // operation, and on Windows it is localized
                        // (`os error 10048`); name the path the user controls.
                        anyhow::anyhow!("Cannot listen on unix:{socket_path}: {error}")
                    })?;
                    eprintln!(
                        "pir server listening on unix:{}",
                        server.socket_path().display()
                    );
                    return server.run().await.map_err(Into::into);
                }
                #[cfg(not(unix))]
                {
                    let _ = socket_path;
                    anyhow::bail!("--unix is only available on Unix platforms");
                }
            }
            // Session persistence is a host concern: bind the durable session
            // directory the CLI resolved (settings/env/flag) so `list` merges
            // on-disk sessions and attach reopens them across restarts.
            let state = pir::server::ServerState::default()
                .with_registry(registry)
                .with_default_model(default_model)
                .with_session_dir(config.session_dir.clone())
                .with_tool_selection(tool_selection)
                .with_compaction(compaction_config);
            let server = pir::server::Server::bind_with_state_and_security(
                &config.server_address,
                state,
                security,
            )
            .await
            .map_err(|error| {
                // A bind failure is otherwise a bare OS error — on Windows a
                // localized one (`通常每个套接字地址… (os error 10048)`) that
                // never names the address in conflict. Name the resolved
                // listen address so "port in use" is actionable.
                anyhow::anyhow!("Cannot listen on {}: {error}", config.server_address)
            })?;
            eprintln!("pir server listening on {}", server.local_addr()?);
            server.run().await.map_err(Into::into)
        }
        #[cfg(not(feature = "client"))]
        Some(Command::Client) => Err(missing_feature("pir client", "client")),
        #[cfg(feature = "client")]
        Some(Command::Client) => {
            let mut client = pir::client::Client::connect_with_token(
                &config.server_address,
                config.server_auth_token.as_deref(),
            )
            .await?;
            let sessions = client.list().await?;
            println!("{} sessions", sessions.len());
            Ok(())
        }
        Some(Command::Auth { command }) => {
            let _: () = match command.unwrap_or(AuthCommand::Overview) {
                AuthCommand::Overview => pir::ai::auth::cli::overview()?,
                AuthCommand::Status => pir::ai::auth::cli::status()?,
                AuthCommand::Login {
                    provider,
                    agent_name,
                    api_key,
                    no_browser,
                } => {
                    pir::ai::auth::cli::login(pir::ai::auth::cli::LoginRequest {
                        provider: &provider,
                        agent_name,
                        api_key,
                        no_browser,
                    })
                    .await?
                }
                AuthCommand::Logout { provider } => pir::ai::auth::cli::logout(&provider)?,
                AuthCommand::Check {
                    provider,
                    model,
                    json,
                    credentials,
                    no_refresh,
                } => {
                    // Upstream `auth check` exit codes: 0 ready, 1 not_ready,
                    // 2 invalid (and a parse/validation error is 2 as well).
                    match pir::ai::auth::cli::check(
                        provider.as_deref(),
                        model.as_deref(),
                        json,
                        credentials,
                        no_refresh,
                    )
                    .await
                    {
                        Ok(code) if code != 0 => std::process::exit(code),
                        Ok(_) => {}
                        Err(error) => {
                            eprintln!("Error: {error}");
                            std::process::exit(2);
                        }
                    }
                }
                AuthCommand::PrintApiKey { provider, model } => {
                    pir::ai::auth::cli::print_api_key(provider.as_deref(), model.as_deref())
                        .await?;
                }
                AuthCommand::PrintBearerToken {
                    provider,
                    model,
                    min_expiry,
                } => {
                    pir::ai::auth::cli::print_bearer_token(
                        provider.as_deref(),
                        model.as_deref(),
                        min_expiry,
                    )
                    .await?;
                }
            };
            Ok(())
        }
        Some(Command::Mcp { command }) => match command {
            // Bare `pir mcp` prints the mcp help and exits 0, exactly like
            // upstream (`runMcpCommand` logs its HELP with no subcommand;
            // extensions/mcp/cli.ts:189-192). The test-connect-all default is
            // the explicit `pir mcp check` (PIR-BIN-090).
            None => {
                println!("{}", pir::coding_agent::cli::render_mcp_help().trim_end());
                Ok(())
            }
            Some(command) => {
                // `list` is its own upstream-shaped report and returns 1 when
                // a server or config file fails.
                let code = pir::coding_agent::cli::run_mcp_command_code_with_trust(
                    command,
                    cli.trust_override(),
                )
                .await?;
                if code != 0 {
                    std::process::exit(code);
                }
                Ok(())
            }
        },
        Some(Command::Grep { args }) => pir::native_cli::run_grep(&args),
        Some(Command::Sed { args }) => pir::native_cli::run_sed(&args),
        // The image adapters live in the kernel and are reachable with `sdk`
        // alone (no agent directory, no provider-* adapter), so the command is
        // gated on that feature rather than on `cli` — a trimmed build still
        // reports the real reason instead of a clap parse error.
        #[cfg(feature = "sdk")]
        Some(Command::Image(subcommand)) => crate::image_mode::run_image_command(&subcommand).await,
        #[cfg(not(feature = "sdk"))]
        Some(Command::Image { .. }) => Err(missing_feature("pir image", "sdk")),
        Some(Command::Session) => {
            let path = std::path::Path::new(&config.session_dir);
            let exists = path.is_dir();
            let count = if exists {
                std::fs::read_dir(path)
                    .map(|entries| entries.filter_map(std::result::Result::ok).count())
                    .unwrap_or(0)
            } else {
                0
            };
            println!("Session directory: {}", config.session_dir);
            println!("Exists: {exists}");
            println!("Entries: {count}");
            Ok(())
        }
        Some(Command::Sessions { command }) => {
            run_sessions_command(command, &config, &settings_manager)
        }
        #[cfg(feature = "jobs")]
        Some(Command::Jobs { command }) => run_jobs_command(command),
        #[cfg(feature = "foreman")]
        Some(Command::Foreman { command }) => {
            foreman_mode::run(command, &config, cli.session.as_deref()).await
        }
        #[cfg(all(feature = "durable", feature = "session"))]
        Some(Command::Task {
            objective,
            phases,
            budget_turns,
            budget_tokens,
            task_id,
            retry,
            task_store,
            json,
        }) => {
            // The task host consumes the runtime parked by the strict
            // validation above; both sides must build the config the same way.
            let extension_config = super::cli_preprocess::extension_runtime_config(
                false,
                false,
                print_output,
                &project_dir,
            );
            task_mode::run(
                objective,
                phases,
                budget_turns,
                budget_tokens,
                task_id,
                retry,
                task_store,
                json,
                &extension_paths,
                extension_config,
                &cli,
                &config,
                &settings_manager,
            )
            .await
        }
        #[cfg(feature = "checkpoint-cli")]
        Some(Command::Checkpoint { command }) => run_checkpoint_command(command, &config),
        None => {
            // Upstream entry shapes (no subcommand given): print / json / rpc
            // per `resolveAppMode`, with the piped-stdin and positional
            // message prompt contract.
            let mut app_mode = entry.app_mode;
            // Piped stdin content (upstream `readPipedStdin`; RPC uses stdin
            // for the JSON-RPC protocol, so it is skipped there). A prompt on
            // stdin downgrades interactive to print (upstream main.ts:897).
            let stdin_content = if app_mode == AppMode::Rpc {
                None
            } else {
                pir::coding_agent::cli::read_piped_input(stdin_tty, std::io::stdin())
            };
            if stdin_content.is_some() && app_mode == AppMode::Interactive {
                app_mode = AppMode::Print;
            }
            match app_mode {
                AppMode::Rpc => {
                    maybe_prune_before_rpc(&settings_manager, &config, &cli)?;
                    pir::coding_agent::rpc::run_rpc_with_options(
                        &extension_paths,
                        tool_selection_request.clone(),
                        rpc_overrides(&cli, &config)?,
                    )
                    .await
                }
                AppMode::Print | AppMode::Json => {
                    // Headless resolution never yields the picker plan:
                    // `--resume` selects this project's most recent session.
                    let plan = resolve_run_session_plan(&cli, &config, false)?;
                    maybe_prune_sessions_on_startup(&settings_manager, &config, &plan);
                    // `@file` image positionals become `initialImages`
                    // (upstream prepareInitialMessage) while still
                    // contributing their `<file name="…"></file>` marker to
                    // the prompt; text positionals render into the same
                    // in-order file text (upstream processFileArguments).
                    let (file_text, images) = pir::coding_agent::print::partition_file_args(
                        &entry.file_args,
                        &project_dir,
                    )?;
                    let prompts = pir::coding_agent::cli::build_print_prompts(
                        stdin_content.as_deref(),
                        &file_text,
                        &entry.messages,
                    );
                    // Upstream `runPrintMode` runs an empty pass only when
                    // NOTHING is promptable: `if (initialMessage)` guards the
                    // initial turn, but the follow-up `messages` loop is
                    // unconditional — so `pi "" "say hi"` (which
                    // `buildInitialMessage` turns into no initial message plus
                    // one follow-up) still prompts `say hi`. Gating on the
                    // initial message alone dropped those follow-ups and exited
                    // 0 without a single request.
                    //
                    // The opt-in breakpoint continuation is the one promptless
                    // run that must still start: `pir print --resume` already
                    // relaxes its own prompt requirement on the same
                    // `(is_continuing && resume_on_error_enabled())`
                    // condition; the bare entry shape had no counterpart here,
                    // so `pir --resume` exited "no prompt given" while
                    // `pir print --resume` continued the run. `run_print`
                    // then substitutes the non-empty synthetic turn.
                    let resume_continuation = (cli.continue_session || cli.resume)
                        && pir::coding_agent::print::resume_on_error_enabled();
                    if prompts.initial_message.is_none()
                        && prompts.additional_messages.is_empty()
                        && !resume_continuation
                    {
                        if app_mode == AppMode::Json {
                            // Upstream print-mode.ts:122-127 still creates the
                            // session and writes its header when no prompt is
                            // given; the pass then exits without a run.
                            pir::coding_agent::print::run_empty_json_print(
                                &plan,
                                std::path::Path::new(&config.session_dir),
                                &project_dir.to_string_lossy(),
                            )?;
                            return Ok(());
                        }
                        // Upstream runs an empty print pass and exits 0.
                        eprintln!(
                            "pir: no prompt given (use -p <message>, positional messages, or piped stdin)"
                        );
                        return Ok(());
                    }
                    run_print_mode(PrintModeRequest {
                        cli: &cli,
                        config: &config,
                        settings_manager: &settings_manager,
                        extension_paths: &extension_paths,
                        prompts,
                        images,
                        plan,
                        json_output: app_mode == AppMode::Json,
                    })
                    .await
                }
                AppMode::Interactive => {
                    // Piped stdin downgrades to print above; a bare
                    // interactive invocation needs the TUI.
                    #[cfg(not(feature = "tui"))]
                    {
                        Err(missing_feature("interactive mode", "tui"))
                    }
                    #[cfg(feature = "tui")]
                    {
                        // Upstream shows the collected deprecation warnings
                        // only in interactive mode, before the TUI takes over.
                        pir::config::migrations::show_deprecation_warnings(
                            &migrations.deprecation_warnings,
                        );
                        let plan = resolve_run_session_plan(&cli, &config, true)?;
                        if plan == SessionPlan::Pick {
                            // The user cancelled the resume picker; nothing
                            // to attach.
                            return Ok(());
                        }
                        maybe_prune_sessions_on_startup(&settings_manager, &config, &plan);
                        // `startup_settings_diagnostics` moves into the TUI as
                        // chat warning notices; interactive mode intentionally
                        // does not print them to stderr.
                        // Upstream initial message: `@file` text + the first
                        // message join with no separator (buildInitialMessage);
                        // remaining messages enqueue individually.
                        let file_text = pir::coding_agent::cli::process_file_arguments(
                            &entry.file_args,
                            &project_dir,
                        )?;
                        let prompts = pir::coding_agent::cli::build_print_prompts(
                            None,
                            &file_text,
                            &entry.messages,
                        );
                        let mut initial_messages: Vec<String> = Vec::new();
                        if let Some(combined) = prompts.initial_message {
                            initial_messages.push(combined);
                        }
                        initial_messages.extend(prompts.additional_messages);
                        pir::tui::run(pir::tui::TuiRunOptions {
                            extension_paths,
                            theme: cli.use_theme.clone(),
                            session: plan,
                            session_dir: config.session_dir.clone(),
                            resource_paths: pir::coding_agent::resources::ResourcePathOptions {
                                skill_paths: cli.skill.clone(),
                                prompt_paths: cli.prompt_template.clone(),
                                no_skills: cli.no_skills,
                                no_prompt_templates: cli.no_prompt_templates,
                            },
                            initial_messages,
                            tool_selection: resolve_interactive_tool_selection(
                                &cli,
                                &settings_manager,
                                interactive_extension_runtime.as_ref(),
                            )?,
                            cli_tui_mode: cli.tui_mode.clone(),
                            settings: &settings_manager,
                            package_themes: &package_resources.themes,
                            settings_diagnostics: startup_settings_diagnostics,
                            overrides: interactive_overrides(&cli)?,
                        })
                    }
                }
            }
        }
    }
}

/// Whether this invocation is a normal startup whose upstream pi path creates
/// the agent-dir files (`auth.json` / `models-store.json`).
///
/// `--export` exits before the upstream runtime (`main.ts:640-652`), and the
/// native helper subcommands (`version`, `grep`, `sed`) are pir-only
/// surfaces that never read the pi config. `--version`/`-v` exit in clap
/// before this module runs at all.
fn bootstraps_agent_dir(cli: &Cli) -> bool {
    cli.export.is_none()
        && !matches!(
            cli.command,
            Some(Command::Version | Command::Grep { .. } | Command::Sed { .. })
        )
}

/// First-run setup (upstream `showFirstTimeSetup`, startup-ui.ts:182-219):
/// when the experimental gate holds (see `config::first_run`), ask for a theme
/// and the analytics opt-in on the terminal and persist both to the global
/// `settings.json`. The startup settings manager here is loaded with the
/// project scope untrusted — the setup writes only the global scope, and the
/// real manager is created afterwards. A cancel (EOF/out-of-range) leaves
/// settings untouched, exactly like upstream's cancel path.
fn run_first_time_setup_if_needed(agent_dir: &std::path::Path, project_dir: &std::path::Path) {
    use pir::config::first_run;
    let settings_path = agent_dir.join("settings.json");
    if !first_run::should_run_first_time_setup(
        &settings_path,
        first_run::experimental_enabled(),
        first_run::custom_agent_dir(),
    ) {
        return;
    }
    let mut startup_settings =
        SettingsManager::load(agent_dir, &project_dir.join(".pi"), project_dir, false);
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    match first_run::prompt_first_time_setup(&mut reader, &mut writer) {
        Ok(Some(result)) => {
            let provider_chosen = result.provider.is_some();
            for error in first_run::apply_first_time_setup(&mut startup_settings, &result) {
                eprintln!("Warning: {error}");
            }
            // With nothing configured the dialog asked nothing about a model,
            // and the very next run would fail with `no model available`. Say
            // what to do before that happens, with the command that fixes it.
            if !provider_chosen && first_run::configured_providers().is_empty() {
                eprintln!("");
                eprintln!("No provider key found yet. To start a session, either");
                eprintln!("  export OPENAI_API_KEY=...   (then run `pir`)");
                eprintln!("or sign in once: `pir auth login anthropic`.");
            }
        }
        // Cancelled: the next interactive launch asks again (settings.json
        // still absent), like upstream's `onCancel` → `finish(undefined)`.
        Ok(None) => {}
        Err(error) => eprintln!("Warning: first-run setup was skipped: {error}"),
    }
}

/// The CLI flags the interactive host must apply to the session it builds:
/// model/credential/thinking selection, the session name, the prompt
/// overrides and the theme paths.
///
/// Only the interactive TUI host calls this (`pir::tui::TuiOverrides` lives
/// behind the `tui` feature), so the function carries the same gate: a
/// `cli`-only binary compiles without the TUI module.
#[cfg(feature = "tui")]
fn interactive_overrides(cli: &Cli) -> Result<pir::tui::TuiOverrides> {
    Ok(pir::tui::TuiOverrides {
        model: pir::coding_agent::overrides::CliModelOverrides {
            provider: cli.provider.clone(),
            model: cli.model.clone(),
            thinking: cli.thinking_level(),
            api_key: cli.api_key.clone(),
            model_patterns: cli.models_patterns(),
            is_continuing: cli.continue_session || cli.resume,
        },
        session_name: cli.name.clone(),
        theme_paths: cli.theme.clone(),
        no_themes: cli.no_themes,
        system_prompt: cli
            .system_prompt
            .as_deref()
            .map(pir::coding_agent::overrides::resolve_prompt_input),
        append_system_prompt: cli
            .append_system_prompt
            .iter()
            .map(|entry| pir::coding_agent::overrides::resolve_text_or_file(entry))
            .collect::<Result<Vec<_>>>()?,
    })
}

/// Startup retention for the RPC hosts. RPC has no long-lived `SessionPlan`
/// variable in the dispatch, so resolve it here (disabled policy returns
/// before any resolution) and protect the session it will attach.
fn maybe_prune_before_rpc(
    settings: &SettingsManager,
    config: &pir::config::Config,
    cli: &Cli,
) -> Result<()> {
    let policy = settings.session_retention_policy();
    if !policy.enabled || policy.is_noop() {
        return Ok(());
    }
    let plan = resolve_run_session_plan(cli, config, false)?;
    maybe_prune_sessions_on_startup(settings, config, &plan);
    Ok(())
}

/// Automatic startup retention pass. Only runs when the user explicitly
/// enabled `sessionRetention.enabled`; the session the run is about to open
/// (or fork from) is always protected.
fn maybe_prune_sessions_on_startup(
    settings: &SettingsManager,
    config: &pir::config::Config,
    plan: &SessionPlan,
) {
    let policy = settings.session_retention_policy();
    if !policy.enabled || policy.is_noop() {
        return;
    }
    let active = match plan {
        SessionPlan::Open(path) => Some(path.as_path()),
        SessionPlan::Fork { source, .. } => Some(source.as_path()),
        _ => None,
    };
    let report = pir::session_manager::prune_session_dir(
        std::path::Path::new(&config.session_dir),
        &policy,
        active,
    );
    // A store that only holds ignored files prints nothing on startup: the
    // `notices` are informational and would be noise on every launch. They
    // are still shown on an explicit `pir sessions prune` (the report is the
    // command's own output there).
    if !report.removed.is_empty() || !report.errors.is_empty() || report.skipped_active > 0 {
        eprintln!(
            "session retention: {}",
            pir::session_manager::format_prune_report(&report)
        );
    }
}

/// `pir checkpoint ...`: inspect/restore a session's file checkpoints.
///
/// Restore requires an explicit `--root <dir>`: the session header `cwd` is
/// untrusted and is only reported as a diagnostic, never used as a security
/// root (F2c).
#[cfg(feature = "checkpoint-cli")]
fn run_checkpoint_command(
    command: pir::coding_agent::cli::CheckpointCommand,
    config: &pir::config::Config,
) -> Result<()> {
    use pir::checkpoints::CheckpointStore;
    use pir::coding_agent::cli::CheckpointCommand;

    let resolve_session =
        |explicit: Option<String>| -> std::result::Result<std::path::PathBuf, String> {
            if let Some(path) = explicit {
                return Ok(std::path::PathBuf::from(path));
            }
            let dir = std::path::Path::new(&config.session_dir);
            pir::session_manager::SessionManager::list_sessions(dir, None)
                .into_iter()
                .next()
                .map(|session| session.path)
                .ok_or_else(|| format!("no session found in {}", dir.display()))
        };

    match command {
        CheckpointCommand::List {
            session,
            limit,
            json,
        } => {
            let session = resolve_session(session).map_err(|error| anyhow::anyhow!(error))?;
            let store = CheckpointStore::open(&session).map_err(|error| anyhow::anyhow!(error))?;
            let checkpoints = store.list(limit);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&checkpoints).unwrap_or_else(|_| "[]".to_owned())
                );
            } else if checkpoints.is_empty() {
                println!("no checkpoints for {}", session.display());
            } else {
                for checkpoint in checkpoints {
                    println!(
                        "{}  {}  {} file(s)",
                        checkpoint.id,
                        checkpoint.tool,
                        checkpoint.files.len()
                    );
                }
            }
            Ok(())
        }
        CheckpointCommand::Restore {
            id,
            session,
            root,
            dry_run,
            json,
        } => {
            let session = resolve_session(session).map_err(|error| anyhow::anyhow!(error))?;
            let store = CheckpointStore::open(&session).map_err(|error| anyhow::anyhow!(error))?;
            let store = match root {
                Some(root) if !root.trim().is_empty() => {
                    store.with_workspace_root(std::path::PathBuf::from(root))
                }
                Some(_) => {
                    return Err(anyhow::anyhow!(
                        "--root requires a non-empty directory path"
                    ))
                }
                None => store,
            };
            let report = store
                .restore(&id, dry_run)
                .map_err(|error| anyhow::anyhow!(error))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_owned())
                );
            } else {
                println!(
                    "{} {}: restored {}, deleted {}, unchanged {}",
                    if dry_run { "would restore" } else { "restored" },
                    report.id,
                    report.restored,
                    report.deleted,
                    report.unchanged
                );
                for error in &report.errors {
                    println!("  warning: {error}");
                }
            }
            // A restore that could not write/delete some targets is a failed
            // restore, even when the rest succeeded: `restore … && <next>`
            // must not continue on a half-restored workspace. The report above
            // already names each failure; this makes the exit status agree.
            maintenance_exit_status(
                "checkpoint restore",
                &format!(
                    "restored {}, deleted {}, unchanged {}{}",
                    report.restored,
                    report.deleted,
                    report.unchanged,
                    if dry_run { " (dry run)" } else { "" }
                ),
                &report.errors,
            )
        }
    }
}

/// Exit status for the report-driven maintenance commands (`sessions prune`,
/// `checkpoint restore`): per-file failures must never look like success.
///
/// The caller has already printed the detailed report; this turns "some work
/// failed" into a non-zero exit whose message still names every failing file
/// and its error, so the failure survives even when stdout is discarded
/// (`--json` piped into a parser). The successful part of the pass is stated
/// in the same message, so partial success stays explicit. Same shape as
/// `pir jobs clean`: print the report, then return `Err`.
fn maintenance_exit_status(command: &str, outcome: &str, errors: &[String]) -> Result<()> {
    /// Cap the listed failures: a store-wide permission problem can fail every
    /// file, and one line per file would bury the summary.
    const MAX_LISTED: usize = 10;
    if errors.is_empty() {
        return Ok(());
    }
    let mut message = format!(
        "{command} finished with {} error(s) ({outcome})",
        errors.len()
    );
    for error in errors.iter().take(MAX_LISTED) {
        message.push_str("\n  ");
        message.push_str(error);
    }
    if errors.len() > MAX_LISTED {
        message.push_str(&format!("\n  … and {} more", errors.len() - MAX_LISTED));
    }
    Err(anyhow::anyhow!(message))
}

/// `pir jobs ...`: persistent background job management.
#[cfg(feature = "jobs")]
fn run_jobs_command(command: pir::coding_agent::cli::JobsCommand) -> Result<()> {
    use pir::coding_agent::cli::JobsCommand;
    use pir::jobs::{JobSpec, JobStore};

    let store = JobStore::with_root(pir::coding_agent::context::agent_dir().join("jobs"));
    match command {
        JobsCommand::Start {
            cwd,
            shell,
            command,
        } => {
            let cwd = cwd
                .map(std::path::PathBuf::from)
                .map(|path| {
                    if path.is_absolute() {
                        path
                    } else {
                        std::env::current_dir()
                            .unwrap_or_else(|_| std::path::PathBuf::from("."))
                            .join(path)
                    }
                })
                .unwrap_or_else(|| {
                    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
                });
            let shell_path = shell.as_deref().map(std::path::Path::new);
            let config = pir::coding_agent::tools::resolve_shell_config(shell_path)
                .map_err(|error| anyhow::anyhow!(error))?;
            if config.stdin_transport() {
                return Err(anyhow::anyhow!(
                    "the selected shell uses stdin transport; `pir jobs start` requires a `-c` shell"
                ));
            }
            // Git Bash on Windows carries the command in `PI_BASH_COMMAND`
            // (`commandTransport == "env"`): a long command appended to argv
            // overflows the Win32 command line, so the `-c` runner evals the
            // variable instead. Every other shell takes the trailing `-c`
            // argument.
            let command = pir::jobs::shell_command_from_argv(&command);
            let (command, env) = if config.env_transport() {
                (
                    String::new(),
                    vec![(
                        pir::coding_agent::tools::PI_BASH_COMMAND.to_owned(),
                        command,
                    )],
                )
            } else {
                (command, Vec::new())
            };
            let spec = JobSpec {
                command,
                cwd,
                program: config.program().to_owned(),
                args: config.args().iter().map(|arg| (*arg).to_owned()).collect(),
                env,
            };
            let meta = store.spawn(&spec).map_err(|error| anyhow::anyhow!(error))?;
            println!("{}", meta.id);
            Ok(())
        }
        JobsCommand::List { json } => {
            let jobs = store.list();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&jobs).unwrap_or_else(|_| "[]".to_owned())
                );
            } else if jobs.is_empty() {
                println!("no jobs");
            } else {
                for job in jobs {
                    println!(
                        "{}  {:<8} exit={:<4} {}",
                        job.id,
                        job.status_line(),
                        job.exit_code
                            .map(|code| code.to_string())
                            .unwrap_or_else(|| "-".to_owned()),
                        job.spec.display_command()
                    );
                }
            }
            Ok(())
        }
        JobsCommand::Status { id, json } => {
            let meta = store
                .status(&id)
                .ok_or_else(|| anyhow::anyhow!("job not found: {id}"))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&meta).unwrap_or_else(|_| "{}".to_owned())
                );
            } else {
                println!("id: {}", meta.id);
                println!("status: {}", meta.status_line());
                println!("command: {}", meta.spec.display_command());
                println!("cwd: {}", meta.spec.cwd.display());
                println!(
                    "pid: {}  supervisor: {}",
                    meta.pid
                        .map(|pid| pid.to_string())
                        .unwrap_or_else(|| "-".to_owned()),
                    meta.supervisor_pid
                        .map(|pid| pid.to_string())
                        .unwrap_or_else(|| "-".to_owned())
                );
                println!(
                    "log bytes: {}{}",
                    meta.log_bytes,
                    if meta.log_truncated {
                        " (truncated)"
                    } else {
                        ""
                    }
                );
                if let Some(error) = &meta.error {
                    println!("error: {error}");
                }
            }
            Ok(())
        }
        JobsCommand::Wait {
            id,
            timeout_secs,
            json,
        } => {
            let meta = store
                .wait(&id, std::time::Duration::from_secs(timeout_secs))
                .ok_or_else(|| anyhow::anyhow!("job not found: {id}"))?;
            let settled = meta.status.is_terminal();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&meta).unwrap_or_else(|_| "{}".to_owned())
                );
            } else {
                println!("{} {}", meta.id, meta.status_line());
            }
            // `JobStore::wait` returns the last record either way: a job that
            // is still running means the deadline passed. Exiting 0 there told
            // a script `wait J && next` to proceed on a job that never
            // finished. Exit 1 with the reason on stderr, and leave stdout as
            // the status report it already was.
            if !settled {
                eprintln!(
                    "job {} is still {} after waiting {}s; it was not killed",
                    meta.id,
                    meta.status_line(),
                    timeout_secs
                );
                std::process::exit(1);
            }
            Ok(())
        }
        JobsCommand::Log { id, bytes, lines } => {
            let log = store
                .read_log(&id, bytes, lines)
                .ok_or_else(|| anyhow::anyhow!("job not found or log missing: {id}"))?;
            print!("{}", log.text);
            if !log.text.ends_with('\n') && !log.text.is_empty() {
                println!("");
            }
            Ok(())
        }
        JobsCommand::Reap {
            id,
            bytes,
            lines,
            json,
        } => {
            let reaped = store
                .reap(&id, bytes, lines)
                .map_err(|error| anyhow::anyhow!(error))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "id": reaped.meta.id,
                        "status": reaped.meta.status.as_str(),
                        "exitCode": reaped.meta.exit_code,
                        "output": reaped.log.text,
                        "logBytes": reaped.log.bytes,
                        "logTruncated": reaped.log.truncated,
                    }))
                    .unwrap_or_else(|_| "{}".to_owned())
                );
            } else {
                println!("{} {}", reaped.meta.id, reaped.meta.status_line());
                if !reaped.log.text.is_empty() {
                    println!("{}", reaped.log.text);
                }
            }
            Ok(())
        }
        JobsCommand::Kill { id } => {
            let killed = store.kill(&id).map_err(|error| anyhow::anyhow!(error))?;
            println!("{}", if killed { "killed" } else { "already finished" });
            Ok(())
        }
        JobsCommand::Clean {
            older_than_days,
            all,
            json,
        } => {
            let seconds =
                pir::jobs::clean_age(older_than_days).map_err(|error| anyhow::anyhow!(error))?;
            let report = store.clean(seconds, all);
            let had_errors = !report.errors.is_empty();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "removed": report.removed,
                        "errors": report.errors,
                    }))
                    .unwrap_or_else(|_| "{}".to_owned())
                );
            } else {
                println!(
                    "removed {} job(s){}",
                    report.removed.len(),
                    if report.errors.is_empty() {
                        String::new()
                    } else {
                        format!(", {} error(s)", report.errors.len())
                    }
                );
                for error in report.errors {
                    println!("  warning: {error}");
                }
            }
            if had_errors {
                Err(anyhow::anyhow!("one or more jobs could not be cleaned"))
            } else {
                Ok(())
            }
        }
    }
}

/// `pir sessions prune`: one-shot retention pass. The policy comes from
/// `sessionRetention` settings; explicit flags override individual bounds.
fn run_sessions_command(
    command: pir::coding_agent::cli::SessionsCommand,
    config: &pir::config::Config,
    settings: &SettingsManager,
) -> Result<()> {
    use pir::coding_agent::cli::SessionsCommand;
    use pir::session_manager::{
        format_prune_report, prune_session_dir, prune_sessions_root, resolve_all_prune_root,
        sessions_dir,
    };

    let SessionsCommand::Prune {
        dry_run,
        max_age_days,
        max_sessions,
        max_bytes,
        all,
        json,
    } = command;
    let mut policy = settings.session_retention_policy();
    if max_age_days.is_some() {
        policy.max_age_days = max_age_days;
    }
    if max_sessions.is_some() {
        policy.max_sessions = max_sessions;
    }
    if max_bytes.is_some() {
        policy.max_bytes = max_bytes;
    }
    let session_dir = std::path::Path::new(&config.session_dir);
    let target = if all {
        // `--all` may only recurse from the known sessions root. The
        // configured directory can come from `--session-dir`, an env
        // override, or settings and point anywhere, so its parent is never
        // a safe delete root.
        resolve_all_prune_root(session_dir, &sessions_dir())
            .map_err(|message| anyhow::anyhow!(message))?
    } else {
        session_dir.to_path_buf()
    };

    let report = if dry_run {
        dry_run_report(&target, all, &policy)
    } else if all {
        prune_sessions_root(&target, &policy, None)
    } else {
        prune_session_dir(&target, &policy, None)
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_owned())
        );
    } else if dry_run {
        println!("dry run: {}", format_prune_report(&report));
    } else {
        println!("{}", format_prune_report(&report));
    }
    // `PruneReport::errors` holds per-file deletion failures (an undeletable
    // session, a sidecar that vanished mid-pass). Printing them as warnings
    // and exiting 0 made `sessions prune && <next>` report success for a pass
    // that left sessions behind; `jobs clean` already fails on report errors,
    // so the two maintenance commands agree on what non-zero means.
    maintenance_exit_status(
        "sessions prune",
        &format!(
            "removed {} session(s), kept {}, skipped {} active",
            report.removed.len(),
            report.kept,
            report.skipped_active
        ),
        &report.errors,
    )
}

/// Dry-run counterpart of [`prune_sessions_root`] / [`prune_session_dir`]:
/// computes plans without deleting anything.
fn dry_run_report(
    target: &std::path::Path,
    recursive: bool,
    policy: &pir::session_manager::SessionRetentionPolicy,
) -> pir::session_manager::PruneReport {
    use pir::session_manager::{
        is_durable_task_store_root, plan_session_prune_report, PruneReport, SessionRetentionPolicy,
    };

    /// Plan one directory WITHOUT deleting. The per-file decisions (the live
    /// writer lock, the 1h active-write safety window, the header re-read)
    /// live in `plan_session_prune_report`, so this loop only has to walk and
    /// merge — the dry run and the real pass cannot disagree about what is
    /// deletable right now (PIR-BIN-126).
    fn plan_dir(dir: &std::path::Path, policy: &SessionRetentionPolicy, report: &mut PruneReport) {
        if is_durable_task_store_root(dir) {
            report.notices.push(format!(
                "skipping durable task store (not a session directory): {}",
                dir.display()
            ));
            return;
        }
        report.merge(plan_session_prune_report(dir, policy, None));
    }

    fn visit(
        dir: &std::path::Path,
        policy: &SessionRetentionPolicy,
        report: &mut PruneReport,
        depth: usize,
    ) {
        if depth > 8 {
            return;
        }
        if is_durable_task_store_root(dir) {
            report.notices.push(format!(
                "skipping durable task store (not a session directory): {}",
                dir.display()
            ));
            return;
        }
        plan_dir(dir, policy, report);
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                visit(&path, policy, report, depth + 1);
            }
        }
    }

    let mut report = PruneReport::default();
    if recursive {
        visit(target, policy, &mut report, 0);
    } else {
        plan_dir(target, policy, &mut report);
    }
    report
}

/// The CLI flags the RPC host applies to every session its factory builds,
/// plus the CLI session plan the host attaches at startup (upstream
/// `main.ts:950-952` hands the session selected/created by the CLI to
/// `runRpcMode`).
fn rpc_overrides(
    cli: &Cli,
    config: &pir::config::Config,
) -> Result<pir::coding_agent::rpc::RpcOverrides> {
    let plan = resolve_run_session_plan(cli, config, false)?;
    Ok(pir::coding_agent::rpc::RpcOverrides {
        model: pir::coding_agent::overrides::CliModelOverrides {
            provider: cli.provider.clone(),
            model: cli.model.clone(),
            thinking: cli.thinking_level(),
            api_key: cli.api_key.clone(),
            model_patterns: cli.models_patterns(),
            is_continuing: cli.continue_session || cli.resume,
        },
        system_prompt: cli
            .system_prompt
            .as_deref()
            .map(pir::coding_agent::overrides::resolve_prompt_input),
        append_system_prompt: cli
            .append_system_prompt
            .iter()
            .map(|entry| pir::coding_agent::overrides::resolve_text_or_file(entry))
            .collect::<Result<Vec<_>>>()?,
        session_name: cli.name.clone(),
        // The shared resolver already layered `--session-dir`,
        // `PI_CODING_AGENT_SESSION_DIR`, settings `sessionDir` and
        // `PIR_SESSION_DIR`; pass the winner through instead of letting the
        // RPC host re-read only the last one (PIR-BIN-026/038).
        session_dir: Some(config.session_dir.clone()),
        // A headless host never sees the picker plan; guard anyway so a
        // future caller cannot park an unresolved plan on the RPC host.
        startup_session: match plan {
            SessionPlan::Pick => None,
            plan => Some(plan),
        },
        skill_paths: cli.skill.clone(),
        prompt_template_paths: cli.prompt_template.clone(),
        no_skills: cli.no_skills,
        no_prompt_templates: cli.no_prompt_templates,
    })
}

/// The existing session file a `--session` / `--session-id` flag targets.
///
/// Mirrors the host resolution closely enough for an extension-plan decision:
/// a literal path wins, else the id lookup in the resolved session dir. A
/// missing target is not an error here — the host reports it later; this only
/// decides whether the resumed session needs its mode host attached.
fn resume_target_path(cli: &Cli, session_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    if let Some(target) = cli.session.as_deref() {
        let direct = std::path::PathBuf::from(target);
        if direct.is_file() {
            return Some(direct);
        }
        if let Some(path) =
            pir::session_manager::SessionManager::find_session_by_id(session_dir, target)
        {
            return Some(path);
        }
    }
    if let Some(id) = cli.session_id.as_deref() {
        return pir::session_manager::SessionManager::find_session_by_id(session_dir, id);
    }
    None
}

/// Whether this session carries a foreman run that a resume must restore.
///
/// The `.mode.json` sidecar is what the mode host restores from, and the
/// `.foreman.jsonl` journal is its authoritative gate state. Either one means
/// a headless resume without `builtin:mode`/`builtin:foreman` would silently
/// drop the foreman contract (acc2 F1).
fn session_restores_foreman(session_path: &std::path::Path) -> bool {
    let mut sidecar = session_path.as_os_str().to_owned();
    sidecar.push(".mode.json");
    if let Ok(text) = std::fs::read_to_string(std::path::PathBuf::from(&sidecar)) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            if value.get("mode").and_then(serde_json::Value::as_str) == Some("foreman") {
                return true;
            }
        }
    }
    let mut journal = session_path.as_os_str().to_owned();
    journal.push(".foreman.jsonl");
    std::path::PathBuf::from(journal).exists()
}

#[cfg(test)]
mod resume_mode_tests {
    use super::*;

    fn temp_session_file(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "pir-resume-mode-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let session = dir.join("session.jsonl");
        std::fs::write(&session, "").expect("session file");
        (dir, session)
    }

    fn push_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut os = path.as_os_str().to_owned();
        os.push(suffix);
        std::path::PathBuf::from(os)
    }

    /// acc2 F1: a resumed session is only recognizable as a foreman session
    /// through its sidecar/journal; both must make the print/headless host
    /// attach the mode builtins.
    #[test]
    fn a_foreman_sidecar_or_journal_marks_the_session_for_restore() {
        let (dir, session) = temp_session_file("detect");
        assert!(
            !session_restores_foreman(&session),
            "a plain session is not foreman"
        );

        std::fs::write(
            push_suffix(&session, ".mode.json"),
            r#"{"version":2,"mode":"foreman","settings":{"approvals":"auto","router":"inline","worktree":false}}"#,
        )
        .expect("sidecar");
        assert!(
            session_restores_foreman(&session),
            "the foreman sidecar must count"
        );

        std::fs::remove_file(push_suffix(&session, ".mode.json")).expect("remove sidecar");
        std::fs::write(
            push_suffix(&session, ".foreman.jsonl"),
            r#"{"v":1,"t":"snapshot","mode":"foreman","phase":"DELEGATING","generation":1,"reviewer":null,"nudges":0,"settings":{"approvals":"auto","router":"inline","worktree":false},"approvals":[],"allow_next_worker":false}"#,
        )
        .expect("journal");
        assert!(
            session_restores_foreman(&session),
            "a foreman journal must count even when the sidecar is gone"
        );

        std::fs::write(
            push_suffix(&session, ".mode.json"),
            r#"{"version":2,"mode":"normal","settings":{"approvals":"auto","router":"inline","worktree":false}}"#,
        )
        .expect("normal sidecar");
        assert!(
            session_restores_foreman(&session),
            "the journal still says foreman"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod startup_env_tests {
    use super::*;
    use clap::Parser;

    fn parsed(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("pir").chain(args.iter().copied())).expect("argv")
    }

    fn raw(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// Every flag the old in-`run()` handoff published still maps to exactly
    /// one environment value, and a bare invocation publishes nothing
    /// optional.
    #[test]
    fn startup_env_maps_every_flag_to_one_value() {
        assert_eq!(startup_env(&parsed(&[])), StartupEnv::default());

        assert!(startup_env(&parsed(&["--offline"])).offline);
        assert!(startup_env(&parsed(&["--verbose"])).verbose);
        assert!(startup_env(&parsed(&["--no-context-files"])).no_context_files);
        assert_eq!(
            startup_env(&parsed(&["--perf-profile", "efficient"]))
                .perf_profile
                .as_deref(),
            Some("efficient")
        );
        // Newline-joined exactly like the validated `PIR_CHECK` handoff.
        assert_eq!(
            startup_env(&parsed(&[
                "--check",
                "cargo test",
                "--check",
                "cargo clippy"
            ]))
            .check
            .as_deref(),
            Some("cargo test\ncargo clippy")
        );
    }

    /// The internal child-process entries own their argv and never parsed the
    /// flag surface, so the pre-runtime handoff must leave them alone.
    #[test]
    fn raw_entries_keep_their_own_argv() {
        assert!(raw_entry_owns_argv(&raw(&["js", "script.js"])));
        assert!(raw_entry_owns_argv(&raw(&["env-daemon", "serve"])));
        assert!(raw_entry_owns_argv(&raw(&["mcp-sd"])));
        assert!(raw_entry_owns_argv(&raw(&["__brush", "-c", "echo hi"])));
        assert!(raw_entry_owns_argv(&raw(&["__jobs-supervise", "job"])));
        assert!(raw_entry_owns_argv(&raw(&["__codemode-worker"])));
        assert!(raw_entry_owns_argv(&raw(&["grep", "needle", "."])));
        assert!(raw_entry_owns_argv(&raw(&["sed", "-n", "1p"])));

        assert!(!raw_entry_owns_argv(&[]));
        assert!(!raw_entry_owns_argv(&raw(&["print", "hello"])));
        assert!(!raw_entry_owns_argv(&raw(&["--offline"])));
    }
}

#[cfg(test)]
mod maintenance_exit_tests {
    use super::*;

    /// f24: `sessions prune` and `checkpoint restore` must not exit 0 when the
    /// report records per-file failures. The helper is the single exit-status
    /// decision both commands use.
    #[test]
    fn report_failures_are_a_nonzero_exit_that_names_each_failure() {
        // Clean report: success, nothing printed.
        assert!(maintenance_exit_status("sessions prune", "removed 1 session(s)", &[]).is_ok());

        let errors = vec![
            "failed to remove C:\\s\\a.jsonl: access denied".to_owned(),
            "failed to remove C:\\s\\b.jsonl: sharing violation".to_owned(),
        ];
        let error =
            maintenance_exit_status("checkpoint restore", "restored 1, unchanged 2", &errors)
                .expect_err("per-file failures must be a non-zero exit");
        let message = error.to_string();
        assert!(message.contains("checkpoint restore finished with 2 error(s)"));
        assert!(
            message.contains("restored 1, unchanged 2"),
            "partial success stays explicit"
        );
        for detail in &errors {
            assert!(
                message.contains(detail),
                "every failure and its reason is listed: {message}"
            );
        }
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pir-maintenance-exit-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn session_header(id: &str) -> String {
        format!(
            "{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\",\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"cwd\":\"C:\\\\\\\\repo\"}}\n"
        )
    }

    /// Hold `path` open in a way that denies both writes and deletes to every
    /// other handle (share mode = FILE_SHARE_READ). This is the "undeletable
    /// file" a real prune/restore hits: a session another process still has
    /// open, or a target another editor holds.
    #[cfg(windows)]
    fn lock_readonly(path: &std::path::Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ: u32 = 0x1;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .expect("lock file")
    }

    /// End-to-end over the real deletion helper (`prune_session_dir`): one
    /// expired session is deleted, one is locked and fails. The pass reports
    /// the failure, and the command-level decision turns that into `Err`
    /// instead of the previous silent `Ok(())`.
    #[cfg(windows)]
    #[test]
    fn prune_reports_a_locked_session_as_a_failure() {
        use pir::session_manager::{prune_session_dir, SessionRetentionPolicy};

        let dir = temp_dir("prune");
        let locked = dir.join("locked.jsonl");
        let deletable = dir.join("ok.jsonl");
        std::fs::write(&locked, session_header("locked")).expect("locked session");
        std::fs::write(&deletable, session_header("ok")).expect("ok session");
        // Past the 1h active-write safety window, so the planner selects both.
        let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
        for path in [&locked, &deletable] {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .expect("reopen")
                .set_modified(two_hours_ago)
                .expect("set mtime");
        }
        let policy = SessionRetentionPolicy {
            enabled: false,
            max_age_days: Some(0),
            max_sessions: None,
            max_bytes: None,
        };

        let guard = lock_readonly(&locked);
        let report = prune_session_dir(&dir, &policy, None);
        assert_eq!(
            report.removed.len(),
            1,
            "the unlocked session must be pruned"
        );
        assert_eq!(
            report.errors.len(),
            1,
            "the locked session must be reported: {report:?}"
        );
        assert!(report.errors[0].contains("locked.jsonl"), "{report:?}");
        assert!(
            maintenance_exit_status("sessions prune", "removed 1 session(s)", &report.errors)
                .is_err(),
            "a failed deletion must not exit 0"
        );
        drop(guard);

        // The failure was the lock, not the policy: once released the same
        // policy prunes the file and the exit decision is success.
        let report = prune_session_dir(&dir, &policy, None);
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.removed.len(), 1);
        assert!(
            maintenance_exit_status("sessions prune", "removed 1 session(s)", &report.errors)
                .is_ok()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End-to-end over the real restore path (`CheckpointStore::restore`): a
    /// checkpoint whose target cannot be written reports the failure, and the
    /// command-level decision turns that into `Err`; unlocking the target
    /// makes the same restore succeed with exit success.
    #[cfg(windows)]
    #[test]
    fn restore_reports_an_unwritable_target_as_a_failure() {
        use pir::checkpoints::CheckpointStore;

        let root = temp_dir("restore");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let session = root.join("s.jsonl");
        std::fs::write(&session, session_header("restore")).expect("session");
        let target = workspace.join("f.txt");
        std::fs::write(&target, b"before").expect("prior content");

        let store = CheckpointStore::open(&session)
            .expect("store")
            .with_workspace_root(workspace.clone());
        let checkpoint = store
            .snapshot("edit", std::slice::from_ref(&target))
            .expect("snapshot");
        std::fs::write(&target, b"after!").expect("mutate");

        let guard = lock_readonly(&target);
        let report = store.restore(&checkpoint.id, false).expect("restore runs");
        assert_eq!(report.restored, 0);
        assert_eq!(
            report.errors.len(),
            1,
            "the unwritable target must be reported: {report:?}"
        );
        assert!(report.errors[0].contains("f.txt"), "{report:?}");
        assert!(
            maintenance_exit_status(
                "checkpoint restore",
                "restored 0, deleted 0, unchanged 0",
                &report.errors
            )
            .is_err(),
            "a failed restore must not exit 0"
        );
        drop(guard);

        let report = store.restore(&checkpoint.id, false).expect("restore runs");
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.restored, 1);
        assert_eq!(std::fs::read(&target).expect("content"), b"before");
        assert!(maintenance_exit_status(
            "checkpoint restore",
            "restored 1, deleted 0, unchanged 0",
            &report.errors
        )
        .is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }
}
