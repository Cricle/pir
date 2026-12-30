use super::*;

/// The pure double-press rule shared by Ctrl+C and double-Esc (upstream
/// `now - last < 500`): `true` when `previous` is within 500ms of `now`.
pub fn double_press_exit(previous: Option<Instant>, now: Instant) -> bool {
    previous.is_some_and(|previous| now.duration_since(previous) <= Duration::from_millis(500))
}

/// The footer's git-branch display text: a detached HEAD (which
/// `rev-parse --abbrev-ref HEAD` answers as `HEAD`) reports "detached"
/// (upstream `footer-data-provider.ts:245-263`). Public for the
/// display-layer tests.
pub fn footer_git_branch_text(branch: &str) -> String {
    if branch == "HEAD" {
        "detached".to_string()
    } else {
        branch.to_string()
    }
}

/// The checkout's `HEAD` file for `dir`, walking up like git's discovery
/// does and following the `.git` file indirection used by worktrees and
/// submodules (`gitdir: <path>`). `None` when no git metadata is readable.
///
/// The watcher resolves this ONCE and then polls only the returned file:
/// walking every ancestor and stating each `.git` on every tick was the
/// footer's dominant idle wakeup cost.
#[doc(hidden)]
pub fn git_head_file(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    for ancestor in dir.ancestors() {
        let dot_git = ancestor.join(".git");
        let Ok(metadata) = std::fs::metadata(&dot_git) else {
            continue;
        };
        if metadata.is_dir() {
            return Some(dot_git.join("HEAD"));
        }
        if !metadata.is_file() {
            continue;
        }
        let Ok(contents) = std::fs::read_to_string(&dot_git) else {
            continue;
        };
        let Some(target) = contents.trim().strip_prefix("gitdir:") else {
            continue;
        };
        let target = target.trim();
        if target.is_empty() {
            continue;
        }
        let target = std::path::Path::new(target);
        let git_dir = if target.is_absolute() {
            target.to_path_buf()
        } else {
            ancestor.join(target)
        };
        return Some(git_dir.join("HEAD"));
    }
    None
}

/// Parse a git `HEAD` file into the footer's display text: an attached
/// `ref: refs/heads/<name>` yields the branch name, and a detached hex object
/// id yields "detached" — the same string the `git rev-parse --abbrev-ref`
/// fallback produced for a detached `HEAD`. `None` for any other shape, which
/// leaves the reader to the one-time `git` fallback.
#[doc(hidden)]
pub fn parse_git_head(contents: &str) -> Option<String> {
    let contents = contents.trim();
    if let Some(reference) = contents.strip_prefix("ref:") {
        let branch = reference.trim().strip_prefix("refs/heads/")?;
        return (!branch.is_empty()).then(|| footer_git_branch_text(branch));
    }
    // A detached HEAD records the commit id (SHA-1 or SHA-256).
    let detached =
        matches!(contents.len(), 40 | 64) && contents.bytes().all(|byte| byte.is_ascii_hexdigit());
    detached.then(|| footer_git_branch_text("HEAD"))
}

/// Read the branch display text straight from the checkout's `HEAD` file.
/// `None` means the direct read cannot answer (no checkout, unreadable file,
/// or a reference shape this reader does not resolve), so the caller may fall
/// back to `git`.
#[doc(hidden)]
pub fn read_git_head_branch(dir: &std::path::Path) -> Option<String> {
    let contents = std::fs::read_to_string(git_head_file(dir)?).ok()?;
    parse_git_head(&contents)
}

/// One git-branch watcher poll: read HEAD directly, and run the `git`
/// subprocess only when that cannot answer *and* no fallback result is cached.
/// `fallback` is `None` until the subprocess ran in the current unreadable
/// stretch, then `Some(result)` (the cached branch, or `None` for a
/// directory the subprocess could not resolve). A direct read clears the
/// cache, so a checkout that becomes readable later is picked up at once and
/// re-arms the one-shot fallback.
#[doc(hidden)]
pub fn git_branch_poll(
    dir: &std::path::Path,
    fallback: &mut Option<Option<String>>,
    git_fallback: &mut dyn FnMut() -> Option<String>,
) -> Option<String> {
    git_branch_poll_path(git_head_file(dir).as_deref(), fallback, git_fallback)
}

/// [`git_branch_poll`] over an already-resolved HEAD path. The watcher calls
/// this after resolving [`git_head_file`] once, so the per-tick work is one
/// `read_to_string` of a file it already knows.
#[doc(hidden)]
pub fn git_branch_poll_path(
    head: Option<&std::path::Path>,
    fallback: &mut Option<Option<String>>,
    git_fallback: &mut dyn FnMut() -> Option<String>,
) -> Option<String> {
    if let Some(branch) = head.and_then(read_git_head_file) {
        *fallback = None;
        return Some(branch);
    }
    match fallback {
        Some(cached) => cached.clone(),
        None => {
            let result = git_fallback();
            *fallback = Some(result.clone());
            result
        }
    }
}

/// Read and parse one resolved `HEAD` file (no ancestor walk, no `.git`
/// indirection resolution).
#[doc(hidden)]
pub fn read_git_head_file(path: &std::path::Path) -> Option<String> {
    let contents = std::fs::read_to_string(path).ok()?;
    parse_git_head(&contents)
}

/// How long the one-shot `git` fallback may run before it is killed. The
/// watcher polls HEAD every 5 s, so a wedged git (stalled network mount, an
/// index lock held by a helper, a credential prompt that outlived the null
/// stdin) must not park the poll thread for longer than one tick: it is
/// killed here and the next unreadable stretch tries again.
pub(crate) const GIT_BRANCH_FALLBACK_TIMEOUT: Duration = Duration::from_secs(2);

/// How often the bounded wait re-probes the child (a fraction of the
/// timeout, so the kill lands within one frame of the deadline).
const GIT_BRANCH_FALLBACK_PROBE_INTERVAL: Duration = Duration::from_millis(25);

/// One-shot `git rev-parse --abbrev-ref HEAD` fallback for setups the direct
/// HEAD read cannot resolve (bare repositories, unusual `GIT_DIR` layouts,
/// exotic refs). The watcher runs it at most once per unreadable stretch.
///
/// BOUNDED: the child is waited on with [`GIT_BRANCH_FALLBACK_TIMEOUT`] and
/// KILLED when it overruns (then reaped), so a git that never returns cannot
/// freeze the branch watcher forever. A timeout reports `None` — the same
/// answer a failed git invocation gives — so the fallback contract (and the
/// `detached` / no-branch display) is unchanged.
pub(crate) fn current_git_branch_via_git() -> Option<String> {
    git_rev_parse_branch(std::ffi::OsStr::new("git"), GIT_BRANCH_FALLBACK_TIMEOUT)
}

/// The bounded body of [`current_git_branch_via_git`], with the program and
/// budget injectable so the fake-git test can prove the kill.
fn git_rev_parse_branch(program: &std::ffi::OsStr, timeout: Duration) -> Option<String> {
    let mut child = std::process::Command::new(program)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        // Rust's default stdin is inherit (Node's spawn default is a pipe):
        // pin it null so a held-open host stdin never leaks into git.
        .stdin(std::process::Stdio::null())
        // `output()` used to capture both pipes; with `spawn` the defaults are
        // INHERIT, which would paint git's complaints over the TUI.
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                // Wedged: kill, reap, and report the same `None` a failed
                // invocation gives. The caller's cache keeps this to one probe
                // per unreadable stretch.
                let _ = child.kill();
                let _ = child.wait();
                pir_core::ext_diag!(
                    "[git] rev-parse did not finish within {:?}; killed it and kept the last known branch",
                    timeout
                );
                return None;
            }
            Ok(None) => std::thread::sleep(GIT_BRANCH_FALLBACK_PROBE_INTERVAL),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    // The child has exited, so the pipe reaches EOF: this read cannot block.
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!branch.is_empty()).then(|| footer_git_branch_text(&branch))
}

/// Whole seconds a retry countdown shows (upstream `CountdownTimer`:
/// `Math.ceil(timeoutMs / 1000)` then one decrement per second, i.e. the
/// ceiling of the remaining time).
pub fn retry_countdown_seconds(started: Instant, delay: Duration, now: Instant) -> u64 {
    let remaining = delay.saturating_sub(now.saturating_duration_since(started));
    let millis = remaining.as_millis().min(u128::from(u64::MAX)) as u64;
    millis.div_ceil(1000)
}

/// The upstream retry countdown text (status-indicator.ts:55-56):
/// `Retrying ({attempt}/{maxAttempts}) in {seconds}s... ({key} to cancel)`.
pub fn retry_status_text(
    attempt: u32,
    max_attempts: u32,
    seconds: u64,
    cancel_key: &str,
) -> String {
    format!("Retrying ({attempt}/{max_attempts}) in {seconds}s... ({cancel_key} to cancel)")
}

/// The working-indicator message for the current frame: the retry countdown
/// text while a retry wait runs (upstream swaps the `RetryStatusIndicator`
/// into the status slot), else `None` (the caller keeps its working message).
pub fn retry_countdown_message(countdown: Option<&RetryCountdown>, now: Instant) -> Option<String> {
    let countdown = countdown?;
    Some(retry_status_text(
        countdown.attempt,
        countdown.max_attempts,
        retry_countdown_seconds(countdown.started, countdown.delay, now),
        &countdown.cancel_key,
    ))
}

/// The status-line text shared by the working indicator and the running
/// background tool calls (`TOOL-BACKGROUND-SCOPE.md` §4): the compact
/// `bg: N` marker rides the SAME row — appended to the working message while
/// a run is active (`Working · bg: N`), shown on its own while the session is
/// otherwise idle (`bg: N`) — so background calls cost no frame-layout
/// change. `None` when nothing runs and the slot stays blank.
pub fn background_status_message(
    working: Option<String>,
    background_running: usize,
) -> Option<String> {
    match (working, background_running) {
        (Some(message), 0) => Some(message),
        (Some(message), count) => Some(format!("{message} · bg: {count}")),
        (None, count) if count > 0 => Some(format!("bg: {count}")),
        (None, _) => None,
    }
}

/// One-line completion notice for a background tool call. Kept short: the
/// full output already lands in the tool block, so this only tells the user
/// that the detached call settled.
pub fn background_finished_text(
    tool_name: &str,
    is_error: bool,
    duration_ms: Option<u64>,
) -> String {
    let elapsed = duration_ms.map(|millis| {
        if millis < 1_000 {
            format!("{millis}ms")
        } else {
            format!("{:.1}s", millis as f64 / 1_000.0)
        }
    });
    match (is_error, elapsed) {
        (false, Some(elapsed)) => format!("background {tool_name} finished in {elapsed}"),
        (false, None) => format!("background {tool_name} finished"),
        (true, Some(elapsed)) => format!("background {tool_name} failed after {elapsed}"),
        (true, None) => format!("background {tool_name} failed"),
    }
}

#[cfg(test)]
mod git_fallback_bounds_tests {
    use super::*;

    /// Write a fake `git` executable whose body is `body` (one shell/batch
    /// line per `\n`) and return its path.
    fn fake_git(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).expect("fake-git dir");
        #[cfg(windows)]
        {
            let path = dir.join(format!("{name}.bat"));
            // Batch files want CRLF line endings.
            std::fs::write(&path, body.replace('\n', "\r\n")).expect("write fake git");
            path
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join(format!("{name}.sh"));
            std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write fake git");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake git");
            path
        }
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pir-f25-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[cfg(windows)]
    const OK_BODY: &str = "@echo main\n";
    #[cfg(unix)]
    const OK_BODY: &str = "echo main\n";

    #[cfg(windows)]
    const DETACHED_BODY: &str = "@echo HEAD\n";
    #[cfg(unix)]
    const DETACHED_BODY: &str = "echo HEAD\n";

    #[cfg(windows)]
    const FAIL_BODY: &str = "@exit /b 3\n";
    #[cfg(unix)]
    const FAIL_BODY: &str = "exit 3\n";

    /// FIX-F25-3: a git that never returns is killed at the deadline and
    /// reports `None` (the same answer a failed invocation gives), so the
    /// watcher thread is never parked past its budget. The fake writes a
    /// marker only when it runs to completion: the marker being absent proves
    /// the child was killed rather than merely not awaited.
    #[test]
    fn a_wedged_git_is_killed_within_the_budget() {
        let dir = temp_dir("wedge");
        let marker = dir.join("finished.txt");
        #[cfg(windows)]
        let body = format!(
            "@ping -n 6 127.0.0.1 >nul\n@echo done> \"{}\"\n",
            marker.display()
        );
        #[cfg(unix)]
        let body = format!("sleep 5\ntouch \"{}\"\n", marker.display());
        let program = fake_git(&dir, "git-wedge", &body);

        let started = Instant::now();
        let result = git_rev_parse_branch(program.as_os_str(), Duration::from_millis(300));
        let elapsed = started.elapsed();
        assert_eq!(result, None, "a wedged git must report None, not a branch");
        assert!(
            elapsed < Duration::from_secs(2),
            "the fallback took {elapsed:?}; the budget did not bite"
        );
        // Give a surviving child time to reach the marker line.
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            !marker.exists(),
            "the killed child still ran to completion (marker written)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The bounded rewrite keeps the fallback's decode contract: a branch
    /// name, `detached` for a literal `HEAD`, `None` for a failing git, and
    /// `None` for a missing program (the spawn-failure arm).
    #[test]
    fn the_bounded_fallback_keeps_the_branch_contract() {
        let dir = temp_dir("contract");
        let ok = fake_git(&dir, "git-ok", OK_BODY);
        assert_eq!(
            git_rev_parse_branch(ok.as_os_str(), Duration::from_secs(5)).as_deref(),
            Some("main")
        );
        let detached = fake_git(&dir, "git-detached", DETACHED_BODY);
        assert_eq!(
            git_rev_parse_branch(detached.as_os_str(), Duration::from_secs(5)).as_deref(),
            Some("detached")
        );
        let failing = fake_git(&dir, "git-fail", FAIL_BODY);
        assert_eq!(
            git_rev_parse_branch(failing.as_os_str(), Duration::from_secs(5)),
            None
        );
        let missing = dir.join("no-such-git");
        assert_eq!(
            git_rev_parse_branch(missing.as_os_str(), Duration::from_secs(5)),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
