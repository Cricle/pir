use super::*;

/// The pid and optional process-start token embedded in a
/// `pir-pool-<pid>-<start-token>-<random>` directory name. Older directories
/// used `pir-pool-<pid>-<random>`; those remain parseable so an upgrade can
/// reclaim them with the legacy pid-only check.
///
/// `#[doc(hidden)]` test seam: the name-shape cases live in `tests/shell_pool.rs`
/// (inline tests are forbidden in `src/`).
#[doc(hidden)]
pub fn private_dir_identity(name: &str) -> Option<(u32, Option<u64>)> {
    let rest = name.strip_prefix(CHANNEL_DIR_PREFIX)?;
    let mut parts = rest.split('-');
    let pid = parts.next()?.parse().ok()?;
    if pid == 0 {
        return None;
    }
    let second = parts.next()?;
    match parts.next() {
        None if !second.is_empty() => Some((pid, None)),
        Some(random) if !random.is_empty() && parts.next().is_none() => {
            Some((pid, Some(second.parse().ok()?)))
        }
        _ => None,
    }
}

/// The pid embedded in a `pir-pool-out-<pid>-<seq>-<uuid>` channel name.
pub(in crate::coding_agent::tools) fn output_file_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(OUTPUT_FILE_PREFIX)?;
    let (pid, rest) = rest.split_once('-')?;
    if pid.is_empty() || rest.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    pid.parse().ok()
}

/// One invocation's private output channel.
///
/// The member's stdout is a single control stream shared by every invocation,
/// so a background writer left by call N keeps writing to it while call N+1
/// runs and its bytes cannot be attributed after the fact. The per-call path
/// has no such problem because each call owns its pipes and closes them when
/// it finishes. This type reproduces that boundary inside the pooled member:
/// the composed script redirects the command's output into a fresh
/// per-invocation file, which the pool drains into the invocation's capture
/// and unlinks when the call ends. A background writer from call N therefore
/// writes into call N's (already unlinked) file; it can never reach call N+1's
/// capture.
///
/// The member's stdout stays reserved for the sentinel: the channel is what
/// closes the bash attribution hole completely (`( … ) &` background jobs
/// write to the inherited stdout, i.e. into the call's own file).
///
/// Confidentiality: the file holds command output, never the nonce. It is
/// created `create_new` with mode 0600 on Unix, under an unguessable name,
/// inside the process's [private channel directory](channel_directory) — which
/// a same-user process cannot list, so a background writer from an earlier
/// call cannot find *any* channel file to append into (CL16).
///
/// Integrity: the directory is validated when the channel is created and
/// again **before every drain** (see [`channel_directory_is_intact`]). If it
/// stops matching the private shape mid-call (a same-user owner lifted the
/// deny ACE / changed the mode, or the path was replaced), the channel is
/// marked [`compromised`](Self::compromised): no further bytes are read, and
/// the call fails closed as a terminal loss that reports only the bytes
/// captured before the tampering was seen. The file is never treated as an
/// authoritative capture after that point. A directory that merely *vanished*
/// (a temp cleaner, an outside `rmdir`) or a platform probe that failed
/// transiently is not tampering: the probe is retried once and a vanished
/// directory is recreated while the call keeps reading its already-open
/// handle, so the call keeps its exit code.
pub(in crate::coding_agent::tools) struct OutputChannel {
    /// The pool directory this channel belongs to (for the live count and the
    /// last-drop removal), shared with the pool.
    pub(in crate::coding_agent::tools) dir: Arc<ChannelDir>,
    pub(in crate::coding_agent::tools) path: std::path::PathBuf,
    /// The pool's read-only handle, opened before the shell opens the file
    /// for writing so both sides agree the file exists; the shell truncates
    /// it, which is harmless because nothing was written yet. Read-only (not
    /// read+write) so the shell's own write open never hits a Windows sharing
    /// violation. `Option` so [`Drop`] can close it BEFORE unlinking: on
    /// Windows an unlinked file whose handle is still open keeps the directory
    /// entry in delete-pending state, so `remove_dir` of the now-empty
    /// private directory would fail.
    pub(in crate::coding_agent::tools) file: Option<std::fs::File>,
    /// Set once a drain finds the parent directory no longer validates
    /// (tampering only — a vanished directory is not fatal).
    pub(in crate::coding_agent::tools) compromised: bool,
    /// Set once the vanished-directory note was logged for this channel.
    pub(in crate::coding_agent::tools) dir_vanished_noted: bool,
    /// Bytes already consumed from the channel (observability: the total this
    /// call has streamed into the capture; NOT a cap basis any more).
    pub(in crate::coding_agent::tools) read_bytes: u64,
    /// Set once the unread backlog passed [`OUTPUT_FILE_MAX_BYTES`]. Logged
    /// once; it never turns the call into a failure.
    pub(in crate::coding_agent::tools) backlog_over_cap: bool,
    /// Cleared when this channel is dropped; the common sweep must not delete
    /// a registered file while this stays true.
    pub(in crate::coding_agent::tools) sweep_live: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl OutputChannel {
    /// Create an empty channel for one invocation. `None` means the private
    /// channel directory or the file could not be created (or the directory
    /// failed validation); the caller then falls back to the pre-channel
    /// behavior (the member's stdout is the capture channel). The channel file
    /// is never placed in the shared temp directory: that layout was the CL16
    /// enumeration hole.
    pub(in crate::coding_agent::tools) fn create(dir: Arc<ChannelDir>) -> Option<Self> {
        sweep_output_files();
        // Creating the file and counting it happen under the lifecycle lock,
        // so a concurrent drop that removes the directory cannot interleave.
        let created = {
            let _lifecycle = dir
                .lifecycle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let directory = channel_directory(&dir)?;
            let path = directory.join(format!(
                "{OUTPUT_FILE_PREFIX}{}-{}-{}",
                std::process::id(),
                OUTPUT_FILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                uuid::Uuid::new_v4().simple()
            ));
            // Create the file first, then reopen it READ-ONLY for the pool.
            // The separate read handle matters on Windows: a handle that also
            // holds write access denies the shell's own `>` open (its share
            // mode does not admit another writer), while a read-only handle is
            // compatible with the shell's write open.
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(&path).ok()?;
            // Re-validate after the file exists: the directory was just
            // checked, but this narrows the window in which a same-user
            // attacker could have replaced it between the check and the open.
            // On failure remove only our own `create_new` file and fall back.
            if !channel_directory_is_intact(&directory) {
                let _ = std::fs::remove_file(&path);
                reject_channel_directory(
                    &dir,
                    &directory,
                    "private channel directory changed between creation and use",
                );
                return None;
            }
            let file = match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(_) => {
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
            };
            dir.live.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let sweep_live = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
            register_owned_output_file(&path, &sweep_live);
            Self {
                dir: Arc::clone(&dir),
                path,
                file: Some(file),
                compromised: false,
                dir_vanished_noted: false,
                read_bytes: 0,
                backlog_over_cap: false,
                sweep_live,
            }
        };
        Some(created)
    }

    pub(in crate::coding_agent::tools) fn path(&self) -> &Path {
        &self.path
    }

    /// Whether this channel can no longer produce a trustworthy completion: a
    /// drain found the parent directory no longer private, so its bytes cannot
    /// be attributed to the command. The caller then fails the call closed as a
    /// terminal loss instead of reporting a completion.
    ///
    /// Capacity is deliberately NOT a failure. A file past
    /// [`OUTPUT_FILE_MAX_BYTES`] only means the writer ran ahead of the reader;
    /// the bytes keep streaming into the capture exactly like the per-call
    /// path's pipes, so a command that prints a lot is truncated + spilled,
    /// never killed (`bash/run.rs` `finalize_shell_result`, `tools/spill.rs`).
    pub(in crate::coding_agent::tools) fn failed(&self) -> bool {
        self.compromised
    }

    /// Record that the unread backlog passed [`OUTPUT_FILE_MAX_BYTES`] and say
    /// so once. Observability only: the call keeps running and the bytes keep
    /// streaming into the capture (which spills past its memory window). Both
    /// detection points (the size probe and the read loop's own pass budget)
    /// funnel through here so the message cannot drift between them.
    pub(in crate::coding_agent::tools) fn mark_backlog_over_cap(&mut self) {
        if self.backlog_over_cap {
            return;
        }
        self.backlog_over_cap = true;
        tracing::debug!(
            target: "pir::shell_pool",
            limit = OUTPUT_FILE_MAX_BYTES,
            "shell pool: channel backlog passed the per-invocation cap; draining it into the \
             capture now (the output spills, the command keeps running)"
        );
    }

    /// Probe the channel file's size without reading or validating anything
    /// else. Returns true when the unread backlog is past the cap, so the caller
    /// drains NOW instead of waiting for the next update tick; the call itself
    /// is never ended by this.
    ///
    /// This is the fast path for [`OUTPUT_CAP_POLL_INTERVAL`]: it is one
    /// `metadata` call, so it is cheap enough to run five times per update
    /// tick. A failed stat is not a backlog signal: the read path validates the
    /// directory and reports that case with its own message.
    pub(in crate::coding_agent::tools) fn probe_backlog_over_cap(&mut self) -> bool {
        if self.compromised {
            return false;
        }
        let Some(file) = self.file.as_ref() else {
            return false;
        };
        let over = file
            .metadata()
            .map(|metadata| metadata.len() > OUTPUT_FILE_MAX_BYTES)
            .unwrap_or(false);
        if over {
            self.mark_backlog_over_cap();
        }
        over
    }

    /// Append every byte written since the previous drain to `sink`.
    ///
    /// The parent directory is validated first. A failure marks the channel
    /// compromised and reads nothing: bytes that arrived after the directory
    /// lost its private shape cannot be attributed to the command.
    ///
    /// Memory is bounded by the CAPTURE, not by this channel: `sink.append`
    /// keeps only its rolling window and spills the evicted prefix to the
    /// full-output file. One pass therefore reads at most
    /// [`OUTPUT_FILE_MAX_BYTES`] only to bound how much a single tick copies;
    /// the next pass resumes at the same file offset, so nothing is lost and a
    /// large (or unbounded) stream ends as a truncated result with the real
    /// exit code — never as a killed command.
    pub(in crate::coding_agent::tools) fn drain(&mut self, sink: &Capture) {
        if self.compromised {
            return;
        }
        let Some(directory) = self.path.parent().map(Path::to_path_buf) else {
            self.compromised = true;
            return;
        };
        // Validate, then read (and possibly recreate) under the directory's
        // lifecycle lock, so a concurrent drop's "validate, then remove_dir"
        // can never interleave with this drain: the directory a drain validated
        // is the directory that still exists when it reads.
        // The `Arc` clone keeps the lifecycle guard independent of `self`, so
        // the read loop below can still take `&mut self`.
        let dir = Arc::clone(&self.dir);
        let _lifecycle = dir
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match channel_directory_state(&directory) {
            ChannelDirState::Intact => {}
            ChannelDirState::Vanished => {
                // A vanished directory is not tampering (a temp cleaner or an
                // outside `rmdir` removed it). The channel file's already-open
                // handle still yields this call's bytes, so the call keeps
                // running and its exit code is preserved instead of being
                // killed as a protocol loss. Recreate the directory so the rest
                // of the call and the next call validate again; a path that
                // appeared meanwhile is never adopted (`ensure_channel_directory`
                // re-validates it).
                if !self.dir_vanished_noted {
                    self.dir_vanished_noted = true;
                    tracing::debug!(
                        target: "pir::shell_pool",
                        path = %directory.display(),
                        "shell pool: private channel directory vanished mid-call; keeping the                          open channel and recreating the directory"
                    );
                }
                ensure_channel_directory(&dir, &directory);
            }
            // `channel_directory_state` already retried a transient platform
            // probe once; a state that is still unproven fails closed.
            ChannelDirState::Changed | ChannelDirState::Transient => {
                self.compromised = true;
                reject_channel_directory(
                    &dir,
                    &directory,
                    "private channel directory was modified mid-call; discarding its output",
                );
                return;
            }
        }
        let Some(file) = self.file.as_mut() else {
            return;
        };
        let mut buf = [0u8; 8192];
        // Per-pass copy budget (NOT a capture bound): the capture owns the
        // memory/spill policy; this only keeps one tick's copy finite.
        let mut pass_budget = OUTPUT_FILE_MAX_BYTES;
        let mut consumed = 0u64;
        let mut hit_budget = false;
        loop {
            if pass_budget == 0 {
                hit_budget = true;
                break;
            }
            let want = buf.len().min(pass_budget as usize);
            match file.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(count) => {
                    consumed = consumed.saturating_add(count as u64);
                    pass_budget = pass_budget.saturating_sub(count as u64);
                    append_to(sink, &buf[..count]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        self.read_bytes = self.read_bytes.saturating_add(consumed);
        if hit_budget {
            self.mark_backlog_over_cap();
        }
    }
}

impl Drop for OutputChannel {
    fn drop(&mut self) {
        // From here on this channel never reads the file again, so the common
        // sweep may reclaim it if the unlink below fails.
        self.sweep_live
            .store(false, std::sync::atomic::Ordering::SeqCst);
        // Close the read handle FIRST: on Windows a delete of an open file
        // only marks it delete-pending, so the directory would not become
        // removable until the handle closed (and a handful of tests create a
        // new channel immediately, keeping it open past this drop).
        drop(self.file.take());
        // A directory that no longer validates is not ours to remove (it may
        // have been replaced by, or re-ACLed into, an attacker's path); the
        // channel file's unlink stays a no-op cleanup by exact name inside
        // whatever occupies it. Treating it as "nothing left to clean" also
        // keeps the retry loop below from spinning on a path that will never
        // become removable.
        let directory_intact = self.path.parent().is_some_and(channel_directory_is_intact);
        let (file_gone, directory_gone, last) = {
            let _lifecycle = self
                .dir
                .lifecycle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let file_gone = remove_channel_file(&self.path);
            if file_gone {
                unregister_owned_output_file(&self.path);
            }
            let live = self
                .dir
                .live
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            let last = live <= 1;
            // Process exit (or the last call in it): drop the now-empty
            // directory so it does not outlive the process.
            let directory_gone = if !directory_intact {
                true
            } else if last && file_gone {
                remove_empty_channel_directory(&self.path)
            } else {
                false
            };
            (file_gone, directory_gone, last)
        };
        // A directory that is no longer ours is left exactly as found (the
        // sweep only ever reaps directories whose pid is dead); the retry
        // loop would spin on a path we must not touch.
        if !directory_intact {
            return;
        }
        // Fully cleaned: the file is gone and either another live channel
        // still owns the directory or the directory itself is gone.
        if file_gone && (directory_gone || !last) {
            return;
        }
        // A writer that outlived the call (a `( … ) &` background job, or a
        // member whose kill is still propagating) may hold the file on
        // Windows without delete sharing; the delete then stays pending and
        // the directory cannot be removed either. Retry both briefly on the
        // pool's own runtime; a writer that lives longer is reaped by the age
        // sweep. On Unix the first unlink always succeeds.
        let path = self.path.clone();
        if let Some(runtime) = pool_runtime() {
            runtime.spawn(async move {
                for _ in 0..100 {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    let file_gone = remove_channel_file(&path);
                    // Only the last channel may remove the directory.
                    // `remove_dir` refuses a non-empty directory, so a
                    // concurrent create is never harmed.
                    let directory_gone = last && file_gone && remove_empty_channel_directory(&path);
                    if file_gone && (directory_gone || !last) {
                        break;
                    }
                }
            });
        }
    }
}

/// Remove the channel's (now empty) private directory. `true` when the
/// directory is gone, including when it never existed or another call
/// already removed it.
///
/// The directory is removed only while it still validates as the private
/// channel directory: if a same-user attacker replaced or re-ACLed it
/// mid-call, drop must not delete *their* path (nor ours through a link).
pub(in crate::coding_agent::tools) fn remove_empty_channel_directory(channel: &Path) -> bool {
    let Some(directory) = channel.parent() else {
        return true;
    };
    if !channel_directory_is_intact(directory) {
        return false;
    }
    match std::fs::remove_dir(directory) {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Unlink one channel file by its known path (never by listing — the private
/// directory cannot be listed). `true` when the file is gone.
pub(in crate::coding_agent::tools) fn remove_channel_file(path: &Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

pub(in crate::coding_agent::tools) fn owned_output_files() -> &'static Mutex<Vec<OwnedOutputFile>> {
    OWNED_OUTPUT_FILES.get_or_init(|| Mutex::new(Vec::new()))
}

pub(in crate::coding_agent::tools) fn register_owned_output_file(
    path: &Path,
    live: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let mut files = owned_output_files()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !files.iter().any(|file| file.path == path) {
        files.push(OwnedOutputFile {
            path: path.to_path_buf(),
            live: std::sync::Arc::clone(live),
        });
    }
}

pub(in crate::coding_agent::tools) fn unregister_owned_output_file(path: &Path) {
    let mut files = owned_output_files()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    files.retain(|file| file.path != path);
}

pub(in crate::coding_agent::tools) fn output_file_expired(
    now: std::time::SystemTime,
    metadata: &std::fs::Metadata,
) -> bool {
    metadata
        .modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age > OUTPUT_FILE_MAX_AGE)
}

/// Common sweep: visit only channel files registered by this process at
/// creation. A registered file is reclaimed only after its [`OutputChannel`]
/// dropped (`live == false`) and it is older than [`OUTPUT_FILE_MAX_AGE`], so
/// a call that is still reading can never lose its channel. No temp-directory
/// listing and no cross-process liveness probe happens here.
pub(in crate::coding_agent::tools) fn sweep_owned_output_files(now: std::time::SystemTime) {
    let entries: Vec<(PathBuf, std::sync::Arc<std::sync::atomic::AtomicBool>)> = {
        let files = owned_output_files()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        files
            .iter()
            .map(|file| (file.path.clone(), std::sync::Arc::clone(&file.live)))
            .collect()
    };
    let mut gone = Vec::new();
    for (path, live) in entries {
        let Ok(metadata) = std::fs::metadata(&path) else {
            gone.push(path);
            continue;
        };
        if !metadata.is_file() {
            gone.push(path);
            continue;
        }
        if live.load(std::sync::atomic::Ordering::Relaxed) {
            continue;
        }
        if output_file_expired(now, &metadata) && remove_channel_file(&path) {
            gone.push(path);
        }
    }
    if !gone.is_empty() {
        let mut files = owned_output_files()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        files.retain(|file| !gone.iter().any(|path| path == &file.path));
    }
}

pub(in crate::coding_agent::tools) fn orphan_output_sweep_due() -> bool {
    let throttle = LAST_ORPHAN_OUTPUT_SWEEP.get_or_init(|| Mutex::new(None));
    let Ok(mut last) = throttle.lock() else {
        return false;
    };
    match *last {
        Some(at) if at.elapsed() < ORPHAN_OUTPUT_SWEEP_INTERVAL => false,
        _ => {
            *last = Some(std::time::Instant::now());
            true
        }
    }
}

/// Rare fallback: list the temp root for orphaned artifacts left by a process
/// that exited before its own cleanup could run.
///
/// Two layouts are handled:
/// * legacy flat `pir-pool-out-*` files from before the private-directory
///   change (removed once older than [`OUTPUT_FILE_MAX_AGE`], so upgrades do
///   not leave them forever). A file naming another live pid is preserved,
///   matching the private-directory rule.
/// * `pir-pool-<pid>-<start-token>-<random>` private directories (or the
///   legacy `pir-pool-<pid>-<random>` form). The sweep lists the PARENT (the
///   temp root) to find them; it never lists a private directory's contents.
///   A token-bearing directory is reaped when its recorded process is gone or
///   the pid now belongs to a different process. If the token cannot be
///   queried, it is left in place. Legacy directories retain the conservative
///   behavior. Reaping makes the directory owner-removable first (Unix
///   restores `0700`, Windows rewrites the DACL to a plain owner allow) and
///   then deletes it with `remove_dir_all`; when that is refused the directory
///   is left in place and the refusal is logged once per process.
pub(in crate::coding_agent::tools) fn sweep_orphan_output_files(now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let own_pid = std::process::id();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        // Legacy flat channel file (pre-private-directory layout).
        if name.starts_with(OUTPUT_FILE_PREFIX) {
            let Some(pid) = output_file_pid(name) else {
                continue; // unattributable legacy artifact: never delete it
            };
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_file()
                && output_file_expired(now, &metadata)
                && (pid == own_pid || !process_is_alive(pid))
            {
                let _ = std::fs::remove_file(entry.path());
            }
            continue;
        }
        // Private channel directory. New directories carry the process start
        // token so a recycled pid cannot make the sweep reap a live owner's
        // directory. Legacy pid-only names remain supported for upgrades.
        let Some((pid, start_token)) = private_dir_identity(name) else {
            continue;
        };
        if pid == own_pid {
            continue; // this process is live by definition; never touch its dir
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        // A token-bearing directory is removed only when the recorded process
        // is definitely gone or the pid now belongs to a different process.
        // If either identity probe is unavailable, keep the directory:
        // uncertainty must not become an unrelated-process deletion.
        let owner_gone = match start_token {
            Some(expected) => {
                let alive = process_is_alive(pid);
                if !alive {
                    true
                } else {
                    crate::process_probe::process_start_token(pid)
                        .is_some_and(|current| current != expected)
                }
            }
            None => !process_is_alive(pid),
        };
        if !owner_gone {
            continue;
        }
        let path = entry.path();
        if !super::channel::make_owner_removable(&path) {
            log_sweep_refusal(&path);
            continue;
        }
        if let Err(error) = std::fs::remove_dir_all(&path) {
            tracing::debug!(
                target: "pir::shell_pool",
                path = %path.display(),
                %error,
                "shell pool: orphaned channel directory could not be removed"
            );
            log_sweep_refusal(&path);
        }
    }
}

/// Remove channel files/directories that outlived their call (see
/// [`OutputChannel::drop`]). Throttled to [`OUTPUT_FILE_SWEEP_INTERVAL`]; best
/// effort by design — a temp directory that cannot be listed or an entry that
/// cannot be removed never fails a run.
///
/// The common pass is O(files this process created) thanks to
/// [`OWNED_OUTPUT_FILES`]. The full temp-directory scan runs only on the first
/// sweep of the process and every [`ORPHAN_OUTPUT_SWEEP_INTERVAL`] thereafter,
/// so orphan reclamation does not sit on the per-command path.
pub(in crate::coding_agent::tools) fn sweep_output_files() {
    sweep_output_files_inner(false);
}

/// Force a full sweep now (registry pass plus orphan scan). Test seam.
#[doc(hidden)]
pub fn sweep_output_files_now() {
    sweep_output_files_inner(true);
}

/// Registry-only sweep now. Test seam for the common production pass; it
/// never lists the temp directory.
#[doc(hidden)]
pub fn sweep_owned_output_files_now() {
    sweep_owned_output_files(std::time::SystemTime::now());
}

/// Test seam: treat an already-created `pir-pool-out-<own-pid>-*` file as a
/// registered, non-live channel file so the registry sweep can be observed.
#[doc(hidden)]
pub fn register_output_file_for_tests(path: PathBuf) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if output_file_pid(name) != Some(std::process::id()) {
        return false;
    }
    register_owned_output_file(
        &path,
        &std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    true
}

pub(in crate::coding_agent::tools) fn sweep_output_files_inner(force: bool) {
    let throttle = LAST_OUTPUT_SWEEP.get_or_init(|| Mutex::new(None));
    let Ok(mut last) = throttle.lock() else {
        return;
    };
    if !force
        && last
            .as_ref()
            .is_some_and(|at| at.elapsed() < OUTPUT_FILE_SWEEP_INTERVAL)
    {
        return;
    }
    *last = Some(std::time::Instant::now());
    drop(last);
    let now = std::time::SystemTime::now();
    sweep_owned_output_files(now);
    // The first production sweep performs one orphan scan at process start;
    // later scans are six hours apart (or explicitly forced by the test seam).
    if force || orphan_output_sweep_due() {
        sweep_orphan_output_files(now);
    }
}

/// Log a denied sweep deletion once per process (see [`sweep_output_files`]).
pub(in crate::coding_agent::tools) fn log_sweep_refusal(path: &Path) {
    static LOGGED: OnceLock<()> = OnceLock::new();
    LOGGED.get_or_init(|| {
        tracing::warn!(
            target: "pir::shell_pool",
            path = %path.display(),
            "shell pool: permissions denied reaping an expired channel directory; leaving it in place"
        );
    });
}
