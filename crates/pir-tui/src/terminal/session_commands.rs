use super::*;

/// Handle one non-prompt worker command (the session-control surface).
pub(crate) async fn handle_session_command(
    command: WorkerCommand,
    session: &std::sync::Arc<pir_core::agent_session::AgentSession>,
    events: &WorkerEventSender,
    session_dir: &SessionDirSource,
    debug_mode: &DebugMode,
) {
    match command {
        // Prompts are handled by `run_prompt`; this arm only satisfies
        // exhaustiveness for commands that race a run in flight.
        WorkerCommand::Prompt(_) => {}
        WorkerCommand::Abort => session.abort(),
        WorkerCommand::AbortRetry => session.abort_retry(),
        WorkerCommand::AbortBash => session.abort_bash(),
        WorkerCommand::Steer(text) => {
            let _ = session.steer(&text);
        }
        WorkerCommand::FollowUp(text) => {
            let _ = session.follow_up(&text);
        }
        // Native plugin slash command (`/phone-start 8799`, `/todos`, ...):
        // run the registered handler through the session's PluginHost
        // (`CommandBackend::Rust` natively, JS commands via the runtime
        // fallback). The text mapping mirrors print mode's
        // `try_extension_command`: native commands return their display text
        // through `outcome.error` even on success (the `/todos` list,
        // `/phone-start`'s URL), so that text is shown either way — a Status
        // line when the handler reported success, an Error notice otherwise.
        WorkerCommand::DispatchPluginCommand { name, args } => {
            match session.dispatch_plugin_command(&name, &args).await {
                Ok(outcome) => {
                    if let Some(text) = outcome.error {
                        let _ = events.send(if outcome.ok {
                            WorkerEvent::Status(text)
                        } else {
                            WorkerEvent::Error(text)
                        });
                    } else if !outcome.ok {
                        let _ = events.send(WorkerEvent::Error(format!("command /{name} failed")));
                    }
                }
                Err(error) => {
                    let _ = events.send(WorkerEvent::Error(format!("/{name}: {error}")));
                }
            }
        }
        // Rust-backed plugin shortcut (`ctrl+shift+a`, `ctrl+shift+t`, ...):
        // same handler contract and error surface as a native slash command,
        // but dispatched by key. The handler itself may await a modal overlay;
        // it runs on the worker, never the UI thread.
        WorkerCommand::InvokePluginShortcut { key } => {
            match session.invoke_plugin_shortcut(&key).await {
                Ok(outcome) => {
                    if let Some(text) = outcome.error {
                        let _ = events.send(if outcome.ok {
                            WorkerEvent::Status(text)
                        } else {
                            WorkerEvent::Error(text)
                        });
                    } else if !outcome.ok {
                        let _ = events.send(WorkerEvent::Error(format!("shortcut {key} failed")));
                    }
                }
                Err(error) => {
                    let _ = events.send(WorkerEvent::Error(format!("shortcut {key}: {error}")));
                }
            }
        }
        WorkerCommand::Compact(instructions) => {
            // A paged session holds only a tail window: a manual compaction
            // must summarize the WHOLE transcript, so widen first (a no-op for
            // every session that fits the page caps). The command aborts — with
            // the error already reported — when the full transcript cannot be
            // read, instead of compacting a silently truncated view.
            if !widen_for_whole_history(session, events).await {
                return;
            }
            // The compaction start/end pair itself comes from the session's
            // own `compaction_start`/`compaction_end` events
            // (`session_event_bridge`), so this command must not send a
            // duplicate. The working indicator carries the upstream
            // compaction status text (status-indicator.ts:85-99) with its
            // live spinner; the later session start event keeps it set.
            let _ = events.send(WorkerEvent::Working(Some(
                "Compacting context... (working)".to_string(),
            )));
            match session.compact(instructions.as_deref()).await {
                Ok(result) => {
                    // Compaction replaced the transcript: refresh the context
                    // percentage immediately instead of waiting for the next
                    // run's settle seam.
                    if let Some(usage) = session.context_usage().await {
                        let _ = events.send(WorkerEvent::Usage {
                            context_percent: usage.percent,
                            context_window: usage.context_window,
                        });
                    }
                    let _ = events.send(WorkerEvent::Status(format!(
                        "Compacted: {} tokens before; summary + {} recent messages kept",
                        result.tokens_before,
                        result.retained_tail.len()
                    )));
                    // `notices.compactionCosts` (v1.6.1; the legacy
                    // `showCacheMissNotices` migrates into it): the compaction
                    // billed notice (upstream `addCompactionCostNotice`,
                    // interactive-mode.ts:4425-4437) reads the persisted
                    // summary usage.
                    let show_notices = {
                        let cwd_text = super::current_cwd_text();
                        let cwd = std::path::Path::new(&cwd_text);
                        let agent_dir = super::global_agent_dir();
                        pir_core::config::settings::SettingsManager::load(
                            &agent_dir,
                            &cwd.join(".pi"),
                            cwd,
                            pir_core::config::trust::resolve_cwd_trust(cwd, &agent_dir),
                        )
                        .settings
                        .notices
                        .unwrap_or_default()
                        .compaction_costs
                        .unwrap_or(false)
                    };
                    if show_notices {
                        let billed = session
                            .with_session_manager(|sm| {
                                sm.entries()
                                    .into_iter()
                                    .rev()
                                    .find_map(|entry| match entry {
                                        pir_core::session_manager::types::FileEntry::Compaction(
                                            compaction,
                                        ) => compaction.usage,
                                        _ => None,
                                    })
                            })
                            .await
                            .flatten();
                        if let Some(usage) = billed {
                            let _ = events.send(WorkerEvent::Status(
                                crate::slash::billed_usage_notice("Compaction", &usage),
                            ));
                        }
                    }
                }
                Err(error) => {
                    // The session's failed `compaction_end` already reached the
                    // UI through the bridge; report the command-level failure
                    // as the transcript notice only.
                    let _ = events.send(WorkerEvent::Error(format!("compact failed: {error}")));
                }
            }
            // Reset the working indicator (compaction is not a run; nothing
            // else clears the label on this path).
            let _ = events.send(WorkerEvent::Working(None));
        }
        WorkerCommand::Export(output) => {
            // Upstream `handleExportCommand` (interactive-mode.ts:6520-6536):
            // a path ending in `.jsonl` exports the session branch as JSONL
            // (`exportToJsonl` → `serializeSessionBranch`); anything else
            // renders the self-contained HTML page (`exportSessionToHtml` —
            // an in-memory session cannot be exported). The worker reports
            // the outcome as a Status/Error line so the UI thread stays
            // synchronous.
            if crate::slash::export_format(output.as_deref()) == crate::slash::ExportFormat::Jsonl {
                let outcome = session
                    .with_session_manager(|sm| {
                        // P0.3 whole-history read: a PAGED session holds only
                        // the newest window in memory (`open_paged`), so
                        // serializing it directly would export a truncated
                        // branch. `/export` is an explicit user command and
                        // must export everything: widen to the full resident
                        // view first (the documented `widen_to_full` escape
                        // hatch; the HTML export reads the file directly and
                        // needs no widening).
                        if sm.is_paged() {
                            if let Err(error) = sm.widen_to_full() {
                                return Err(std::io::Error::other(format!(
                                    "cannot read the full session for export: {error}"
                                )));
                            }
                        }
                        let content = crate::slash::serialize_session_branch(sm);
                        let now_iso = pir_core::session_manager::types::iso_from_ms(
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|duration| duration.as_millis() as u64)
                                .unwrap_or(0),
                        );
                        let path = match output.as_deref() {
                            Some(path) => std::path::PathBuf::from(path),
                            None => std::path::PathBuf::from(
                                crate::slash::default_jsonl_export_name(&now_iso),
                            ),
                        };
                        if let Some(parent) = path.parent() {
                            if !parent.as_os_str().is_empty() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                        }
                        std::fs::write(&path, content).map(|_| path)
                    })
                    .await;
                match outcome {
                    Some(Ok(written)) => {
                        let _ = events.send(WorkerEvent::Status(format!(
                            "Session exported to: {}",
                            written.display()
                        )));
                    }
                    Some(Err(error)) => {
                        let _ = events.send(WorkerEvent::Error(format!(
                            "Failed to export session: {error}"
                        )));
                    }
                    None => {
                        let _ = events.send(WorkerEvent::Error(
                                "Failed to export session: cannot export an in-memory session (--no-session)"
                                    .to_string(),
                            ));
                    }
                }
                return;
            }
            match session.state().session_path {
                Some(path) => {
                    let session_path = std::path::PathBuf::from(&path);
                    let output_path = output.as_deref().map(std::path::Path::new);
                    // Upstream passes the theme it renders with
                    // (`themeName: theme.name`); the export resolves that
                    // theme's `export` colors and foreground tokens, so a
                    // light theme keeps readable text.
                    let theme_name = current_theme_name();
                    match pir_core::coding_agent::export_html::export_session_to_html_with_theme(
                        &session_path,
                        output_path,
                        Some(&theme_name),
                    ) {
                        Ok(written) => {
                            let _ = events.send(WorkerEvent::Status(format!(
                                "Session exported to: {}",
                                written.display()
                            )));
                        }
                        Err(error) => {
                            let _ = events.send(WorkerEvent::Error(format!(
                                "Failed to export session: {error}"
                            )));
                        }
                    }
                }
                None => {
                    let _ = events.send(WorkerEvent::Error(
                            "Failed to export session: cannot export an in-memory session (--no-session)"
                                .to_string(),
                        ));
                }
            }
        }
        WorkerCommand::NewSession { switch_epoch } => {
            // `/new`: fresh session storage (upstream newSession). The root is
            // re-resolved HERE (D8), not carried from startup: the default
            // layout embeds the agent dir, so a runtime agent-dir change moves
            // new files with it; an explicit startup choice stays pinned.
            let cwd_text = super::current_cwd_text();
            let outcome = match pir_core::session_manager::SessionManager::create(
                &cwd_text,
                std::path::Path::new(&session_dir.resolve(&cwd_text)),
            ) {
                Ok(new_session) => {
                    let path = new_session.path().to_string_lossy().into_owned();
                    // §2.5: a background call of the OLD session must never
                    // write into the new transcript.
                    session.abort_all_background();
                    match session.replace_session_storage(new_session).await {
                        true => {
                            // Swapped: the new transcript owns the channel
                            // from here on (replay follows), so settle the
                            // UI's switch gate first.
                            let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                            // Drop the OUTGOING session's load-more state: a
                            // stale cursor must never read the new file.
                            announce_paged_session(session, events).await;
                            // A fresh session has no messages yet: the title
                            // falls back to the session name / file stem.
                            announce_session_attached(
                                session,
                                events,
                                session.state().session_path.clone(),
                                None,
                            )
                            .await;
                            Ok(format!("New session started: {path}"))
                        }
                        false => {
                            // A cancelled/failed swap still settles the epoch:
                            // the outgoing transcript stays on screen.
                            let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                            Err(NO_SESSION_STORAGE.to_string())
                        }
                    }
                }
                Err(error) => {
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    Err(format!("new session failed: {error}"))
                }
            };
            report_session_outcome(events, outcome);
        }
        WorkerCommand::ForkSession {
            label,
            switch_epoch,
        } => {
            // `/fork` / `/clone`: duplicate the session file into a new
            // session (new id, `parentSession` link). Upstream /fork
            // forks from a selected previous user message; pir lacks the
            // transcript selector, so both fork at the current position.
            let cwd_text = super::current_cwd_text();
            let outcome = match session.state().session_path {
                Some(path) => {
                    match pir_core::session_manager::SessionManager::fork_from_source(
                        std::path::Path::new(&path),
                        &cwd_text,
                        // Re-resolved per command, like `/new` (D8).
                        std::path::Path::new(&session_dir.resolve(&cwd_text)),
                        None,
                    ) {
                        Ok(forked) => {
                            let forked_path = forked.path().to_string_lossy().into_owned();
                            // §2.5: never carry a background call across a fork.
                            session.abort_all_background();
                            // The fork flavor is this caller's intent, never a
                            // file-shape inference (PIR-BIN-110): the forked
                            // seam reports `fork` and keeps the historical
                            // switch-shaped pre-swap inventory.
                            match session.replace_session_storage_forked(forked).await {
                                true => {
                                    let _ = events
                                        .send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                                    // The clone carries the same transcript:
                                    // rebind replay (upstream
                                    // `chatContainer.clear()` +
                                    // `renderInitialMessages` at the switch).
                                    let first_user =
                                        replay_transcript_entries(session, events).await;
                                    announce_paged_session(session, events).await;
                                    announce_session_attached(
                                        session,
                                        events,
                                        Some(forked_path.clone()),
                                        first_user.as_deref(),
                                    )
                                    .await;
                                    // Status text = upstream verbatim
                                    // (`interactive-mode.ts:1996/:5519` fork,
                                    // `:5549` clone): no path suffix — the
                                    // attached-session face (tab title,
                                    // footer, terminal title) already carries
                                    // the path. `{label}` stays the command
                                    // identity ("Forked"/"Cloned").
                                    Ok(fork_status_text(label))
                                }
                                false => {
                                    let _ = events
                                        .send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                                    Err(NO_SESSION_STORAGE.to_string())
                                }
                            }
                        }
                        Err(error) => {
                            let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                            Err(format!("{label} failed: {error}"))
                        }
                    }
                }
                None => {
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    Err(NO_SESSION_STORAGE.to_string())
                }
            };
            report_session_outcome(events, outcome);
        }
        WorkerCommand::PrefetchOlder { cursor } => {
            // Optimistic half of the paged load-more: parse the next older
            // page and put it in the manager's bounded page cache. No reply is
            // sent (the page is invisible to the transcript until `LoadOlder`
            // actually consumes it), and the manager dedupes repeated calls.
            // The parse runs on a helper thread; this arm only hands off.
            const LOAD_OLDER_MAX_BYTES: usize = TRANSCRIPT_TAIL_BYTES;
            const LOAD_OLDER_MAX_ENTRIES: usize = TRANSCRIPT_WINDOW_MAX_ENTRIES;
            let _ = session
                .prefetch_older_transcript(cursor, LOAD_OLDER_MAX_BYTES, LOAD_OLDER_MAX_ENTRIES)
                .await;
        }
        WorkerCommand::LoadOlder { cursor } => {
            // Paged load-more (scroll-up streaming of the on-disk prefix):
            // ONE byte/entry-capped page back from `cursor`
            // (`AgentSession::older_transcript_messages` → the paged reader's
            // `read_older_page`), converted to transcript entries by the SAME
            // rules the attach replay uses. `None` (no page) is the file-start
            // terminal state; a read error is reported AND flagged so the UI
            // keeps the cursor and lets the user retry instead of pretending
            // the session started here.
            const LOAD_OLDER_MAX_BYTES: usize = TRANSCRIPT_TAIL_BYTES;
            const LOAD_OLDER_MAX_ENTRIES: usize = TRANSCRIPT_WINDOW_MAX_ENTRIES;
            match session
                .older_transcript_messages(cursor, LOAD_OLDER_MAX_BYTES, LOAD_OLDER_MAX_ENTRIES)
                .await
            {
                Ok(Some((messages, next_cursor))) => {
                    let _ = events.send(WorkerEvent::OlderTranscript {
                        entries: transcript_entries_from_messages(messages),
                        cursor: Some(next_cursor),
                        failed: false,
                    });
                }
                Ok(None) => {
                    // The manager no longer serves the prefix with its own
                    // paged cursor when a run (or a whole-session command)
                    // WIDENED it mid-session. The file is append-only, so the
                    // cursor recorded at attach is still a valid byte offset:
                    // read the same page straight from disk instead of telling
                    // the user the session started where the widened window
                    // does. `None` here is the file-start terminal state.
                    let disk_read = session
                        .state()
                        .session_path
                        .as_deref()
                        .map(std::path::Path::new)
                        .map(|path| {
                            read_older_page_from_disk(
                                path,
                                cursor,
                                LOAD_OLDER_MAX_BYTES,
                                LOAD_OLDER_MAX_ENTRIES,
                            )
                        })
                        .unwrap_or(Ok(None));
                    match disk_read {
                        Ok(Some((messages, next_cursor))) => {
                            let _ = events.send(WorkerEvent::OlderTranscript {
                                entries: transcript_entries_from_messages(messages),
                                cursor: Some(next_cursor),
                                failed: false,
                            });
                        }
                        Ok(None) => {
                            let _ = events.send(WorkerEvent::OlderTranscript {
                                entries: Vec::new(),
                                cursor: None,
                                failed: false,
                            });
                        }
                        Err(error) => {
                            let _ = events.send(WorkerEvent::Error(format!(
                                "Failed to read older history: {error}"
                            )));
                            let _ = events.send(WorkerEvent::OlderTranscript {
                                entries: Vec::new(),
                                cursor: Some(cursor),
                                failed: true,
                            });
                        }
                    }
                }
                Err(error) => {
                    let _ = events.send(WorkerEvent::Error(format!(
                        "Failed to read older history: {error}"
                    )));
                    let _ = events.send(WorkerEvent::OlderTranscript {
                        entries: Vec::new(),
                        cursor: Some(cursor),
                        failed: true,
                    });
                }
            }
        }
        WorkerCommand::UserMessageList => {
            // `/fork` listing: the branch's user messages with their entry
            // ids (upstream `getUserMessagesForForking`). A paged session
            // STREAMS its skipped prefix here (`fork_user_messages_streamed`)
            // instead of widening: the listing must cover the whole branch,
            // but only the parent links and user texts are retained, so a
            // 100 MB session lists its fork points without the transcript
            // becoming resident. A failed prefix read is reported, never
            // silently listed as a shorter history.
            let listed = session
                .with_session_manager(|sm| fork_user_messages_streamed(sm))
                .await;
            match listed {
                Some(Ok((messages, _prefix_entries))) => {
                    let _ = events.send(WorkerEvent::UserMessages { messages });
                }
                Some(Err(error)) => {
                    let _ = events.send(WorkerEvent::Error(format!(
                        "Failed to list fork messages: {error}"
                    )));
                }
                None => {
                    let _ = events.send(WorkerEvent::Error(NO_SESSION_STORAGE.to_string()));
                }
            }
        }
        WorkerCommand::ForkFromEntry {
            entry_id,
            switch_epoch,
        } => {
            // `/fork` selection: branch at the picked entry (upstream
            // `runtimeHost.fork(entryId)` → `createBranchedSession`, with the
            // picker's default `before` position semantics) THROUGH the
            // AgentSession lifecycle seam, not a raw storage rewrite: the
            // `session_before_fork` dispatch (a cancel aborts), the
            // `session_shutdown {reason: "fork"}` teardown, and the
            // post-swap `session_start {reason: "fork"}` all fire here, and
            // the leaf/target semantics live in one place shared with RPC
            // and `ctx.fork` (PIR-TUI-021: the old direct
            // `create_branched_session` path skipped every lifecycle hook
            // and forked at the entry itself instead of its parent).
            let outcome = match session.fork_entry(&entry_id, ForkPosition::Before).await {
                Ok(ForkEntryOutcome::Branched { selected_text }) => {
                    // §2.5: never carry a background call across a branch.
                    session.abort_all_background();
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    // Upstream seeds the composer with the forked-away user
                    // text (interactive-mode.ts:5518) BEFORE the replay
                    // events so the branched transcript, the tab draft
                    // restore and this text land in the same order.
                    let _ = events.send(WorkerEvent::ForkSelectedText {
                        text: selected_text,
                    });
                    // Branched session: rebind replay of the branch history
                    // (upstream `renderInitialMessages` after the fork).
                    let first_user = replay_transcript_entries(session, events).await;
                    announce_paged_session(session, events).await;
                    let forked_path = session.state().session_path.clone().unwrap_or_default();
                    announce_session_attached(
                        session,
                        events,
                        (!forked_path.is_empty()).then_some(forked_path.clone()),
                        first_user.as_deref(),
                    )
                    .await;
                    // (path display: announce_session_attached already feeds
                    // it to the tab title / footer face, as upstream shows
                    // it nowhere on the status row).
                    Ok(fork_status_text("Forked"))
                }
                Ok(ForkEntryOutcome::Cancelled) => {
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    Err("Fork cancelled by a session_before_fork handler".to_string())
                }
                Err(error) => {
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    Err(format!("Fork failed: {error}"))
                }
            };
            report_session_outcome(events, outcome);
        }
        WorkerCommand::SetAutoCompact { enabled } => {
            // Settings menu live key (upstream `session.setAutoCompactionEnabled`).
            session.set_auto_compaction_enabled(enabled);
            let _ = events.send(WorkerEvent::Status(format!(
                "Auto-compact: {}",
                if enabled { "on" } else { "off" }
            )));
        }
        WorkerCommand::SetSteeringMode { all } => {
            // Settings menu live key (upstream `session.setSteeringMode`).
            session.set_steering_mode(if all {
                pir_core::config::settings::SteeringMode::All
            } else {
                pir_core::config::settings::SteeringMode::OneAtATime
            });
            let _ = events.send(WorkerEvent::Status(format!(
                "Steering mode: {}",
                if all { "all" } else { "one-at-a-time" }
            )));
        }
        WorkerCommand::SetFollowUpMode { all } => {
            // Settings menu live key (upstream `session.setFollowUpMode`).
            session.set_follow_up_mode(if all {
                pir_core::config::settings::FollowUpMode::All
            } else {
                pir_core::config::settings::FollowUpMode::OneAtATime
            });
            let _ = events.send(WorkerEvent::Status(format!(
                "Follow-up mode: {}",
                if all { "all" } else { "one-at-a-time" }
            )));
        }
        WorkerCommand::SetLabel { target_id, label } => {
            // `/tree` label save (upstream `sessionManager.appendLabelChange`).
            // `set_label` resolves the target through the resident `by_id`
            // index, so a label on a streamed prefix row widens HERE, on the
            // user's action.
            let resident = session
                .with_session_manager(|sm| sm.entry(&target_id).is_some())
                .await
                .unwrap_or(false);
            if !resident && !widen_for_whole_history(session, events).await {
                return;
            }
            let outcome = session
                .with_session_manager(|sm| sm.set_label(&target_id, label.as_deref()).map(|_| ()))
                .await;
            let outcome = match outcome {
                Some(result) => result
                    .map(|_| format!("Label saved for {target_id}"))
                    .map_err(|error| error.to_string()),
                None => Err(NO_SESSION_STORAGE.to_string()),
            };
            report_session_outcome(events, outcome);
        }
        WorkerCommand::SetSessionName(name) => {
            // `/name <name>` (upstream `sessionManager.appendSessionInfo`).
            let outcome = if name.trim().is_empty() {
                Err("Usage: /name <name>".to_string())
            } else {
                match session.set_session_name(&name).await {
                    Ok(Some(normalized)) => {
                        // The terminal title + footer follow the rename via
                        // the session's own `session_info_changed` event (the
                        // same path as extension/RPC renames); sending a
                        // local duplicate here would double-apply it.
                        Ok(format!("Session name: {normalized}"))
                    }
                    Ok(None) => Err(NO_SESSION_STORAGE.to_string()),
                    Err(error) => Err(format!("set session name failed: {error}")),
                }
            };
            report_session_outcome(events, outcome);
        }
        WorkerCommand::SessionInfo => {
            // `/session`: session info and stats (upstream
            // `handleSessionCommand`, interactive-mode.ts:6693-6772): the
            // upstream report totals messages/tokens, then adds the per-model
            // cost breakdown (`getUsageCostBreakdown`), the cache re-billing
            // scan (`computeCacheWaste`) and the Cache Warming section. All
            // three scans walk the whole session, so a paged session widens
            // first — the report must never total a silent tail window.
            if !widen_for_whole_history(session, events).await {
                return;
            }
            let stats = session.session_stats().await;
            let snapshot = session.state();
            let selected_model_key = format!("{}/{}", snapshot.provider, snapshot.model);
            let worker_settings = {
                let cwd_text = super::current_cwd_text();
                let cwd = std::path::Path::new(&cwd_text);
                let agent_dir = super::global_agent_dir();
                pir_core::config::settings::SettingsManager::load(
                    &agent_dir,
                    &cwd.join(".pi"),
                    cwd,
                    pir_core::config::trust::resolve_cwd_trust(cwd, &agent_dir),
                )
            };
            let warming_mode_label = match worker_settings.cache_warming_mode() {
                pir_core::config::settings::CacheWarmingMode::Off => "off",
                pir_core::config::settings::CacheWarmingMode::Streaming => "streaming",
                pir_core::config::settings::CacheWarmingMode::Idle => "idle",
            };
            // Cache-read $/MTok for the re-billing fallback rate (upstream's
            // `ModelPriceSource`); the command is rare, so a fresh models.json
            // read is fine.
            let cache_read_price = |provider: &str, model: &str| -> Option<f64> {
                pir_core::ai::providers::load_pi_config()
                    .ok()
                    .flatten()
                    .and_then(|configured| configured.registry.get_model(provider, model))
                    .map(|model| model.cost.rates.cache_read)
            };
            let info = session
                .with_session_manager(|sm| {
                    let entries = sm.entries();
                    let breakdown = pir_core::agent_session::usage_cost_breakdown(&entries);
                    let cache_waste =
                        pir_core::agent_session::compute_cache_waste(&entries, &cache_read_price);
                    let mut data = crate::slash::SessionInfoData {
                        session_name: sm.session_name(),
                        session_file: stats.session_file.clone(),
                        session_id: stats.session_id.clone(),
                        total_messages: stats.total_messages,
                        user_messages: stats.user_messages,
                        assistant_messages: stats.assistant_messages,
                        tool_calls: stats.tool_calls,
                        tool_results: stats.tool_results,
                        tokens_input: stats.tokens.input,
                        tokens_output: stats.tokens.output,
                        tokens_cache_read: stats.tokens.cache_read,
                        tokens_cache_write: stats.tokens.cache_write,
                        tokens_total: stats.tokens.total,
                        cost: stats.cost,
                        selected_model_key,
                        cache_warming_mode: warming_mode_label.to_owned(),
                        // pir's warmer carries no live status face yet
                        // (upstream `session.cacheWarmingStatus`).
                        cache_warming_status: None,
                        cache_missed_tokens: cache_waste.missed_tokens,
                        cache_missed_cost: cache_waste.missed_cost,
                        cache_miss_count: cache_waste.miss_count,
                        usage_breakdown: breakdown.into_iter().collect(),
                    };
                    data.session_id = if data.session_id.is_empty() {
                        snapshot.session_id.clone().unwrap_or_default()
                    } else {
                        data.session_id
                    };
                    crate::slash::session_info_text(&data)
                })
                .await;
            let _ = events.send(match info {
                Some(text) => WorkerEvent::Status(text),
                None => WorkerEvent::Error(NO_SESSION_STORAGE.to_string()),
            });
        }
        WorkerCommand::OpenSession {
            session: manager,
            switch_epoch,
        } => {
            // `/resume`: attach the picked session file. The picker already
            // opened it on the UI thread (it owns the alternate screen and is
            // synchronous by design); the shared attach path below does the
            // storage swap + replay.
            let path = manager.path().to_string_lossy().into_owned();
            attach_opened_session(session, events, *manager, path, switch_epoch).await;
        }
        WorkerCommand::OpenSessionPath {
            path,
            cwd_override,
            warn_abort,
            switch_epoch,
        } => {
            // `/sessions` tab switch: open/parse the session FILE HERE, off
            // the UI thread. A large session can take seconds to parse, and
            // doing it on the render thread froze input and repainting for
            // the whole parse.
            //
            // The success reply is sent BEFORE the storage swap and the
            // replay (FIFO on this channel): the UI resets the outgoing
            // transcript and shows the switch notices exactly where the old
            // synchronous flow did, while the outgoing session stays on
            // screen untouched when the open fails.
            let opened = pir_core::session_manager::SessionManager::open_with(
                std::path::Path::new(&path),
                None,
                cwd_override.as_deref(),
            );
            match opened {
                Ok(manager) => {
                    let _ = events.send(WorkerEvent::SessionOpened {
                        path: path.clone(),
                        warn_abort,
                    });
                    attach_opened_session(session, events, manager, path, switch_epoch).await;
                }
                Err(error) => {
                    let _ = events.send(WorkerEvent::SessionOpenFailed {
                        error: error.to_string(),
                    });
                    // No storage swap happened: settle the gate (the UI never
                    // reset its transcript, but it did arm at request time).
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                }
            }
        }
        WorkerCommand::SetModel {
            provider,
            model_id,
            persist,
        } => {
            // Model selector / `/model <term>`: find the model in the
            // registry and apply it (upstream `session.setModel`). This is the
            // arm that matters: the session applies the model to EVERY
            // subsequent request and resolves that provider's credential per
            // request, so a cross-provider switch sends the new provider's key
            // (the UI's `apply_local_model` copy is footer state only, and the
            // two cannot diverge into "new model on screen, old key on the
            // wire").
            let outcome = match session.find_model(&provider, &model_id) {
                Some(model) => match session.set_model(model.clone()).await {
                    Ok(()) => {
                        let persisted = if persist {
                            persist_default_model(session, &provider, &model_id)
                        } else {
                            Ok(())
                        };
                        match persisted {
                            Ok(()) => Ok(if persist {
                                format!("Default model: {provider}/{model_id}")
                            } else {
                                format!("Model: {}", model.id)
                            }),
                            Err(error) => Err(error),
                        }
                    }
                    Err(error) => Err(format!("set model failed: {error}")),
                },
                None => Err(format!("Unknown model: {provider}/{model_id}")),
            };
            report_session_outcome(events, outcome);
        }
        WorkerCommand::SetThinking { level, persist } => {
            // Thinking selector / `/thinking <level>`: apply the level
            // (upstream `session.setThinkingLevel`). An explicit pick also
            // persists the global default; Shift+Tab cycling does not.
            match crate::slash::thinking_level_argument(&level) {
                Ok(requested) => {
                    let applied = session.set_thinking_level(requested).await;
                    if persist {
                        match persist_default_thinking(applied.wire_key()) {
                            Ok(()) => {
                                let _ = events.send(WorkerEvent::Status(format!(
                                    "Default thinking level: {}",
                                    applied.wire_key()
                                )));
                            }
                            Err(message) => {
                                let _ = events.send(WorkerEvent::Error(message));
                            }
                        }
                    } else {
                        let _ = events.send(WorkerEvent::Status(format!(
                            "Thinking level: {}",
                            applied.wire_key()
                        )));
                    }
                }
                Err(message) => {
                    let _ = events.send(WorkerEvent::Error(message));
                }
            }
        }
        WorkerCommand::TreeList => {
            // `/tree`: flatten the session tree into display rows carrying
            // the entry kind each filter mode acts on, the raw label and its
            // timestamp (upstream `TreeSelectorComponent` input; usage
            // entries are dropped upstream in `applyFilter` and skipped
            // here). The listing STREAMS inside the session manager: the
            // shared flat scan `SessionManager::for_each_tree_row` walks a
            // paged session's skipped prefix as metadata (nothing becomes
            // resident), so the whole tree is listed without widening and the
            // session stays paged. Acting on a listed row (navigation, label
            // save) widens on demand when the row is not resident.
            let outcome = session
                .with_session_manager(|sm| tree_entries_streamed(sm))
                .await;
            let _ = events.send(match outcome {
                Some(Ok(tree)) => WorkerEvent::TreeEntries { entries: tree },
                Some(Err(error)) => {
                    WorkerEvent::Error(format!("Failed to build the session tree: {error}"))
                }
                None => WorkerEvent::Error(NO_SESSION_STORAGE.to_string()),
            });
        }
        WorkerCommand::NavigateTree {
            entry_id,
            switch_epoch,
        } => {
            // A streamed listing can pick a row the paged window does not hold
            // (a choice far up the tree): load the prefix HERE, on the user's
            // action — the listing itself never widens. A resident row keeps
            // the session paged.
            let resident = session
                .with_session_manager(|sm| sm.entry(&entry_id).is_some())
                .await
                .unwrap_or(false);
            if !resident && !widen_for_whole_history(session, events).await {
                // The navigation never started: settle the UI's gate.
                let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                return;
            }
            // `/tree` selection: navigate the session tree at the picked
            // entry. Upstream first shows a "Summarize branch?" prompt whose
            // default answer is "No summary" (interactive-mode.ts:5586-5604);
            // `settings.branchSummary.skipPrompt=true` skips the prompt and
            // likewise defaults to no summary. pir's /tree path has no prompt
            // component yet, so the upstream default answer is applied —
            // `summarize=false` (the previous hardcoded `true` summarized
            // unconditionally). `branchSummary.reserveTokens` feeds the
            // summarization budget from settings instead of the constant.
            let branch_summary = {
                let cwd_text = super::current_cwd_text();
                let cwd = std::path::Path::new(&cwd_text);
                let agent_dir = super::global_agent_dir();
                pir_core::config::settings::SettingsManager::load(
                    &agent_dir,
                    &cwd.join(".pi"),
                    cwd,
                    pir_core::config::trust::resolve_cwd_trust(cwd, &agent_dir),
                )
                .branch_summary_settings()
            };
            let summarize = false;
            let reserve_tokens = branch_summary.reserve_tokens.unwrap_or(
                pir_core::compaction::branch_summarization::DEFAULT_BRANCH_SUMMARY_RESERVE_TOKENS,
            );
            let outcome = match session
                .navigate_tree(&entry_id, summarize, None, false, reserve_tokens)
                .await
            {
                Some(Ok(navigation)) if navigation.cancelled => {
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    // A `session_before_tree` handler cancelled the
                    // navigation: no leaf move, nothing to replay.
                    Ok("Tree navigation cancelled by an extension".to_string())
                }
                Some(Ok(navigation)) => {
                    // The new position owns the transcript from here: settle
                    // the gate before the replay events.
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    // The leaf moved to the new branch: the TUI already
                    // cleared the outgoing transcript; replay the position's
                    // history (upstream `rebindCurrentSession` →
                    // `renderInitialMessages`) so the abandoned branch is not
                    // left on screen.
                    let _ = replay_transcript_entries(session, events).await;
                    // The switch also reset the UI's load-more state
                    // (`OlderPages::mark_session_reset`). A navigation that
                    // stayed inside the resident window leaves the session
                    // PAGED, so re-announce the paged window/cursor exactly
                    // like every other attach/replay; a widened navigation
                    // announces `None`, matching the now-full view. Without
                    // this the still-paged session lost its scroll-up
                    // load-more and its "opened paged" notice.
                    announce_paged_session(session, events).await;
                    Ok(match navigation.summary_entry_id {
                        Some(id) => {
                            format!("Navigated to selected point (branch summary {id})")
                        }
                        None => "Navigated to selected point".to_string(),
                    })
                }
                Some(Err(error)) => {
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    Err(error)
                }
                None => {
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    Err(NO_SESSION_STORAGE.to_string())
                }
            };
            report_session_outcome(events, outcome);
        }
        WorkerCommand::DebugInfo(request) => {
            // `/debug [enable|disable|last]` (v1). The mode is session-scoped
            // (see [`DebugMode`]): `enable` latches it so every completed run
            // appends its timing block from the settle seam in
            // [`run_prompt`], `disable` stops that, and both `Status` and
            // `Last` read back the state / the most recent run's summary
            // (`AgentSession::last_run_diagnostics()`).
            use crate::slash::DebugArgument;
            match request {
                DebugArgument::Enable => {
                    debug_mode.set(true);
                    let _ = events.send(WorkerEvent::Status(
                        "Debug mode on (session only): each completed run appends its timings — provider wait, stream, turn total, tool durations, tokens. Run /debug disable to stop.".to_owned(),
                    ));
                }
                DebugArgument::Disable => {
                    debug_mode.set(false);
                    let _ = events.send(WorkerEvent::Status(
                        "Debug mode off (session only): runs no longer append timing blocks."
                            .to_owned(),
                    ));
                }
                DebugArgument::Status | DebugArgument::Last => {
                    let mut lines: Vec<String> = Vec::new();
                    if request == DebugArgument::Status {
                        lines.push(debug_mode.status_line());
                    }
                    match session.last_run_diagnostics() {
                        Some(summary) => {
                            if request == DebugArgument::Status {
                                lines.push("Last run diagnostics:".to_owned());
                            }
                            lines.push(crate::slash::run_diagnostics_text(&summary));
                        }
                        None => lines.push(if request == DebugArgument::Status {
                            "Last run diagnostics: none yet (no run has finished in this session)."
                                .to_owned()
                        } else {
                            "No run diagnostics yet (no run has finished in this session)."
                                .to_owned()
                        }),
                    }
                    let _ = events.send(WorkerEvent::Status(lines.join("\n")));
                }
            }
        }
        WorkerCommand::Share => {
            // `/share`: upload the session branch to the destination the
            // `sessionShareDestination` setting selects (upstream
            // `shareSession`, session-share.ts:63-96): the Radius artifact
            // endpoint when Radius is authenticated (`auto`/`radius`),
            // otherwise a secret GitHub gist (`auto`), or a gist outright
            // (`gist`). `radius` never falls back to a gist — the upload
            // failure or the missing-credential error is reported as-is.
            // (The session's settings are read from disk like the other
            // session commands; the menu persists every change immediately.)
            let settings = {
                let cwd_text = super::current_cwd_text();
                let cwd = std::path::Path::new(&cwd_text);
                let agent_dir = super::global_agent_dir();
                pir_core::config::settings::SettingsManager::load(
                    &agent_dir,
                    &cwd.join(".pi"),
                    cwd,
                    pir_core::config::trust::resolve_cwd_trust(cwd, &agent_dir),
                )
            };
            let outcome = async {
                // Upstream exports the live branch to a temp JSONL first
                // (exportSessionForShare) with the `pi.share` trailing
                // metadata entry (system prompt + declared tools) appended;
                // pir serializes the same branch + trailing entry in memory.
                // The export precedes the destination decision, so an export
                // failure reads the same for every destination.
                let (system_prompt, tools) = session.share_metadata();
                let trailing = [crate::slash::share_trailing_entry(
                    system_prompt.as_deref(),
                    &tools,
                )];
                let jsonl = session
                    .with_session_manager(|sm| -> pir_core::Result<String> {
                        // P0.3 whole-history read (see the /export site): the
                        // share artifact must carry the whole branch, so a
                        // paged session widens first.
                        if sm.is_paged() {
                            sm.widen_to_full()?;
                        }
                        Ok(crate::slash::serialize_session_branch_with_trailing(
                            sm, &trailing,
                        ))
                    })
                    .await
                    .transpose()
                    .map_err(|error| format!("Failed to export session: {error}"))?
                    .ok_or_else(|| NO_SESSION_STORAGE.to_owned())?;

                // Upstream reads the destination after the export and only
                // touches Radius auth when the destination is not `gist`.
                let destination = settings.session_share_destination();
                let radius_token = match destination {
                    pir_core::config::settings::SessionShareDestination::Gist => None,
                    _ => radius_share_token(Some(session.as_ref())).await,
                };
                match crate::slash::share_route(destination, radius_token.is_some()) {
                    crate::slash::ShareRoute::RadiusUnconfigured => {
                        Err(crate::slash::RADIUS_AUTH_MISSING.to_owned())
                    }
                    crate::slash::ShareRoute::Radius => {
                        let request = crate::slash::radius_artifact_request(
                            &jsonl,
                            radius_token.as_deref().unwrap_or_default(),
                            &pir_core::ai::auth::oauth::radius::radius_gateway_url(),
                        );
                        share_via_radius(&request)
                            .await
                            .map(|artifact_url| format!("Share URL: {artifact_url}"))
                    }
                    crate::slash::ShareRoute::Gist => {
                        // The gist token comes from GH_TOKEN/GITHUB_TOKEN
                        // (what `gh` itself authenticates from); without one
                        // the command errors before any request.
                        let Some(token) =
                            crate::slash::gist_token_from(|name| std::env::var(name).ok())
                        else {
                            return Err(format!(
                                "Failed to create gist: {}",
                                crate::slash::GIST_TOKEN_MISSING
                            ));
                        };
                        let request = crate::slash::gist_request(&jsonl, "pir session", &token);
                        share_via_gist(&request)
                            .await
                            .map(|(viewer_url, gist_url)| {
                                format!("Share URL: {viewer_url}\nGist: {gist_url}")
                            })
                    }
                }
            }
            .await;
            match outcome {
                Ok(text) => {
                    let _ = events.send(WorkerEvent::Status(text));
                }
                Err(error) => {
                    let _ = events.send(WorkerEvent::Error(error));
                }
            }
        }
        WorkerCommand::Import { path, switch_epoch } => {
            // `/import <path.jsonl>`: open the file as session storage and
            // attach it (upstream `importFromJsonl`; the TUI already
            // confirmed the replace before dispatching).
            // Full open, deliberately (see the /resume picker note): the swap
            // emits `session_tree` to extensions, and a paged manager would
            // hand them a tail-window tree.
            let import_path = std::path::Path::new(&path);
            if !import_path.is_file() {
                // `SessionManager::open` on a missing path creates a fresh
                // session, which made `/import typo.jsonl` look successful and
                // silently drop the outgoing context (A29-F01). Validate the
                // source before touching the live session.
                let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                return report_session_outcome(
                    events,
                    Err(format!(
                        "Failed to import session: file not found or not a file: {path}"
                    )),
                );
            }
            let outcome = match pir_core::session_manager::SessionManager::open(
                std::path::Path::new(&path),
            ) {
                Ok(mut manager) => {
                    if let Err(error) = manager.ensure_exclusive_writer() {
                        let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                        return report_session_outcome(
                            events,
                            Err(format!("Failed to import session: {error}")),
                        );
                    }
                    let opened = manager.path().to_string_lossy().into_owned();
                    // §2.5: never carry a background call across an import.
                    session.abort_all_background();
                    match session.replace_session_storage(manager).await {
                        true => {
                            let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                            // Replay the imported transcript before the
                            // status line (same attach flow as /resume).
                            let first_user = replay_transcript_entries(session, events).await;
                            announce_paged_session(session, events).await;
                            announce_session_attached(
                                session,
                                events,
                                Some(opened.clone()),
                                first_user.as_deref(),
                            )
                            .await;
                            Ok(format!("Session imported from: {path} (now: {opened})"))
                        }
                        false => {
                            let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                            Err(NO_SESSION_STORAGE.to_string())
                        }
                    }
                }
                Err(error) => {
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    Err(format!("Failed to import session: {error}"))
                }
            };
            report_session_outcome(events, outcome);
        }
        WorkerCommand::SetScopedModels { refs } => {
            // `/scoped-models`: apply the session-only enabled-model set
            // (upstream `updateSessionModels`: resolve the enabled refs
            // against the available models; empty/All-enabled → clear the
            // scope so cycling spans every model again).
            let scoped = refs
                .iter()
                .filter_map(|reference| {
                    let (provider, model_id) = reference.split_once('/')?;
                    session.find_model(provider, model_id)
                })
                .map(|model| pir_core::ai::providers::ScopedModel {
                    model,
                    thinking_level: None,
                })
                .collect::<Vec<_>>();
            session.set_scoped_models(scoped);
            let message = if refs.is_empty() {
                "Model scope cleared (cycling all available models)".to_string()
            } else {
                format!("Model scope set ({} models)", refs.len())
            };
            let _ = events.send(WorkerEvent::Status(message));
        }
        WorkerCommand::Dequeue => {
            // `app.message.dequeue`: drain the queued steering/follow-up
            // texts back to the editor (upstream `clearAllQueues` inside
            // `restoreQueuedMessagesToEditor`).
            let cleared = session.clear_queue().await;
            let _ = events.send(WorkerEvent::Dequeued {
                steering: cleared.steering,
                follow_up: cleared.follow_up,
            });
        }
        WorkerCommand::CycleModel { forward } => {
            // Upstream `session.cycleModel(direction)` (ctrl+p / alt+p): the
            // session's own `cycle_model` walks the scoped list or the whole
            // registry FORWARD; the backward step is the same walk in the
            // other direction, built from the session's public scope/model
            // accessors because `AgentSession` exposes only the forward
            // mutator.
            let cycle = if forward {
                session.cycle_model().await.ok().flatten()
            } else {
                cycle_model_backward(session).await
            };
            let _ = events.send(WorkerEvent::ModelCycled(cycle));
        }
        WorkerCommand::CycleThinking => {
            // Capability-aware shift+tab (upstream `cycleThinkingLevel`):
            // walks only the CURRENT model's supported levels; None when the
            // model does not reason.
            let level = session.cycle_thinking_level().await;
            let _ = events.send(WorkerEvent::ThinkingCycled(
                level.map(|level| level.wire_key().to_string()),
            ));
        }
        WorkerCommand::SetDefaultModel { provider, model_id } => {
            // `app.models.save` (upstream `selectModel(model, true)` →
            // `setModel(model, { persist: true })`): the save chord applies
            // the model to the live session AND persists it. Persisting alone
            // left the footer on the new model while every request still ran
            // the old one.
            let outcome = match session.find_model(&provider, &model_id) {
                Some(model) => match session.set_model(model).await {
                    Ok(()) => persist_default_model(session, &provider, &model_id)
                        .map(|()| format!("Default model: {provider}/{model_id}")),
                    Err(error) => Err(format!("set model failed: {error}")),
                },
                None => Err(format!("Unknown model: {provider}/{model_id}")),
            };
            report_session_outcome(events, outcome);
        }
        WorkerCommand::SetDefaultThinking { level } => {
            // `app.thinking.save` (upstream thinking-selector
            // `onSelectAsDefault`): the save chord applies the level to the
            // live session AND persists it. Persisting alone left the status
            // rows showing the picked level while requests kept the previous
            // one.
            match crate::slash::thinking_level_argument(&level) {
                Ok(requested) => {
                    let applied = session.set_thinking_level(requested).await;
                    let _ = events.send(match persist_default_thinking(applied.wire_key()) {
                        Ok(()) => WorkerEvent::Status(format!(
                            "Default thinking level: {}",
                            applied.wire_key()
                        )),
                        Err(message) => WorkerEvent::Error(message),
                    });
                }
                Err(message) => {
                    let _ = events.send(WorkerEvent::Error(message));
                }
            }
        }
        WorkerCommand::ReloadResources { resources } => {
            // `/reload` hot-refresh (upstream `session.reload` re-discovery):
            // the running session's skills + prompt templates swap in place,
            // so `/skill:`/`/template` expansion and the system prompt's
            // skills section update without a restart.
            session.set_prompt_resources_shared(
                resources.skills.clone(),
                resources.prompt_templates.clone(),
            );
            // ONE unified reload, in the required cross-face order: native
            // `session_shutdown {reason:"reload"}`, every `on_reload` hook,
            // the JS runtime reload (old JS shutdown -> factories re-run ->
            // new JS session_start), then native `session_start
            // {reason:"reload"}`. `AgentSession::reload` owns that sequence
            // through `PluginHost::reload`, so the dispatcher must NOT start
            // a second, racing JS reload. Plugin failures are logged by the
            // host and never abort this command; a reload refused because a
            // run still owns the session is reported as an error (the
            // resources half above already landed, and the next `/reload`
            // retries it).
            match session.reload().await {
                Ok(_) => {
                    // The native plugin command set can move with a reload
                    // (a plugin added/removed, a duplicate registration
                    // dropped). Re-send the menu snapshot instead of leaving
                    // the startup one stale.
                    let native_commands = session
                        .native_plugin_command_specs_full()
                        .into_iter()
                        .map(|spec| crate::autocomplete::SlashCommand {
                            name: spec.name,
                            description: spec.description,
                            argument_hint: spec.argument_hint,
                        })
                        .collect();
                    let _ = events.send(WorkerEvent::NativeCommands(native_commands));
                    let _ = events.send(WorkerEvent::Status(format!(
                        "Reloaded session resources: {} skills, {} prompt templates",
                        resources.skills.len(),
                        resources.prompt_templates.len()
                    )));
                }
                Err(error) => {
                    let _ = events.send(WorkerEvent::Error(format!("Reload failed: {error}")));
                }
            }
            // The registered-command snapshot may have moved (a partial JS
            // load still replaces the runtime state): re-query an open popup.
            let _ = events.send(WorkerEvent::ExtensionsReloaded);
        }
        WorkerCommand::NavigateTreeWithSummary {
            entry_id,
            summarize,
            custom_instructions,
            switch_epoch,
        } => {
            // Same action-time widen as `NavigateTree`: a streamed `/tree`
            // listing can pick a prefix row the paged window does not hold.
            let resident = session
                .with_session_manager(|sm| sm.entry(&entry_id).is_some())
                .await
                .unwrap_or(false);
            if !resident && !widen_for_whole_history(session, events).await {
                let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                return;
            }
            // `/tree` navigation with the summarize-branch choice (upstream
            // `navigateTree(entryId, { summarize, customInstructions })`).
            // The working indicator carries the upstream
            // BranchSummaryStatusIndicator message
            // (status-indicator.ts:102-112) with its live spinner; while the
            // summarization runs the TUI routes Esc to the cancellation latch
            // (upstream installs the per-summary escape handler at
            // interactive-mode.ts:5653-5655).
            if summarize {
                let _ = events.send(WorkerEvent::BranchSummaryRunning(true));
            }
            let _ = events.send(WorkerEvent::Working(Some(
                "Summarizing branch... (esc to cancel)".to_string(),
            )));
            let branch_summary = {
                let cwd_text = super::current_cwd_text();
                let cwd = std::path::Path::new(&cwd_text);
                let agent_dir = super::global_agent_dir();
                pir_core::config::settings::SettingsManager::load(
                    &agent_dir,
                    &cwd.join(".pi"),
                    cwd,
                    pir_core::config::trust::resolve_cwd_trust(cwd, &agent_dir),
                )
                .branch_summary_settings()
            };
            let reserve_tokens = branch_summary.reserve_tokens.unwrap_or(
                pir_core::compaction::branch_summarization::DEFAULT_BRANCH_SUMMARY_RESERVE_TOKENS,
            );
            let outcome = match session
                .navigate_tree(
                    &entry_id,
                    summarize,
                    custom_instructions.as_deref(),
                    false,
                    reserve_tokens,
                )
                .await
            {
                Some(Ok(navigation)) if navigation.cancelled => {
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    // A `session_before_tree` handler cancelled the
                    // navigation (upstream `{cancelled: true}`): the leaf,
                    // transcript, and editor are untouched, so there is
                    // nothing to replay.
                    Ok("Tree navigation cancelled by an extension".to_string())
                }
                Some(Ok(navigation)) if navigation.aborted => {
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    // Upstream `result.aborted` (interactive-mode.ts:5676-
                    // 5680): the transcript + leaf are untouched; the TUI
                    // shows "Branch summarization cancelled" and re-opens the
                    // tree selector on the same entry.
                    Ok(String::new())
                }
                Some(Ok(navigation)) => {
                    // Settle before the replay: those events describe the
                    // branch the navigation moved to.
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    let _ = replay_transcript_entries(session, events).await;
                    // Same post-replay paged announce as `NavigateTree`: the
                    // switch reset the UI's load-more state, and a navigation
                    // that stayed resident leaves the session paged.
                    announce_paged_session(session, events).await;
                    Ok(match navigation.summary_entry_id {
                        Some(id) => {
                            format!("Navigated to selected point (branch summary {id})")
                        }
                        None => "Navigated to selected point".to_string(),
                    })
                }
                Some(Err(error)) => {
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    Err(error)
                }
                None => {
                    let _ = events.send(WorkerEvent::SessionSwitchSettled { switch_epoch });
                    Err(NO_SESSION_STORAGE.to_string())
                }
            };
            if summarize {
                let _ = events.send(WorkerEvent::BranchSummaryRunning(false));
            }
            let _ = events.send(WorkerEvent::Working(None));
            match outcome {
                Ok(status) if status.is_empty() => {
                    let _ = events.send(WorkerEvent::BranchSummaryAborted { entry_id });
                }
                outcome => report_session_outcome(events, outcome),
            }
        }
        WorkerCommand::BugReportUpload {
            hint,
            include_session,
        } => {
            // `/bug` upload leg (upstream `reportBug` → `uploadBugReport`):
            // assemble the report.json + optional session.jsonl (with the
            // `pi.share` trailing metadata entry) and POST the multipart
            // bundle to the Radius gateway; the local markdown export stays
            // as the fallback (no Radius auth, offline, or upload failure).
            if std::env::var("PI_OFFLINE")
                .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            {
                let _ = events.send(WorkerEvent::Status(
                    "Bug reports upload in online mode only; exporting locally.".to_string(),
                ));
                return;
            }
            // The report's diagnostics (`entryCount`, assistant counts, failed
            // turns) and its attached transcript both cover the WHOLE session:
            // a paged session widens once here, before either read. The
            // include_session branch below widens too, but only for reports
            // that carry the transcript — this covers the diagnostics-only
            // report as well.
            if !widen_for_whole_history(session, events).await {
                return;
            }
            let snapshot = session.state();
            let thinking = session.thinking_level();
            let (system_prompt, _tools) = session.share_metadata();
            let session_jsonl = if include_session {
                let trailing = [crate::slash::share_trailing_entry(
                    system_prompt.as_deref(),
                    &[],
                )];
                match session
                    .with_session_manager(|sm| {
                        // P0.3 whole-history read (see the /export site): the
                        // bug report's attached transcript must be complete, so
                        // a paged session widens first.
                        if sm.is_paged() {
                            sm.widen_to_full()?;
                        }
                        Ok::<String, anyhow::Error>(
                            crate::slash::serialize_session_branch_with_trailing(sm, &trailing),
                        )
                    })
                    .await
                {
                    Some(Ok(jsonl)) => Some(jsonl),
                    _ => None,
                }
            } else {
                None
            };
            let inputs = crate::bug_report::BugReportInputs {
                pir_version: env!("CARGO_PKG_VERSION").to_string(),
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                cwd: super::current_cwd_text(),
                session_id: snapshot.session_id.clone(),
                session_path: snapshot.session_path.clone(),
                include_session,
                message_count: session.pending_message_count(),
                model_provider: snapshot.provider.clone(),
                model_id: snapshot.model.clone(),
                thinking_level: thinking.wire_key().to_string(),
                extension_paths: Vec::new(),
                hint: hint.clone(),
            };
            // Failed assistant turns + crashes without conversation content
            // (upstream `collectBugReportDiagnostics`), plus the summary.md
            // stand-in when the transcript is declined (upstream generates
            // the summary with the session model; pir has no
            // consent-to-share-transcript LLM flow, so the user's hint text
            // stands in).
            let crashes: Vec<serde_json::Value> =
                pir_core::coding_agent::crash_log::read_crash_log(
                    // Same file the hook writes (`record_panic_live`).
                    &pir_core::coding_agent::crash_log::live_crash_log_path(),
                )
                .into_iter()
                .filter_map(|record| {
                    let mut value = serde_json::to_value(&record).ok()?;
                    if let Some(object) = value.as_object_mut() {
                        object.remove("notified");
                    }
                    Some(value)
                })
                .collect();
            let empty_diagnostics = || {
                serde_json::json!({
                    "schemaVersion": crate::bug_report::BUG_REPORT_SCHEMA_VERSION,
                    "sessionId": snapshot.session_id,
                    "entryCount": 0,
                    "assistantMessageCount": 0,
                    "assistant": [],
                    "crashes": crashes,
                })
            };
            let diagnostics = session
                .with_session_manager(|manager| {
                    crate::bug_report::collect_bug_report_diagnostics(
                        &manager.entries(),
                        snapshot.session_id.as_deref(),
                        &crashes,
                    )
                })
                .await
                .unwrap_or_else(empty_diagnostics);
            let summary = if include_session {
                None
            } else {
                hint.as_deref()
                    .map(|hint| format!("# Bug report summary\n\n{hint}\n"))
            };
            let bundle = crate::bug_report::BugReportBundle {
                metadata: crate::bug_report::collect_bug_report_metadata(&inputs),
                diagnostics,
                session_jsonl,
                hint,
                summary,
            };
            match crate::bug_report::upload_bug_report(&bundle).await {
                Ok(Some(id)) => {
                    let _ = events.send(WorkerEvent::Status(format!(
                        "Bug report uploaded: {id}. Thank you!"
                    )));
                }
                outcome => {
                    // No Radius credential or a failed upload: fall back to
                    // the local export (upstream's zip-export fallback,
                    // degraded to pir's markdown bundle).
                    let note = match outcome {
                        Ok(None) => "No Radius credential found".to_string(),
                        Err(error) => format!("Upload failed ({error})"),
                        Ok(Some(_)) => unreachable!("matched above"),
                    };
                    let generated_at = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let inputs = crate::slash::BugReportInputs {
                        pir_version: env!("CARGO_PKG_VERSION").to_string(),
                        os: std::env::consts::OS.to_string(),
                        cwd: super::current_cwd_text(),
                        model_provider: snapshot.provider.clone(),
                        model_id: snapshot.model.clone(),
                        thinking_level: thinking.wire_key().to_string(),
                        session_path: snapshot.session_path.clone(),
                        entry_count: bundle
                            .session_jsonl
                            .as_ref()
                            .map(|jsonl| jsonl.lines().count())
                            .unwrap_or(0),
                        generated_at: generated_at.to_string(),
                        hint: bundle.hint.clone(),
                    };
                    let text = crate::slash::bug_report_text(&inputs);
                    let file_name = crate::slash::bug_report_file_name(&inputs.generated_at);
                    let message = match std::fs::write(&file_name, text) {
                        Ok(()) => format!("{note}. Bug report exported to: {}", file_name),
                        Err(error) => format!("{note}. Local export failed too: {error}"),
                    };
                    let _ = events.send(WorkerEvent::Status(message));
                }
            }
        }
        WorkerCommand::Bash {
            command_line,
            request_id,
        } => {
            // Run off the command loop: the async executor registers an abort
            // signal (Esc -> AbortBash reaches it), streams chunks, and records
            // the bashExecution entry; a user_bash extension result is recorded
            // by the same contract. Awaiting here used to block the
            // current-thread worker for the whole process lifetime.
            tokio::spawn(run_user_bash(
                std::sync::Arc::clone(session),
                events.clone(),
                command_line,
                request_id,
            ));
        }
    }
}

/// Finalize every live [`ChatEntry::Streaming`] segment of one assistant turn
/// exactly once.
///
/// `Some(message)` is the `AssistantDone` path: the FIRST live segment (the
/// position where the message started streaming) is replaced by the
/// authoritative message, and every LATER live segment of the same turn is
/// removed. Interleaved tool cards split one message's text into several
/// provisional entries; those later entries carry text that is part of the
/// same message, so keeping them would render the content twice. Tool cards
/// stay where they are (the final message owns only the text/thinking blocks).
///
/// `None` is the failed/aborted path (`message_done` never arrived): the
/// segments keep their streamed text but lose `live`, so no streaming entry —
/// or its retained in-place update handles — survives the turn.
///
/// Returns how many live segments were finalized (0 is the normal
/// no-stale-segment case and the caller need not repaint).
///
/// Public as a test seam: the transcript finalization is a pure entry-list
/// state machine, and the TUI event loop itself is not unit-testable.
#[doc(hidden)]
pub fn finalize_streaming_segments(
    entries: &mut Vec<ChatEntry>,
    message: Option<pir_core::ai::types::AssistantMessage>,
) -> usize {
    finalize_streaming_segments_tracked(entries, message).0
}
