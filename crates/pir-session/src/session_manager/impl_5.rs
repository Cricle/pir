use super::*;

impl SessionManager {
    /// [`Self::append_compaction`] with the upstream `fromHook` and `usage`
    /// parameters (upstream `appendCompaction(..., fromHook, usage)`):
    /// `usage` carries the summarizer call's usage, `from_hook` marks
    /// extension-generated compactions (it gates file-op carry-over in the
    /// next compaction's preparation).
    ///
    /// `from_hook` is RECORDED as given, `true` or `false`: pi's only
    /// `appendCompaction` call sites always pass the boolean
    /// (`agent-session.ts:2911/3237` pass `fromExtension`, initialized
    /// `false`), so a pi-written compaction row always carries
    /// `"fromHook"` — `false` for pi-generated (fixture
    /// `s-…/CB-pi-compacted.jsonl` rows 8/10). Files that genuinely lack the
    /// field (older writers) still read as `None` and are carried verbatim by
    /// rewrites; `None` no longer means "pi-generated".
    pub fn append_compaction_with_usage(
        &mut self,
        summary: impl Into<String>,
        first_kept_entry_id: Option<&str>,
        tokens_before: u64,
        details: Option<serde_json::Value>,
        usage: Option<Usage>,
        from_hook: bool,
    ) -> crate::Result<String> {
        let timestamp = iso_from_ms(now_ms());
        let id = self.generate_id();
        // Walk only the leaf path's SYSTEM contributions: the compaction entry
        // stores the replayed prompt/sections/tool loadout, and the projection
        // materialization that used to provide them cloned the whole
        // conversation at every compaction (see
        // `projection::current_system_message_from_entries`).
        let system_message = projection::current_system_message_from_entries(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
        )
        .map(|system| StoredSystemMessage {
            timestamp: ms_from_iso(&timestamp).unwrap_or(now_ms()),
            ..system
        });
        let entry = FileEntry::Compaction(CompactionEntry {
            id: id.clone(),
            parent_id: self.leaf_id.clone(),
            timestamp,
            summary: summary.into(),
            first_kept_entry_id: first_kept_entry_id
                .map(str::to_owned)
                .unwrap_or_else(|| id.clone()),
            tokens_before,
            details,
            first_kept_entry_index: None,
            usage,
            // pi's writer always passes the boolean (`fromExtension`,
            // agent-session.ts:2911/3237), so an app-written row always
            // carries `fromHook` — `false` for pi-generated.
            from_hook: Some(from_hook),
            system_message,
        });
        self.append_entry(entry)
    }

    /// Start a new branch from an earlier entry AND append a branch_summary
    /// entry capturing the abandoned path's context (upstream
    /// `branchWithSummary`). `entry_id: None` resets the leaf like
    /// [`Self::reset_leaf`]. Returns the branch-summary entry id.
    pub fn branch_with_summary(
        &mut self,
        entry_id: Option<&str>,
        summary: impl Into<String>,
        details: Option<serde_json::Value>,
        from_hook: Option<bool>,
        usage: Option<Usage>,
    ) -> crate::Result<String> {
        if let Some(entry_id) = entry_id {
            if !self.by_id.contains_key(entry_id) {
                anyhow::bail!("Entry {entry_id} not found");
            }
        }
        let from_id = self.leaf_id.clone().unwrap_or_else(|| "root".to_owned());
        // Append first: `append_entry` advances the leaf only after the write
        // succeeds, so a failed persistence leaves the prior leaf intact.
        let entry = FileEntry::BranchSummary(BranchSummaryEntry {
            id: self.generate_id(),
            parent_id: entry_id.map(str::to_owned),
            timestamp: iso_from_ms(now_ms()),
            from_id,
            summary: summary.into(),
            details,
            usage,
            from_hook,
        });
        self.append_entry(entry)
    }

    /// Append a custom entry (for extensions); returns the entry id.
    pub fn append_custom_entry(
        &mut self,
        custom_type: &str,
        data: Option<serde_json::Value>,
    ) -> crate::Result<String> {
        let entry = FileEntry::Custom(CustomEntry {
            custom_type: custom_type.to_owned(),
            data,
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
        });
        self.append_entry(entry)
    }

    /// Append a session info entry (display name); returns the entry id.
    pub fn append_session_info(&mut self, name: &str) -> crate::Result<String> {
        // Upstream `name.replace(/[\r\n]+/g, " ").trim()` (session-manager.ts:
        // 1305): each RUN of carriage returns / newlines collapses to ONE
        // space (the previous per-character mapping turned an N-character run
        // into N spaces).
        let mut collapsed = String::with_capacity(name.len());
        let mut in_newline_run = false;
        for c in name.chars() {
            if c == '\r' || c == '\n' {
                if !in_newline_run {
                    collapsed.push(' ');
                }
                in_newline_run = true;
            } else {
                collapsed.push(c);
                in_newline_run = false;
            }
        }
        let sanitized = collapsed.trim().to_owned();
        let entry = FileEntry::SessionInfo(SessionInfoEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            name: Some(sanitized),
        });
        self.append_entry(entry)
    }

    /// Append a custom message entry that participates in LLM context
    /// (upstream `appendCustomMessageEntry`); returns the entry id.
    pub fn append_custom_message_entry(
        &mut self,
        custom_type: &str,
        content: serde_json::Value,
        display: bool,
        details: Option<serde_json::Value>,
    ) -> crate::Result<String> {
        let entry = FileEntry::CustomMessage(CustomMessageEntry {
            custom_type: custom_type.to_owned(),
            content,
            display,
            details,
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
        });
        self.append_entry(entry)
    }

    /// Append a branch-local edit to an earlier model-visible entry (upstream
    /// `appendContextEdit`): `replacement: None` omits the target from
    /// context, `{content}` replaces only its content. String replacements on
    /// assistant/toolResult targets are normalized to a text block. Returns
    /// the entry id.
    pub fn append_context_edit(
        &mut self,
        target_id: &str,
        replacement: Option<serde_json::Value>,
    ) -> crate::Result<String> {
        let target = self
            .by_id
            .get(target_id)
            .map(|entry| FileEntry::clone(entry))
            .ok_or_else(|| anyhow::anyhow!("Entry {target_id} not found"))?;
        let branch = self.branch_entries(None)?;
        if !branch.iter().any(|entry| entry.id() == Some(target_id)) {
            anyhow::bail!("Entry {target_id} is not on the active branch");
        }
        let editable_role = match &target {
            FileEntry::Message(inner) => match inner.message.role() {
                "user" | "assistant" | "toolResult" => Some(inner.message.role().to_owned()),
                _ => None,
            },
            FileEntry::CustomMessage(_) => Some("custom".to_owned()),
            _ => None,
        };
        let Some(target_role) = editable_role else {
            anyhow::bail!("Entry {target_id} does not contribute editable model content");
        };
        let content_is_string = replacement.as_ref().is_some_and(|value| value.is_string());
        if replacement.is_some()
            && replacement
                .as_ref()
                .is_some_and(|value| !value.is_string() && !value.is_array())
        {
            anyhow::bail!("Context edit replacement must be null or contain string/array content");
        }
        // Upstream normalizes string replacements to [{type:"text",...}] ONLY
        // for assistant/toolResult targets; user and custom_message targets
        // keep the raw string content ({content: "str"}).
        let normalized = match (&replacement, target_role.as_str()) {
            (Some(value), role)
                if content_is_string && (role == "assistant" || role == "toolResult") =>
            {
                Some(serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": value.as_str().unwrap_or_default(),
                    }]
                }))
            }
            (Some(value), _) => Some(serde_json::json!({ "content": value })),
            (None, _) => None,
        };
        let replacement = normalized
            .map(serde_json::from_value::<ContextEditReplacement>)
            .transpose()
            .map_err(|error| anyhow::anyhow!("invalid context edit replacement: {error}"))?;
        let entry = FileEntry::ContextEdit(ContextEditEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            target_id: target_id.to_owned(),
            replacement,
        });
        self.append_entry(entry)
    }

    /// Append a label change on an entry (upstream `appendLabelChange`);
    /// `None` clears the label. An empty string is serialized as
    /// `label: ""` (upstream writes it) and clears the label like any falsy
    /// value. Returns the entry id.
    pub fn set_label(&mut self, target_id: &str, label: Option<&str>) -> crate::Result<String> {
        if !self.by_id.contains_key(target_id) {
            anyhow::bail!("Entry {target_id} not found");
        }
        let entry = FileEntry::Label(LabelEntry {
            id: self.generate_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_from_ms(now_ms()),
            target_id: target_id.to_owned(),
            label: label.map(str::to_owned),
        });
        self.append_entry(entry)
    }

    /// Get the label for an entry, if any.
    ///
    /// PAGED managers ([`Self::open_paged`]): `labels_by_id` is rebuilt by
    /// `build_index` from the resident `file_entries` only, so a label
    /// change stored in the skipped prefix is invisible here (a RESIDENT label
    /// entry can still label a prefix entry, and is returned). Whole-session
    /// label consumers must [`Self::widen_to_full`] first;
    /// [`Self::for_each_tree_row`] resolves prefix-entry labels from its
    /// streamed metadata without widening.
    pub fn get_label(&self, entry_id: &str) -> Option<String> {
        self.labels_by_id.get(entry_id).cloned()
    }

    /// The timestamp of an entry's latest label change, if any.
    ///
    /// PAGED managers: the same resident-window boundary as [`Self::get_label`]
    /// (`build_index` rebuilds the map from the resident entries only).
    pub fn label_timestamp_for(&self, entry_id: &str) -> Option<String> {
        self.label_timestamps_by_id.get(entry_id).cloned()
    }

    /// Append a session name change (upstream `appendSessionInfo`) and return
    /// the entry id.
    pub fn set_session_name(&mut self, name: Option<&str>) -> crate::Result<String> {
        match name {
            Some(name) => self.append_session_info(name),
            None => {
                // Explicit clear: a session_info entry with an empty name
                // (upstream `appendSessionInfo("")` serializes `name: ""`).
                let entry = FileEntry::SessionInfo(SessionInfoEntry {
                    id: self.generate_id(),
                    parent_id: self.leaf_id.clone(),
                    timestamp: iso_from_ms(now_ms()),
                    name: Some(String::new()),
                });
                self.append_entry(entry)
            }
        }
    }

    /// The current session name from the latest `session_info` entry, if any
    /// (upstream `getSessionName`; empty names clear the title).
    pub fn session_name(&self) -> Option<String> {
        for entry in self.file_entries.iter().rev() {
            if let FileEntry::SessionInfo(info) = entry.as_ref() {
                return info
                    .name
                    .as_ref()
                    .map(|name| name.trim().to_owned())
                    .filter(|name| !name.is_empty());
            }
        }
        None
    }

    /// Generate a unique 8-hex entry id (upstream `generateId`).
    pub(crate) fn generate_id(&self) -> String {
        for _ in 0..100 {
            let id = new_entry_id();
            if !self.by_id.contains_key(&id) {
                return id;
            }
        }
        // Fallback to a full UUID on (impossible) collisions.
        uuid::Uuid::new_v4().to_string()
    }

    // ------------------------------------------------------------------
    // Branching
    // ------------------------------------------------------------------

    /// Start a new branch from an earlier entry: moves the leaf pointer; the
    /// next append becomes a child of that entry (upstream `branch`).
    pub fn branch(&mut self, branch_from_id: &str) -> crate::Result<()> {
        if !self.by_id.contains_key(branch_from_id) {
            anyhow::bail!("Entry {branch_from_id} not found");
        }
        self.leaf_id = Some(branch_from_id.to_owned());
        Ok(())
    }

    /// Reset the leaf pointer to `None`; the next append creates a new root
    /// (upstream `resetLeaf`).
    pub fn reset_leaf(&mut self) {
        self.leaf_id = None;
    }

    /// Create a new session file containing only the path from root to the
    /// specified leaf (upstream `createBranchedSession`): labels are removed
    /// from the path and re-appended at the end, compaction cut points are
    /// remapped (self-retaining compactions keep their own id), and the new
    /// header points at the previous session via `parentSession`.
    pub fn create_branched_session(&mut self, leaf_id: &str) -> crate::Result<Option<PathBuf>> {
        // A paged manager's `branch_entries` walks the RESIDENT WINDOW only
        // (the window's oldest parent is not in the index), so the "path" it
        // would copy is a truncated transcript, not the session. Refuse before
        // touching `file_entries`/`session_id`/`session_file`: the old bail at
        // the final `rewrite_file` fired AFTER those were replaced (the
        // manager was left pointing at a never-written file), and a branch
        // whose truncated path held no user/assistant message never reached
        // the guard at all and returned `Ok` on the truncated history.
        self.reject_paged_rewrite()?;
        let previous_session_file = self.session_file.clone();
        let path = self.branch_entries(Some(leaf_id))?;
        if path.is_empty() {
            anyhow::bail!("Entry {leaf_id} not found");
        }

        // Filter out label entries; re-chain the retained path and remember
        // the replacements for cut-point remapping.
        let mut path_without_labels: Vec<FileEntry> = Vec::new();
        let mut replacement_by_label_id: BTreeMap<String, String> = BTreeMap::new();
        let mut pending_label_ids: Vec<String> = Vec::new();
        let mut path_parent_id: Option<String> = None;
        for entry in path {
            if let FileEntry::Label(label) = &entry {
                pending_label_ids.push(label.id.clone());
                continue;
            }
            let entry_id = entry.entry_id().to_owned();
            for label_id in pending_label_ids.drain(..) {
                replacement_by_label_id.insert(label_id, entry_id.clone());
            }
            let mut entry = entry;
            if let FileEntry::Compaction(compaction) = &mut entry {
                compaction.parent_id = path_parent_id.clone();
                // Preserve a self-retaining compaction instead of remapping.
                if compaction.first_kept_entry_id != compaction.id {
                    if let Some(replacement) =
                        replacement_by_label_id.get(&compaction.first_kept_entry_id)
                    {
                        compaction.first_kept_entry_id = replacement.clone();
                    }
                }
            } else {
                set_parent_id(&mut entry, path_parent_id.clone());
            }
            path_parent_id = Some(entry_id);
            path_without_labels.push(entry);
        }

        let new_session_id = new_session_id();
        let timestamp = iso_from_ms(now_ms());
        let file_timestamp = timestamp.replace([':', '.'], "-");
        let new_session_file = self
            .session_dir
            .join(format!("{file_timestamp}_{new_session_id}.jsonl"));
        let mut header = SessionHeader::new(new_session_id.clone(), self.cwd.clone(), timestamp);
        header.parent_session = if self.persist {
            previous_session_file.map(|path| path.to_string_lossy().into_owned())
        } else {
            None
        };

        // Collect labels for entries in the path.
        let mut path_entry_ids: std::collections::HashSet<String> = path_without_labels
            .iter()
            .map(|entry| entry.entry_id().to_owned())
            .collect();
        let mut labels_to_write: Vec<(String, String, String)> = Vec::new();
        for (target_id, label) in &self.labels_by_id {
            if path_entry_ids.contains(target_id) {
                let timestamp = self
                    .label_timestamps_by_id
                    .get(target_id)
                    .cloned()
                    .unwrap_or_else(|| iso_from_ms(now_ms()));
                labels_to_write.push((target_id.clone(), label.clone(), timestamp));
            }
        }

        // Label entries re-appended as children of the retained path.
        let mut parent_id = path_without_labels
            .last()
            .map(|entry| entry.entry_id().to_owned());
        let mut label_entries = Vec::new();
        for (target_id, label, label_timestamp) in labels_to_write {
            let id = loop {
                let candidate = new_entry_id();
                if !path_entry_ids.contains(&candidate) {
                    break candidate;
                }
            };
            path_entry_ids.insert(id.clone());
            let entry = FileEntry::Label(LabelEntry {
                id,
                parent_id: parent_id.clone(),
                timestamp: label_timestamp,
                target_id,
                label: Some(label),
            });
            parent_id = Some(entry.entry_id().to_owned());
            label_entries.push(entry);
        }

        let old_session_id = self.session_id.clone();
        let old_session_file = self.session_file.clone();
        let old_file_entries = std::mem::take(&mut self.file_entries);
        let old_append_file = self.append_file.take();
        let old_append_len = self.append_len;
        let old_append_identity = self.append_identity;
        let old_flushed = self.flushed;
        let old_leaf = self.leaf_id.clone();

        self.file_entries = Vec::with_capacity(1 + path_without_labels.len() + label_entries.len());
        self.file_entries.push(Arc::new(FileEntry::Session(header)));
        self.file_entries
            .extend(path_without_labels.drain(..).map(Arc::new));
        self.file_entries
            .extend(label_entries.drain(..).map(Arc::new));
        self.session_id = new_session_id;
        self.session_file = if self.persist {
            Some(new_session_file.clone())
        } else {
            None
        };
        // The branched file is a different file: never write through the
        // source session's cached handle, and move the writer lock with the
        // manager. Without this refresh the manager would keep the SOURCE
        // lock while the new branch file stayed unprotected.
        self.clear_append_handle();
        self.refresh_writer_lock();
        // The branch has its own random id/file; a claim attached to the
        // source session id no longer applies to this manager.
        self.create_lock = None;
        self.build_index();

        // A branch is immediately addressable by its caller (the TUI opens the
        // returned path), so persist it even when the retained path has no
        // conversation. On any write failure restore every live field before
        // returning: callers must never observe a half-switched manager.
        if self.persist {
            if let Err(error) = self.rewrite_file() {
                self.session_id = old_session_id;
                self.session_file = old_session_file;
                self.file_entries = old_file_entries;
                self.append_file = old_append_file;
                self.append_len = old_append_len;
                self.append_identity = old_append_identity;
                self.flushed = old_flushed;
                self.refresh_writer_lock();
                self.build_index();
                self.leaf_id = old_leaf;
                return Err(error);
            }
            self.flushed = true;
        } else {
            self.flushed = false;
        }
        Ok(if self.persist {
            Some(new_session_file)
        } else {
            None
        })
    }

    // ------------------------------------------------------------------
    // Context
    // ------------------------------------------------------------------

    /// Build the session context (what gets sent to the LLM) from the
    /// canonical projection.
    ///
    /// INVARIANT (borrowed projection): the projection walks the live
    /// `Arc<FileEntry>` list directly. [`Self::entries`] is for callers that
    /// need an owned snapshot; using it here deep-cloned the whole session
    /// (every stored tool result) into a temporary that the projection then
    /// copied again.
    pub fn build_context_entries(&self) -> crate::Result<Vec<Message>> {
        Ok(projection::build_session_messages_indexed(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
            Some(&self.entry_positions),
        ))
    }

    /// [`Self::build_session_projection`]'s message aggregate without the
    /// per-entry provenance metadata (`Vec<ProjectedSessionEntry>`): the
    /// whole-history readers (`AgentSession::transcript`, continuation
    /// rebuilds, cache-warm snapshots) only need the messages, so they skip
    /// the one `Arc` bump + `Range` per retained entry. Same walk, same
    /// retention/context-edit rules; the returned `Vec<Message>` is the same
    /// single materialization the projection would carry.
    pub fn build_session_messages(&self) -> Vec<Message> {
        projection::build_session_messages_indexed(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
            Some(&self.entry_positions),
        )
    }

    /// [`Self::build_context_entries`] aligned with the session entry ids
    /// each message came from (`Some(id)` for message entries, `None` for
    /// summaries, system replays, and custom messages).
    pub fn build_context_entries_with_ids(&self) -> crate::Result<Vec<(Option<String>, Message)>> {
        let projection = self.build_session_projection()?;
        Ok(projection
            .entries
            .iter()
            .flat_map(|entry| {
                let id = match entry.source_entry.as_ref() {
                    FileEntry::Message(inner) => Some(inner.id.clone()),
                    _ => None,
                };
                entry
                    .messages_in(&projection.messages)
                    .iter()
                    .map(move |message| (id.clone(), message.clone()))
            })
            .collect())
    }

    /// Per-entry projection metadata WITHOUT the messages
    /// ([`projection::build_projection_entry_meta`]): the compaction hooks run
    /// their trigger check and cut-point selection off this plus the live
    /// context's own message slices, so a transcript-sized session never pays
    /// a second copy of the conversation to decide whether to compact.
    pub fn projection_entry_meta(&self) -> Vec<crate::projection_types::ProjectionEntryMeta> {
        projection::build_projection_entry_meta_indexed(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
            Some(&self.entry_positions),
        )
    }

    /// Cheap re-derivation of [`Self::build_session_messages`]'s length over
    /// the live leaf path, sharing this manager's persistent position index
    /// (the prompt loop's per-prompt append-only fast path).
    pub fn projected_message_count_for_leaf(&self, leaf_id: Option<&str>) -> usize {
        projection::projected_message_count_for_leaf(
            &self.file_entries,
            leaf_id,
            !self.is_paged(),
            Some(&self.entry_positions),
        )
    }

    /// Whether the `from_leaf → to_leaf` delta is a pure append (see
    /// [`projection::path_delta_is_append_only`]) over the persistent index.
    pub fn path_delta_is_append_only(
        &self,
        from_leaf: Option<&str>,
        to_leaf: Option<&str>,
    ) -> bool {
        projection::path_delta_is_append_only(
            &self.file_entries,
            from_leaf,
            to_leaf,
            !self.is_paged(),
            Some(&self.entry_positions),
        )
    }

    /// The text of the last assistant message on the live context path,
    /// computed from the retained entries WITHOUT materializing the
    /// conversation (see [`projection::last_assistant_text_from_entries`]).
    /// The RPC `get_last_assistant_text` / state handlers call this on every
    /// poll; a transcript-sized projection per poll would be pure duplication.
    pub fn last_assistant_text(&self) -> Option<String> {
        projection::last_assistant_text_from_entries_indexed(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
            Some(&self.entry_positions),
        )
    }

    /// Borrowed metadata of the leaf path ([`algorithm::PathEntryMeta`]): the
    /// ids and the two entry kinds the projected-context estimate and the
    /// "newest entry is a compaction" short-circuit read. The full
    /// [`Self::branch_entries`] view (a deep copy of every entry on the path)
    /// is only needed when a caller hands the branch to an extension.
    pub fn branch_path_meta(
        &self,
        from_id: Option<&str>,
    ) -> Vec<crate::projection_types::PathEntryMeta> {
        self.projected_branch_path(from_id)
            .into_iter()
            .map(|entry| crate::projection_types::PathEntryMeta {
                id: entry.id().map(str::to_owned),
                is_compaction: matches!(entry, FileEntry::Compaction(_)),
                is_context_edit: matches!(entry, FileEntry::ContextEdit(_)),
            })
            .collect()
    }

    /// [`Self::branch_path_meta`] over SHARED entry handles
    /// ([`algorithm::PathEntryShared`]): the same walk, the same ids and the
    /// same two flags, but each path member keeps the manager's
    /// `Arc<FileEntry>` — a refcount bump instead of an id `String` clone per
    /// entry.
    ///
    /// This is the branch snapshot the per-prompt compaction gate and the
    /// run's threshold hook hold (`AgentSession::project_session_with_cache`
    /// → `ProjectionSnapshot`), and what `context_usage` walks; callers that
    /// need the owned-id shape (tests, the paged/print hosts, the
    /// start-or-resume snapshot in `agent_session::prompt_loop`) keep using
    /// [`Self::branch_path_meta`].
    pub fn branch_path_shared(
        &self,
        from_id: Option<&str>,
    ) -> Vec<crate::projection_types::PathEntryShared> {
        let leaf = from_id.or(self.leaf_id.as_deref());
        projection::build_session_path_shared(
            &self.file_entries,
            leaf,
            !self.is_paged(),
            Some(&self.entry_positions),
        )
        .into_iter()
        .map(crate::projection_types::PathEntryShared)
        .collect()
    }

    /// Build the full projection (upstream `buildSessionProjection`).
    ///
    /// "Full" describes the projection over its INPUT, the resident
    /// `file_entries` list. PAGED managers ([`Self::open_paged`]): that list is
    /// the RESIDENT TAIL WINDOW, so the projected messages (and the context /
    /// compaction views built from them) stop at the page start. Check
    /// [`Self::is_paged`]; a whole-session caller must [`Self::widen_to_full`]
    /// first ([`Self::for_each_prefix_entry`] streams entries without parent
    /// links, so it cannot rebuild this projection). The same resident list
    /// backs [`Self::build_context_entries`] /
    /// [`Self::build_context_entries_with_ids`] and the extension
    /// `ctx.sessionManager` snapshot's projection
    /// (`agent_session/session_ctx.rs`).
    ///
    /// Always exactly one `source_entry` clone per retained entry plus the
    /// `messages` aggregate: this used to start from [`Self::entries`]'s
    /// whole-session deep clone and paid two further copies of the retained
    /// range inside the projection.
    pub fn build_session_projection(&self) -> crate::Result<SessionProjection> {
        self.projection_builds.fetch_add(1, Ordering::Relaxed);
        Ok(projection::build_session_projection_indexed(
            &self.file_entries,
            self.leaf_id.as_deref(),
            !self.is_paged(),
            Some(&self.entry_positions),
        ))
    }
}
