use super::*;

impl SessionManager {
    /// Create an in-memory session (no file persistence), optionally from
    /// entries (upstream `inMemory`).
    pub fn in_memory(cwd: &str, options: Option<NewSessionOptions>) -> crate::Result<Self> {
        Self::new(cwd, Path::new(""), None, false, options, None)
    }

    // ------------------------------------------------------------------
    // Discovery
    // ------------------------------------------------------------------

    /// List the sessions in `session_dir`, most recently modified first.
    ///
    /// When `cwd` is `Some`, only sessions whose header cwd resolves to the
    /// same path are returned. Unreadable or non-upstream-format files are
    /// skipped (best-effort, like upstream `SessionManager.list`). Beyond the
    /// header, a bounded peek populates `name`, `first_message`,
    /// `message_count`, and `parent_session_path` (upstream `buildSessionInfo`).
    ///
    /// `all_messages_text` receives a lazy corpus descriptor, not the joined
    /// transcript text (R1-L3-013): listing a directory of large sessions
    /// stays O(metadata + header/preview) in resident bytes, and the search
    /// layer streams the file the first time a query must scan its messages.
    #[cfg(feature = "session")]
    pub fn list_sessions(session_dir: &Path, cwd: Option<&str>) -> Vec<SessionSummary> {
        Self::list_sessions_cancellable(session_dir, cwd, None, None).sessions
    }

    /// [`Self::list_sessions`] with progress reporting and a cancel signal
    /// (upstream `listSessions({ onProgress, signal })`,
    /// session-manager.ts:912-973).
    ///
    /// `progress` is invoked once per candidate file with
    /// `(loaded, total, partial)`; `partial` is `Some` on the upstream
    /// publishes — the first file, every [`SESSION_LIST_PUBLISH_INTERVAL`],
    /// and the last — and holds the sessions loaded so far sorted by
    /// activity. `cancel` is polled before each file; when it returns `true`
    /// the scan stops and [`SessionListOutcome::cancelled`] is set, with the
    /// partial list (sorted) still returned. The old two-argument
    /// [`Self::list_sessions`] stays the no-progress, non-cancellable form.
    ///
    /// Directories with at least [`CONCURRENT_LISTING_MIN_FILES`] candidates
    /// are read through the bounded worker pool of
    /// [`Self::list_sessions_concurrent`] (upstream parity,
    /// `MAX_CONCURRENT_SESSION_INFO_LOADS`); smaller directories keep the
    /// sequential loop below, so their progress order (one call per file, in
    /// file order) and their cancel boundaries are exactly the pre-existing
    /// ones. `loaded`/`total` are exact FILE counts in both paths.
    #[cfg(feature = "session")]
    pub fn list_sessions_cancellable(
        session_dir: &Path,
        cwd: Option<&str>,
        mut progress: Option<&mut SessionListProgress<'_>>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> SessionListOutcome {
        let is_cancelled = || cancel.is_some_and(|cancel| cancel());
        let resolved_cwd = cwd.map(resolve_path_str);
        let Ok(entries) = std::fs::read_dir(session_dir) else {
            return SessionListOutcome::default();
        };
        // Candidates first so `total` is known up front (upstream readdir +
        // `.jsonl` filter before the info loads start). Name-descending order
        // matches upstream's pre-sort; the final order is by modified time.
        //
        // ONE `Path::metadata` per candidate, AFTER the extension filter (the
        // filter and the mtime used to be two separate stats, one of them on
        // every non-session file). `Path::metadata` — not
        // `DirEntry::metadata` — follows symlinks, so a symlinked session stays
        // a candidate and sorts by its TARGET file's mtime, the same rule as
        // `find_most_recent_session`; FIFOs/devices/dirs are rejected before
        // any open can block.
        //
        // Accepted TOCTOU: the candidate is opened later by
        // `read_session_listing`; a path swapped for a FIFO between this
        // `metadata` and that `File::open` could still block. Closing that
        // needs an `O_NONBLOCK` open plus an `fstat` check (not done here).
        let mut candidates: Vec<(PathBuf, SystemTime, u64)> = entries
            .flatten()
            .filter(|entry| {
                entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl")
            })
            .filter_map(|entry| {
                let path = entry.path();
                let metadata = path.metadata().ok()?;
                if !metadata.is_file() {
                    return None;
                }
                let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                Some((path, modified, metadata.len()))
            })
            .collect();
        candidates.sort_by(|a, b| b.0.cmp(&a.0));
        let total = candidates.len();
        if total >= CONCURRENT_LISTING_MIN_FILES {
            return Self::list_sessions_concurrent(
                candidates,
                resolved_cwd.as_deref(),
                progress,
                cancel,
            );
        }
        let mut sessions: Vec<SessionSummary> = Vec::new();
        let mut cancelled = false;
        for (index, (path, modified, file_len)) in candidates.into_iter().enumerate() {
            if is_cancelled() {
                cancelled = true;
                break;
            }
            // One open per file: header, cwd filter, and peek share a reader.
            if let Some((header, peek)) =
                read_session_listing(&path, resolved_cwd.as_deref(), file_len)
            {
                // The listing peek never collects message text; count anything
                // it did materialize so a regression back to the eager corpus
                // trips the seam test.
                SESSION_LISTING_CORPUS_BYTES.with(|bytes| {
                    bytes.set(
                        bytes
                            .get()
                            .saturating_add(peek.all_messages_text.len() as u64),
                    )
                });
                let all_messages_text = lazy_session_corpus_marker(&path, modified, file_len);
                // Upstream `SessionInfo.modified`: the last in-file activity,
                // not the file mtime (PIR-BIN-056). `modified` stays the
                // corpus snapshot fingerprint.
                let activity = peek
                    .last_activity
                    .map(|millis| std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis))
                    .unwrap_or(modified);
                sessions.push(SessionSummary {
                    path,
                    id: header.id,
                    cwd: header.cwd,
                    modified: activity,
                    name: peek.name,
                    first_message: peek.first_message,
                    all_messages_text,
                    message_count: peek.message_count,
                    parent_session_path: header.parent_session,
                });
            }
            let loaded = index + 1;
            // Every file is reported; the partial list only on the upstream
            // publish points (and only when there is something to publish).
            let publish_partial =
                loaded == 1 || loaded % SESSION_LIST_PUBLISH_INTERVAL == 0 || loaded == total;
            if let Some(progress) = progress.as_deref_mut() {
                if publish_partial {
                    // Sort the live list in place instead of deep-cloning every
                    // session summary so far (`path` + `all_messages_text`
                    // strings) for each periodic publish: a directory of N
                    // sessions paid O(N^2/interval) summary copies during one
                    // listing. The final order below is the same sort.
                    sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
                    progress(loaded, total, Some(&sessions));
                } else {
                    progress(loaded, total, None);
                }
            }
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
        SessionListOutcome {
            sessions,
            cancelled,
        }
    }

    /// Bounded-concurrency listing for a large directory: up to
    /// [`MAX_CONCURRENT_SESSION_INFO_LOADS`] worker threads each pull the next
    /// candidate by index and run the same one-open-per-file
    /// [`read_session_listing`] the sequential path uses (upstream
    /// `buildSessionInfosWithConcurrency` / `mapWithConcurrency`,
    /// session-manager.ts:891-939).
    ///
    /// Results are stored at the candidate's index, so the returned list is in
    /// the same candidate (path-descending) order the sequential path feeds
    /// to the final stable modified-descending sort: mtimes that tie keep the
    /// path-descending order, which makes the listing set/order/fields
    /// byte-identical to the sequential one. `progress` is invoked on the
    /// calling thread once per COMPLETED file (upstream `onLoaded` completion
    /// order); `cancel` is polled on the calling thread while it drains
    /// results and stops the workers before their next file, so a cancelled
    /// scan can still carry the files that were in flight (the upstream
    /// `AbortSignal` behaves the same way).
    #[cfg(feature = "session")]
    pub(crate) fn list_sessions_concurrent(
        candidates: Vec<(PathBuf, SystemTime, u64)>,
        resolved_cwd: Option<&str>,
        mut progress: Option<&mut SessionListProgress<'_>>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> SessionListOutcome {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::sync::mpsc::{self, RecvTimeoutError};

        let total = candidates.len();
        // Cancelled before the first file: the sequential path returns an
        // empty partial list without a single progress call, so keep that
        // contract without spawning anything.
        if cancel.is_some_and(|cancel| cancel()) {
            return SessionListOutcome {
                sessions: Vec::new(),
                cancelled: true,
            };
        }
        let mut slots: Vec<Option<SessionSummary>> = Vec::new();
        slots.resize_with(total, || None);
        let stop = AtomicBool::new(false);
        let next = AtomicUsize::new(0);
        let (sender, receiver) =
            mpsc::channel::<(usize, Option<(SessionHeader, SessionInfoPeek)>)>();
        let mut cancelled = false;
        let mut loaded = 0usize;
        std::thread::scope(|scope| {
            for _ in 0..MAX_CONCURRENT_SESSION_INFO_LOADS.min(total) {
                let sender = sender.clone();
                let stop = &stop;
                let next = &next;
                let candidates = &candidates;
                let poll_cancel = cancel.is_some();
                scope.spawn(move || {
                    loop {
                        // The cancel signal is checked before taking the next
                        // file (upstream `signal?.throwIfAborted()` at the
                        // worker loop top).
                        if poll_cancel && stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= total {
                            break;
                        }
                        let (path, _modified, file_len) = &candidates[index];
                        let result = read_session_listing(path, resolved_cwd, *file_len);
                        if sender.send((index, result)).is_err() {
                            break;
                        }
                    }
                });
            }
            // The original sender must drop or the drain loop below would
            // never disconnect after the workers exit.
            drop(sender);
            loop {
                match receiver.recv_timeout(std::time::Duration::from_millis(10)) {
                    Ok((index, result)) => {
                        if loaded < total && cancel.is_some_and(|cancel| cancel()) {
                            cancelled = true;
                            stop.store(true, Ordering::Relaxed);
                        }
                        if let Some((header, peek)) = result {
                            // Same corpus-bytes probe as the sequential loop;
                            // the listing peek never collects text, so this
                            // only pins a regression back to the eager corpus.
                            SESSION_LISTING_CORPUS_BYTES.with(|bytes| {
                                bytes.set(
                                    bytes
                                        .get()
                                        .saturating_add(peek.all_messages_text.len() as u64),
                                )
                            });
                            let (path, modified, file_len) = &candidates[index];
                            let all_messages_text =
                                lazy_session_corpus_marker(path, *modified, *file_len);
                            let activity = peek
                                .last_activity
                                .map(|millis| {
                                    std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis)
                                })
                                .unwrap_or(*modified);
                            slots[index] = Some(SessionSummary {
                                path: path.clone(),
                                id: header.id,
                                cwd: header.cwd,
                                modified: activity,
                                name: peek.name,
                                first_message: peek.first_message,
                                all_messages_text,
                                message_count: peek.message_count,
                                parent_session_path: header.parent_session,
                            });
                        }
                        loaded += 1;
                        // Same publish points as the sequential loop.
                        let publish_partial = loaded == 1
                            || loaded.is_multiple_of(SESSION_LIST_PUBLISH_INTERVAL)
                            || loaded == total;
                        if let Some(progress) = progress.as_deref_mut() {
                            if publish_partial {
                                // Completions arrive out of index order, so the
                                // partial list is collected from the slots and
                                // sorted (upstream publishes a sorted copy
                                // too).
                                let mut partial: Vec<SessionSummary> =
                                    slots.iter().flatten().cloned().collect();
                                partial.sort_by_key(|session| std::cmp::Reverse(session.modified));
                                progress(loaded, total, Some(&partial));
                            } else {
                                progress(loaded, total, None);
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        // No completion for 10 ms: the only moment a cancel
                        // signal can be observed while workers are mid-file.
                        if cancel.is_some_and(|cancel| cancel()) {
                            cancelled = true;
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        let mut sessions: Vec<SessionSummary> = slots.into_iter().flatten().collect();
        sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
        SessionListOutcome {
            sessions,
            cancelled,
        }
    }

    /// Header-only listing of the sessions in `session_dir`, most recently
    /// modified first.
    ///
    /// This is the discovery seam for consumers that need only identity and
    /// display metadata (the server's session registry merging on-disk
    /// sessions): it reads the bounded header line plus the latest
    /// `session_info` name and the file's mtime, and never peeks message
    /// lines. [`Self::list_sessions`] keeps its full `SessionSummary` shape
    /// (first message, message count, lazy selector-search corpus source)
    /// unchanged.
    ///
    /// When `cwd` is `Some`, only sessions whose header cwd resolves to the
    /// same path are returned. Unreadable or non-upstream-format files are
    /// skipped (best-effort, like upstream `SessionManager.list`).
    #[cfg(feature = "session")]
    pub fn list_session_headers(
        session_dir: &Path,
        cwd: Option<&str>,
    ) -> Vec<SessionHeaderSummary> {
        if let Some(stall) = take_session_header_listing_stall(session_dir) {
            std::thread::sleep(stall);
        }
        let resolved_cwd = cwd.map(resolve_path_str);
        let Ok(entries) = std::fs::read_dir(session_dir) else {
            return Vec::new();
        };
        // Same candidate rule as `list_sessions_cancellable`: extension filter
        // first, then ONE `Path::metadata` that both rejects non-regular files
        // (FIFOs/devices/dirs, before any open can block) and yields the mtime.
        // `Path::metadata` follows symlinks, so a symlinked session sorts by
        // its TARGET file's mtime — consistent with `find_most_recent_session`.
        // Accepted TOCTOU: `read_session_header_listing` opens the path later;
        // a swap to a FIFO in between could still block (an `O_NONBLOCK` open
        // + `fstat` would be needed to close that window).
        let mut candidates: Vec<(PathBuf, SystemTime, u64)> = entries
            .flatten()
            .filter(|entry| {
                entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl")
            })
            .filter_map(|entry| {
                let path = entry.path();
                let metadata = path.metadata().ok()?;
                if !metadata.is_file() {
                    return None;
                }
                let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                Some((path, modified, metadata.len()))
            })
            .collect();
        candidates.sort_by(|a, b| b.0.cmp(&a.0));
        let mut sessions: Vec<SessionHeaderSummary> = Vec::new();
        for (path, modified, file_len) in candidates {
            // ONE open per file: the header + session_info scan and the
            // activity tail are read from the same handle. The old shape
            // opened the path here (header+name) and again for the last
            // ACTIVITY_TAIL_BYTES (`session_last_activity`), which measured
            // 29.6 ms p50 per 100 sessions against 10.9 ms for the
            // single-open `list_sessions`. A file that cannot be opened
            // yields no listing entry, exactly like the old header read.
            SESSION_HEADER_LIST_OPENS.fetch_add(1, Ordering::Relaxed);
            let Ok(file) = std::fs::File::open(&path) else {
                continue;
            };
            if let Some((header, name)) =
                read_session_header_listing(&file, resolved_cwd.as_deref(), file_len)
            {
                sessions.push(SessionHeaderSummary {
                    path: path.clone(),
                    id: header.id,
                    cwd: header.cwd,
                    modified: session_last_activity_on(&file, file_len, modified),
                    name,
                });
            }
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
        sessions
    }

    /// Disk usage of one session directory: the number of session files and
    /// their total size in bytes. Uses `read_dir` + `metadata` only — file
    /// CONTENTS are never opened, so this is safe on a directory of
    /// transcript-sized sessions (a usage reporter must not pay a full scan).
    pub fn disk_usage(session_dir: &Path) -> SessionDiskUsage {
        let mut usage = SessionDiskUsage::default();
        let Ok(entries) = std::fs::read_dir(session_dir) else {
            return usage;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
                continue;
            }
            // `DirEntry::metadata` does not follow symlinks on all platforms;
            // `fs::metadata` measures the linked file, which is what a usage
            // figure should report. Either way no file content is read.
            let Ok(metadata) = std::fs::metadata(&path) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            usage.sessions += 1;
            usage.bytes = usage.bytes.saturating_add(metadata.len());
        }
        usage
    }

    /// Filter an already-computed listing by header cwd, without re-reading
    /// any file. The `/resume` flow used to call [`Self::list_sessions`]
    /// twice (once filtered, once unfiltered); one unfiltered scan followed by
    /// this in-memory filter is the single-pass equivalent.
    ///
    /// Only lightweight fields are copied: a listing's `all_messages_text` is
    /// a lazy descriptor (R1-L3-013), never a full corpus, so this filter does
    /// not duplicate transcript text. [`session_filter_corpus_bytes`] exposes
    /// the copied `all_messages_text` volume as a test seam.
    pub fn filter_sessions_by_cwd(sessions: &[SessionSummary], cwd: &str) -> Vec<SessionSummary> {
        let resolved_cwd = resolve_path_str(cwd);
        sessions
            .iter()
            .filter(|session| session_cwd_matches(Some(&session.cwd), &resolved_cwd))
            .map(|session| {
                SESSION_FILTER_CORPUS_BYTES.with(|bytes| {
                    bytes.set(
                        bytes
                            .get()
                            .saturating_add(session.all_messages_text.len() as u64),
                    )
                });
                session.clone()
            })
            .collect()
    }

    /// Find a session file by exact header id (upstream
    /// `SessionManager.findById`; best-effort like [`Self::list_sessions`]).
    ///
    /// A directory shared by a fleet of sessions pays one header parse per
    /// candidate per lookup. pir's own file naming embeds the id
    /// (`<timestamp>_<id>.jsonl`), so a lookup for an id that exists is
    /// answered by ONE header verification ([`Self::find_session_by_file_name`]);
    /// any miss (hand-renamed file, foreign naming, id absent) falls through to
    /// the unchanged full scan, and the header remains the authority in both
    /// paths.
    #[cfg(feature = "session")]
    pub fn find_session_by_id(session_dir: &Path, id: &str) -> Option<PathBuf> {
        if !session_dir.exists() {
            return None;
        }
        if let Some(path) = Self::find_session_by_file_name(session_dir, id) {
            return Some(path);
        }
        Self::scan_session_headers(session_dir, id, None, None)
    }

    /// The name fast path of [`Self::find_session_by_id`]: a candidate whose
    /// file name ends with `_<id>.jsonl` is opened ONCE and returned only when
    /// its header id matches. An id is materialized at most one transcript
    /// (`create_with_id` holds the cross-process claim), so a verified name
    /// match is the same file the full scan would return; every other shape
    /// deliberately returns `None` to the full scan.
    #[cfg(feature = "session")]
    pub(crate) fn find_session_by_file_name(session_dir: &Path, id: &str) -> Option<PathBuf> {
        if id.is_empty() {
            return None;
        }
        let suffix = format!("_{id}.jsonl");
        let entries = std::fs::read_dir(session_dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            let named_after_id = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(&suffix));
            if !named_after_id || !Self::session_file_candidate(&path) {
                continue;
            }
            if read_session_header_for_discovery(&path).is_some_and(|header| header.id == id) {
                return Some(path);
            }
        }
        None
    }

    /// Whether `path` is a discovery candidate: a `.jsonl` regular file (or a
    /// symlink to one — `Path::metadata` follows links, and a FIFO/device/dir
    /// must never be opened).
    #[cfg(feature = "session")]
    fn session_file_candidate(path: &Path) -> bool {
        path.extension().and_then(|value| value.to_str()) == Some("jsonl")
            && path.metadata().is_ok_and(|meta| meta.is_file())
    }

    /// One directory scan for an exact header id.
    ///
    /// `skip` names entries a previous scan already examined and rejected (see
    /// [`Self::create_with_id`]'s post-claim re-check): the header id of an
    /// existing transcript never changes, so only entries that appeared in
    /// between can be a new match. `seen` collects every entry name this scan
    /// observed, so the caller can build that `skip` set from the same pass.
    #[cfg(feature = "session")]
    pub(crate) fn scan_session_headers(
        session_dir: &Path,
        id: &str,
        skip: Option<&std::collections::HashSet<std::ffi::OsString>>,
        mut seen: Option<&mut std::collections::HashSet<std::ffi::OsString>>,
    ) -> Option<PathBuf> {
        let entries = std::fs::read_dir(session_dir).ok()?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some(seen) = seen.as_deref_mut() {
                seen.insert(name.clone());
            }
            if skip.is_some_and(|skip| skip.contains(&name)) {
                continue;
            }
            let path = entry.path();
            if !Self::session_file_candidate(&path) {
                continue;
            }
            if read_session_header_for_discovery(&path).is_some_and(|header| header.id == id) {
                return Some(path);
            }
        }
        None
    }

    // ------------------------------------------------------------------
    // `session`-feature-off twins
    //
    // Same names and signatures as the persistence versions above, with the
    // documented in-memory degradation: every constructor still yields a
    // USABLE manager (so a caller can build an agent and run it), but nothing
    // is written to disk and no session file is ever claimed.
    // ------------------------------------------------------------------

    /// `session` off: paged reads need the `memmap2` tail reader, so this
    /// reports the typed disabled error instead of pretending to have a page.
    #[cfg(not(feature = "session"))]
    pub fn open_paged(
        path: impl AsRef<Path>,
        max_bytes: usize,
        max_entries: usize,
    ) -> crate::Result<Self> {
        let _ = (path, max_bytes, max_entries);
        Err(anyhow::anyhow!(SESSION_PERSISTENCE_DISABLED))
    }

    /// `session` off: see [`Self::open_paged`] (the directory changes nothing:
    /// there is no reader to open with).
    #[cfg(not(feature = "session"))]
    pub fn open_paged_with(
        path: impl AsRef<Path>,
        max_bytes: usize,
        max_entries: usize,
        session_dir: Option<&Path>,
    ) -> crate::Result<Self> {
        let _ = (path, max_bytes, max_entries, session_dir);
        Err(anyhow::anyhow!(SESSION_PERSISTENCE_DISABLED))
    }

    /// `session` off: nothing was paged, so there is no prefix to stream.
    #[cfg(not(feature = "session"))]
    pub fn for_each_prefix_entry<F>(&self, mut callback: F) -> crate::Result<usize>
    where
        F: FnMut(FileEntry),
    {
        let _ = &mut callback;
        Ok(0)
    }

    /// `session` off: no paged window, so there is nothing to find.
    #[cfg(not(feature = "session"))]
    pub fn find_prefix_entry<T, F>(&self, mut visit: F) -> crate::Result<Option<T>>
    where
        F: FnMut(FileEntry) -> std::ops::ControlFlow<T>,
    {
        let _ = &mut visit;
        Ok(None)
    }

    /// `session` off: no paged window, hence no older page on disk. The
    /// returned type is the [`SessionTailPage`] stub so the signature matches
    /// the persistence build exactly; the value is always `None`.
    #[cfg(not(feature = "session"))]
    pub fn read_older_page(
        &self,
        cursor: u64,
        max_bytes: usize,
        max_entries: usize,
    ) -> crate::Result<Option<SessionTailPage>> {
        let _ = (cursor, max_bytes, max_entries);
        Ok(None)
    }

    /// `session` off: there is no page reader to prefetch with.
    #[cfg(not(feature = "session"))]
    pub fn prefetch_older_page(&self, cursor: u64, max_bytes: usize, max_entries: usize) -> bool {
        let _ = (cursor, max_bytes, max_entries);
        false
    }

    /// `session` off: nothing is ever cached.
    #[cfg(not(feature = "session"))]
    pub fn is_older_page_cached(&self, cursor: u64, max_bytes: usize, max_entries: usize) -> bool {
        let _ = (cursor, max_bytes, max_entries);
        false
    }

    /// `session` off: a non-paged session is already "full", so widening is a
    /// no-op that succeeds (never an error: nothing was truncated).
    #[cfg(not(feature = "session"))]
    pub fn widen_to_full(&mut self) -> crate::Result<()> {
        // Keep the test-seam field "read" in this build (no paged window can
        // exist without the JSONL reader).
        let _ = self.widen_stall.take();
        Ok(())
    }

    /// `session` off: opening a session FILE requires the JSONL reader.
    #[cfg(not(feature = "session"))]
    pub fn open(path: impl AsRef<Path>) -> crate::Result<Self> {
        let _ = path;
        Err(anyhow::anyhow!(SESSION_PERSISTENCE_DISABLED))
    }

    /// `session` off: see [`Self::open`].
    #[cfg(not(feature = "session"))]
    pub fn open_with(
        path: impl AsRef<Path>,
        session_dir: Option<&Path>,
        cwd_override: Option<&str>,
    ) -> crate::Result<Self> {
        let _ = (path, session_dir, cwd_override);
        Err(anyhow::anyhow!(SESSION_PERSISTENCE_DISABLED))
    }

    /// `session` off: there is nothing on disk to continue, so this starts a
    /// fresh in-memory session (the same result upstream's `continueRecent`
    /// gives on an empty session directory).
    #[cfg(not(feature = "session"))]
    pub fn continue_recent(session_dir: impl AsRef<Path>, cwd: &str) -> crate::Result<Self> {
        tracing::warn!("{SESSION_PERSISTENCE_DISABLED}");
        Self::new(cwd, session_dir.as_ref(), None, true, None, None)
    }

    /// `session` off: forking reads and rewrites session files, so it needs the
    /// JSONL reader/writer.
    #[cfg(not(feature = "session"))]
    pub fn fork_from_source(
        source_path: &Path,
        target_cwd: &str,
        session_dir: &Path,
        new_id: Option<&str>,
    ) -> crate::Result<Self> {
        let _ = (source_path, target_cwd, session_dir, new_id);
        Err(anyhow::anyhow!(SESSION_PERSISTENCE_DISABLED))
    }

    /// `session` off: no listed sessions (one warning explains why).
    #[cfg(not(feature = "session"))]
    pub fn list_sessions(session_dir: &Path, cwd: Option<&str>) -> Vec<SessionSummary> {
        let _ = session_dir;
        let _ = cwd;
        tracing::warn!("{SESSION_PERSISTENCE_DISABLED}");
        Vec::new()
    }

    /// `session` off: there is no JSONL reader, so the header-only listing is
    /// empty (same degradation as [`Self::list_sessions`]).
    #[cfg(not(feature = "session"))]
    pub fn list_session_headers(
        session_dir: &Path,
        cwd: Option<&str>,
    ) -> Vec<SessionHeaderSummary> {
        let _ = session_dir;
        let _ = cwd;
        tracing::warn!("{SESSION_PERSISTENCE_DISABLED}");
        Vec::new()
    }

    /// `session` off: the cancellable twin of [`Self::list_sessions`] reports
    /// the same disabled listing (no sessions, not cancelled).
    #[cfg(not(feature = "session"))]
    pub fn list_sessions_cancellable(
        session_dir: &Path,
        cwd: Option<&str>,
        progress: Option<&mut SessionListProgress<'_>>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> SessionListOutcome {
        let _ = (progress, cancel);
        SessionListOutcome {
            sessions: Self::list_sessions(session_dir, cwd),
            cancelled: false,
        }
    }

    /// `session` off: no session file can be found.
    #[cfg(not(feature = "session"))]
    pub fn find_session_by_id(session_dir: &Path, id: &str) -> Option<PathBuf> {
        let _ = (session_dir, id);
        tracing::warn!("{SESSION_PERSISTENCE_DISABLED}");
        None
    }

    // ------------------------------------------------------------------
    // Accessors
    // ------------------------------------------------------------------

    /// The planned/actual session file path. The file may not exist yet (the
    /// creation rule defers it to the first user/assistant message).
    pub fn path(&self) -> &Path {
        self.session_file.as_deref().unwrap_or(Path::new(""))
    }

    /// The session file path when persisting (`None` for in-memory sessions).
    pub fn session_file(&self) -> Option<&Path> {
        self.session_file.as_deref()
    }

    pub fn header(&self) -> Option<&SessionHeader> {
        self.file_entries
            .iter()
            .find(|entry| entry.is_header())
            .and_then(|entry| entry.as_header())
    }

    pub fn id(&self) -> &str {
        &self.session_id
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// Upstream `getMissingSessionCwdIssue` (session-cwd.ts:14-33): the stored
    /// session's working directory no longer exists. `None` for in-memory
    /// sessions, a missing header cwd, or an existing directory.
    pub fn missing_session_cwd(&self) -> Option<MissingSessionCwd> {
        let file = self.session_file.as_deref()?;
        let cwd = self.cwd();
        if cwd.is_empty() || Path::new(cwd).exists() {
            return None;
        }
        Some(MissingSessionCwd {
            session_file: file.to_path_buf(),
            session_cwd: cwd.to_owned(),
        })
    }

    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// The caller-supplied session directory, or `None` when this manager
    /// stores in the cwd's DEFAULT directory (upstream v1.8.0
    /// `getCustomSessionDir()`, `session-manager.ts:1171-1174`).
    ///
    /// A directory equal to the cwd's default is reported as default storage,
    /// exactly as `list()` and `continueRecent()` treat it, so a caller that
    /// passes the computed default explicitly still gets the unfiltered
    /// listing behavior.
    pub fn get_custom_session_dir(&self) -> Option<&Path> {
        self.custom_session_dir.as_deref()
    }

    /// Whether this manager writes to the cwd's default session directory
    /// (upstream v1.8.0 `usesDefaultSessionDir()`, `session-manager.ts:1176-
    /// 1178`). The cwd-filter split of [`Self::list_sessions`] and
    /// [`Self::continue_recent`] keys on the same fact.
    pub fn uses_default_session_dir(&self) -> bool {
        self.custom_session_dir.is_none()
    }

    pub fn parent_session(&self) -> Option<&str> {
        self.header()?.parent_session.as_deref()
    }
}

/// Transcript files [`SessionManager::list_session_headers`] has OPENED,
/// `#[doc(hidden)]` test/profiling probe. Distinct from
/// [`SESSION_HEADER_LIST_FILE_READS`] (which counts files whose header was
/// scanned): this one counts real `File::open` calls, so "one open per
/// session" is assertable. It was 2 per file before the header listing moved
/// the activity tail onto the same handle.
pub(crate) static SESSION_HEADER_LIST_OPENS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[allow(dead_code)] // read by the test/profiling harness
/// Number of transcript files the header-only listing has opened (probe).
#[doc(hidden)]
pub fn session_header_list_opens() -> u64 {
    SESSION_HEADER_LIST_OPENS.load(Ordering::Relaxed)
}

#[allow(dead_code)] // read by the test/profiling harness
/// Reset [`session_header_list_opens`] (test probe).
#[doc(hidden)]
pub fn reset_session_header_list_opens() {
    SESSION_HEADER_LIST_OPENS.store(0, Ordering::Relaxed);
}
