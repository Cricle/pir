use super::*;

impl Drop for LoginPromptGuard {
    fn drop(&mut self) {
        // Dropping the waiter closes the oneshot: the login future sees a
        // cancellation (`login prompt closed`), not an empty submission.
        self.internal_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
        {
            // ONE slot-lock acquisition for the whole take/promote/retain
            // decision: a promotion between a check and the retain would put
            // this cancelled prompt into the visible slot, and a prompt
            // installed between a take and the promote would strand the
            // queue head.
            let mut slot = self
                .dialog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.as_ref().is_some_and(|dialog| dialog.id == self.id) {
                // Same take + promote funnel as `settle_dialog`; only the
                // reply routing differs (there is no reply — the waiter was
                // cancelled by dropping its sender).
                slot.take();
                promote_queued_dialog_locked(&mut slot, &self.dialog_queue);
            } else {
                // Not visible: drop our prompt from the queue if it is still
                // waiting behind another dialog. Keep the slot lock while
                // retaining; otherwise the queue head could be promoted into
                // the slot between our check and the retain, leaving a
                // cancelled prompt visible.
                self.dialog_queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .retain(|dialog| dialog.id != self.id);
            }
        }
        // The login thread cannot reach the main thread's program-status
        // reporter; the loop mirrors the slot into OSC 7501 when this flag
        // wakes it (see `refresh_dialog_blocked_status`).
        self.ui_dirty.store(true, Ordering::SeqCst);
    }
}

impl TuiLoginInteraction {
    /// Register the reply channel and show the internal dialog. The returned
    /// guard dismisses the dialog if the prompt is cancelled. `Err` rejects the
    /// prompt (queue cap) after dropping its waiter.
    fn install_prompt_dialog(
        &self,
        id: u64,
        body: crate::dialogs::DialogBody,
    ) -> Result<LoginPromptGuard, String> {
        let overlay = DialogOverlay::internal(id, body);
        match admit_dialog(&self.dialog, &self.dialog_queue, overlay) {
            Ok(_) => {}
            Err(_) => {
                let message = format!(
                    "Dialog queue full ({} internal prompts queued); login prompt cancelled",
                    MAX_QUEUED_INTERNAL_DIALOGS
                );
                // Drop the awaited oneshot; the caller returns this error to
                // the login flow and the loop reports it as a transcript
                // notice.
                self.internal_replies
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id);
                self.internal_settled
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((
                        InternalKind::DialogOverflow {
                            message: message.clone(),
                        },
                        String::new(),
                    ));
                self.ui_dirty.store(true, Ordering::SeqCst);
                return Err(message);
            }
        }
        self.ui_dirty.store(true, Ordering::SeqCst);
        Ok(LoginPromptGuard {
            dialog: Arc::clone(&self.dialog),
            dialog_queue: Arc::clone(&self.dialog_queue),
            internal_replies: Arc::clone(&self.internal_replies),
            ui_dirty: Arc::clone(&self.ui_dirty),
            id,
        })
    }

    /// Open an internal text-input dialog and wait for the submitted text
    /// (the empty string = cancelled).
    ///
    /// The wait is a tokio oneshot, not a blocking `recv`: this interaction
    /// runs inside the login thread's current-thread runtime, which also
    /// drives the OAuth callback server's accept loop. Blocking the thread
    /// here would starve the accept loop, so the browser's redirect could
    /// never complete while the manual prompt was open.
    async fn prompt_async(
        &self,
        title: &str,
        placeholder: &str,
    ) -> pir_core::ai::error::AiResult<String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = self
            .internal_next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.internal_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, InternalReply::ForwardedAsync(tx));
        let _guard = match self.install_prompt_dialog(
            id,
            crate::dialogs::DialogBody::Input {
                title: title.to_string(),
                placeholder: placeholder.to_string(),
                default_value: String::new(),
            },
        ) {
            Ok(guard) => guard,
            Err(error) => return Err(pir_core::ai::error::AiError::Authentication(error)),
        };
        match rx.await {
            Ok(text) if !text.is_empty() => Ok(text),
            Ok(_) => Err(pir_core::ai::error::AiError::Authentication(
                "login prompt cancelled".to_string(),
            )),
            Err(_) => Err(pir_core::ai::error::AiError::Authentication(
                "login prompt closed".to_string(),
            )),
        }
    }
}

impl pir_core::ai::auth::AuthInteraction for TuiLoginInteraction {
    fn prompt<'a>(
        &'a self,
        prompt: pir_core::ai::auth::AuthPrompt,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = pir_core::ai::error::AiResult<String>> + Send + 'a>,
    > {
        Box::pin(async move {
            match prompt {
                pir_core::ai::auth::AuthPrompt::Text { message, .. }
                | pir_core::ai::auth::AuthPrompt::Secret { message, .. }
                | pir_core::ai::auth::AuthPrompt::ManualCode { message, .. } => {
                    self.prompt_async(&message, "").await
                }
                pir_core::ai::auth::AuthPrompt::Select { message, options } => {
                    // Upstream renders a selector; pir's internal select
                    // dialog resolves the option id.
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let id = self
                        .internal_next_id
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    self.internal_replies
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id, InternalReply::ForwardedAsync(tx));
                    let dialog_options = options
                        .iter()
                        .map(|option| crate::dialogs::DialogOption {
                            value: serde_json::Value::String(option.id.clone()),
                            label: option.label.clone(),
                            description: option.description.clone(),
                        })
                        .collect();
                    let body = crate::dialogs::DialogBody::Select {
                        title: message,
                        options: dialog_options,
                        default: None,
                    };
                    let _guard = match self.install_prompt_dialog(id, body) {
                        Ok(guard) => guard,
                        Err(error) => {
                            return Err(pir_core::ai::error::AiError::Authentication(error));
                        }
                    };
                    match rx.await {
                        Ok(text) if !text.is_empty() => Ok(text),
                        Ok(_) => Err(pir_core::ai::error::AiError::Authentication(
                            "login prompt cancelled".to_string(),
                        )),
                        Err(_) => Err(pir_core::ai::error::AiError::Authentication(
                            "login prompt closed".to_string(),
                        )),
                    }
                }
            }
        })
    }

    fn notify(&self, event: pir_core::ai::auth::AuthEvent) {
        let mut device_code = None;
        let message = match event {
            pir_core::ai::auth::AuthEvent::Info { message, links } => {
                let mut text = pir_core::text::replace_control_characters(&message);
                for link in links {
                    text.push_str("  ");
                    if let Some(label) = link.label {
                        text.push_str(&pir_core::text::replace_control_characters(&label));
                        text.push_str(": ");
                    }
                    text.push_str(&pir_core::ai::auth::oauth::display_url_or_text(&link.url));
                }
                text
            }
            pir_core::ai::auth::AuthEvent::AuthUrl { url, instructions } => {
                // Open the browser like the CLI flow does (open_browser itself
                // rejects non-web URLs).
                pir_core::ai::auth::oauth::open_browser(&url);
                let shown = pir_core::ai::auth::oauth::display_url_or_text(&url);
                match instructions {
                    Some(instructions) => format!(
                        "Open {shown} — {}",
                        pir_core::text::replace_control_characters(&instructions)
                    ),
                    None => format!("Open {shown} in your browser to continue…"),
                }
            }
            pir_core::ai::auth::AuthEvent::DeviceCode {
                user_code,
                verification_uri,
                open_browser_on_confirm,
                copy_code_on_confirm,
                ..
            } => {
                device_code = Some((
                    user_code.clone(),
                    verification_uri.clone(),
                    open_browser_on_confirm,
                    copy_code_on_confirm,
                ));
                // Both strings come from the server: never print their control
                // characters (they could send terminal escapes).
                format!(
                    "Open {} and enter code: {}",
                    pir_core::ai::auth::oauth::display_url_or_text(&verification_uri),
                    pir_core::text::replace_control_characters(&user_code)
                )
            }
            pir_core::ai::auth::AuthEvent::Progress { message } => message,
        };
        {
            let guard = self
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(selector) = &guard.auth {
                if let Some((user_code, verification_uri, open, copy)) = device_code {
                    selector.show_device_code(user_code, verification_uri, open, copy);
                }
                selector.set_progress(message, false);
            }
        }
        // The progress update came from this thread; wake the render loop.
        self.ui_dirty.store(true, Ordering::SeqCst);
    }
}

impl pir_core::ai::auth::AuthInteraction for PasteApiKeyInteraction {
    fn prompt<'a>(
        &'a self,
        prompt: pir_core::ai::auth::AuthPrompt,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = pir_core::ai::error::AiResult<String>> + Send + 'a>,
    > {
        Box::pin(async move {
            match prompt {
                pir_core::ai::auth::AuthPrompt::Secret { .. }
                | pir_core::ai::auth::AuthPrompt::Text { .. } => Ok(self.key.clone()),
                _ => Err(pir_core::ai::error::AiError::Authentication(
                    "unexpected prompt during API-key login".to_string(),
                )),
            }
        })
    }

    fn notify(&self, _event: pir_core::ai::auth::AuthEvent) {}
}

/// Store a pasted API key through the live session (SNAP10 P2-S8-2): the
/// provider's `api_key_auth` capability is resolved through the session
/// overlay and the credential lands in the session's own `auth.json`.
/// Falls back to the plain storage write only when no session exists.
pub(crate) fn spawn_session_api_key_login(
    events: Option<WorkerEventSender>,
    session: Arc<pir_core::agent_session::AgentSession>,
    provider: String,
    key: String,
) {
    let fallback = events.clone();
    let fallback_provider = provider.clone();
    let spawned = std::thread::Builder::new()
        .name("pir-session-api-key".to_owned())
        .spawn(move || {
            let storage_path = session.auth_storage().path().to_path_buf();
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    if let Some(events) = events {
                        let _ = events.send(WorkerEvent::Error(format!(
                            "Failed to store the API key: {error}"
                        )));
                    }
                    return;
                }
            };
            let interaction = PasteApiKeyInteraction { key };
            let result = runtime.block_on(session.login_provider(
                &provider,
                pir_core::ai::types::AuthType::ApiKey,
                &interaction,
                &pir_core::ai::auth::LoginOptions::default(),
            ));
            let event = match result {
                Ok(_) => WorkerEvent::Status(format!(
                    "API key saved for {provider} ({}).",
                    storage_path.display()
                )),
                Err(error) => WorkerEvent::Error(format!("Failed to store the API key: {error}")),
            };
            if let Some(events) = events {
                let _ = events.send(event);
            }
        });
    if spawned.is_err() {
        if let Some(events) = fallback {
            events.try_send_notice(WorkerEvent::Error(format!(
                "Failed to store the API key for {fallback_provider}: could not start the session login thread"
            )));
        }
    }
}

/// Start the OAuth login for `provider` on a background thread (upstream
/// `showLoginDialog` → `loginProvider`): the selector stays open showing the
/// flow's progress; the credential lands in the session agent dir's
/// `auth.json` (or `~/.pi/agent/auth.json` when no session is published yet).
///
/// With a live session the login runs through
/// [`pir_core::agent_session::AgentSession::login_provider`] →
/// `ProviderRegistry::login_for_session` so the OWNER session's provider
/// overlay and OAuth flow are used (SNAP10 P2-S8-2). Without one, the old
/// static/native `oauth_flow_for` + `login_and_store` path is unchanged.
pub(crate) fn start_tui_login(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    provider: AuthProviderOption,
) {
    let session = live_session(app);
    let static_flow = if session.is_none() {
        match pir_core::ai::auth::oauth_flow_for(&provider.id, None) {
            Some(flow) => Some(flow),
            None => {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Error,
                    text: format!("unknown OAuth provider \"{}\"", provider.id),
                });
                return;
            }
        }
    } else {
        None
    };
    let session_storage_path = session
        .as_ref()
        .map(|session| session.auth_storage().path().to_path_buf());
    let overlay = Arc::clone(&app.overlay);
    {
        let guard = overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(selector) = &guard.auth {
            selector.set_progress(format!("Signing in to {}…", provider.label), false);
        }
    }
    let provider_id = provider.id.clone();
    let overlay_for_thread = Arc::clone(&overlay);
    let dialog_slot = Arc::clone(&app.dialog);
    let dialog_queue = Arc::clone(&app.dialog_queue);
    let internal_replies = Arc::clone(&app.internal_replies);
    let internal_settled = Arc::clone(&app.internal_settled);
    let internal_next_id = Arc::new(std::sync::atomic::AtomicU64::new(3 << 32));
    let ui_dirty = Arc::clone(&app.ui_dirty);
    let ui_dirty_finish = Arc::clone(&ui_dirty);
    let spawned = std::thread::Builder::new()
        .name("pir-tui-login".to_owned())
        .spawn(move || {
            let overlay = overlay_for_thread;
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let guard = overlay
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(selector) = &guard.auth {
                        selector.set_progress(format!("login failed: {error}"), true);
                    }
                    return;
                }
            };
            let options = pir_core::ai::auth::LoginOptions {
                get_device_id: Some(Arc::new(|| {
                    let path = pir_core::ai::providers::agent_dir().join("device-id");
                    if let Ok(existing) = std::fs::read_to_string(&path) {
                        let trimmed = existing.trim().to_string();
                        if !trimmed.is_empty() {
                            return trimmed;
                        }
                    }
                    let id = uuid::Uuid::new_v4().to_string();
                    let _ =
                        std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
                    let _ = std::fs::write(&path, &id);
                    id
                })),
                agent_name: None,
            };
            let interaction = TuiLoginInteraction {
                overlay: Arc::clone(&overlay),
                dialog: dialog_slot,
                dialog_queue,
                internal_replies,
                internal_settled,
                internal_next_id,
                ui_dirty,
            };
            // Session-first (SNAP10 P2-S8-2); the static/native path below
            // only runs when the worker has not published a session.
            let result: pir_core::ai::error::AiResult<(i64, std::path::PathBuf)> =
                match (session.as_ref(), static_flow.as_ref()) {
                    (Some(session), _) => runtime
                        .block_on(session.login_provider(
                            &provider_id,
                            pir_core::ai::types::AuthType::OAuth,
                            &interaction,
                            &options,
                        ))
                        .map(|auth| {
                            (
                                auth.expires,
                                session_storage_path.clone().unwrap_or_default(),
                            )
                        }),
                    (None, Some(flow)) => {
                        let storage = pir_core::ai::auth::FileAuthStorage::default_storage();
                        runtime
                            .block_on(pir_core::ai::auth::login_and_store(
                                &storage,
                                &provider_id,
                                flow.as_ref(),
                                &interaction,
                                &options,
                            ))
                            .map(|credential| (credential.expires, storage.path().to_path_buf()))
                    }
                    (None, None) => Err(pir_core::ai::error::AiError::Authentication(
                        "no live session and no static OAuth provider".to_string(),
                    )),
                };
            let guard = overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(selector) = &guard.auth {
                match result {
                    Ok((expires, path)) => selector.set_progress(
                        format!(
                            "Signed in to {}. Credentials saved to {} (expires {}).",
                            provider_id,
                            path.display(),
                            expires
                        ),
                        true,
                    ),
                    Err(error) => selector.set_progress(format!("login failed: {error}"), true),
                }
            }
            ui_dirty_finish.store(true, Ordering::SeqCst);
        });
    if spawned.is_err() {
        let guard = overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(selector) = &guard.auth {
            selector.set_progress("could not start the login thread".to_string(), true);
        }
    }
}

/// Run one auth-file write OFF the render thread.
///
/// [`pir_core::ai::auth::FileAuthStorage::store`] / `delete` take the
/// cross-process `<auth>.lock` with a bounded acquire that can retry for up to
/// 30 s; on the UI thread that froze rendering and input for the whole wait.
/// The write runs on a side thread using the async lock acquisition (the
/// retry delay sleeps on that thread's runtime), and its outcome is reported
/// through the loop's existing `Status`/`Error` notice events.
pub(crate) fn spawn_auth_storage_write(
    events: Option<WorkerEventSender>,
    provider_id: String,
    provider_label: String,
    write: AuthStorageWrite,
) {
    let fallback = events.clone();
    let fallback_label = provider_label.clone();
    let is_store = matches!(write, AuthStorageWrite::Store(_));
    let spawned = std::thread::Builder::new()
        .name("pir-auth-storage".to_owned())
        .spawn(move || {
            let storage = pir_core::ai::auth::FileAuthStorage::default_storage();
            let failure = |detail: String| match is_store {
                true => format!("Failed to store the API key: {detail}"),
                false => format!("Failed to remove the stored credential for {provider_label}."),
            };
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    if let Some(events) = events {
                        let _ = events.send(WorkerEvent::Error(failure(error.to_string())));
                    }
                    return;
                }
            };
            let result = runtime.block_on(async {
                match write {
                    AuthStorageWrite::Store(credential) => {
                        storage.store_async(&provider_id, credential).await
                    }
                    AuthStorageWrite::Delete => storage.delete_async(&provider_id).await,
                }
            });
            let event = match result {
                Ok(()) if is_store => WorkerEvent::Status(format!(
                    "API key saved for {provider_label} ({}).",
                    storage.path().display()
                )),
                Ok(()) => {
                    WorkerEvent::Status(format!("Removed stored credential for {provider_label}."))
                }
                Err(error) => WorkerEvent::Error(failure(error.to_string())),
            };
            if let Some(events) = events {
                let _ = events.send(event);
            }
        });
    if spawned.is_err() {
        if let Some(events) = fallback {
            events.try_send_notice(WorkerEvent::Error(match is_store {
                true => {
                    "Failed to store the API key: could not start the storage thread".to_string()
                }
                false => format!("Failed to remove the stored credential for {fallback_label}."),
            }));
        }
    }
}

/// Remove the stored credential for `provider` (upstream
/// `showOAuthSelector("logout")` → `modelRuntime.logout`).
pub(crate) fn start_tui_logout(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    provider: AuthProviderOption,
) {
    let storage = pir_core::ai::auth::FileAuthStorage::default_storage();
    // The read is lock-free; only the write takes the (bounded, up to 30 s)
    // file lock, so it runs on the storage thread and reports back through the
    // loop's notice channel instead of blocking the render thread.
    let stored = storage.read_stored(&provider.id);
    let message = match &stored {
        Ok(Some(_)) => None,
        Ok(None) => Some(format!(
            "No stored credential for {} (already signed out).",
            provider.label
        )),
        Err(_) => Some(format!(
            "Failed to remove the stored credential for {}.",
            provider.label
        )),
    };
    app.overlay
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .auth = None;
    match message {
        Some(text) => entries.push(ChatEntry::Notice {
            kind: if stored.is_ok() {
                crate::app::NoticeKind::Status
            } else {
                crate::app::NoticeKind::Error
            },
            text,
        }),
        None => {
            let events = app
                .event_tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            spawn_auth_storage_write(
                events,
                provider.id,
                provider.label,
                AuthStorageWrite::Delete,
            );
        }
    }
}
/// `/fork` composer re-seed (upstream `editor.setText(result.selectedText
/// ?? "")`, interactive-mode.ts:5518): the fork branches at the picked
/// message's parent, so its text left the transcript — the composer starts
/// with it so the user can rephrase and resend. The worker sends this after
/// the branch replay, so the text survives the tab draft restore. `None`
/// (`At` position / no text) leaves the composer untouched — upstream writes
/// `""` only when the fork itself succeeded, and a missing `selectedText`
/// with an untouched composer is the same user-visible state for the picker's
/// default `before` arm. The testable seam is [`seed_fork_composer`] (an
/// `App` needs a live terminal to construct).
pub(crate) fn apply_fork_selected_text(app: &App, text: Option<&str>) {
    seed_fork_composer(&app.editor, &app.editor_rev, text);
}
