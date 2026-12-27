#[cfg(windows)]
use super::*;

// ---------------------------------------------------------------------------
// Process-tree termination (upstream utils/shell.ts `killProcessTree`)
// ---------------------------------------------------------------------------

/// Windows Job Object wrapper for a spawned shell child: the child and every
/// descendant run inside the job, so a job-wide `TerminateJobObject` reaches
/// the whole tree (upstream `killProcessTree` uses `taskkill /T`; the job
/// avoids spawning a helper and cannot miss fast-reparenting grandchildren).
/// The job carries NO kill-on-close limit: dropping the handle at the end of
/// a completed run leaves intentionally backgrounded descendants running,
/// exactly like upstream, which only kills on abort/timeout.
#[cfg(windows)]
pub struct JobHandle {
    pub(super) handle: windows_sys::Win32::Foundation::HANDLE,
}

// The Job Object HANDLE is a plain kernel handle usable from any thread.
// windows-sys 0.52 spells `HANDLE` as `isize`, so `Send`/`Sync` are derived
// structurally and no manual (unsafe) impl is needed. The `Arc` that owns it
// keeps it open until the detached tree-kill sweep is done, so sending the
// handle to the blocking thread is sound.
#[cfg(windows)]
const _: fn() = {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<JobHandle>
};

/// One failed Job Object step, with the Win32 error that caused it (the
/// degradation to the sweeps must be diagnosable from the log: `GetLastError`
/// tells an access-denied refusal from a bad-length setup bug).
#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
pub struct JobSetupError {
    /// Which step failed.
    pub(super) step: &'static str,
    /// `GetLastError()` of that step (`0` when the process handle was
    /// missing, i.e. no Win32 call was involved).
    pub(super) code: i32,
}

#[cfg(windows)]
impl std::fmt::Display for JobSetupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} failed (win32 error {})",
            self.step, self.code
        )
    }
}

#[cfg(windows)]
impl JobHandle {
    /// Create a Job Object and move the child process into it. `Err` when the
    /// OS setup fails at any step (the caller then degrades to the
    /// `taskkill`/MSYS sweeps and logs the step plus its Win32 error).
    /// `kill_on_close` arms `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` — used ONLY
    /// for pooled members (the persistent shell is pool plumbing, not a
    /// user-backgrounded descendant, and must die with the process); the
    /// per-call spawn path keeps `false` so a completed run leaves
    /// intentionally backgrounded descendants alive (upstream semantics).
    pub(super) fn assign(
        process: std::os::windows::io::RawHandle,
        kill_on_close: bool,
    ) -> Result<Self, JobSetupError> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        #[expect(
            unsafe_code,
            reason = "Win32 Job Object setup for a child process we spawned"
        )]
        // SAFETY: the calls operate on handles created/borrowed in this block:
        // the fresh Job Object handle and the caller's live child process
        // handle. Every failure path closes the job handle before returning.
        // windows-sys 0.52 types HANDLE as `isize`: a null job handle is 0.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job == 0 {
                return Err(JobSetupError {
                    step: "CreateJobObjectW",
                    code: std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
                });
            }
            if kill_on_close {
                // KILL_ON_JOB_CLOSE must be set through the EXTENDED limit
                // info: `SetInformationJobObject(JobObjectBasicLimitInformation)`
                // rejects the flag with ERROR_INVALID_PARAMETER (87), which is
                // exactly what every pooled-member setup logged. The extended
                // struct embeds the basic one, so the flag keeps its meaning;
                // windows-sys 0.52 structs carry no Default derive and the
                // info class is an i32 alias constant, not an enum variant.
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) == 0
                {
                    let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    let _ = CloseHandle(job);
                    return Err(JobSetupError {
                        step: "SetInformationJobObject(KILL_ON_JOB_CLOSE)",
                        code,
                    });
                }
            }
            if AssignProcessToJobObject(job, process as _) != 0 {
                return Ok(Self { handle: job });
            }
            let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            let _ = CloseHandle(job);
            Err(JobSetupError {
                step: "AssignProcessToJobObject",
                code,
            })
        }
    }

    /// Terminate every process in the job. `Err` with the Win32 error when the
    /// OS call failed (the caller then falls back to the sweeps).
    pub(super) fn terminate(&self) -> Result<(), i32> {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        #[expect(
            unsafe_code,
            reason = "Win32 job-wide termination for a shell child we spawned"
        )]
        // SAFETY: `self.handle` is the live Job Object handle owned by this
        // value (closed only in `Drop`); `TerminateJobObject` reads no other
        // memory.
        unsafe {
            if TerminateJobObject(self.handle, 1) != 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
            }
        }
    }
}

#[cfg(windows)]
impl Drop for JobHandle {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        #[expect(unsafe_code, reason = "close the Job Object handle we created")]
        // SAFETY: `self.handle` was created by `JobHandle::assign` and is owned
        // by this value; `Drop` runs exactly once, so the handle is closed
        // exactly once.
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

/// Armed per-run tree-kill handle for the shell tools.
pub struct ProcessTreeKill {
    #[cfg(windows)]
    pub(super) job: Option<std::sync::Arc<JobHandle>>,
}

impl ProcessTreeKill {
    /// Arm the tree kill for `child`: on Windows the child is moved into a
    /// Job Object (`job: None` → `taskkill /T /F` fallback), on Unix the
    /// child was spawned as its own process-group leader (see
    /// `spawn_shell`), so a group-wide signal reaches the whole tree.
    pub fn attach(child: &tokio::process::Child) -> Self {
        Self::attach_with(child, false)
    }

    /// [`ProcessTreeKill::attach`] with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
    /// for pooled members: the persistent shell is pool plumbing that must
    /// die with the process, not a user-backgrounded descendant.
    pub fn attach_for_pool(child: &tokio::process::Child) -> Self {
        Self::attach_with(child, true)
    }

    pub(super) fn attach_with(child: &tokio::process::Child, kill_on_close: bool) -> Self {
        #[cfg(windows)]
        {
            // Platform-inherent race (same window upstream's `taskkill /T`
            // has): the child already exists, so anything it spawns between
            // CreateProcess and this AssignProcessToJobObject escapes the
            // job. The `taskkill /T /F` sweep in [`ProcessTreeKill::terminate`]
            // still reaches stragglers whose Windows parent link is intact.
            let pid = child.id().unwrap_or_default();
            let job = match child.raw_handle() {
                Some(handle) => match JobHandle::assign(handle, kill_on_close) {
                    Ok(job) => Some(std::sync::Arc::new(job)),
                    Err(error) => {
                        // A leaky fallback must not be invisible: without a job
                        // the tree kill degrades to the `taskkill`/MSYS sweeps,
                        // and the step plus its Win32 error are what make the
                        // degradation diagnosable (an `AssignProcessToJobObject`
                        // access-denied refusal in a job-hostile host — ConPTY
                        // hosted trees — looks different from a setup bug).
                        tracing::warn!(
                            target: "pir::shell_pool",
                            pid,
                            error = %error,
                            "shell tree kill: job object setup failed; the tree kill degrades to the taskkill/MSYS sweeps"
                        );
                        None
                    }
                },
                None => {
                    tracing::warn!(
                        target: "pir::shell_pool",
                        pid,
                        "shell tree kill: the child process handle is unavailable; the tree kill degrades to the taskkill/MSYS sweeps"
                    );
                    None
                }
            };
            Self { job }
        }
        #[cfg(not(windows))]
        {
            let _ = (child, kill_on_close);
            Self {}
        }
    }

    /// Kill the shell's whole descendant tree (upstream `killProcessTree`).
    ///
    /// Windows runs every step unconditionally, in this order (the caller's
    /// `start_kill` still covers the root; Unix is unchanged):
    /// 1. the MSYS-side sweep ([`msys_subtree_kill`]) FIRST, while the root is
    ///    still alive and its MSYS process-table entry intact;
    /// 2. the trusted `taskkill /F /T /PID <pid>` sweep, which covers roots
    ///    that are not MSYS processes (e.g. the PowerShell shell);
    /// 3. the Job Object, when the child was moved into one.
    ///
    /// Why a successful job terminate must NOT skip step 1: measured on
    /// Windows, an MSYS `bash` fork records a short-lived helper's pid as the
    /// forked child's Windows parent (the descendant's PPID is a process that
    /// is already gone), and in the failing environment the fork also escapes
    /// Job Object membership — a successful `TerminateJobObject` on the root's
    /// job still left the forked descendant alive. Observed survivor shape:
    /// the shell and its direct child die, exactly the forked background
    /// descendant (`sleep 30 &` inside the command) stays, for both the
    /// taskkill sweep and the job terminate. Only MSYS's own (correct) parent
    /// links reach it, so the resolution runs before anything kills the root.
    /// (An isolated probe where the forked children did inherit the job reaped
    /// all three, which is why the job remains the third step rather than a
    /// replacement.)
    ///
    /// Synchronous on purpose: the MSYS sweep needs the ROOT's process-table
    /// entry, so it must complete before the caller's `start_kill`. An async
    /// offload (detached thread) was tried and reverted — it raced
    /// `start_kill`, the sweep found no root row, and descendants survived
    /// (regression test:
    /// `background_tool_calls::abort_background_kills_the_detached_bash_process`).
    /// Consequence: the sweeps spawn helper processes and block until they
    /// exit, so a kill can take 150-300 ms idle and seconds under load on the
    /// abort/timeout path (measured 4.2 s with parallel test load). The shell
    /// config is cached, so a kill does not re-read settings/trust.
    pub fn terminate(&self, pid: u32) {
        #[cfg(windows)]
        {
            msys_subtree_kill(pid);
            taskkill_tree(pid);
            // A job that exists but cannot be terminated ends up with only the
            // sweeps above; that must not be silent (same reason as the
            // attach-time warn), and the Win32 error tells the failure modes
            // apart.
            if let Some(job) = self.job.as_ref() {
                if let Err(code) = job.terminate() {
                    tracing::warn!(
                        target: "pir::shell_pool",
                        pid,
                        win32_error = code,
                        "shell tree kill: TerminateJobObject failed; the tree kill degraded to the sweeps"
                    );
                }
            }
        }
        #[cfg(unix)]
        {
            // The child leads its own process group (spawned with
            // `process_group(0)`), so a group-wide SIGKILL reaches the whole
            // tree (upstream `process.kill(-pid, "SIGKILL")`); ESRCH from a
            // group that is already gone falls back to the direct kill.
            #[expect(
                unsafe_code,
                reason = "libc::killpg/libc::kill on the shell child's own process group"
            )]
            // SAFETY: `pid` is the shell child spawned as its own process-group
            // leader; all calls take plain integer ids and no pointers. A failed
            // group signal falls back to the direct child pid, which is equally
            // valid for this process.
            unsafe {
                // macOS signals group members individually after releasing the
                // group lock, so a killed child can wake its waiting shell
                // before that shell is signalled and `a; b` starts `b` during
                // cancellation (upstream #11252). Freezing the group first
                // narrows that race; it is best effort, not an atomic freeze
                // (`SIGKILL` also kills stopped processes). Linux holds
                // `tasklist_lock` across group signalling, so it needs no
                // pre-freeze.
                #[cfg(target_os = "macos")]
                {
                    let _ = libc::killpg(pid as libc::pid_t, libc::SIGSTOP);
                }
                if libc::killpg(pid as libc::pid_t, libc::SIGKILL) != 0 {
                    let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = pid;
        }
    }
}

/// The trusted System32 `taskkill /T /F` sweep (best effort, upstream
/// `killProcessTree`): kills the process and every child that still carries a
/// Windows parent link. No console window flashes.
#[cfg(windows)]
pub(super) fn taskkill_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
    let _ = std::process::Command::new(
        std::path::Path::new(&system_root)
            .join("System32")
            .join("taskkill.exe"),
    )
    .args(["/F", "/T", "/PID", &pid.to_string()])
    .env("NoDefaultCurrentDirectoryInExePath", "1")
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    // CREATE_NO_WINDOW (0x08000000): the kill helper must not flash a console
    // (upstream `windowsHide: true`).
    .creation_flags(0x0800_0000)
    .status();
}

/// RAII guard around one per-call shell's process-tree kill.
///
/// The explicit kill below already runs on abort/timeout, but a tool call can
/// also leave the wait loop without passing through that code: the caller
/// cancels the future (the TUI aborts its prompt task, the session aborts a
/// background call), a panic unwinds, or an early `return` (a missing pipe)
/// skips it. `kill_on_drop(true)` only reaches the shell itself — the
/// command's descendants (a forked `sleep`, a started server) would survive.
/// The guard arms once at spawn, kills the whole tree from `Drop` while it is
/// still armed, and is disarmed as soon as the run reaches its own teardown
/// (normal exit or explicit kill).
///
/// The kill is synchronous by necessity (see `ProcessTreeKill::terminate`:
/// the MSYS sweep needs the root's process-table entry, so it must complete
/// before the root is reaped). Drop therefore blocks the dropping thread for
/// the same 150-300 ms the abort path already accepts, and only on the
/// abnormal path.
pub struct TreeKillGuard {
    /// `Some((kill handle, root pid))` while the tree may still be running.
    pub(super) armed: Option<(ProcessTreeKill, u32)>,
}

impl TreeKillGuard {
    /// Arm for a freshly spawned child. The pid is captured here because
    /// `Child::id` returns `None` once the child has been reaped.
    pub fn arm(child: &tokio::process::Child) -> Self {
        let pid = child.id();
        let kill = ProcessTreeKill::attach(child);
        Self {
            armed: pid.map(|pid| (kill, pid)),
        }
    }

    /// Kill the tree now and disarm (the explicit abort/timeout path).
    pub fn terminate(&mut self) {
        if let Some((kill, pid)) = self.armed.take() {
            kill.terminate(pid);
        }
    }

    /// The child exited on its own: intentionally backgrounded descendants
    /// keep running (upstream semantics), so the guard must not fire.
    pub fn disarm(&mut self) {
        self.armed = None;
    }
}

impl Drop for TreeKillGuard {
    fn drop(&mut self) {
        if let Some((kill, pid)) = self.armed.take() {
            kill.terminate(pid);
        }
    }
}

/// The shell used by the MSYS tree sweep, resolved once on first use.
///
/// `current_shell_prefs()` reads settings (and the trust store) from disk;
/// resolving it again on every abort/timeout is wasted I/O on a path that
/// already spawns helpers. The cached value matches the process-lifetime
/// settings snapshot the shell tools otherwise resolve per call; a settings
/// change after the first kill only affects this best-effort sweep, not the
/// command's actual shell (which is resolved per spawn).
#[cfg(windows)]
pub(super) static MSYS_SWEEP_SHELL: std::sync::OnceLock<Option<ShellConfig>> =
    std::sync::OnceLock::new();

#[cfg(windows)]
pub(super) fn msys_sweep_shell() -> Option<&'static ShellConfig> {
    MSYS_SWEEP_SHELL
        .get_or_init(|| {
            let prefs = crate::config::settings::current_shell_prefs();
            resolve_shell_config(prefs.shell_path.as_deref())
                // The embedded shell has no MSYS process table: the sweep only
                // applies to an external MSYS bash, so it simply does not run
                // when the command itself ran in the embedded shell.
                .ok()
                .filter(|shell| !shell.args().contains(&"__brush"))
        })
        .as_ref()
}

/// The MSYS-side descendant sweep through the MSYS runtime's own process
/// table — the first step of [`ProcessTreeKill::terminate`], always run.
///
/// Windows is the authority for neither MSYS pids nor MSYS parent links: a
/// forked background descendant keeps a Windows PPID whose process is already
/// gone (measured) and escapes a Job Object assigned to the root, so neither a
/// Windows tree walk nor `TerminateJobObject` reaches it (see
/// [`ProcessTreeKill::terminate`] for the observed survivor shape). MSYS keeps
/// its own, correct parent links, so an MSYS shell maps the root's Windows pid
/// to its MSYS pid (`ps -W`'s WINPID column), collects the MSYS subtree hanging
/// off it and `kill -9`s it — subtree-scoped, so unrelated MSYS processes
/// (including the helper running this) are untouched. It must run while the
/// root is still alive: the walk starts at the root's own table entry.
///
/// Best effort by design: no resolvable shell (or no matching row, e.g. a
/// PowerShell root) means the sweep simply does not run — the `taskkill` sweep
/// and the caller's `start_kill` still cover the root.
#[cfg(windows)]
pub(super) fn msys_subtree_kill(root_win_pid: u32) {
    // Resolve the same shell the command ran in (`shellPath` included): the
    // sweep reads that installation's process table, so a different shell
    // would simply find no matching row and skip.
    let Some(shell) = msys_sweep_shell() else {
        return;
    };
    let script = format!(
        r#"win="{root_win_pid}"
pids=$(ps -W 2>/dev/null | awk -v w="$win" '
  {{ pid=$1; ppid=$2; winpid=$4; parent[pid]=ppid; if (winpid == w) root=pid }}
  END {{
    if (root == "") exit 3
    n=0; stack[++n]=root; out=""
    while (n > 0) {{ p=stack[n--]; out=out " " p;
      for (q in parent) if (parent[q] == p) stack[++n]=q }}
    print out
  }}')
[ -n "$pids" ] || exit 4
kill -9 $pids 2>/dev/null || exit 5
"#
    );
    use std::os::windows::process::CommandExt;
    let mut command = std::process::Command::new(shell.program());
    command
        .args(shell.args())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x0800_0000);
    match shell.command_transport() {
        ShellCommandTransport::Stdin => {
            // Legacy WSL bash reads the script on stdin (`-s`).
            use std::io::Write;
            command.stdin(std::process::Stdio::piped());
            let Ok(mut child) = command.spawn() else {
                return;
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(script.as_bytes());
            }
            let _ = child.wait();
        }
        ShellCommandTransport::Env => {
            // Windows Git Bash: the sweep script travels in the environment,
            // like every other command on this transport.
            let _ = command.env(PI_BASH_COMMAND, &script).status();
        }
        ShellCommandTransport::Argv => {
            let _ = command.arg(&script).status();
        }
    }
}

/// The program a long-lived shell process must be spawned with, plus the
/// `PATH` value that spawn needs, when the resolved shell is a
/// Git-for-Windows *shim* rather than the real MSYS bash.
///
/// `C:\Program Files\Git\bin\bash.exe` is a 47 KB native launcher that runs
/// `<root>\usr\bin\bash.exe` as a CHILD and only fixes up `PATH` before doing
/// so. A process spawned through it is therefore not an MSYS process at all,
/// which was measured to defeat every tree-kill mechanism at once:
/// * `ps -W` classifies the shim with a synthetic pid (`0x400000 + winpid`,
///   `PPID 0`) and no MSYS identity, so the MSYS subtree sweep cannot resolve
///   the root (the command's descendants are unreachable);
/// * the children it hosts demonstrably escape a Job Object assigned to the
///   shim (`TerminateJobObject` left the command's subshell and forked `sleep`
///   alive), whereas a real-MSY-bash root's children inherit the job and all
///   die;
/// * the forked `sleep` keeps a Windows PPID whose process is already gone,
///   so `taskkill /T` misses it as well.
///
/// Spawning the real bash directly gives a member that is a real MSYS process
/// (WINPID == the pid we hold) and whose descendants inherit the job. The one
/// environment fixup the shim performs is replicated here: it prepends
/// `/mingw64/bin:/usr/bin` to `PATH` (measured; with it, tool resolution is
/// identical to the shim for find/sort/tar/grep/sed/awk/env/ls/python and
/// every other environment variable matches).
///
/// `None` for every other shell (an MSYS2 install whose bash is already the
/// real one, a Linux bash, the WSL launcher, …): those keep their behavior
/// byte-identical.
/// Convert Windows drive-letter `PATH` entries to the `/c/...` spelling the
/// real MSYS bash uses for `command -v`/`which`. Entries that are already
/// POSIX-shaped are left untouched.
///
/// `#[doc(hidden)] pub`: asserted directly by
/// `tests/suites/coding_agent_units.rs` (Windows only).
#[cfg(windows)]
#[doc(hidden)]
pub fn msys_path_from_windows(path: &str) -> String {
    let entries: Vec<String> = path
        .split(';')
        .map(|entry| {
            let bytes = entry.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                let drive = (bytes[0] as char).to_ascii_lowercase();
                format!("/{drive}{}", entry[2..].replace('\\', "/"))
            } else {
                entry.replace('\\', "/")
            }
        })
        .collect();
    entries.join(":")
}

#[cfg(windows)]
pub fn msys_shim_spawn_target(shell_program: &str) -> Option<(String, String)> {
    let program = std::path::Path::new(shell_program);
    // `<root>/bin/bash.exe` with a real `<root>/usr/bin/bash.exe` next to it.
    let root = program.parent()?.parent()?;
    let real = root.join("usr").join("bin").join("bash.exe");
    if !real.is_file() {
        return None;
    }
    // Only a *launcher* is smaller than the bash it launches (measured: the
    // Git-for-Windows shim is 47 KB against the real 2.4 MB bash). A layout
    // where `bin/bash.exe` is the real binary again (a copy, or MSYS2's `bin`
    // junction onto `usr/bin`) is left completely untouched: same file, same
    // behavior, no PATH fixup needed.
    let launcher_size = std::fs::metadata(program).ok()?.len();
    let real_size = std::fs::metadata(&real).ok()?.len();
    if launcher_size >= real_size {
        return None;
    }
    let path = msys_path_from_windows(&std::env::var("PATH").unwrap_or_default());
    Some((
        real.to_string_lossy().into_owned(),
        format!("/mingw64/bin:/usr/bin:{path}"),
    ))
}

/// The spawn target every shell spawn site must use: the resolved program, or
/// the real MSYS bash when the resolved one is a Git-for-Windows launcher shim
/// ([`msys_shim_spawn_target`]), plus the `PATH` value that spawn needs.
///
/// `None` means "spawn the program as-is" — every non-shim shell (Linux bash,
/// MSYS2's own bash, the WSL launcher, PowerShell) keeps its spawn
/// byte-identical. The shim case must be applied at every spawn site that later
/// relies on the tree kill: a shim shell is not an MSYS process, so neither the
/// MSYS subtree sweep nor `TerminateJobObject` can reach the command's own
/// processes (`sleep 30 &` survives an abort/timeout; measured).
pub fn shell_spawn_target(shell_program: &str) -> (String, Option<String>) {
    #[cfg(windows)]
    if let Some((real, path)) = msys_shim_spawn_target(shell_program) {
        return (real, Some(path));
    }
    (shell_program.to_owned(), None)
}

/// Apply the platform spawn attributes the tree kill relies on: an own
/// process group on Unix (upstream `detached: process.platform !== "win32"`).
pub fn apply_tree_kill_spawn_attributes(spawn: &mut tokio::process::Command) {
    #[cfg(unix)]
    {
        spawn.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = spawn;
    }
}
