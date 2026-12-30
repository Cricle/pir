//! Session retention / garbage collection (P0-4).
//!
//! The session store is append-only and currently grows without bound: only
//! the manual single-session delete and the crash-log cap ever remove files.
//! This module adds a conservative, testable retention pass:
//!
//! - `maxAgeDays`: delete sessions whose mtime is older than the bound;
//! - `maxSessions`: keep at most N sessions per directory (newest first);
//! - `maxBytes`: keep the newest sessions until the byte budget is reached.
//!
//! The ACTIVE session is always retained, even when every bound is exceeded.
//! Files are only removed after proving they are real pi session files (a
//! valid header), and known sidecars (checkpoint directories, temp files,
//! lock files) are removed together with their transcript. The policy is
//! opt-in (`enabled: false` by default); the explicit `pir sessions prune`
//! command can apply it without persisting the opt-in.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::process_probe::process_is_alive;
/// Retention policy for persisted sessions. `enabled` only gates automatic
/// startup pruning; `pir sessions prune` can run a one-shot pass regardless.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionRetentionPolicy {
    pub enabled: bool,
    /// Delete sessions older than this many days.
    pub max_age_days: Option<u64>,
    /// Keep at most this many sessions per directory (the active session does
    /// not consume a deletable slot; it is always retained).
    pub max_sessions: Option<usize>,
    /// Keep the newest sessions until this many bytes are retained.
    pub max_bytes: Option<u64>,
}

impl Default for SessionRetentionPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            max_age_days: Some(30),
            max_sessions: Some(500),
            max_bytes: Some(2 * 1024 * 1024 * 1024),
        }
    }
}

impl SessionRetentionPolicy {
    /// A pass with no bounds configured is a no-op.
    pub fn is_noop(&self) -> bool {
        self.max_age_days.is_none() && self.max_sessions.is_none() && self.max_bytes.is_none()
    }
}

/// One candidate session file: a regular `*.jsonl` whose first parseable line
/// is a valid pi session header. Junk `.jsonl` files do not consume retention
/// quota (they are reported as diagnostics instead).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFileInfo {
    pub path: PathBuf,
    pub modified: SystemTime,
    pub bytes: u64,
}

/// A writer lock whose OWNER IS PROVABLY DEAD must be at least this old before
/// it is reclaimed. Liveness is decided by pid (see
/// [`session_lock_snapshot`]), never by this age alone: a live process that
/// idled for more than an hour still protects its transcript.
pub const SESSION_LOCK_STALE_AFTER: Duration = Duration::from_secs(60 * 60);

/// A session file modified less than this ago is treated as actively written
/// even when no lock exists (older writers, lock-acquisition failures).
pub const ACTIVE_WRITE_SAFETY_WINDOW: Duration = Duration::from_secs(60 * 60);

/// Sidecar lock path for a session transcript: `.<file-name>.jsonl.lock`.
pub fn session_lock_path(session_file: &Path) -> Option<PathBuf> {
    let name = session_file.file_name()?.to_str()?;
    let parent = session_file.parent().unwrap_or_else(|| Path::new("."));
    Some(parent.join(format!(".{name}.lock")))
}

/// Claim path for a session ID whose transcript file may not exist yet.
///
/// Transcript names embed a creation timestamp, so two processes that both
/// see "no file for this id" can pick two different names and each create a
/// file for the SAME session id. This lock is keyed on the id alone: whoever
/// creates it wins the right to materialize the first transcript; the loser
/// must fail instead of creating a second same-id file. Validation mirrors
/// [`assert_valid_session_id`](super::assert_valid_session_id) so the id
/// cannot escape the session directory.
pub fn session_id_lock_path(session_dir: &Path, session_id: &str) -> Option<PathBuf> {
    let valid = !session_id.is_empty()
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && session_id
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && session_id
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric());
    if !valid {
        return None;
    }
    Some(session_dir.join(format!(".session-{session_id}.lock")))
}

/// The pid recorded in a lock file, used only for the "session already in
/// use" diagnostic. A lock without a parseable owner yields `None`.
pub fn session_lock_owner_pid(lock: &Path) -> Option<u32> {
    std::fs::read_to_string(lock)
        .ok()
        .and_then(|content| parse_lock_owner(&content))
        .map(|owner| owner.pid)
}

/// Whether a lock's recorded owner is provably dead on THIS host.
///
/// Unlike [`session_lock_snapshot`]'s `Stale` state, this deliberately omits
/// the one-hour age window: a lock left behind by a normal TUI `/quit` or a
/// killed print has a dead PID immediately, and a subsequent writer must be
/// able to take the session over (A27 P0). A live/reused PID, a foreign host,
/// or an unparseable owner is never reported dead. Callers still re-read the
/// lock body before removing it.
pub fn session_lock_owner_is_provably_dead(lock: &Path) -> bool {
    std::fs::read_to_string(lock)
        .ok()
        .and_then(|content| parse_lock_owner(&content))
        .is_some_and(|owner| owner_is_provably_dead(&owner))
}

/// The liveness rule itself, shared by [`session_lock_owner_is_provably_dead`]
/// and [`reclaim_provably_dead_session_lock`] so both can never disagree.
fn owner_is_provably_dead(owner: &SessionLockOwner) -> bool {
    // A lock owned by THIS process is never stale: the in-process create-race
    // test deliberately holds a second writer claim while another thread
    // attempts the same id, and process-start-token probing must not treat
    // that thread as a dead/reused PID.
    if owner.pid == std::process::id() {
        return false;
    }
    if let Some(lock_host) = &owner.host {
        match current_host_id() {
            Some(local) if &local == lock_host => {}
            _ => return false,
        }
    }
    if !process_is_alive(owner.pid) {
        return true;
    }
    // A live pid whose start token differs is a reused pid: the lock's owner
    // is gone even though an unrelated process now carries its number.
    match (owner.start_token, process_start_token(owner.pid)) {
        (Some(expected), Some(actual)) => expected != actual,
        _ => false,
    }
}

/// Reclaim a lock whose owner is provably dead, regardless of its age.
///
/// The lock BODY is re-read right before removal: if another writer replaced
/// it in the meantime, the bytes differ and the lock is left alone. The old
/// fingerprint was `(len, mtime)`, which conflated two very different changes —
/// a benign `touch()` (every append/lock refresh bumps mtime, and NTFS mtime
/// granularity can put the bump inside this window) and a real ownership
/// transfer. A benign bump made the reclaim decline, so
/// `SessionWriterLock::acquire_at` returned `None` and the following
/// `ensure_exclusive_writer` reported the DEAD pid as "in use by another
/// process" (PIR-TUI-025). Comparing the body keeps the anti-steal guarantee —
/// a lock a different writer created is never removed — because a `touch()`
/// updates mtime only, never the content.
///
/// The unlink itself can still fail transiently: on Windows another process
/// holding the file without `FILE_SHARE_DELETE` (a scanner, indexer or
/// diagnostic reader) makes it a sharing violation. `false` is then the honest
/// answer; callers retry, and a dead owner is never turned into a refusal.
pub fn reclaim_provably_dead_session_lock(lock: &Path) -> bool {
    if session_lock_snapshot(lock).state == SessionLockState::Missing {
        return true;
    }
    let Some(first_body) = std::fs::read_to_string(lock).ok() else {
        // Present but unreadable: nothing can be attributed, never remove.
        return false;
    };
    let Some(first_owner) = parse_lock_owner(&first_body) else {
        // Present but unparseable: we cannot attribute it, so we never remove
        // it (the conservative `Live` rule for unparseable locks).
        return false;
    };
    if !owner_is_provably_dead(&first_owner) {
        return false;
    }
    match std::fs::read_to_string(lock) {
        Ok(current) if current == first_body => {}
        Ok(_) => return false,
        Err(_) => {
            // The file vanished (a peer reclaimer won): nothing left to
            // remove. Still present but unreadable is never removed.
            return std::fs::symlink_metadata(lock).is_err();
        }
    }
    match std::fs::remove_file(lock) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Test-only visibility hook: run the dead-owner reclaim on `lock`.
#[doc(hidden)]
pub fn __test_reclaim_provably_dead_session_lock(lock: &Path) -> bool {
    reclaim_provably_dead_session_lock(lock)
}

/// This machine's name, recorded in lock files so a lock written by a process
/// on another host is never probed via the local pid table (a foreign pid can
/// collide with an unrelated local process, or look dead). `None` when the
/// environment does not expose a stable name; callers then fall back to the
/// legacy same-host assumption.
pub fn current_host_id() -> Option<String> {
    let env_name = if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else {
        std::env::var("HOSTNAME").ok()
    };
    let name = env_name
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or({
            #[cfg(unix)]
            {
                std::fs::read_to_string("/proc/sys/kernel/hostname")
                    .ok()
                    .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            }
            #[cfg(not(unix))]
            {
                None
            }
        });
    name
}
/// The owner identity recorded in a writer lock. `host`/`start_token` are
/// optional so locks from older builds still parse; their absence only skips
/// the extra safeguards, never the pid probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLockOwner {
    pub pid: u32,
    pub host: Option<String>,
    pub start_token: Option<u64>,
}

/// Result of inspecting a writer lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLockState {
    /// No lock file (or it vanished while being inspected).
    Missing,
    /// A writer may still append: the pid is alive, the lock came from a
    /// different host, its mtime is young, or the owner cannot be determined.
    Live,
    /// The pid is provably dead on this host and the lock is older than
    /// [`SESSION_LOCK_STALE_AFTER`]. Safe to reclaim.
    Stale,
}

/// A lock inspection plus the `(len, mtime)` fingerprint used to make sure the
/// file did not change between the stale decision and its removal.
#[derive(Debug, Clone, Copy)]
pub struct SessionLockSnapshot {
    pub state: SessionLockState,
    pub len: u64,
    pub modified: Option<SystemTime>,
}

impl SessionLockSnapshot {
    fn missing() -> Self {
        Self {
            state: SessionLockState::Missing,
            len: 0,
            modified: None,
        }
    }

    fn live(len: u64, modified: Option<SystemTime>) -> Self {
        Self {
            state: SessionLockState::Live,
            len,
            modified,
        }
    }
}

fn parse_lock_owner(content: &str) -> Option<SessionLockOwner> {
    let mut pid = None;
    let mut host = None;
    let mut start_token = None;
    for line in content.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        match key.trim() {
            "pid" => pid = value.trim().parse::<u32>().ok(),
            "host" => {
                let value = value.trim();
                if !value.is_empty() {
                    host = Some(value.to_owned());
                }
            }
            "start" => start_token = value.trim().parse::<u64>().ok(),
            _ => {}
        }
    }
    Some(SessionLockOwner {
        pid: pid?,
        host,
        start_token,
    })
}

/// Inspect a writer lock. The decision deliberately errs toward `Live`:
/// unreadable/unparseable locks, foreign hosts, unknown platforms and future
/// mtimes all protect the transcript instead of exposing it to deletion.
pub fn session_lock_snapshot(lock: &Path) -> SessionLockSnapshot {
    // Distinguish "no lock" from "lock exists but cannot be inspected": the
    // latter must stay Live, never Missing (Missing would unblock deletion).
    let path_metadata = match std::fs::symlink_metadata(lock) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return SessionLockSnapshot::missing();
        }
        Err(_) => return SessionLockSnapshot::live(0, None),
    };
    if !path_metadata.is_file() {
        return SessionLockSnapshot::live(path_metadata.len(), path_metadata.modified().ok());
    }
    let Ok(file) = std::fs::File::open(lock) else {
        return SessionLockSnapshot::live(path_metadata.len(), path_metadata.modified().ok());
    };
    let metadata = file.metadata().unwrap_or(path_metadata);
    let modified = metadata.modified().ok();
    let mut content = String::new();
    if std::io::Read::read_to_string(&mut &file, &mut content).is_err() {
        return SessionLockSnapshot::live(metadata.len(), modified);
    }
    let Some(owner) = parse_lock_owner(&content) else {
        // No pid means we cannot prove the owner is dead: conservative live.
        return SessionLockSnapshot::live(metadata.len(), modified);
    };
    // A lock written on another machine cannot be probed through the local
    // pid table. Treat it as live until a local process can reclaim it.
    if let Some(lock_host) = &owner.host {
        match current_host_id() {
            Some(local) if &local == lock_host => {}
            _ => return SessionLockSnapshot::live(metadata.len(), modified),
        }
    }
    let alive = process_is_alive(owner.pid);
    let same_process = match (alive, owner.start_token, process_start_token(owner.pid)) {
        // A live pid whose start time differs is a REUSED pid: the lock's
        // owner is dead even though some unrelated process now has its pid.
        (true, Some(expected), Some(actual)) => expected == actual,
        (true, _, _) => true,
        (false, _, _) => false,
    };
    if same_process {
        return SessionLockSnapshot::live(metadata.len(), modified);
    }
    let old_enough = modified
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age >= SESSION_LOCK_STALE_AFTER);
    if old_enough {
        SessionLockSnapshot {
            state: SessionLockState::Stale,
            len: metadata.len(),
            modified,
        }
    } else {
        // Dead pid but a young lock: another process may be mid-acquisition
        // (or the filesystem clock is skewed). Leave it alone this pass.
        SessionLockSnapshot::live(metadata.len(), modified)
    }
}

/// Path of the short-lived claim file that serializes stale-lock reclamation
/// among writers. Kept next to (and named after) the lock so no process can
/// mistake it for a session.
fn session_lock_claim_path(lock: &Path) -> Option<PathBuf> {
    let name = lock.file_name()?.to_str()?;
    let parent = lock.parent().unwrap_or_else(|| Path::new("."));
    Some(parent.join(format!("{name}.reclaim")))
}

fn acquire_session_lock_claim(claim: &Path) -> bool {
    if let Some(parent) = claim.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(claim)
    {
        Ok(mut file) => {
            use std::io::Write as _;
            let _ = writeln!(file, "pid={}", std::process::id());
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            // A crashed reclaimer must not block reclamation forever.
            let stale_claim = std::fs::symlink_metadata(claim)
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age >= SESSION_LOCK_STALE_AFTER);
            if !stale_claim {
                return false;
            }
            let _ = std::fs::remove_file(claim);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(claim)
                .is_ok()
        }
        Err(_) => false,
    }
}

/// Reclaim a lock that [`session_lock_snapshot`] proved stale. Writers
/// serialize through a `create_new` claim file, then re-inspect the lock and
/// compare its `(len, mtime)` fingerprint before removing it, so a fresh lock
/// created in the meantime is never blindly deleted.
pub fn reclaim_stale_session_lock(lock: &Path) -> bool {
    let Some(claim) = session_lock_claim_path(lock) else {
        return false;
    };
    if !acquire_session_lock_claim(&claim) {
        return false;
    }
    let first = session_lock_snapshot(lock);
    let reclaimed = if first.state == SessionLockState::Stale {
        let second = session_lock_snapshot(lock);
        if second.state == SessionLockState::Stale
            && second.len == first.len
            && second.modified == first.modified
        {
            match std::fs::remove_file(lock) {
                Ok(()) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                Err(_) => false,
            }
        } else {
            false
        }
    } else {
        false
    };
    let _ = std::fs::remove_file(&claim);
    reclaimed
}

/// Platform start token used to detect pid reuse.
///
/// Delegates to [`crate::process_probe::process_start_token`] rather than
/// repeating the probe: the two used to be copies, and the copy is why macOS
/// (no `/proc`) silently degraded to pid-only identity in *both* places. One
/// implementation means a platform fix lands everywhere it is used, and it is
/// shared with the `jobs` supervisor without depending on that feature.
pub fn process_start_token(pid: u32) -> Option<u64> {
    crate::process_probe::process_start_token(pid)
}

/// Why a session is scheduled for deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PruneReason {
    Expired,
    OverMaxSessions,
    OverMaxBytes,
}

impl PruneReason {
    pub fn as_str(self) -> &'static str {
        match self {
            PruneReason::Expired => "expired",
            PruneReason::OverMaxSessions => "over-max-sessions",
            PruneReason::OverMaxBytes => "over-max-bytes",
        }
    }
}

/// One planned deletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedPrune {
    pub path: PathBuf,
    pub bytes: u64,
    pub reason: PruneReason,
    /// File mtime at scan time (re-checked before deletion).
    pub modified: Option<SystemTime>,
}

/// Deterministic retention decision before any filesystem mutation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrunePlan {
    pub remove: Vec<PlannedPrune>,
    pub kept: usize,
}

/// Result of an executed prune pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneReport {
    pub removed: Vec<PlannedPrune>,
    pub kept: usize,
    pub bytes_freed: u64,
    /// Files skipped because a writer lock or the safety window marked them
    /// as actively written (cross-process protection).
    #[serde(default)]
    pub skipped_active: usize,
    /// Per-file failures (unreadable/non-session files are never deleted).
    #[serde(default)]
    pub errors: Vec<String>,
    /// Informational lines: files deliberately left out of the retention
    /// budget (junk `.jsonl`, task transcripts, skipped durable task stores).
    /// These are NOT failures; they used to be folded into `errors`, which
    /// made a healthy store look broken in `--json` output and exit-status
    /// checks. Additive so existing JSON consumers keep parsing.
    #[serde(default)]
    pub notices: Vec<String>,
}

impl PruneReport {
    pub fn merge(&mut self, other: PruneReport) {
        self.removed.extend(other.removed);
        self.kept += other.kept;
        self.bytes_freed = self.bytes_freed.saturating_add(other.bytes_freed);
        self.skipped_active += other.skipped_active;
        self.errors.extend(other.errors);
        self.notices.extend(other.notices);
    }
}

/// Name of the pointer file a durable task store drops next to its transcript.
const TASK_SESSION_POINTER: &str = ".task-session-path";

/// Marker file every durable task store carries (`TaskStoreLock::acquire`).
const TASK_STORE_LOCK: &str = ".task.lock";

/// Marker file the durable JSONL store creates in its root (`MAIN_FILE`).
const TASK_STORE_MAIN: &str = "main.jsonl";

/// Resolve a durable task's transcript pointer the way its writer meant it.
///
/// `pointer` is the `.task-session-path` file itself. The stored value may be
/// absolute (what `pir task` writes) or relative; a relative value is resolved
/// against the POINTER'S DIRECTORY, not the process cwd, because that is the
/// only base that survives a cwd change between runs. Returns `None` when the
/// pointer is absent/unreadable/empty.
pub fn task_pointer_target(pointer: &Path) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(pointer).ok()?;
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    let candidate = PathBuf::from(value);
    if candidate.is_absolute() {
        Some(lexical_normalize(&candidate))
    } else {
        let parent = pointer.parent().unwrap_or_else(|| Path::new("."));
        Some(lexical_normalize(&parent.join(candidate)))
    }
}

fn normalized(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .map(|resolved| strip_verbatim(&resolved))
        .unwrap_or_else(|_| lexical_normalize(path))
}

/// `canonicalize` on Windows yields `\\?\C:\...` verbatim prefixes while a
/// hand-built path does not; comparing the two spellings directly would claim
/// two names for one file are different.
#[cfg(windows)]
fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        // Keep UNC (`\\?\UNC\server\share`) as a normal UNC path.
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

#[cfg(not(windows))]
fn strip_verbatim(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Whether two path spellings name the same file.
///
/// Canonicalization resolves symlinks/`..`/short names when the file exists;
/// the lexical fallback still compares component-by-component (and folds case
/// on Windows) so a path that does not exist yet is not mistaken for a
/// different file just because of spelling.
pub fn same_path(left: &Path, right: &Path) -> bool {
    let left = normalized(left);
    let right = normalized(right);
    if left == right {
        return true;
    }
    let key = |component: Component<'_>| {
        let text = component.as_os_str().to_string_lossy().into_owned();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    let left_parts: Vec<String> = left.components().map(key).collect();
    let right_parts: Vec<String> = right.components().map(key).collect();
    left_parts == right_parts
}

/// A session transcript owned by a durable task: exactly the path named by
/// the legacy `.task-session-path` pointer or one of the per-task
/// `.task-session-path.<id>` pointers. The check is deliberately path-scoped:
/// a sibling session in the same directory is still a normal retention
/// candidate. Directory-level protection for durable stores lives in
/// [`is_durable_task_store_root`] (`prune_session_dir` / the recursive walk).
fn task_pointer_targets(dir: &Path) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    if let Some(target) = task_pointer_target(&dir.join(TASK_SESSION_POINTER)) {
        targets.push(target);
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return targets;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&format!("{TASK_SESSION_POINTER}.")) {
            if let Some(target) = task_pointer_target(&entry.path()) {
                targets.push(target);
            }
        }
    }
    targets
}

fn is_task_transcript(path: &Path, targets: &[PathBuf]) -> bool {
    targets.iter().any(|target| same_path(target, path))
}

/// Whether a directory is a durable task store rather than a session
/// directory. Recognised ONLY by the structural markers a durable store
/// always writes: `TaskStoreLock`'s `.task.lock` and the JSONL store's
/// `main.jsonl`. The `.task-session-path` pointer is deliberately NOT a store
/// marker: it is a path-scope declaration for one transcript (see
/// [`is_task_transcript`]), and treating it as "the whole directory is a
/// store" would stop retention from pruning the ordinary sessions next to it.
///
/// Public so a dry-run planner (which must not call the executing prune) can
/// make the same decision and never disagree with the real pass.
pub fn is_durable_task_store_root(dir: &Path) -> bool {
    dir.join(TASK_STORE_LOCK).is_file() || dir.join(TASK_STORE_MAIN).is_file()
}

fn is_active(path: &Path, active: Option<&Path>) -> bool {
    active.is_some_and(|active| same_path(path, active))
}

/// Scan one directory for valid session candidates. A `.jsonl` file only
/// counts when its first parseable line is a pi session header; junk files are
/// returned separately as diagnostics so they never consume `maxSessions` /
/// `maxBytes` quota. Symlinks are followed for metadata but non-files
/// (FIFOs/devices/dirs) are rejected.
pub fn scan_session_files(dir: &Path) -> Vec<SessionFileInfo> {
    scan_session_files_with_notices(dir).0
}

/// [`scan_session_files`] plus informational notice lines for every `.jsonl`
/// deliberately left out of the retention budget (junk, task transcripts).
pub fn scan_session_files_with_notices(dir: &Path) -> (Vec<SessionFileInfo>, Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (Vec::new(), Vec::new());
    };
    let mut notices = Vec::new();
    // Resolve the directory's task pointers ONCE. A store with many transcripts
    // must not re-read every pointer file for every candidate.
    let task_targets = task_pointer_targets(dir);
    let mut files: Vec<SessionFileInfo> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
                return None;
            }
            // `symlink_metadata`, not `metadata`: a symlink is NOT a session
            // file. The executing pass already refuses one (it re-stats with
            // `symlink_metadata` and requires `is_file`), so following the link
            // here let a symlink consume retention quota it could never free —
            // and the session that got pushed out of the budget was a real one.
            //
            // Not covered by a test: creating a file symlink needs a privilege
            // Windows CI does not have, so the only hosts that can exercise it
            // are the ones that skip the fixture.
            let metadata = path.symlink_metadata().ok()?;
            if !metadata.is_file() {
                return None;
            }
            // A2-02: only real sessions participate in retention budgeting.
            if is_task_transcript(&path, &task_targets) {
                notices.push(format!(
                    "ignoring task transcript (owned by {TASK_SESSION_POINTER}): {}",
                    path.display()
                ));
                return None;
            }
            if super::read_session_header_for_discovery(&path).is_none() {
                notices.push(format!(
                    "ignoring non-session file (not counted by retention): {}",
                    path.display()
                ));
                return None;
            }
            Some(SessionFileInfo {
                path,
                modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                bytes: metadata.len(),
            })
        })
        .collect();
    files.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    (files, notices)
}

/// Compute a retention plan. Pure: no filesystem mutation, so every boundary
/// (age, count, bytes, active protection) is directly testable.
pub fn plan_session_prune(
    mut files: Vec<SessionFileInfo>,
    policy: &SessionRetentionPolicy,
    now: SystemTime,
    active: Option<&Path>,
) -> PrunePlan {
    // Newest first; ties are path-stable so the plan is deterministic.
    files.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });

    let active_present = files.iter().any(|file| is_active(&file.path, active));
    let mut remove: Vec<PlannedPrune> = Vec::new();
    let mut kept: Vec<&SessionFileInfo> = Vec::new();

    // 1. Age. The active session is exempt.
    for file in &files {
        if is_active(&file.path, active) {
            kept.push(file);
            continue;
        }
        let expired = policy.max_age_days.is_some_and(|days| {
            now.duration_since(file.modified).unwrap_or(Duration::ZERO)
                > Duration::from_secs(days.saturating_mul(86_400))
        });
        if expired {
            remove.push(PlannedPrune {
                path: file.path.clone(),
                bytes: file.bytes,
                reason: PruneReason::Expired,
                modified: Some(file.modified),
            });
        } else {
            kept.push(file);
        }
    }

    // 2. Count. `kept` is newest-first; the active session reserves its slot
    // even when it sorts beyond `max_sessions`.
    if let Some(max_sessions) = policy.max_sessions {
        let mut count = usize::from(active_present);
        let mut survivors: Vec<&SessionFileInfo> = Vec::with_capacity(kept.len());
        for file in kept {
            if is_active(&file.path, active) {
                survivors.push(file);
                continue;
            }
            if count >= max_sessions {
                remove.push(PlannedPrune {
                    path: file.path.clone(),
                    bytes: file.bytes,
                    reason: PruneReason::OverMaxSessions,
                    modified: Some(file.modified),
                });
            } else {
                count += 1;
                survivors.push(file);
            }
        }
        kept = survivors;
    }

    // 3. Bytes. Newest-first accumulation; the active session is retained and
    // its bytes count against the budget.
    if let Some(max_bytes) = policy.max_bytes {
        let mut bytes = kept
            .iter()
            .filter(|file| is_active(&file.path, active))
            .map(|file| file.bytes)
            .sum::<u64>();
        let mut survivors: Vec<&SessionFileInfo> = Vec::with_capacity(kept.len());
        for file in kept {
            if is_active(&file.path, active) {
                survivors.push(file);
                continue;
            }
            if bytes.saturating_add(file.bytes) > max_bytes {
                remove.push(PlannedPrune {
                    path: file.path.clone(),
                    bytes: file.bytes,
                    reason: PruneReason::OverMaxBytes,
                    modified: Some(file.modified),
                });
            } else {
                bytes = bytes.saturating_add(file.bytes);
                survivors.push(file);
            }
        }
        kept = survivors;
    }

    PrunePlan {
        remove,
        kept: kept.len(),
    }
}

/// Why the executing pass would refuse one planned deletion right now.
///
/// Each variant maps to a `continue` in [`execute_plan`]; the dry run has to
/// make the same decisions or it promises deletions the real pass will not
/// perform (PIR-BIN-126).
enum PlannedSkip {
    /// A live writer lock, or a file inside the active-write safety window.
    Active,
    /// The candidate is no longer a regular file (or vanished).
    Gone,
    /// The header no longer parses as a session.
    NotASession(String),
}

/// Whether the executing pass would delete this candidate right now.
///
/// This is the per-file half of [`execute_plan`]'s loop, extracted so the dry
/// run cannot drift from it: the header re-read, the live-lock check, and the
/// second stat with the safety window are exactly the protections a real pass
/// applies, and a dry run that skipped them reported `pruned 2` for sessions
/// the real pass then kept (PIR-BIN-126).
fn planned_deletion_skip(entry: &PlannedPrune) -> Option<PlannedSkip> {
    if super::read_session_header_for_discovery(&entry.path).is_none() {
        return Some(PlannedSkip::NotASession(entry.path.display().to_string()));
    }
    let lock_path = session_lock_path(&entry.path);
    if lock_path
        .as_deref()
        .is_some_and(|lock| session_lock_snapshot(lock).state == SessionLockState::Live)
    {
        return Some(PlannedSkip::Active);
    }
    let metadata = match std::fs::symlink_metadata(&entry.path) {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => return Some(PlannedSkip::Gone),
    };
    let recently_written = metadata
        .modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age < ACTIVE_WRITE_SAFETY_WINDOW);
    let changed_since_scan = metadata.len() != entry.bytes
        || entry
            .modified
            .is_some_and(|scan_modified| metadata.modified().ok() != Some(scan_modified));
    if recently_written || changed_since_scan {
        return Some(PlannedSkip::Active);
    }
    None
}

/// Plan a prune pass WITHOUT deleting anything, reporting exactly what a real
/// pass would do right now.
///
/// The plan itself ([`plan_session_prune`]) is pure retention arithmetic. What
/// decides whether a planned file is actually unlinked is [`execute_plan`]'s
/// per-file re-check, which is why the dry run must run the same predicates:
/// a `pruned N` that the real pass turns into `pruned 0` is a false promise,
/// and the reverse hides work the caller is about to do. `bytes_freed` is the
/// sum of the candidates that survive those checks, so `--dry-run` and the
/// real pass report the same number for the same directory.
///
/// `errors`/`notices` keep the executing pass's shape: a refused non-session
/// file is an error, and every scanned-but-ignored file is a notice.
pub fn plan_session_prune_report(
    dir: &Path,
    policy: &SessionRetentionPolicy,
    active: Option<&Path>,
) -> PruneReport {
    if is_durable_task_store_root(dir) {
        let mut report = PruneReport::default();
        report.notices.push(format!(
            "skipping durable task store (not a session directory): {}",
            dir.display()
        ));
        return report;
    }
    let (files, notices) = scan_session_files_with_notices(dir);
    let plan = plan_session_prune(files, policy, SystemTime::now(), active);
    let mut report = PruneReport {
        kept: plan.kept,
        ..PruneReport::default()
    };
    for entry in plan.remove {
        if is_active(&entry.path, active) {
            // Defense in depth, exactly as `execute_plan` does it.
            report.kept += 1;
            continue;
        }
        match planned_deletion_skip(&entry) {
            None => {
                report.bytes_freed = report.bytes_freed.saturating_add(entry.bytes);
                report.removed.push(entry);
            }
            Some(PlannedSkip::Active) => {
                report.skipped_active += 1;
                report.kept += 1;
            }
            Some(PlannedSkip::Gone) => report.kept += 1,
            Some(PlannedSkip::NotASession(path)) => report
                .errors
                .push(format!("refusing to prune non-session file: {path}")),
        }
    }
    report.notices.extend(notices);
    report
}

/// Known sidecars stored next to a session transcript. Keep this list in one
/// place so retention and the checkpoint store cannot drift.
///
/// The `.checks.json` / `.lane.json` / `.attempts.json` names are the mode
/// plugin's per-session sidecars (`DECLARED_CHECKS_SUFFIX`,
/// `LANE_SIDECAR_SUFFIX`, `ATTEMPTS_SIDECAR_SUFFIX` in
/// `plugins::builtin::mode`); the same names are written by `pir task`'s
/// planned-check writer. They are named after the transcript, so a pruned
/// transcript must take them with it or they leak forever.
pub fn session_sidecar_paths(path: &Path) -> Vec<PathBuf> {
    let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
        return Vec::new();
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut paths = vec![
        parent.join(format!("{name}.checkpoints")),
        parent.join(format!("{name}.tmp")),
        parent.join(format!("{name}.bak")),
        parent.join(format!("{name}.mode.json")),
        parent.join(format!("{name}.checks.json")),
        parent.join(format!("{name}.lane.json")),
        parent.join(format!("{name}.attempts.json")),
        parent.join(format!("{name}.plan.json")),
        parent.join(format!("{name}.foreman.jsonl")),
        parent.join(format!("{name}.foreman.jsonl.1")),
        parent.join(format!("{name}.agents.jsonl")),
    ];
    if let Some(lock) = session_lock_path(path) {
        paths.push(lock);
    }
    paths
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || metadata.is_file() {
        std::fs::remove_file(path)
    } else if metadata.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Execute a prune pass over one session directory.
///
/// A durable task store is refused outright: its `main.jsonl`/`ids.jsonl` are
/// durable log files (not sessions) and its transcripts must survive so
/// `pir task --task-id` can resume. `--session-dir` can point anywhere, so the
/// guard belongs here and not only in the recursive walk.
pub fn prune_session_dir(
    dir: &Path,
    policy: &SessionRetentionPolicy,
    active: Option<&Path>,
) -> PruneReport {
    if is_durable_task_store_root(dir) {
        let mut report = PruneReport::default();
        report.notices.push(format!(
            "skipping durable task store (not a session directory): {}",
            dir.display()
        ));
        return report;
    }
    let (files, notices) = scan_session_files_with_notices(dir);
    let plan = plan_session_prune(files, policy, SystemTime::now(), active);
    let mut report = execute_plan(plan, active);
    // Ignored files are informational only: they never consume quota and were
    // not deleted, so they belong in `notices`, not `errors`.
    report.notices.extend(notices);
    report
}

fn execute_plan(plan: PrunePlan, active: Option<&Path>) -> PruneReport {
    let mut report = PruneReport {
        kept: plan.kept,
        ..PruneReport::default()
    };
    for entry in plan.remove {
        if is_active(&entry.path, active) {
            // Defense in depth: the planner already protects it.
            report.kept += 1;
            continue;
        }
        // The shared predicate covers the header re-read, the live writer
        // lock and the second stat with the safety window. `--dry-run` calls
        // the same function, so the two passes cannot disagree about what is
        // deletable right now (PIR-BIN-126).
        let lock_path = session_lock_path(&entry.path);
        match planned_deletion_skip(&entry) {
            None => {}
            Some(PlannedSkip::NotASession(path)) => {
                report
                    .errors
                    .push(format!("refusing to prune non-session file: {path}"));
                continue;
            }
            Some(PlannedSkip::Active) => {
                report.skipped_active += 1;
                report.kept += 1;
                continue;
            }
            Some(PlannedSkip::Gone) => {
                report.kept += 1;
                continue;
            }
        }
        // Final live-lock re-check immediately before the unlink. A writer
        // that opened the session after the checks above (including the
        // lock-free window between scan and this point) has created its lock
        // by now, so the prune observes it and skips. Residual window: a
        // writer that creates its lock after this snapshot but before
        // `remove_file` below can still lose the race (no atomic
        // unlink-if-lock-absent primitive exists here); it is reduced to a
        // few syscalls and relies on the lock touch (a writer's own lock is
        // refreshed at least every `LOCK_REFRESH_INTERVAL`, so a lock that is
        // already there is young) plus the 1h session-mtime safety window.
        if lock_path
            .as_deref()
            .is_some_and(|lock| session_lock_snapshot(lock).state == SessionLockState::Live)
        {
            report.skipped_active += 1;
            report.kept += 1;
            continue;
        }
        match std::fs::remove_file(&entry.path) {
            Ok(()) => {
                report.bytes_freed = report.bytes_freed.saturating_add(entry.bytes);
                for sidecar in session_sidecar_paths(&entry.path) {
                    // Never delete a lock a writer acquired while the
                    // transcript was being removed: a third process could
                    // then believe the (now missing) transcript is unheld.
                    if lock_path.as_deref() == Some(sidecar.as_path())
                        && matches!(
                            session_lock_snapshot(&sidecar).state,
                            SessionLockState::Live
                        )
                    {
                        report.errors.push(format!(
                            "removed {} but kept a live writer lock: {}",
                            entry.path.display(),
                            sidecar.display()
                        ));
                        continue;
                    }
                    if sidecar.exists() {
                        if let Err(error) = remove_path(&sidecar) {
                            report.errors.push(format!(
                                "removed {} but could not remove sidecar {}: {error}",
                                entry.path.display(),
                                sidecar.display()
                            ));
                        }
                    }
                }
                report.removed.push(entry);
            }
            Err(error) => report.errors.push(format!(
                "failed to remove {}: {error}",
                entry.path.display()
            )),
        }
    }
    report
}

/// Recursively prune a sessions ROOT (`<agent-dir>/sessions`) or a single
/// per-cwd directory. Only directories containing `*.jsonl` files are
/// visited; symlinked directories are not followed.
pub fn prune_sessions_root(
    root: &Path,
    policy: &SessionRetentionPolicy,
    active: Option<&Path>,
) -> PruneReport {
    let mut report = PruneReport::default();
    prune_dir_recursive(root, policy, active, &mut report, 0);
    report
}

/// Resolve the recursion root for a `--all` prune.
///
/// `--all` means "every project directory under the sessions root", and the
/// only root this process can vouch for is `<agent-dir>/sessions`
/// ([`super::sessions_dir`]). The configured session directory can come from
/// `--session-dir`, an environment override, or settings and may point at
/// any directory, so its PARENT must never be used as a recursion root:
/// that would delete unrelated `*.jsonl` files next to a custom directory.
///
/// Returns `sessions_root` when `session_dir` is that root or lies below it;
/// otherwise returns a message telling the caller to use a directory-level
/// prune instead. Pure path logic over already-resolved inputs, so the
/// decision is testable without touching the process environment.
pub fn resolve_all_prune_root(
    session_dir: &Path,
    sessions_root: &Path,
) -> std::result::Result<PathBuf, String> {
    let session_dir = lexical_normalize(session_dir);
    let sessions_root = lexical_normalize(sessions_root);
    if path_within(&session_dir, &sessions_root) {
        Ok(sessions_root)
    } else {
        Err(format!(
            "refusing `sessions prune --all`: {} is outside the sessions root {}; \
             run a directory-level prune (`pir sessions prune` without `--all`) instead",
            session_dir.display(),
            sessions_root.display()
        ))
    }
}

/// Resolve `.` / `..` components lexically (no filesystem access).
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if out.as_os_str().is_empty() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Component-wise prefix test (case-insensitive on Windows, where the
/// filesystem is).
fn path_within(candidate: &Path, root: &Path) -> bool {
    let key = |component: Component<'_>| {
        let text = component.as_os_str().to_string_lossy().into_owned();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    let root_parts: Vec<String> = root.components().map(key).collect();
    if root_parts.is_empty() {
        return false;
    }
    let candidate_parts: Vec<String> = candidate.components().map(key).collect();
    candidate_parts.len() >= root_parts.len()
        && root_parts
            .iter()
            .zip(candidate_parts.iter())
            .all(|(root, candidate)| root == candidate)
}

fn prune_dir_recursive(
    dir: &Path,
    policy: &SessionRetentionPolicy,
    active: Option<&Path>,
    report: &mut PruneReport,
    depth: usize,
) {
    if depth > 8 {
        report.errors.push(format!(
            "session tree deeper than 8 levels at {}; stopped",
            dir.display()
        ));
        return;
    }
    // A durable task store is not a session directory: its `main.jsonl` /
    // `ids.jsonl` are the durable log, and its `*.jsonl` transcripts are owned
    // by `.task-session-path`. Recursing into it would (at best) spam notices
    // and (at worst) mistake a task transcript for a prunable session. The
    // `active` transcript is protected elsewhere, but a store has no session
    // semantics at all, so skip it wholesale.
    if is_durable_task_store_root(dir) {
        report.notices.push(format!(
            "skipping durable task store (not a session directory): {}",
            dir.display()
        ));
        return;
    }
    report.merge(prune_session_dir(dir, policy, active));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            prune_dir_recursive(&path, policy, active, report, depth + 1);
        }
    }
}

/// Human-readable one-line summary used by the CLI.
pub fn format_prune_report(report: &PruneReport) -> String {
    let mut out = format!(
        "pruned {} session(s), kept {}, skipped {} active, freed {} bytes",
        report.removed.len(),
        report.kept,
        report.skipped_active,
        report.bytes_freed
    );
    for entry in &report.removed {
        out.push_str(&format!(
            "\n  removed {} ({}, {} bytes)",
            entry.path.display(),
            entry.reason.as_str(),
            entry.bytes
        ));
    }
    for error in &report.errors {
        out.push_str(&format!("\n  warning: {error}"));
    }
    for notice in &report.notices {
        out.push_str(&format!("\n  note: {notice}"));
    }
    out
}
