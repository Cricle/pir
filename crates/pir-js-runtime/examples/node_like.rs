//! A minimal `node`-like CLI over `pir-js-runtime` — no `pir`, no agent.
//!
//! ```text
//! cargo run -p pir-js-runtime --example node_like -- script.js [args...]
//! cargo run -p pir-js-runtime --example node_like -- -e 'console.log(1+1)'
//! terminal: cargo run -p pir-js-runtime --example node_like -- -          # stdin
//! ```
//!
//! This is the whole embedding surface: resolve the entry, hand it to
//! [`pir_js_runtime::script::run_script`], and return its exit code. The
//! runtime crate supplies the Node builtins, the embedded shims, the module
//! loader and the QuickJS host; nothing here knows what an agent is.
//!
//! `pir`'s own `pir js` entry is the same call with its argv conventions (and
//! node-flag dropping) layered on top — see `src/main_cli/js_mode.rs`.

use std::io::Read as _;
use std::process::ExitCode;

use pir_js_runtime::script::{resolve_script_path, run_eval, run_script};

fn main() -> ExitCode {
    let mut argv = std::env::args();
    let exec_path = argv.next().unwrap_or_else(|| "node_like".to_string());
    let rest: Vec<String> = argv.collect();

    // `-e <code>` and `-` (stdin) mirror Node; anything else is a file.
    let code = match rest.first().map(String::as_str) {
        Some("-e") | Some("--eval") => {
            let Some(source) = rest.get(1) else {
                eprintln!("node_like: -e needs a script");
                return ExitCode::from(2);
            };
            let script_argv: Vec<String> = rest[2..].to_vec();
            block_on_run_eval(source.clone(), script_argv, exec_path, Vec::new())
        }
        Some("-") => {
            let mut source = String::new();
            if let Err(error) = std::io::stdin().read_to_string(&mut source) {
                eprintln!("node_like: cannot read stdin: {error}");
                return ExitCode::from(1);
            }
            block_on_run_eval(source, rest[1..].to_vec(), exec_path, Vec::new())
        }
        Some(file) => {
            let Some(path) = resolve_script_path(file) else {
                eprintln!("node_like: cannot find {file}");
                return ExitCode::from(1);
            };
            // `process.argv` is `[<script>, ...args]` — the entry name is part
            // of the list (the runner splices it in verbatim, and
            // `pir js` passes the same shape).
            let mut script_argv = vec![file.to_string()];
            script_argv.extend(rest[1..].iter().cloned());
            block_on_run_script(path, script_argv, exec_path, Vec::new())
        }
        None => {
            eprintln!("usage: node_like <file> [args...] | -e <code> | -");
            return ExitCode::from(2);
        }
    };
    ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1))
}

/// A current-thread tokio runtime: every await in the script runner is tokio
/// I/O (child processes, net, timers), so the example builds the runtime the
/// crate already depends on instead of reimplementing a waker loop.
fn block_on(future: impl std::future::Future<Output = i32>) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("node_like: cannot start the executor: {error}");
            return 1;
        }
    };
    runtime.block_on(future)
}

fn block_on_run_script(
    path: std::path::PathBuf,
    argv: Vec<String>,
    exec_path: String,
    exec_argv: Vec<String>,
) -> i32 {
    block_on(run_script(path, argv, exec_path, exec_argv))
}

fn block_on_run_eval(
    code: String,
    argv: Vec<String>,
    exec_path: String,
    exec_argv: Vec<String>,
) -> i32 {
    block_on(run_eval(code, argv, exec_path, exec_argv))
}
