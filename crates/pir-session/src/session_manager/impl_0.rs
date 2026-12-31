use super::*;

impl SessionManager {
    pub(crate) fn new(
        cwd: &str,
        session_dir: &Path,
        session_file: Option<PathBuf>,
        persist: bool,
        new_session_options: Option<NewSessionOptions>,
        preloaded_file_entries: Option<Vec<FileEntry>>,
    ) -> crate::Result<Self> {
        // `session` feature OFF: this build has no JSONL reader/writer. Every
        // file-backed constructor funnels through here, so this is the ONE
        // degradation seam: asking for a file fails with the typed notice, and
        // asking for a session (persist == false, or `create`, which the
        // feature-off twins below route here) gets a fully working in-memory
        // manager whose `session_file()` is `None`.
        #[cfg(not(feature = "session"))]
        {
            // No JSONL reader exists in this build, so a preloaded entry list
            // has no consumer; keep the parameter for the shared constructor
            // signature without a dead-code/unused-variable warning.
            let _ = preloaded_file_entries;
            if session_file.is_some() || persist {
                if session_file.is_some() {
                    return Err(anyhow::anyhow!(SESSION_PERSISTENCE_DISABLED));
                }
                tracing::warn!("{SESSION_PERSISTENCE_DISABLED}");
            }
            Self::new_in_memory_only(cwd, session_dir, new_session_options)
        }
        #[cfg(feature = "session")]
        {
            Self::new_with_persistence(
                cwd,
                session_dir,
                session_file,
                persist,
                new_session_options,
                preloaded_file_entries,
            )
        }
    }

    /// Build a working, never-persisted manager (the `session`-feature-off
    /// shape of every constructor). Kept separate so the enabling path above is
    /// byte-identical to the pre-gate code.
    #[cfg(not(feature = "session"))]
    pub(crate) fn new_in_memory_only(
        cwd: &str,
        session_dir: &Path,
        new_session_options: Option<NewSessionOptions>,
    ) -> crate::Result<Self> {
        let mut manager = Self {
            session_id: String::new(),
            session_file: None,
            // Upstream's constructor classifies the requested directory here:
            // the cwd's own default counts as default storage, so asking for
            // it explicitly must NOT mark a custom directory.
            custom_session_dir: custom_session_dir_of(&resolve_path_str(cwd), session_dir),
            session_dir: session_dir.to_path_buf(),
            cwd: resolve_path_str(cwd),
            persist: false,
            writer_lock: None,
            create_lock: None,
            flushed: false,
            append_file: None,
            append_len: 0,
            append_identity: None,
            file_entries: Vec::new(),
            unparsed_raw_lines: Vec::new(),
            by_id: HashMap::new(),
            entry_positions: HashMap::new(),
            storage_generation: next_storage_generation(),
            tool_schema_intern: HashMap::new(),
            labels_by_id: BTreeMap::new(),
            label_timestamps_by_id: BTreeMap::new(),
            leaf_id: None,
            append_failure: None,
            append_failure_after: 0,
            append_failure_persistent: false,
            append_failure_only_tool_results: false,
            append_stall: None,
            widen_stall: None,
            projection_builds: AtomicU64::new(0),
            prefix_entries_visited: AtomicU64::new(0),
            paged: None,
            live_tail_trim: None,
            live_trimmed: false,
            resident_anchor_id: None,
        };
        manager.new_session(new_session_options)?;
        Ok(manager)
    }

    #[cfg(feature = "session")]
    pub(crate) fn new_with_persistence(
        cwd: &str,
        session_dir: &Path,
        session_file: Option<PathBuf>,
        persist: bool,
        new_session_options: Option<NewSessionOptions>,
        preloaded_file_entries: Option<Vec<FileEntry>>,
    ) -> crate::Result<Self> {
        let cwd = resolve_path_str(cwd);
        // v1.8.0: the directory is created LAZILY, when the first session file
        // is written, instead of eagerly in the constructor — a manager that
        // never persists (or a `--help`-style run that builds one and exits)
        // must not litter the filesystem.
        let mut manager = Self {
            session_id: String::new(),
            session_file: None,
            custom_session_dir: custom_session_dir_of(&cwd, session_dir),
            session_dir: session_dir.to_path_buf(),
            cwd,
            persist,
            flushed: false,
            writer_lock: None,
            create_lock: None,
            append_file: None,
            append_len: 0,
            append_identity: None,
            file_entries: Vec::new(),
            unparsed_raw_lines: Vec::new(),
            by_id: HashMap::new(),
            entry_positions: HashMap::new(),
            storage_generation: next_storage_generation(),
            tool_schema_intern: HashMap::new(),
            labels_by_id: BTreeMap::new(),
            label_timestamps_by_id: BTreeMap::new(),
            leaf_id: None,
            append_failure: None,
            append_failure_after: 0,
            append_failure_persistent: false,
            append_failure_only_tool_results: false,
            append_stall: None,
            widen_stall: None,
            projection_builds: AtomicU64::new(0),
            prefix_entries_visited: AtomicU64::new(0),
            paged: None,
            live_tail_trim: None,
            live_trimmed: false,
            resident_anchor_id: None,
            page_cache: None,
        };
        match session_file {
            Some(path) => manager.set_session_file(&path, preloaded_file_entries)?,
            None => match preloaded_file_entries {
                Some(entries) if !entries.is_empty() => {
                    manager.load_entries(entries, new_session_options)?
                }
                _ => {
                    manager.new_session(new_session_options)?;
                }
            },
        }
        Ok(manager)
    }

    /// Re-acquire the writer-presence lock for the current `session_file`.
    /// Releases any previous lock first; best-effort (a fresh foreign lock is
    /// honored, not overwritten).
    ///
    /// A planned-but-not-yet-materialized session has no transcript for
    /// retention to protect, so no lock is created for it here: the first
    /// write ([`Self::persist_entry`]) or rewrite ([`Self::rewrite_file`])
    /// calls [`Self::ensure_writer_lock`] before creating the file. A manager
    /// that only planned a path (the extension host's `SessionManager.create`)
    /// therefore does not leave a live `.<name>.jsonl.lock` next to a session
    /// another process materialized from the same planned path.
    pub(crate) fn refresh_writer_lock(&mut self) {
        self.writer_lock = None;
        if !self.persist {
            return;
        }
        if let Some(path) = self.session_file.clone() {
            if path.exists() {
                self.writer_lock = SessionWriterLock::acquire(&path);
            }
        }
    }

    /// Refuse to attach a second writer to an EXISTING session whose
    /// `.<name>.jsonl.lock` names another live process.
    ///
    /// [`Self::refresh_writer_lock`] deliberately proceeds without the lock
    /// when a live owner exists, so history previews and read-only opens stay
    /// possible. Every host that will append to the session (print, TUI,
    /// RPC, remote attach) must call this after opening: otherwise a second
    /// process silently interleaves its turns into the live transcript
    /// (A28-F01). A lock owned by this same process is allowed: opening the
    /// current session a second time for `/fork`/`/export` is a same-process
    /// read, not another writer.
    ///
    /// A lock whose owner is PROVABLY DEAD never blocks (A27 P0): the caller
    /// reclaims it and takes the guard itself. The open-time attempt in
    /// [`Self::refresh_writer_lock`] can lose a race the open cannot control —
    /// a third-party handle opened without `FILE_SHARE_DELETE` (a scanner,
    /// indexer or reader) makes the unlink fail with a sharing violation, and
    /// the outgoing owner's last `touch()` can land between two inspection
    /// snapshots (PIR-TUI-025). Retrying here is what turns that transient
    /// filesystem condition into a successful resume instead of a refusal
    /// that accuses the dead pid of "still using" the session.
    pub fn ensure_exclusive_writer(&mut self) -> crate::Result<()> {
        if !self.persist {
            return Ok(());
        }
        let Some(path) = self.session_file.clone() else {
            return Ok(());
        };
        if !path.exists() || self.writer_lock.is_some() {
            return Ok(());
        }
        let Some(lock_path) = retention::session_lock_path(&path) else {
            // No sidecar path can be derived (non-UTF-8 session file name):
            // there is nothing another writer could be holding.
            return Ok(());
        };
        // Bounded retry on the DEAD-owner path only; a live/foreign/unparseable
        // owner breaks out immediately and falls through to the refusal.
        const RECLAIM_ATTEMPTS: u64 = 4;
        for attempt in 0..RECLAIM_ATTEMPTS {
            if !retention::session_lock_owner_is_provably_dead(&lock_path) {
                break;
            }
            if retention::reclaim_provably_dead_session_lock(&lock_path) {
                if let Some(lock) = SessionWriterLock::acquire(&path) {
                    self.writer_lock = Some(lock);
                    return Ok(());
                }
            }
            if attempt + 1 < RECLAIM_ATTEMPTS {
                // A sharing violation is transient (the holder closes its
                // handle); back off a few ms and re-inspect instead of
                // reporting the dead owner as a competing writer.
                std::thread::sleep(std::time::Duration::from_millis(2 * (attempt + 1)));
            }
        }
        // One last acquisition attempt: a reclaimer may have released the file
        // after the loop's final probe.
        if let Some(lock) = SessionWriterLock::acquire(&path) {
            self.writer_lock = Some(lock);
            return Ok(());
        }
        if !lock_path.exists() {
            // The lock vanished after all (its holder was the dead owner or a
            // reclaimer): nothing blocks this writer.
            return Ok(());
        }
        let owner = retention::session_lock_owner_pid(&lock_path);
        if owner == Some(std::process::id()) {
            return Ok(());
        }
        if retention::session_lock_owner_is_provably_dead(&lock_path) {
            // The owner is gone; the only reason the file is still here is an
            // unrelated process holding it open without delete sharing. Such a
            // file cannot protect a live writer, so it must not refuse this
            // resume. Proceed without the advisory guard: the transcript gets
            // a fresh mtime immediately, which keeps retention's
            // `ACTIVE_WRITE_SAFETY_WINDOW` protection in force.
            tracing::warn!(
                session_id = %self.session_id,
                lock = %lock_path.display(),
                "session lock belongs to a dead process but cannot be reclaimed; \
                 proceeding without the advisory lock"
            );
            return Ok(());
        }
        match owner {
            Some(pid) => anyhow::bail!(
                "Session '{}' is already in use by another process (pid {pid}); \
                 refusing to create a second writer for the same session id",
                self.session_id
            ),
            None => anyhow::bail!(
                "Session '{}' is already in use by another process; \
                 refusing to create a second writer for the same session id",
                self.session_id
            ),
        }
    }

    pub(crate) fn ensure_writer_lock(&mut self) {
        if !self.persist {
            return;
        }
        if let Some(lock) = self.writer_lock.as_mut() {
            if lock.still_owned() {
                return;
            }
            // The lock disappeared or belongs to someone else; drop it (Drop
            // will not delete a foreign lock) and try to acquire again.
            self.writer_lock = None;
        }
        if let Some(path) = self.session_file.clone() {
            self.writer_lock = SessionWriterLock::acquire(&path);
        }
    }

    /// Take the cross-process claim for an explicit session id. Unlike the
    /// per-file writer lock (a prune guard), a live holder here is a hard
    /// error: two managers must never materialize two transcripts for one id.
    pub(crate) fn acquire_create_lock(
        session_dir: &Path,
        id: &str,
    ) -> crate::Result<SessionWriterLock> {
        let Some(lock_path) = retention::session_id_lock_path(session_dir, id) else {
            anyhow::bail!("invalid session id '{id}'");
        };
        if let Some(lock) = SessionWriterLock::acquire_at(lock_path.clone()) {
            return Ok(lock);
        }
        match retention::session_lock_owner_pid(&lock_path) {
            Some(pid) => anyhow::bail!(
                "Session '{id}' is already in use by another process (pid {pid}); \
                 refusing to create a second writer for the same session id"
            ),
            None => anyhow::bail!(
                "Session '{id}' is already in use by another process; \
                 refusing to create a second writer for the same session id"
            ),
        }
    }

    /// Refresh the lock mtime after a successful append/rewrite (throttled to
    /// `LOCK_REFRESH_INTERVAL`; see [`SessionWriterLock::touch`]).
    pub(crate) fn touch_writer_lock(&self) {
        if let Some(lock) = &self.writer_lock {
            lock.touch();
        }
    }

    /// Re-arm the writer lock's throttled ownership probe after a failed
    /// write: the next attempt re-reads the lock file instead of trusting an
    /// answer cached before the failure.
    pub(crate) fn reprobe_writer_lock(&mut self) {
        if let Some(lock) = self.writer_lock.as_mut() {
            lock.reprobe();
        }
    }

    /// Switch to a different session file (used for resume and branching).
    pub fn set_session_file(
        &mut self,
        path: &Path,
        preloaded: Option<Vec<FileEntry>>,
    ) -> crate::Result<()> {
        // Any cached append handle belongs to the previous file.
        self.clear_append_handle();
        // Switching to an explicit path abandons any pending id-creation
        // claim; the path itself is the rendezvous from here on.
        self.create_lock = None;
        // Parsed prefix pages are keyed by path, but a manager switching files
        // has no use for the outgoing session's cache; dropping it returns the
        // memory immediately.
        #[cfg(feature = "session")]
        {
            self.page_cache = None;
        }
        // M26: the tail-window state describes the OLD file. Leaving it set
        // after a switch kept a fully loaded replacement "paged": whole-file
        // rewrites were refused, `has_system_message` answered from the stale
        // skip flag, and the next prompt tried to widen a window that no
        // longer names anything. Every armed tail window belongs to the
        // outgoing transcript.
        self.paged = None;
        self.live_trimmed = false;
        self.resident_anchor_id = None;
        self.session_file = Some(path.to_path_buf());
        self.refresh_writer_lock();
        if path.exists() {
            let entries = match preloaded {
                Some(entries) => {
                    // Preloaded entries carry no unparsed raw lines of their own.
                    self.unparsed_raw_lines.clear();
                    entries.into_iter().map(Arc::new).collect()
                }
                None => {
                    let mut loaded = load_entries_retrying_transient_empties(path)?;
                    // The raw undeserializable lines move out (no clone); the
                    // parse result is consumed right below.
                    self.unparsed_raw_lines = std::mem::take(&mut loaded.unparsed_lines);
                    if !self.unparsed_raw_lines.is_empty() {
                        tracing::warn!(
                            "session {} contains {} undeserializable line(s); \
                             migration rewrites are refused to preserve them",
                            path.display(),
                            self.unparsed_raw_lines.len()
                        );
                    }
                    loaded.into_shared_entries()
                }
            };
            if entries.is_empty() {
                // Empty file: initialize with a valid header. A non-empty file
                // that did not parse must fail without modifying it.
                if std::fs::metadata(path)?.len() > 0 {
                    anyhow::bail!("Session file is not a valid pi session: {}", path.display());
                }
                self.unparsed_raw_lines.clear();
                self.new_session(None)?;
                self.session_file = Some(path.to_path_buf());
                self.refresh_writer_lock();
                self.rewrite_file()?;
                self.flushed = true;
                return Ok(());
            }
            self.load_shared_entries(entries, None)?;
            self.flushed = true;
        } else {
            self.unparsed_raw_lines.clear();
            self.new_session(None)?;
            // Preserve the explicit path (the `--session` flag).
            self.session_file = Some(path.to_path_buf());
            self.refresh_writer_lock();
        }
        Ok(())
    }

    /// Reset to a fresh session (upstream `newSession`): new header, empty
    /// tree, planned file name; nothing is written yet.
    pub fn new_session(
        &mut self,
        options: Option<NewSessionOptions>,
    ) -> crate::Result<Option<PathBuf>> {
        let options = options.unwrap_or_default();
        if let Some(id) = &options.id {
            assert_valid_session_id(id)?;
        }
        let session_id = options.id.clone().unwrap_or_else(new_session_id);
        if self.session_id != session_id {
            // Switching away from an explicit id abandons its creation claim
            // (the old transcript, if any, remains addressable by its file).
            self.create_lock = None;
        }
        self.session_id = session_id;
        let timestamp = iso_from_ms(now_ms());
        let header =
            SessionHeader::new(self.session_id.clone(), self.cwd.clone(), timestamp.clone())
                .with_parent(options.parent_session.clone());
        self.file_entries = vec![Arc::new(FileEntry::Session(header))];
        self.unparsed_raw_lines.clear();
        self.by_id.clear();
        self.entry_positions.clear();
        self.tool_schema_intern.clear();
        self.labels_by_id.clear();
        self.label_timestamps_by_id.clear();
        self.leaf_id = None;
        self.flushed = false;
        // The new session has no file yet (and may reuse the old path).
        self.clear_append_handle();
        // A fresh transcript is complete in memory; drop any tail-window
        // state inherited from the outgoing session.
        self.paged = None;
        self.live_trimmed = false;
        self.resident_anchor_id = None;
        #[cfg(feature = "session")]
        {
            self.page_cache = None;
        }

        if self.persist {
            let file_timestamp = timestamp.replace([':', '.'], "-");
            let path = self
                .session_dir
                .join(format!("{file_timestamp}_{}.jsonl", self.session_id));
            self.session_file = Some(path);
        }
        self.refresh_writer_lock();
        Ok(self.session_file.clone())
    }

    pub(crate) fn load_entries(
        &mut self,
        entries: Vec<FileEntry>,
        options: Option<NewSessionOptions>,
    ) -> crate::Result<()> {
        let entries: Vec<Arc<FileEntry>> = entries.into_iter().map(Arc::new).collect();
        self.load_shared_entries(entries, options)
    }

    /// [`Self::load_entries`] over ALREADY SHARED entries: the paged open
    /// hands over the tail page's own `Arc<FileEntry>` handles, so loading a
    /// resident window never deep-clones every stored tool result just to
    /// wrap the copies in new `Arc`s. Only compaction entries need mutable
    /// access (for `toolsAdded` interning); `Arc::make_mut` clones at most
    /// that one entry, never the transcript.
    pub(crate) fn load_shared_entries(
        &mut self,
        mut entries: Vec<Arc<FileEntry>>,
        options: Option<NewSessionOptions>,
    ) -> crate::Result<()> {
        // Upstream `_loadEntries` searches the WHOLE list for the session
        // header (`entries.find((e) => e.type === "session")`), not just the
        // first entry.
        let header = entries.iter().find_map(|entry| entry.as_header()).cloned();
        // A full entry list is authoritative: any pinned compaction anchor
        // belongs to a previous (trimmed) window.
        self.resident_anchor_id = None;
        match header {
            Some(header) => {
                self.session_id = header.id.clone();
                // Upstream `open` adopts the session header cwd.
                self.cwd = resolve_path_str(&header.cwd);
                self.tool_schema_intern.clear();
                for entry in &mut entries {
                    if matches!(entry.as_ref(), FileEntry::Compaction(_)) {
                        self.intern_compaction_tools(Arc::make_mut(entry));
                    }
                }
                self.file_entries = entries;
                if self.migrate_to_current_version() {
                    // Never erase undeserializable lines: refuse the rewrite
                    // when the file carried any (upstream keeps unknown data;
                    // a rewrite from the parsed subset would drop it).
                    if self.unparsed_raw_lines.is_empty() {
                        self.rewrite_file()?;
                    } else {
                        tracing::warn!(
                            "session {} holds undeserializable lines; migration \
                             applied in memory but the file was NOT rewritten",
                            self.session_file
                                .as_deref()
                                .map(Path::display)
                                .unwrap_or_else(|| Path::new("?").display())
                        );
                    }
                }
            }
            None => {
                self.new_session(options)?;
                for entry in &mut entries {
                    if matches!(entry.as_ref(), FileEntry::Compaction(_)) {
                        self.intern_compaction_tools(Arc::make_mut(entry));
                    }
                }
                self.file_entries.extend(entries);
            }
        }
        self.build_index();
        Ok(())
    }

    /// Migrate v1/v2 sessions in place (upstream `migrateToCurrentVersion`).
    /// v1 → v2 adds the id/parentId tree (ids and linear parent chaining are
    /// assigned ONLY where missing, upstream `migrateV1ToV2`) and converts
    /// compaction `firstKeptEntryIndex` to `firstKeptEntryId`; v2 → v3 ONLY
    /// bumps the header version and renames the `hookMessage` message role to
    /// `custom` (the rename itself happens at parse time in
    /// `load_entries_from_file` so the migrated messages deserialize; upstream
    /// `migrateV2ToV3`) — a v2 file's id/parentId branch structure is
    /// preserved untouched.
    pub(crate) fn migrate_to_current_version(&mut self) -> bool {
        let version = self
            .file_entries
            .iter()
            .find(|entry| entry.is_header())
            .and_then(|entry| entry.as_header())
            .and_then(|header| header.version)
            .unwrap_or(1);
        if version >= CURRENT_SESSION_VERSION {
            return false;
        }
        if version < 2 {
            // v1 → v2 (upstream `migrateV1ToV2`): entries carry no ids, so
            // assign them and chain the linear parent tree; the chaining is
            // skipped for any entry that already has an id so an existing
            // structure is never re-linked.
            let mut used_ids: std::collections::HashSet<String> = self
                .file_entries
                .iter()
                .filter_map(|entry| entry.id())
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect();
            let mut previous_id: Option<String> = None;
            for entry in &mut self.file_entries {
                // Only the migration path mutates stored entries; `make_mut`
                // clones (at most) the single entry being migrated.
                match Arc::make_mut(entry) {
                    FileEntry::Session(header) => header.version = Some(CURRENT_SESSION_VERSION),
                    FileEntry::Message(MessageEntry { id, parent_id, .. })
                    | FileEntry::ThinkingLevelChange(ThinkingLevelChangeEntry {
                        id,
                        parent_id,
                        ..
                    })
                    | FileEntry::ModelChange(ModelChangeEntry { id, parent_id, .. })
                    | FileEntry::Usage(UsageEntry { id, parent_id, .. })
                    | FileEntry::Compaction(CompactionEntry { id, parent_id, .. })
                    | FileEntry::BranchSummary(BranchSummaryEntry { id, parent_id, .. })
                    | FileEntry::Custom(CustomEntry { id, parent_id, .. })
                    | FileEntry::CustomMessage(CustomMessageEntry { id, parent_id, .. })
                    | FileEntry::ContextEdit(ContextEditEntry { id, parent_id, .. })
                    | FileEntry::Label(LabelEntry { id, parent_id, .. })
                    | FileEntry::SessionInfo(SessionInfoEntry { id, parent_id, .. }) => {
                        if id.is_empty() {
                            let new_id = loop {
                                let candidate = new_entry_id();
                                if !used_ids.contains(&candidate) {
                                    break candidate;
                                }
                            };
                            used_ids.insert(new_id.clone());
                            *id = new_id;
                            *parent_id = previous_id.clone();
                        }
                        previous_id = Some(id.clone());
                    }
                }
            }
            // Convert compaction firstKeptEntryIndex → firstKeptEntryId.
            let entry_ids: Vec<Option<String>> = self
                .file_entries
                .iter()
                .map(|entry| entry.id().map(str::to_owned))
                .collect();
            for entry in &mut self.file_entries {
                if let FileEntry::Compaction(compaction) = Arc::make_mut(entry) {
                    if let Some(first_kept_index) = compaction.first_kept_entry_index.take() {
                        if let Some(Some(target)) = entry_ids.get(first_kept_index as usize) {
                            compaction.first_kept_entry_id = target.clone();
                        }
                    }
                }
            }
        }
        // v2 → v3 (and the v1 → v3 header bump): only the version changes.
        // The `hookMessage` → `custom` role rename happens at parse time; no
        // id/parentId mutation, so a v2 branch tree survives the migration.
        for entry in &mut self.file_entries {
            if let FileEntry::Session(header) = Arc::make_mut(entry) {
                header.version = Some(CURRENT_SESSION_VERSION);
            }
        }
        true
    }

    pub(crate) fn build_index(&mut self) {
        // Every call replaces the whole resident list from storage (load/
        // replace, widen, live-trim, branched session): take a fresh
        // process-unique generation so identity-keyed consumer caches (R7's
        // branch text) refuse a splice over a same-path reload of an
        // externally edited file (PIR-BIN-105) — and can never collide with
        // another manager instance over the same path (PIR-BIN-108).
        self.storage_generation = next_storage_generation();
        self.by_id.clear();
        self.entry_positions.clear();
        // Exact capacity: the index has one slot per non-header resident
        // entry. A `BTreeMap` node per 11 entries plus per-key String clones
        // was measurable on a full widen; `HashMap` with the exact entry count
        // allocates one table and keeps the same O(1) lookups (no caller
        // iterates `by_id` in order).
        self.by_id.reserve(self.file_entries.len());
        self.entry_positions.reserve(self.file_entries.len());
        self.labels_by_id.clear();
        self.label_timestamps_by_id.clear();
        self.leaf_id = None;
        for (position, entry) in self.file_entries.iter().enumerate() {
            if entry.is_header() {
                continue;
            }
            let id = entry.entry_id().to_owned();
            self.by_id.insert(id.clone(), entry.clone());
            self.entry_positions.insert(id.clone(), position);
            self.leaf_id = Some(id);
            if let FileEntry::Label(label) = entry.as_ref() {
                let target = label.target_id.clone();
                // An empty label clears like a missing one (upstream `if (label)`).
                match label.label.as_deref().filter(|text| !text.is_empty()) {
                    Some(text) => {
                        self.labels_by_id.insert(target.clone(), text.to_owned());
                        self.label_timestamps_by_id
                            .insert(target, label.timestamp.clone());
                    }
                    None => {
                        self.labels_by_id.remove(&target);
                        self.label_timestamps_by_id.remove(&target);
                    }
                }
            }
        }
    }

    /// Refuse a whole-file rewrite on a paged manager BEFORE the caller
    /// mutates anything.
    ///
    /// Never write a tail window back as if it were the whole session: a
    /// rewrite (migration, branch-to-new-file) would silently drop the unread
    /// prefix. Callers that need a rewrite widen first (`widen_to_full`).
    /// APPEND paths are unaffected. This is shared by [`Self::rewrite_file`]
    /// and [`Self::create_branched_session`] so both refuse with the same
    /// honest error — the branch path must bail at its TOP, because by the
    /// time its final `rewrite_file` runs it has already replaced the
    /// entries/id/path with a truncated transcript.
    pub(crate) fn reject_paged_rewrite(&self) -> crate::Result<()> {
        if self.paged.is_some() {
            anyhow::bail!(
                "session {} is open as a tail page; reopen it fully before rewriting",
                self.session_file
                    .as_deref()
                    .map(Path::display)
                    .unwrap_or_else(|| Path::new("?").display())
            );
        }
        Ok(())
    }
}
