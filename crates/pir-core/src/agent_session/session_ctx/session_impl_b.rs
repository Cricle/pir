use super::*;

impl AgentSession {
    // ------------------------------------------------------------------
    // RSS-B: prompt projection cache
    // ------------------------------------------------------------------

    /// Take the previous prompt's projection snapshot, if any. The caller
    /// either consumes it (incremental build) or drops it (fallback).
    pub(in crate::agent_session) fn take_cached_prompt_projection(
        &self,
    ) -> Option<crate::session_manager::projection::CachedSessionProjection> {
        self.prompt_projection_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Park a completed run's projection for the next prompt. Only called
    /// after the append-only/count validation succeeds.
    pub(in crate::agent_session) fn store_cached_prompt_projection(
        &self,
        cached: crate::session_manager::projection::CachedSessionProjection,
    ) {
        *self
            .prompt_projection_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cached);
    }

    /// Drop the snapshot without using it (failed runs, storage swaps).
    pub(in crate::agent_session) fn clear_cached_prompt_projection(&self) {
        *self
            .prompt_projection_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Count one prompt-start projection served by extending the previous
    /// snapshot instead of materializing the whole transcript.
    pub(in crate::agent_session) fn record_projection_reuse(&self) {
        self.projection_reuse_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Test/profiling probe: how many prompt-start projections reused the
    /// incremental snapshot (see [`Self::take_cached_prompt_projection`]).
    #[doc(hidden)]
    pub fn projection_reuse_count(&self) -> u64 {
        self.projection_reuse_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Push the live session/model snapshot backing the `ctx` facade.
    ///
    /// Returns whether the session-derived snapshot was rebuilt; `false` means
    /// the previous push's fingerprint still describes the live state, so the
    /// runtime/plugin host already holds the identical snapshot and the push
    /// is skipped.
    /// The per-thread metrics epoch key (rv-core-a P3): the persisted session
    /// identity, or a stable per-instance key for a store-less session, so two
    /// sequential sessions never share one counter epoch.
    fn session_metrics_epoch(&self) -> String {
        self.session_id()
            .or_else(|| {
                self.session_path()
                    .map(|path| path.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| format!("ephemeral:{:p}", self))
    }

    pub(in crate::agent_session) async fn push_session_context(&self, model: &Model) -> bool {
        self.push_session_context_with_projection(model, None).await
    }

    /// [`Self::push_session_context`] with a projection the caller already
    /// built for this run. The projection is serialized into the snapshot
    /// instead of rebuilding the whole transcript through
    /// `build_session_projection`. The caller must only pass one whose leaf
    /// still matches the live session (the prompt loop checks that before
    /// handing it over).
    pub(in crate::agent_session) async fn push_session_context_with_projection(
        &self,
        model: &Model,
        prebuilt_projection: Option<&crate::session_manager::SessionProjection>,
    ) -> bool {
        // rv-core-a P3: the thread-local snapshot counters describe ONE
        // session. A push from a different session starts a fresh epoch.
        super::begin_session_metrics_epoch(self.session_metrics_epoch());
        let Some(runtime) = self.event_extensions() else {
            // No JS face for this session (no runtime at all, or the
            // subagent shared-runtime fallback whose parent handle must not
            // receive the child's session state). The Rust plugin list is
            // still a full consumer: a builtin/inline-only session has no
            // other source for `entries`/`session_path`/`cwd`, and the todo
            // transcript replay + memory session binding read exactly those.
            // Push the SAME snapshot payload the JS path builds, native-only
            // so a shared parent handle never sees the child's state.
            if self.plugins.is_some() {
                return self
                    .push_session_context_native_only(model, prebuilt_projection)
                    .await;
            }
            return false;
        };
        // The snapshot's `context_tokens` is the LAST usage record (upstream
        // `SessionContextSnapshot.contextTokens` = "Estimated context tokens
        // (last usage)"), not a lifetime accumulator: `self.tokens` sums every
        // settle, so it would report a monotonically growing number that
        // `ctx.getContextUsage()` then turns into a bogus percentage.
        //
        // The live value is computed AFTER the fingerprint cache check below
        // (P3-01): the check only needs a candidate, and a cache HIT proves
        // the projection inputs — resident entries (count + last id), leaf,
        // storage identity, model (which carries `contextWindow`) and the
        // ephemeral history Arc — are unchanged, so the cached count is still
        // the live one. A usage record is a message ENTRY, so one can only
        // appear through an append, which moves `entry_count`/`last_entry_id`.
        // This keeps the hit path free of `context_usage()`'s O(entries)
        // metadata walk; a miss pays it once and stores the fresh value in
        // the fingerprint (shared by fingerprint and payload, so they agree).
        let cached_context_tokens = self
            .session_context_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|cache| cache.fingerprint.context_tokens);
        // Same resolution as the settings load: operator override, the
        // extension `project_trust` decision, then the trust store/policy.
        let trusted_project =
            crate::extensions::project_trust::resolve_project_trust(&self.cwd, &self.agent_dir);
        let model_json = serde_json::to_value(model).unwrap_or(JsonValue::Null);
        let context_window = model.context_window;
        // The session-derived payload is the expensive half (context
        // projection, full entry tree, per-entry projection copy, session
        // listing). Its fingerprint is computed FIRST so a hit can skip the
        // catalog/tool-surface rebuilds below as well; the runtime and the
        // plugin host already hold exactly the previous push's state.
        let history = match &self.session {
            Some(_) => None,
            None => Some(self.history_snapshot()),
        };
        let mut fingerprint = self
            .snapshot_fingerprint(
                model_json.clone(),
                trusted_project,
                &history,
                cached_context_tokens,
            )
            .await;
        // One cache lock decides the session-snapshot hit and takes every
        // sub-cache (session listing, tree, projection fragments, catalog
        // stamp, tool-surface key) plus the shared probe counters.
        //
        // The FRAGMENTS are TAKEN, not cloned: the cache entry is replaced at
        // the end of this push, so the old set has no future reader. A clone
        // would pin the Arc at refcount 2 for the whole push and force the
        // extend's structural clone on EVERY append (measured: +200k
        // allocs/push on the 8k probe) — `try_unwrap` must see refcount 1.
        let (
            session_snapshot_matches,
            cached_sessions,
            cached_tree,
            cached_branch,
            cached_fragments,
            cached_catalog,
            cached_tool_surface,
            stats,
        ) = {
            let mut cache = self
                .session_context_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match cache.as_mut() {
                Some(cache) => (
                    cache.matches(&fingerprint, &history),
                    if cache.sessions.matches(
                        fingerprint.sessions_dir.as_deref(),
                        fingerprint.sessions_modified,
                    ) {
                        Some(cache.sessions.clone())
                    } else {
                        None
                    },
                    cache.tree.clone(),
                    // Taken, not cloned: the cache entry is replaced at the
                    // end of this push, so the old branch text has no future
                    // reader.
                    cache.branch.take(),
                    cache.fragments.take(),
                    cache.catalog.clone(),
                    cache.tool_surface.clone(),
                    Arc::clone(&cache.stats),
                ),
                None => (
                    false,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Arc::new(ModelCatalogPushStats::default()),
                ),
            }
        };

        // Providers with a usable credential back the `pi.setModel` `false`
        // result (upstream returns false for unauthenticated providers), and
        // the model catalog backs `ctx.modelRegistry`/`modelRuntime`. Both
        // halves are cached by fingerprint: the ~1.7k-model `to_value`
        // serialization and the `load_pi_environment` settings/models/auth
        // reread only happen when the registry identity or one of the
        // credential files actually moved. A session-snapshot hit therefore
        // skips them too (R1-L1-008).
        let catalog_fingerprint = self.model_catalog_fingerprint(trusted_project);
        let (catalog_cache, catalog_rebuilt) = match cached_catalog {
            Some(cache) if cache.fingerprint == catalog_fingerprint => (Some(cache), false),
            _ => {
                let (catalog, credentials_ok) = self.build_model_catalog(&stats);
                catalog.apply_owned(runtime);
                // A transient credential-environment failure must not be
                // cached as a permanent empty auth list (P3-新-3): keep no
                // stamp so the next push retries. `apply_owned` still pushes
                // the catalog models with the permissive-empty convention.
                (
                    credentials_ok.then_some(ModelCatalogCache {
                        fingerprint: catalog_fingerprint,
                    }),
                    true,
                )
            }
        };

        // Host-pushed tool defs so the JS `getActiveTools`/`getAllTools`
        // facades see non-extension tools WITH their real description and
        // parameter schema: the session's core (builtin) tools first, then
        // every Rust-backend tool of the unified plugin registry (`subagent`,
        // `tool_search`, `codemode`, MCP-discovered `mcp__*` rows).
        // First name wins with CORE first — the same precedence
        // `merge_plugin_tools` applies when the run registry is built, so a
        // plugin can never shadow a core tool in the JS view either.
        // JS-extension tools are skipped: they already ride the QuickJS
        // registry export (`tool_defs`), and pushing them here would
        // duplicate their rows. Cached on the plugin registry generation, so
        // a steady prompt does not clone every def/schema again.
        let tool_surface_key = self.tool_surface_cache_key();
        let (tool_surface_cache, tool_surface_rebuilt) = match cached_tool_surface {
            Some(cache) if cache.key == tool_surface_key => (cache, false),
            _ => {
                self.push_tool_surface(runtime);
                (
                    ToolSurfaceCache {
                        key: tool_surface_key,
                    },
                    true,
                )
            }
        };

        // `ctx.modelRegistry.complete` host path: the completion closure built
        // for the session's current model (`__pir_host.modelCompleteJson`),
        // covering builtin/models.json providers the extension runtime cannot
        // stream itself. The session-scoped variant resolves the provider (and
        // OAuth credential) through this session's overlay instead of the
        // process-shared dynamic map (SNAP9 P2-S8-4). `actor_hooks: false`
        // omits the INLINE transport hooks that would re-enter the (suspended)
        // extension actor from inside the host op. Re-pushed before every
        // prompt, so a model switch is visible to the op.
        //
        // R1: the host op serializes the completion's message straight to the
        // extension (`CompleteOk { ok: true, message }`), a consumer face the
        // agent loop's take never reaches — a completion runs outside any
        // turn, so nothing takes the internal `pir_retry_class` carrier a
        // failed provider finalizer attached. Strip it at this seam, before
        // the message is handed to the runtime: the payload is carrier-free
        // while the real error text is unchanged.
        runtime.set_complete_fn(
            model.provider.as_str(),
            model.id.as_str(),
            without_retry_class_carrier(self.complete_fn_for_host_op_session_scoped(model)),
        );
        // The live session-only model scope (upstream `ctx.scopedModels`), not
        // an always-empty list: extension handlers read it to mirror the
        // host's model restriction.
        runtime.update_scoped_models(serialize_scoped_models(&self.scoped_models()));
        runtime.set_thinking_level_value(self.current_thinking().wire_key());
        runtime.set_system_prompt_value(&self.effective_system_prompt());

        if session_snapshot_matches {
            // The catalog/tool caches can invalidate independently of the
            // session-derived payload (an auth.json edit, a provider
            // registration); persist their fresh stamps so the next push
            // reuses instead of rebuilding a second time.
            if catalog_rebuilt || tool_surface_rebuilt {
                let mut cache = self
                    .session_context_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(cache) = cache.as_mut() {
                    if catalog_rebuilt {
                        // `None` clears a stale stamp after a failed
                        // credential load, forcing a retry next push.
                        cache.catalog = catalog_cache;
                    }
                    if tool_surface_rebuilt {
                        cache.tool_surface = Some(tool_surface_cache);
                    }
                }
            }
            return false;
        }
        // Cache miss: compute the live last-usage value once and use it for
        // BOTH the fingerprint being stored and the payload, so a usage change
        // and a rebuilt snapshot always agree. The counter is the P3-01
        // regression seam: a hit returns above and must not move it.
        CONTEXT_USAGE_CALLS.with(|calls| calls.set(calls.get().saturating_add(1)));
        let context_tokens = self
            .context_usage_with_projection(prebuilt_projection)
            .await
            .and_then(|usage| usage.tokens);
        fingerprint.context_tokens = context_tokens.unwrap_or(0);

        let (snapshot, sessions, tree, fragments, branch) = self
            .build_session_context_snapshot(SessionSnapshotInputs {
                model: model_json,
                context_window,
                trusted_project,
                context_tokens,
                sessions_dir: fingerprint.sessions_dir.clone(),
                sessions_modified: fingerprint.sessions_modified,
                cached_sessions,
                cached_tree,
                cached_branch,
                cached_fragments,
                prebuilt_projection,
                js_face: true,
            })
            .await;
        // Unified push: with a plugin host (always present alongside an
        // extension runtime) the host forwards the snapshot to the JS handle
        // it owns AND fans it out to the Rust plugin list
        // (`AgentPlugin::on_session_context`, the `tool-repair` builtin's model
        // reach). The direct runtime push is the no-host fallback — a single
        // JS push either way, so `ctx` state never sees a partial snapshot.
        match &self.plugins {
            Some(plugins) => plugins.update_session_context(snapshot),
            None => runtime.update_session_context(snapshot),
        }
        *self
            .session_context_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(SessionContextCache {
            fingerprint,
            history,
            sessions,
            tree,
            branch,
            fragments,
            catalog: catalog_cache,
            tool_surface: Some(tool_surface_cache),
            stats,
        });
        true
    }

    /// No-JS-runtime half of [`Self::push_session_context_with_projection`]:
    /// build and push the COMPLETE snapshot through the same fingerprint
    /// cache the runtime path uses, but only to the Rust plugin list
    /// ([`crate::plugins::PluginHost::update_session_context_native_only`]).
    /// The runtime-only pushes (catalog, tool surface, scoped models, `ctx`
    /// completion hooks) are skipped — this session has no runtime that owns
    /// them. This is the whole plugin contract for a builtin/inline-only
    /// session, and it shares the JS path's payload so todo replay, memory
    /// session binding and `tool-repair`'s model gate see identical values.
    async fn push_session_context_native_only(
        &self,
        model: &Model,
        prebuilt_projection: Option<&crate::session_manager::SessionProjection>,
    ) -> bool {
        // Same per-session metrics epoch on the native-only face (rv-core-a
        // P3); called directly by hosts as well as from the shared entry.
        super::begin_session_metrics_epoch(self.session_metrics_epoch());
        let Some(plugins) = &self.plugins else {
            return false;
        };
        let cached_context_tokens = self
            .session_context_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|cache| cache.fingerprint.context_tokens);
        let trusted_project =
            crate::extensions::project_trust::resolve_project_trust(&self.cwd, &self.agent_dir);
        let model_json = serde_json::to_value(model).unwrap_or(JsonValue::Null);
        let context_window = model.context_window;
        let history = match &self.session {
            Some(_) => None,
            None => Some(self.history_snapshot()),
        };
        let mut fingerprint = self
            .snapshot_fingerprint(
                model_json.clone(),
                trusted_project,
                &history,
                cached_context_tokens,
            )
            .await;
        let (
            session_snapshot_matches,
            cached_sessions,
            cached_tree,
            cached_branch,
            cached_fragments,
            stats,
        ) = {
            let mut cache = self
                .session_context_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match cache.as_mut() {
                Some(cache) => (
                    cache.matches(&fingerprint, &history),
                    if cache.sessions.matches(
                        fingerprint.sessions_dir.as_deref(),
                        fingerprint.sessions_modified,
                    ) {
                        Some(cache.sessions.clone())
                    } else {
                        None
                    },
                    cache.tree.clone(),
                    cache.branch.take(),
                    // Taken, not cloned — see the runtime path above: the
                    // extend's `try_unwrap` needs refcount 1.
                    cache.fragments.take(),
                    Arc::clone(&cache.stats),
                ),
                None => (
                    false,
                    None,
                    None,
                    None,
                    None,
                    Arc::new(ModelCatalogPushStats::default()),
                ),
            }
        };
        if session_snapshot_matches {
            // The plugin host already holds this exact payload; a second
            // push would only repeat the fan-out.
            return false;
        }
        // Same P3-01 ordering as the runtime path: the fingerprint check is
        // cheap, the usage walk is paid once on a miss and shared by both
        // the stored fingerprint and the payload.
        CONTEXT_USAGE_CALLS.with(|calls| calls.set(calls.get().saturating_add(1)));
        let context_tokens = self
            .context_usage_with_projection(prebuilt_projection)
            .await
            .and_then(|usage| usage.tokens);
        fingerprint.context_tokens = context_tokens.unwrap_or(0);
        let (snapshot, sessions, tree, fragments, branch) = self
            .build_session_context_snapshot(SessionSnapshotInputs {
                model: model_json,
                context_window,
                trusted_project,
                context_tokens,
                sessions_dir: fingerprint.sessions_dir.clone(),
                sessions_modified: fingerprint.sessions_modified,
                cached_sessions,
                cached_tree,
                cached_branch,
                cached_fragments,
                prebuilt_projection,
                js_face: false,
            })
            .await;
        plugins.update_session_context_native_only(snapshot);
        *self
            .session_context_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(SessionContextCache {
            fingerprint,
            history,
            sessions,
            tree,
            branch,
            fragments,
            // This host has no JS runtime face, so there is no catalog or
            // tool-surface state to stamp.
            catalog: None,
            tool_surface: None,
            stats,
        });
        true
    }

    /// Test/profiling seam: push the `ctx.sessionManager` snapshot for the
    /// current model and report whether the session-derived payload was
    /// rebuilt (`false` = the fingerprint cache reused the snapshot the
    /// runtime/plugin host already holds).
    #[doc(hidden)]
    pub async fn push_session_context_for_test(&self) -> bool {
        let model = self.current_model();
        self.push_session_context(&model).await
    }

    /// Test/profiling seam for the prompt-loop projection handoff: push the
    /// snapshot using an already materialized projection; the push must not
    /// build another one.
    #[doc(hidden)]
    pub async fn push_session_context_with_projection_for_test(
        &self,
        projection: &crate::session_manager::SessionProjection,
    ) -> bool {
        let model = self.current_model();
        self.push_session_context_with_projection(&model, Some(projection))
            .await
    }

    /// Test seam for the P3-01 cache-hit short circuit: how many
    /// `context_usage()` walks `push_session_context` paid for on the calling
    /// thread since the last reset. A cache hit must not move it.
    #[doc(hidden)]
    pub fn session_context_usage_calls_for_test(&self) -> u64 {
        CONTEXT_USAGE_CALLS.with(|calls| calls.get())
    }

    /// Reset [`Self::session_context_usage_calls_for_test`].
    #[doc(hidden)]
    pub fn reset_session_context_usage_calls_for_test(&self) {
        CONTEXT_USAGE_CALLS.with(|calls| calls.set(0));
    }

    /// Test seam: run `sync_plugin_providers` (the per-prompt plugin provider
    /// pass) exactly like `run_prompt` does, so a test can observe that a
    /// re-sync with unchanged definitions does not invalidate the catalog
    /// fingerprint.
    #[doc(hidden)]
    pub async fn sync_plugin_providers_for_test(&self) {
        if let Some(plugins) = &self.plugins {
            self.sync_plugin_providers(plugins).await;
        }
    }

    /// Test seam: rebuild the plugin registry (the `/reload` definition
    /// refresh) and then run the per-prompt provider sync, so a test can flip
    /// a plugin `pi.registerProvider` definition between syncs.
    #[doc(hidden)]
    pub async fn refresh_plugin_registry_and_sync_providers_for_test(&self) {
        if let Some(plugins) = &self.plugins {
            plugins.rebuild_registry().await;
            self.sync_plugin_providers(plugins).await;
        }
    }

    /// Test seam: whether THIS session's `extension_api_keys` map holds a key
    /// installed by `sync_plugin_providers` for `provider`. A subagent child
    /// shares its parent's `ProviderRegistry` but must install its own copy;
    /// the registry alone cannot answer this (SNAP3 P2-1).
    #[doc(hidden)]
    pub fn extension_api_key_installed_for_test(&self, provider: &str) -> bool {
        self.extension_api_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(provider)
    }

    /// Test seam: the plugin API key THIS session installed for `provider`.
    /// Shared-registry children must keep their own value; the map is
    /// per-session even though the registry is not (SNAP3 P2-1, SNAP4).
    #[doc(hidden)]
    pub fn extension_api_key_for_test(&self, provider: &str) -> Option<String> {
        self.extension_api_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(provider)
            .cloned()
    }

    /// Test/profiling probe for the R1-L1-008 cache:
    /// `(catalog registry pushes, model rows pushed,
    /// credential-environment loads)` paid since the last reset.
    ///
    /// The first two counters live at `ExtensionHandle::update_model_registry`
    /// — the common sink every catalog rebuild must reach — so a regression
    /// that rebuilds the catalog OUTSIDE `build_model_catalog` is still
    /// counted (P2-新-2). The credential counter lives in
    /// `authenticated_providers`, the session's only `load_pi_environment`
    /// caller for this path. A cache hit must leave all three at zero.
    #[doc(hidden)]
    pub fn model_catalog_push_stats(&self) -> (u64, u64, u64) {
        let (catalog_pushes, model_rows) = self
            .extensions
            .as_ref()
            .map(ExtensionHandle::model_registry_push_stats_for_test)
            .unwrap_or((0, 0));
        let credential_environment_loads = self
            .session_context_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|cache| {
                cache
                    .stats
                    .credential_environment_loads
                    .load(std::sync::atomic::Ordering::Relaxed)
            })
            .unwrap_or(0);
        (catalog_pushes, model_rows, credential_environment_loads)
    }

    /// Reset [`Self::model_catalog_push_stats`].
    #[doc(hidden)]
    pub fn reset_model_catalog_push_stats(&self) {
        if let Some(runtime) = &self.extensions {
            runtime.reset_model_registry_push_stats_for_test();
        }
        if let Some(cache) = self
            .session_context_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            cache
                .stats
                .credential_environment_loads
                .store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The cheap fingerprint described on [`SnapshotFingerprint`].
    async fn snapshot_fingerprint(
        &self,
        model: JsonValue,
        project_trusted: bool,
        history: &Option<HistorySnapshot>,
        context_tokens: Option<u64>,
    ) -> SnapshotFingerprint {
        let (
            session_cwd,
            entry_count,
            last_entry_id,
            leaf_id,
            sessions_dir,
            session_id,
            session_path,
        ) = match &self.session {
            Some(session) => {
                let session = session.lock().await;
                // Borrowed resident slice: no entry clone, no tree walk.
                let resident = session.resident_entries();
                let last_entry_id = resident
                    .iter()
                    .rev()
                    .find(|entry| !entry.is_header())
                    .map(|entry| entry.entry_id().to_owned());
                let dir = session
                    .path()
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                (
                    session.cwd().to_owned(),
                    resident.len(),
                    last_entry_id,
                    session.leaf_id().map(str::to_owned),
                    Some(dir),
                    // The MANAGER's identity, not the facade's cached copy:
                    // `create_branched_session` rewrites the storage in place
                    // (new id + file) without refreshing the facade cells, and
                    // a branch that keeps the same entries would otherwise
                    // fingerprint as unchanged.
                    Some(session.id().to_owned()),
                    session.session_file().map(Path::to_path_buf),
                )
            }
            None => (
                self.cwd.display().to_string(),
                history.as_ref().map_or(0, |messages| messages.len()),
                None,
                None,
                None,
                self.session_id(),
                self.session_path(),
            ),
        };
        // Filesystem metadata is read AFTER the session lock is released: a
        // slow/network path must never serialize every session operation
        // behind a stat call. Same value as the in-lock read.
        let sessions_modified = sessions_dir.as_deref().and_then(|dir| {
            std::fs::metadata(dir)
                .and_then(|metadata| metadata.modified())
                .ok()
        });
        SnapshotFingerprint {
            model,
            session_id,
            session_path,
            session_cwd,
            entry_count,
            last_entry_id,
            leaf_id,
            context_tokens: context_tokens.unwrap_or(0),
            pending_messages: self.pending_messages.load(Ordering::SeqCst),
            project_trusted,
            sessions_dir,
            sessions_modified,
        }
    }

    /// Build the session-derived snapshot payload (the expensive half), the
    /// `sessions` listing cache entry, and the rendered-tree cache entry that
    /// go with it.
    async fn build_session_context_snapshot(
        &self,
        inputs: SessionSnapshotInputs<'_>,
    ) -> (
        SessionContextSnapshot,
        CachedSessions,
        Option<Arc<CachedTree>>,
        Option<CachedProjectionFragments>,
        Option<CachedBranchText>,
    ) {
        let SessionSnapshotInputs {
            model,
            context_window,
            trusted_project,
            context_tokens,
            sessions_dir,
            sessions_modified,
            cached_sessions,
            cached_tree,
            cached_branch,
            cached_fragments,
            prebuilt_projection,
            js_face,
        } = inputs;
        // Session-manager snapshot extensions: header, branch, full tree,
        // leaf, labels, and the session projection backing the new
        // `ctx.sessionManager` methods. ONE session lock covers all of it; the
        // `sessions` directory listing below runs after it is released.
        let (
            entries,
            cwd_value,
            header,
            branch,
            tree_json,
            leaf_id,
            labels,
            projection,
            tree_cache,
            fragments_cache,
            branch_cache,
        ) = match &self.session {
            Some(session) => {
                let session = session.lock().await;
                let cwd_value = Some(session.cwd().to_string());
                let header = serde_json::to_value(session.header()).unwrap_or(JsonValue::Null);
                // Borrowed branch TEXT (PIR-SDK-027): `branch_entries` is this
                // same path walk followed by a deep clone of every entry, and
                // the old `to_value` then materialized a second transcript-
                // sized `Value`. Serializing the borrowed entries into one
                // pre-rendered string produces identical JSON bytes with no
                // intermediate value tree (the manager's `Arc<FileEntry>` list
                // stays shared).
                //
                // R7: the text is CACHED and extended rather than re-rendered:
                // an append parents off the current leaf and advances it, so
                // the leaf path only ever grows at its END, and the cached
                // text minus its closing `]` splices directly with the
                // appended entries' serialized texts. Any non-append
                // structural change (branch, reset, trim/widen, storage
                // switch) fails the covered-path-ids prefix check inside
                // `build_branch_text` and falls back to the full borrowed
                // render, byte-identical by construction.
                // Native-only hosts never read the branch (`getBranch()` is
                // a JS facade): skip the whole-path render and its
                // transcript-sized text.
                let branch_key = BranchTextCacheKey {
                    session_id: session.id().to_owned(),
                    session_path: session.session_file().map(Path::to_path_buf),
                    entry_count: session.resident_entries().len(),
                    leaf_id: session.leaf_id().map(str::to_owned),
                    storage_generation: session.storage_generation(),
                };
                let (branch, branch_cache) = if js_face {
                    let (text, cache) = build_branch_text(&session, branch_key, cached_branch);
                    (text, Some(cache))
                } else {
                    (Arc::<str>::from(""), None)
                };
                // Labels are read off the BORROWED resident entry list (no
                // clone — the old code paid a whole-session `entries()`
                // clone just for this map). `tree()` below internally
                // calls `entries()` and deep-clones each entry into its
                // node; the public API has no borrowed forest builder, so
                // that copy is unavoidable (documented residual).
                // Native-only hosts never read the label map (`getLabel()`
                // is a JS facade): the walk and its owned ids are skipped.
                let mut labels_map = serde_json::Map::new();
                if js_face {
                    for entry in session.resident_entries() {
                        if entry.is_header() {
                            continue;
                        }
                        if let Some(id) = entry.id() {
                            if let Some(label) = session.get_label(id) {
                                labels_map.insert(id.to_string(), JsonValue::String(label));
                            }
                        }
                    }
                }
                // Nested forest with the upstream `SessionTreeNode`
                // contract (session-manager.ts:199-207: entry/children/
                // label/labelTimestamp) — the SAME builder the RPC
                // `get_tree` answers with (session_manager::
                // SessionManager::tree), so the JS `getTree()`/
                // `getEntry()`/`getLeafEntry()` facades walk real nodes.
                //
                // The snapshot carries the tree as PRE-RENDERED JSON TEXT:
                // the forest nests one level per entry, and a deeply
                // nested `Value` both serializes and DROPS with one stack
                // frame per level (serde_json has no stack-safe path for
                // either), which overran a 2 MiB thread on a 2000-entry
                // session. `getSessionManagerJson` splices this text into
                // the reply, so the JS side still parses the same nested
                // array.
                //
                // The rendered text is cached ACROSS rebuilds (keyed on the
                // storage identity + resident entry count + leaf id) and
                // kept as a SPLIT structure (per-node head/children/tail),
                // so the usual rebuild — an append of new entries — splices
                // only the new nodes' text and re-renders by concatenation:
                // no `tree()` deep clone and no re-serialization of any
                // existing entry. A structural change (fork/branch, label
                // rewrite, trim, paged widen) or a cache miss falls back to
                // the full `forest_to_json_iterative` render.
                let tree_key = TreeCacheKey {
                    session_id: session.id().to_owned(),
                    session_path: session.session_file().map(Path::to_path_buf),
                    entry_count: session.resident_entries().len(),
                    leaf_id: session.leaf_id().map(str::to_owned),
                };
                // The tree cache consumes its key (it becomes the extended
                // cache entry's key); the fragment cache below re-derives the
                // SAME key (same inputs, same value) and the fragment cache
                // entry stores the clone.
                let fragment_key = tree_key.clone();
                // Native-only hosts never read the tree (`getTree()` is a
                // JS facade): skip the full render and its split arena, and
                // never retain the rendered text.
                let (tree_json, tree_cache) = if !js_face {
                    (Arc::<str>::from(""), None)
                } else {
                    match cached_tree {
                        Some(cached) if cached.key == tree_key => {
                            (cached.text.clone(), Some(cached))
                        }
                        Some(cached)
                            if cached.incremental_ok
                                && cached.key.session_id == tree_key.session_id
                                && cached.key.session_path == tree_key.session_path
                                && tree_key.entry_count > cached.key.entry_count =>
                        {
                            // Prefix continuity: walk the resident entries
                            // backwards and stop at the sentinel — the entries
                            // passed must be exactly the append delta.
                            let sentinel = cached.last_node_id.clone();
                            let delta_target = tree_key.entry_count - cached.key.entry_count;
                            let mut new_entries: Vec<&crate::session_manager::FileEntry> =
                                Vec::new();
                            let mut prefix_ok = false;
                            for entry in session.resident_entries().iter().rev() {
                                if entry.is_header() {
                                    // Headers only ever sit at the file front, so
                                    // one encountered mid-delta means the
                                    // resident list was rewritten: fall back.
                                    if new_entries.len() < delta_target {
                                        break;
                                    }
                                    prefix_ok = true;
                                    break;
                                }
                                if entry.entry_id() == sentinel.as_str() {
                                    prefix_ok = new_entries.len() == delta_target;
                                    break;
                                }
                                if new_entries.len() >= delta_target {
                                    // More non-header entries than the count
                                    // delta explains (rewritten list): fall back.
                                    prefix_ok = false;
                                    break;
                                }
                                new_entries.push(entry.as_ref());
                            }
                            // A label entry changes an EXISTING node's rendered
                            // label fields, which the splice cannot patch; the
                            // full render handles it.
                            let has_label_entry = new_entries.iter().any(|entry| {
                                matches!(entry, crate::session_manager::FileEntry::Label(_))
                            });
                            if prefix_ok && !has_label_entry && !new_entries.is_empty() {
                                new_entries.reverse();
                                let resolve_label = |id: &str| {
                                    (session.get_label(id), session.label_timestamp_for(id))
                                };
                                // The Arc is this push's private copy unless a
                                // concurrent reader holds the previous snapshot's
                                // clone; `unwrap_or_clone` mutates in place in the
                                // common case and clones once (the old full-render
                                // cost) when shared.
                                let mut cached = match Arc::try_unwrap(cached) {
                                    Ok(cached) => cached,
                                    Err(shared) => (*shared).clone(),
                                };
                                match extend_cached_forest(
                                    &mut cached,
                                    &new_entries,
                                    &resolve_label,
                                ) {
                                    Some(()) => {
                                        let last_id = new_entries
                                            .last()
                                            .map(|entry| entry.entry_id().to_owned())
                                            .unwrap_or_else(|| cached.last_node_id.clone());
                                        cached.key = tree_key;
                                        cached.node_count += new_entries.len();
                                        cached.last_node_id = last_id;
                                        let text: Arc<str> = render_cached_forest(&cached).into();
                                        cached.text = Arc::clone(&text);
                                        (text, Some(Arc::new(cached)))
                                    }
                                    // Structural surprise: full render.
                                    None => full_render_tree(tree_key, &session),
                                }
                            } else {
                                full_render_tree(tree_key, &session)
                            }
                        }
                        _ => full_render_tree(tree_key, &session),
                    }
                };
                let leaf_id = session.leaf_id().map(str::to_owned);
                // ONE projection build feeds both `entries` and
                // `projection`: `build_context_entries()` is defined as
                // the projection's `messages`, so the old second walk over
                // the leaf path + message materialization was pure
                // duplication.
                //
                // ROUND 2 (PIR-SDK-027): the per-entry message views are
                // additionally CACHED as owned `JsonValue` fragments. The
                // same key the tree cache uses (storage identity + resident
                // entry count + leaf id) describes the retained-entry LIST:
                // an append adds views at the end and never rewrites old
                // ones, so the cached fragments extend by the appended
                // views; a fork/branch/label/trim/rewrite (key mismatch,
                // count shrink, or sentinel break) falls back to a full
                // fragment build. The aggregate `entries` value is assembled
                // from the SAME fragments (one array move), so the push
                // never re-serializes a retained entry a second time.
                let (entries, projection, fragments_cache) = 'snapshot: {
                    // Build the projection FIRST: the fragment cache's
                    // continuity check is defined against the projection's
                    // entry list (the list the fragment vec is index-aligned
                    // with), so it cannot run before that list exists.
                    //
                    // The sentinel is NOT the last resident file entry: a
                    // `branch`/`reset_leaf` moves the leaf without touching
                    // `file_entries`, so the resident tail still names an
                    // off-path sibling while the projection ends earlier.
                    // Validating against the resident list accepted those
                    // branches and spliced cached views at the wrong positions
                    // (AGENT-1).
                    // Borrow the prebuilt projection when it is still valid for
                    // the live leaf; only a stale (or absent) one is rebuilt.
                    // Taking it by value here would deep-clone the whole
                    // transcript on every push, which is the cost this cache
                    // exists to avoid.
                    let rebuilt_projection;
                    let built_projection = match prebuilt_projection
                        .filter(|projection| projection_leaf_matches(&session, projection))
                    {
                        Some(projection) => projection,
                        None => match session.build_session_projection() {
                            Ok(projection) => {
                                rebuilt_projection = projection;
                                &rebuilt_projection
                            }
                            Err(_) => {
                                // A build failure publishes the `null` fallback
                                // and retains no fragment set, so the next push
                                // full-builds.
                                break 'snapshot (
                                    Arc::new(JsonValue::Null),
                                    Arc::<str>::from("null"),
                                    CachedProjectionFragments {
                                        key: fragment_key,
                                        fragments: Arc::new(
                                            crate::session_manager::ProjectionEntryFragments {
                                                fragments: Vec::new(),
                                                aggregate: None,
                                                aggregate_text: None,
                                                projection_json: None,
                                            },
                                        ),
                                        last_entry_id: String::new(),
                                    },
                                );
                            }
                        },
                    };
                    let cached_extension = cached_fragments.and_then(|cached| {
                        // The FRAGMENT count (projection entries cached) is
                        // the append boundary the splice uses.
                        let cached_views = cached.fragments.fragments.len();
                        if cached_views == 0 {
                            // An empty projection extends by everything — but
                            // only a set with NO rendered text slots. A set
                            // built for an EMPTY projection (leaf moved to
                            // `None`/an out-of-range target — `reset_leaf`,
                            // an empty session) still carries its rendered
                            // `[]` / `{"entries":[],"messages":[]}` slots, and
                            // the extender's text splices assume at least one
                            // cached element (they strip only the closing
                            // bracket), so splicing from it would emit a
                            // leading comma (`[,m1]` in the aggregate,
                            // `{"entries":[,{...}` in the projection object) —
                            // invalid JSON in the pushed wire snapshot
                            // (pre-existing at HEAD `fa6e498`; found by the R7
                            // branch-text test). Full-build instead: the
                            // fragment bytes are identical, and the cost is
                            // one fragment build on the first append after an
                            // empty-projection push.
                            if cached.fragments.aggregate_text.is_some()
                                || cached.fragments.projection_json.is_some()
                            {
                                return None;
                            }
                            return Some((cached.fragments, 0usize));
                        }
                        if fragment_key.session_id != cached.key.session_id
                            || fragment_key.session_path != cached.key.session_path
                        {
                            return None;
                        }
                        // Sentinel continuity over the PROJECTION's entries.
                        // The cached set covers the first `cached_views`
                        // projected entries, so continuity holds iff that
                        // position still carries the cached last entry. The
                        // projected list is a chain (each entry's parent is
                        // its predecessor), so one matching id proves the
                        // whole prefix: the entries before it are its
                        // ancestors, uniquely determined.
                        //
                        // An append parents off the leaf and keeps the prefix
                        // intact; a branch to an ancestor makes the cached id
                        // appear EARLIER (so a different entry sits at this
                        // index), and a branch to a sibling replaces it. A
                        // compaction rewrites the retained prefix and moves
                        // the boundary too.
                        //
                        // Do NOT compare leaf ids instead: every append
                        // ADVANCES the leaf, so leaf equality would reject the
                        // steady append this cache exists for.
                        let projected = &built_projection.entries;
                        if projected.len() < cached_views {
                            return None;
                        }
                        if projected[cached_views - 1].source_entry.entry_id()
                            != cached.last_entry_id.as_str()
                        {
                            return None;
                        }
                        Some((cached.fragments, cached_views))
                    });
                    let (entries, text, fragments) =
                        serialize_projection_snapshot(built_projection, cached_extension, js_face);
                    (
                        entries,
                        text,
                        CachedProjectionFragments {
                            key: fragment_key,
                            fragments: Arc::new(fragments),
                            last_entry_id: projection_last_entry_id(built_projection),
                        },
                    )
                };
                (
                    entries,
                    cwd_value,
                    header,
                    branch,
                    tree_json,
                    leaf_id,
                    JsonValue::Object(labels_map),
                    projection,
                    tree_cache,
                    Some(fragments_cache),
                    branch_cache,
                )
            }
            None => (
                Arc::new(
                    serde_json::to_value(self.history_snapshot().as_slice())
                        .unwrap_or(JsonValue::Null),
                ),
                Some(self.cwd.display().to_string()),
                JsonValue::Null,
                Arc::<str>::from("null"),
                Arc::<str>::from(""),
                None,
                JsonValue::Object(serde_json::Map::new()),
                Arc::<str>::from("null"),
                None,
                None,
                None,
            ),
        };
        // The session list is cached separately from the fingerprint-driven
        // rebuild: the usual rebuild (new entries after a run) does not
        // invalidate the listing, and its directory mtime is part of the
        // fingerprint so an added/removed session still forces a miss. On a
        // miss the directory/header scan is blocking I/O and runs on the
        // blocking pool — this async path (the per-prompt snapshot push) must
        // not stall a Tokio worker.
        // `ReadonlySessionManager.getSessionDir()`: capture the display form
        // before the listing cache below takes ownership of the path.
        let session_dir = sessions_dir.as_ref().map(|dir| dir.display().to_string());
        let (sessions, sessions_cache) = match &self.session {
            Some(_) => match cached_sessions {
                Some(cached) => (cached.value.clone(), cached),
                None => {
                    let dir = sessions_dir.clone().unwrap_or_else(|| PathBuf::from("."));
                    let summaries = tokio::task::spawn_blocking(move || {
                        crate::session_manager::SessionManager::list_sessions(&dir, None)
                    })
                    .await
                    .unwrap_or_default();
                    let rows: Vec<JsonValue> = summaries
                        .iter()
                        .map(|summary| {
                            serde_json::json!({
                                "id": summary.id,
                                "path": summary.path.display().to_string(),
                                "cwd": summary.cwd,
                                "name": summary.name,
                                "parentSessionPath": summary.parent_session_path,
                                "messageCount": summary.message_count,
                                "firstMessage": summary.first_message,
                                "modifiedMs": summary
                                    .modified
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|duration| duration.as_millis() as u64)
                                    .unwrap_or(0),
                            })
                        })
                        .collect();
                    let value = JsonValue::Array(rows);
                    (
                        value.clone(),
                        CachedSessions {
                            dir: sessions_dir,
                            modified: sessions_modified,
                            value,
                        },
                    )
                }
            },
            None => (
                JsonValue::Null,
                CachedSessions {
                    dir: None,
                    modified: None,
                    value: JsonValue::Null,
                },
            ),
        };
        let snapshot = SessionContextSnapshot {
            model,
            entries,
            sessions,
            session_id: self.session_id(),
            session_path: self
                .session_path()
                .as_ref()
                .map(|path| path.display().to_string()),
            // Upstream `ReadonlySessionManager.getSessionDir()`: the
            // directory the session file lives in. Reuse the fingerprint's
            // already-computed value (session path's parent, or the manager's
            // own dir), so the snapshot does not stat it again.
            session_dir,
            // The last-usage value computed by `push_session_context` (the
            // same value the fingerprint used); `None`/zero means unknown.
            context_tokens: context_tokens.filter(|tokens| *tokens > 0),
            context_window: Some(context_window),
            has_pending_messages: self.pending_messages.load(Ordering::SeqCst) > 0,
            project_trusted: trusted_project,
            cwd: cwd_value,
            header,
            branch_json: branch,
            tree_json,
            leaf_id,
            labels,
            projection_json: projection,
            // Upstream `SessionManager.isPersisted()` (session-manager.ts:1136-1138):
            // the AgentSession slot's file-backedness, for reading hosts. An
            // in-memory manager's `path()` is the empty placeholder path, so
            // emptiness is the `session_file() == None` signal here.
            session_persisted: Some(
                self.session_path()
                    .is_some_and(|path| !path.as_os_str().is_empty()),
            ),
        };
        (
            snapshot,
            sessions_cache,
            tree_cache,
            fragments_cache,
            branch_cache,
        )
    }

    /// The cheap fingerprint described on [`ModelCatalogFingerprint`]. Reads
    /// only provider identities/names, virtual-model identities, the
    /// refresh-capable and plugin-owned dynamic providers' current model
    /// definitions, the plugin provider definitions' config hashes, four
    /// file stamps (with content hashes) and the auth-relevant environment —
    /// no catalog serialization and no settings/models/auth parse.
    fn model_catalog_fingerprint(&self, trusted_project: bool) -> ModelCatalogFingerprint {
        // `pi.registerProvider` definitions are re-applied (and their dynamic
        // `Arc` rebuilt) on every prompt by `sync_plugin_providers`. Their
        // address is therefore NOT an identity; the definition config hash
        // plus the resulting model content are (P2-新-1).
        let plugin_definitions = plugin_provider_definitions(self.plugins.as_deref());
        let dynamic_ids: BTreeSet<String> = self
            .registry
            .dynamic
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        let providers =
            self.registry
                .providers()
                .iter()
                .map(|provider| {
                    let plugin_config = dynamic_ids
                        .contains(provider.id())
                        .then(|| plugin_definitions.get(provider.id()).copied())
                        .flatten();
                    // Catalog and dynamic providers are immutable snapshots; a
                    // runtime registration replaces the `Arc`, and a remote
                    // overlay update swaps the dynamic-map entry. The address
                    // therefore identifies the exact model list without cloning
                    // it. Plugin-owned and in-place-refresh providers use their
                    // model content instead.
                    ProviderCatalogFingerprint {
                        id: provider.id().to_owned(),
                        name: provider.name().to_owned(),
                        identity: if plugin_config.is_some() {
                            0
                        } else {
                            Arc::as_ptr(provider) as *const () as usize
                        },
                        plugin_config,
                        models_content: (provider.supports_refresh() || plugin_config.is_some())
                            .then(|| {
                                provider
                                    .get_models()
                                    .iter()
                                    .map(|model| hash_bytes(format!("{model:?}").as_bytes()))
                                    .collect()
                            }),
                    }
                })
                .collect();
        let virtual_models = self
            .registry
            .virtual_models()
            .iter()
            .map(|registration| VirtualModelFingerprint {
                provider: registration.provider.clone(),
                id: registration.id.clone(),
                physical_provider: registration.physical.provider.clone(),
                physical_id: registration.physical.id.clone(),
                name: registration.name.clone(),
                reasoning: registration.reasoning,
                context_window: registration
                    .model_override
                    .and_then(|overrides| overrides.context_window),
                max_tokens: registration
                    .model_override
                    .and_then(|overrides| overrides.max_tokens),
            })
            .collect();
        ModelCatalogFingerprint {
            providers,
            virtual_models,
            credentials: credential_environment_fingerprint(
                &self.agent_dir,
                &self.cwd,
                trusted_project,
            ),
        }
    }

    /// Serialize the live catalog and credential environment (the expensive
    /// half of the push). Returns whether the credential environment loaded:
    /// when it did not, the caller must NOT store the catalog fingerprint, so
    /// the next push retries instead of caching a permanent empty auth list
    /// (P3-新-3). A `models.json` that fails to parse counts as "did not
    /// load" too: PIR-BIN-098 degrades it to the built-in layer with a
    /// warning instead of an error, and a degraded layer must be retried the
    /// same way (the file can be fixed while the run continues).
    fn build_model_catalog(&self, stats: &ModelCatalogPushStats) -> (ModelCatalog, bool) {
        let (authenticated, credentials_ok) = self.authenticated_providers(stats);
        let catalog =
            ModelCatalog::from_registry(&self.registry).with_authenticated_providers(authenticated);
        (catalog, credentials_ok)
    }

    /// Cheap identity described on [`ToolSurfaceCacheKey`].
    fn tool_surface_cache_key(&self) -> ToolSurfaceCacheKey {
        ToolSurfaceCacheKey {
            plugin_registry_generation: self
                .plugins
                .as_ref()
                .map(|plugins| plugins.registry_generation()),
            tools_identity: Arc::as_ptr(&self.tools) as usize,
        }
    }

    /// Push the core tool definitions and the builtin (Rust plugin) commands
    /// into the runtime (cache-miss half of [`Self::tool_surface_cache_key`]).
    fn push_tool_surface(&self, runtime: &ExtensionHandle) {
        let mut defs: Vec<crate::extensions::ToolDef> =
            crate::coding_agent::tools::tool_definitions(&self.tools)
                .into_iter()
                .map(|tool| {
                    crate::extensions::ToolDef::core(tool.name, tool.description, tool.parameters)
                })
                .collect();
        if let Some(plugins) = &self.plugins {
            let mut seen: std::collections::BTreeSet<String> =
                defs.iter().map(|def| def.name.clone()).collect();
            for (def, backend) in plugins.registry().resolved_tools() {
                if matches!(backend, crate::plugins::ToolBackend::Rust(_))
                    && seen.insert(def.name.clone())
                {
                    defs.push(def.clone());
                }
            }
        }
        runtime.update_core_tools(defs);
        // Builtin (Rust plugin) commands join `getCommands()` alongside the
        // extension-registered ones (all entries carry the upstream `source`
        // tag).
        if let Some(plugins) = &self.plugins {
            let builtin_commands: Vec<crate::extensions::CommandDef> = plugins
                .registry()
                .resolved_commands()
                .into_iter()
                .filter(|command| {
                    matches!(
                        command.backend,
                        Some(crate::plugins::CommandBackend::Rust(_))
                    )
                })
                .map(|command| command.def)
                .collect();
            runtime.update_builtin_commands(builtin_commands);
        }
    }

    /// Provider ids with a usable credential (models.json key, provider
    /// environment variable, or stored `auth.json` credential), plus whether
    /// the credential environment really loaded. `false` means the caller
    /// must NOT cache the result: either the environment could not be loaded
    /// at all, or a `models.json` inside it degraded (PIR-BIN-098) — the
    /// catalog is still pushed in both cases, the next push just retries
    /// (P3-新-3). The counter lives here so any catalog path that resolves
    /// credentials is counted, not just [`Self::build_model_catalog`]
    /// (P2-新-2).
    fn authenticated_providers(&self, stats: &ModelCatalogPushStats) -> (Vec<String>, bool) {
        stats
            .credential_environment_loads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let failures_before = crate::ai::providers::models_json_load_failures();
        match crate::ai::providers::load_pi_environment_in(&self.agent_dir, Some(&self.cwd)) {
            Ok(environment) => {
                // Providers can come from THREE places: the session registry
                // (plugin-registered), the models.json-composed environment
                // registry (providers defined only in `models.json` never
                // appear in the session registry), and resolved models.json
                // API keys. Enumerating only the session registry made a
                // models.json-only credential invisible to
                // `hasConfiguredAuth`, so the JS answer depended on the
                // permissive-empty fallback.
                let mut authenticated: Vec<String> = Vec::new();
                for provider in environment
                    .registry
                    .providers()
                    .iter()
                    .chain(self.registry.providers().iter())
                {
                    let id = provider.id();
                    if !authenticated.iter().any(|known| known == id)
                        && (crate::ai::providers::has_configured_auth_in(
                            &self.agent_dir,
                            id,
                            &environment.api_keys,
                        ) || provider_declares_a_live_credential(provider.as_ref()))
                    {
                        authenticated.push(id.to_owned());
                    }
                }
                // A degraded `models.json` (PIR-BIN-098) still yields this
                // environment, but it must not be cached: the next push has to
                // re-read the file so a fix is picked up without a restart.
                let degraded = crate::ai::providers::models_json_load_failures() != failures_before;
                (authenticated, !degraded)
            }
            Err(_) => (Vec::new(), false),
        }
    }

    /// Take the previous `resources_discover` contribution (leaving the cell
    /// empty) so the caller can retract and/or re-merge it.
    fn take_extension_resource_contribution(&self) -> ExtensionResourceContribution {
        std::mem::take(
            &mut *self
                .extension_resource_contribution
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Retract the previous contribution when a refresh contributes NOTHING
    /// (no handler, a failed dispatch, or an empty path set): the resources it
    /// added stop expanding, exactly like a reload that removed them upstream.
    /// A session that never received a contribution is untouched (no prompt
    /// rebuild).
    fn retract_previous_extension_resources(
        &self,
        report: &mut crate::extensions::resources::ExtensionResourceReload,
    ) {
        let previous = self.take_extension_resource_contribution();
        if previous.is_empty() {
            return;
        }
        let mut skills = self
            .skills
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut templates = self
            .prompt_templates
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        previous.retract(&mut skills, &mut templates);
        for (name, _) in &previous.skills {
            report
                .diagnostics
                .push(format!("skill \"{name}\" retracted by resources_discover"));
        }
        for (name, _) in &previous.prompt_templates {
            report
                .diagnostics
                .push(format!("prompt \"{name}\" retracted by resources_discover"));
        }
        self.set_prompt_resources_shared(skills, templates);
    }

    /// `resources_discover` (startup/reload): load the returned
    /// `skillPaths` / `promptPaths` / `themePaths` into the session's resource
    /// set (upstream `extendResources`, resource-loader.ts:493-528).
    ///
    /// Skills and prompt templates merge FIRST-WINS into the installed sets
    /// (a name the host already holds is kept; the contribution is reported
    /// as a collision), then
    /// [`AgentSession::set_prompt_resources_shared`] refreshes `/skill:`
    /// expansion and the derived prompt's skills section. The previous
    /// dispatch's own contribution is retracted first, so a repeated dispatch
    /// (a reload) is authoritative for the resources it contributed: a
    /// changed skill file, a rename, or a removed path takes effect. Theme
    /// files register in the process theme registry (the `tui` feature's
    /// registry; a non-TUI build reports that no consumer exists). Every
    /// load/collision warning goes to the diagnostic log and the returned
    /// report.
    pub(in crate::agent_session) async fn emit_resources_discover(
        &self,
        plugins: &PluginHost,
        reason: &str,
    ) -> crate::extensions::resources::ExtensionResourceReload {
        use crate::extensions::resources::{
            load_extension_resources, merge_prompt_templates, merge_skills, register_theme_files,
            ExtensionResourceReload,
        };

        let mut report = ExtensionResourceReload::default();
        // Upstream `ResourcesDiscoverEvent` carries the session cwd
        // (extensions/types.ts:724-729) so handlers resolve relative skill /
        // prompt / theme paths against the same directory the host loads from.
        let Some(paths) = dispatch_resources_discover_event(plugins, &self.cwd, reason).await
        else {
            self.retract_previous_extension_resources(&mut report);
            return report;
        };
        let loaded = load_extension_resources(&self.cwd, &paths);
        report.diagnostics.extend(loaded.diagnostics);
        report.theme_files = loaded.theme_files.len();

        let mut skills = self
            .skills
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut templates = self
            .prompt_templates
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // Retract the PREVIOUS contribution first: this dispatch is
        // authoritative for the resources it contributes, so a reload whose
        // skill/template changed on disk (same name, same path) or disappeared
        // takes effect instead of being shadowed by the first-wins merge
        // (upstream `resourceLoader.reload()` rebuilds the resource set).
        let had_previous_contribution = {
            let contribution = self
                .extension_resource_contribution
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let had_previous = !contribution.is_empty();
            contribution.retract(&mut skills, &mut templates);
            had_previous
        };
        let skills_added_at = skills.len();
        merge_skills(&mut skills, loaded.skills, &mut report.diagnostics);
        report.skills = skills.len().saturating_sub(skills_added_at);

        let templates_added_at = templates.len();
        merge_prompt_templates(
            &mut templates,
            loaded.prompt_templates,
            &mut report.diagnostics,
        );
        report.prompt_templates = templates.len().saturating_sub(templates_added_at);
        // Record exactly the entries this dispatch added (a collision with a
        // base resource is NOT ours, so it is never retracted by a later
        // reload). `merge_*` only appends, so the tail is the added set.
        let contributed = ExtensionResourceContribution {
            skills: skills[skills_added_at..]
                .iter()
                .map(|skill| (skill.name.clone(), skill.path.clone()))
                .collect(),
            prompt_templates: templates[templates_added_at..]
                .iter()
                .map(|template| (template.name.clone(), template.file_path.clone()))
                .collect(),
        };
        *self
            .extension_resource_contribution
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = contributed;

        if !loaded.theme_files.is_empty() {
            report
                .diagnostics
                .extend(register_theme_files(&loaded.theme_files));
        }
        for diagnostic in &report.diagnostics {
            crate::ext_diag!("[ext] resources_discover: {diagnostic}");
        }
        // Reinstall when anything moved: an added resource, or a retraction
        // alone (a contributed resource removed by a reload) — both must reach
        // `/skill:` expansion and the prompt's skills section. A dispatch that
        // changed nothing keeps the current install (no prompt rebuild).
        if had_previous_contribution || report.skills > 0 || report.prompt_templates > 0 {
            self.set_prompt_resources_shared(skills, templates);
        }
        report
    }

    /// Re-run `resources_discover` against the live plugin host and install
    /// the contributed resources (the session half of `/reload`).
    ///
    /// Unlike the startup dispatch this is callable at any time; it is
    /// idempotent (first-wins merges) and never fails — dispatch/load warnings
    /// ride the returned report and the diagnostic log. The extension runtime
    /// itself is NOT reloaded here: call
    /// [`crate::extensions::ExtensionHandle::reload`] first when factories
    /// must re-run, then this.
    pub async fn reload_extension_resources(
        &self,
    ) -> crate::extensions::resources::ExtensionResourceReload {
        match &self.plugins {
            Some(plugins) => self.emit_resources_discover(plugins, "reload").await,
            None => crate::extensions::resources::ExtensionResourceReload::default(),
        }
    }
}
