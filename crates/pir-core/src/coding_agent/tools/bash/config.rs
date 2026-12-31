#[allow(unused_imports)] // feature-slim builds may name none of the parent items
use super::*;

// ---------------------------------------------------------------------------
// Bash tool
// ---------------------------------------------------------------------------

/// Upstream bash.ts MAX_TIMEOUT_MS: the timeout cap in milliseconds.
pub(super) const MAX_TIMEOUT_MS: f64 = 2_147_483_647.0;
/// Pipe-quiet grace after the shell child exits (or the timeout/abort kill
/// fired) on the per-call spawn path (upstream `waitForChildProcess`,
/// `utils/child-process.ts:88-97`, via extensions/runtime/exec.rs): once the
/// child is gone the pipe readers must not be joined indefinitely — a
/// detached grandchild that inherited the stdout/stderr write ends (e.g.
/// `python -m http.server &`) would block a plain join forever. The window
/// re-arms on every chunk so a still-writing descendant is drained; when it
/// expires the readers are dropped (closing the read ends) and whatever was
/// captured proceeds. pir takes a larger margin than upstream's 100 ms for
/// its 50 ms process-poll granularity.
pub const EXIT_STDIO_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// Absolute wall-clock cap on the post-exit pipe drain. The quiet window above
/// re-arms on every captured chunk (upstream `waitForChildProcess` fidelity),
/// so a chatty descendant that inherited the stdout/stderr write ends would
/// otherwise keep the call alive past the command timeout forever. Ten quiet
/// windows leave ample time for the readers to deliver the command's own tail
/// even on a loaded machine while still bounding a chatty descendant.
pub const EXIT_STDIO_ABSOLUTE_CAP: std::time::Duration = std::time::Duration::from_secs(5);
/// Upstream bash.ts MAX_TIMEOUT_SECONDS = MAX_TIMEOUT_MS / 1000.
pub(super) const MAX_TIMEOUT_SECONDS: i64 = 2_147_483;
/// Output limit of `structuredContent.output` (upstream
/// STRUCTURED_OUTPUT_MAX_BYTES): programmatic callers such as codemode
/// scripts decide how much of it reaches the model.
pub const STRUCTURED_OUTPUT_MAX_BYTES: usize = 1024 * 1024;

/// The settings key that supplies the default command timeout. Named verbatim
/// in the timeout error so the model (and the user reading the transcript) can
/// find the setting that killed the command.
pub const COMMAND_TIMEOUT_SETTING: &str = "tools.commandTimeoutMs";

/// Reject obvious whole-filesystem searches before spawning a shell. This is
/// deliberately a narrow, conservative guard for the `efficient` profile:
/// scoped commands (`find .`, `rg src`, `grep -R test`) remain unrestricted.
///
/// `#[doc(hidden)] pub`: asserted directly by
/// `tests/suites/coding_agent_units.rs`.
#[doc(hidden)]
pub fn broad_search_violation(command: &str) -> Option<String> {
    fn trim(word: &str) -> &str {
        word.trim_matches(|ch: char| {
            matches!(
                ch,
                '\'' | '"' | '`' | ';' | '&' | '|' | '(' | ')' | '{' | '}'
            )
        })
    }
    let root = |word: &str| {
        matches!(
            word,
            "/" | "/*"
                | "/**"
                | "/tmp"
                | "/home"
                | "/users"
                | "/root"
                | "~"
                | "$home"
                | "${home}"
                | "c:"
                | "c:/"
        ) || word.starts_with("c:/")
            || word.starts_with("c:\\")
    };
    for segment in command.split(['\n', ';', '&', '|']) {
        let words: Vec<&str> = segment
            .split_whitespace()
            .map(trim)
            .filter(|word| !word.is_empty())
            .collect();
        let Some(program) = words.first().copied() else {
            continue;
        };
        if program == "find" {
            if let Some(target) = words
                .iter()
                .skip(1)
                .find(|word| !word.starts_with('-') && root(word))
            {
                return Some(format!(
                    "Refusing a whole-filesystem search (`find {target}`). Run from the project directory and scope the search to `.` or a subdirectory."
                ));
            }
        }
        let recursive = program == "rg"
            || (program == "grep"
                && words
                    .iter()
                    .any(|word| matches!(*word, "-r" | "-R" | "--recursive")));
        if recursive {
            if let Some(target) = words
                .iter()
                .skip(1)
                .find(|word| !word.starts_with('-') && root(word))
            {
                return Some(format!(
                    "Refusing a recursive search outside the project (`{program} {target}`). Scope it to `.` or a project subdirectory."
                ));
            }
        }
        // Only the whole filesystem, a bare home-wide root, or a drive root
        // are refused. `/tmp` (and scratch dirs under it — tests, sandboxes
        // and one-off work live there) is NOT one of them: `cd /tmp` alone
        // opens no search, so rejecting it was a false positive. The real
        // protection stays where the scan is expressed: `find /tmp`,
        // `rg pattern /` and `grep -R foo /home` are still refused above.
        if program == "cd" {
            if let Some(target) = words.get(1).copied() {
                if matches!(
                    target,
                    "/" | "/*"
                        | "/**"
                        | "~"
                        | "~/"
                        | "$home"
                        | "${home}"
                        | "$HOME"
                        | "${HOME}"
                        | "c:"
                        | "c:/"
                        | "c:\\"
                        | "/home"
                        | "/home/"
                        | "/root"
                        | "/root/"
                        | "/users"
                        | "/users/"
                ) {
                    return Some(
                        "Refusing to switch to the filesystem or home root and search for project files. Stay in the current working directory (or a scratch subdirectory) and use relative paths."
                            .to_owned(),
                    );
                }
            }
        }
    }
    None
}

/// Resolve the effective shell-command timeout. An explicit per-call
/// `timeout` always wins (upstream semantics, `None` included); otherwise
/// `tools.commandTimeoutMs` applies — 120 s by default, a deliberate
/// deviation from upstream, disabled by an explicit `0`. The returned bool is
/// true when the cap came from the setting, so the timeout status line can
/// name it instead of pretending the caller passed a timeout.
/// `(None, false)` means the caller disabled the cap.
pub fn resolve_command_timeout(
    call_timeout_secs: Option<f64>,
    setting_timeout: Option<std::time::Duration>,
) -> (Option<f64>, bool) {
    if let Some(secs) = call_timeout_secs {
        return (Some(secs), false);
    }
    match setting_timeout {
        Some(duration) => (
            Some((duration.as_secs_f64()).min(MAX_TIMEOUT_SECONDS as f64)),
            true,
        ),
        None => (None, false),
    }
}

/// The model-facing timeout status line. A settings-imposed cap names the
/// setting that fired (and how to turn it off), so the error is honest about
/// where the deadline came from; an explicit per-call `timeout` keeps
/// upstream's exact wording.
///
/// `shell_exit` is `Some((exit code, seconds))` for the case upstream reports
/// on top of that line (bash.ts:424-429): the shell itself exited before the
/// deadline, and only its background processes — which inherited the
/// stdout/stderr write ends — kept the call alive until the timeout. Both
/// facts matter, so neither is dropped (upstream `ShellTimeoutError.shellExit`).
pub fn format_command_timed_out(
    timeout_secs: Option<f64>,
    timeout_from_setting: bool,
    shell_exit: Option<(i64, f64)>,
) -> String {
    let seconds = timeout_secs.unwrap_or(0.0);
    let status = if timeout_from_setting {
        format!(
            "Command timed out after {seconds} seconds (default command timeout from {COMMAND_TIMEOUT_SETTING}; pass a larger per-call `timeout`, raise that setting, or set it to 0 to disable the default)"
        )
    } else {
        format!("Command timed out after {seconds} seconds")
    };
    match shell_exit {
        None => status,
        Some((code, after)) => format!(
            "{status}. The shell exited with code {code} after {after} seconds, but background processes it started kept writing output until the timeout."
        ),
    }
}

/// Upstream `resolveTimeoutMs` in seconds form: `None` for absent, an error
/// string for invalid values, `Some(seconds)` otherwise.
pub fn validate_timeout_secs(timeout: Option<f64>) -> Result<Option<f64>, String> {
    match timeout {
        None => Ok(None),
        Some(secs) if !secs.is_finite() || secs <= 0.0 => {
            Err("Invalid timeout: must be a finite number of seconds".to_owned())
        }
        Some(secs) if secs * 1000.0 > MAX_TIMEOUT_MS => Err(format!(
            "Invalid timeout: maximum is {MAX_TIMEOUT_SECONDS} seconds"
        )),
        Some(secs) => Ok(Some(secs)),
    }
}

#[cfg(feature = "tool-bash")]
pub struct BashTool {
    pub(super) operations: Option<std::sync::Arc<dyn BashOperations>>,
    /// The model-facing description, resolved once at construction so the
    /// truncation budget it advertises matches `tool_output_limits()` (the
    /// same values the shell capture enforces).
    pub(super) description: String,
}

/// The upstream shell description template with the real truncation budget
/// interpolated (upstream `bash.ts:295` uses the same
/// `DEFAULT_MAX_LINES`/`DEFAULT_MAX_BYTES` constants; pir resolves the
/// profile/env-aware limits instead).
pub fn shell_description_for_limits(shell_name: &str, lines: usize, bytes: usize) -> String {
    format!(
        "Execute a {shell_name} command in the current working directory. Returns stdout and stderr. Output is truncated to last {lines} lines or {}KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.",
        bytes / 1024
    )
}

#[cfg(feature = "tool-bash")]
impl BashTool {
    /// The built-in tool: local shell (or the `env_client` remote arm when
    /// configured).
    pub fn new() -> Self {
        let (lines, bytes) = tool_output_limits();
        Self {
            operations: None,
            description: shell_description_for_limits("bash", lines, bytes),
        }
    }

    /// The tool with an explicit execution backend (upstream
    /// `createBashTool(cwd, { operations })`). An injected backend wins over
    /// the process-wide `env_client` selection.
    pub fn with_operations(operations: std::sync::Arc<dyn BashOperations>) -> Self {
        let (lines, bytes) = tool_output_limits();
        Self {
            operations: Some(operations),
            description: shell_description_for_limits("bash", lines, bytes),
        }
    }
}

#[cfg(feature = "tool-bash")]
impl Default for BashTool {
    fn default() -> Self {
        Self::new()
    }
}

/// Environment variable carrying the command on the [`ShellCommandTransport::Env`]
/// transport (upstream `SHELL_COMMAND_ENV_VAR`, `utils/shell.ts:13-14`).
pub const PI_BASH_COMMAND: &str = "PI_BASH_COMMAND";

/// The `-c` payload of a Windows Git Bash spawn: read the command from
/// [`PI_BASH_COMMAND`], fail loudly when it is absent, drop it from the
/// environment (children must not inherit it), then `eval` it
/// (upstream `WINDOWS_ENV_COMMAND_RUNNER`, `utils/shell.ts:39`).
pub(super) const WINDOWS_ENV_COMMAND_RUNNER: &str =
    ": \"${PI_BASH_COMMAND?pi: the command was not passed in PI_BASH_COMMAND}\"; \
     eval -- \"unset PI_BASH_COMMAND; $PI_BASH_COMMAND\"";

/// How the command reaches a shell (upstream `ShellConfig.commandTransport`,
/// `utils/shell.ts:6-11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellCommandTransport {
    /// Appended as the next argument after `args` (`bash -c <command>`) — every
    /// shell except the Windows ones below.
    Argv,
    /// Written to the child's stdin (`bash -s`) — the legacy WSL launcher.
    Stdin,
    /// Passed in [`PI_BASH_COMMAND`] with a `-c` runner that evals it. Used for
    /// Git Bash on Windows, where a long command appended to argv can exceed
    /// the Win32 command-line limit.
    Env,
}

/// The effective shell configuration (upstream `ShellConfig`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellConfig {
    pub(super) program: String,
    pub(super) args: Vec<&'static str>,
    pub(super) command_transport: ShellCommandTransport,
}

impl ShellConfig {
    /// The embedded shell (`pir __brush`) in bash's `-c <script>` shape: the
    /// command is appended as the next argument after `args`, exactly like the
    /// external bash. `None` when the executable path cannot be resolved.
    #[cfg(feature = "brush")]
    pub(super) fn embedded() -> Option<Self> {
        crate::shell_embed::embedded_shell_program().map(|program| Self {
            program,
            args: vec!["__brush", "-c"],
            command_transport: ShellCommandTransport::Argv,
        })
    }

    /// The shell executable to spawn.
    pub fn program(&self) -> &str {
        &self.program
    }

    /// The fixed arguments passed before the command (`-c`), or alone when the
    /// command travels on stdin (`-s`).
    pub fn args(&self) -> &[&'static str] {
        &self.args
    }

    /// How the command reaches the shell.
    pub fn command_transport(&self) -> ShellCommandTransport {
        self.command_transport
    }

    /// Whether the command must be written to the child's stdin rather than
    /// appended to `args` (upstream `commandTransport === "stdin"`).
    pub fn stdin_transport(&self) -> bool {
        matches!(self.command_transport, ShellCommandTransport::Stdin)
    }

    /// Whether the command travels in [`PI_BASH_COMMAND`]
    /// (upstream `commandTransport === "env"`).
    pub fn env_transport(&self) -> bool {
        matches!(self.command_transport, ShellCommandTransport::Env)
    }

    /// A shell config for a KNOWN program and fixed args (the `cmd /C` /
    /// `sh -c` fallback in [`crate::ai::providers::config_value`], which must
    /// mirror `execSync`'s default shell without re-running discovery).
    pub fn explicit(
        program: &str,
        args: Vec<&'static str>,
        command_transport: ShellCommandTransport,
    ) -> Self {
        Self {
            program: program.to_string(),
            args,
            command_transport,
        }
    }

    /// Spawn this shell to run `command`, returning the child with stdout
    /// piped and stdin/stderr as upstream's
    /// `stdio: [commandFromStdin ? "pipe" : "ignore", "pipe", "ignore"]`
    /// (`resolve-config-value.ts:161,190`).
    ///
    /// Used by the config-value executor, which needs the same shell choice
    /// the bash tool makes but with a bounded blocking wait instead of the
    /// async tree-kill path. A stdin-transport shell (legacy WSL bash) gets
    /// the command on stdin, so the caller must write it there and close it.
    pub fn spawn(&self, command: &str) -> std::io::Result<std::process::Child> {
        self.spawn_inner(command, None)
    }

    /// [`Self::spawn`] with the child's `PIR_AGENT_DIR` pinned to `agent_dir`.
    ///
    /// A `!command` config value (`"!cat \"$PIR_AGENT_DIR/key.txt\""`, the
    /// documented idiom) reads that variable, so a host resolving the value
    /// against an EXPLICIT agent dir must hand it to the child too — otherwise
    /// the command expands the process env's directory while its result is
    /// cached under, and invalidated by, the caller's. `None` keeps the
    /// inherited environment (the pre-existing behavior).
    pub fn spawn_with_agent_dir(
        &self,
        command: &str,
        agent_dir: Option<&std::path::Path>,
    ) -> std::io::Result<std::process::Child> {
        self.spawn_inner(command, agent_dir)
    }

    pub(super) fn spawn_inner(
        &self,
        command: &str,
        agent_dir: Option<&std::path::Path>,
    ) -> std::io::Result<std::process::Child> {
        let mut spawn = std::process::Command::new(&self.program);
        spawn.args(&self.args);
        if let Some(agent_dir) = agent_dir {
            spawn.env("PIR_AGENT_DIR", agent_dir);
        }
        match self.command_transport {
            ShellCommandTransport::Stdin => {
                spawn.stdin(std::process::Stdio::piped());
            }
            ShellCommandTransport::Env => {
                spawn.env(PI_BASH_COMMAND, command);
                spawn.stdin(std::process::Stdio::null());
            }
            ShellCommandTransport::Argv => {
                spawn.arg(command);
                spawn.stdin(std::process::Stdio::null());
            }
        }
        spawn.stdout(std::process::Stdio::piped());
        spawn.stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW: a config-value command must not flash a
            // console window (upstream `windowsHide: true`, :163).
            use std::os::windows::process::CommandExt;
            spawn.creation_flags(0x0800_0000);
        }
        spawn.spawn()
    }
}

/// Upstream `isLegacyWslBashPath`: `^[a-z]:\windows\(system32|sysnative)\bash.exe$`
/// (case-insensitive, forward slashes and `\\?\` verbatim prefixes normalized
/// away — a `\\?\C:\Windows\System32\bash.exe` setting must still resolve to
/// the stdin transport).
pub(super) fn is_legacy_wsl_bash_path(path: &str) -> bool {
    let normalized = path.replace('/', "\\").to_lowercase();
    let normalized = normalized.strip_prefix(r"\\?\").unwrap_or(&normalized);
    let Some(rest) = normalized.strip_prefix(|c: char| c.is_ascii_alphabetic()) else {
        return false;
    };
    // The drive letter is followed by `:\windows\...`.
    let Some(rest) = rest.strip_prefix(":\\windows\\") else {
        return false;
    };
    rest == "system32\\bash.exe" || rest == "sysnative\\bash.exe"
}

/// Upstream `isWindowsBashPath` (`utils/shell.ts:51-55`): a Windows `bash.exe`
/// / `bash` that is not the Microsoft Store `WindowsApps` alias.
///
/// The launcher is deliberately included: it forwards to the real MSYS bash,
/// and [`shell_spawn_target`] re-points the spawn at that child anyway.
///
/// `#[doc(hidden)] pub`: asserted directly by
/// `tests/suites/coding_agent_units.rs` (the repo keeps tests out of `src/`).
#[doc(hidden)]
pub fn is_windows_bash_path(path: &str) -> bool {
    let normalized = path.replace('/', "\\").to_lowercase();
    let normalized = normalized.strip_prefix(r"\\?\").unwrap_or(&normalized);
    let mut segments: Vec<&str> = normalized.split('\\').collect();
    let Some(name) = segments.pop() else {
        return false;
    };
    if name != "bash.exe" && name != "bash" {
        return false;
    }
    !segments.contains(&"windowsapps")
}

/// Upstream `getBashShellConfig` (`utils/shell.ts:41-47`): legacy WSL bash
/// takes `-s` with the command on stdin; Git Bash on Windows takes a `-c`
/// runner and the command in [`PI_BASH_COMMAND`]; every other shell takes `-c`
/// with the command appended.
///
/// `#[doc(hidden)] pub`: asserted directly by
/// `tests/suites/coding_agent_units.rs` (the repo keeps tests out of `src/`).
#[doc(hidden)]
pub fn bash_shell_config(shell: &str) -> ShellConfig {
    if is_legacy_wsl_bash_path(shell) {
        ShellConfig {
            program: shell.to_string(),
            args: vec!["-s"],
            command_transport: ShellCommandTransport::Stdin,
        }
    } else if cfg!(windows) && is_windows_bash_path(shell) {
        ShellConfig {
            program: shell.to_string(),
            args: vec!["-c", WINDOWS_ENV_COMMAND_RUNNER],
            command_transport: ShellCommandTransport::Env,
        }
    } else {
        ShellConfig {
            program: shell.to_string(),
            args: vec!["-c"],
            command_transport: ShellCommandTransport::Argv,
        }
    }
}

/// Whether a shell path exists (upstream `shellPathExists`). On Windows this
/// uses `GetFileAttributesW`, the `access(F_OK)` equivalent: Node's
/// `existsSync` extra stat rejects runnable Windows Store aliases with EACCES
/// (nodejs/node#36790), while the attribute query accepts them (#11131 /
/// `28bea006b`). Unix keeps the plain file check.
#[allow(unsafe_code)] // SAFETY: `wide` is a NUL-terminated UTF-16 buffer that lives across the call; `GetFileAttributesW` only reads it.
pub fn shell_path_exists(path: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let attributes =
            unsafe { windows_sys::Win32::Storage::FileSystem::GetFileAttributesW(wide.as_ptr()) };
        attributes != u32::MAX
    }
    #[cfg(not(windows))]
    {
        path.is_file()
    }
}

/// Locate an executable on `PATH` (upstream `findExecutableOnPath`: `where` on
/// Windows, `which` elsewhere; the first existing match wins).
pub(super) fn find_executable_on_path(executable: &str) -> Option<String> {
    let probe = if cfg!(windows) {
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
        std::path::Path::new(&system_root)
            .join("System32")
            .join("where.exe")
    } else {
        std::path::PathBuf::from("which")
    };
    let output = std::process::Command::new(probe)
        .arg(executable)
        // Rust's default stdin is inherit (Node's spawn default is a pipe):
        // pin it null so the probe never reads the host's stdin.
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && shell_path_exists(std::path::Path::new(line)))
        .map(|line| line.to_string())
}

/// Resolve the shell to use (upstream `getShellConfig`):
/// 1. the settings `shellPath` when it exists (else an error);
/// 2. Windows: Git Bash under `%ProgramFiles%` / `%ProgramFiles(x86)%` /
///    `%LOCALAPPDATA%\Programs` (per-user install), then `bash.exe` on `PATH`;
///    Unix: `/bin/bash`, then `bash` on `PATH`;
/// 3. with the `brush` feature, the embedded shell (`pir __brush -c`) as the
///    fallback when no external bash exists — so no install is required;
/// 4. Unix: `sh` as the last resort.
///
/// An installed Git Bash wins over the embedded shell: it carries the full
/// coreutils/PATH surface (`head`, `tail`, `date`, …) that scripts and the
/// model expect, matching upstream pi. The embedded shell remains the
/// zero-install fallback.
pub fn resolve_shell_config(shell_path: Option<&std::path::Path>) -> Result<ShellConfig, String> {
    if let Some(path) = shell_path {
        if !shell_path_exists(path) {
            return Err(format!("Custom shell path not found: {}", path.display()));
        }
        return Ok(bash_shell_config(&path.to_string_lossy()));
    }

    if cfg!(windows) {
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        for variable in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(program_files) = std::env::var_os(variable) {
                candidates.push(
                    std::path::PathBuf::from(program_files)
                        .join("Git")
                        .join("bin")
                        .join("bash.exe"),
                );
            }
        }
        // Per-user Git for Windows installs (the installer's default when it
        // cannot write Program Files) land here; they are not on PATH unless
        // the user opted in, so seed the same probe before failing closed.
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(
                std::path::PathBuf::from(local_app_data)
                    .join("Programs")
                    .join("Git")
                    .join("bin")
                    .join("bash.exe"),
            );
        }
        for candidate in &candidates {
            if shell_path_exists(candidate) {
                return Ok(bash_shell_config(&candidate.to_string_lossy()));
            }
        }
        if let Some(bash) = find_executable_on_path("bash.exe") {
            return Ok(bash_shell_config(&bash));
        }
        #[cfg(feature = "brush")]
        if let Some(embedded) = ShellConfig::embedded() {
            return Ok(embedded);
        }
        let searched = candidates
            .iter()
            .map(|path| format!("  {}", path.display()))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(format!(
            "No bash shell found. Options:\n  1. Install Git for Windows: \
             https://git-scm.com/download/win\n  2. Add your bash to PATH (Cygwin, MSYS2, etc.)\n  \
             3. Set shellPath in settings.json\n\nSearched Git Bash in:\n{searched}"
        ));
    }

    if std::path::Path::new("/bin/bash").exists() {
        return Ok(bash_shell_config("/bin/bash"));
    }
    if let Some(bash) = find_executable_on_path("bash") {
        return Ok(bash_shell_config(&bash));
    }
    #[cfg(feature = "brush")]
    if let Some(embedded) = ShellConfig::embedded() {
        return Ok(embedded);
    }
    Ok(ShellConfig {
        program: "sh".to_string(),
        args: vec!["-c"],
        command_transport: ShellCommandTransport::Argv,
    })
}

/// Apply the settings `shellCommandPrefix` (upstream bash tool
/// `resolvedCommand = commandPrefix ? \`${commandPrefix}\n${command}\` : command`).
pub fn apply_command_prefix(prefix: Option<&str>, command: &str) -> String {
    match prefix {
        Some(prefix) if !prefix.trim().is_empty() => format!("{prefix}\n{command}"),
        _ => command.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::broad_search_violation;

    /// Both directions of the broad-search guard: a SCRATCH directory cwd is
    /// not a whole-filesystem search, while the roots and the scan forms are
    /// still refused.
    #[test]
    fn scratch_cd_is_allowed_but_wide_scans_are_refused() {
        for allowed in [
            "cd /tmp",
            "cd /tmp && node --test",
            "cd /tmp/pir-project && rg foo .",
            "cd /var/tmp/scratch",
            "cd ~/project && rg foo",
        ] {
            assert!(
                broad_search_violation(allowed).is_none(),
                "false positive for {allowed:?}"
            );
        }
        for refused in [
            "find / -name '*.log'",
            "rg pattern /",
            "grep -R foo /tmp",
            "find /tmp -name '*.log'",
            "cd /",
            "cd ~",
            "cd $HOME",
            "cd /home && find . -name x",
            "cd /root",
            "cd /* && ls",
        ] {
            assert!(
                broad_search_violation(refused).is_some(),
                "the guard must still refuse {refused:?}"
            );
        }
    }
}
