//! The standalone script runner (`pir js <file|-> [args...]`).
//!
//! This is the whole "run one JS/TS file as a process" entry, documented in
//! `pir`'s `js_mode`: real stdio, real argv, real exit codes, real fs roots.
//! It lives here because none of it touches the agent — the runtime loads the
//! entry file, runs it, drains the event loop and reports the exit code.
//!
//! A host with its own argv parsing calls [`run_script`] / [`run_eval`]
//! directly; [`script_limits`] states the resource policy both use.

use std::path::{Path, PathBuf};

use crate::api::script_boot_source;
use crate::limits::ExtensionLimits;
use crate::loader::{module_name_for, script_entry_module_js};
use crate::runtime::package_entry_root;
use crate::runtime::ExtensionRuntime;
use crate::types::ExtensionConfig;

/// `PIR_JS_MEMORY_MB`: the explicit heap cap of a standalone script run, in
/// MiB (`0` = no cap). This is a script-runner knob only: the extension host's
/// `PI_EXT_MEMORY_MB` / `extensionLimits.memoryMb` are deliberately NOT read
/// here (see [`script_limits`]).
pub const ENV_JS_MEMORY_MB: &str = "PIR_JS_MEMORY_MB";

/// QuickJS resource limits of a standalone script runtime.
///
/// A script process is not an extension: its workload (large JSON/files,
/// long-running node-style scripts) routinely needs a heap far above the
/// extension actor's low-resource safety net. Passing `limits: None` would
/// resolve the GLOBAL settings file plus the `PI_EXT_*` environment through
/// [`ExtensionLimits::resolve`], silently capping the script at 128 MiB (or
/// whatever an operator configured for extensions) and failing it with the
/// extension-host error text on exhaustion.
///
/// The injection seam is used instead — `Some(limits)` is adopted verbatim,
/// with no settings/env overlay — so the heap is uncapped by default and only
/// an explicit [`ENV_JS_MEMORY_MB`] opts into a cap. The stack and timeout
/// fields keep the extension defaults; script runs drive their own thread
/// stack and are not dispatched through the extension call-timeout machinery.
pub fn script_limits() -> ExtensionLimits {
    ExtensionLimits {
        memory_bytes: script_memory_bytes(),
        ..ExtensionLimits::default()
    }
}

/// [`ENV_JS_MEMORY_MB`] parsed into a byte cap; absent or `0` = no cap.
/// A malformed value is reported on stderr and treated as absent.
fn script_memory_bytes() -> Option<usize> {
    let raw = std::env::var(ENV_JS_MEMORY_MB).ok()?;
    match raw.trim().parse::<u64>() {
        Ok(0) => None,
        Ok(mb) => Some(usize::try_from(mb.saturating_mul(1024 * 1024)).unwrap_or(usize::MAX)),
        Err(_) => {
            eprintln!(
                "Error: {ENV_JS_MEMORY_MB}=\"{raw}\" ignored: expected MiB as a non-negative integer"
            );
            None
        }
    }
}

/// Resolve the entry file: relative paths anchor at the cwd (Node semantics),
/// with the loader's `.js -> .ts` fallback so `js foo` (or `js foo.js`) can
/// pick up a TS source.
pub fn resolve_script_path(file: &str) -> Option<PathBuf> {
    let given = Path::new(file);
    let absolute = if given.is_absolute() {
        given.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(given)
    };
    let mut candidates = vec![absolute.clone()];
    if absolute.extension().and_then(|ext| ext.to_str()) == Some("js") {
        candidates.push(absolute.with_extension("ts"));
    } else if absolute.extension().is_none() {
        let mut ts = absolute.into_os_string();
        ts.push(".ts");
        candidates.push(PathBuf::from(ts));
    }
    candidates.into_iter().find(|candidate| candidate.is_file())
}

/// Build the script-mode runtime, run the entry module, drain the event loop,
/// and return the exit code. The runtime's `Drop` (which emits the Node final
/// `exit` event) runs before this returns on the success path — exit listeners
/// observe the code the process will carry, like Node.
pub async fn run_script(
    script_path: PathBuf,
    argv: Vec<String>,
    exec_path: String,
    exec_argv: Vec<String>,
) -> i32 {
    let config = ExtensionConfig {
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        mode: "script".to_string(),
        // Explicit injection: the standalone script runner must not inherit
        // the extension host's heap policy (see [`script_limits`]).
        limits: Some(script_limits()),
        // The standalone runner owns the whole process, so `process.exit(n)`
        // in the script is the intended way to set its exit code (the boot
        // overlay calls `__pir_host.exitProcess`). An extension, context-mode
        // or worker runtime does NOT get that bridge.
        allow_process_exit: true,
        ..Default::default()
    };
    let runtime = match ExtensionRuntime::new(config).await {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Error: failed to start the script runtime: {error}");
            return 1;
        }
    };

    // Keep the supplied script directory and its nearest package boundary as
    // explicit module roots. Check the real file before reading the entry; the
    // target directory of a symlinked script is not an implicit grant.
    if let Some(dir) = script_path.parent() {
        runtime.allow_root(dir.to_path_buf());
    }
    runtime.allow_root(package_entry_root(&script_path));
    let Some(script_path) = runtime.allowed_entry_path(&script_path) else {
        eprintln!(
            "Error: script entry is outside the allowed extension roots or not a real file: {}",
            script_path.display()
        );
        return 1;
    };

    // Script-mode overlay: argv/execPath/execArgv + real-stdio console +
    // process.exit.
    let boot = script_boot_source()
        .replace(
            "__PIR_SCRIPT_ARGV__",
            &serde_json::to_string(&argv).unwrap_or_else(|_| "[]".to_string()),
        )
        .replace(
            "__PIR_SCRIPT_EXEC_PATH__",
            &serde_json::to_string(&exec_path).unwrap_or_else(|_| "\"pir\"".to_string()),
        )
        .replace(
            "__PIR_SCRIPT_EXEC_ARGV__",
            &serde_json::to_string(&exec_argv).unwrap_or_else(|_| "[]".to_string()),
        );
    if let Err(error) = runtime.eval_boot(&boot).await {
        eprintln!("Error: script runtime boot failed: {error}");
        return 1;
    }

    let module_name = module_name_for(&script_path);

    // Top-level-await downgrade for the entry only: QuickJS rejects `await`
    // at module top level, so the entry is pre-transpiled with the async-IIFE
    // wrapper and seeded into the module cache. Imported modules keep native
    // ESM semantics; CJS entries keep their own loader path.
    if let Some(entry_js) = script_entry_module_js(&script_path) {
        if let Err(error) = runtime.seed_module_js(&module_name, &entry_js) {
            eprintln!("Error: script entry transpile failed: {error}");
            return 1;
        }
    }

    // Entry import + top-level execution. An uncaught module error prints its
    // stack on stderr and exits 1 (Node's uncaught-exception contract).
    match runtime.run_script(&module_name).await {
        Ok(Ok(())) => {}
        Ok(Err(stack)) => {
            eprintln!("{stack}");
            return 1;
        }
        Err(error) => {
            eprintln!("Error: {error}");
            return 1;
        }
    }

    finish(&runtime).await
}

/// `-e/--eval <code>` and the stdin script (`-`): Node's eval semantics on the
/// same script-mode runtime.
///
/// The code is wrapped in a function body and evaluated in the global scope —
/// Node's `-e` is CJS, i.e. also a function body, so top-level `return`,
/// `var` scoping and `require` behave the way an eval script expects. `require`
/// is the CJS bridge bound to the cwd (`__pirMakeRequire`), with `module` /
/// `exports` / `__filename` ("[eval]") / `__dirname` (".") defined the way
/// Node's eval scope defines them. `process.argv` is the injected
/// `[execPath, ...args]`.
pub async fn run_eval(
    code: String,
    argv: Vec<String>,
    exec_path: String,
    exec_argv: Vec<String>,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let config = ExtensionConfig {
        cwd: cwd.clone(),
        mode: "script".to_string(),
        // Explicit injection: the standalone script runner must not inherit
        // the extension host's heap policy (see [`script_limits`]).
        limits: Some(script_limits()),
        // Same reasoning as the entry-module runner above: this process exists
        // only to run the script, so `process.exit(n)` must reach the host.
        allow_process_exit: true,
        ..Default::default()
    };
    let runtime = match ExtensionRuntime::new(config).await {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Error: failed to start the script runtime: {error}");
            return 1;
        }
    };
    // Eval is explicitly cwd-scoped, unlike extension runtimes. Bare npm
    // imports use the loader's separate, package-scoped resolution policy.
    runtime.allow_root(cwd.clone());

    // Script-mode overlay: argv/execPath/execArgv + real-stdio console +
    // process.exit (the overlay's `__pirScriptRun` module runner stays unused
    // here).
    let boot = script_boot_source()
        .replace(
            "__PIR_SCRIPT_ARGV__",
            &serde_json::to_string(&argv).unwrap_or_else(|_| "[]".to_string()),
        )
        .replace(
            "__PIR_SCRIPT_EXEC_PATH__",
            &serde_json::to_string(&exec_path).unwrap_or_else(|_| "\"pir\"".to_string()),
        )
        .replace(
            "__PIR_SCRIPT_EXEC_ARGV__",
            &serde_json::to_string(&exec_argv).unwrap_or_else(|_| "[]".to_string()),
        );
    if let Err(error) = runtime.eval_boot(&boot).await {
        eprintln!("Error: script runtime boot failed: {error}");
        return 1;
    }

    // The CJS eval scope (Node's -e): a cwd-bound require plus the module
    // carrier globals.
    let scope = format!(
        "globalThis.require = globalThis.__pirMakeRequire({dir});\n\
         globalThis.module = {{ exports: {{}} }};\n\
         globalThis.exports = globalThis.module.exports;\n\
         globalThis.__filename = \"[eval]\";\n\
         globalThis.__dirname = \".\";\n",
        dir = serde_json::to_string(&cwd.display().to_string())
            .unwrap_or_else(|_| "\".\"".to_string()),
    );
    if let Err(error) = runtime.eval_boot(&scope).await {
        eprintln!("Error: script runtime boot failed: {error}");
        return 1;
    }

    // Sync throws are reported as Node's uncaught-exception block: the
    // recorded stack on stderr, exit 1, pending timers abandoned.
    let wrapped = format!(
        "(() => {{ try {{\n{code}\n; return JSON.stringify({{ ok: true }});\n\
         }} catch (error) {{ return JSON.stringify({{ ok: false, stack: error && error.stack ? String(error.stack) : String(error) }}); }} }})()"
    );
    match runtime.eval_json(&wrapped).await {
        Ok(outcome) => {
            if outcome.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
                let stack = outcome
                    .get("stack")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("Uncaught error");
                eprintln!("{stack}");
                return 1;
            }
        }
        Err(error) => {
            eprintln!("Error: {error}");
            return 1;
        }
    }

    finish(&runtime).await
}

/// Shared script/eval tail: drain the event loop, deliver (or report) the
/// unhandled rejections, and read the final exit code.
pub async fn finish(runtime: &ExtensionRuntime) -> i32 {
    // Event-loop drain: pending jobs, timers, in-flight fetch/child work.
    runtime.wait_idle().await;

    // Node's unhandled-rejection contract: a promise rejected with no handler
    // prints `Unhandled promise rejection: <stack>` on stderr and exits 1.
    // When the script installed its own `process.on("unhandledRejection")`
    // listener, the record is delivered to it instead (minimal tier: the
    // reason arrives as an Error carrying the recorded stack text, not the
    // original object).
    let rejections = runtime.take_unhandled_rejections().await;
    if !rejections.is_empty() {
        let has_listener: bool = runtime
            .eval_json(
                "JSON.stringify(typeof process === \"object\" && typeof process.listenerCount === \"function\" ? { n: process.listenerCount(\"unhandledRejection\") } : { n: 0 })",
            )
            .await
            .ok()
            .and_then(|value| {
                value
                    .get("n")
                    .and_then(serde_json::Value::as_u64)
                    .map(|n| n > 0)
            })
            .unwrap_or(false);
        if has_listener {
            for reason in &rejections {
                let payload = serde_json::to_string(reason)
                    .unwrap_or_else(|_| "\"promise rejection\"".to_string());
                let snippet =
                    format!("process.emit(\"unhandledRejection\", new Error({payload}), process);");
                let _ = runtime.eval_boot(&snippet).await;
            }
        } else {
            for reason in &rejections {
                eprintln!("Unhandled promise rejection: {reason}");
            }
            return 1;
        }
    }

    runtime.read_exit_code().await.unwrap_or(0)
}
