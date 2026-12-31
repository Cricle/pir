use super::*;

impl SessionManager {
    pub fn leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    pub fn entry(&self, id: &str) -> Option<&FileEntry> {
        self.by_id.get(id).map(Arc::as_ref)
    }

    /// All non-header entries in file order (upstream `getEntries`, which
    /// filters `type !== "session"` wherever the header sits).
    ///
    /// PAGED managers ([`Self::open_paged`]): this is the RESIDENT TAIL WINDOW
    /// only (header filtered out), not the whole session — check
    /// [`Self::is_paged`]. A whole-session caller must [`Self::widen_to_full`]
    /// first; a streaming caller can walk the skipped prefix with
    /// [`Self::for_each_prefix_entry`], and tree consumers have the
    /// whole-session [`Self::for_each_tree_row`]. The extension
    /// `ctx.sessionManager` snapshot (`agent_session/session_ctx.rs`) and the
    /// SDK session snapshot (`agent_session/ext_session_ops.rs`, used by
    /// `agent_session/session_store.rs`) read through this method (and
    /// [`Self::branch_entries`] / [`Self::tree`] /
    /// [`Self::build_session_projection`]), so on a paged manager those
    /// snapshots carry the window.
    pub fn entries(&self) -> Vec<FileEntry> {
        self.file_entries
            .iter()
            .filter(|entry| !entry.is_header())
            .map(|entry| FileEntry::clone(entry))
            .collect()
    }

    /// Walk from entry to root, returning all entries in path order (upstream
    /// `getBranch`).
    ///
    /// PAGED managers ([`Self::open_paged`]): the walk starts from the
    /// resident window's leaf and stops where the parent falls outside the
    /// window, so the result is the resident SEGMENT of the branch only — its
    /// oldest entry may still carry a `parent_id` naming a skipped-prefix
    /// entry that is absent from the list. Whole-session callers must
    /// [`Self::widen_to_full`] first ([`Self::for_each_prefix_entry`] streams
    /// entries but cannot rebuild the parent links).
    ///
    /// INVARIANT (no whole-session copy): the walk borrows the live
    /// `Arc<FileEntry>` list and only the path members are cloned — the old
    /// shape deep-cloned EVERY session entry into a temporary list (the whole
    /// transcript, tool results included) just to index it and then clone the
    /// path back out. Per-turn cost drops from two full-session copies to one.
    pub fn branch_entries(&self, from_id: Option<&str>) -> crate::Result<Vec<FileEntry>> {
        let path = self.projected_branch_path(from_id);
        Ok(path.into_iter().cloned().collect())
    }

    /// The leaf path over the CURRENT entry slice, with the PIR-BIN-092
    /// broken-chain bridge applied only when the slice is the whole file.
    /// A paged manager holds just the resident tail; there a parent outside
    /// the slice is the link into the streamed prefix, and bridging would
    /// widen the branch past the window instead of stopping at the boundary
    /// the prefix streamers (`fork_user_messages_streamed`, the paged
    /// consumers) depend on. Callers that reach for `resident_entries()`
    /// should come through here.
    pub fn projected_branch_path(&self, from_id: Option<&str>) -> Vec<&FileEntry> {
        let leaf = from_id.or(self.leaf_id.as_deref());
        projection::build_session_path_indexed(
            &self.file_entries,
            leaf,
            !self.is_paged(),
            Some(&self.entry_positions),
        )
    }

    // ------------------------------------------------------------------
    // Appends
    // ------------------------------------------------------------------

    /// Find the id of the newest branch entry whose stored message matches
    /// `matches` (upstream `_findPersistedMessageEntryId`).
    ///
    /// Walks the branch path by REFERENCE: the turn-end boundary calls this
    /// once per produced message, so cloning the whole transcript path (as
    /// [`Self::branch_entries`] does) would be a per-turn deep copy of every
    /// message.
    pub(crate) fn find_message_entry_id_where(
        &self,
        matches: impl Fn(&StoredMessage) -> bool,
    ) -> Option<String> {
        let path = self.projected_branch_path(None);
        Self::find_message_entry_id_in(&path, matches)
    }

    /// [`Self::find_message_entry_id_where`] over an ALREADY-built branch path.
    ///
    /// The turn-end boundary resolves one assistant message and every tool
    /// result of the turn; rebuilding the path index (one hash map over the
    /// whole session) per message was O(messages x session) work while holding
    /// the session lock.
    pub(crate) fn find_message_entry_id_in(
        path: &[&FileEntry],
        matches: impl Fn(&StoredMessage) -> bool,
    ) -> Option<String> {
        for entry in path.iter().rev() {
            note_turn_entry_lookup_scan();
            let FileEntry::Message(message_entry) = *entry else {
                continue;
            };
            if matches(&message_entry.message) && !message_entry.id.is_empty() {
                return Some(message_entry.id.clone());
            }
        }
        None
    }

    /// The entry id of a persisted ASSISTANT message (upstream
    /// `_findPersistedMessageEntryId`, used by the extension `turn_end`
    /// payload's `messageEntryId`).
    ///
    /// Rust values carry no object identity, so the match uses the fields that
    /// identify the produced turn: content, timestamp, and stop reason. The
    /// per-message sink may stamp provider/model for virtual routing, so those
    /// are deliberately excluded. The newest matching branch entry wins, which
    /// is the entry just persisted for the current turn even when an identical
    /// older message exists.
    pub fn find_persisted_assistant_entry_id(
        &self,
        message: &pir_ai_types::AssistantMessage,
    ) -> Option<String> {
        self.find_message_entry_id_where(|stored| match stored {
            StoredMessage::Assistant(stored) => {
                stored.content == message.content
                    && stored.timestamp == message.timestamp
                    && stored.stop_reason == message.stop_reason
            }
            _ => false,
        })
    }

    /// The entry id of a persisted TOOL RESULT message (upstream
    /// `_findPersistedMessageEntryId`, used by the extension `turn_end`
    /// payload's `toolResultEntryIds`). `toolCallId` is unique per call;
    /// timestamp and tool name disambiguate a replay of the same id.
    pub fn find_persisted_tool_result_entry_id(
        &self,
        message: &pir_ai_types::ToolResultMessage,
    ) -> Option<String> {
        self.find_message_entry_id_where(|stored| match stored {
            StoredMessage::ToolResult(stored) => {
                stored.tool_call_id == message.tool_call_id
                    && stored.tool_name == message.tool_name
                    && stored.timestamp == message.timestamp
            }
            _ => false,
        })
    }

    /// The persisted entry ids of a completed turn, resolved over ONE
    /// branch-path walk plus ONE hash index (the extension `turn_end`
    /// payload's `messageEntryId` and `toolResultEntryIds`).
    ///
    /// Same match rules as [`Self::find_persisted_assistant_entry_id`] /
    /// [`Self::find_persisted_tool_result_entry_id`], but the path index is
    /// built once and every tool result is then an O(1) lookup: the former
    /// shape walked the whole path once PER RESULT, so a turn with N tool
    /// results over an M-entry branch paid O(N x M) comparisons while the
    /// caller held the session lock.
    ///
    /// The tool-result index is keyed by the exact tuple the match predicate
    /// compares (`toolCallId`, `toolName`, `timestamp`). Entries are inserted
    /// oldest-to-newest, so a later duplicate overwrites the earlier id —
    /// identical to the newest-first linear scan it replaces. Empty entry ids
    /// never enter the index (the old predicate rejected them too).
    pub fn find_persisted_turn_entry_ids(
        &self,
        message: &pir_ai_types::AssistantMessage,
        tool_results: &[pir_ai_types::ToolResultMessage],
    ) -> (Option<String>, Vec<String>) {
        note_turn_entry_lookup_path_build();
        let path = self.projected_branch_path(None);
        let message_entry_id = Self::find_message_entry_id_in(&path, |stored| match stored {
            StoredMessage::Assistant(stored) => {
                stored.content == message.content
                    && stored.timestamp == message.timestamp
                    && stored.stop_reason == message.stop_reason
            }
            _ => false,
        });
        if tool_results.is_empty() {
            return (message_entry_id, Vec::new());
        }
        let mut tool_result_index: HashMap<(&str, &str, u64), &str> =
            HashMap::with_capacity(path.len());
        for entry in &path {
            note_turn_entry_lookup_scan();
            let FileEntry::Message(message_entry) = *entry else {
                continue;
            };
            if message_entry.id.is_empty() {
                continue;
            }
            let StoredMessage::ToolResult(stored) = &message_entry.message else {
                continue;
            };
            // Path order is oldest -> newest; overwriting keeps the newest id
            // for a duplicate key, matching `find_message_entry_id_in`.
            tool_result_index.insert(
                (
                    stored.tool_call_id.as_str(),
                    stored.tool_name.as_str(),
                    stored.timestamp,
                ),
                message_entry.id.as_str(),
            );
        }
        let tool_result_entry_ids = tool_results
            .iter()
            .filter_map(|result| {
                tool_result_index
                    .get(&(
                        result.tool_call_id.as_str(),
                        result.tool_name.as_str(),
                        result.timestamp,
                    ))
                    .map(|id| (*id).to_owned())
            })
            .collect();
        (message_entry_id, tool_result_entry_ids)
    }

    /// Test seam (R1-L1-009): [`Self::find_persisted_turn_entry_ids`] plus the
    /// branch-path work it consumed on this thread
    /// (`(entries_visited, path_builds)`), so an integration test can prove a
    /// turn's lookup is O(path + results) rather than O(path x results) while
    /// still asserting the exact ids the real implementation returns.
    #[doc(hidden)]
    pub fn find_persisted_turn_entry_ids_for_test(
        &self,
        message: &pir_ai_types::AssistantMessage,
        tool_results: &[pir_ai_types::ToolResultMessage],
    ) -> (Option<String>, Vec<String>, usize, usize) {
        reset_turn_entry_lookup_scans();
        let (message_entry_id, tool_result_entry_ids) =
            self.find_persisted_turn_entry_ids(message, tool_results);
        let (entries_visited, path_builds) = turn_entry_lookup_scans();
        (
            message_entry_id,
            tool_result_entry_ids,
            entries_visited,
            path_builds,
        )
    }

    /// Append a message as child of the current leaf, then advance the leaf.
    /// Returns the entry id.
    ///
    /// Like upstream `appendMessage` (session-manager.ts:1198-1214),
    /// compaction-summary and branch-summary message payloads are REFUSED as
    /// message entries: those live as top-level `compaction` / `branch_summary`
    /// entries appended via [`Self::append_compaction`] /
    /// [`Self::branch_with_summary`] so they stay easy to find. pir's message
    /// union cannot express those roles, so the guard is a defensive no-op
    /// today, kept for parity with the upstream contract.
    pub fn append_message(&mut self, message: Message) -> crate::Result<String> {
        let stored = StoredMessage::from(message);
        if matches!(stored.role(), "compactionSummary" | "branchSummary") {
            anyhow::bail!(
                "compaction-summary/branch-summary messages must be appended via \
                 append_compaction/branch_with_summary, not as message entries"
            );
        }
        let entry = FileEntry::Message(MessageEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            message: stored,
        });
        self.append_entry(entry)
    }

    /// Async append whose JSONL write runs on the blocking pool.
    ///
    /// [`Self::append_message`] is synchronous (the coding-agent and extension
    /// hosts call it under their own locks), so this is the async-facing seam
    /// for calls made from a Tokio task. The async mutex is acquired INSIDE
    /// the blocking closure (`blocking_lock`): the async caller never holds the
    /// storage lock while the OS write runs, and a slow disk cannot stall a
    /// runtime worker. Every append still goes through the same mutex, so file
    /// order, leaf order, error propagation, and the per-append rollback
    /// (`persist_entry`) are unchanged.
    pub async fn append_message_off_thread(
        session: &Arc<tokio::sync::Mutex<Self>>,
        message: Message,
    ) -> crate::Result<String> {
        let session = Arc::clone(session);
        tokio::task::spawn_blocking(move || -> crate::Result<String> {
            let mut session = session.blocking_lock();
            session.append_message(message)
        })
        .await
        .map_err(|error| anyhow::anyhow!("session append blocking task failed: {error}"))?
    }

    /// Batch form of [`Self::append_message_off_thread`]: every message is
    /// appended under ONE lock acquisition, in the order given, so a batch
    /// cannot interleave with another task's appends.
    pub async fn append_messages_off_thread(
        session: &Arc<tokio::sync::Mutex<Self>>,
        messages: Vec<Message>,
    ) -> crate::Result<Vec<String>> {
        if messages.is_empty() {
            return Ok(Vec::new());
        }
        let session = Arc::clone(session);
        tokio::task::spawn_blocking(move || -> crate::Result<Vec<String>> {
            let mut session = session.blocking_lock();
            let mut ids = Vec::with_capacity(messages.len());
            for message in messages {
                ids.push(session.append_message(message)?);
            }
            Ok(ids)
        })
        .await
        .map_err(|error| anyhow::anyhow!("session append blocking task failed: {error}"))?
    }

    /// Async form of [`Self::append_compaction_with_usage`].
    ///
    /// The method body builds the current system message from the WHOLE
    /// session projection and the first write of a new file fsyncs
    /// (`persist_entry` → `sync_all`); both are blocking work over a
    /// transcript-sized file. The async mutex is acquired INSIDE the blocking
    /// closure (`blocking_lock`), so the compaction append runs on the
    /// blocking pool and never parks a runtime worker while holding the
    /// session lock.
    pub async fn append_compaction_off_thread(
        session: &Arc<tokio::sync::Mutex<Self>>,
        args: CompactionAppendArgs,
    ) -> crate::Result<String> {
        let CompactionAppendArgs {
            summary,
            first_kept_entry_id,
            tokens_before,
            details,
            usage,
            from_hook,
        } = args;
        let session = Arc::clone(session);
        tokio::task::spawn_blocking(move || -> crate::Result<String> {
            let mut session = session.blocking_lock();
            session.append_compaction_with_usage(
                summary,
                first_kept_entry_id.as_deref(),
                tokens_before,
                details,
                usage,
                from_hook,
            )
        })
        .await
        .map_err(|error| {
            anyhow::anyhow!("session compaction append blocking task failed: {error}")
        })?
    }

    /// Append a `!` command record as an upstream `bashExecution` message
    /// entry (upstream `recordBashResult` → `sessionManager.appendMessage`).
    ///
    /// Unlike [`Self::append_message`] this writes the coding-agent-only
    /// `bashExecution` role directly, so a pi session reads it back verbatim
    /// instead of losing it to `unparsed_raw_lines`.
    pub fn append_bash_execution(
        &mut self,
        record: BashExecutionRecord<'_>,
    ) -> crate::Result<String> {
        let BashExecutionRecord {
            command,
            output,
            exit_code,
            cancelled,
            truncated,
            full_output_path,
            full_output_error,
            exclude_from_context,
            timestamp,
        } = record;
        let entry = FileEntry::Message(MessageEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(timestamp),
            message: StoredMessage::BashExecution(StoredBashExecutionMessage {
                role: crate::session_manager::types::BashExecutionRole::BashExecution,
                command: command.to_owned(),
                output: output.to_owned(),
                exit_code,
                cancelled,
                truncated,
                full_output_path: full_output_path.map(str::to_owned),
                full_output_error: full_output_error.map(str::to_owned),
                timestamp,
                exclude_from_context: Some(exclude_from_context).filter(|excluded| *excluded),
            }),
        });
        self.append_entry(entry)
    }

    /// Append a thinking level change; returns the entry id.
    pub fn append_thinking_level_change(&mut self, thinking_level: &str) -> crate::Result<String> {
        let entry = FileEntry::ThinkingLevelChange(ThinkingLevelChangeEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            thinking_level: thinking_level.to_owned(),
        });
        self.append_entry(entry)
    }

    /// Append a model change; returns the entry id.
    pub fn append_model_change(&mut self, provider: &str, model_id: &str) -> crate::Result<String> {
        let entry = FileEntry::ModelChange(ModelChangeEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
        });
        self.append_entry(entry)
    }

    /// Record a NEW session's startup state exactly like upstream
    /// `createAgentSession` (sdk.ts:437-450): a `model_change` root followed
    /// by a `thinking_level_change` child, before the first message — the
    /// leading rows a pi-written transcript carries.
    ///
    /// The gate mirrors upstream's `hasExistingSession`
    /// (`buildSessionContext().messages.length > 0`): a transcript that
    /// already carries a context-contributing entry (message, compaction,
    /// branch summary, custom message) is left untouched, as is one that
    /// already records either row. Nothing reaches disk here: the JSONL file
    /// is still created lazily at the first conversation message (upstream
    /// `_hasConversation`), so the rows are flushed as the file's leading
    /// entries when the first turn lands and opening/closing a session
    /// without chatting leaves no file behind.
    ///
    /// Returns `true` when the two rows were appended.
    pub fn append_startup_state(
        &mut self,
        provider: &str,
        model_id: &str,
        thinking_level: &str,
    ) -> crate::Result<bool> {
        let mut fresh = !self.is_paged();
        for entry in &self.file_entries {
            match &**entry {
                // State/meta entries alone still describe a new session.
                FileEntry::Session(_)
                | FileEntry::SessionInfo(_)
                | FileEntry::Label(_)
                | FileEntry::Usage(_) => {}
                // Already recorded (a second call, or a transcript that
                // carries the rows without messages).
                FileEntry::ModelChange(_) | FileEntry::ThinkingLevelChange(_) => {
                    return Ok(false);
                }
                // Anything context-contributing means this is an existing
                // session.
                _ => {
                    fresh = false;
                    break;
                }
            }
        }
        if !fresh {
            return Ok(false);
        }
        // M35: the pair is one startup state. When the second append fails the
        // first must not survive as a lone `model_change` root — a later open
        // would read it as "the startup rows are already recorded", and the
        // transcript would permanently lack its thinking-level row. Roll the
        // first append (persisted line included) back on failure.
        //
        // The rollback anchors on the file's length BEFORE the pair. The
        // cached `append_len` is not sufficient on its own: a manager that
        // just opened/rewrote the file may hold a stale counter (the seam
        // shows this — `append_len` was 0 for a header already on disk), and
        // truncating to it would delete the header. So the anchor is the
        // larger of the counter and the live file size, read BEFORE the first
        // append and then reduced by that row's own line length (measured the
        // same way `persist_entry` accounts for it).
        let previous_leaf = self.leaf_id.clone();
        let previous_entry_count = self.file_entries.len();
        let on_disk_len = self
            .session_file
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let previous_append_len = self.append_len.max(on_disk_len);
        let model_id_row = self.append_model_change(provider, model_id)?;
        if let Err(error) = self.append_thinking_level_change(thinking_level) {
            // The anchor IS the pre-pair file length: the second append's own
            // failure path already cut its partial line back to
            // `anchor + first_row`, so truncating to `anchor` removes exactly
            // the first row and nothing else.
            self.rollback_startup_row(
                &model_id_row,
                previous_leaf,
                previous_entry_count,
                previous_append_len,
            );
            return Err(error);
        }
        Ok(true)
    }

    /// Undo the first startup row of a failed [`Self::append_startup_state`]
    /// pair (M35): memory state returns to the pre-append shape and the
    /// persisted line is truncated away, so the next attempt sees a fresh
    /// session again. Best-effort on the file side — a truncation failure is
    /// diagnosed rather than replacing the original append error.
    pub(crate) fn rollback_startup_row(
        &mut self,
        entry_id: &str,
        previous_leaf: Option<String>,
        previous_entry_count: usize,
        previous_append_len: u64,
    ) {
        self.by_id.remove(entry_id);
        self.entry_positions.remove(entry_id);
        if self.file_entries.len() > previous_entry_count {
            self.file_entries.truncate(previous_entry_count);
        }
        // The removed row was last, so a surviving id can never be at or past
        // the truncated position; rebuilding keeps the index consistent with
        // the shortened list regardless of which invariants the caller broke.
        self.entry_positions.clear();
        for (position, entry) in self.file_entries.iter().enumerate() {
            self.entry_positions
                .insert(entry.entry_id().to_owned(), position);
        }
        self.leaf_id = previous_leaf;
        self.truncate_to_recorded_length(previous_append_len);
    }

    /// Cut the transcript back to a recorded length after its last row's
    /// memory state was undone (M35's file half).
    ///
    /// `previous_len` is the `append_len` from before the row was written, so
    /// this truncates exactly that row's line. A manager that has not created
    /// its file yet has nothing to cut.
    ///
    /// The anchor only describes the file this manager wrote. An external
    /// rewrite can leave the path SHORTER than the anchor (a trimmed or
    /// regenerated transcript) or name a different file (an atomic replace).
    /// `set_len` cannot repair either: extending a shorter file pads it with
    /// NUL bytes, which makes the following line unparseable on every later
    /// load. So only SHRINK, and only the file the anchor describes; a
    /// mismatch leaves the file untouched (the memory rollback stands, and the
    /// next open re-reads the real file).
    pub(crate) fn truncate_to_recorded_length(&mut self, previous_len: u64) {
        if !self.flushed {
            return;
        }
        let Some(path) = self.session_file.clone() else {
            return;
        };
        let current_len = std::fs::metadata(&path).map(|metadata| metadata.len()).ok();
        // The identity check rejects a same-or-longer replacement that length
        // alone cannot see; the length check rejects the NUL-padding case.
        let same_file = match (
            self.append_identity,
            crate::file_identity::identity_at(&path),
        ) {
            (Some(recorded), Some(current)) => recorded == current,
            // No identity probe on this platform: the length guard is the
            // only protection available, and it already blocks the extension.
            (None, _) => true,
            // A recorded identity the path no longer resolves cannot be
            // confirmed: treat the file as externally replaced.
            (Some(_), None) => false,
        };
        let safe_to_truncate = current_len.is_some_and(|len| len >= previous_len) && same_file;
        if !safe_to_truncate {
            tracing::warn!(
                path = %path.display(),
                previous_len,
                current_len = ?current_len,
                "the session file changed underneath the startup-row rollback; leaving it \
                 untouched instead of padding or cutting a file this manager no longer owns"
            );
            // Never carry the stale anchor forward: the next append reopens by
            // path and re-reads the real length.
            self.append_file = None;
            self.append_len = current_len.unwrap_or(0);
            self.append_identity = None;
            return;
        }
        // A cached handle that no longer names this path (external replace)
        // must not be truncated: it would cut the WRONG file.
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
            tracing::warn!(
                path = %path.display(),
                previous_len,
                "could not truncate the orphaned startup entry line; the next open \
                 will still see it"
            );
        }
        // Drop the cached handle: the Windows handle position sits past the
        // new end, and reopening re-reads the real length.
        self.append_file = None;
        self.append_len = previous_len;
        self.append_identity = None;
    }

    /// Whether the transcript records a system message entry.
    ///
    /// This is the writer's gate for the initial system declaration row: pi
    /// seeds the initial system message only when the transcript does not
    /// already start with one (`agent.ts:86`), so a resumed session keeps its
    /// own declaration instead of receiving a second one.
    ///
    /// A PAGED manager reports `true` without scanning: a paged session
    /// always carries history in its skipped prefix, so it is never a fresh
    /// transcript.
    pub fn has_system_message(&self) -> bool {
        if self.is_paged() {
            return true;
        }
        self.file_entries.iter().any(|entry| {
            matches!(
                &**entry,
                FileEntry::Message(message)
                    if matches!(&message.message, StoredMessage::System(_))
            )
        })
    }

    /// Append the initial system declaration row in pi's exact shape
    /// (upstream `createInitialSystemMessage` merged with
    /// `declareToolChanges`): `{role:"system", content, sections, toolsAdded,
    /// toolsRemoved, timestamp}`, parented on the current leaf.
    ///
    /// `sections`/`tools_added`/`tools_removed` arrive as already-serialized
    /// JSON so the stored object keeps the caller's key order (the typed
    /// `Message` round-trip sorts the section map); `skip_serializing_if`
    /// omits the absent ones exactly like upstream's `JSON.stringify`.
    /// `timestamp` is the caller's message timestamp, reused for the entry so
    /// an in-memory twin of the row compares equal to the projection.
    pub fn append_system_declaration(
        &mut self,
        content: &str,
        sections: Option<serde_json::Value>,
        tools_added: Option<serde_json::Value>,
        tools_removed: Option<serde_json::Value>,
        timestamp: u64,
    ) -> crate::Result<String> {
        let entry = FileEntry::Message(MessageEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(timestamp),
            message: StoredMessage::System(StoredSystemMessage {
                role: types::SystemRole::System,
                content: content.to_owned(),
                sections,
                tools_added: tools_added.map(Arc::new),
                tools_removed,
                timestamp,
            }),
        });
        self.append_entry(entry)
    }

    /// Append model-attributed usage that does not participate in LLM context
    /// (upstream `appendUsage`; `kind` includes `"cache_warm"`).
    pub fn append_usage(
        &mut self,
        kind: &str,
        provider: &str,
        model: &str,
        usage: Usage,
        note: Option<&str>,
    ) -> crate::Result<String> {
        let entry = FileEntry::Usage(UsageEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            kind: kind.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            usage,
            note: note.map(str::to_owned),
        });
        self.append_entry(entry)
    }

    /// Append a compaction summary as child of the current leaf, then advance
    /// the leaf (upstream `appendCompaction(summary, firstKeptEntryId,
    /// tokensBefore, details)`); `usage`/`fromHook` default to `None`/`false`.
    /// `first_kept_entry_id: None` means SELF-RETAINING — the compaction
    /// entry's own id is stored, so the retained range is empty and everything
    /// after the entry replays. The current system message of the leaf-path
    /// entries (if any) is stored as the entry's `systemMessage`. Returns the
    /// entry id.
    pub fn append_compaction(
        &mut self,
        summary: impl Into<String>,
        first_kept_entry_id: Option<&str>,
        tokens_before: u64,
        details: Option<serde_json::Value>,
    ) -> crate::Result<String> {
        self.append_compaction_with_usage(
            summary,
            first_kept_entry_id,
            tokens_before,
            details,
            None,
            false,
        )
    }
}

// Test-only module. The bare `#[cfg(test)]` line makes the test region
// explicit to the source-hygiene scanner (whose `.expect(` exemption starts
// at that line); it intersects with the feature gate below, so the compiled
// code is unchanged.
#[cfg(test)]
#[cfg(all(test, feature = "session"))]
mod truncate_tests {
    use super::*;

    /// An empty file that `open` normalizes into a header-only transcript —
    /// the shape where the startup rows actually reach disk.
    fn header_only_session(label: &str) -> (PathBuf, SessionManager) {
        let dir = std::env::temp_dir().join(format!(
            "pir-session-truncate-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("session.jsonl");
        std::fs::write(&path, "").expect("empty session file");
        let session = SessionManager::open(&path).expect("open normalizes it to a header");
        (dir, session)
    }

    fn json_lines(path: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .expect("read session")
            .lines()
            .map(|line| serde_json::from_str(line).expect("every session line parses"))
            .collect()
    }

    #[test]
    fn truncate_cuts_the_orphaned_startup_row_from_an_unchanged_file() {
        let (dir, mut session) = header_only_session("normal");
        let path = session.path().to_path_buf();
        let header_len = std::fs::metadata(&path).expect("header metadata").len();
        session.fail_append_after_for_test(1, AppendFailure::BeforeWrite);
        assert!(
            session
                .append_startup_state("anthropic", "claude-sonnet-4-5", "high")
                .is_err(),
            "the pair reports the injected failure"
        );
        session.sync_now().ok();
        let bytes = std::fs::read(&path).expect("read after rollback");
        assert_eq!(
            bytes.len() as u64,
            header_len,
            "the orphaned model_change row is cut back to the header"
        );
        assert_eq!(json_lines(&path).len(), 1, "header only");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn truncate_never_extends_an_externally_shortened_session_file() {
        let (dir, mut session) = header_only_session("external");
        let path = session.path().to_path_buf();
        let header_len = std::fs::metadata(&path).expect("header metadata").len();
        // A real append records the file length in the manager's cache.
        let long_name = "x".repeat(4096);
        session
            .append_session_info(&long_name)
            .expect("session info row");
        let recorded_len = std::fs::metadata(&path).expect("appended metadata").len();
        assert!(
            recorded_len > header_len + 2_000,
            "the recorded row is long"
        );
        // The file is rewritten shorter behind the manager's back (header
        // only); the cached length stays at the pre-rewrite value.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("external rewrite handle")
            .set_len(header_len)
            .expect("external truncate");
        // The next startup pair fails after its first row, so the rollback
        // anchors on the stale (longer) recorded length.
        session.fail_append_after_for_test(1, AppendFailure::BeforeWrite);
        assert!(
            session
                .append_startup_state("anthropic", "claude-sonnet-4-5", "high")
                .is_err(),
            "the pair reports the injected failure"
        );
        session.sync_now().ok();
        let bytes = std::fs::read(&path).expect("read after skipped rollback");
        assert!(
            !bytes.contains(&0),
            "set_len must never NUL-pad a file that shrank externally \
             (len {} vs stale anchor {recorded_len}, header {header_len})",
            bytes.len()
        );
        assert!(
            bytes.len() as u64 <= recorded_len,
            "the stale anchor must not be adopted"
        );
        // Whatever the external writer left stays parseable, and the next
        // append starts from the real length.
        assert!(!json_lines(&path).is_empty());
        session
            .append_session_info("after the interruption")
            .expect("append after the skipped rollback");
        session.sync_now().ok();
        assert_eq!(
            json_lines(&path).len(),
            3,
            "header + orphaned model_change row + new row"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
