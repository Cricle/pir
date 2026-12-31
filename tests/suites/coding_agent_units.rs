//! Coding-agent unit tests moved out of `src/coding_agent/**` inline
//! `#[cfg(test)]` modules:
//!
//! - `src/coding_agent/tool_selection.rs` → the `PerformanceProfile`-driven
//!   implicit tool selection (`performance_selection_tests`);
//! - `src/coding_agent/context.rs` → the total context-budget truncation
//!   (`context_budget_tests`);
//! - `src/coding_agent/tools/bash.rs` → the whole-filesystem search refusal
//!   (`broad_search_tests`) and the Windows PATH → MSYS spelling conversion
//!   (`msys_path_tests`);
//! - `src/coding_agent/tools/util.rs` → the shell-substitution refusal in
//!   `workspace_path_parts` (`path_substitution_tests`);
//! - `src/coding_agent/task.rs` → the durable-task budget boundary that gates
//!   the check-repair turn (`budget_tests`).
//!
//! Every private item those modules drove now has a `#[doc(hidden)] pub` seam
//! in `src/` (documented at its definition); the assertions are unchanged.

use pir::agent::tool_execution::ToolExposure;
use pir::coding_agent::tool_selection::{
    resolve_tool_selection_with_availability_and_profile, AvailableTool,
};
use pir::config::settings::{PerformanceProfile, DEFAULT_TOOL_NAMES};

// ---------------------------------------------------------------------------
// src/coding_agent/tool_selection.rs — performance_selection_tests
// ---------------------------------------------------------------------------

fn available() -> Vec<AvailableTool> {
    vec![
        AvailableTool::registered("read", ToolExposure::Direct, true),
        AvailableTool::registered("bash", ToolExposure::Direct, true),
        AvailableTool::registered("edit", ToolExposure::Direct, true),
        AvailableTool::registered("write", ToolExposure::Direct, true),
        AvailableTool::registered("todo", ToolExposure::Direct, true),
    ]
}

#[test]
fn balanced_implicit_selection_stays_none() {
    let resolved = resolve_tool_selection_with_availability_and_profile(
        None,
        &[],
        &[],
        false,
        false,
        &available(),
        &DEFAULT_TOOL_NAMES,
        PerformanceProfile::Balanced,
    )
    .expect("valid selection");
    assert!(resolved.is_none());
}

#[test]
fn efficient_implicit_selection_is_core_four() {
    let resolved = resolve_tool_selection_with_availability_and_profile(
        None,
        &[],
        &[],
        false,
        false,
        &available(),
        &DEFAULT_TOOL_NAMES,
        PerformanceProfile::Efficient,
    )
    .expect("valid selection")
    .expect("efficient profile selects core tools");
    assert_eq!(
        resolved.enabled,
        DEFAULT_TOOL_NAMES
            .iter()
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>()
    );
    assert!(resolved.uses_default_tools);
}

#[test]
fn explicit_tools_win_over_efficient_default() {
    let resolved = resolve_tool_selection_with_availability_and_profile(
        None,
        &["todo".to_owned()],
        &[],
        false,
        false,
        &available(),
        &DEFAULT_TOOL_NAMES,
        PerformanceProfile::Efficient,
    )
    .expect("valid selection")
    .expect("explicit selection");
    assert_eq!(resolved.enabled, vec!["todo".to_owned()]);
}

// ---------------------------------------------------------------------------
// src/coding_agent/context.rs — context_budget_tests
// ---------------------------------------------------------------------------

#[test]
fn total_budget_truncates_at_utf8_boundary_and_marks_it() {
    use std::path::PathBuf;

    let files = vec![(PathBuf::from("a.md"), "é".repeat(100))];
    let out = pir::coding_agent::context::truncate_context_files(files, 80);
    assert_eq!(out.len(), 1);
    assert!(out[0]
        .1
        .ends_with("[context truncated by performance profile]"));
    assert!(out[0].1.is_char_boundary(out[0].1.len()));
}

// ---------------------------------------------------------------------------
// src/coding_agent/tools/bash.rs — broad_search_tests
// ---------------------------------------------------------------------------

#[test]
fn root_searches_are_refused_but_scoped_ones_are_allowed() {
    use pir::coding_agent::tools::broad_search_violation;

    assert!(broad_search_violation("find / -name '*.log'").is_some());
    assert!(broad_search_violation("grep -R foo /tmp").is_some());
    assert!(broad_search_violation("rg pattern /").is_some());
    // `cd` into a temp/scratch dir is harmless on its own (the old guard
    // rejected it as a false positive). A bare home/root switch stays refused,
    // and the whole-filesystem SCAN forms above remain refused.
    assert!(broad_search_violation("cd /tmp && node --test").is_none());
    assert!(broad_search_violation("cd /tmp").is_none());
    assert!(broad_search_violation("cd /var/tmp/scratch && rg foo .").is_none());
    assert!(broad_search_violation("cd /").is_some());
    assert!(broad_search_violation("cd ~ && rg foo").is_some());
    assert!(broad_search_violation("cd $HOME").is_some());
    assert!(broad_search_violation("cd /home && find . -name x").is_some());
    assert!(broad_search_violation("cd /root").is_some());
    assert!(broad_search_violation("cd /* && ls").is_some());
    assert!(broad_search_violation("find /* -name app.log").is_some());
    assert!(broad_search_violation("find /tmp -name '*.log'").is_some());
    assert!(broad_search_violation("cd /tmp/pir-hard-logq-project && node --test").is_none());
    assert!(broad_search_violation("cd ~/project && rg foo").is_none());
    assert!(broad_search_violation("find . -name '*.log'").is_none());
    assert!(broad_search_violation("rg pattern src").is_none());
    assert!(broad_search_violation("grep -R foo test").is_none());
}

// ---------------------------------------------------------------------------
// src/coding_agent/tools/bash.rs — msys_path_tests (Windows only)
// ---------------------------------------------------------------------------

#[cfg(windows)]
#[test]
fn windows_path_entries_become_msys_drive_paths() {
    use pir::coding_agent::tools::msys_path_from_windows;

    assert_eq!(
        msys_path_from_windows(r"C:\wp\bin;D:/tools/node;/c/already"),
        "/c/wp/bin:/d/tools/node:/c/already"
    );
}

// ---------------------------------------------------------------------------
// src/coding_agent/tools/bash.rs — transport_tests (upstream `getBashShellConfig`)
// ---------------------------------------------------------------------------

/// Upstream `getBashShellConfig` (`utils/shell.ts:41-47`): only a Windows
/// `bash.exe`/`bash` outside `WindowsApps` switches to the env transport; the
/// legacy WSL launcher keeps stdin and every other shell keeps argv.
#[test]
fn git_bash_on_windows_selects_the_env_transport() {
    use pir::coding_agent::tools::{bash_shell_config, ShellCommandTransport, PI_BASH_COMMAND};

    if !cfg!(windows) {
        // `isWindowsBashPath` is only consulted on win32.
        return;
    }
    let config = bash_shell_config(r"C:\Program Files\Git\bin\bash.exe");
    assert_eq!(config.command_transport(), ShellCommandTransport::Env);
    assert_eq!(config.args()[0], "-c");
    // The runner reads the command from the env var, fails loudly when it is
    // absent, unsets it and evals the payload (upstream
    // `WINDOWS_ENV_COMMAND_RUNNER`, utils/shell.ts:39).
    let runner = config.args()[1];
    assert!(runner.starts_with(": \"${PI_BASH_COMMAND?"));
    assert!(runner.contains(&format!("unset {PI_BASH_COMMAND}")));
    assert_eq!(PI_BASH_COMMAND, "PI_BASH_COMMAND");
    assert!(!config.stdin_transport());
    assert!(config.env_transport());
}

#[test]
fn the_legacy_wsl_launcher_keeps_the_stdin_transport() {
    use pir::coding_agent::tools::{bash_shell_config, ShellCommandTransport};

    let config = bash_shell_config(r"C:\Windows\System32\bash.exe");
    assert_eq!(config.command_transport(), ShellCommandTransport::Stdin);
    assert_eq!(config.args(), &["-s"]);
    assert!(config.stdin_transport());
}

#[test]
fn other_shells_append_the_command_to_argv() {
    use pir::coding_agent::tools::{bash_shell_config, ShellCommandTransport};

    // `sh` is not a bash path on any platform, so it keeps `-c <command>`.
    let config = bash_shell_config("/usr/bin/sh");
    assert_eq!(config.command_transport(), ShellCommandTransport::Argv);
    assert_eq!(config.args(), &["-c"]);
    assert!(!config.stdin_transport());
    assert!(!config.env_transport());
}

/// Upstream `isWindowsBashPath` (`utils/shell.ts:51-55`): the name must be
/// `bash.exe`/`bash`, and a `WindowsApps` segment disqualifies it.
#[test]
fn windows_bash_path_matching_mirrors_upstream() {
    use pir::coding_agent::tools::is_windows_bash_path;

    assert!(is_windows_bash_path(r"C:\Program Files\Git\bin\bash.exe"));
    assert!(is_windows_bash_path("C:/Program Files/Git/usr/bin/bash"));
    assert!(is_windows_bash_path(r"\?\C:\msys64\usr\bin\bash.exe"));
    assert!(!is_windows_bash_path(
        r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe"
    ));
    assert!(!is_windows_bash_path(r"C:\msys64\usr\bin\sh.exe"));
    // Upstream splits on the separator and checks only the basename, so a
    // bare `bash` (or a POSIX-looking `/bin/bash`) also matches on win32.
    assert!(is_windows_bash_path("bash"));
    assert!(is_windows_bash_path("/bin/bash"));
}

// ---------------------------------------------------------------------------
// src/coding_agent/tools/util.rs — path_substitution_tests
// ---------------------------------------------------------------------------

#[test]
fn shell_substitutions_are_rejected_as_tool_paths() {
    use pir::coding_agent::tools::workspace_path_parts;

    let cwd = std::env::temp_dir();
    for path in ["$(pwd)/logq.js", "`pwd`/logq.js", "${PWD}/logq.js"] {
        match workspace_path_parts(&cwd, path) {
            Ok(_) => panic!("must reject shell path: {path}"),
            Err(error) => assert!(error.contains("literal filesystem path"), "{error}"),
        }
    }
}

// ---------------------------------------------------------------------------
// src/coding_agent/task.rs — budget_tests (check-repair turn gate)
// ---------------------------------------------------------------------------

#[test]
fn task_budget_boundary_and_uncapped_forms() {
    use pir::coding_agent::task::budget_is_spent;
    use pir::durable::harness::task_record::TaskBudget;

    // Exact exhaustion blocks the repair turn.
    assert!(budget_is_spent(
        &TaskBudget {
            max_turns: 1,
            max_tokens: 100,
        },
        1,
        100,
    ));
    // An indivisible turn that overshoots stays exhausted (no wraparound).
    assert!(budget_is_spent(
        &TaskBudget {
            max_turns: 1,
            max_tokens: 100,
        },
        2,
        101,
    ));
    // `max_turns == u64::MAX` and `max_tokens == 0` mean uncapped.
    assert!(!budget_is_spent(
        &TaskBudget {
            max_turns: u64::MAX,
            max_tokens: 0,
        },
        u64::MAX,
        u64::MAX,
    ));
}

// ---------------------------------------------------------------------------
// M6: the RPC line reader is strict about UTF-8
// ---------------------------------------------------------------------------

/// M6: `read_json_line` decoded with `String::from_utf8_lossy`, replacing every
/// invalid byte with U+FFFD. A corrupted frame either parsed into something the
/// client never sent or failed with a JSON error pointing at a valid-looking
/// character, so corruption was indistinguishable from a protocol mistake. The
/// reader now fails the line and reports the real cause.
#[tokio::test]
async fn rpc_line_reader_rejects_invalid_utf8_instead_of_coercing_it() {
    use pir::coding_agent::rpc::read_json_line_for_test;

    // Well-formed ASCII and multi-byte UTF-8 both decode unchanged.
    assert_eq!(
        read_json_line_for_test(b"{\"type\":\"prompt\"}\n").await,
        Ok(Some("{\"type\":\"prompt\"}".to_owned()))
    );
    assert_eq!(
        read_json_line_for_test("{\"text\":\"héllo 世界\"}\n".as_bytes()).await,
        Ok(Some("{\"text\":\"héllo 世界\"}".to_owned()))
    );
    // A final unterminated line is still delivered; an empty stream is EOF.
    assert_eq!(
        read_json_line_for_test(b"tail").await,
        Ok(Some("tail".to_owned()))
    );
    assert_eq!(read_json_line_for_test(b"").await, Ok(None));

    // A lone 0xFF is not valid UTF-8: the line is refused, not lossily
    // decoded into U+FFFD.
    assert_eq!(
        read_json_line_for_test(b"{\"text\":\"a\xFFb\"}\n").await,
        Err("invalid-utf8"),
        "invalid UTF-8 must fail the line, not be replaced with U+FFFD"
    );
    // A truncated multi-byte sequence is equally invalid.
    assert_eq!(
        read_json_line_for_test(b"\xE4\xB8\n").await,
        Err("invalid-utf8")
    );
}

// ---------------------------------------------------------------------------
// Tool descriptions advertise the REAL truncation budget
// ---------------------------------------------------------------------------

/// `PIR_PERF_PROFILE` and `PIR_TOOL_OUTPUT_MAX_*` change the real limit
/// (`tool_output_limits`); the model-facing `read`/`bash` descriptions must
/// interpolate the same values instead of the old hard-coded
/// "2000 lines or 50KB" (which was wrong under the efficient profile).
#[test]
fn tool_descriptions_interpolate_the_real_output_budget() {
    use pir::coding_agent::tools::{read_description_for_limits, shell_description_for_limits};

    let read = read_description_for_limits(1000, 24 * 1024);
    assert!(
        read.contains("1000 lines or 24KB"),
        "read must advertise the passed budget: {read}"
    );
    assert!(
        !read.contains("2000 lines or 50KB"),
        "read must not keep the balanced-profile constants: {read}"
    );

    let bash = shell_description_for_limits("bash", 1000, 24 * 1024);
    assert!(
        bash.contains("last 1000 lines or 24KB"),
        "bash must advertise the passed budget: {bash}"
    );
    assert!(
        !bash.contains("last 2000 lines or 50KB"),
        "bash must not keep the balanced-profile constants: {bash}"
    );

    let powershell = shell_description_for_limits("PowerShell", 2000, 50 * 1024);
    assert!(powershell.contains("Execute a PowerShell command"));
    assert!(powershell.contains("last 2000 lines or 50KB"));

    // The constructors read the ambient limits: default profile -> 2000/50KB.
    // (No assertion on ordering with other tests: `tool_output_limits` is a
    // pure env read and both constructors resolve it the same way.)
    let tool = pir::coding_agent::tools::ReadTool::new();
    use pir::agent::tool_execution::AgentTool as _;
    let description = tool.description().to_owned();
    assert!(
        description.contains("2000 lines or 50KB") || description.contains("1000 lines or 24KB"),
        "description must carry one real budget: {description}"
    );
}
