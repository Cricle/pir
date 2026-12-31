use super::*;

/// Join user text blocks, retaining at most
/// [`USER_ENTRY_DISPLAY_MAX_BYTES`] of the head plus an omission marker.
/// Returns `None` when the joined text is empty (the historical "no bubble"
/// contract).
#[doc(hidden)]
pub fn collect_user_display_text<'a>(blocks: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut text = String::new();
    let mut truncated = false;
    for block in blocks {
        if text.len() >= USER_ENTRY_DISPLAY_MAX_BYTES {
            truncated = true;
            break;
        }
        let remaining = USER_ENTRY_DISPLAY_MAX_BYTES - text.len();
        if block.len() <= remaining {
            text.push_str(block);
        } else {
            let mut end = remaining;
            while end > 0 && !block.is_char_boundary(end) {
                end -= 1;
            }
            text.push_str(&block[..end]);
            truncated = true;
            break;
        }
    }
    if truncated {
        text.push_str(USER_ENTRY_DISPLAY_OMISSION);
    }
    (!text.is_empty()).then_some(text)
}

/// Split a raw prompt + its markdown-transformer output into the
/// `(display, to_model)` pair (pure; regression-tested).
///
/// `display` is capped at [`USER_ENTRY_DISPLAY_MAX_BYTES`] so a huge paste
/// does not retain a second full-size copy in the transcript; `to_model` is
/// always the exact raw prompt. Image attachment paths are folded to
/// `[image <stem>]` in `display` only — see
/// [`crate::attachment_display::fold_attachment_paths_for_display`].
pub fn submit_user_texts(raw: &str, transformed: &str) -> SubmitTexts {
    SubmitTexts {
        display: crate::attachment_display::fold_attachment_paths_for_display(
            &collect_user_display_text(std::iter::once(transformed)).unwrap_or_default(),
        ),
        to_model: raw.to_string(),
    }
}

/// Apply the registered markdown transformer to user/assistant markdown
/// (upstream `registerMarkdownTransformer`; transformers compose in
/// registration order, each output feeding the next). Returns
/// `(text, error)`: failures degrade to the input markdown unchanged and
/// the error is reported to the caller (P2-10: transcript notice, never
/// stderr mid-frame).
/// The live theme snapshot handed to native factories — the Rust twin of the
/// JS `pirWidgetTheme()` argument. Built lazily (only when a native factory
/// actually renders) from the same registry the JS theme API reads.
///
/// Cached by `(theme name, Theme::generation())`: the per-tick overlay path
/// used to re-serialize the whole theme with `serde_json::to_value` on every
/// 16 ms frame while a live panel was open, which is a steady allocation +
/// JSON walk for a snapshot that only changes when the theme does.
fn native_factory_theme() -> Option<ThemeSnapshot> {
    static CACHE: std::sync::Mutex<Option<(String, u64, ThemeSnapshot)>> =
        std::sync::Mutex::new(None);
    let name = current_theme_name();
    let generation = crate::theme::Theme::generation();
    {
        let cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached_name, cached_generation, snapshot)) = cache.as_ref() {
            if cached_name == &name && *cached_generation == generation {
                return Some(snapshot.clone());
            }
        }
    }
    let snapshot = theme_snapshot(&name)?;
    let data = serde_json::to_value(snapshot).ok()?;
    let snapshot = ThemeSnapshot {
        name: Arc::from(name.as_str()),
        data: Arc::new(data),
    };
    *CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some((name, generation, snapshot.clone()));
    Some(snapshot)
}

// ---------------------------------------------------------------------------
// Async factory rendering (W10-D)
//
// The loop NEVER invokes a factory renderer. Each tick it only snapshots the
// dirty slots under their guards, hands the work to the latest-wins
// scheduler and (when the coalescing window is open) ships it to the render
// worker. The worker posts `WorkerEvent::FactoryRenderReady`, and
// [`apply_factory_render_result`] installs the lines in place after
// re-validating the slot identity + request token.
// ---------------------------------------------------------------------------

/// Spawn the factory + custom-entry render workers. Both read the live
/// native-renderer cell, so a PluginHost published after startup is picked
/// up without rebuilding the executors.
pub(crate) fn start_render_workers(app: &App, events: WorkerEventSender) -> std::io::Result<()> {
    // `tui.requestRender()` from a native factory keeps the key-scoped
    // status payload: only the factory that called it is dirtied.
    let request_render: Arc<dyn Fn(FactorySlotKey) + Send + Sync> = {
        let extensions = app.ext.clone();
        Arc::new(move |slot: FactorySlotKey| {
            if let Some(extensions) = extensions.as_ref() {
                extensions.push_notification(pir_core::extensions::Notification::Status {
                    key: WIDGET_RENDER_REQUEST_KEY.to_owned(),
                    text: Some(slot.request_payload()),
                });
            }
        })
    };
    let factory_executor = Arc::new(OwnedFactoryRendererInvoker::new(
        Arc::clone(&app.native_renderers),
        app.renderer.clone(),
        app.ext.clone(),
        Arc::new(native_factory_theme),
        Some(request_render),
    ));
    let custom_executor = Arc::new(OwnedCustomRenderExecutor::new(
        Arc::clone(&app.native_renderers),
        app.renderer.clone(),
        app.ext.clone(),
    ));

    let (factory_tx, factory_rx) =
        std::sync::mpsc::sync_channel::<ScheduledRender<FactorySlotKey>>(8);
    let factory_events = events.clone();
    std::thread::Builder::new()
        .name("pir-factory-render".to_owned())
        .spawn(move || {
            serve_render_jobs(
                factory_rx,
                move |job| factory_executor.render(job),
                move |job, outcome| {
                    let _ = factory_events.send(WorkerEvent::FactoryRenderReady {
                        slot: job.key,
                        token: job.token,
                        inputs: job.inputs,
                        outcome,
                    });
                },
            );
        })?;
    *app.factory_jobs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(factory_tx);

    let (custom_tx, custom_rx) = std::sync::mpsc::sync_channel::<ScheduledRender<u64>>(8);
    std::thread::Builder::new()
        .name("pir-custom-render".to_owned())
        .spawn(move || {
            serve_render_jobs(
                custom_rx,
                move |job| custom_executor.render(job),
                move |job, outcome| {
                    let _ = events.send(WorkerEvent::CustomRenderReady {
                        entry_key: job.key,
                        token: job.token,
                        inputs: job.inputs,
                        outcome,
                    });
                },
            );
        })?;
    *app.custom_jobs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(custom_tx);
    Ok(())
}

/// Snapshot the factory widgets that need a render. The registry lock is
/// held ONLY for the scan — no renderer runs under it.
fn collect_factory_widget_requests(app: &App) -> bool {
    let width = app.core.columns();
    let generation = crate::theme::Theme::generation();
    let inputs = RenderInputs::factory(width, generation);
    let mut enqueued = false;
    // The registry guard is dropped inside the helper BEFORE `on_request`
    // runs, so no renderer can ever execute under `factory_widgets`.
    collect_factory_widget_render_keys(&app.factory_widgets, width, generation, |key| {
        let slot = FactorySlotKey::Widget(key.to_string());
        let signal = app.factory_renders.signal(&slot);
        enqueued |= app
            .factory_renders
            .request(slot, RendererKind::Widget, inputs, signal, None);
    });
    enqueued
}

/// Snapshot the factory footer/header slots that need a render. The footer's
/// `footerData` snapshot is built AFTER its slot lock is released (and only
/// when a request is actually issued).
fn collect_factory_bar_requests(app: &App) -> bool {
    let width = app.core.columns();
    let generation = crate::theme::Theme::generation();
    let inputs = RenderInputs::factory(width, generation);
    let (footer_needs, header_needs) =
        factory_bar_slots_need_render(&app.factory_footer, &app.factory_header, width, generation);
    let mut enqueued = false;
    if footer_needs {
        let slot = FactorySlotKey::Footer;
        let signal = app.factory_renders.signal(&slot);
        // Build the (non-trivial) footerData snapshot only for a NEW request:
        // while the same request is in flight the JSON would be discarded.
        if !app.factory_renders.is_satisfied(&slot, inputs, signal) {
            let data = Some(Arc::new(merged_footer_data(app)));
            enqueued |=
                app.factory_renders
                    .request(slot, RendererKind::Footer, inputs, signal, data);
        }
    }
    if header_needs {
        let slot = FactorySlotKey::Header;
        let signal = app.factory_renders.signal(&slot);
        enqueued |= app
            .factory_renders
            .request(slot, RendererKind::Header, inputs, signal, None);
    }
    enqueued
}

/// The `ReadonlyFooterDataProvider` snapshot handed to the factory footer
/// (git branch + merged extension statuses + provider count), built outside
/// every factory-slot guard.
fn merged_footer_data(app: &App) -> serde_json::Value {
    let extension_statuses = app.merged_extension_statuses();
    // The `ReadonlyFooterDataProvider` snapshot itself; the executor nests
    // it under the request's `footerData` option (the JS factory's third
    // argument) or passes it as `FactoryRenderContext::footer_data` (native).
    serde_json::json!({
        "gitBranch": app.git_branch.clone(),
        "extensionStatuses": extension_statuses
            .iter()
            .map(|(key, value)| (key.clone(), serde_json::Value::String(value.clone())))
            .collect::<serde_json::Map<String, serde_json::Value>>(),
        "availableProviderCount": available_provider_count(app),
    })
}

/// Dispatch any due factory/custom jobs to their worker threads. A full
/// worker queue requeues the job for the next coalescing window; a closed
/// queue invalidates the slot so the next dirty tick issues a fresh request
/// (the widget stays dirty, so nothing is lost).
fn dispatch_render_jobs(app: &App) {
    let now = Instant::now();
    let factory_jobs = app.factory_renders.take_due(now);
    if !factory_jobs.is_empty() {
        let sender = app
            .factory_jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match sender {
            Some(sender) => {
                for job in factory_jobs {
                    match sender.try_send(job) {
                        Ok(()) => {}
                        Err(std::sync::mpsc::TrySendError::Full(job)) => {
                            app.factory_renders.requeue(job);
                        }
                        Err(std::sync::mpsc::TrySendError::Disconnected(job)) => {
                            app.factory_renders.invalidate(&job.key);
                        }
                    }
                }
            }
            None => {
                for job in factory_jobs {
                    app.factory_renders.invalidate(&job.key);
                }
            }
        }
    }
    let custom_jobs = app.custom_renders.take_due(now);
    if !custom_jobs.is_empty() {
        let sender = app
            .custom_jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match sender {
            Some(sender) => {
                for job in custom_jobs {
                    match sender.try_send(job) {
                        Ok(()) => {}
                        Err(std::sync::mpsc::TrySendError::Full(job)) => {
                            app.custom_renders.requeue(job);
                        }
                        Err(std::sync::mpsc::TrySendError::Disconnected(job)) => {
                            app.custom_renders.invalidate(&job.key);
                        }
                    }
                }
            }
            None => {
                for job in custom_jobs {
                    app.custom_renders.invalidate(&job.key);
                }
            }
        }
    }
}

/// Per-tick factory pump: snapshot dirty slots, then dispatch whatever is due.
pub(crate) fn pump_factory_render_scheduler(app: &App) {
    collect_factory_widget_requests(app);
    collect_factory_bar_requests(app);
    dispatch_render_jobs(app);
}

/// Whether the visible external overlay asks for live rebuilds
/// (`live_refresh`): a panel whose counters/elapsed clock move without a key
/// or host event, like `/subagents`, the todo dock or the plan/foreman panel.
///
/// Superseded by [`external_overlay_live_deadline_now`] in the event loop (a
/// live panel schedules a 250 ms deadline instead of holding the 16 ms
/// cadence); kept as the readability seam for the decision.
#[allow(dead_code)]
pub(crate) fn external_overlay_live(app: &App) -> bool {
    let (hidden, live) = {
        let slot = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(overlay) = slot.external.visible().cloned() else {
            return false;
        };
        let live = overlay
            .component()
            .is_some_and(|component| component.live_refresh());
        (overlay.is_hidden(), live)
    };
    external_overlay_counts_as_work(hidden, live)
}

/// Whether a visible external overlay should hold the active poll cadence.
/// A hidden overlay paints nothing; only a `live_refresh` component needs
/// frames without input. Pure so the loop's decision is testable without a
/// terminal-bound `App`.
///
/// Retained for the compatibility decision it documents; the event loop now
/// asks [`external_overlay_live_deadline`] instead, because a live panel
/// repaints at 4 Hz and does not need a 16 ms wakeup.
pub fn external_overlay_counts_as_work(hidden: bool, live: bool) -> bool {
    !hidden && live
}

/// How long the loop may sleep before the visible external overlay needs its
/// next live rebuild, or `None` when no live panel is showing.
///
/// This replaces holding [`ACTIVE_POLL_TIMEOUT`] for the whole time a live
/// panel is open: the overlay itself only rebuilds every
/// [`ExternalOverlay::LIVE_REFRESH_INTERVAL`] (250 ms), so the loop slept 15
/// times per visible change (and paid the per-tick theme snapshot and dock
/// work checks each time). Pure over the decision inputs so it is testable
/// without a terminal.
pub fn external_overlay_live_deadline(
    hidden: bool,
    live: bool,
    next: Option<Duration>,
) -> Option<Duration> {
    if hidden || !live {
        return None;
    }
    next
}

/// The visible overlay's next live deadline, read from the live component.
///
/// `None` when no overlay is visible, it is hidden, it is not live, or its
/// next rebuild is already due (the caller treats `Some(ZERO)` as "run now").
pub(crate) fn external_overlay_live_deadline_now(app: &App, now: Instant) -> Option<Duration> {
    let (hidden, live, next) = {
        let slot = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let overlay = slot.external.visible().cloned()?;
        let live = overlay
            .component()
            .is_some_and(|component| component.live_refresh());
        (overlay.is_hidden(), live, overlay.next_live_refresh_in(now))
    };
    external_overlay_live_deadline(hidden, live, next)
}

/// Per-tick refresh of the visible external overlay's cached frame. Returns
/// whether the painted bytes changed, so the loop marks the frame dirty.
///
/// The overlay lock is released before the render runs: a JS component calls
/// back into the host, and holding the shared [`Overlay`] lock across that
/// round trip would deadlock every other overlay reader.
pub(crate) fn refresh_external_overlay(app: &App) -> bool {
    let (overlay, term_width, term_height) = {
        let slot = app
            .overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(overlay) = slot.external.visible().cloned() else {
            return false;
        };
        if overlay.is_hidden() {
            // Hidden via `OverlayHandle.setHidden`: no painting, no JS round
            // trip. The repaint flag survives for the frame that shows it.
            return false;
        }
        (overlay, app.core.columns(), app.core.rows())
    };
    // A live component (elapsed/turn counters) asks for frames even when no
    // key or host event arrived. The HOST owns the cadence: a live panel is
    // rebuilt at most every `LIVE_REFRESH_INTERVAL` (4 Hz), not once per
    // 16 ms active-loop tick. The plan panel's row cache and the foreman
    // snapshot both stat/read their files, so the uncapped path re-parsed
    // them ~60 times a second while the panel was open. Explicit repaints
    // (keys, `requestRender`, resize) bypass the throttle in `needs_render`.
    let now = Instant::now();
    if overlay
        .component()
        .is_some_and(|component| component.live_refresh())
        && overlay.claim_live_refresh(now)
    {
        overlay.mark_dirty();
    }
    let theme = native_factory_theme();
    // Reserve what the dock paints around an inline overlay (footer, pending
    // messages, below-editor widgets). Sizing the overlay to the full terminal
    // let a page-sized panel push its own header off the top of the frame (a
    // real ConPTY run), because the frame clamps the overrun from the top.
    let reserved = app.dock_rows_below_overlay(term_width);
    overlay.refresh_for_terminal_reserving(term_width, term_height, reserved, theme.as_ref())
}

/// Mark one factory slot dirty for the next pump (key-scoped
/// `tui.requestRender` signal).
pub(crate) fn mark_factory_slot_dirty_scoped(app: &App, slot: &FactorySlotKey) {
    app.factory_renders.note_dirty(slot);
    match slot {
        FactorySlotKey::Widget(key) => {
            let mut widgets = app
                .factory_widgets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            mark_factory_widget_dirty(&mut widgets, key);
        }
        FactorySlotKey::Footer => mark_factory_slot_dirty(
            &mut app
                .factory_footer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        ),
        FactorySlotKey::Header => mark_factory_slot_dirty(
            &mut app
                .factory_header
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        ),
    }
}

/// Mark every factory slot dirty (legacy broadcast `requestRender`, theme
/// swaps, a late native-service handoff).
pub(crate) fn mark_all_factory_slots_dirty(app: &App) {
    let widget_keys: Vec<String> = {
        let mut widgets = app
            .factory_widgets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mark_factory_widgets_dirty(&mut widgets);
        widgets.iter().map(|widget| widget.key.clone()).collect()
    };
    for key in widget_keys {
        app.factory_renders.note_dirty(&FactorySlotKey::Widget(key));
    }
    app.factory_renders.note_dirty(&FactorySlotKey::Footer);
    mark_factory_slot_dirty(
        &mut app
            .factory_footer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    app.factory_renders.note_dirty(&FactorySlotKey::Header);
    mark_factory_slot_dirty(
        &mut app
            .factory_header
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
}

/// Drop outstanding results for a slot whose identity changed (removal or
/// re-registration), then ask for a fresh render.
pub(crate) fn invalidate_factory_slot(app: &App, slot: FactorySlotKey) {
    app.factory_renders.invalidate(&slot);
    app.factory_renders.note_dirty(&slot);
}

/// Retire a slot whose owner was removed from the registry: drop the slot
/// and any queued request instead of leaving a dead key behind. A late
/// result is still rejected (`accept` misses the slot), and a re-registration
/// under the same key simply re-creates it.
pub(crate) fn discard_factory_slot(app: &App, slot: FactorySlotKey) {
    app.factory_renders.forget(&slot);
}

/// Install one completed factory render. The scheduler validates the token
/// (latest-wins) and `inputs` before the registry is re-locked; only then
/// are the cached lines replaced, in place (registry order is the paint
/// order). A native timeout keeps the previous lines.
pub(crate) fn apply_factory_render_result(
    app: &App,
    slot: FactorySlotKey,
    token: u64,
    inputs: RenderInputs,
    outcome: FactoryRenderOutcome,
) -> bool {
    // A palette swap that landed while the render was in flight makes the
    // result stale even though the request token still matches: drop it and
    // let the next pump issue a fresh (new-generation) request.
    if inputs.theme_generation != crate::theme::Theme::generation() {
        return false;
    }
    if !app.factory_renders.accept(&slot, token, inputs) {
        return false;
    }
    let lines = match outcome {
        FactoryRenderOutcome::Lines(lines) => Some(lines),
        FactoryRenderOutcome::TimedOut => None,
        FactoryRenderOutcome::Failed(error) => {
            pir_core::ext_diag!(
                "[tui] factory render failed for {}: {}",
                slot.label(),
                error
            );
            Some(Vec::new())
        }
    };
    match slot {
        FactorySlotKey::Widget(key) => {
            let mut widgets = app
                .factory_widgets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            install_factory_widget_lines(
                &mut widgets,
                &key,
                inputs.width,
                inputs.theme_generation,
                lines,
            )
        }
        FactorySlotKey::Footer => {
            let mut footer = app
                .factory_footer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            install_factory_slot_lines(&mut footer, inputs.width, inputs.theme_generation, lines)
        }
        FactorySlotKey::Header => {
            let mut header = app
                .factory_header
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            install_factory_slot_lines(&mut header, inputs.width, inputs.theme_generation, lines)
        }
    }
}

/// Mark the factory footer slot dirty when an input to its `footerData`
/// snapshot changes (`ctx.ui.setStatus`, the native status snapshot, or the
/// session's scoped-model/provider scope). The next pump then re-runs the
/// factory instead of serving cached lines from the old snapshot.
pub(crate) fn mark_factory_footer_dirty(app: &App) {
    app.factory_renders.note_dirty(&FactorySlotKey::Footer);
    mark_factory_slot_dirty(
        &mut app
            .factory_footer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
}

/// Available-provider count for the footer (`footerData.getAvailableProviderCount`,
/// upstream `updateAvailableProviderCount`): the session's scoped providers
/// when a scope is active, else the registry's providers.
fn available_provider_count(app: &App) -> usize {
    let scoped = app
        .scoped_refs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if scoped.is_empty() {
        app.configured
            .as_ref()
            .map(|configured| distinct_catalog_providers(&configured.registry))
            .unwrap_or(0)
    } else {
        scoped
            .iter()
            .filter_map(|reference| reference.split_once('/'))
            .map(|(provider, _)| provider)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    }
}

/// The native renderer service published by the worker, if any.
pub(crate) fn native_renderer_service(app: &App) -> Option<Arc<dyn RendererService>> {
    app.native_renderers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Run one native render callback under the SAME renderer UI guard the JS
/// bridge holds (`ExtensionHandle::with_renderer_ui_guard`): an async
/// `ctx.ui.*` dialog requested while the TUI thread is rendering must resolve
/// immediately instead of parking a request only that thread could drain.
/// Without a JS runtime no dialog can park, so the callback runs directly.
fn with_native_render_guard<T>(app: &App, render: impl FnOnce() -> T) -> T {
    match app.ext.as_ref() {
        Some(handle) => handle.with_renderer_ui_guard(render),
        None => render(),
    }
}

pub(crate) fn transform_markdown(
    app: &App,
    markdown: &str,
    message_type: &str,
    is_streaming: bool,
    message_id: Option<&str>,
    timestamp: Option<&str>,
) -> (String, Option<String>) {
    if markdown.is_empty() {
        return (markdown.to_string(), None);
    }
    let context = pir_core::plugins::services::MarkdownTransformContext {
        message_type: message_type.to_owned(),
        is_streaming,
        available_width: app.core.columns(),
        message_id: message_id.map(str::to_owned),
        timestamp: timestamp.map(str::to_owned),
    };
    // Check registration under the lock, then drop the guard before running
    // any renderer: the defs `Value` (renderer sources included) is no longer
    // deep-cloned on every markdown transform/turn.
    let js_registered = {
        let defs = app
            .renderer_defs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        renderer_registered(&defs, RendererKind::Markdown, "")
    };
    let native = native_renderer_service(app);
    let native_count = native
        .as_ref()
        .map(|service| service.markdown_transformer_count())
        .unwrap_or(0);
    if !js_registered && native_count == 0 {
        return (markdown.to_string(), None);
    }
    let mut text = markdown.to_string();
    let mut error = None;
    // JS chain first (its registration order), then the native transformers
    // in registration order (the documented cross-face order).
    if js_registered {
        if let Some(invoker) = app.renderer.as_ref() {
            let request = RendererRequest {
                kind: RendererKind::Markdown,
                key: String::new(),
                payload: serde_json::json!({ "markdown": markdown }),
                options: serde_json::json!({
                    "messageType": message_type,
                    "isStreaming": is_streaming,
                    "availableWidth": app.core.columns(),
                    "messageId": message_id,
                    "timestamp": timestamp,
                }),
            };
            match invoker.invoke(&request) {
                Ok(outcome) => text = outcome.text.unwrap_or_else(|| markdown.to_string()),
                Err(invoke_error) => {
                    error = Some(format!("markdown transformer failed: {invoke_error}"))
                }
            }
        }
    }
    if native_count > 0 {
        if let Some(service) = native {
            if let Some(transformed) =
                with_native_render_guard(app, || native_markdown(service.as_ref(), &text, &context))
            {
                text = transformed;
            }
        }
    }
    (text, error)
}

/// Whether a finished assistant message needs the markdown-transform pass: a
/// JS markdown renderer or a native markdown transformer is registered. The
/// event loop uses this to decide whether the worker's shared
/// `AssistantDone` message must be cloned for in-place rewriting; the common
/// no-transformer build stores the shared `Arc` directly.
pub(crate) fn assistant_markdown_transform_needed(app: &App) -> bool {
    let js_registered = {
        let defs = app
            .renderer_defs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        renderer_registered(&defs, RendererKind::Markdown, "")
    };
    js_registered
        || native_renderer_service(app)
            .as_ref()
            .is_some_and(|service| service.markdown_transformer_count() > 0)
}

/// Transform the text blocks of a finished assistant message; transformer
/// failures surface as transcript notices (P2-10).
pub(crate) fn transform_assistant_markdown(
    app: &App,
    message: &mut pir_core::ai::types::AssistantMessage,
    entries: &mut Vec<ChatEntry>,
) {
    if !assistant_markdown_transform_needed(app) {
        return;
    }
    for block in &mut message.content {
        if let pir_core::ai::types::ContentBlock::Text(text_block) = block {
            let (transformed, error) =
                transform_markdown(app, &text_block.text, "assistant", false, None, None);
            if let Some(error) = error {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: error,
                });
            }
            text_block.text = transformed;
        }
    }
}

/// Per-call partial tool-render throttle.
///
/// A partial `ToolUpdate` is a STREAM snapshot: with a registered JS tool
/// renderer every one of them used to deep-copy the payload and run
/// `invoke_renderer_sync` (a mailbox spin plus up to the 2 s callback
/// deadline) synchronously on the TUI thread. The throttle keeps at most one
/// pending payload per call and lets a render through only when the call has
/// not rendered within [`TOOL_PARTIAL_RENDER_WINDOW`] (or the caller forces
/// one). Every transition carries the caller's `now`, so the state machine is
/// testable without sleeping on a wall clock; [`Self::note_rendered`] records
/// when a renderer call RETURNED, so the window measures render-to-render and
/// a slow renderer is never fired twice back to back.
#[doc(hidden)]
pub struct ToolRenderThrottle<T> {
    /// Minimum spacing between two renders of the same call.
    window: Duration,
    /// `call_id` → its slot. A slot lives from the call's first partial until
    /// the call's final update ([`Self::remove`]).
    calls: std::collections::HashMap<String, ToolRenderThrottleSlot<T>>,
}

struct ToolRenderThrottleSlot<T> {
    /// When the call's last render RETURNED; `None` until one ran (the first
    /// streamed snapshot always renders immediately).
    last_render_done: Option<Instant>,
    /// The newest payload that lost the race against the window.
    pending: Option<T>,
}

impl<T> ToolRenderThrottle<T> {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            calls: std::collections::HashMap::new(),
        }
    }

    /// Offer one partial payload.
    ///
    /// Returns `Some(payload)` when the caller must render it NOW — the
    /// call's first payload, one whose window elapsed, or `force` — and
    /// `None` when the payload was parked as the pending one (replacing any
    /// older parked payload: only the newest snapshot matters). A returned
    /// payload also clears the parked one: it is at least as fresh.
    pub fn submit(&mut self, call_id: &str, payload: T, now: Instant, force: bool) -> Option<T> {
        match self.calls.get_mut(call_id) {
            Some(slot) => {
                let due = slot
                    .last_render_done
                    .is_none_or(|last| now.saturating_duration_since(last) >= self.window);
                if force || due {
                    slot.pending = None;
                    Some(payload)
                } else {
                    slot.pending = Some(payload);
                    None
                }
            }
            None => {
                self.calls.insert(
                    call_id.to_string(),
                    ToolRenderThrottleSlot {
                        last_render_done: None,
                        pending: None,
                    },
                );
                Some(payload)
            }
        }
    }

    /// Every parked payload whose window closed at `now` (map order). The
    /// caller installs each one (re-checking its digest) and then records the
    /// result through [`Self::note_rendered`].
    pub fn take_due(&mut self, now: Instant) -> Vec<(String, T)> {
        self.take_due_limited(now, usize::MAX)
    }

    /// At most `max` parked payloads whose window closed at `now`.
    ///
    /// Same semantics as [`Self::take_due`] (the window gate, the payload is
    /// removed from its slot), but a flush that installs each payload through
    /// a renderer call (up to the 2 s callback deadline) MUST NOT pull every
    /// due call at once: up to 8 concurrent calls would freeze the TUI thread
    /// for ~16 s. The slots left behind stay `pending` with their old
    /// `last_render_done`, so they are still due — [`Self::next_due_in`]
    /// returns `Some(Duration::ZERO)` for them and the next loop iteration
    /// flushes again immediately.
    pub fn take_due_limited(&mut self, now: Instant, max: usize) -> Vec<(String, T)> {
        let mut due = Vec::new();
        if max == 0 {
            return due;
        }
        let window = self.window;
        for (call_id, slot) in &mut self.calls {
            if due.len() >= max {
                break;
            }
            if slot.pending.is_none() {
                continue;
            }
            let ready = slot
                .last_render_done
                .is_none_or(|last| now.saturating_duration_since(last) >= window);
            if ready {
                if let Some(payload) = slot.pending.take() {
                    due.push((call_id.clone(), payload));
                }
            }
        }
        due
    }

    /// Record that a render for `call_id` returned at `now` (called after the
    /// renderer's lines were installed — or proven identical — so the next
    /// window opens from the render's completion).
    pub fn note_rendered(&mut self, call_id: &str, now: Instant) {
        if let Some(slot) = self.calls.get_mut(call_id) {
            slot.last_render_done = Some(now);
        }
    }

    /// Drop the call's slot (its final update was installed, or its block is
    /// gone): no parked partial may survive into the settled block.
    pub fn remove(&mut self, call_id: &str) {
        self.calls.remove(call_id);
    }

    /// Drop every slot (aborted turn, transcript reset).
    pub fn clear(&mut self) {
        self.calls.clear();
    }

    /// How long until the earliest parked payload is due (`None` when nothing
    /// is parked). The event loop folds this into its wait deadline instead
    /// of waking at the frame cadence just to drain the throttle.
    pub fn next_due_in(&self, now: Instant) -> Option<Duration> {
        let mut earliest: Option<Duration> = None;
        for slot in self.calls.values() {
            if slot.pending.is_none() {
                continue;
            }
            let remaining = slot.last_render_done.map_or(Duration::ZERO, |last| {
                self.window
                    .saturating_sub(now.saturating_duration_since(last))
            });
            earliest = Some(earliest.map_or(remaining, |current| current.min(remaining)));
        }
        earliest
    }
}

pub(crate) fn tool_render_digest(app: &App, input: ToolRenderDigest<'_>) -> u64 {
    let ToolRenderDigest {
        tool_name,
        args,
        output,
        is_error,
        blocked,
        details,
        images,
        partial,
    } = input;
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    app.renderer_defs_generation.hash(&mut hasher);
    tool_name.hash(&mut hasher);
    hash_json_into(args, &mut hasher);
    output.hash(&mut hasher);
    is_error.hash(&mut hasher);
    blocked.hash(&mut hasher);
    details.is_some().hash(&mut hasher);
    if let Some(details) = details {
        hash_json_into(details, &mut hasher);
    }
    // Result images ride the block outside the renderer's lines; a changed
    // image set must not hit the renderer digest cache and keep stale rows.
    (images.as_ptr() as usize).hash(&mut hasher);
    images.len().hash(&mut hasher);
    for image in images {
        image.mime_type.hash(&mut hasher);
        image.data.len().hash(&mut hasher);
        // A short content fingerprint: the allocation address above is the
        // strong identity (the Vec cannot move while this update is built),
        // and the edges guard against an address being recycled.
        let bytes = image.data.as_bytes();
        bytes.get(..32).hash(&mut hasher);
        bytes
            .get(bytes.len().saturating_sub(32)..)
            .hash(&mut hasher);
    }
    // `partial` flips the pending phase on a same-payload update, so it is
    // part of the visible result even though the JS payload does not carry it.
    partial.hash(&mut hasher);
    app.tools_expanded.load(Ordering::SeqCst).hash(&mut hasher);
    app.core.columns().hash(&mut hasher);
    let native = native_renderer_service(app);
    native
        .as_ref()
        .map(|service| {
            (
                Arc::as_ptr(service) as *const () as usize,
                service.has(ServiceRendererKind::Tool, tool_name),
            )
        })
        .hash(&mut hasher);
    hasher.finish()
}

/// Feed one `serde_json::Value` into a hasher without an intermediate
/// serialized string. Walks the value with a depth cap instead of
/// `serde_json::to_writer`: a deeply nested MCP result/argument must not
/// recurse through the serializer (and its per-level generic frames) on the
/// render path.
///
/// `pub(crate)` for the worker bridge's rendered-vs-persisted tool-result
/// signature (the same no-serialization walk).
pub(crate) fn hash_json_into(value: &serde_json::Value, hasher: &mut impl std::hash::Hasher) {
    hash_json_at(value, hasher, 0);
}

fn hash_json_at(value: &serde_json::Value, hasher: &mut impl std::hash::Hasher, depth: usize) {
    use std::hash::Hash as _;
    if depth >= crate::messages::MAX_JSON_RENDER_DEPTH {
        // Stop recursion, but keep the container's shape/size AND one level of
        // children (keys + scalar values): a value rewritten below the cutoff
        // with a different child or scalar must not hash like the elided
        // original (the tool-result settle signature would then skip a real
        // rewrite). Deeper containers keep only type+size, which bounds the
        // work and the stack.
        match value {
            serde_json::Value::Array(items) => {
                0xFEu8.hash(hasher);
                items.len().hash(hasher);
                for item in items {
                    hash_json_shallow(item, hasher);
                }
            }
            serde_json::Value::Object(object) => {
                0xFDu8.hash(hasher);
                object.len().hash(hasher);
                for (key, item) in object {
                    key.hash(hasher);
                    hash_json_shallow(item, hasher);
                }
            }
            _ => 0xFFu8.hash(hasher),
        }
        return;
    }
    match value {
        serde_json::Value::Null => 0u8.hash(hasher),
        serde_json::Value::Bool(flag) => {
            1u8.hash(hasher);
            flag.hash(hasher);
        }
        serde_json::Value::Number(number) => {
            2u8.hash(hasher);
            number.to_string().hash(hasher);
        }
        serde_json::Value::String(text) => {
            3u8.hash(hasher);
            text.hash(hasher);
        }
        serde_json::Value::Array(items) => {
            4u8.hash(hasher);
            items.len().hash(hasher);
            for item in items {
                hash_json_at(item, hasher, depth + 1);
            }
        }
        serde_json::Value::Object(object) => {
            5u8.hash(hasher);
            object.len().hash(hasher);
            for (key, item) in object {
                key.hash(hasher);
                hash_json_at(item, hasher, depth + 1);
            }
        }
    }
}

/// One-level fingerprint used at the depth cutoff: scalars hash their value,
/// containers hash only their type and size (never their children, so the
/// stack and work stay bounded).
fn hash_json_shallow(value: &serde_json::Value, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash as _;
    match value {
        serde_json::Value::Null => 0u8.hash(hasher),
        serde_json::Value::Bool(flag) => {
            1u8.hash(hasher);
            flag.hash(hasher);
        }
        serde_json::Value::Number(number) => {
            2u8.hash(hasher);
            number.to_string().hash(hasher);
        }
        serde_json::Value::String(text) => {
            3u8.hash(hasher);
            text.hash(hasher);
        }
        serde_json::Value::Array(items) => {
            4u8.hash(hasher);
            items.len().hash(hasher);
        }
        serde_json::Value::Object(object) => {
            5u8.hash(hasher);
            object.len().hash(hasher);
        }
    }
}

/// Render one tool-update transcript entry: a registered tool renderer's
/// lines win; failures/absences degrade to the default tool block. Renderer
/// failures surface as transcript warnings (P2-10: never stderr mid-frame).
// Batch 5 added the `details` field — mirrors upstream
// `rebuildToolRenderComponent`'s wide payload.
pub(crate) fn render_tool_entry(
    app: &App,
    payload: ToolRenderPayload,
    entries: &mut Vec<ChatEntry>,
) -> ChatEntry {
    let width = app.core.columns();
    let expanded = app.tools_expanded.load(Ordering::SeqCst);
    render_tool_entry_shared(app, payload, width, expanded, entries)
}

/// [`render_tool_entry`] over shared payloads and an EXPLICIT render key
/// (`width` / `expanded`), so the stale-output pass can rebuild a block for the
/// new inputs without re-cloning its arguments or output.
fn render_tool_entry_shared(
    app: &App,
    payload: ToolRenderPayload,
    width: usize,
    expanded: bool,
    entries: &mut Vec<ChatEntry>,
) -> ChatEntry {
    let ToolRenderPayload {
        call_id,
        tool_name,
        args,
        output,
        is_error,
        blocked,
        details,
        images,
        pending,
    } = payload;
    let image_lines = Arc::new(crate::messages::tool_image_lines(images.as_ref(), width));
    let default_entry = || ChatEntry::ToolExecution {
        call_id: call_id.clone(),
        tool_name: tool_name.clone(),
        args: Arc::clone(&args),
        output: Arc::clone(&output),
        is_error,
        blocked,
        duration_ms: None,
        pending: false,
        details: details.clone(),
        started_at: None,
        preview: None,
        images: Arc::clone(&images),
    };
    // Provenance stamped on every renderer block: the render inputs the cached
    // lines answer, so the loop can invalidate (and re-render) on a width /
    // palette / expansion move (`RawToolRender::matches`). `shell` is the
    // upstream `renderShell` choice the handling face returned; `pending` is
    // the partial-update phase the default shell paints with.
    let provenance = |shell: Option<crate::renderers::ToolRenderShell>| {
        crate::app::RawRender::Tool(crate::app::RawToolRender {
            call_id: call_id.clone(),
            tool_name: tool_name.clone(),
            args: Arc::clone(&args),
            output: Arc::clone(&output),
            is_error,
            blocked,
            details: details.clone(),
            expanded,
            width,
            theme_generation: crate::theme::Theme::generation(),
            shell,
            pending,
            images: Arc::clone(&images),
            image_lines: Arc::clone(&image_lines),
        })
    };
    let js_registered = {
        let defs = app
            .renderer_defs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        renderer_registered(&defs, RendererKind::Tool, &tool_name)
    };
    // JS chain first (its load order), then the native resolvers (per-tool
    // registration order, then fallbacks), then the built-in block.
    if js_registered {
        if let Some(invoker) = app.renderer.as_ref() {
            let request = RendererRequest {
                kind: RendererKind::Tool,
                key: tool_name.clone(),
                payload: serde_json::json!({
                    "toolName": tool_name.clone(),
                    "args": args.as_ref(),
                    "output": output.as_ref(),
                    "isError": is_error,
                }),
                options: serde_json::json!({
                    "expanded": expanded,
                    "width": width,
                }),
            };
            match invoker.invoke_with_shell(&request) {
                Ok(result) => match result.outcome.lines {
                    Some(lines) if !result.outcome.is_unhandled() => {
                        return ChatEntry::Raw {
                            call_id: call_id.clone(),
                            lines,
                            render: Some(provenance(result.shell)),
                        };
                    }
                    // Unhandled by every JS resolver: fall through to native.
                    _ => {}
                },
                Err(error) => {
                    entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Warning,
                        text: format!("tool renderer for {tool_name} failed: {error}"),
                    });
                    return default_entry();
                }
            }
        }
    }
    if let Some(service) = native_renderer_service(app) {
        // `native_tool_outcome` checks `has` itself; check first so a service
        // bound without a tool renderer (the common plugin-host build) does
        // not build the whole result JSON for nothing.
        if service.has(ServiceRendererKind::Tool, &tool_name) {
            // The native request carries the same call data as the JS payload;
            // `result` stays the tool output/details pair both faces consume.
            let result = serde_json::json!({
                "output": output.as_ref(),
                "details": details.as_deref(),
            });
            let request = ToolRenderRequest {
                tool_name: &tool_name,
                args: args.as_ref(),
                result: &result,
                is_error,
                width,
            };
            if let Some(outcome) =
                with_native_render_guard(app, || native_tool_outcome(service.as_ref(), &request))
            {
                if let Some(lines) = outcome.outcome.lines {
                    return ChatEntry::Raw {
                        call_id: call_id.clone(),
                        lines,
                        render: Some(provenance(outcome.shell)),
                    };
                }
            }
        }
    }
    default_entry()
}

/// The transcript index of the call's live block when that block already shows
/// exactly `digest`; `None` when the extension renderer must run.
///
/// The cached digest is valid only for the block it was rendered into
/// (`(index, digest)`), so a call id the provider REUSED — for which
/// [`upsert_pending_tool_entry`] appended a new pending card — never hits the
/// fast path on the earlier block's digest: the final update renders and
/// settles the new card. The same-block case (stream snapshots of one call)
/// still hits.
#[doc(hidden)]
pub fn unchanged_tool_block(
    entries: &[ChatEntry],
    tool_entries: &std::collections::HashMap<String, usize>,
    tool_render_digests: &ToolRenderDigests,
    call_id: &str,
    digest: u64,
) -> Option<usize> {
    let index = locate_tool_entry(entries, tool_entries, call_id)?;
    (tool_render_digests.get(call_id).copied() == Some((index, digest))).then_some(index)
}

/// The arguments one tool-update payload must render with.
///
/// A background completion arrives as the `{"background": true}` marker (the
/// worker's session-event bridge, `input_batch.rs`): it carries no arguments
/// of its own, so the call's current block keeps its real streamed arguments —
/// both for the extension renderer request and for the Raw provenance the
/// block stores. Every other payload passes through untouched.
#[doc(hidden)]
pub fn tool_update_display_args(
    entries: &[ChatEntry],
    tool_entries: &std::collections::HashMap<String, usize>,
    call_id: Option<&str>,
    args: &serde_json::Value,
) -> serde_json::Value {
    if !is_background_completion_marker(args) {
        return args.clone();
    }
    let previous = call_id
        .and_then(|id| locate_tool_entry(entries, tool_entries, id))
        .and_then(|index| match entries.get(index) {
            Some(ChatEntry::ToolExecution { args, .. }) => Some(args.as_ref()),
            Some(ChatEntry::Raw {
                render: Some(crate::app::RawRender::Tool(tool)),
                ..
            }) => Some(tool.args.as_ref()),
            _ => None,
        });
    previous.cloned().unwrap_or_else(|| args.clone())
}

/// Install one rendered tool entry for `call_id`: replace the call's live
/// block in place (upstream `pendingTools` lookup by `toolCallId`, carrying
/// the live state across), or append it. A rendered [`ChatEntry::Raw`] result
/// records `digest` against the index it now occupies.
///
/// Returns the index the entry was installed at, so the caller publishes the
/// change and marks the frame dirty (the digest gate lives in
/// [`install_tool_render`], before the renderer runs).
#[doc(hidden)]
pub fn install_rendered_tool_entry(
    entries: &mut Vec<ChatEntry>,
    tool_entries: &mut std::collections::HashMap<String, usize>,
    tool_render_digests: &mut ToolRenderDigests,
    call_id: Option<String>,
    mut entry: ChatEntry,
    digest: Option<u64>,
    partial: bool,
) -> usize {
    // Cache only a rendered RESULT (see the digest-gate note on
    // `install_tool_render`): a fallback or warning entry leaves the cache
    // alone so its notice is not silently suppressed on identical updates.
    let rendered = matches!(&entry, ChatEntry::Raw { .. });
    match call_id.as_ref().and_then(|id| {
        locate_tool_entry(entries, tool_entries, id).map(|index| (id.clone(), index))
    }) {
        Some((id, index)) => {
            if let (
                ChatEntry::ToolExecution {
                    args: previous_args,
                    duration_ms: previous,
                    started_at: previous_started,
                    preview: previous_preview,
                    details: previous_details,
                    pending: previous_pending,
                    is_error: previous_error,
                    ..
                },
                ChatEntry::ToolExecution {
                    args: next_args,
                    duration_ms: next,
                    started_at: next_started,
                    preview: next_preview,
                    details: next_details,
                    pending: next_pending,
                    is_error: next_error,
                    ..
                },
            ) = (&entries[index], &mut entry)
            {
                if next.is_none() {
                    *next = *previous;
                }
                // A background completion arrives as the `{"background": true}`
                // marker (the worker's session-event bridge): it carries no
                // arguments of its own, so the block keeps the call's real
                // streamed arguments. No other producer emits that exact
                // object — the scheduler STRIPS the `background` key before
                // any tool sees its arguments — so this cannot change
                // foreground rendering.
                if is_background_completion_marker(next_args) {
                    *next_args = previous_args.clone();
                }
                *next_started = *previous_started;
                *next_preview = previous_preview.clone();
                if next_details.is_none() {
                    *next_details = previous_details.clone();
                }
                if partial {
                    *next_pending = *previous_pending;
                    *next_error = *previous_error;
                }
            }
            entries[index] = entry;
            if rendered {
                if let Some(digest) = digest {
                    tool_render_digests.insert(id.clone(), (index, digest));
                }
            }
            tool_entries.insert(id, index);
            index
        }
        None => {
            entries.push(entry);
            let index = entries.len() - 1;
            if rendered {
                if let (Some(id), Some(digest)) = (call_id, digest) {
                    tool_render_digests.insert(id, (index, digest));
                }
            }
            index
        }
    }
}

/// Render one tool update through the extension renderer chain and install the
/// result in the transcript — the shared body of the immediate `ToolUpdate`
/// path and the throttled flush (`flush_tool_renders` in the event loop).
///
/// A background completion's `{"background": true}` marker is replaced by the
/// block's real arguments BEFORE the digest / renderer / provenance see them
/// ([`tool_update_display_args`]), so a JS tool renderer paints the real
/// command instead of the marker.
///
/// The digest gate runs before the renderer: a repeated update whose renderer
/// inputs match the block already on screen cannot change its lines, so the
/// renderer is never invoked (the JS bridge deep-copies the payload and can
/// spin up to 2 s on this thread). The cache records the block INDEX with the
/// digest, so a digest left behind by an earlier block of a REUSED call id
/// never answers for the new pending card ([`unchanged_tool_block`]); a
/// fallback or warning path leaves the cache alone so its notice is not
/// silently suppressed on identical updates.
///
/// When the call already has a live block the new entry REPLACES it in place
/// (upstream `pendingTools` lookup by `toolCallId`); otherwise it is appended.
/// The replacement carries the live state across: the duration recorded at
/// `tool_execution_end`, the start clock, the edit preview, the details, the
/// real arguments behind a background-completion marker and — on a partial
/// snapshot — the pending/error phase itself.
///
/// Returns whether the transcript changed (`false`: the digest gate kept the
/// existing block).
pub(crate) fn install_tool_render(
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    tool_entries: &mut std::collections::HashMap<String, usize>,
    tool_render_digests: &mut ToolRenderDigests,
    payload: ToolRenderPayload,
) -> bool {
    let ToolRenderPayload {
        call_id,
        tool_name,
        args,
        output,
        is_error,
        blocked,
        details,
        images,
        pending,
    } = payload;
    let partial = pending;
    // A background completion carries only the marker: keep the block's real
    // arguments so the extension renderer (and the Raw provenance it hands
    // back) paints the actual command/input, exactly like the no-renderer
    // `ToolExecution` path keeps them below.
    let args = if is_background_completion_marker(&args) {
        Arc::new(tool_update_display_args(
            entries,
            tool_entries,
            call_id.as_deref(),
            args.as_ref(),
        ))
    } else {
        args
    };
    let js_renderer = app.renderer.is_some() && {
        let defs = app
            .renderer_defs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        renderer_registered(&defs, RendererKind::Tool, &tool_name)
    };
    let render_digest = js_renderer.then(|| {
        tool_render_digest(
            app,
            ToolRenderDigest {
                tool_name: &tool_name,
                args: args.as_ref(),
                output: output.as_ref(),
                is_error,
                blocked,
                details: details.as_deref(),
                images: images.as_slice(),
                partial,
            },
        )
    });
    if let (Some(id), Some(digest)) = (&call_id, render_digest) {
        if let Some(index) =
            unchanged_tool_block(entries, tool_entries, tool_render_digests, id, digest)
        {
            // Same renderer inputs as the block already shows: keep it (all
            // renderer-visible fields — args/output/details/is_error/pending
            // phase — are covered by the digest).
            tool_entries.insert(id.clone(), index);
            return false;
        }
    }
    let entry = render_tool_entry(
        app,
        ToolRenderPayload {
            call_id: call_id.clone(),
            tool_name,
            args,
            output,
            is_error,
            blocked,
            details,
            images,
            pending,
        },
        entries,
    );
    let index = install_rendered_tool_entry(
        entries,
        tool_entries,
        tool_render_digests,
        call_id,
        entry,
        render_digest,
        partial,
    );
    app.note_entry_changed(index);
    true
}

/// First transcript index this frame's stale-Raw pass must validate: the
/// LOWEST entry the chat container can have materialized.
///
/// Once a window has been planned, `window_start` IS the band top: both the
/// windowed sync and the regular main-screen tail install their slice as
/// `entries[window_start..]`. A settled band that legitimately starts at
/// entry 0 (the user is at the top of history, or a search reveal holds the
/// band there) must still be validated from 0, so a planned origin is always
/// trusted.
///
/// Before the first plan (or after a reset) the origin is still `0` while the
/// planner will materialize a bounded TAIL, and walking a 100k-entry
/// transcript from entry 0 would re-run the renderer for every stale block in
/// it. `following` is the view's follow state and `window_following` the
/// window's last planned state: a never-planned window (`window_following ==
/// false`) on a following view — and regular mode, which always plans the
/// regular tail — will materialize at most [`TRANSCRIPT_WINDOW_MAX_ENTRIES`]
/// entries, and the planner's hysteresis keeps a previous origin for at most
/// one further window, so `total - 2 * MAX` is a safe floor (it saturates to
/// 0 for transcripts under two windows, which are materialized whole).
#[doc(hidden)]
pub fn raw_stale_band_floor(
    total: usize,
    window_start: usize,
    windowed: bool,
    following: bool,
    window_following: bool,
) -> usize {
    let current = window_start.min(total);
    if current > 0 || total <= TRANSCRIPT_WINDOW_MAX_ENTRIES {
        return current;
    }
    // A windowed band planned as SCROLLED materializes from entry 0 upward,
    // so its whole prefix is on screen; so does a window planned as following
    // while a hold (the search reveal) kept its top at entry 0. Only a
    // never-planned (or reset) window on a following view is still going to
    // plan a tail.
    let plans_a_tail = if windowed {
        !window_following && following
    } else {
        // Regular mode always plans the bounded regular tail.
        true
    };
    if plans_a_tail {
        total.saturating_sub(2 * TRANSCRIPT_WINDOW_MAX_ENTRIES)
    } else {
        0
    }
}

/// Re-render every [`ChatEntry::Raw`] block IN THE MATERIALIZED BAND whose
/// cached renderer output no longer answers this frame's render inputs
/// (width / palette generation / Ctrl+O expansion), so a resize, a live
/// `setTheme` or a tool-expand toggle restyles extension tool output instead
/// of leaving bytes built for the old inputs on screen.
///
/// The walk starts at `band_start` (see [`raw_stale_band_floor`]) and never
/// leaves the band: blocks above it are not on screen, their provenance
/// travels with them, and the caller re-runs this pass whenever the band
/// origin moves — so a Raw rendered under the old inputs is rebuilt exactly
/// when the window materializes it again (scroll back, page load, search
/// reveal). Walking the WHOLE resident transcript here used to invoke the
/// extension renderer (up to its 2 s callback deadline) synchronously, once
/// per stale tool block, on every resize / theme move: a 100k-entry session
/// with thousands of tool calls stalled the UI for minutes.
///
/// Returns the inclusive-exclusive index range of the rebuilt entries (the
/// caller publishes that exact delta and marks the frame dirty).
/// A block whose re-render now yields a plain [`ChatEntry::ToolExecution`]
/// (the resolver went away, or answered "unhandled" for the new inputs) is
/// replaced with it — the default block is exactly what a fresh render would
/// produce. Blocks without [`crate::app::RawToolRender`] provenance (image
/// previews, the custom-entry JSON fallback) are never touched: they were not
/// renderer output and have no inputs to re-render.
///
/// `band_moved` carries the caller's "the window origin moved since the last
/// pass" bit: the input triple is compared here (one lock + compare on a
/// steady frame), and either signal admits the band walk. The walk itself is
/// bounded by the band, so a settled pass costs provenance compares, never
/// renderer calls.
pub(crate) fn rerender_stale_raw_entries(
    app: &App,
    entries: &mut Vec<ChatEntry>,
    band_start: usize,
    band_moved: bool,
) -> Option<(usize, usize)> {
    let width = app.core.columns();
    let expanded = app.tools_expanded.load(Ordering::SeqCst);
    let epoch = (width, crate::theme::Theme::generation(), expanded);
    let inputs_moved = {
        let mut seen = app
            .raw_render_epoch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen.as_ref() == Some(&epoch) {
            false
        } else {
            *seen = Some(epoch);
            true
        }
    };
    if !inputs_moved && !band_moved {
        return None;
    }
    let mut warnings: Vec<ChatEntry> = Vec::new();
    let changed = rerender_stale_raw_in_band(
        entries,
        band_start,
        width,
        epoch.1,
        expanded,
        |provenance, call_id, lines| match provenance {
            crate::app::RawRender::Tool(tool) => render_tool_entry_shared(
                app,
                ToolRenderPayload {
                    call_id: call_id.map(str::to_string),
                    tool_name: tool.tool_name.clone(),
                    args: Arc::clone(&tool.args),
                    output: Arc::clone(&tool.output),
                    is_error: tool.is_error,
                    blocked: tool.blocked,
                    details: tool.details.clone(),
                    images: Arc::clone(&tool.images),
                    pending: tool.pending,
                },
                width,
                expanded,
                &mut warnings,
            ),
            crate::app::RawRender::Custom(custom) => {
                // Keep the cached lines on screen while the renderer re-runs
                // off-thread; the result installs through the worker event.
                request_custom_entry_render(
                    app,
                    Arc::clone(&custom.payload),
                    width,
                    expanded,
                    custom.is_message,
                    Some(lines.to_vec()),
                )
            }
        },
    );
    // Renderer failures surface as transcript warnings, exactly like the live
    // path (P2-10: never stderr mid-frame).
    if !warnings.is_empty() {
        entries.extend(warnings);
    }
    changed
}

/// [`rerender_stale_raw_entries`]'s pure walk: re-render every
/// renderer-produced [`ChatEntry::Raw`] at or after `band_start` whose cached
/// lines do not answer `(width, theme_generation, expanded)`, in transcript
/// order and EXACTLY ONCE per block (the returned entry replaces it at the
/// same index, so a tool block keeps its `call_id` and position).
///
/// `render` receives the block's provenance, its entry-level `call_id` (the
/// live render path stamps both from the same source) and its currently
/// cached lines (a custom block keeps them on screen until the async result
/// lands). Returns the inclusive-exclusive range of rebuilt entries, `None`
/// when the band holds no stale block.
#[doc(hidden)]
pub fn rerender_stale_raw_in_band(
    entries: &mut [ChatEntry],
    band_start: usize,
    width: usize,
    theme_generation: u64,
    expanded: bool,
    mut render: impl FnMut(&crate::app::RawRender, Option<&str>, &[String]) -> ChatEntry,
) -> Option<(usize, usize)> {
    let start = band_start.min(entries.len());
    let mut changed: Option<(usize, usize)> = None;
    for (index, entry) in entries.iter_mut().enumerate().skip(start) {
        let ChatEntry::Raw {
            call_id,
            lines,
            render: Some(provenance),
        } = entry
        else {
            continue;
        };
        if provenance.answers(width, theme_generation, expanded) {
            continue;
        }
        let replacement = render(provenance, call_id.as_deref(), lines);
        *entry = replacement;
        changed = Some(match changed {
            Some((first, _)) => (first, index + 1),
            None => (index, index + 1),
        });
    }
    changed
}

/// Locate the live tool block for `call_id` (upstream `pendingTools.get`).
/// The cached slot is validated against the entry before use; a stale slot
/// (transcript reset, renumbering) falls back to a scan and reports a miss
/// when no entry carries the id.
pub(crate) fn locate_tool_entry(
    entries: &[ChatEntry],
    tool_entries: &std::collections::HashMap<String, usize>,
    call_id: &str,
) -> Option<usize> {
    if let Some(&index) = tool_entries.get(call_id) {
        if let Some(
            ChatEntry::ToolExecution {
                call_id: Some(id), ..
            }
            | ChatEntry::Raw {
                call_id: Some(id), ..
            },
        ) = entries.get(index)
        {
            if id.as_str() == call_id {
                return Some(index);
            }
        }
    }
    entries.iter().position(|entry| {
        matches!(entry,
            ChatEntry::ToolExecution { call_id: Some(id), .. }
            | ChatEntry::Raw { call_id: Some(id), .. }
                if id.as_str() == call_id)
    })
}

/// Create the pending tool block for a call, or update its arguments in
/// place (upstream `pendingTools.set` / `ToolExecutionComponent.updateArgs`).
///
/// Second line of the streamed-argument dedup: an update carrying the
/// arguments already on the block is a no-op (no `Arc` replacement, no
/// `note_entry_changed`). `toolcall_start`/`toolcall_end`/
/// `tool_execution_start` can all re-send the same snapshot, and re-dirtying
/// the entry for an identical payload only re-renders it.
#[doc(hidden)]
pub fn upsert_pending_tool_entry(
    entries: &mut Vec<ChatEntry>,
    tool_entries: &mut std::collections::HashMap<String, usize>,
    call_id: &str,
    tool_name: &str,
    args: Option<serde_json::Value>,
) -> Option<usize> {
    // A provider can reuse a call id across turns (index-derived ids). Only
    // a still-pending block may be updated in place: a settled/Raw block with
    // the same id belongs to an earlier call, so this call appends a new card
    // instead of overwriting history.
    let reusable = locate_tool_entry(entries, tool_entries, call_id).filter(|&index| match entries
        .get(index)
    {
        Some(ChatEntry::ToolExecution { pending: true, .. }) => true,
        Some(ChatEntry::Raw {
            render: Some(crate::app::RawRender::Tool(tool)),
            ..
        }) => tool.pending,
        _ => false,
    });
    if let Some(index) = reusable {
        let mut changed = false;
        if let Some(args) = args {
            if let Some(ChatEntry::ToolExecution { args: current, .. }) = entries.get_mut(index) {
                if **current != args {
                    *current = Arc::new(args);
                    changed = true;
                }
            }
        }
        tool_entries.insert(call_id.to_string(), index);
        return changed.then_some(index);
    }
    entries.push(ChatEntry::ToolExecution {
        call_id: Some(call_id.to_string()),
        tool_name: tool_name.to_string(),
        args: Arc::new(args.unwrap_or(serde_json::Value::Null)),
        output: Arc::from(""),
        is_error: false,
        blocked: false,
        duration_ms: None,
        pending: true,
        details: None,
        started_at: Some(std::time::Instant::now()),
        preview: None,
        images: Arc::new(Vec::new()),
    });
    tool_entries.insert(call_id.to_string(), entries.len() - 1);
    None
}

/// Spawn the off-thread edit-preview computation (upstream `computeEditsDiff`
/// scheduling in `renderCall`): reads the target file, applies the edits in
/// memory and sends the display diff back as [`WorkerEvent::ToolPreviewReady`].
pub(crate) fn spawn_edit_preview(
    events: WorkerEventSender,
    call_id: String,
    input: crate::messages::EditPreviewInput,
) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let spawned = std::thread::Builder::new()
        .name("pir-edit-preview".to_owned())
        .spawn(move || {
            let result =
                pir_core::coding_agent::tools::compute_edits_diff(&input.path, &input.edits, &cwd);
            let _ = events.send(WorkerEvent::ToolPreviewReady {
                call_id,
                args_key: input.args_key,
                result,
            });
        });
    if spawned.is_err() {
        // Non-fatal: the block renders without a preview (pending bg).
    }
}

/// Tool calls carried by a finalized assistant message.
pub(crate) fn tool_calls_of(
    message: &pir_core::ai::types::AssistantMessage,
) -> Vec<&pir_core::ai::types::ToolCall> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            pir_core::ai::types::ContentBlock::ToolCall(call) => Some(call),
            _ => None,
        })
        .collect()
}

/// The model-issued arguments as a JSON object (strict schemas make this the
/// same shape the extension `tool_execution_start` payload carries).
pub(crate) fn tool_args_json(call: &pir_core::ai::types::ToolCall) -> serde_json::Value {
    serde_json::to_value(&call.arguments).unwrap_or(serde_json::Value::Null)
}

/// Resolve the live arguments for one `toolcall_delta` chunk (pure;
/// regression-tested).
///
/// `raw_buffer` accumulates the raw JSON fragments. Every in-tree adapter
/// mirrors its parsed in-flight arguments into `call.arguments` on each delta
/// (anthropic/openai/bedrock/mistral/pi_messages/openai_responses/google), so
/// a non-empty snapshot is authoritative and the accumulated buffer must NOT
/// be repaired and parsed again — that was O(accumulated args) per delta. The
/// raw-buffer parse stays for adapters that leave the block empty (detected
/// per call, so a mirroring adapter and a raw-only one can stream at once).
///
/// Returns the object to display, or `None` when no JSON object can be
/// produced yet (the caller keeps the pending block's previous args).
pub fn streamed_tool_call_args(
    call: &pir_core::ai::types::ToolCall,
    delta: &str,
    raw_buffer: &mut String,
) -> Option<serde_json::Value> {
    streamed_tool_call_args_changed(call, delta, raw_buffer, None)
}

/// [`streamed_tool_call_args`] deduplicated against the snapshot already
/// delivered for this call (`delivered`: the arguments last sent for the call
/// on this stream).
///
/// The delta is ALWAYS appended to `raw_buffer` — a length-truncated stream
/// executes the call without a `toolcall_end`, and the raw buffer is that
/// path's only argument source — but a mirrored snapshot equal to the last
/// delivery is not serialized again. Adapters refresh the mirror at a bounded
/// cadence (first fragment, root-container close, then every 8 KiB; the OpenAI
/// Completions parser applies incremental changes), so most deltas arrive with
/// the previous snapshot: `to_value`ing the whole accumulated map for each of
/// them was O(accumulated args) per delta of pure waste.
///
/// The comparison is structural and allocation-free. `partial` is an
/// `Arc<AssistantMessage>` handed out by `Arc::make_mut`-based accumulators,
/// but holding the previous handle here to compare pointers would make every
/// later provider mutation copy the whole accumulated message on write (the
/// parsers pin "no per-delta copies", and the TUI would break that for the
/// whole stream), so this path pays an O(args) value comparison per delta
/// instead — still far cheaper than a serialize + clone + channel send.
pub fn streamed_tool_call_args_changed(
    call: &pir_core::ai::types::ToolCall,
    delta: &str,
    raw_buffer: &mut String,
    delivered: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    raw_buffer.push_str(delta);
    if call.arguments.is_empty() {
        // Adapter without a mirrored snapshot: the accumulated buffer is the
        // argument source, so it still parses per delta (the live block
        // follows the stream); an unchanged parse is not re-delivered.
        let parsed = pir_core::ai::api::openai_responses::shared::parse_partial_json(raw_buffer);
        return (parsed.is_object() && delivered != Some(&parsed)).then_some(parsed);
    }
    if delivered.is_some_and(|delivered| json_object_matches_arguments(delivered, &call.arguments))
    {
        // The mirror did not move since the last delivery: nothing to
        // serialize, cache, or send. The delta stays in `raw_buffer` above.
        return None;
    }
    let parsed = tool_args_json(call);
    parsed.is_object().then_some(parsed)
}

/// Whether `delivered` (a JSON object) equals the call's in-flight arguments.
/// Reads the delivered map and looks each key up in the mirrored map: no
/// `to_value`, no allocation.
fn json_object_matches_arguments(
    delivered: &serde_json::Value,
    arguments: &std::collections::BTreeMap<String, serde_json::Value>,
) -> bool {
    let Some(delivered) = delivered.as_object() else {
        return false;
    };
    delivered.len() == arguments.len()
        && delivered
            .iter()
            .all(|(key, value)| arguments.get(key) == Some(value))
}

/// call_id → model-issued arguments for every assistant tool call of a run
/// (upstream keeps them on the finalized call; the AgentEnd event carries
/// them inside the run's new messages).
pub(crate) fn tool_args_from_run(
    messages: &[pir_core::ai::types::Message],
) -> std::collections::HashMap<String, serde_json::Value> {
    let mut map = std::collections::HashMap::new();
    for message in messages {
        if let pir_core::ai::types::Message::Assistant(assistant) = message {
            for call in tool_calls_of(assistant) {
                map.insert(call.id.clone(), tool_args_json(call));
            }
        }
    }
    map
}

/// The image content blocks of a finalized tool result (upstream
/// `result.content.filter(c => c.type === "image")`).
pub(crate) fn tool_images_from_blocks(
    blocks: &[pir_core::ai::types::ContentBlock],
) -> Vec<pir_core::ai::types::ImageContent> {
    blocks
        .iter()
        .filter_map(|block| match block {
            pir_core::ai::types::ContentBlock::Image(image) => Some(image.clone()),
            _ => None,
        })
        .collect()
}

/// The image content blocks of a JSON tool result (`tool_execution_end`'s
/// `content` array), for the paths that carry the raw event payload instead
/// of the typed message.
pub(crate) fn tool_images_from_json(
    content: Option<&serde_json::Value>,
) -> Vec<pir_core::ai::types::ImageContent> {
    let Some(blocks) = content.and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter(|block| {
            block
                .get("type")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|kind| kind == "image")
        })
        .filter_map(|block| {
            let data = block.get("data").and_then(serde_json::Value::as_str)?;
            let mime_type = block
                .get("mimeType")
                .or_else(|| block.get("mime_type"))
                .and_then(serde_json::Value::as_str)?;
            Some(pir_core::ai::types::ImageContent {
                data: data.to_string(),
                mime_type: mime_type.to_string(),
            })
        })
        .collect()
}

/// Render one custom entry / custom message. The two kinds split the way
/// upstream does: `appendEntry` produces a display-only `CustomEntry`
/// (entryRenderers, interactive-mode.ts:3847), `sendMessage` produces a
/// `CustomMessageEntry` that feeds the LLM context (messageRenderers,
/// interactive-mode.ts:3891) — both matched by customType. A native renderer
/// wins at the same key (registration order at the service), then the JS
/// first-extension-in-load-order registration, then the default rendering.
/// `is_message` records which API produced the payload (carried on
/// [`WorkerEvent::CustomEntry`]); the default rendering is a labeled JSON dump
/// (renderer failures degrade to the default with a warning line).
pub(crate) fn render_custom_entry(
    app: &App,
    payload: serde_json::Value,
    is_message: bool,
) -> ChatEntry {
    let width = app.core.columns();
    let expanded = app.tools_expanded.load(Ordering::SeqCst);
    request_custom_entry_render(app, Arc::new(payload), width, expanded, is_message, None)
}

/// The built-in custom-entry rendering (labeled JSON dump). Used as the
/// initial paint while an async renderer runs, and as the failure body.
fn custom_entry_default_lines(custom_type: &str, payload: &serde_json::Value) -> Vec<String> {
    let mut lines = vec![with_theme(|theme| {
        theme.fg(
            crate::theme::ThemeColor::CustomMessageLabel,
            &format!("[{custom_type}]"),
        )
    })];
    let pretty = serde_json::to_string_pretty(payload).unwrap_or_default();
    for line in pretty.lines().take(200) {
        lines.push(line.to_string());
    }
    lines
}

/// Build one custom message/entry and hand its renderer invocation to the
/// custom render worker. The entry is painted IMMEDIATELY with the cached
/// lines (a width/theme re-render) or the built-in default (a fresh entry);
/// the renderer never runs on the loop thread.
///
/// The scheduler key is the payload allocation identity, which the entry's
/// provenance keeps alive (`Arc`), and the request token makes the result
/// latest-wins across width/theme/expansion moves.
fn request_custom_entry_render(
    app: &App,
    payload: Arc<serde_json::Value>,
    width: usize,
    expanded: bool,
    is_message: bool,
    cached: Option<Vec<String>>,
) -> ChatEntry {
    let custom_type = payload
        .get("customType")
        .or_else(|| payload.get("type"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("custom")
        .to_string();
    let kind = if is_message {
        RendererKind::Message
    } else {
        RendererKind::Entry
    };
    let native_registered = native_renderer_service(app)
        .is_some_and(|service| service.has(ServiceRendererKind::from(kind), &custom_type));
    let js_registered = app.renderer.is_some() && {
        let defs = app
            .renderer_defs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        renderer_registered(&defs, kind, &custom_type)
    };
    let initial_lines =
        cached.unwrap_or_else(|| custom_entry_default_lines(&custom_type, payload.as_ref()));
    if !native_registered && !js_registered {
        return ChatEntry::Raw {
            call_id: None,
            lines: initial_lines,
            render: None,
        };
    }
    let generation = crate::theme::Theme::generation();
    let key = Arc::as_ptr(&payload) as u64;
    app.custom_renders.note_dirty(&key);
    let signal = app.custom_renders.signal(&key);
    app.custom_renders.request(
        key,
        kind,
        RenderInputs::entry(width, generation, expanded),
        signal,
        Some(Arc::clone(&payload)),
    );
    ChatEntry::Raw {
        call_id: None,
        lines: initial_lines,
        render: Some(crate::app::RawRender::Custom(crate::app::RawCustomRender {
            payload,
            custom_type,
            is_message,
            expanded,
            width,
            theme_generation: generation,
        })),
    }
}

/// Apply one off-thread custom-entry render result to the entry that owns
/// `entry_key`.
///
/// `indices` is the caller's `entry_key -> position in entries` cache. It
/// exists because a theme or width change re-renders EVERY custom entry, and
/// an uncached `position()` per result made that O(K*N) over the transcript.
/// The cached slot is reused only after it validates against the entry's
/// CURRENT payload identity; a miss (absent slot, or the entry moved/replaced)
/// drops the slot and pays for exactly one full scan, which then repopulates
/// the cache. A caller that shifts the entry list (older-page prepend) or
/// swaps transcripts must clear the map before the next result lands.
#[doc(hidden)]
pub fn apply_custom_render_result(
    scheduler: &RenderScheduler<u64>,
    entries: &mut Vec<ChatEntry>,
    indices: &mut std::collections::HashMap<u64, usize>,
    result: CustomRenderResult,
    entry_delta: &mut EntryDelta,
    transcript_epoch: &AtomicU64,
) -> bool {
    let CustomRenderResult {
        entry_key,
        token,
        inputs,
        outcome,
    } = result;
    // Same stale-palette guard as the factory path.
    if inputs.theme_generation != crate::theme::Theme::generation() {
        return false;
    }
    if !scheduler.accept(&entry_key, token, inputs) {
        return false;
    }
    // The key is the payload allocation identity, so the cached slot is valid
    // only while the entry at that position still carries this exact payload
    // pointer.
    let owns_key = |entries: &[ChatEntry], index: usize| {
        matches!(
            entries.get(index),
            Some(ChatEntry::Raw {
                render: Some(crate::app::RawRender::Custom(custom)),
                ..
            }) if Arc::as_ptr(&custom.payload) as u64 == entry_key
        )
    };
    let cached = indices
        .get(&entry_key)
        .copied()
        .filter(|&index| owns_key(entries, index));
    let index = match cached {
        Some(index) => index,
        None => {
            // Absent or stale slot (the entry moved with a prepend the caller
            // did not announce, or was replaced): drop it and rescan once.
            indices.remove(&entry_key);
            let found = (0..entries.len()).find(|&index| owns_key(entries, index));
            let Some(index) = found else {
                // The owning entry is gone (removed or a transcript reset landed
                // while the render was in flight): retire the slot so the
                // pointer-keyed map does not accumulate dead keys.
                scheduler.forget(&entry_key);
                return false;
            };
            indices.insert(entry_key, index);
            index
        }
    };
    let (changed, warning) = {
        let ChatEntry::Raw {
            lines,
            render: Some(crate::app::RawRender::Custom(custom)),
            ..
        } = &mut entries[index]
        else {
            return false;
        };
        custom.width = inputs.width;
        custom.theme_generation = inputs.theme_generation;
        custom.expanded = inputs.expanded;
        match outcome {
            CustomRenderOutcome::Lines(new_lines) => {
                let changed = *lines != new_lines;
                *lines = new_lines;
                (changed, None)
            }
            CustomRenderOutcome::Unhandled => {
                // A stale registration answered "not handled": rebuild the
                // built-in default body (the synchronous fallback).
                let new_lines =
                    custom_entry_default_lines(&custom.custom_type, custom.payload.as_ref());
                let changed = *lines != new_lines;
                *lines = new_lines;
                (changed, None)
            }
            CustomRenderOutcome::Failed(error) => {
                let mut new_lines = vec![with_theme(|theme| {
                    theme.fg(
                        crate::theme::ThemeColor::Warning,
                        &format!("renderer for {} failed: {error}", custom.custom_type),
                    )
                })];
                new_lines.extend(custom_entry_default_lines(
                    &custom.custom_type,
                    custom.payload.as_ref(),
                ));
                *lines = new_lines;
                (
                    true,
                    Some(format!(
                        "renderer for {} failed: {error}",
                        custom.custom_type
                    )),
                )
            }
        }
    };
    if let Some(text) = warning {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text,
        });
    }
    // The renderer result rewrote the Raw entry in place (lines and/or the
    // width/theme/expansion inputs baked into `RawRender::tag`). Publish the
    // mutation so the next sync's install key cannot answer from the render
    // memo it built before this result landed; the block cache is refreshed
    // by the install (`set_entries`) or, on the streaming fast path, by the
    // explicit `patch_entry` call.
    entry_delta.note_changed(index);
    transcript_epoch.fetch_add(1, Ordering::Relaxed);
    changed
}

/// Serialize the theme registry pushed to the extension runtime (backing
/// `ui.getThemes/getTheme/setTheme`).
pub(crate) fn theme_registry_json() -> serde_json::Value {
    let entries = all_theme_entries();
    let themes: Vec<serde_json::Value> = entries
        .iter()
        .map(|entry| {
            serde_json::json!({
                "name": entry.name,
                "path": entry
                    .path
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
            })
        })
        .collect();
    let mut snapshots = serde_json::Map::new();
    for entry in &entries {
        if let Some(snapshot) = theme_snapshot(&entry.name) {
            if let Ok(value) = serde_json::to_value(&snapshot) {
                snapshots.insert(entry.name.clone(), value);
            }
        }
    }
    serde_json::json!({
        "themes": themes,
        "current": current_theme_name(),
        "snapshots": snapshots,
    })
}

/// Execute an app-level action; returns `true` when the loop should exit.
/// Copy the last agent message to the clipboard and push the matching status
/// notice (shared by `/copy` and the `app.message.copy` keybinding,
/// upstream `handleCopyCommand`).
fn copy_agent_message(app: &App, entries: &mut Vec<ChatEntry>) {
    copy_agent_messages(app, entries, None);
}

/// Copy the last `count` assistant messages (`/copy n` / `/copy all`) and push
/// the matching notice; `None` copies the last message.
///
/// The clipboard write itself runs on a side thread ([`crate::clipboard::
/// spawn_write_text`]): the platform routes can block for seconds behind a
/// held clipboard lock or a child process, and this runs on the event-loop
/// thread. The notice therefore reports the attempt; the delivered outcome is
/// only used to decide between "Copied" and "Clipboard unavailable" — both are
/// already known synchronously for the `/copy` argument errors and the
/// nothing-to-copy case, so those stay immediate.
pub(crate) fn copy_agent_messages(app: &App, entries: &mut Vec<ChatEntry>, count: Option<usize>) {
    // The transcript scan, the join and the outcome classification all live in
    // `slash::copy_assistant_messages` (pinned by three test files). Only the
    // CLIPBOARD SINK is ours: the write must not run on the event-loop thread.
    let outcome = crate::slash::copy_assistant_messages(entries, count, |text| {
        spawn_clipboard_write(app, text)
    });
    let (kind, text) = outcome.notice();
    entries.push(ChatEntry::Notice { kind, text });
}

/// Hand `text` to the clipboard on a side thread.
///
/// Returns whether the write was DISPATCHED (never whether it succeeded — that
/// arrives later as a notice). The synchronous classifications
/// (`NothingToCopy`, argument errors) stay exact; only "dispatched but failed"
/// becomes a follow-up notice, which is unavoidable once the write is async.
///
/// The outcome notice is a [`WorkerEvent::Status`], never `Error`: the Error
/// branch in the event loop calls `end_run_state`, which CLEARS the pending
/// steering / follow-up messages. A clipboard failure must not discard user
/// text that is queued to be sent.
fn spawn_clipboard_write(app: &App, text: &str) -> bool {
    let events = app
        .event_tx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let report = events.clone();
    let spawned = crate::clipboard::spawn_write_text(text.to_owned(), move |copied| {
        if copied {
            return;
        }
        if let Some(events) = report {
            events.try_send_notice(WorkerEvent::Status(COPY_UNAVAILABLE.to_string()));
        }
    });
    if spawned.is_ok() {
        return true;
    }
    // No thread could be started: report unavailable now, on this thread.
    if let Some(events) = events {
        events.try_send_notice(WorkerEvent::Status(COPY_UNAVAILABLE.to_string()));
    }
    false
}

/// The one wording for "the clipboard write did not reach the clipboard".
const COPY_UNAVAILABLE: &str = "Clipboard unavailable";

/// Copy the active alt-screen text selection (upstream
/// `handleCopyCommand({preferSelection: true})` from the `app.message.copy`
/// keybinding).
///
/// Only takes over when the host is in fullscreen mode and
/// `fullscreenCopyOnSelect` is off: with copy-on-select on, mouse-up already
/// copied the selection, so the chord keeps copying the last agent message.
/// Returns whether a selection copy was attempted (copied or clipboard
/// unavailable); `false` lets the caller fall back to the message copy.
fn copy_active_selection(app: &App, entries: &mut Vec<ChatEntry>) -> bool {
    if !app.fullscreen || app.alt_config.snapshot().copy_on_select {
        return false;
    }
    let selection = app
        .alt
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .selection;
    let Some(selection) = selection else {
        return false;
    };
    let Some(text) =
        crate::altscreen_search::selection_text(app.core.last_frame_lines(), &selection)
    else {
        return false;
    };
    // Same delivery path as `/copy`: the write runs off the event-loop thread
    // (this used to block for up to 5 s on a held clipboard, and the caller
    // reaches it from the mouse gesture too). The optimistic "Copied" notice is
    // the only synchronous verdict available; a failed dispatch/write appends
    // the shared `COPY_UNAVAILABLE` notice instead.
    if spawn_clipboard_write(app, &text) {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Status,
            text: "Copied the selection to the clipboard".to_string(),
        });
    } else {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: COPY_UNAVAILABLE.to_string(),
        });
    }
    true
}

/// Write the `/debug` render-frame dump (upstream `handleDebugCommand`):
/// terminal size, the painted layout, every rendered line with its visible
/// width and JSON-escaped text, and the agent messages as JSONL. Best-effort:
/// a write failure is reported as a warning notice, never a fatal error.
pub(crate) fn write_debug_dump(app: &App, entries: &mut Vec<ChatEntry>) {
    let painted = app.core.painted_layout();
    let layout = crate::slash::DebugFrameLayout {
        columns: app.core.columns(),
        rows: app.core.rows(),
        frame_len: app.core.frame_buffer_length(),
        windowed: painted.windowed,
        window_start: painted.window_start,
        window_len: painted.window_len,
        transcript_end: painted.transcript_end,
        dock_len: painted.dock_len,
        visible_top: app.core.visible_top(),
        frame_version: app.core.frame_version(),
    };
    let messages = crate::slash::debug_message_jsonl(entries);
    let timestamp = pir_core::session_manager::types::iso_from_ms(pir_core::ai::util::now_ms());
    let text =
        crate::slash::debug_dump_text(layout, app.core.last_frame_lines(), &messages, &timestamp);
    let path = crate::slash::debug_dump_path(&super::global_agent_dir());
    let result = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, text));
    let (kind, text) = match result {
        Ok(()) => (
            crate::app::NoticeKind::Status,
            format!("Debug log written: {}", path.display()),
        ),
        Err(error) => (
            crate::app::NoticeKind::Warning,
            format!("Debug log not written: {error}"),
        ),
    };
    entries.push(ChatEntry::Notice { kind, text });
}

pub(crate) fn run_action(
    app: &mut App,
    action: Action,
    worker: &WorkerHandle,
    entries: &mut Vec<ChatEntry>,
) -> bool {
    match action {
        Action::Exit => true,
        Action::Submit | Action::FollowUp => {
            // A reload's discovery runs off-thread; applying its resource and
            // tool-set swap under a run that started meanwhile is the MCP
            // "Tool not found" window the synchronous guard prevents. Keep the
            // editor text (do not consume it) and refuse until the reload
            // completes; Ctrl+C/D still exit.
            if app.reload.is_active() {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: "Wait for the reload to finish before submitting.".to_string(),
                });
                return false;
            }
            // Close any popup, then submit.
            *app.autocomplete
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            let follow_up = action == Action::FollowUp;
            // BASHMODE: Enter runs the shell only while the composer is in
            // explicit bash mode. A pasted/typed `!…` in normal mode is a
            // plain prompt (paste must never arm the shell).
            let bash_mode = app.editor.is_bash_mode();
            if let Some(text) = app.editor.submit() {
                // The submitted text consumed the editor; the active tab no
                // longer has a draft (a restored draft was taken out of the
                // tab when it was activated, so this is normally a no-op).
                crate::app::save_active_draft(&mut app.tabs, app.active_path.as_deref(), "");
                if bash_mode {
                    match parse_bash_submission(true, &text) {
                        Some(submission) => {
                            // `handle_bash` reads one extra leading `!` as
                            // exclude-from-context; keep that encoding.
                            let command = if submission.exclude_from_context {
                                format!("!{}", submission.command)
                            } else {
                                submission.command
                            };
                            handle_bash(&command, app, worker, entries);
                        }
                        None => {
                            // Bare `!` / blank command: restore the composer
                            // and stay in bash mode (existing shell
                            // semantics).
                            app.editor.set_text(&text);
                            app.editor.enter_bash_mode();
                        }
                    }
                } else if text.starts_with('/') {
                    match handle_command(&text, app, entries, worker) {
                        // `/quit` (and any future exiting command) ends the
                        // loop.
                        SlashCommandOutcome::Quit => return true,
                        SlashCommandOutcome::Handled => {}
                        // Upstream fall-through: text that is not a built-in
                        // or extension command is a NORMAL PROMPT (there is
                        // no "unknown command" notice upstream). This is how
                        // `/skill:<name> [args]` and prompt-template text are
                        // submitted: the session's prompt path expands them
                        // (`expand_prompt_commands`), an unknown skill passes
                        // through verbatim.
                        SlashCommandOutcome::SubmitAsPrompt => {
                            submit_user_prompt(app, entries, worker, &text, follow_up);
                        }
                    }
                } else {
                    // `!`-prefixed text outside bash mode (a bracketed paste
                    // or a resumed draft) is ordinary prompt text.
                    submit_user_prompt(app, entries, worker, &text, follow_up);
                }
            }
            false
        }
        Action::Interrupt => {
            // Esc in a subagent view returns to the main agent first: the key
            // must not abort the run the user is only looking at (that stays
            // `/subagents` → x).
            if !matches!(app.agent_view, crate::app::AgentView::Main) {
                app.agent_view = crate::app::AgentView::Main;
                app.sync_agent_view();
                return false;
            }
            // Esc during a `/tree` branch summarization cancels the
            // summarization (upstream `defaultEditor.onEscape = () =>
            // session.abortBranchSummary()`, interactive-mode.ts:5653-5655):
            // the worker command loop is blocked inside `navigate_tree`, so
            // the shared latch is fired directly instead of routing a
            // command. The worker replies with `BranchSummaryAborted`, which
            // shows the status and re-opens the tree selector.
            if app.branch_summary_running.load(Ordering::SeqCst) {
                if let Some(abort) = app
                    .branch_summary_abort
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                {
                    abort.cancel();
                }
                return false;
            }
            // Esc during a transport-retry countdown cancels the retry wait
            // (upstream `defaultEditor.onEscape = () => session.abortRetry()`,
            // interactive-mode.ts:3744-3750): the request then fails with
            // "Retry failed after N attempts: Retry cancelled" instead of the
            // run being interrupted. The worker's command loop is free during
            // a run's retry, so the command lands immediately; the countdown
            // clears on the worker's `RetryFinished`.
            let retrying = app
                .retry_countdown
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some();
            if retrying {
                worker.abort_retry();
                return false;
            }
            // Esc must not clear the reload state: the discovery thread
            // cannot be cancelled, and dropping the label would hide the work
            // in flight. The latch (not the label) is the guard.
            if app.reload.is_active() {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: "Wait for the reload to finish.".to_string(),
                });
                return false;
            }
            // Upstream `defaultEditor.onEscape` while streaming calls
            // `restoreQueuedMessagesToEditor({ abort: true })`: queued
            // steering/follow-up texts go back to the editor and the queues
            // are cleared BEFORE the abort. Without the dequeue the inboxes
            // survive the run and the next, unrelated prompt receives text the
            // user aborted and can no longer see. With nothing queued, a
            // dequeue would only add a "No queued messages to restore" notice
            // to a normal Esc, so it is skipped.
            abort_restoring_queue(app, worker);
            *app.working_message
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            false
        }
        Action::Clear => false, // handled in handle_key (arming state)
        Action::CopyMessage => {
            // Ctrl+X (upstream `app.message.copy`): with an active fullscreen
            // text selection and copy-on-select off, copy the selection;
            // otherwise copy the last agent message (upstream
            // `handleCopyCommand({preferSelection: true})`).
            if !copy_active_selection(app, entries) {
                copy_agent_message(app, entries);
            }
            false
        }
        Action::ModelCycle { forward } => {
            // `app.model.cycleForward` / `app.model.cycleBackward` (upstream
            // `cycleModel(direction)`): the worker owns the authoritative
            // session and cycles its scope (or the whole registry). The
            // headless fallback mirrors it over the configured registry so a
            // degraded TUI still switches its footer model.
            if worker.is_active() {
                worker.cycle_model(forward);
                return false;
            }
            let scoped = has_model_scope(app);
            let models = if scoped {
                scoped_model_pairs(app)
            } else {
                model_pairs(app)
            };
            if models.len() < 2 {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Status,
                    text: if scoped {
                        "Only one model in scope".to_string()
                    } else {
                        "Only one model available".to_string()
                    },
                });
                return false;
            }
            let current = app.configured.as_ref().map(|configured| {
                (
                    configured.model.provider.clone(),
                    configured.model.id.clone(),
                )
            });
            let index = current
                .and_then(|(provider, id)| {
                    models.iter().position(|(model_provider, model_id)| {
                        *model_provider == provider && *model_id == id
                    })
                })
                .unwrap_or(0);
            let next = if forward {
                (index + 1) % models.len()
            } else {
                (index + models.len() - 1) % models.len()
            };
            let (provider, model_id) = models[next].clone();
            app.apply_local_model(&provider, &model_id);
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: format!("Switched to {model_id}"),
            });
            false
        }
        Action::ThinkingCycle => {
            // Capability-aware cycle (upstream `cycleThinkingLevel` →
            // `session.cycleThinkingLevel`): the worker walks only the
            // levels the CURRENT model supports and reports None when the
            // model does not reason. The static ladder stays as the
            // headless-worker fallback.
            if worker.is_active() {
                worker.cycle_thinking();
                return false;
            }
            let levels = thinking_levels_for_active_model(app);
            let next = {
                let level = app
                    .thinking_level
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let current = levels
                    .iter()
                    .position(|l| *l == level.as_str())
                    .unwrap_or(0);
                levels[(current + 1) % levels.len()].clone()
            };
            // Apply locally (border color + footer); the headless fallback
            // walks the active model's supported ladder like the worker path.
            app.apply_local_thinking(&next);
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: format!("Thinking level: {next}"),
            });
            false
        }
        Action::ModelSelector => {
            let mut overlay = app
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let scoped = has_model_scope(app);
            let models = selector_model_pairs(app);
            let scoped_models = scoped_model_pairs(app);
            let current = app
                .configured
                .as_ref()
                .map(|c| format!("{}/{}", c.model.provider, c.model.id));
            let default = app.configured.as_ref().map(|c| {
                format!(
                    "{}/{}",
                    c.settings.default_provider.as_deref().unwrap_or(""),
                    c.settings.default_model.as_deref().unwrap_or("")
                )
            });
            let selector = ModelSelector::new_with_names(
                &models,
                &model_names(app),
                current.as_deref(),
                default.as_deref(),
            );
            if scoped && !scoped_models.is_empty() {
                selector.set_scoped_models_with_names(&scoped_models, &model_names(app));
            }
            overlay.model = Some(selector);
            false
        }
        Action::ThinkingSelector => {
            let levels = thinking_levels_for_active_model(app);
            let mut overlay = app
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current = app
                .thinking_level
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let default = app.configured.as_ref().and_then(|c| {
                c.settings
                    .default_thinking_level
                    .map(|level| level.wire_key().to_string())
            });
            overlay.thinking = Some(ThinkingSelector::new(&current, &levels, default.as_deref()));
            false
        }
        Action::ToolExpand => {
            let expanded = !app.tools_expanded.load(Ordering::SeqCst);
            app.tools_expanded.store(expanded, Ordering::SeqCst);
            // Tool blocks restyle from the shared cell on the next frame.
            app.chat_blocks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .bump_render_epoch();
            app.chat_revision.fetch_add(1, Ordering::Relaxed);
            false
        }
        Action::AgentViewCycle => {
            // Cycle the transcript area between the main agent and the
            // subagent runs the activity board currently holds.
            let run_ids = app.agent_run_ids();
            app.agent_view = crate::app::next_agent_view(app.agent_view, &run_ids);
            app.sync_agent_view();
            false
        }
        Action::ToolOutput => {
            open_tool_output(app, entries);
            false
        }
    }
}

/// Refresh the autocomplete popup from the current editor state (natural
/// trigger, preserving the forced mode of an open popup — upstream
/// `updateAutocomplete`, `editor.ts:2469-2472`).
pub(crate) fn update_autocomplete(app: &App) {
    let forced = app
        .autocomplete
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|popup| popup.forced);
    request_autocomplete(app, forced, false);
}

#[cfg(test)]
mod deep_hash_tests {
    use super::hash_json_into;
    use serde_json::{json, Value};
    use std::hash::Hasher as _;

    fn hash(value: &Value) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        hash_json_into(value, &mut hasher);
        hasher.finish()
    }

    fn deep(leaf: Value) -> Value {
        let mut value = leaf;
        // 65 wrappers put the leaf one level BELOW the depth cutoff, where
        // only the immediate child level is fingerprinted.
        for _ in 0..65 {
            value = json!({ "k": value });
        }
        value
    }

    #[test]
    fn depth_cutoff_still_hashes_the_first_child_level() {
        assert_ne!(hash(&deep(json!("a"))), hash(&deep(json!("b"))));
    }

    #[test]
    fn depth_cutoff_hashes_object_keys() {
        let with_key = |key: &str| {
            let mut object = serde_json::Map::new();
            object.insert(key.to_owned(), json!(1));
            let mut value = Value::Object(object);
            for _ in 0..64 {
                value = json!({ "k": value });
            }
            value
        };
        assert_ne!(hash(&with_key("a")), hash(&with_key("b")));
    }
}
