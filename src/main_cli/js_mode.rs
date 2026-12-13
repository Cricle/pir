//! `pir js <file> [args...]` — the subprocess script runner (node-compat
//! roadmap item B).
//!
//! Runs a standalone JS/TS file on pir's embedded QuickJS runtime with the
//! full node-compat layer, as a spawned child process would see it: real
//! stdio (`console.log` writes the process stdout), real argv
//! (`[execPath, file, ...args]` with `execPath` pointing back at the pir
//! binary), real exit codes (0 / `process.exit(n)` / 1 on an uncaught
//! module error), and the fs roots a script expects (script dir + cwd +
//! `~/.pi` + temp).
//!
//! Wiring (see `main_cli/run_mode.rs`): `js` is intercepted BEFORE clap and
//! argv preprocessing — script arguments are verbatim `process.argv`
//! material, so an unknown `--flag=value` must reach the script rather than
//! the extension-flag collector (the same reason the hidden codemode worker
//! intercepts early). No settings load, no trust resolution, no migrations,
//! no tracing, and above all no extension discovery: a script run loads only
//! its own entry file (npm dependencies of that file still resolve through
//! the normal loader). That keeps `pir js` cheap and keeps it from touching
//! any agent-session surface.
//!
//! Three node-CLI-shaped entry forms exist, because this subcommand is also
//! the target of the node-executable shim (`pir-node`'s child_process table
//! routes `spawn("node", …)` / `exec("node …")` here):
//!
//! * `pir js <file> [args...]` — the file runner (item B; unchanged).
//! * `pir js -e <code> [args...]` / `--eval <code>` / `--eval=<code>` —
//!   Node's `--eval`: the code runs as a CJS script in the global scope with
//!   `require` bound to the cwd, and `process.argv` is `[execPath, ...args]`
//!   (Node's `-e` argv shape: the code itself never appears in argv).
//! * `pir js -` — Node's stdin script: the whole stdin is read, then run
//!   through the same eval path (Node treats stdin as CJS without
//!   `--input-type`).
//! * `pir js -v` / `--version` — not the `js` runner's business, but the shim
//!   translation target for `node --version`: it claims the node
//!   compatibility baseline (see [`NODE_COMPAT_VERSION`]) instead of pir's
//!   own version. Deliberate compatibility masquerade.
//! * `pir [node-flags…] <file> [args...]` — the same runner reached through
//!   Node's respawn shape (`spawn(process.execPath, [file, …])`), with the
//!   V8-only flags in [`IGNORED_NODE_BOOL_FLAGS`] / [`IGNORED_NODE_VALUE_FLAGS`]
//!   dropped. Only an existing JS/TS file can take this path, so a prompt is
//!   never reinterpreted (see [`node_style_invocation`]).

use std::io::Read as _;
use std::path::Path;

use pir_js_runtime::script::{resolve_script_path, run_eval, run_script};

/// The Node version the node-executable shim claims. `node --version`,
/// `node -v`, `execFile("node", ["--version"])` and `execSync("node -v")` are
/// routed to `pir js --version`, which prints exactly this. The string is the
/// baseline the vendored node test suites and the shims were verified
/// against (see `assert_shim.js.txt` / `path_shim.js.txt` headers), so an
/// extension that gates behavior on the node version sees a coherent value.
///
/// This is an intentional compatibility lie: pir is not Node. `pir --version`
/// keeps reporting the real pir version, and no attempt is made to hide the
/// difference anywhere else (`process.execPath` in a routed child is the pir
/// binary, and `process.versions.node` remains the host stub's value).
const NODE_COMPAT_VERSION: &str = "v24.19.0";


/// Stack for the script thread: the entry module transpile (swc) and the
/// QuickJS runtime both recurse on deep module graphs; match the generous
/// main-thread budget rather than the 2 MB spawn default. Shared with
/// `src/main.rs` through [`pir::env_daemon::stack_budget_bytes`], so the two
/// entry points cannot drift apart.
fn script_thread_stack() -> usize {
    pir::env_daemon::stack_budget_bytes(cfg!(debug_assertions))
}

/// What one `pir js` invocation runs.
enum Entry {
    /// `pir js <file> [args...]`: import the file as the entry module.
    File { file: String, args: Vec<String> },
    /// `-e/--eval <code>` and the stdin script (`-`): evaluated as a CJS
    /// script in the global scope (Node's `-e` semantics).
    Eval { code: String, args: Vec<String> },
}

/// Entry point for `pir js <file|-> [args...]` (args exclude the `js`
/// subcommand itself). Returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    run_with_exec_argv(args, &[])
}

/// [`run`] with the Node options the process was started with (the
/// `pir [node-flags] <script>` respawn shape). They are not applied — this
/// runtime has no V8 flag set — but they are reported through
/// `process.execArgv`, which Node's own `test/common` uses to decide whether a
/// script still has to re-exec itself with its `// Flags:`.
pub fn run_with_exec_argv(args: &[String], exec_argv: &[String]) -> i32 {
    if args.first().map(String::as_str) == Some("--help")
        || args.first().map(String::as_str) == Some("-h")
    {
        println!("Usage: pir js <file|-> [args...]");
        println!("       pir js -e <code> [args...]");
        println!("       pir js --version");
        println!("       pir [node flags] <file> [args...]");
        println!();
        println!("Run a JavaScript/TypeScript file on pir's built-in QuickJS runtime with the");
        println!("node compatibility layer, as a spawned child process: real stdio, real argv,");
        println!("real exit codes. Arguments after <file> are passed to the script verbatim");
        println!("(process.argv[2..]).");
        println!();
        println!(
            "  <file>          entry module (`.js`/`.ts`; a relative path anchors at the cwd)"
        );
        println!("  -e, --eval      evaluate <code> as a CJS script (require bound to the cwd);");
        println!("                  process.argv is [execPath, ...args]");
        println!("  -               read the script from stdin (same CJS eval path)");
        println!(
            "  -v, --version   print the claimed node compatibility version ({NODE_COMPAT_VERSION})"
        );
        return 0;
    }
    // Node-version masquerade (see the module header): the shim routes
    // `node --version` / `node -v` here.
    if args.first().map(String::as_str) == Some("--version")
        || args.first().map(String::as_str) == Some("-v")
    {
        println!("{NODE_COMPAT_VERSION}");
        return 0;
    }

    let entry = match parse_entry(args) {
        Ok(entry) => entry,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };

    let argv = script_argv(&entry);

    // `process.execPath` points back at this binary, so
    // `child_process.spawn(process.execPath, ["js", other.js])` re-enters
    // the runner — the ecosystem pattern (mcp-cli, bridges) is built on it.
    // The routed node shim (the child_process table in `pir-node`) relies on
    // the same property: it spawns this binary with `js` prepended, never a
    // real node.
    let exec_path = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "pir".to_string());
    let mut full_argv: Vec<String> = Vec::with_capacity(argv.len() + 1);
    full_argv.push(exec_path.clone());
    full_argv.extend(argv);
    let exec_argv = exec_argv.to_vec();

    // rquickjs futures are !Send: run the whole script on a dedicated thread
    // with a current-thread tokio runtime + LocalSet (the extension actor
    // pattern, `extensions/handle/actor.rs`).
    let spawned = std::thread::Builder::new()
        .name("pir-js".to_owned())
        .stack_size(script_thread_stack())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("Error: failed to start the script executor: {error}");
                    return 1;
                }
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&runtime, async move {
                match entry {
                    Entry::File { file, .. } => {
                        let Some(script_path) = resolve_script_path(&file) else {
                            eprintln!("Error: Cannot find module '{file}'");
                            return 1;
                        };
                        run_script(script_path, full_argv, exec_path, exec_argv).await
                    }
                    Entry::Eval { code, .. } => {
                        run_eval(code, full_argv, exec_path, exec_argv).await
                    }
                }
            })
        });
    match spawned {
        Ok(handle) => match handle.join() {
            Ok(code) => code,
            Err(_) => {
                eprintln!("Error: script worker panicked");
                1
            }
        },
        Err(error) => {
            eprintln!("Error: failed to spawn the script worker: {error}");
            1
        }
    }
}

/// Parse the leading `pir js` options into an [`Entry`]. Only the leading
/// token(s) are inspected: everything after the entry is verbatim script
/// material (an unknown `--flag=value` after the file must reach the script,
/// and a leading one is treated as the file name, exactly as before).
fn parse_entry(args: &[String]) -> Result<Entry, String> {
    let Some(first) = args.first() else {
        return Err("Usage: pir js <file|-> [args...]".to_owned());
    };
    let rest = &args[1..];
    match first.as_str() {
        "-e" | "--eval" => {
            let Some(code) = rest.first() else {
                return Err(format!("Error: {first} requires a script argument"));
            };
            Ok(Entry::Eval {
                code: code.clone(),
                args: rest[1..].to_vec(),
            })
        }
        _ if first.starts_with("--eval=") => Ok(Entry::Eval {
            code: first["--eval=".len()..].to_owned(),
            args: rest.to_vec(),
        }),
        "-" => {
            let mut code = String::new();
            if let Err(error) = std::io::stdin().read_to_string(&mut code) {
                return Err(format!("Error: reading the stdin script failed: {error}"));
            }
            Ok(Entry::Eval {
                code,
                args: rest.to_vec(),
            })
        }
        // A leading `--` separates pir-level flags from script arguments
        // (Node convention); it never reaches process.argv.
        file => {
            let script_args: &[String] = if rest.first().map(String::as_str) == Some("--") {
                &rest[1..]
            } else {
                rest
            };
            Ok(Entry::File {
                file: file.to_owned(),
                args: script_args.to_vec(),
            })
        }
    }
}

/// Node CLI flags `pir` accepts and ignores when they precede a script.
///
/// They only steer V8/Node internals this runtime does not implement, yet
/// test harnesses and worker pools put them in front of the script whenever
/// they respawn `process.execPath`. An option not listed here is not claimed:
/// it falls back to the pi command line and keeps its existing error, so this
/// list can never silently swallow a real typo.
const IGNORED_NODE_BOOL_FLAGS: &[&str] = &[
    "--no-warnings",
    "--trace-warnings",
    "--throw-deprecation",
    "--trace-deprecation",
    "--no-deprecation",
    "--pending-deprecation",
    "--enable-source-maps",
    "--no-enable-source-maps",
    "--preserve-symlinks",
    "--preserve-symlinks-main",
    "--frozen-intrinsics",
    "--force-context-aware",
    "--zero-fill-buffers",
    "--abort-on-uncaught-exception",
    "--openssl-legacy-provider",
    "--use-openssl-ca",
    "--no-use-openssl-ca",
    "--interpreted-frames-native-stack",
];

/// Node flags above that consume the following argv token when no `=` value
/// is attached.
const IGNORED_NODE_VALUE_FLAGS: &[&str] = &[
    "--max-old-space-size",
    "--max-semi-space-size",
    "--stack-size",
    "--v8-pool-size",
    "--inspect-port",
    "--title",
    "--icu-data-dir",
    "--diagnostic-dir",
    "--redirect-warnings",
    "--env-file",
    "--conditions",
    "--disable-warning",
    "--heapsnapshot-signal",
    "--openssl-config",
    "--tls-cipher-list",
    "--unhandled-rejections",
    "--dns-result-order",
    "--report-directory",
    "--report-filename",
];

/// Flag families whose individual members are all no-ops here.
const IGNORED_NODE_FLAG_PREFIXES: &[&str] = &[
    "--inspect",
    "--experimental-",
    "--no-experimental-",
    "--trace-",
    "--report-",
];

/// Recognize Node's `spawn(process.execPath, [node-flags…, script, …])` shape
/// and rewrite it to the `pir js` argv shape (`[script, …args]`).
///
/// `None` unless every leading option is ignorable *and* the first positional
/// is an existing JavaScript/TypeScript file. A prompt, a pi subcommand, or
/// `--print`-style invocation therefore never turns into a script run.
pub fn node_style_invocation(args: &[String]) -> Option<(Vec<String>, Vec<String>)> {
    let mut index = 0;
    let mut exec_argv: Vec<String> = Vec::new();
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            // Node's end-of-options marker: the next token is the script.
            index += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        let name = arg.split_once('=').map_or(arg, |(name, _)| name);
        if !ignored_node_flag(name) {
            return None;
        }
        exec_argv.push(args[index].clone());
        let inline_value = arg.len() > name.len();
        index += 1;
        if !inline_value && IGNORED_NODE_VALUE_FLAGS.contains(&name) {
            if let Some(value) = args.get(index) {
                exec_argv.push(value.clone());
            }
            index += 1;
        }
    }
    let script = args.get(index)?;
    if !is_script_path(script) {
        return None;
    }
    Some((exec_argv, args[index..].to_vec()))
}

fn ignored_node_flag(name: &str) -> bool {
    IGNORED_NODE_BOOL_FLAGS.contains(&name)
        || IGNORED_NODE_VALUE_FLAGS.contains(&name)
        || IGNORED_NODE_FLAG_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// `pir <path>` is a script run only when `<path>` exists and carries a
/// JavaScript/TypeScript extension; every other positional stays a prompt.
fn is_script_path(path: &str) -> bool {
    const EXTENSIONS: &[&str] = &["js", "mjs", "cjs", "ts", "mts", "cts"];
    let candidate = Path::new(path);
    candidate.is_file()
        && candidate
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// The script's `process.argv` tail (argv[0], the pir executable, is added by
/// the caller).
///
/// * file: `[file, ...args]` — argv[1] is the entry path (Node file mode).
/// * eval / stdin: `[...args]` — Node's `-e` shape: the code is not in argv.
fn script_argv(entry: &Entry) -> Vec<String> {
    match entry {
        Entry::File { file, args } => {
            let mut argv = Vec::with_capacity(args.len() + 1);
            argv.push(file.clone());
            argv.extend(args.iter().cloned());
            argv
        }
        Entry::Eval { args, .. } => args.clone(),
    }
}

