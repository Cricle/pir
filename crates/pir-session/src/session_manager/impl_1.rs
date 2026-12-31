use super::*;

impl SessionManager {
    pub(crate) fn rewrite_file(&mut self) -> crate::Result<()> {
        // The rewrite replaces the file, so any cached append handle would
        // point at the superseded file and silently drop later appends: drop
        // it first. The next append reopens lazily.
        self.clear_append_handle();
        self.reject_paged_rewrite()?;
        if !self.persist {
            return Ok(());
        }
        let Some(path) = self.session_file.clone() else {
            return Ok(());
        };
        // A rewrite can materialize a planned session (branch-to-new-file) or
        // replace an existing one. Take the writer-presence lock before the
        // file exists so retention can never observe the new transcript
        // unguarded.
        self.ensure_writer_lock();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut content = String::new();
        for entry in &self.file_entries {
            content.push_str(&serde_json::to_string(entry)?);
            content.push('\n');
        }
        // Atomic rewrite: write the full content to a same-directory temp
        // file, flush + fsync it, then rename it over the session file. A
        // crash mid-write can no longer corrupt the live session file — the
        // worst case is a leftover temp file.
        //
        // The temp name is UNIQUE per rewrite (pid + a process-local counter):
        // two writers rewriting the same session path must never share one
        // temp file, or their contents would interleave before the rename and
        // the last rename would publish a mixture of both transcripts.
        //
        // ORDERING / DURABILITY INVARIANT: the published path only ever names
        // a file whose bytes are complete and flushed. (1) the whole
        // transcript is written to the temp file and `sync_all`ed BEFORE the
        // rename, so no reader and no crash can observe a short transcript
        // under the live name; (2) the rename is one atomic
        // `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` / `rename(2)`, so the live
        // path never passes through a missing or zero-length state (the old
        // `remove_file` + rename fallback did); (3) the parent directory is
        // synced afterwards on Unix, where a rename is only durable once the
        // directory entry is. The live path is never truncated or removed
        // first, and `create_new` on the temp means a recycled pid can never
        // inherit a stale crashed writer's bytes.
        let (mut file, tmp_path) = create_new_rewrite_temp(&path)?;
        let write_result: crate::Result<()> = (|| {
            file.write_all(content.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        // The handle must be closed before the rename: Windows cannot rename a
        // file whose handle is still open without delete sharing.
        drop(file);
        let write_result = write_result.and_then(|()| {
            // `std::fs::rename` replaces an existing destination atomically on
            // Unix and on Windows (the standard library maps it to
            // `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`), so ONE call is both
            // atomic and sufficient. The previous `remove_file` fallback was
            // destructive: when the rename failed because another process held
            // the session open, removing the destination first could leave NO
            // session file at all. A failed rename now leaves the live file
            // intact and only the fully-written temp behind.
            std::fs::rename(&tmp_path, &path)?;
            sync_parent_dir(&path);
            Ok(())
        });
        if write_result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
            // Same as the append path: a failed rewrite re-arms the throttled
            // ownership probe for the next write.
            self.reprobe_writer_lock();
        } else {
            self.touch_writer_lock();
        }
        write_result
    }

    /// Whether the session contains a user or assistant message (upstream
    /// `_hasConversation`): the file is created only once it does, so a
    /// prompt survives a failed first turn.
    pub(crate) fn has_conversation(&self) -> bool {
        self.file_entries
            .iter()
            .any(|entry| entry_is_conversation(entry.as_ref()))
    }

    /// Drop the cached append handle and the identity it was opened with.
    /// The next append reopens `session_file` by path; a path that no longer
    /// exists fails exactly like the old per-append open.
    pub(crate) fn clear_append_handle(&mut self) {
        self.append_file = None;
        self.append_len = 0;
        self.append_identity = None;
    }

    /// [`Self::clear_append_handle`] as a test seam: force the next append
    /// through the reopen path without having to fake an external writer.
    #[doc(hidden)]
    pub fn drop_append_handle_for_test(&mut self) {
        self.clear_append_handle();
    }

    /// Whether the cached append handle still names the CURRENT file at
    /// `path`.
    ///
    /// A cached handle outlives an external delete/truncate/replace. The
    /// length catches delete/truncate, but an atomic [`Self::rewrite_file`]
    /// (or a branched rewrite) publishes a NEW inode; when the replacement
    /// happens to have the same length — a migration that only flips the
    /// header `version` is exactly that — a length-only check would keep
    /// appending to the unlinked old file and lose the entry. Compare the
    /// filesystem identity instead. When either side has no identity (an
    /// unsupported platform/filesystem), report a mismatch so the caller
    /// reopens by path: one extra open per append is the correct price for
    /// never writing a superseded inode.
    ///
    /// The two facts come from ONE attribute-only open
    /// ([`append_target_probe`]): the path's length AND its identity are read
    /// from the same handle, so this check still runs on EVERY row (never
    /// sampled, never throttled) at half the cost of the old shape
    /// (`fs::metadata` + `identity_at`, two path opens, 46 us p50). Reading
    /// both facts off one handle is also stricter than the old pair: the
    /// length and the identity now describe the same instant.
    pub(crate) fn append_handle_matches_path(&self, path: &Path) -> bool {
        let Some(handle_identity) = self.append_identity else {
            return false;
        };
        match append_target_probe(path) {
            Some((path_identity, path_len)) => {
                path_len == self.append_len && path_identity == handle_identity
            }
            None => false,
        }
    }

    /// Persist one new entry BEFORE the caller commits it to memory.
    ///
    /// The write is the fallible half of an append; the in-memory index
    /// (`by_id`, `file_entries`, `leaf_id`, the label maps) is committed only
    /// after it succeeds. A failed append therefore cannot leave a phantom
    /// leaf a later append parents against (the reopened file would truncate
    /// history at the missing parent), and a retry cannot duplicate the entry.
    ///
    /// Two modes, matching the file lifecycle:
    ///
    /// - **Creating** (`!flushed`): the whole transcript so far plus `entry`
    ///   is written through a `create_new` handle. A failure removes the
    ///   partially written file (nothing existed under the path before), so
    ///   no malformed line survives and the next conversation append can
    ///   create it afresh.
    /// - **Appending** (`flushed`): only `entry` is written through the
    ///   reusable handle. A failure truncates the file back to its previous
    ///   length, so a short `write_all` never leaves a partial JSONL line.
    pub(crate) fn persist_entry(&mut self, entry: &Arc<FileEntry>) -> crate::Result<()> {
        if !self.persist {
            return Ok(());
        }
        let Some(path) = self.session_file.clone() else {
            return Ok(());
        };
        // A manager that could not take the advisory lock at open time (a
        // foreign writer held it then) retries before its first write, so the
        // file it is about to create/append stays protected.
        self.ensure_writer_lock();
        // Consumed even on the file-creation path so a seam armed before the
        // first conversation append cannot fire on a later unrelated append.
        // The seam may be armed to fire after N appends (a multi-append
        // sequence like `append_startup_state` needs its SECOND append). In
        // persistent mode the armed failure survives its own firing, so every
        // later append keeps failing too.
        let scoped_out = self.append_failure_only_tool_results
            && !matches!(
                entry.as_ref(),
                FileEntry::Message(message)
                    if matches!(
                        message.message.role(),
                        "toolResult" | "tool_result" | "tool-result"
                    )
            );
        let failure = if scoped_out {
            None
        } else if self.append_failure_after > 0 {
            self.append_failure_after -= 1;
            None
        } else if self.append_failure_persistent {
            self.append_failure
        } else {
            self.append_failure.take()
        };
        // Test/profiling seam: sleep where the blocking write happens. The
        // async entry point runs this on the blocking pool, so the runtime
        // stays responsive; a synchronous caller would block its own thread.
        if let Some(stall) = self.append_stall.take() {
            std::thread::sleep(stall);
        }
        if !self.flushed {
            if !self.has_conversation() && !entry_is_conversation(entry.as_ref()) {
                return Ok(());
            }
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // `wx` semantics: fail if the file appeared meanwhile.
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|error| {
                    anyhow::anyhow!("cannot create session {}: {error}", path.display())
                })?;
            use std::io::Write;
            let mut written = 0u64;
            let write_result: crate::Result<()> = (|| {
                for existing in &self.file_entries {
                    // Serialize straight into the one row buffer that is
                    // written (no intermediate `String` + copy), one write per
                    // row: see `encode_entry_row` / `write_json_row_counted`.
                    let row = encode_entry_row(existing.as_ref())?;
                    write_json_row_counted(&mut file, &row)?;
                    written = written.saturating_add(row.len() as u64);
                }
                let row = encode_entry_row(entry.as_ref())?;
                write_json_row_counted(&mut file, &row)?;
                written = written.saturating_add(row.len() as u64);
                file.flush()?;
                // The creation barrier stays: this is the one write that may
                // not wait for an explicit sync boundary before the file
                // exists at all (same durability as before).
                file.sync_all()?;
                // On Unix a file's own `sync_all` covers only its inode; the
                // new DIRECTORY ENTRY needs its own sync, exactly like the
                // rewrite path's post-rename barrier. Without it a crash can
                // leave the transcript's bytes on disk under a name whose
                // directory entry never made it, so a session that reported
                // success disappears.
                sync_parent_dir(&path);
                Ok(())
            })();
            if let Err(error) = write_result {
                // Restore the pre-call state: no file existed (the open used
                // `create_new`), so removing it also discards any partial
                // line a short write left behind.
                drop(file);
                let _ = std::fs::remove_file(&path);
                // The invariant is "any FAILED write reprobes" (k5 found this
                // creation path missing it): re-arm the throttled ownership
                // probe so the next attempt re-reads the token instead of
                // trusting a cached answer.
                self.reprobe_writer_lock();
                return Err(error);
            }
            // Reuse the created descriptor for every later append.
            self.append_len = written;
            self.append_identity = crate::file_identity::identity_of(&file);
            self.append_file = Some(file);
            self.flushed = true;
            // The transcript header is on disk now: later `--session-id`
            // lookups resolve this file, so the creation claim can go.
            self.create_lock = None;
            self.touch_writer_lock();
            return Ok(());
        }
        // Serialize the entry into the row buffer BEFORE touching the handle:
        // the row already carries its trailing newline (byte-identical to
        // `serde_json::to_string(entry)` + `'\n'`), and the entry is encoded
        // where it is written from, never through an intermediate `String`.
        let row = encode_entry_row(entry.as_ref())?;
        // A cached handle outlives an external delete/truncate/replace: drop
        // it unless the path still names the SAME file (identity) with the
        // length written through it. A missing path then fails exactly like
        // the old per-append open did, instead of silently appending to the
        // unlinked inode and losing the entry. Identity — not length alone —
        // is what catches a same-length atomic rewrite.
        if self.append_file.is_some() && !self.append_handle_matches_path(&path) {
            self.clear_append_handle();
        }
        if self.append_file.is_none() {
            SESSION_APPEND_REOPENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // L1: the reopen path is documented as repairing a torn tail (see
            // the failed-append warn above). A crash between a row's bytes and
            // its newline - or a rollback that could not truncate - leaves an
            // unterminated line; appending JSON straight onto it would join
            // two records and make both unreadable on every later load.
            #[cfg(feature = "session")]
            repair_missing_trailing_newline(&path).map_err(|error| {
                anyhow::anyhow!("cannot append to session {}: {error}", path.display())
            })?;
            let opened = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .map_err(|error| {
                    anyhow::anyhow!("cannot append to session {}: {error}", path.display())
                })?;
            let metadata = opened.metadata()?;
            self.append_len = metadata.len();
            self.append_identity = crate::file_identity::identity_of(&opened);
            self.append_file = Some(opened);
        }
        // This is the length the file must return to when the write fails.
        let previous_len = self.append_len;
        let write_result: crate::Result<()> = {
            let Some(file) = self.append_file.as_mut() else {
                return Err(anyhow::anyhow!(
                    "session append handle for {} was not initialized",
                    path.display()
                ));
            };
            use std::io::Write;
            (|| {
                if matches!(failure, Some(AppendFailure::BeforeWrite)) {
                    anyhow::bail!("injected session append failure");
                }
                if let Some(AppendFailure::PartialWrite(bytes)) = failure {
                    // The seam writes only a prefix of the row's JSON (never
                    // the newline), reproducing the partial-line failure the
                    // rollback below must erase.
                    let prefix = bytes.min(row.len().saturating_sub(1));
                    write_json_row(file, &row[..prefix])?;
                    anyhow::bail!("injected session append failure");
                }
                // ONE write for the line AND its newline (the same encoded
                // row the create path uses): `O_APPEND` atomicity is per
                // `write`, so two calls let a concurrent appender slip a whole
                // row between this entry's JSON and its newline.
                write_json_row_counted(file, &row)?;
                // Visibility barrier, not a durability one: `File` has no
                // user-space buffer, so the line is already readable by a
                // fresh open after this (a no-op) flush. Only `sync_all` is
                // deferred to [`Self::sync_now`] / session close, where
                // upstream's `appendFileSync` never fsynced per append at all.
                file.flush()?;
                Ok(())
            })()
        };
        if let Err(error) = write_result {
            // Truncate back to the previous transcript length. The handle is
            // tried first; a handle that cannot truncate falls back to a fresh
            // path handle, so the common failure (a short write) leaves no
            // partial JSONL line behind.
            let truncated = self
                .append_file
                .as_mut()
                .is_some_and(|file| file.set_len(previous_len).is_ok());
            let truncated = truncated
                || std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .and_then(|file| file.set_len(previous_len))
                    .is_ok();
            if !truncated {
                // Both rollback paths lost: a partial line may remain and the
                // next append would glue a fresh line onto it. The cached
                // handle is dropped below, and the reopen path repairs a
                // missing trailing newline, so the next append is safe — but
                // the operator must hear about it (never silent corruption).
                tracing::warn!(
                    path = %path.display(),
                    previous_len,
                    %error,
                    "session append failed and the rollback could not truncate the partial line; \
                     the next append will repair the file"
                );
            }
            // Drop the cached handle in every case: a failed `write_all` may
            // have advanced its cursor past the truncation (Windows writes at
            // the handle position), and reopening on the next append also
            // re-reads the real length when truncation itself failed.
            self.append_file = None;
            self.append_len = previous_len;
            self.append_identity = None;
            // A failed write may mean the transcript's world moved (a
            // vanished/unwritable session dir, a lock a peer removed): make
            // the next attempt re-probe the lock file instead of trusting the
            // throttled "still owned" answer from before the failure.
            self.reprobe_writer_lock();
            return Err(error);
        }
        self.append_len = previous_len.saturating_add(row.len() as u64);
        self.touch_writer_lock();
        Ok(())
    }

    /// Inject a deterministic failure into the next append (test/profiling
    /// seam). The append path persists before committing memory and truncates
    /// a partial line, so both variants must leave the transcript intact.
    #[doc(hidden)]
    pub fn fail_next_append_for_test(&mut self, failure: AppendFailure) {
        self.append_failure = Some(failure);
        self.append_failure_after = 0;
        self.append_failure_persistent = false;
    }

    /// Arm a PERSISTENT append failure (test seam): every append from now on
    /// fails, including the ones the post-run batch performs after the sink's
    /// first failure. Proves the recovery omission still runs when the batch
    /// itself cannot write.
    #[doc(hidden)]
    pub fn fail_appends_from_now_for_test(&mut self, failure: AppendFailure) {
        self.append_failure = Some(failure);
        self.append_failure_after = 0;
        self.append_failure_persistent = true;
    }

    /// [`Self::fail_appends_from_now_for_test`] armed after `skip` successful
    /// appends: the first `skip` writes land and every one after fails. A test
    /// proving "the attempt's assistant was persisted, its result was not, and
    /// the batch could not write it either" needs exactly this window.
    #[doc(hidden)]
    pub fn fail_appends_after_for_test(&mut self, skip: usize, failure: AppendFailure) {
        self.append_failure = Some(failure);
        self.append_failure_after = skip;
        self.append_failure_persistent = true;
        self.append_failure_only_tool_results = false;
    }

    /// Fail every append of a TOOL-RESULT message row from now on (test
    /// seam): the recovery omission's `context_edit` rows still land, which
    /// models the real "one writer's row could not be written" case.
    #[doc(hidden)]
    pub fn fail_tool_result_appends_from_now_for_test(&mut self, failure: AppendFailure) {
        self.append_failure = Some(failure);
        self.append_failure_after = 0;
        self.append_failure_persistent = true;
        self.append_failure_only_tool_results = true;
    }

    /// Arm [`Self::fail_next_append_for_test`] on the append AFTER `skip`
    /// successful ones (test seam): `skip == 0` is the next append, `skip == 1`
    /// the one after it.
    #[doc(hidden)]
    pub fn fail_append_after_for_test(&mut self, skip: usize, failure: AppendFailure) {
        self.append_failure = Some(failure);
        self.append_failure_after = skip;
        self.append_failure_persistent = false;
    }

    /// Inject a deterministic stall into the next append (test/profiling
    /// seam). The sleep runs on whatever thread performs the file write, so
    /// [`Self::append_message_off_thread`] proves the async runtime is free
    /// while the blocking pool is busy.
    #[doc(hidden)]
    pub fn stall_next_append_for_test(&mut self, stall: std::time::Duration) {
        self.append_stall = Some(stall);
    }

    /// Inject a deterministic stall into the next [`Self::widen_to_full`]
    /// (test/profiling seam). The sleep runs on whatever thread performs the
    /// widen, so the paged run-start path can prove the widen runs on the
    /// blocking pool and not on a runtime worker.
    #[doc(hidden)]
    pub fn stall_next_widen_for_test(&mut self, stall: std::time::Duration) {
        self.widen_stall = Some(stall);
    }

    /// Share one `toolsAdded` allocation across all compaction checkpoints
    /// with the same loadout. The JSON stays byte-identical on disk; only the
    /// in-memory representation is interned.
    pub(crate) fn intern_compaction_tools(&mut self, entry: &mut FileEntry) {
        let FileEntry::Compaction(compaction) = entry else {
            return;
        };
        let Some(system) = compaction.system_message.as_mut() else {
            return;
        };
        let Some(tools) = system.tools_added.take() else {
            return;
        };
        let Ok(key) = serde_json::to_string(tools.as_ref()) else {
            system.tools_added = Some(tools);
            return;
        };
        if let Some(existing) = self.tool_schema_intern.get(&key) {
            system.tools_added = Some(Arc::clone(existing));
        } else {
            self.tool_schema_intern.insert(key, Arc::clone(&tools));
            system.tools_added = Some(tools);
        }
    }

    pub(crate) fn append_entry(&mut self, mut entry: FileEntry) -> crate::Result<String> {
        self.intern_compaction_tools(&mut entry);
        let id = entry.entry_id().to_owned();
        let entry = Arc::new(entry);
        // Persist before committing ANY memory state (by_id, file_entries,
        // leaf_id, label maps): on error the transcript keeps its previous
        // leaf and the next append parents correctly against it.
        self.persist_entry(&entry)?;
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
        // One allocation per append: the same `Arc` is shared between the
        // index and the entry list instead of deep-copying the whole message
        // (tool results carry full file contents) into `by_id`.
        self.by_id.insert(id.clone(), Arc::clone(&entry));
        self.entry_positions
            .insert(id.clone(), self.file_entries.len());
        self.file_entries.push(entry);
        self.leaf_id = Some(id.clone());
        Ok(id)
    }

    /// Flush the session's reusable append handle and wait for the
    /// durability barrier (`sync_all`).
    ///
    /// Every appended line is already complete and visible to a fresh open
    /// (the file handle has no user-space buffer); this only defers the
    /// fsync, which upstream's `appendFileSync` never paid per append
    /// either. Hosts call this at explicit boundaries — turn end / session
    /// close — instead of paying one fsync per entry. [`Drop`] syncs
    /// best-effort as the session-close boundary.
    pub fn sync_now(&self) -> crate::Result<()> {
        if let Some(file) = &self.append_file {
            file.sync_all()?;
        }
        // The session-close/explicit barrier also brings the writer lock's
        // age up to date (throttled: a lock younger than the cadence is left
        // alone), so a crash right after a sync leaves a lock whose mtime is
        // within one cadence of the last durable write.
        self.touch_writer_lock();
        Ok(())
    }

    // ------------------------------------------------------------------
    // Construction
    // ------------------------------------------------------------------

    /// Create a new session under `session_dir`. The file itself is created
    /// lazily on the first user or assistant message.
    pub fn create(cwd: &str, session_dir: impl AsRef<Path>) -> crate::Result<Self> {
        Self::new(cwd, session_dir.as_ref(), None, true, None, None)
    }

    /// Create a new session file whose id (and file name) is `id` (upstream
    /// `SessionManager.create(cwd, dir, { id })`).
    ///
    /// An explicit id may materialize at most ONE transcript. The file name
    /// embeds a creation timestamp, so the file lookup alone cannot serialize
    /// two processes that both start from an empty session directory: the id
    /// is claimed with an exclusive `.session-<id>.lock` before the manager is
    /// built, and the claim stays held until [`Self::persist_entry`] writes
    /// the header (or the manager drops). A second creator fails with a clear
    /// "already in use" error instead of writing a second same-id file.
    pub fn create_with_id(cwd: &str, session_dir: &Path, id: &str) -> crate::Result<Self> {
        assert_valid_session_id(id)?;
        #[cfg(feature = "session")]
        {
            // Threads in one process share the pid, so the file lock alone can
            // be raced by two local creators (the duplicate-id regression).
            // Serialize the whole claim+construct section in-process; the
            // on-disk claim still fences other processes.
            static CREATE_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _create_serial = CREATE_SERIAL
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // First pass: a hit bails; a miss records every entry name so the
            // post-claim re-check only has to open entries that appeared in
            // between (a transcript's header id never changes, so an entry
            // this pass rejected cannot become a match).
            let mut seen: std::collections::HashSet<std::ffi::OsString> =
                std::collections::HashSet::new();
            if let Some(path) = Self::find_session_by_file_name(session_dir, id)
                .or_else(|| Self::scan_session_headers(session_dir, id, None, Some(&mut seen)))
            {
                anyhow::bail!("Session already exists with id '{id}': {}", path.display());
            }
            if !session_dir.as_os_str().is_empty() {
                std::fs::create_dir_all(session_dir)?;
            }
            let create_lock = Self::acquire_create_lock(session_dir, id)?;
            // Re-check after claiming: a creator that flushed and released
            // its claim in between must not be shadowed by a second file.
            // Only names absent from the first pass can be that file.
            if let Some(path) = Self::scan_session_headers(session_dir, id, Some(&seen), None) {
                drop(create_lock);
                anyhow::bail!("Session already exists with id '{id}': {}", path.display());
            }
            let mut manager = Self::new(
                cwd,
                session_dir,
                None,
                true,
                Some(NewSessionOptions {
                    id: Some(id.to_owned()),
                    parent_session: None,
                }),
                None,
            )?;
            manager.create_lock = Some(create_lock);
            Ok(manager)
        }
        #[cfg(not(feature = "session"))]
        {
            Self::new(
                cwd,
                session_dir,
                None,
                true,
                Some(NewSessionOptions {
                    id: Some(id.to_owned()),
                    parent_session: None,
                }),
                None,
            )
        }
    }
}

/// Appends that had to discard the cached handle and reopen the transcript by
/// path ([`SessionManager::clear_append_handle`] callers plus the
/// staleness/reopen path), `#[doc(hidden)]` test/profiling probe. The happy
/// path (same file under the handle) must keep this at ZERO, while a
/// replaced/truncated/deleted transcript must bump it: that is what proves the
/// fused probe in [`SessionManager::append_handle_matches_path`] did not turn
/// the per-row staleness check into a sampled or throttled one.
pub(crate) static SESSION_APPEND_REOPENS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[allow(dead_code)] // read by the test/profiling harness
/// Number of transcript reopens the append path has performed (probe).
#[doc(hidden)]
pub fn session_append_reopens() -> u64 {
    SESSION_APPEND_REOPENS.load(std::sync::atomic::Ordering::Relaxed)
}

#[allow(dead_code)] // read by the test/profiling harness
/// Reset [`session_append_reopens`] (test probe).
#[doc(hidden)]
pub fn reset_session_append_reopens() {
    SESSION_APPEND_REOPENS.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// Path-level staleness probe for the cached append handle: the file `path`
/// currently names, as `(identity, length)` taken from ONE handle.
///
/// Windows opens with `FILE_READ_ATTRIBUTES` only — never a data-read open,
/// which is what a filter driver scans on a just-written file (measured ~17 ms
/// vs ~60 us) — and reads BOTH facts off that handle: `File::metadata()`
/// (length) and [`crate::file_identity::identity_of`] (`FILE_ID_INFO`). That
/// replaces the old `std::fs::metadata` + `identity_at` pair, which resolved
/// the path twice; it is also stricter, because the length and the identity
/// now describe one instant. Unix needs one `stat`, which already carries both
/// facts.
///
/// `None` means the path is missing/unopenable or the platform carries no
/// identity; every caller treats that as a mismatch (reopen by path), never as
/// "same file".
fn append_target_probe(path: &Path) -> Option<(crate::file_identity::FileIdentity, u64)> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // Same access/share values `file_identity`'s attribute-only probe
        // passes: no data access, and READ|WRITE|DELETE sharing so a
        // concurrent appender or reader cannot make the probe fail where the
        // plain open would have succeeded.
        const FILE_READ_ATTRIBUTES: u32 = 0x0080;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;
        let file = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(path)
            .ok()?;
        let len = file.metadata().ok()?.len();
        Some((crate::file_identity::identity_of(&file)?, len))
    }
    #[cfg(unix)]
    {
        let metadata = std::fs::metadata(path).ok()?;
        Some((
            crate::file_identity::FileIdentity::of_metadata(&metadata)?,
            metadata.len(),
        ))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}
