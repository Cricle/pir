use super::*;

impl SessionWriterLock {
    pub(crate) fn acquire(session_file: &Path) -> Option<Self> {
        Self::acquire_at(retention::session_lock_path(session_file)?)
    }

    /// Acquire the lock at `lock_path`. `create_new` makes acquisition
    /// atomic; a live lock yields `None`, a stale one is reclaimed and
    /// retried.
    pub fn acquire_at(lock_path: PathBuf) -> Option<Self> {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        let token = format!("{}-{}", std::process::id(), now_ms());
        let host = retention::current_host_id();
        let start_token = retention::process_start_token(std::process::id());
        // A stale lock from a crashed process is reclaimed; a live one
        // belongs to a live writer and this manager proceeds without it
        // (opening a session must stay possible; the lock is a prune guard,
        // not a mutual-exclusion gate for readers).
        for _ in 0..3 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut file) => {
                    use std::io::Write as _;
                    let mut content = format!(
                        "pid={}\ntoken={token}\nstarted={}",
                        std::process::id(),
                        now_ms()
                    );
                    if let Some(host) = &host {
                        content.push_str(&format!("\nhost={host}"));
                    }
                    if let Some(start_token) = start_token {
                        content.push_str(&format!("\nstart={start_token}"));
                    }
                    content.push('\n');
                    // A lock file is meaningful only once its BODY is there.
                    // An empty/truncated lock cannot be parsed as an owner, so
                    // every later attempt classifies it `Live` (never
                    // reclaimable) and the session becomes permanently
                    // unresumable. Publishing is therefore all-or-nothing: a
                    // failed body write removes the file and reports "no lock"
                    // rather than leaving an unparseable tombstone.
                    if let Err(error) = file
                        .write_all(content.as_bytes())
                        .and_then(|()| file.flush())
                    {
                        tracing::warn!(
                            path = %lock_path.display(),
                            %error,
                            "could not write the writer-lock body; the lock was removed instead of published unparseable"
                        );
                        drop(file);
                        let _ = std::fs::remove_file(&lock_path);
                        return None;
                    }
                    return Some(Self {
                        path: lock_path,
                        token,
                        // The first write after acquisition probes the file it
                        // just created; later ones are throttled.
                        probed_at: None,
                        // Acquisition just wrote the body, so the lock's mtime
                        // is maximally young: the first heartbeat is due one
                        // cadence from now (`heartbeat_ticks == 0`).
                        started: std::time::Instant::now(),
                        heartbeat_ticks: std::sync::atomic::AtomicU64::new(0),
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    match retention::session_lock_snapshot(&lock_path).state {
                        retention::SessionLockState::Live => {
                            // A dead owner's lock is reclaimable immediately,
                            // even inside the conservative stale-age window:
                            // a normal TUI `/quit` leaves the file behind and
                            // the next `--continue`/resume must not be locked
                            // out for an hour (A27 P0). Live, foreign-host and
                            // unparseable locks stay untouched.
                            if !retention::reclaim_provably_dead_session_lock(&lock_path) {
                                return None;
                            }
                        }
                        retention::SessionLockState::Missing => continue,
                        retention::SessionLockState::Stale => {
                            if !retention::reclaim_stale_session_lock(&lock_path) {
                                // Another reclaimer won or the lock changed:
                                // the next loop iteration re-inspects it.
                                continue;
                            }
                        }
                    }
                }
                Err(_) => return None,
            }
        }
        None
    }

    /// Whether the lock file still exists with this owner's token.
    ///
    /// Probed at most once per `LOCK_REFRESH_INTERVAL`: the file can only stop
    /// naming this owner through an external delete/replace (a live pid is
    /// never reclaimed), and [`Self::reprobe`] re-arms the read after every
    /// failed write, so no append can be attempted against a lock this manager
    /// no longer owns for longer than one cadence.
    pub(crate) fn still_owned(&mut self) -> bool {
        if self
            .probed_at
            .is_some_and(|probed| probed.elapsed() < LOCK_REFRESH_INTERVAL)
        {
            return true;
        }
        self.probed_at = Some(std::time::Instant::now());
        std::fs::read_to_string(&self.path)
            .is_ok_and(|content| content.contains(&format!("token={}", self.token)))
    }

    /// Re-arm the throttled ownership probe ([`Self::still_owned`]) so the
    /// next write re-reads the lock file instead of trusting an answer from
    /// before a failed write.
    pub(crate) fn reprobe(&mut self) {
        self.probed_at = None;
    }

    /// Refresh the lock mtime after a successful append/rewrite. The pid probe
    /// is the primary liveness signal; touching the lock keeps its age young
    /// as a second layer and keeps diagnostics honest. Best-effort: a failed
    /// touch must not fail the transcript write.
    ///
    /// Throttled to `LOCK_REFRESH_INTERVAL` on an IN-MEMORY monotonic clock:
    /// back-to-back appended rows cost one atomic load (no `stat`, no open),
    /// while a lock whose last heartbeat is older than the cadence is
    /// refreshed immediately. The old shape stat-ed the lock file's mtime on
    /// every row (22 us p50) to decide the same thing. Only this heartbeat
    /// WRITE is throttled: the transcript under the append handle is checked
    /// on every append, and [`Self::still_owned`] keeps its own cadence.
    ///
    /// The token is re-read through the same handle that gets its mtime set
    /// refreshed: a lock replaced between the two operations must not have its
    /// mtime refreshed by this owner.
    pub(crate) fn touch(&self) {
        let now = self.started.elapsed().as_nanos() as u64;
        let last = self
            .heartbeat_ticks
            .load(std::sync::atomic::Ordering::Relaxed);
        if now.saturating_sub(last) < LOCK_REFRESH_INTERVAL.as_nanos() as u64 {
            return;
        }
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
        else {
            // No lock to refresh (externally removed): leave the heartbeat due
            // so the next append retries, exactly like the old stat failure.
            return;
        };
        let mut content = String::new();
        let verified = std::io::Read::read_to_string(&mut &file, &mut content)
            .map(|_bytes| content.contains(&format!("token={}", self.token)))
            .unwrap_or(false);
        if verified {
            let _ = file.set_times(std::fs::FileTimes::new().set_modified(SystemTime::now()));
        }
        // Either the refresh happened or this owner is not the lock's owner
        // any more (a foreign lock must not be refreshed). Both ways the
        // heartbeat is due again only after one cadence: ownership is the
        // business of `still_owned`, which re-probes on its own interval and
        // after every failed write.
        self.heartbeat_ticks
            .store(now, std::sync::atomic::Ordering::Relaxed);
    }
}
