use super::*;

// ---------------------------------------------------------------------------
// Per-invocation output channel
// ---------------------------------------------------------------------------

/// Prefix of the per-invocation output files (see [`OutputChannel`]).
pub(in crate::coding_agent::tools) const OUTPUT_FILE_PREFIX: &str = "pir-pool-out-";

/// Cap on the UNREAD BACKLOG of one per-invocation output-channel file: the
/// bytes the shell wrote that one drain pass has not consumed yet. It bounds
/// how far a fast writer may run ahead of the reader — never the command.
///
/// Crossing it is a throughput event, not a failure: the 20 ms size probe
/// drains immediately and the bytes stream into the capture, which keeps only
/// its rolling window in memory and spills the evicted prefix to the
/// full-output file (`ShellCapture` + `tools/spill.rs`). A command that prints
/// more therefore runs to completion and is reported exactly like the per-call
/// path: real exit code, retained tail, truncation footer, spill path (or the
/// honest `fullOutputError` once the spill file hits its own 64 MiB cap). The
/// old contract — kill the member tree and report "Command terminated without
/// an exit code" — turned a successful `cat big.log` into a failure on the
/// default path.
///
/// The cap can be *observed*, not enforced: the member writes the file and
/// the pool is a reader, so a probe sees past-cap state one tick late; there
/// is no portable way to bound the writer itself without also capping the
/// files the user's own command writes (a process-wide `RLIMIT_FSIZE` would
/// do exactly that).
pub(in crate::coding_agent::tools) const OUTPUT_FILE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// How often the pooled-call wait loop probes the channel file's size while a
/// command runs.
///
/// This ticker does ONE `metadata` call and nothing else, so it can afford to
/// run far faster than the read drains (which also validate the private
/// directory and copy bytes). A backlog past [`OUTPUT_FILE_MAX_BYTES`] makes
/// this tick drain on the spot instead of waiting for the 100 ms update tick,
/// which is what keeps a fast writer's file from growing without bound.
pub(in crate::coding_agent::tools) const OUTPUT_CAP_POLL_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(20);

/// Prefix of the per-process private channel directory (see
/// [`channel_directory`]).
pub(in crate::coding_agent::tools) const CHANNEL_DIR_PREFIX: &str = "pir-pool-";

/// Age cap for the opportunistic cleanup of output files that could not be
/// removed at call end (a background writer still holding them on Windows).
/// One file serves one command, so a day is far past any legitimate use; the
/// generous window also keeps a concurrent sweep from reaping the channel of
/// a long-running command in another process.
pub(in crate::coding_agent::tools) const OUTPUT_FILE_MAX_AGE: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);

/// Minimum spacing between output-file cleanup scans: the common scan only
/// visits this process's registered channel files, not the temp directory.
pub(in crate::coding_agent::tools) const OUTPUT_FILE_SWEEP_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(10 * 60);

/// Spacing between full temp-directory scans for orphaned private channel
/// directories left by dead processes. The fallback is deliberately rare: the
/// temp directory can hold thousands of unrelated entries, and a live process
/// still owns its own directory.
pub(in crate::coding_agent::tools) const ORPHAN_OUTPUT_SWEEP_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(6 * 60 * 60);

/// Process-unique sequence for output-file names (the UUID suffix makes them
/// unguessable even by a same-user process; the sequence keeps concurrent
/// runs within one process distinct).
pub(in crate::coding_agent::tools) static OUTPUT_FILE_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The throttle for [`sweep_output_files`].
pub(in crate::coding_agent::tools) static LAST_OUTPUT_SWEEP: OnceLock<
    Mutex<Option<std::time::Instant>>,
> = OnceLock::new();

/// Throttle for the full temp-directory orphan scan (separate from the common
/// registry sweep).
pub(in crate::coding_agent::tools) static LAST_ORPHAN_OUTPUT_SWEEP: OnceLock<
    Mutex<Option<std::time::Instant>>,
> = OnceLock::new();

/// One channel file this process created. `live` stays true while an
/// [`OutputChannel`] owns the file, so the common sweep can never reap a file
/// that a call may still read. Entries are removed on successful drop or when
/// the file no longer exists.
pub(in crate::coding_agent::tools) struct OwnedOutputFile {
    pub(in crate::coding_agent::tools) path: PathBuf,
    pub(in crate::coding_agent::tools) live: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Absolute paths of channel files this process created (see
/// [`sweep_owned_output_files`]). A crashed process cannot leave entries here,
/// which is why the rare directory fallback still exists.
pub(in crate::coding_agent::tools) static OWNED_OUTPUT_FILES: OnceLock<
    Mutex<Vec<OwnedOutputFile>>,
> = OnceLock::new();

/// The path of the process's private channel directory
/// (`%TEMP%/pir-pool-<pid>-<start-token>-<random>`), once per [`ShellPool`].
/// On a platform without a start-token probe it falls back to the legacy
/// `pir-pool-<pid>-<random>` shape. The *path* is stable; whether it currently
/// holds a valid private directory is re-validated on every use (see
/// [`channel_directory`]), because the last drop of a call removes it and an
/// attacker may occupy it in that window.
///
/// The directory state is per pool rather than a process static: production
/// has exactly one global pool (`global()`), so the effective layout is
/// unchanged, while a test pool can point at its own path without racing
/// every other pool in the same test binary.
pub(in crate::coding_agent::tools) struct ChannelDir {
    pub(in crate::coding_agent::tools) path: PathBuf,
    /// Serializes "ensure directory exists + create channel" against "unlink
    /// channel + maybe remove the directory", so the pool's last channel can
    /// remove the directory without racing a concurrent create.
    pub(in crate::coding_agent::tools) lifecycle: Mutex<()>,
    /// Channel files currently open for this directory.
    pub(in crate::coding_agent::tools) live: std::sync::atomic::AtomicUsize,
    /// How many times this directory's path was refused as suspicious. Only
    /// observability (one warn is logged; see
    /// [`log_channel_directory_rejection`]), plus the integration test's
    /// evidence that a suspicious path is rejected rather than adopted.
    pub(in crate::coding_agent::tools) rejections: std::sync::atomic::AtomicU64,
}

impl ChannelDir {
    pub(in crate::coding_agent::tools) fn process_default() -> Self {
        let pid = std::process::id();
        let path = match crate::process_probe::process_start_token(pid) {
            Some(start_token) => std::env::temp_dir().join(format!(
                "{CHANNEL_DIR_PREFIX}{pid}-{start_token}-{}",
                uuid::Uuid::new_v4().simple()
            )),
            None => std::env::temp_dir().join(format!(
                "{CHANNEL_DIR_PREFIX}{pid}-{}",
                uuid::Uuid::new_v4().simple()
            )),
        };
        Self::at(path)
    }

    pub(in crate::coding_agent::tools) fn at(path: PathBuf) -> Self {
        Self {
            path,
            lifecycle: Mutex::new(()),
            live: std::sync::atomic::AtomicUsize::new(0),
            rejections: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

/// The one global pool's channel directory (lazily built with the process
/// default path); separate pools (tests) own their own.
pub(in crate::coding_agent::tools) static GLOBAL_CHANNEL_DIR: OnceLock<Arc<ChannelDir>> =
    OnceLock::new();

pub(in crate::coding_agent::tools) fn global_channel_dir() -> Arc<ChannelDir> {
    Arc::clone(GLOBAL_CHANNEL_DIR.get_or_init(|| Arc::new(ChannelDir::process_default())))
}

/// Test seam: create a directory with the *product* private security shape at
/// `path` (Unix `0o300`, Windows protected DACL). `false` when the platform
/// API fails (e.g. the path exists).
#[doc(hidden)]
pub fn create_channel_probe_for_tests(path: &Path) -> bool {
    platform_dir::create_private(path).is_ok()
}

/// Test seam: the same validation [`channel_directory`] applies before using
/// (and before every drain of) a channel directory.
#[doc(hidden)]
pub fn validate_channel_directory_for_tests(path: &Path) -> bool {
    channel_directory_state(path) == ChannelDirState::Intact
}

/// The private directory every channel file lives in:
/// `%TEMP%/pir-pool-<pid>-<start-token>-<random>` (or the legacy
/// `<pid>-<random>` shape when the platform has no start-token probe).
///
/// CL16 proved that channel files living directly in `%TEMP%` are
/// **enumerable**: a background writer left by call N could glob
/// `$TEMP/pir-pool-out-*` and append into call N+1's live channel file —
/// cross-invocation (and cross-process) output spoofing. The directory closes
/// the enumeration, not the name entropy, and is created once per pool:
///
/// * **Unix**: mode `0o300` (write + execute, no read). `readdir` fails for
///   every unprivileged user, including this process; the pool addresses each
///   channel by its exact known path and never lists the directory, and both
///   `unlink` and the shell's `>` open on an existing file need only
///   write+execute on the directory plus the file's own 0600.
/// * **Windows**: an explicit, `SE_DACL_PROTECTED` DACL with a deny-list ACE
///   for `Everyone` (list only, not inherited to children) and an inheritable
///   allow ACE for the current user. Traverse, add-file, write-data and
///   delete stay granted; listing through `DIR`/`FindFirstFile` is denied to
///   the shell. Channel files are created by the pool before the shell starts
///   and passed to the redirect by full path.
///
/// `None` (creation failed, or an existing path failed validation) makes
/// [`OutputChannel::create`] return `None`, which falls back to the
/// pre-channel behavior — the member's stdout — rather than ever putting a
/// channel file back into the shared temp directory.
///
/// The directory is created once per pool; [`OutputChannel`]'s drop removes
/// it with the pool's last channel (guarded by [`ChannelDir::lifecycle`]), and
/// [`OutputChannel::create`] recreates it on the next call.
///
/// **Never adopts an existing path.** A path that already exists is not used
/// on the strength of `exists()`: it may be a leftover from the last drop's
/// window, a directory (or a junction) pre-created by a same-user attacker who
/// learned the name, or a real channel directory whose ACL was subverted. Each
/// such path is validated by [`platform_dir::validate_private`] — a real
/// directory (no reparse point on Windows), owned by the current user, with
/// the expected protected DACL (deny `Everyone` list, before any allow ACE) or
/// Unix mode `0o300` — and a failure rejects the whole pool channel for this
/// call: the path is neither deleted nor reused, one diagnostic is logged, and
/// the caller falls back to member-stdout capture.
pub(in crate::coding_agent::tools) fn channel_directory(dir: &ChannelDir) -> Option<PathBuf> {
    let path = dir.path.clone();
    // Re-run the full validation on every use, not just the first: a previous
    // call's drop may have removed the directory, and a path that appears in
    // that window (the last drop's removal and this re-create) is rejected
    // exactly like a pre-existing path — never adopted. Creation is
    // "fail if it appeared meanwhile" (`CreateDirectoryW` /
    // `create_dir` are non-recursive and fail on an existing path), so an
    // attacker cannot slip a directory in between a probe and the create.
    ensure_channel_directory(dir, &path).then_some(path)
}

/// Ensure `path` is the validated private directory for `dir`: create it when
/// absent (atomic "fail if it appeared meanwhile" creation), validate it when
/// it exists, and never adopt a path that does not prove it is ours.
pub(in crate::coding_agent::tools) fn ensure_channel_directory(
    dir: &ChannelDir,
    path: &Path,
) -> bool {
    match platform_dir::create_private(path) {
        Ok(()) => {
            // Freshly created by us with the explicit security descriptor /
            // mode; validate anyway so create and adopt share one predicate
            // (and a silently degraded create still fails closed).
            if channel_directory_state(path) == ChannelDirState::Intact {
                return true;
            }
            reject_channel_directory(dir, path, "newly created directory failed validation");
            false
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            // Never trust the name: this may be our own directory recreated
            // after a drop, or an attacker's path that appeared first.
            if channel_directory_state(path) == ChannelDirState::Intact {
                return true;
            }
            reject_channel_directory(
                dir,
                path,
                "existing path is not the private channel directory (type/owner/mode/ACL)",
            );
            false
        }
        Err(error) => {
            reject_channel_directory(dir, path, "private channel directory could not be created");
            tracing::debug!(
                target: "pir::shell_pool",
                path = %path.display(),
                %error,
                "shell pool: private channel directory creation failed; \
                 falling back to member stdout capture"
            );
            false
        }
    }
}

/// Record and (once per process) log a refusal. The path is deliberately
/// neither deleted nor reused: a suspicious directory may belong to an
/// attacker, and deleting it would be an unrequested side effect; leaving it
/// means the next call re-validates and refuses again.
pub(in crate::coding_agent::tools) fn reject_channel_directory(
    dir: &ChannelDir,
    path: &Path,
    reason: &'static str,
) {
    dir.rejections
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    log_channel_directory_rejection(path, reason);
}

/// One diagnostic per process for a rejected channel directory: the fallback
/// is per call, but a log flood from a persistent condition is not useful.
pub(in crate::coding_agent::tools) fn log_channel_directory_rejection(
    path: &Path,
    reason: &'static str,
) {
    static LOGGED: OnceLock<()> = OnceLock::new();
    LOGGED.get_or_init(|| {
        tracing::warn!(
            target: "pir::shell_pool",
            path = %path.display(),
            reason,
            "shell pool: refusing a suspicious private channel directory; \
             not using or deleting it, falling back to member stdout capture"
        );
    });
}

/// The outcome of one channel-directory validation.
///
/// The old predicate was a fail-closed `bool`, so a vanished directory (a temp
/// cleaner, `rmdir`, the age sweep of a dead peer) and a transient Win32 error
/// (`GetFileSecurityW`'s size/fetch TOCTOU tripping over an AV/EDR handle) were
/// indistinguishable from real tampering: the call was killed and its exit code
/// lost. The state separates the three decisions:
///
/// * [`Intact`](Self::Intact) — the only state that permits reading;
/// * [`Vanished`](Self::Vanished) — the path is gone. **Not** tampering: the
///   channel file's already-open handle still reads this call's bytes, so the
///   caller keeps the call alive and recreates the directory;
/// * [`Changed`](Self::Changed) — the path exists but no longer proves it is
///   the private channel directory (type/owner/DACL/mode): fail closed;
/// * [`Transient`](Self::Transient) — a platform probe failed in a way that may
///   pass on a retry; [`channel_directory_state`] retries once and reports a
///   still-transient probe as [`Changed`](Self::Changed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::coding_agent::tools) enum ChannelDirState {
    Intact,
    Vanished,
    Changed,
    Transient,
}

impl ChannelDirState {
    /// Test seam label (see [`channel_directory_state_for_tests`]).
    #[doc(hidden)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Intact => "intact",
            Self::Vanished => "vanished",
            Self::Changed => "changed",
            Self::Transient => "transient",
        }
    }
}

/// Validate (do not create) a channel directory before a drain, retrying a
/// transient probe failure **once** (the size/fetch pair in
/// `GetFileSecurityW` is a known TOCTOU: an AV/EDR scan or a concurrent handle
/// can make the second call fail). A probe that is still transient after the
/// retry is reported as [`ChannelDirState::Changed`] — the caller fails closed
/// rather than trusting bytes it cannot attribute.
pub(in crate::coding_agent::tools) fn channel_directory_state(path: &Path) -> ChannelDirState {
    with_transient_retry(|| platform_dir::validate_private(path))
}

/// The one-retry rule, separated so the logic is testable without injecting a
/// Win32 failure (inline tests are forbidden in `src/`).
fn with_transient_retry(mut probe: impl FnMut() -> ChannelDirState) -> ChannelDirState {
    match probe() {
        ChannelDirState::Transient => match probe() {
            ChannelDirState::Transient => ChannelDirState::Changed,
            other => other,
        },
        other => other,
    }
}

/// Test seam: classify `path` with the production retry rule.
#[doc(hidden)]
pub fn channel_directory_state_for_tests(path: &Path) -> &'static str {
    channel_directory_state(path).label()
}

/// Test seam: run the one-retry rule over a scripted probe sequence
/// (`0` = intact, `1` = vanished, `2` = changed, `3` = transient) and return
/// the label of the result. The script is consumed one entry per probe call;
/// an exhausted script repeats its last entry.
#[doc(hidden)]
pub fn channel_state_with_retry_for_tests(script: &[u8]) -> &'static str {
    let mut index = 0usize;
    let state = with_transient_retry(|| {
        let code = script
            .get(index)
            .or_else(|| script.last())
            .copied()
            .unwrap_or(3);
        index += 1;
        match code {
            0 => ChannelDirState::Intact,
            1 => ChannelDirState::Vanished,
            2 => ChannelDirState::Changed,
            _ => ChannelDirState::Transient,
        }
    });
    state.label()
}

/// Validate (do not create) a channel directory before a drain. `false` means
/// the directory no longer proves it is the private channel directory
/// (removed, replaced, re-ACLed, re-moded): the caller must fail closed
/// instead of trusting the captured bytes.
pub(in crate::coding_agent::tools) fn channel_directory_is_intact(path: &Path) -> bool {
    channel_directory_state(path) == ChannelDirState::Intact
}

// ---------------------------------------------------------------------------
// Private channel directory, per platform
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod platform_dir {
    //! Unix private directory: mode 0300 (write+execute, no read).

    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::path::Path;

    /// Create the directory with a mode that allows `unlink`/create and
    /// traversal but no listing (`0300`).
    pub(super) fn create_private(path: &Path) -> std::io::Result<()> {
        std::fs::DirBuilder::new().mode(0o300).create(path)?;
        // The mode above is subject to the umask; force it so a restrictive
        // umask can never leave the directory readable (or hidden from us).
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o300))
    }

    /// Whether `path` is exactly the private channel directory this process
    /// would have created: a real directory (not a symlink — `symlink_metadata`
    /// does not follow it), owned by the effective user, with mode `0o300`.
    ///
    /// Used before adopting an existing path and before every drain. A same-uid
    /// owner can still `chmod` it (see the module docs' residual-risk note);
    /// this check makes that tampering *detected* on the next call/drain.
    pub(super) fn validate_private(path: &Path) -> super::ChannelDirState {
        // `geteuid` has no safe `std` wrapper; this is the function's small
        // unsafe boundary.
        #![allow(unsafe_code)]

        use super::ChannelDirState;

        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            // A vanished directory is not tampering (a cleaner or an outside
            // `rmdir` removed it); every other error is retried once.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return ChannelDirState::Vanished;
            }
            Err(_) => return ChannelDirState::Transient,
        };
        if !metadata.is_dir() {
            return ChannelDirState::Changed;
        }
        if metadata.mode() & 0o777 != 0o300 {
            return ChannelDirState::Changed;
        }
        // SAFETY: `geteuid` takes no arguments and dereferences no memory; it
        // returns this process's effective uid, which is the value compared.
        if metadata.uid() == unsafe { libc::geteuid() } {
            ChannelDirState::Intact
        } else {
            ChannelDirState::Changed
        }
    }

    /// Restore owner read+execute so the age sweep's `remove_dir_all` can
    /// enumerate (and delete) an expired directory.
    pub(in crate::coding_agent::tools::shell_pool) fn make_owner_removable(path: &Path) -> bool {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).is_ok()
    }
}

#[cfg(windows)]
mod platform_dir {
    //! Windows private directory: an explicit DACL that denies listing to
    //! `Everyone` while keeping traverse/add-file/write/delete for the
    //! current user.
    //!
    //! The deny-list ACE is evaluated before every allow ACE, so it binds the
    //! owner (this process) as well: the pool must never enumerate the
    //! directory, only address channels by full path. Two deliberate choices:
    //! * the DACL is `SE_DACL_PROTECTED`, so inheritable ACEs from the temp
    //!   directory (`Users`/`Authenticated Users`) are not merged in;
    //! * the allow ACE is inheritable, so channel files created inside get
    //!   current-user-only access without a second security descriptor.
    //!
    //! Any failure to build/apply the DACL fails directory creation, and the
    //! caller falls back to stdout capture instead of a shared-temp file.

    // The safe `std::fs` API cannot carry a security descriptor, so this
    // module is an `unsafe` boundary, exactly like `tools/spill.rs`.
    #![allow(unsafe_code)]

    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HANDLE, PSID,
    };
    use windows_sys::Win32::Security::{
        AddAccessAllowedAceEx, AddAccessDeniedAceEx, CreateWellKnownSid, EqualSid, GetAce,
        GetAclInformation, GetFileSecurityW, GetLengthSid, GetSecurityDescriptorControl,
        GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, GetTokenInformation, InitializeAcl,
        InitializeSecurityDescriptor, SetFileSecurityW, SetSecurityDescriptorControl,
        SetSecurityDescriptorDacl, TokenUser, WinWorldSid, ACCESS_ALLOWED_ACE, ACCESS_DENIED_ACE,
        ACE_FLAGS, ACL, ACL_REVISION, ACL_REVISION_DS, ACL_SIZE_INFORMATION, CONTAINER_INHERIT_ACE,
        DACL_SECURITY_INFORMATION, INHERITED_ACE, INHERIT_ONLY_ACE, NO_INHERITANCE,
        OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        SECURITY_DESCRIPTOR, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, GetFileAttributesW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_LIST_DIRECTORY, INVALID_FILE_ATTRIBUTES,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// `SECURITY_MAX_SID_SIZE` from winnt.h (not exported by windows-sys
    /// 0.52); a SID never exceeds it.
    const MAX_SID_BYTES: usize = 68;

    /// One ACE to add: a SID, the access mask, whether it denies, and the
    /// inheritance flags. `NO_INHERITANCE` means "this object only"; the
    /// `OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE` combination means "this
    /// object and its children" — the directory itself needs an access grant
    /// too (`remove_dir`, create/unlink of children), not just the files
    /// inside it.
    struct Entry<'a> {
        sid: &'a Sid,
        mask: u32,
        deny: bool,
        flags: ACE_FLAGS,
    }

    pub(super) fn create_private(path: &Path) -> std::io::Result<()> {
        let user = Sid::current_user().ok_or_else(|| acl_error("current-user SID unavailable"))?;
        let world = Sid::world().ok_or_else(|| acl_error("Everyone SID unavailable"))?;
        let mut acl = Acl::new(&[
            // Deny listing to everyone (the owner included — the pool never
            // lists). The deny is not inherited, so channel files inside stay
            // fully usable.
            Entry {
                sid: &world,
                mask: FILE_LIST_DIRECTORY,
                deny: true,
                flags: NO_INHERITANCE,
            },
            // The owner keeps full access ON the directory (create/unlink,
            // delete) and the same access is inherited by channel files.
            Entry {
                sid: &user,
                mask: FILE_ALL_ACCESS,
                deny: false,
                flags: OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
            },
        ])
        .ok_or_else(|| acl_error("channel-directory ACL could not be built"))?;
        let descriptor = Descriptor::new(&mut acl, true)
            .ok_or_else(|| acl_error("channel-directory descriptor failed"))?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.pointer,
            bInheritHandle: 0,
        };
        let wide = wide(path);
        // SAFETY: `wide` is NUL-terminated and outlives the call; `attributes`
        // points at a live SECURITY_DESCRIPTOR whose DACL (`acl`) outlives the
        // call as well.
        if unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Whether `path` is a private channel directory this process created:
    ///
    /// * a real directory — `GetFileAttributesW` reports
    ///   `FILE_ATTRIBUTE_DIRECTORY` and **not** `FILE_ATTRIBUTE_REPARSE_POINT`
    ///   (a junction/symlink to somewhere listable is rejected outright);
    /// * owned by the current user's SID;
    /// * a `SE_DACL_PROTECTED` DACL whose **first** ACE is
    ///   `Everyone: DENY FILE_LIST_DIRECTORY` and which contains no
    ///   `INHERITED_ACE` (no ACE merged in from the temp directory later).
    ///
    /// Every step fails closed: an API error is `false`, never "assume fine".
    /// This is the predicate for adopting an existing path and for re-checking
    /// the directory before each drain; see [`super::channel_directory`].
    pub(super) fn validate_private(path: &Path) -> super::ChannelDirState {
        use super::ChannelDirState;

        // 1. Type + reparse-point check, without following a link.
        // SAFETY: the wide-string temporary is NUL-terminated and lives until
        // the end of this statement, so its pointer is valid for the call.
        let attributes = unsafe { GetFileAttributesW(wide(path).as_ptr()) };
        let probe_error = std::io::Error::last_os_error();
        if attributes == INVALID_FILE_ATTRIBUTES {
            // `GetLastError` is not reliable on this failure shape: a path
            // whose directory was just removed (delete-pending, or behind a
            // filesystem filter) can come back INVALID with the last error
            // still 0, which the classifier would read as transient and then
            // fail closed as `changed`. `symlink_metadata` maps a missing
            // path to NotFound reliably and leaves the Win32 classification
            // to decide everything else (a real probe error keeps its retry).
            return match std::fs::symlink_metadata(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    ChannelDirState::Vanished
                }
                _ => classify_probe_error(&probe_error),
            };
        }
        if attributes & FILE_ATTRIBUTE_DIRECTORY == 0
            || attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            // A file or a junction where the directory belongs is tampering,
            // not a transient probe failure.
            return ChannelDirState::Changed;
        }
        // 2. Owner + DACL, in two calls (size query, then fetch). A failure in
        //    either call is classified from the Win32 error: a missing path is
        //    `Vanished` (a cleaner, not tampering), anything else is
        //    `Transient` and gets one retry in `channel_directory_state`.
        let requested = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let mut needed: u32 = 0;
        // SAFETY: a null descriptor with length 0 asks only for the required
        // size; the documented failure fills `needed`.
        unsafe {
            GetFileSecurityW(
                wide(path).as_ptr(),
                requested,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
        }
        if needed == 0 {
            return classify_probe_error(&std::io::Error::last_os_error());
        }
        let mut storage = vec![0u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
        // SAFETY: the buffer is at least `needed` bytes and 8-byte aligned.
        if unsafe {
            GetFileSecurityW(
                wide(path).as_ptr(),
                requested,
                storage.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return classify_probe_error(&std::io::Error::last_os_error());
        }
        let descriptor: PSECURITY_DESCRIPTOR = storage.as_mut_ptr().cast();
        // SAFETY: `descriptor` points at the self-relative descriptor the
        // successful call just filled; every accessor below reads from it.
        let (owner, dacl, control) = unsafe {
            let mut owner: PSID = std::ptr::null_mut();
            let mut owner_defaulted: i32 = 0;
            if GetSecurityDescriptorOwner(descriptor, &mut owner, &mut owner_defaulted) == 0 {
                return ChannelDirState::Transient;
            }
            let mut present: i32 = 0;
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut dacl_defaulted: i32 = 0;
            if GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut dacl_defaulted)
                == 0
                || present == 0
                || dacl.is_null()
            {
                // A descriptor we cannot read is a probe failure, not evidence
                // of a missing DACL (which would be `Changed`): one retry.
                return ChannelDirState::Transient;
            }
            let mut control: u16 = 0;
            let mut revision: u32 = 0;
            if GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) == 0 {
                return ChannelDirState::Transient;
            }
            (owner, dacl, control)
        };
        if control & SE_DACL_PROTECTED == 0 {
            // Inheritance was re-enabled: an ACE could have been merged in.
            return ChannelDirState::Changed;
        }
        // 3. Owner is this user.
        let Some((user, world)) = expected_sids() else {
            // The token lookup failing is environmental; retry once.
            return ChannelDirState::Transient;
        };
        // SAFETY: both pointers are valid SIDs (one from the descriptor, one
        // from the cached current token).
        if unsafe { EqualSid(owner, user.pointer()) } == 0 {
            return ChannelDirState::Changed;
        }
        // 4. The deny-listing ACE is first and nothing inherited is present.
        // SAFETY: `dacl` points into `storage`, which outlives this block.
        unsafe { acl_is_private(dacl, world) }
    }

    /// Classify a Win32 failure: a missing path is a vanished directory (a
    /// temp cleaner, an outside `rmdir`), everything else is a possibly
    /// transient probe failure. Neither is tampering.
    fn classify_probe_error(error: &std::io::Error) -> super::ChannelDirState {
        use super::ChannelDirState;

        match error.raw_os_error() {
            Some(code)
                if code == ERROR_FILE_NOT_FOUND as i32 || code == ERROR_PATH_NOT_FOUND as i32 =>
            {
                ChannelDirState::Vanished
            }
            _ => ChannelDirState::Transient,
        }
    }

    /// The expected ACE layout, in order: `Everyone: DENY FILE_LIST_DIRECTORY`
    /// before every allow ACE, no inherited ACEs, at least one allow ACE.
    ///
    /// # Safety
    ///
    /// `dacl` must point at a valid, initialized `ACL` (from a security
    /// descriptor the caller owns).
    /// # Safety
    ///
    /// `dacl` must point at a live, self-relative ACL whose ACEs stay valid
    /// for the duration of the call; `world` must be a valid SID.
    unsafe fn acl_is_private(dacl: *const ACL, world: &Sid) -> super::ChannelDirState {
        use super::ChannelDirState;

        let mut info: ACL_SIZE_INFORMATION = std::mem::zeroed();
        if GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            windows_sys::Win32::Security::AclSizeInformation,
        ) == 0
        {
            // Reading our own fetched descriptor failed: probe failure.
            return ChannelDirState::Transient;
        }
        let revision = u32::from((*dacl).AclRevision);
        if revision != ACL_REVISION && revision != ACL_REVISION_DS {
            return ChannelDirState::Changed;
        }
        let mut saw_allow = false;
        let mut saw_deny = false;
        for index in 0..info.AceCount {
            let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
            if GetAce(dacl, index, &mut ace) == 0 || ace.is_null() {
                return ChannelDirState::Transient;
            }
            let bytes = ace.cast::<u8>();
            // The ACE header is `{u8 type; u8 flags; u16 size}`; read it
            // unaligned rather than as a struct reference, because an
            // ACE of a shorter/different shape must not become a reference to
            // a larger type.
            let ace_type = std::ptr::read_unaligned(bytes);
            let ace_flags = std::ptr::read_unaligned(bytes.add(1));
            let ace_size = u32::from(std::ptr::read_unaligned(bytes.add(2).cast::<u16>()));
            if ace_flags & INHERITED_ACE as u8 != 0 {
                return ChannelDirState::Changed;
            }
            match ace_type {
                // `ACCESS_DENIED_ACE_TYPE`: header (4) + mask (4) + SID (≥ 8).
                1 => {
                    if ace_size < 16 {
                        return ChannelDirState::Changed;
                    }
                    let mask = std::ptr::read_unaligned(bytes.add(4).cast::<u32>());
                    let sid: PSID = bytes.add(8).cast();
                    // The deny must be the FIRST ACE (before any allow, so no
                    // earlier grant can win) and must bind Everyone.
                    if index != 0
                        || mask & FILE_LIST_DIRECTORY == 0
                        || ace_flags & INHERIT_ONLY_ACE as u8 != 0
                        || EqualSid(sid, world.pointer()) == 0
                    {
                        return ChannelDirState::Changed;
                    }
                    saw_deny = true;
                }
                // `ACCESS_ALLOWED_ACE_TYPE`.
                0 => saw_allow = true,
                // Object/callback/audit/label ACEs are never part of our DACL.
                _ => return ChannelDirState::Changed,
            }
        }
        // Both halves are required: a directory whose deny ACE was removed
        // (the same-user owner can do this) is no longer private even though
        // its allow ACE still lets this process write into it.
        if saw_deny && saw_allow {
            ChannelDirState::Intact
        } else {
            ChannelDirState::Changed
        }
    }

    /// The current user and `Everyone` SIDs, resolved once per process
    /// (`validate_private` runs on every channel drain, so the token lookup
    /// and well-known-SID construction must not repeat).
    fn expected_sids() -> Option<(&'static Sid, &'static Sid)> {
        static SIDS: OnceLock<Option<(Sid, Sid)>> = OnceLock::new();
        SIDS.get_or_init(|| Some((Sid::current_user()?, Sid::world()?)))
            .as_ref()
            .map(|(user, world)| (user, world))
    }

    /// A DACL-construction failure as an `io::Error` (never `AlreadyExists`,
    /// so the caller's concurrent-create tolerance cannot swallow it).
    fn acl_error(message: &str) -> std::io::Error {
        std::io::Error::other(message)
    }

    /// Rewrite the DACL to a plain owner-only allow shape, which also lifts
    /// the deny-list ACE: `remove_dir_all` must enumerate the directory.
    /// The owner always holds implicit WRITE_DAC, so this succeeds for
    /// expired directories left by a dead process of the same user.
    pub(in crate::coding_agent::tools::shell_pool) fn make_owner_removable(path: &Path) -> bool {
        let Some(user) = Sid::current_user() else {
            return false;
        };
        let Some(mut acl) = Acl::new(&[Entry {
            sid: &user,
            mask: FILE_ALL_ACCESS,
            deny: false,
            flags: OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
        }]) else {
            return false;
        };
        let Some(descriptor) = Descriptor::new(&mut acl, false) else {
            return false;
        };
        let wide = wide(path);
        // SAFETY: `wide` is NUL-terminated; `descriptor` (and the ACL it
        // points at) outlive the call.
        unsafe {
            SetFileSecurityW(wide.as_ptr(), DACL_SECURITY_INFORMATION, descriptor.pointer) != 0
        }
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// A SID in 8-byte-aligned storage (the ACL entry APIs require a
    /// 4-byte-aligned SID).
    struct Sid {
        storage: Vec<u64>,
        offset: usize,
        length: usize,
    }

    impl Sid {
        fn current_user() -> Option<Self> {
            // SAFETY: `GetCurrentProcess` returns a pseudo-handle that is
            // always valid and must not be closed.
            let process = unsafe { GetCurrentProcess() };
            let mut token: HANDLE = 0;
            // SAFETY: `token` is a live out-parameter; TOKEN_QUERY is the
            // minimal access the lookup needs.
            let opened = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) };
            if opened == 0 {
                return None;
            }
            let sid = Self::from_token(token);
            // SAFETY: the handle was opened above and is still owned here.
            unsafe {
                CloseHandle(token);
            }
            sid
        }

        fn from_token(token: HANDLE) -> Option<Self> {
            let mut needed: u32 = 0;
            // SAFETY: a null buffer with length 0 asks only for the required
            // size; the documented failure still fills `needed`.
            unsafe {
                GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            }
            if needed == 0 {
                return None;
            }
            let mut storage = vec![0u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
            // SAFETY: the buffer is at least `needed` bytes and 8-byte aligned.
            let filled = unsafe {
                GetTokenInformation(
                    token,
                    TokenUser,
                    storage.as_mut_ptr().cast(),
                    needed,
                    &mut needed,
                )
            };
            if filled == 0 {
                return None;
            }
            // SAFETY: the call succeeded, so the buffer starts with a
            // TOKEN_USER whose SID lives inside the same allocation.
            let user = unsafe { &*(storage.as_ptr().cast::<TOKEN_USER>()) };
            Self::from_sid_pointer(user.User.Sid, storage)
        }

        /// The `Everyone` (World) well-known SID.
        fn world() -> Option<Self> {
            let mut storage = vec![0u64; MAX_SID_BYTES.div_ceil(std::mem::size_of::<u64>())];
            let mut size = MAX_SID_BYTES as u32;
            // SAFETY: the buffer is `MAX_SID_BYTES` bytes and 8-byte aligned;
            // a NULL domain SID asks for the well-known SID itself.
            let created = unsafe {
                CreateWellKnownSid(
                    WinWorldSid,
                    std::ptr::null_mut(),
                    storage.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            if created == 0 {
                return None;
            }
            let length = usize::try_from(size).ok()?;
            if length == 0 || length > storage.len() * std::mem::size_of::<u64>() {
                return None;
            }
            Some(Self {
                storage,
                offset: 0,
                length,
            })
        }

        fn from_sid_pointer(sid: PSID, storage: Vec<u64>) -> Option<Self> {
            // SAFETY: `sid` points into `storage` (a live token/well-known
            // buffer), so it is a valid SID.
            let length = unsafe { GetLengthSid(sid) } as usize;
            if length == 0 || length > storage.len() * std::mem::size_of::<u64>() {
                return None;
            }
            // SAFETY: the SID occupies `length` bytes inside `storage`.
            let offset = unsafe { (sid as *const u8).offset_from(storage.as_ptr().cast()) };
            let start = usize::try_from(offset).ok()?;
            if start + length > storage.len() * std::mem::size_of::<u64>() {
                return None;
            }
            Some(Self {
                storage,
                offset: start,
                length,
            })
        }

        fn pointer(&self) -> PSID {
            // The SID starts `offset` bytes into the buffer, after the
            // TOKEN_USER header, when one is present.
            self.storage.as_ptr().cast::<u8>().wrapping_add(self.offset) as PSID
        }
    }

    /// An `ACL` holding the given entries, in 8-byte-aligned storage.
    struct Acl {
        storage: Vec<u64>,
        pointer: *mut ACL,
        size: u32,
    }

    impl Acl {
        fn new(entries: &[Entry<'_>]) -> Option<Self> {
            // `ACL` header + one ACE per entry. `SidStart` (u32) overlaps the
            // first four bytes of the SID, hence the subtraction.
            let ace_overhead =
                std::mem::size_of::<ACCESS_ALLOWED_ACE>() - std::mem::size_of::<u32>();
            let deny_overhead =
                std::mem::size_of::<ACCESS_DENIED_ACE>() - std::mem::size_of::<u32>();
            let size = std::mem::size_of::<ACL>()
                + entries
                    .iter()
                    .map(|entry| {
                        let overhead = if entry.deny {
                            deny_overhead
                        } else {
                            ace_overhead
                        };
                        overhead + entry.sid.length
                    })
                    .sum::<usize>();
            let storage = vec![0u64; size.div_ceil(std::mem::size_of::<u64>())];
            let mut acl = Self {
                storage,
                pointer: std::ptr::null_mut(),
                size: u32::try_from(size).ok()?,
            };
            acl.pointer = acl.storage.as_mut_ptr().cast();
            // SAFETY: the buffer is 8-byte aligned and at least `size` bytes;
            // `ACL_REVISION` is the required revision for a plain file ACL.
            if unsafe { InitializeAcl(acl.pointer, acl.size, ACL_REVISION) } == 0 {
                return None;
            }
            for entry in entries {
                // `NO_INHERITANCE` = this object only; `OI|CI` = this object
                // and children (the ACE applies to the directory itself AND
                // is inherited by the channel files).
                let flags = entry.flags;
                // The derive ACEs copy the SID into the ACL, so the SID only
                // has to stay alive for the duration of this call.
                //
                // SAFETY: `acl.pointer` points into `acl.storage` (kept alive
                // by `acl`) and `size` reserves every entry; the SID pointer
                // is valid and 4-byte aligned.
                let added = unsafe {
                    if entry.deny {
                        AddAccessDeniedAceEx(
                            acl.pointer,
                            ACL_REVISION,
                            flags,
                            entry.mask,
                            entry.sid.pointer(),
                        )
                    } else {
                        AddAccessAllowedAceEx(
                            acl.pointer,
                            ACL_REVISION,
                            flags,
                            entry.mask,
                            entry.sid.pointer(),
                        )
                    }
                };
                if added == 0 {
                    return None;
                }
            }
            Some(acl)
        }
    }

    struct Descriptor {
        // Held only to own the memory `pointer` points into.
        _storage: Box<SECURITY_DESCRIPTOR>,
        pointer: *mut core::ffi::c_void,
    }

    impl Descriptor {
        fn new(acl: &mut Acl, protected: bool) -> Option<Self> {
            // SAFETY: `SECURITY_DESCRIPTOR` is plain old data; all-zero is a
            // valid value and `InitializeSecurityDescriptor` initializes it
            // before any read.
            let mut storage: Box<SECURITY_DESCRIPTOR> = Box::new(unsafe { std::mem::zeroed() });
            let pointer: *mut core::ffi::c_void =
                (&mut *storage as *mut SECURITY_DESCRIPTOR).cast();
            // SAFETY: `storage` is a live, aligned SECURITY_DESCRIPTOR;
            // revision 1 is `SECURITY_DESCRIPTOR_REVISION`.
            if unsafe { InitializeSecurityDescriptor(pointer, 1) } == 0 {
                return None;
            }
            // SAFETY: `acl.pointer` points into `acl.storage`, which outlives
            // this descriptor (the caller keeps both alive together); the
            // descriptor only stores the pointer.
            if unsafe { SetSecurityDescriptorDacl(pointer, 1, acl.pointer, 0) } == 0 {
                return None;
            }
            if protected {
                // SAFETY: `storage` is a live, absolute SECURITY_DESCRIPTOR
                // whose DACL was just set; the control bits being changed
                // exist on it.
                if unsafe {
                    SetSecurityDescriptorControl(pointer, SE_DACL_PROTECTED, SE_DACL_PROTECTED)
                } == 0
                {
                    return None;
                }
            }
            Some(Self {
                _storage: storage,
                pointer,
            })
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod platform_dir {
    //! Other platforms: the plain temp-directory ACL is the floor.

    use std::path::Path;

    pub(super) fn create_private(path: &Path) -> std::io::Result<()> {
        std::fs::create_dir(path)
    }

    /// No platform-specific protection exists to validate here; requiring the
    /// path to be a real (non-symlink) directory keeps the fail-closed shape
    /// without pretending this platform has a private mode.
    pub(super) fn validate_private(path: &Path) -> super::ChannelDirState {
        use super::ChannelDirState;

        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => ChannelDirState::Intact,
            Ok(_) => ChannelDirState::Changed,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ChannelDirState::Vanished,
            Err(_) => ChannelDirState::Transient,
        }
    }

    pub(in crate::coding_agent::tools::shell_pool) fn make_owner_removable(_path: &Path) -> bool {
        true
    }
}

pub(in crate::coding_agent::tools::shell_pool) use platform_dir::make_owner_removable;
