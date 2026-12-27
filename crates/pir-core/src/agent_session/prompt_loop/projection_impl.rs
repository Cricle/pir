use super::*;

impl AgentSession {
    /// RSS-B: build the prompt-start projection, extending the previous
    /// prompt's snapshot when the session grew by pure append.
    ///
    /// The cached messages are MOVED into the returned projection; no
    /// transcript-sized `Message` is cloned on the reuse path. A cache miss,
    /// an edit/compaction/branch change, or any count mismatch falls back to
    /// the unchanged full builder (`projection_build_count` moves only then).
    ///
    /// R3: a reused extend also returns its
    /// [`ParkToken`](crate::session_manager::projection::ParkToken) — the
    /// proof the run-end park validates in O(delta). The caller must keep it
    /// with the projection and drop it together (a projection rebuilt for a
    /// moved leaf has no token).
    pub(in crate::agent_session) async fn project_session_with_cache(
        &self,
        session: &Arc<tokio::sync::Mutex<SessionManager>>,
    ) -> crate::Result<PromptProjection> {
        let cached = self.take_cached_prompt_projection();
        let session_handle = Arc::clone(session);
        let (outcome, branch) = tokio::task::spawn_blocking(
            move || -> crate::Result<(
                crate::session_manager::projection::CachedProjectionOutcome,
                Vec<crate::compaction::PathEntryShared>,
            )> {
                let mut session = session_handle.blocking_lock();
                // PIR-SDK-018 R46: a LIVE-TRIMMED session must stay on its
                // tail window. Widening here re-materialized the whole
                // transcript on every prompt, so the allocator high-water
                // mark (and RSS) kept growing with history even though the
                // manager was trimmed between prompts. Only user paged opens
                // (attach/continue of a huge file) widen for a full context.
                if session.is_paged() && !session.is_live_trimmed() {
                    session.widen_to_full()?;
                }
                let outcome = session.build_session_projection_with_cache(cached);
                // The per-PROMPT branch snapshot: shared entry handles
                // (PIR-BIN-096) — the hook reads ids/flags off it, so the
                // owned-id shape would clone one `String` per path entry per
                // prompt for nothing.
                let branch = session.branch_path_shared(None);
                Ok((outcome, branch))
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("session startup blocking task failed: {error}"))??;
        if outcome.reused {
            self.record_projection_reuse();
        }
        Ok((outcome.projection, branch, outcome.park_token))
    }

    /// RSS-B: park the completed run's context as the next prompt's snapshot.
    ///
    /// The messages are taken out of `LoopResult.context` by move (no copy);
    /// `Arc::try_unwrap` guards against a retained event clone — in that
    /// (rare) case the cache stays empty and the next prompt pays one full
    /// build. Only append-only runs whose materialized context still matches
    /// the projection's message-count contract are cached.
    ///
    /// R3: when the prompt-start projection was served by the incremental
    /// extend, `park_token` carries its proof and the append-only/count
    /// validation runs in O(delta) (`SessionManager::validate_park_delta`).
    /// Any run without a token — full build (edit/compaction/branch/cache
    /// miss, continuations) or a walk that cannot conclude — keeps today's
    /// full validation unchanged.
    pub(in crate::agent_session) async fn park_completed_projection(
        &self,
        result: &mut crate::agent::agent_loop::LoopResult,
        run_start_leaf: Option<&str>,
        run_session_id: Option<&str>,
        park_token: Option<&crate::session_manager::projection::ParkToken>,
    ) {
        let Some(session) = &self.session else {
            self.clear_cached_prompt_projection();
            return;
        };
        let Some(run_session_id) = run_session_id else {
            return;
        };
        // PIR-SDK-018: a live-tail session drops its persisted prefix
        // instead of parking another full-transcript snapshot. This runs
        // BEFORE the `result.context` move / `Arc::try_unwrap` below: the
        // app-visible run result legitimately holds that `Arc`, and trim must
        // not depend on whether a host cloned it. The projection cache would
        // also hold one `Arc<FileEntry>` per projected entry, pinning the
        // exact memory the trim releases; the next prompt widens from the
        // append-only file and rebuilds (correct, just not cached).
        #[cfg(feature = "session")]
        {
            let mut manager = session.lock().await;
            if manager.id() == run_session_id {
                if let Some((max_bytes, max_entries)) = manager.live_tail_trim() {
                    if manager.resident_entries().len() > max_entries {
                        let trimmed = manager
                            .trim_resident_tail(max_bytes, max_entries)
                            .unwrap_or(false);
                        drop(manager);
                        if trimmed {
                            self.clear_cached_prompt_projection();
                            // The post-run `ctx` snapshot still holds the FULL
                            // transcript JSON (entries + rendered tree):
                            // republish from the resident tail so the plugin
                            // host releases it. Paged snapshots already have
                            // this tail semantics.
                            let model = self.current_model();
                            self.push_session_context(&model).await;
                            return;
                        }
                    }
                }
            }
        }
        let context = std::mem::replace(
            &mut result.context,
            Arc::new(pir_ai_types::Context::default()),
        );
        let Ok(context) = Arc::try_unwrap(context) else {
            // A host event still holds the run result; do not deep-clone the
            // transcript just to cache it.
            return;
        };
        let messages = context.messages;
        let cached = {
            let session = session.lock().await;
            // A storage swap mid-run must never park the outgoing transcript
            // against the replacement manager.
            if session.id() != run_session_id {
                return;
            }
            let leaf_id = session.leaf_id().map(str::to_owned);
            let Some(leaf_entry) = leaf_id.as_deref().and_then(|id| {
                session
                    .resident_entries()
                    .iter()
                    .find(|entry| entry.id() == Some(id))
                    .cloned()
            }) else {
                return;
            };
            // R3 fast path: the extend proved the delta up to the token's
            // leaf append-only and counted; only the entries this run walked
            // above its start anchor are re-checked. `Some(false)` is the
            // same rejection the full checks below would produce (a
            // non-append-safe entry or a count that cannot reconcile), only
            // cheaper; `None` (the anchor or the token's leaf left the live
            // path: branch reset/rewrite/window slide) falls through to the
            // unchanged full validation.
            let validated = match park_token {
                Some(token) => session
                    .validate_park_delta(token, leaf_id.as_deref(), run_start_leaf, messages.len())
                    .unwrap_or_else(|| {
                        session.projected_message_count_for_leaf(leaf_id.as_deref())
                            == messages.len()
                            && session.path_delta_is_append_only(run_start_leaf, leaf_id.as_deref())
                    }),
                None => {
                    session.projected_message_count_for_leaf(leaf_id.as_deref()) == messages.len()
                        && session.path_delta_is_append_only(run_start_leaf, leaf_id.as_deref())
                }
            };
            if !validated {
                return;
            }
            crate::session_manager::projection::CachedSessionProjection {
                leaf_id,
                leaf_entry: Some(leaf_entry),
                messages,
            }
        };
        self.store_cached_prompt_projection(cached);
    }
}
