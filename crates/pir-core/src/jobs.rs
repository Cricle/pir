//! Persistent background jobs (P0-2).
//!
//! `BackgroundRegistry` is process-local: a `background: true` tool call is a
//! Tokio task owned by the session, so a TUI/agent exit aborts it. This module
//! is the cross-process alternative:
//!
//! ```text
//! <agent-dir>/jobs/<job-id>/
//!   meta.json     command, cwd, status, pid, exit code, timestamps
//!   output.log    combined stdout/stderr (supervisor writes it)
//! ```
//!
//! [`JobStore::spawn`] starts a detached supervisor (`pir __jobs-supervise`)
//! with stdin null and stdout/stderr captured. The supervisor survives the
//! parent process (Windows `DETACHED_PROCESS`, Unix a new session unless the
//! caller's OS would deliver SIGHUP — see the residual notes in the P0-2
//! report) and writes `meta.json` when the child exits. The log is capped at
//! [`MAX_LOG_BYTES`]; readers also cap at [`MAX_LOG_LINES`].
//!
//! No external dependencies: the store is plain files, and the CLI/`jobs`
//! surface is [`crate::coding_agent::cli::JobsCommand`].

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

// The start-token probe and the liveness probe are shared with the session
// lock, so they live in `crate::process_probe` and are re-exported here where
// the supervisor uses them. `process_is_alive` knows about Linux zombies and
// about pids outside the OS range, both of which a bare `kill(pid, 0)` gets
// wrong.
pub(crate) use crate::process_probe::{process_is_alive, process_start_token};

/// Hard cap on one job's `output.log`.
pub const MAX_LOG_BYTES: u64 = 256 * 1024 * 1024;
/// Default lines returned by [`JobStore::read_log`].
pub const MAX_LOG_LINES: usize = 4096;
/// Terminal jobs older than this are removed by `jobs clean` by default.
pub const DEFAULT_CLEAN_AGE_DAYS: u64 = 7;

/// Age threshold for `jobs clean --older-than-days DAYS`.
///
/// `0` means "every terminal job is old enough": the CLI's default is
/// already 7 days (clap `default_value_t`), so coercing an explicit `0` back
/// to 7 silently ignored what the user asked for. The multiply must be
/// checked: `2^63 * 86_400` wraps to ZERO in release builds and would delete
/// every terminal job regardless of age.
pub fn clean_age(days: u64) -> Result<Duration, String> {
    let seconds = days
        .checked_mul(86_400)
        .ok_or_else(|| format!("--older-than-days {days} is too large"))?;
    Ok(Duration::from_secs(seconds))
}

/// How long `kill` waits for the job tree to exit after SIGTERM before
/// escalating to SIGKILL.
#[cfg(unix)]
const KILL_TERM_GRACE: Duration = Duration::from_secs(2);
/// How long `kill` waits after SIGKILL before reporting failure.
const KILL_FINAL_GRACE: Duration = Duration::from_secs(5);

/// Post-exit log drain: keep reading while output arrives, and stop after this
/// quiet window. The shell's own exit is the job's outcome — a background
/// descendant that inherited the pipe must not hold the record `running` for
/// its whole lifetime. Same discipline as the bash tool's `EXIT_STDIO_GRACE`.
const LOG_DRAIN_GRACE: Duration = Duration::from_millis(500);
/// Absolute bound on the post-exit drain, however chatty the descendant is
/// (the bash tool's `EXIT_STDIO_ABSOLUTE_CAP`).
const LOG_DRAIN_ABSOLUTE_CAP: Duration = Duration::from_secs(5);

static JOB_SEQ: AtomicU64 = AtomicU64::new(0);
static META_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    pir_ai_types::util::now_ms()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Validate a caller-supplied job id before it is joined to the store root.
/// Only one plain path component of `[A-Za-z0-9._-]` is accepted, which also
/// rejects separators, absolute paths, drive/UNC prefixes, `.` and `..`.
fn validate_job_id(id: &str) -> Result<(), String> {
    let invalid = || format!("invalid job id: {id:?}");
    if id.is_empty() || id == "." || id == ".." {
        return Err(invalid());
    }
    if !id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(invalid());
    }
    let mut components = Path::new(id).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(component)), None)
            if component == std::ffi::OsStr::new(id) =>
        {
            Ok(())
        }
        _ => Err(invalid()),
    }
}

/// Spawn the detached supervisor on Windows.
///
/// `std::process::Command` always calls `CreateProcessW` with
/// `bInheritHandles = TRUE`, which leaks every inheritable handle in the
/// caller — including the stdout/stderr *pipes* a shell or Python created for
/// `pir jobs start`. A detached supervisor holding a duplicate of that pipe
/// keeps the caller's `$(...)`/`capture_output` waiting until the job exits
/// (the V2 P1-3 hang). This helper calls `CreateProcessW` with
/// `bInheritHandles = FALSE`: the supervisor inherits no caller handles at
/// all, while its own std handles are simply absent (it only writes the job
/// log and `meta.json`).
#[cfg(windows)]
fn spawn_supervisor_detached(
    program: &Path,
    args: &[std::ffi::OsString],
    cwd: &Path,
) -> std::io::Result<u32> {
    #![allow(unsafe_code)]
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    // Quote one argument with the MS C runtime / CommandLineToArgvW rules
    // (the same quoting std::process::Command applies).
    fn push_quoted_arg(out: &mut Vec<u16>, arg: &OsStr) {
        let units: Vec<u16> = arg.encode_wide().collect();
        let needs_quotes = units.is_empty()
            || units
                .iter()
                .any(|unit| matches!(*unit, 0x20 | 0x09 | 0x0a | 0x0b | 0x22));
        if !needs_quotes {
            out.extend_from_slice(&units);
            return;
        }
        let quote = u16::from(b'"');
        let backslash = u16::from(b'\\');
        out.push(quote);
        let mut pending_backslashes = 0usize;
        for unit in units {
            if unit == backslash {
                pending_backslashes += 1;
            } else if unit == quote {
                out.extend(std::iter::repeat_n(backslash, pending_backslashes * 2 + 1));
                out.push(quote);
                pending_backslashes = 0;
            } else {
                out.extend(std::iter::repeat_n(backslash, pending_backslashes));
                out.push(unit);
                pending_backslashes = 0;
            }
        }
        out.extend(std::iter::repeat_n(backslash, pending_backslashes * 2));
        out.push(quote);
    }

    let mut command_line = Vec::new();
    push_quoted_arg(&mut command_line, program.as_os_str());
    for arg in args {
        command_line.push(u16::from(b' '));
        push_quoted_arg(&mut command_line, arg);
    }
    command_line.push(0);

    let application = wide(program.as_os_str());
    let current_directory = wide(cwd.as_os_str());
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut process_information: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    // SAFETY: both wide buffers are NUL-terminated and live for the call;
    // `startup`/`process_information` are valid out-parameters; NULL
    // security attributes/environment mean defaults, and
    // `bInheritHandles = FALSE` is the point of this helper.
    let created = unsafe {
        CreateProcessW(
            application.as_ptr(),
            command_line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            FALSE,
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
            std::ptr::null(),
            current_directory.as_ptr(),
            &startup,
            &mut process_information,
        )
    };
    if created == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the handles were filled in by a successful CreateProcessW and
    // are owned by this function; the pid stays valid for the caller's
    // `record_supervisor_start` probe.
    unsafe {
        CloseHandle(process_information.hThread);
        CloseHandle(process_information.hProcess);
    }
    Ok(process_information.dwProcessId)
}

/// Lifecycle state of one job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Starting,
    Running,
    Exited,
    Failed,
    Killed,
    Lost,
}

impl JobStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            JobStatus::Exited | JobStatus::Failed | JobStatus::Killed | JobStatus::Lost
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Starting => "starting",
            JobStatus::Running => "running",
            JobStatus::Exited => "exited",
            JobStatus::Failed => "failed",
            JobStatus::Killed => "killed",
            JobStatus::Lost => "lost",
        }
    }
}

/// What to run. The supervisor executes `program` with `args` + `command`
/// exactly as the shell tool would (`bash -c <command>` etc.).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSpec {
    pub command: String,
    pub cwd: PathBuf,
    pub program: String,
    pub args: Vec<String>,
    /// Additional environment variables for the child (the supervisor also
    /// inherits the parent environment).
    pub env: Vec<(String, String)>,
}

impl JobSpec {
    /// The command as a human should read it.
    ///
    /// A shell on the `env` transport (Git Bash on Windows) carries the command
    /// in [`crate::coding_agent::tools::PI_BASH_COMMAND`] and leaves
    /// [`JobSpec::command`] empty on purpose, so the Win32 command line stays
    /// short. Displaying `command` alone then prints nothing at all, which
    /// hides what the job runs; the env value is the same command.
    pub fn display_command(&self) -> &str {
        if !self.command.trim().is_empty() {
            return &self.command;
        }
        self.env
            .iter()
            .find(|(key, value)| {
                key == crate::coding_agent::tools::PI_BASH_COMMAND && !value.trim().is_empty()
            })
            .map(|(_, value)| value.as_str())
            .unwrap_or(&self.command)
    }
}

/// Build the `-c` command string for a caller-supplied argv vector without
/// losing argument boundaries (`pir jobs start -- prog "two words"`).
///
/// The job shell is always the resolved `bash`/`sh` family (see
/// [`crate::coding_agent::tools::resolve_shell_config`]), so arguments are
/// POSIX single-quoted as needed. A single argument keeps the historical
/// shell-snippet behavior (`jobs start -- 'echo one; echo two'`), which has
/// no separate argv boundary to preserve; two or more arguments are quoted
/// one by one.
pub fn shell_command_from_argv(argv: &[String]) -> String {
    match argv {
        [] => String::new(),
        [single] => single.clone(),
        args => args
            .iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

fn shell_quote(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_owned();
    }
    let safe = arg.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'_' | b'-' | b'.' | b'/' | b':' | b',' | b'+' | b'=' | b'@' | b'%'
            )
    });
    if safe {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            // Close the quote, emit an escaped quote, reopen it.
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

/// Persisted record. `meta.json` is rewritten atomically on every transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobMeta {
    pub version: u32,
    pub id: String,
    pub spec: JobSpec,
    pub status: JobStatus,
    /// Supervisor process id (the process that waits and records the exit).
    pub supervisor_pid: Option<u32>,
    /// Platform process start token for `supervisor_pid` (see the private
    /// `process_start_token` helper). Guards against a recycled pid being
    /// mistaken for the original supervisor. `None` on legacy records, which
    /// fall back to a pid-existence probe.
    #[serde(default)]
    pub supervisor_start_token: Option<u64>,
    /// Child process id (the actual command shell).
    pub pid: Option<u32>,
    /// Platform process start token for `pid`; same semantics as
    /// `supervisor_start_token`.
    #[serde(default)]
    pub child_start_token: Option<u64>,
    pub created_at_ms: u64,
    pub started_at_ms: Option<u64>,
    pub ended_at_ms: Option<u64>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub log_bytes: u64,
    pub log_truncated: bool,
    pub reaped_at_ms: Option<u64>,
}

impl JobMeta {
    pub fn status_line(&self) -> String {
        match self.exit_code {
            Some(code) => format!("{} (exit {code})", self.status.as_str()),
            None => self.status.as_str().to_owned(),
        }
    }
}

/// Result of reading a job log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobLog {
    pub text: String,
    pub bytes: u64,
    /// More bytes exist before the returned tail.
    pub truncated: bool,
}

/// Result of `reap`: the terminal record plus its output tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobReap {
    pub meta: JobMeta,
    pub log: JobLog,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanReport {
    pub removed: Vec<String>,
    pub errors: Vec<String>,
}

/// Rooted persistent job store. `new(agent_dir)` uses
/// `<agent-dir>/jobs`; tests can point [`Self::with_root`] at a temp dir and
/// inject a supervisor executable with [`Self::with_supervisor`].
#[derive(Debug, Clone)]
pub struct JobStore {
    root: PathBuf,
    supervisor_program: Option<PathBuf>,
}

impl JobStore {
    pub fn new(agent_dir: &Path) -> Self {
        Self {
            root: agent_dir.join("jobs"),
            supervisor_program: None,
        }
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            supervisor_program: None,
        }
    }

    /// Override the supervisor executable (the `pir` binary in production).
    pub fn with_supervisor(mut self, program: impl Into<PathBuf>) -> Self {
        self.supervisor_program = Some(program.into());
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn job_dir(&self, id: &str) -> Result<PathBuf, String> {
        validate_job_id(id)?;
        let candidate = self.root.join(id);
        // Lexical validation already guarantees one normal component; when the
        // candidate exists, also resolve it so a symlink planted inside the
        // store cannot redirect a caller outside the root.
        if let (Ok(root), Ok(resolved)) = (self.root.canonicalize(), candidate.canonicalize()) {
            if !resolved.starts_with(&root) {
                return Err(format!("job id escapes the store root: {id:?}"));
            }
        }
        Ok(candidate)
    }

    /// Start a detached job. Returns after the supervisor process was
    /// successfully spawned; status transitions are written by it.
    pub fn spawn(&self, spec: &JobSpec) -> Result<JobMeta, String> {
        // A shell on the `env` transport carries its command in
        // `PI_BASH_COMMAND` (see `ShellCommandTransport::Env`), so an empty
        // `command` is valid there as long as the spec hands it over in `env`.
        let command_in_env = spec.env.iter().any(|(key, value)| {
            key == crate::coding_agent::tools::PI_BASH_COMMAND && !value.trim().is_empty()
        });
        if spec.command.trim().is_empty() && !command_in_env {
            return Err("job command must not be empty".to_owned());
        }
        self.spawn_inner(spec)
    }

    /// Start a detached job from an argv vector (no shell, no command string).
    /// The supervisor runs `program` with `args` directly.
    pub fn spawn_argv(
        &self,
        program: &Path,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<JobMeta, String> {
        if program.as_os_str().is_empty() {
            return Err("job program must not be empty".to_owned());
        }
        let spec = JobSpec {
            command: String::new(),
            cwd: cwd.to_path_buf(),
            program: program.to_string_lossy().into_owned(),
            args: args.to_vec(),
            env: env.to_vec(),
        };
        self.spawn_inner(&spec)
    }

    fn spawn_inner(&self, spec: &JobSpec) -> Result<JobMeta, String> {
        let id = format!(
            "job-{}-{}-{}",
            now_secs(),
            std::process::id(),
            JOB_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let dir = self.job_dir(&id)?;
        std::fs::create_dir_all(&dir).map_err(|error| format!("create job dir: {error}"))?;
        let meta = JobMeta {
            version: 1,
            id: id.clone(),
            spec: spec.clone(),
            status: JobStatus::Starting,
            supervisor_pid: None,
            supervisor_start_token: None,
            pid: None,
            child_start_token: None,
            created_at_ms: now_ms(),
            started_at_ms: None,
            ended_at_ms: None,
            exit_code: None,
            error: None,
            log_bytes: 0,
            log_truncated: false,
            reaped_at_ms: None,
        };
        write_meta(&dir, &meta)?;

        let supervisor = self
            .supervisor_program
            .clone()
            .or_else(|| std::env::current_exe().ok())
            .ok_or_else(|| "cannot resolve the pir executable for the job supervisor".to_owned())?;
        let mut supervisor_args: Vec<std::ffi::OsString> = vec![
            "__jobs-supervise".into(),
            "--job-dir".into(),
            dir.as_os_str().to_owned(),
            "--program".into(),
            spec.program.as_str().into(),
        ];
        for arg in &spec.args {
            supervisor_args.push("--arg".into());
            supervisor_args.push(arg.into());
        }
        supervisor_args.push("--command".into());
        supervisor_args.push(spec.command.as_str().into());

        let spawn_result: Result<u32, String> = {
            #[cfg(windows)]
            {
                spawn_supervisor_detached(&supervisor, &supervisor_args, &spec.cwd)
                    .map_err(|error| format!("spawn job supervisor: {error}"))
            }
            #[cfg(not(windows))]
            {
                let mut command = std::process::Command::new(&supervisor);
                command
                    .args(&supervisor_args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .current_dir(&spec.cwd);
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    // Put the supervisor in its own process group so terminal
                    // signals (Ctrl-C/SIGHUP) do not reach it and `kill` can
                    // target the whole job tree with one negative-pid signal.
                    command.process_group(0);
                }
                command
                    .spawn()
                    .map(|child| child.id())
                    .map_err(|error| format!("spawn job supervisor: {error}"))
            }
        };
        let supervisor_pid = match spawn_result {
            Ok(pid) => pid,
            Err(error) => {
                // The record is committed before spawning so the detached
                // supervisor can find its own directory. If the spawn never
                // happened, leaving that record behind shows a phantom job
                // (`starting` -> `lost`) in `jobs list` forever. Undo it.
                let _ = std::fs::remove_dir_all(&dir);
                return Err(error);
            }
        };
        // The re-read in `record_supervisor_start` keeps a fast supervisor's
        // child-pid/terminal record instead of overwriting it with `Starting`.
        record_supervisor_start(&dir, supervisor_pid, process_start_token(supervisor_pid))
    }

    /// All jobs, newest first.
    pub fn list(&self) -> Vec<JobMeta> {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut jobs: Vec<JobMeta> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if !path.is_dir() {
                    return None;
                }
                // Reconcile each record through the same path as `status` so
                // a crashed supervisor cannot remain visible as Starting or
                // Running forever in `jobs list`.
                let id = entry.file_name().to_str()?.to_owned();
                self.status(&id)
            })
            .collect();
        jobs.sort_by_key(|job| std::cmp::Reverse(job.created_at_ms));
        jobs
    }

    /// Read one job's persisted record. Reconciles a crashed supervisor: a
    /// stale `running` record with no live supervisor/child becomes `lost`.
    pub fn status(&self, id: &str) -> Option<JobMeta> {
        let dir = self.job_dir(id).ok()?;
        let mut meta = read_meta(&dir)?;
        if meta.status.is_terminal() {
            // A terminal record is only credible when the recorded child is
            // gone. Older builds wrote `Killed` without checking the signal;
            // never let such a record hide a live job (and `clean` must not
            // remove its directory). Persist the correction so every reader
            // sees the same state.
            if recorded_process_is_alive(meta.pid, meta.child_start_token) {
                meta.status = JobStatus::Running;
                meta.ended_at_ms = None;
                meta.exit_code = None;
                meta.error = None;
                let _ = write_meta(&dir, &meta);
            } else if refresh_log_bytes(&dir, &mut meta) {
                // A terminal record must describe its persisted output: the
                // supervisor is the only writer that records the byte count,
                // and it does so after the child exits, so a `kill` that wins
                // the race (or a record written by an older build) stored
                // `logBytes: 0` next to a non-empty `output.log` — the same id
                // then reported two sizes depending on the command. Nothing
                // can append after the child is gone, so the file size is the
                // truth; persist it so every reader agrees.
                let _ = write_meta(&dir, &meta);
            }
            return Some(meta);
        }
        let supervisor_alive =
            recorded_process_is_alive(meta.supervisor_pid, meta.supervisor_start_token);
        let child_alive = recorded_process_is_alive(meta.pid, meta.child_start_token);
        if supervisor_alive || child_alive {
            if meta.status == JobStatus::Starting {
                meta.status = JobStatus::Running;
            }
            return Some(meta);
        }
        // Give the supervisor a short grace period to write the terminal
        // record before declaring it lost.
        if now_ms().saturating_sub(meta.started_at_ms.unwrap_or(meta.created_at_ms)) < 2_000 {
            return Some(meta);
        }
        // Re-read before publishing `Lost`: the supervisor may have written
        // the terminal record between our first read and this point.
        if let Some(latest) = read_meta(&dir) {
            if latest.status.is_terminal() {
                return Some(latest);
            }
        }
        meta.status = JobStatus::Lost;
        meta.ended_at_ms = Some(now_ms());
        meta.error = Some("supervisor and child are gone without a terminal record".to_owned());
        refresh_log_bytes(&dir, &mut meta);
        let _ = write_meta(&dir, &meta);
        Some(meta)
    }

    /// Read the tail of a job's log. `max_bytes` is clamped to the file size;
    /// `max_lines` is clamped to [`MAX_LOG_LINES`].
    pub fn read_log(&self, id: &str, max_bytes: u64, max_lines: usize) -> Option<JobLog> {
        let dir = self.job_dir(id).ok()?;
        let path = dir.join("output.log");
        let metadata = std::fs::metadata(&path).ok()?;
        let len = metadata.len();
        // Zero is a real "empty tail" request, not "use the default": keep it
        // so `jobs log --bytes 0` and `--lines 0` return nothing (A30/A33/A93).
        let want = max_bytes.min(MAX_LOG_BYTES).min(len);
        let mut file = std::fs::File::open(&path).ok()?;
        file.seek(SeekFrom::Start(len.saturating_sub(want))).ok()?;
        let mut bytes = Vec::with_capacity(want as usize);
        file.read_to_end(&mut bytes).ok()?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let max_lines = max_lines.min(MAX_LOG_LINES);
        let mut lines: Vec<&str> = text.lines().collect();
        let line_truncated = lines.len() > max_lines;
        if line_truncated {
            lines = lines[lines.len() - max_lines..].to_vec();
        }
        Some(JobLog {
            text: lines.join("\n"),
            bytes: len,
            truncated: len > want || line_truncated,
        })
    }

    /// Wait for a terminal state, polling the persisted record.
    pub fn wait(&self, id: &str, timeout: Duration) -> Option<JobMeta> {
        // A caller-supplied timeout can exceed `Instant`'s range (`pir jobs
        // wait --timeout u64::MAX`), and `Instant + Duration` panics on
        // overflow. No deadline means "wait as long as the job runs".
        let deadline = std::time::Instant::now().checked_add(timeout);
        loop {
            let meta = self.status(id)?;
            if meta.status.is_terminal() {
                return Some(meta);
            }
            if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                return Some(meta);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Kill the supervisor and its child tree (explicit abort path). A job
    /// that already exited is a no-op.
    ///
    /// Success is only reported after the recorded processes are confirmed
    /// gone. When the signal cannot be delivered (or the tree survives), the
    /// record stays non-terminal and an error is returned, so `status` keeps
    /// reporting the job as running and `clean` refuses to remove it.
    pub fn kill(&self, id: &str) -> Result<bool, String> {
        let dir = self.job_dir(id)?;
        let mut meta = read_meta(&dir).ok_or_else(|| format!("job not found: {id}"))?;
        let child_alive = recorded_process_is_alive(meta.pid, meta.child_start_token);
        if meta.status.is_terminal() && !child_alive {
            return Ok(false);
        }
        // A terminal record whose child is still alive is stale (older builds
        // ignored the signal result). Downgrade it before doing any work so a
        // concurrent `clean` cannot delete the directory from under us.
        if meta.status.is_terminal() {
            meta.status = JobStatus::Running;
            meta.ended_at_ms = None;
            meta.exit_code = None;
            meta.error = None;
            write_meta(&dir, &meta)?;
        }
        // Never signal a recycled pid: only accept a recorded pid whose start
        // token still matches (legacy token-less records keep the old probe).
        let supervisor_alive =
            recorded_process_is_alive(meta.supervisor_pid, meta.supervisor_start_token);
        if !supervisor_alive && !child_alive {
            // Nothing left to signal; reconcile the record so `status` and
            // `clean` agree that the job is gone.
            let _ = self.status(id);
            return Ok(false);
        }
        terminate_job(&meta, supervisor_alive, child_alive)
            .map_err(|error| format!("kill job {id}: {error}"))?;
        // Do not overwrite a terminal record written while we were signalling
        // (a surviving supervisor records the child's real exit status).
        if read_meta(&dir).is_some_and(|latest| latest.status.is_terminal()) {
            return Ok(true);
        }
        let mut latest = read_meta(&dir).ok_or_else(|| format!("job not found: {id}"))?;
        if latest.status.is_terminal() {
            return Ok(true);
        }
        latest.status = JobStatus::Killed;
        latest.ended_at_ms = Some(now_ms());
        latest.error = Some("killed by user".to_owned());
        // The supervisor died with the child, so nothing will ever write the
        // final byte count: record what the log actually holds.
        refresh_log_bytes(&dir, &mut latest);
        write_meta(&dir, &latest)?;
        Ok(true)
    }

    /// Collect a terminal job's output and mark it reaped. Running jobs are
    /// refused (use [`Self::wait`] first).
    pub fn reap(&self, id: &str, max_bytes: u64, max_lines: usize) -> Result<JobReap, String> {
        let dir = self.job_dir(id)?;
        let mut meta = read_meta(&dir).ok_or_else(|| format!("job not found: {id}"))?;
        if !meta.status.is_terminal() {
            return Err(format!(
                "job {id} is still {}; wait for it before reaping",
                meta.status.as_str()
            ));
        }
        if recorded_process_is_alive(meta.pid, meta.child_start_token) {
            // A stale `killed`/`exited` record with a live child must not be
            // reaped as if the command had terminated.
            return Err(format!(
                "job {id} still has a live child process; wait for it before reaping"
            ));
        }
        // A missing or unreadable `output.log` is a failure to collect, not an
        // empty output. Returning it as `""` and marking the job reaped told
        // the caller the output was collected (exit 0, `logBytes: 0`) while
        // `jobs log` on the same id reported the log missing, and reaping is
        // the last chance to read it.
        let log = self
            .read_log(id, max_bytes, max_lines)
            .ok_or_else(|| format!("job {id} has no readable output.log to reap"))?;
        meta.reaped_at_ms = Some(now_ms());
        // The reap reports the tail it collected; keep the record's byte count
        // in step with the file it read (a terminal record from `kill` or an
        // older build may still carry a stale zero).
        meta.log_bytes = log.bytes;
        write_meta(&dir, &meta)?;
        Ok(JobReap { meta, log })
    }

    /// Remove terminal job directories older than `older_than` (or every
    /// terminal job when `all`). Running jobs are never touched. Directory
    /// names are the only trusted ids here: `meta.id` is never joined to a
    /// path, so a forged record cannot point `clean` outside the store root.
    pub fn clean(&self, older_than: Duration, all: bool) -> CleanReport {
        let mut report = CleanReport::default();
        let now = now_ms();
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return report;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            // A symlink is not a job directory, even if it points at one.
            if !entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
                continue;
            }
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if validate_job_id(&id).is_err() {
                continue;
            }
            let Some(meta) = read_meta(&dir) else {
                continue;
            };
            if !meta.status.is_terminal() {
                continue;
            }
            // A terminal record does not prove the command is gone: older
            // builds wrote `Killed` without checking the signal. Never remove
            // the directory while the recorded child can still run.
            if recorded_process_is_alive(meta.pid, meta.child_start_token) {
                report.errors.push(format!(
                    "skipped {id}: the recorded child process is still alive"
                ));
                continue;
            }
            let ended = meta.ended_at_ms.unwrap_or(meta.created_at_ms);
            let age_ms = now.saturating_sub(ended);
            // `as_millis` is u128: a huge `--older-than-days` (still within
            // u64 seconds) wraps when truncated to u64 and used to look like
            // a few-hour age — deleting old-terminal jobs the caller asked to
            // keep. Compare in u128 so an unreachable age removes nothing.
            if !all && u128::from(age_ms) < older_than.as_millis() {
                continue;
            }
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => report.removed.push(id),
                Err(error) => report
                    .errors
                    .push(format!("failed to remove {}: {error}", dir.display())),
            }
        }
        report
    }
}

/// Signal the recorded job tree and wait for it to actually exit. Returns an
/// error when the processes survive; the caller must then leave the record
/// non-terminal.
fn terminate_job(meta: &JobMeta, supervisor_alive: bool, child_alive: bool) -> Result<(), String> {
    #[cfg(unix)]
    {
        terminate_job_unix(meta, supervisor_alive, child_alive)
    }
    #[cfg(windows)]
    {
        terminate_job_windows(meta, supervisor_alive, child_alive)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (meta, supervisor_alive, child_alive);
        Err("job termination is not supported on this platform".to_owned())
    }
}

#[cfg(unix)]
fn terminate_job_unix(
    meta: &JobMeta,
    supervisor_alive: bool,
    child_alive: bool,
) -> Result<(), String> {
    // Fail before touching any process when a forged/corrupt record carries a
    // pid that cannot even be represented as a `pid_t`.
    validate_recorded_pid(meta.supervisor_pid, "supervisor")?;
    validate_recorded_pid(meta.pid, "child")?;
    // The supervisor is a process-group leader (`spawn` uses
    // `process_group(0)`), and its child inherits that PGID. Group ids carry
    // no start token, so only send `-supervisor_pid` while the recorded
    // supervisor is still alive with a matching token and still leads that
    // exact group; after pid reuse the numeric id can name an unrelated
    // group.
    let group = meta.supervisor_pid;
    // Only walk the child's tree when the child is still the process we
    // recorded; a dead pid may already have been recycled with a new family.
    let mut tracked = meta
        .pid
        .filter(|_| child_alive)
        .map(descendant_pids)
        .unwrap_or_default();

    let mut group_signalled = false;
    if let Some(pgid) = group.filter(|_| recorded_group_leader_is_alive(meta)) {
        match signal_process_group(pgid, libc::SIGTERM) {
            Ok(()) => group_signalled = true,
            // The group is already gone (for example the child moved itself
            // into a new session); fall back to the recorded pids below.
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => return Err(format!("signal process group {pgid}: {error}")),
        }
    }
    if !group_signalled {
        let mut signalled = false;
        if let Some(child) = meta.pid.filter(|_| child_alive) {
            tracked.extend(signal_process_tree(child, libc::SIGTERM)?);
            signalled = true;
        }
        if let Some(supervisor) = meta.supervisor_pid.filter(|_| supervisor_alive) {
            signal_process(supervisor, libc::SIGTERM)
                .map_err(|error| format!("signal supervisor {supervisor}: {error}"))?;
            signalled = true;
        }
        if !signalled {
            return Ok(());
        }
    }
    if wait_for_processes_exit(meta, &tracked, KILL_TERM_GRACE) {
        return Ok(());
    }
    // Graceful termination was not enough. Re-probe every recorded process
    // right before the irreversible signal: one that died during the grace
    // period may already have had its pid recycled, and signalling the new
    // owner would kill an unrelated process.
    if let Some(pgid) = group.filter(|_| recorded_group_leader_is_alive(meta)) {
        match signal_process_group(pgid, libc::SIGKILL) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => {
                return Err(format!("signal process group {pgid} with SIGKILL: {error}"));
            }
        }
    }
    let mut recycled = None;
    if let Some(child) = meta.pid {
        if recorded_process_is_alive(Some(child), meta.child_start_token) {
            tracked.extend(signal_process_tree(child, libc::SIGKILL)?);
        } else if recorded_process_was_recycled(Some(child), meta.child_start_token) {
            recycled = Some(format!(
                "recorded child pid {child} was recycled; skipped SIGKILL"
            ));
        }
    }
    if let Some(supervisor) = meta.supervisor_pid {
        if recorded_process_is_alive(Some(supervisor), meta.supervisor_start_token) {
            // Direct fallback for records whose supervisor is not a group
            // leader (or whose group identity could not be verified).
            let _ = signal_process(supervisor, libc::SIGKILL);
        } else if recycled.is_none()
            && recorded_process_was_recycled(Some(supervisor), meta.supervisor_start_token)
        {
            recycled = Some(format!(
                "recorded supervisor pid {supervisor} was recycled; skipped SIGKILL"
            ));
        }
    }
    if !wait_for_processes_exit(meta, &tracked, KILL_FINAL_GRACE) {
        return Err("job processes are still alive after SIGKILL".to_owned());
    }
    if let Some(recycled) = recycled {
        // Never report success for a record whose live pid now belongs to a
        // different process: leave the job running so `status`/`clean` can
        // reconcile it instead of writing a false `Killed`.
        return Err(format!("{recycled}; refusing to report the job as killed"));
    }
    Ok(())
}

#[cfg(unix)]
fn validate_recorded_pid(pid: Option<u32>, role: &str) -> Result<(), String> {
    if let Some(pid) = pid {
        libc::pid_t::try_from(pid)
            .map_err(|_| format!("invalid recorded {role} pid {pid}: out of range"))?;
    }
    Ok(())
}

#[cfg(unix)]
fn wait_for_processes_exit(meta: &JobMeta, descendants: &[u32], timeout: Duration) -> bool {
    // No deadline on an overflowing timeout: wait until the processes exit.
    let deadline = std::time::Instant::now().checked_add(timeout);
    loop {
        let alive = recorded_process_is_alive(meta.supervisor_pid, meta.supervisor_start_token)
            || recorded_process_is_alive(meta.pid, meta.child_start_token)
            || descendants.iter().any(|pid| process_is_alive(*pid));
        if !alive {
            return true;
        }
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn signal_process(pid: u32, signal: i32) -> std::io::Result<()> {
    if pid == 0 {
        // `kill(0, ...)` would signal the caller's whole process group.
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "pid must be positive",
        ));
    }
    let pid = libc::pid_t::try_from(pid)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "pid out of range"))?;
    // SAFETY: `kill` takes plain integer ids and no pointers.
    #[allow(unsafe_code)]
    let result = unsafe { libc::kill(pid, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(unix)]
fn signal_process_group(pgid: u32, signal: i32) -> std::io::Result<()> {
    if pgid <= 1 {
        // `kill(-0, ...)` is `kill(0, ...)`: the caller's own process group.
        // `kill(-1, ...)` is even broader: every process the caller may
        // signal. A real job supervisor is never pid 1.
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "process group id must be greater than 1",
        ));
    }
    let pgid = libc::pid_t::try_from(pgid)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "pgid out of range"))?;
    // SAFETY: a negative id addresses the process group; no pointers.
    #[allow(unsafe_code)]
    let result = unsafe { libc::kill(-pgid, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// A recorded pid whose start token no longer matches is not this job's
/// process anymore. The pid must never be signalled, even though it is live.
#[cfg(unix)]
fn recorded_process_was_recycled(pid: Option<u32>, token: Option<u64>) -> bool {
    let (Some(pid), Some(expected)) = (pid, token) else {
        return false;
    };
    process_is_alive(pid) && process_start_token(pid) != Some(expected)
}

/// Whether the recorded supervisor is still the live leader of the process
/// group named by its pid. A group id carries no start token, so without this
/// check `kill(-supervisor_pid)` can hit an unrelated group after pid reuse.
#[cfg(unix)]
fn recorded_group_leader_is_alive(meta: &JobMeta) -> bool {
    let Some(pid) = meta.supervisor_pid else {
        return false;
    };
    recorded_process_is_alive(Some(pid), meta.supervisor_start_token)
        && process_group_id(pid) == Some(pid)
}

#[cfg(unix)]
fn process_group_id(pid: u32) -> Option<u32> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    // SAFETY: `getpgid` takes a plain pid and returns its process group id.
    #[allow(unsafe_code)]
    let pgid = unsafe { libc::getpgid(pid) };
    (pgid > 0).then_some(pgid as u32)
}

/// Signal `root` and every descendant found in the process table. Returns the
/// descendants that were signalled so the caller can verify they exit.
#[cfg(unix)]
fn signal_process_tree(root: u32, signal: i32) -> Result<Vec<u32>, String> {
    let descendants = descendant_pids(root);
    match signal_process(root, signal) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
        Err(error) => return Err(format!("signal pid {root}: {error}")),
    }
    for pid in &descendants {
        // A descendant may exit between the snapshot and the signal; ESRCH is
        // not a failure for the best-effort part of the tree.
        let _ = signal_process(*pid, signal);
    }
    Ok(descendants)
}

#[cfg(unix)]
fn descendant_pids(root: u32) -> Vec<u32> {
    let pairs = process_parent_pairs();
    let mut descendants: Vec<u32> = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for (pid, ppid) in &pairs {
            if *ppid == parent && *pid != root && !descendants.contains(pid) {
                descendants.push(*pid);
                frontier.push(*pid);
            }
        }
    }
    descendants
}

#[cfg(unix)]
fn process_parent_pairs() -> Vec<(u32, u32)> {
    #[cfg(target_os = "linux")]
    {
        let pairs = linux_process_parent_pairs();
        if !pairs.is_empty() {
            return pairs;
        }
    }
    ps_process_parent_pairs()
}

#[cfg(target_os = "linux")]
fn linux_process_parent_pairs() -> Vec<(u32, u32)> {
    let mut pairs = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return pairs;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // `comm` can contain spaces and parentheses; fields resume after the
        // last ')'. State is field 3 and ppid field 4.
        let Some(rest) = stat.rfind(')').and_then(|index| stat.get(index + 1..)) else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let _state = fields.next();
        let Some(ppid) = fields.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        pairs.push((pid, ppid));
    }
    pairs
}

#[cfg(unix)]
fn ps_process_parent_pairs() -> Vec<(u32, u32)> {
    let mut pairs = Vec::new();
    let Ok(output) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid="])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return pairs;
    };
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        if let (Some(pid), Some(ppid)) = (fields.next(), fields.next()) {
            if let (Ok(pid), Ok(ppid)) = (pid.parse(), ppid.parse()) {
                pairs.push((pid, ppid));
            }
        }
    }
    pairs
}

#[cfg(windows)]
fn terminate_job_windows(
    meta: &JobMeta,
    supervisor_alive: bool,
    child_alive: bool,
) -> Result<(), String> {
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    let mut targets = Vec::new();
    if let Some(pid) = meta.supervisor_pid.filter(|_| supervisor_alive) {
        targets.push(pid);
    }
    if let Some(pid) = meta.pid.filter(|_| child_alive) {
        if !targets.contains(&pid) {
            targets.push(pid);
        }
    }
    if targets.is_empty() {
        return Ok(());
    }
    let mut last_error = String::new();
    for pid in targets {
        let status = std::process::Command::new(
            std::path::Path::new(
                &std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into()),
            )
            .join("System32")
            .join("taskkill.exe"),
        )
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .env("NoDefaultCurrentDirectoryInExePath", "1")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|error| format!("run taskkill for pid {pid}: {error}"))?;
        if status.success() {
            last_error.clear();
            break;
        }
        last_error = format!("taskkill /T /F /PID {pid} exited with {status}");
        // taskkill reports failure for a process that already exited; accept
        // that when the recorded tree is in fact gone.
        if job_processes_gone(meta) {
            return Ok(());
        }
    }
    if wait_for_job_processes_exit(meta, KILL_FINAL_GRACE) {
        return Ok(());
    }
    if last_error.is_empty() {
        last_error = "job processes are still alive after taskkill".to_owned();
    }
    Err(last_error)
}

#[cfg(windows)]
fn job_processes_gone(meta: &JobMeta) -> bool {
    !recorded_process_is_alive(meta.supervisor_pid, meta.supervisor_start_token)
        && !recorded_process_is_alive(meta.pid, meta.child_start_token)
}

#[cfg(windows)]
fn wait_for_job_processes_exit(meta: &JobMeta, timeout: Duration) -> bool {
    // No deadline on an overflowing timeout: wait until the processes exit.
    let deadline = std::time::Instant::now().checked_add(timeout);
    loop {
        if job_processes_gone(meta) {
            return true;
        }
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Persist a job record and report a failure on stderr.
///
/// The supervisor's own state transitions used to discard the result
/// (`let _ = write_meta(..)`): a failed write left `meta.json` at an old
/// status while `pir jobs status` kept reporting it, so a script could see a
/// running job forever. The child's exit code must not be masked by a
/// bookkeeping failure, hence the return value is discarded here but the
/// failure is never silent.
///
/// Only the `__jobs-supervise` entry path (the `pir` binary) calls this; the
/// library build keeps it for that caller, which links against this crate.
#[allow(dead_code)]
fn report_meta_write(dir: &Path, meta: &JobMeta) -> bool {
    match write_meta(dir, meta) {
        Ok(()) => true,
        Err(error) => {
            eprintln!(
                "__jobs-supervise: cannot persist job meta in {}: {error}",
                dir.display()
            );
            false
        }
    }
}

fn write_meta(dir: &Path, meta: &JobMeta) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(meta).map_err(|error| error.to_string())?;
    let target = dir.join("meta.json");
    // A unique temp name per writer: two supervisors/rewriters must never
    // share one temp file, or their bytes would interleave before publish.
    let tmp = dir.join(format!(
        "meta.json.tmp-{}-{}-{}",
        std::process::id(),
        META_TMP_SEQ.fetch_add(1, Ordering::Relaxed),
        uuid::Uuid::new_v4().simple()
    ));
    let publish = (|| -> Result<(), String> {
        let mut file = std::fs::File::create(&tmp)
            .map_err(|error| format!("create job meta temp: {error}"))?;
        file.write_all(&json)
            .map_err(|error| format!("write job meta: {error}"))?;
        file.flush()
            .map_err(|error| format!("flush job meta: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("sync job meta: {error}"))?;
        // The handle must be closed before the rename: Windows cannot rename
        // a file whose handle is still open without delete sharing.
        drop(file);
        // `std::fs::rename` replaces an existing destination atomically on
        // Unix and on Windows (the standard library maps it to
        // `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`). Removing the target
        // first would open a window where readers see no `meta.json`.
        std::fs::rename(&tmp, &target).map_err(|error| format!("publish job meta: {error}"))?;
        Ok(())
    })();
    if publish.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    publish?;
    sync_dir(dir);
    Ok(())
}

/// Publish the freshly spawned supervisor into a record that is still
/// `Starting`. The supervisor may already have advanced the record (child pid,
/// or even a terminal state) before the parent regains the CPU; in that case
/// leave the newer record untouched instead of overwriting it with the
/// parent's stale snapshot.
fn record_supervisor_start(
    dir: &Path,
    supervisor_pid: u32,
    supervisor_start_token: Option<u64>,
) -> Result<JobMeta, String> {
    let mut meta = read_meta(dir)
        .ok_or_else(|| "job meta disappeared after spawning the supervisor".to_owned())?;
    if meta.status != JobStatus::Starting {
        return Ok(meta);
    }
    meta.status = JobStatus::Running;
    meta.supervisor_pid = Some(supervisor_pid);
    meta.supervisor_start_token = supervisor_start_token;
    meta.started_at_ms = Some(now_ms());
    write_meta(dir, &meta)?;
    Ok(meta)
}

/// Fsync the job directory on Unix so the rename is durable; a no-op where
/// directory fsync is not supported.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(handle) = std::fs::File::open(dir) {
            let _ = handle.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn read_meta(dir: &Path) -> Option<JobMeta> {
    let bytes = std::fs::read(dir.join("meta.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Reconcile `log_bytes` with the persisted `output.log`.
///
/// The supervisor is the only writer that records the byte count, and it only
/// does so after the child exits; a `kill` that wins that race (or a record
/// written by an older build) therefore stores `logBytes: 0` beside a
/// non-empty log, and `status` disagreed with `log`/`reap` on the same id.
/// Callers only use this once nothing can append any more, so the file size is
/// the truth. Returns whether the record changed.
fn refresh_log_bytes(dir: &Path, meta: &mut JobMeta) -> bool {
    let Ok(metadata) = std::fs::metadata(dir.join("output.log")) else {
        return false;
    };
    if metadata.len() == meta.log_bytes {
        return false;
    }
    meta.log_bytes = metadata.len();
    true
}

/// Test-only visibility hook: rewrites a job's `meta.json` through the exact
/// atomic publish path used by the supervisor.
#[doc(hidden)]
pub fn __test_write_meta(dir: &Path, meta: &JobMeta) -> Result<(), String> {
    write_meta(dir, meta)
}

/// Test-only visibility hook: reads a job's `meta.json` directly.
#[doc(hidden)]
pub fn __test_read_meta(dir: &Path) -> Option<JobMeta> {
    read_meta(dir)
}

/// Test-only visibility hook: the platform process start token for `pid`.
#[doc(hidden)]
pub fn __test_process_start_token(pid: u32) -> Option<u64> {
    process_start_token(pid)
}

/// Test-only visibility hook: whether `pid` is a live, runnable process.
#[doc(hidden)]
pub fn __test_process_is_alive(pid: u32) -> bool {
    process_is_alive(pid)
}

/// Test-only visibility hook: the conditional post-spawn supervisor update.
#[doc(hidden)]
pub fn __test_record_supervisor_start(
    dir: &Path,
    supervisor_pid: u32,
    supervisor_start_token: Option<u64>,
) -> Result<JobMeta, String> {
    record_supervisor_start(dir, supervisor_pid, supervisor_start_token)
}

/// A recorded pid is only this job's process when its start token still
/// matches. A legacy record without a token keeps the old pid-only probe.
#[cfg(any(unix, windows))]
fn recorded_process_is_alive(pid: Option<u32>, token: Option<u64>) -> bool {
    let Some(pid) = pid else {
        return false;
    };
    match token {
        // Identity alone is not liveness: a terminated process can still have
        // an openable process object (notably on Windows, where `OpenProcess`
        // succeeds until the last handle closes), so require both.
        Some(expected) => process_is_alive(pid) && process_start_token(pid) == Some(expected),
        None => process_is_alive(pid),
    }
}

#[cfg(not(any(unix, windows)))]
fn recorded_process_is_alive(pid: Option<u32>, _token: Option<u64>) -> bool {
    pid.is_some_and(process_is_alive)
}

// ---------------------------------------------------------------------------
// Supervisor (`pir __jobs-supervise`)
// ---------------------------------------------------------------------------

/// Entry point for the hidden `__jobs-supervise` command. Returns the process
/// exit status; the job's real status is in `meta.json`.
pub fn run_supervisor(args: &[String]) -> i32 {
    let mut job_dir: Option<PathBuf> = None;
    let mut program: Option<String> = None;
    let mut program_args: Vec<String> = Vec::new();
    let mut command: Option<String> = None;
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "--job-dir" => {
                index += 1;
                job_dir = args.get(index).map(PathBuf::from);
            }
            "--program" => {
                index += 1;
                program = args.get(index).cloned();
            }
            "--arg" => {
                index += 1;
                if let Some(arg) = args.get(index) {
                    program_args.push(arg.clone());
                }
            }
            "--command" => {
                index += 1;
                command = args.get(index).cloned();
            }
            other => {
                eprintln!("__jobs-supervise: unknown argument {other}");
                return 2;
            }
        }
        index += 1;
    }
    let (Some(dir), Some(program)) = (job_dir, program) else {
        eprintln!("__jobs-supervise: --job-dir and --program are required");
        return 2;
    };
    let command = command.unwrap_or_default();
    let Ok(mut meta) = read_meta(&dir).ok_or_else(|| "missing meta".to_owned()) else {
        eprintln!("__jobs-supervise: unreadable job meta in {}", dir.display());
        return 2;
    };
    meta.status = JobStatus::Running;
    let supervisor_pid = std::process::id();
    meta.supervisor_pid = Some(supervisor_pid);
    meta.supervisor_start_token = process_start_token(supervisor_pid);
    meta.started_at_ms = Some(now_ms());
    report_meta_write(&dir, &meta);

    let log_path = dir.join("output.log");
    let log = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&log_path)
    {
        Ok(file) => file,
        Err(error) => return finish_spawn_error(&dir, &mut meta, format!("open log: {error}")),
    };
    let sink = std::sync::Arc::new(LogSink::new(log));
    let mut command_builder = std::process::Command::new(&program);
    command_builder
        .args(&program_args)
        .current_dir(&meta.spec.cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if !command.is_empty() {
        command_builder.arg(&command);
    }
    for (key, value) in &meta.spec.env {
        command_builder.env(key, value);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command_builder.creation_flags(0x0800_0000);
    }
    let mut child = match command_builder.spawn() {
        Ok(child) => child,
        Err(error) => {
            return finish_spawn_error(&dir, &mut meta, format!("spawn command: {error}"));
        }
    };
    meta.pid = Some(child.id());
    meta.child_start_token = process_start_token(child.id());
    report_meta_write(&dir, &meta);

    let mut readers = Vec::new();
    // Tracks pipe readers still blocked on an inherited write end. A normal
    // command closes the pipes at exit, both threads see EOF and this reaches
    // zero immediately; only a background descendant keeps it above zero.
    let readers_alive = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    if let Some(stdout) = child.stdout.take() {
        let sink = std::sync::Arc::clone(&sink);
        readers_alive.fetch_add(1, Ordering::SeqCst);
        let readers_alive = std::sync::Arc::clone(&readers_alive);
        readers.push(std::thread::spawn(move || {
            copy_pipe(stdout, sink);
            readers_alive.fetch_sub(1, Ordering::SeqCst);
        }));
    }
    if let Some(stderr) = child.stderr.take() {
        let sink = std::sync::Arc::clone(&sink);
        readers_alive.fetch_add(1, Ordering::SeqCst);
        let readers_alive = std::sync::Arc::clone(&readers_alive);
        readers.push(std::thread::spawn(move || {
            copy_pipe(stderr, sink);
            readers_alive.fetch_sub(1, Ordering::SeqCst);
        }));
    }
    let status = child.wait();
    // The shell's exit is the job's outcome: drain the pipes for a bounded
    // quiet window instead of joining unconditionally. A background descendant
    // that inherited stdout/stderr would otherwise hold the record `running`
    // for its whole lifetime even though the command finished; the readers are
    // left to die with the supervisor process after the cap.
    let drain_started = std::time::Instant::now();
    while readers_alive.load(Ordering::SeqCst) > 0 && sink.drain_should_continue(drain_started) {
        std::thread::sleep(Duration::from_millis(10));
    }
    // Detach: do not join, the readers may still be blocked on the inherited
    // pipe. They write through the shared sink; `finish` below flushes what was
    // collected so far.
    drop(readers);
    let (log_bytes, truncated) = sink.finish();
    meta.log_bytes = log_bytes;
    meta.log_truncated = truncated;
    meta.ended_at_ms = Some(now_ms());
    match status {
        Ok(status) => {
            meta.exit_code = status.code();
            meta.status = JobStatus::Exited;
            if status.code().is_none() {
                meta.status = JobStatus::Killed;
                meta.error = Some("terminated by signal".to_owned());
            }
        }
        Err(error) => {
            meta.status = JobStatus::Failed;
            meta.error = Some(format!("wait failed: {error}"));
        }
    }
    // The terminal record is the one write a reader truly depends on: without
    // it `pir jobs status` reports Running forever. Retry once before giving
    // up on a transient sharing violation, and report the failure when both
    // attempts lose.
    if !report_meta_write(&dir, &meta) {
        report_meta_write(&dir, &meta);
    }
    0
}

fn finish_spawn_error(dir: &Path, meta: &mut JobMeta, error: String) -> i32 {
    meta.status = JobStatus::Failed;
    meta.error = Some(error);
    meta.ended_at_ms = Some(now_ms());
    if !report_meta_write(dir, meta) {
        report_meta_write(dir, meta);
    }
    1
}

struct LogSink {
    file: std::sync::Mutex<std::fs::File>,
    written: AtomicU64,
    truncated: std::sync::atomic::AtomicBool,
    /// Monotonic instant of the last byte written (the drain's re-arm clock).
    last_write: std::sync::Mutex<std::time::Instant>,
}

impl LogSink {
    fn new(file: std::fs::File) -> Self {
        Self {
            file: std::sync::Mutex::new(file),
            written: AtomicU64::new(0),
            truncated: std::sync::atomic::AtomicBool::new(false),
            last_write: std::sync::Mutex::new(std::time::Instant::now()),
        }
    }

    fn write(&self, bytes: &[u8]) {
        let Ok(mut file) = self.file.lock() else {
            return;
        };
        let written = self.written.load(Ordering::Relaxed);
        if written >= MAX_LOG_BYTES {
            self.truncated.store(true, Ordering::Relaxed);
            return;
        }
        let remaining = MAX_LOG_BYTES - written;
        let take = (bytes.len() as u64).min(remaining) as usize;
        if take < bytes.len() {
            self.truncated.store(true, Ordering::Relaxed);
        }
        if let Ok(mut last) = self.last_write.lock() {
            *last = std::time::Instant::now();
        }
        if file.write_all(&bytes[..take]).is_ok() {
            self.written.fetch_add(take as u64, Ordering::Relaxed);
        }
    }

    /// Whether the drain window is still open: output arrived within
    /// [`LOG_DRAIN_GRACE`] of now, and the absolute cap has not elapsed since
    /// the shell exited.
    fn drain_should_continue(&self, drain_started: std::time::Instant) -> bool {
        let now = std::time::Instant::now();
        if now.duration_since(drain_started) >= LOG_DRAIN_ABSOLUTE_CAP {
            return false;
        }
        let last_write = self
            .last_write
            .lock()
            .map(|last| *last)
            .unwrap_or(drain_started);
        now.duration_since(last_write) < LOG_DRAIN_GRACE
    }

    fn finish(&self) -> (u64, bool) {
        if let Ok(mut file) = self.file.lock() {
            let _ = file.flush();
        }
        (
            self.written.load(Ordering::Relaxed),
            self.truncated.load(Ordering::Relaxed),
        )
    }
}

fn copy_pipe(mut pipe: impl Read, sink: std::sync::Arc<LogSink>) {
    let mut buffer = [0u8; 16 * 1024];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => sink.write(&buffer[..n]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal_meta(id: &str, status: JobStatus) -> JobMeta {
        JobMeta {
            version: 1,
            id: id.to_owned(),
            spec: JobSpec {
                command: "echo first; echo second".to_owned(),
                cwd: PathBuf::from("."),
                program: "sh".to_owned(),
                args: vec!["-c".to_owned(), "echo first; echo second".to_owned()],
                env: Vec::new(),
            },
            status,
            supervisor_pid: None,
            supervisor_start_token: None,
            pid: None,
            child_start_token: None,
            created_at_ms: 1,
            started_at_ms: Some(1),
            ended_at_ms: Some(2),
            exit_code: None,
            error: None,
            log_bytes: 0,
            log_truncated: false,
            reaped_at_ms: None,
        }
    }

    /// A job directory as a `kill`/`reap` leaves it: a terminal record whose
    /// `logBytes` is still the pre-drain zero, next to a non-empty log.
    fn terminal_fixture(tag: &str, id: &str, status: JobStatus) -> (PathBuf, JobStore) {
        let root = std::env::temp_dir().join(format!(
            "pir-jobs-{tag}-{}-{}",
            std::process::id(),
            JOB_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = JobStore::with_root(&root);
        let dir = store.job_dir(id).expect("job dir");
        std::fs::create_dir_all(&dir).expect("create job dir");
        std::fs::write(dir.join("output.log"), b"first\nsecond\n").expect("write log");
        write_meta(&dir, &terminal_meta(id, status)).expect("write meta");
        (root, store)
    }

    #[test]
    fn status_refreshes_log_bytes_on_terminal_record() {
        let id = "job-1798595463-175292-0";
        for (tag, status) in [
            ("abort", JobStatus::Killed),
            ("completion", JobStatus::Exited),
        ] {
            let (root, store) = terminal_fixture(tag, id, status);
            let meta = store.status(id).expect("status");
            assert_eq!(meta.status, status);
            assert_eq!(
                meta.log_bytes, 13,
                "{tag}: status must report the persisted output size"
            );
            assert_eq!(
                read_meta(&store.job_dir(id).unwrap()).unwrap().log_bytes,
                13,
                "{tag}: the reconciled record is persisted for every reader"
            );
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn reap_reports_and_records_output_bytes() {
        let id = "job-1798595463-175293-0";
        let (root, store) = terminal_fixture("reap", id, JobStatus::Killed);
        let reaped = store.reap(id, 1024, 10).expect("reap");
        assert_eq!(reaped.log.bytes, 13);
        assert_eq!(reaped.meta.log_bytes, 13);
        assert_eq!(
            read_meta(&store.job_dir(id).unwrap()).unwrap().log_bytes,
            13
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
