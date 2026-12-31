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
    /// A lock whose on-disk mtime is younger than `LOCK_REFRESH_INTERVAL` is
    /// left alone; an older one is refreshed through a handle whose token is
    /// verified, so a lock replaced between the two operations is never
    /// refreshed by this owner. The decision reads the file's mtime on every
    /// append (an in-memory-clock throttle would miss a lock that went stale
    /// underneath the writer, which the retention tests pin).
    pub(crate) fn touch(&self) {
        if let Ok(metadata) = std::fs::symlink_metadata(&self.path) {
            let young = metadata
                .modified()
                .ok()
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age < LOCK_REFRESH_INTERVAL);
            if young {
                return;
            }
        }
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
        else {
            // No lock to refresh (externally removed): the next append retries.
            return;
        };
        let mut content = String::new();
        if std::io::Read::read_to_string(&mut &file, &mut content).is_err()
            || !content.contains(&format!("token={}", self.token))
        {
            return;
        }
        let _ = file.set_times(std::fs::FileTimes::new().set_modified(SystemTime::now()));
    }
}
