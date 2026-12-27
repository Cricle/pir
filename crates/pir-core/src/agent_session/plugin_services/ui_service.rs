use super::*;

// ---------------------------------------------------------------------------
// UiService
// ---------------------------------------------------------------------------

/// Live UI surface over the ONE presentation queue both faces share.
///
/// Every write is a [`Notification`] queued on the JS runtime's bounded
/// notification queue (the same values `ctx.ui.*` host functions produce), so
/// the TUI drain, the headless native mirror, and `take_notifications`
/// observe native and JS UI calls identically — no second queue, no second
/// payload shape.
///
/// Interactive dialogs are live too, over that same queue: the request is an
/// ordinary [`Notification::DialogRequest`] with an id allocated from the
/// host's [`NativeDialogCell`] (the disjoint top half of the shared id
/// space), and the reply arrives when the TUI's dialog responder resolves the
/// cell entry. See "Native dialogs" in the module docs.
pub(super) struct LiveUiService {
    pub(super) state: Arc<LiveSessionState>,
}

impl LiveUiService {
    fn js(&self) -> Option<&ExtensionHandle> {
        self.state.js.as_ref()
    }

    fn push(&self, notification: Notification) {
        if let Some(js) = self.js() {
            js.push_notification(notification);
        } else if let Some(host) = self.state.host() {
            host.push_native_notification(notification);
        }
    }

    /// Ask the TUI to re-render every factory slot on its next tick (the
    /// native twin of a `tui.requestRender()` call). Used when a native
    /// removal reveals a still-registered JS factory: the slot must stay in
    /// the `FactoryWidget` cache, only its lines are stale.
    fn push_factory_repaint(&self) {
        self.push(Notification::Status {
            key: FACTORY_RENDER_REQUEST_KEY.to_owned(),
            text: None,
        });
    }

    /// Whether the JS face still has a registration for `(kind, key)` in the
    /// exported renderer registry.
    ///
    /// The widget bucket is keyed by `customType`; the footer/header slots are
    /// single-slot buckets exported as a one-element list (see the prelude's
    /// `__pir_exportRegistryJson`). A stale snapshot (a registration landing
    /// concurrently) can only make this answer `false` early; the TUI's own
    /// JS path then re-registers the slot on its next notification.
    fn js_factory_registered(&self, kind: RendererKind, key: &str) -> bool {
        let Some(js) = self.js() else {
            return false;
        };
        let bucket = match kind {
            RendererKind::Widget => "widgetRenderers",
            RendererKind::Footer => "footerRenderers",
            RendererKind::Header => "headerRenderers",
            _ => return false,
        };
        let defs = js.renderer_defs();
        let Some(entries) = defs.get(bucket).and_then(JsonValue::as_array) else {
            return false;
        };
        match kind {
            RendererKind::Widget => entries
                .iter()
                .any(|entry| entry.get("customType").and_then(JsonValue::as_str) == Some(key)),
            _ => !entries.is_empty(),
        }
    }

    fn theme_registry(&self) -> Option<JsonValue> {
        self.js().map(ExtensionHandle::theme_registry)
    }

    /// The native plugin host holding the dialog reply cell and the native
    /// event fan-out (`ui_prompt_*`), when the session has one.
    fn host(&self) -> Option<Arc<PluginHost>> {
        self.state.host()
    }

    /// Start one native dialog on the shared presentation queue.
    ///
    /// The returned future brackets the wait with upstream's
    /// `ui_prompt_start` / `ui_prompt_end` pair through the native fan-out
    /// ([`native_ui_prompt`]). The request itself is registered and queued
    /// synchronously at call time, exactly as before: hosts that inspect the
    /// presentation queue immediately after the call keep observing one
    /// request per call.
    ///
    /// Every pre-flight check runs synchronously (the service method itself
    /// is synchronous even though it returns a future), matching where the JS
    /// `uiDialog` host fn checks `has_ui`: a request made inside a renderer
    /// callback is suppressed at call time, not later when the future is
    /// first polled.
    fn start_dialog(
        &self,
        kind: &str,
        capability: &'static str,
        title: &str,
        options: JsonValue,
        timeout: Option<Duration>,
    ) -> ServiceFuture<'static, ServiceResult<Option<JsonValue>>> {
        let Some(queue) = self.js().cloned() else {
            return Box::pin(async move { Err(PluginServiceError::capability("ui", capability)) });
        };
        // A session configured without a UI sink has no drain and no way to
        // answer: keep the documented fail-closed contract.
        if !self.state.has_ui {
            return Box::pin(async move { Err(PluginServiceError::capability("ui", capability)) });
        }
        // The renderer re-entrancy guard's observable effect: while a
        // renderer/factory callback owns the UI thread the runtime's
        // `has_ui` is false and the JS dialog host fn resolves `null`
        // immediately. Resolve `None` here for the same window instead of
        // parking a request only the blocked thread could drain.
        if !queue.config().has_ui {
            return Box::pin(async move { Ok(None) });
        }
        let Some(host) = self.state.host() else {
            return Box::pin(async move { Err(PluginServiceError::capability("ui", capability)) });
        };
        let cell = host.native_dialogs();
        // Reserve the reply slot BEFORE publishing the request: a reply can
        // never race ahead of the registration.
        let (id, rx) = cell.register();
        // ONE queue, ONE wire shape: exactly the id/kind/title/options fields
        // the JS host fn pushes. No mirror notification, so a drain observes
        // one request per call.
        queue.push_notification(Notification::DialogRequest {
            id,
            kind: kind.to_owned(),
            title: Some(title.to_owned()),
            options,
        });
        let wait = NativeDialogWait {
            cell,
            queue,
            id,
            rx: Some(rx),
            timeout,
            capability,
        }
        .wait();
        Box::pin(native_ui_prompt(
            self.host(),
            kind.to_owned(),
            title.to_owned(),
            Box::pin(wait),
        ))
    }
}

/// The upstream `ui_prompt_start` / `ui_prompt_end` payload
/// (`{type, reason, kind, title?}`).
///
/// The optional title follows upstream's truthiness rule (an empty title is
/// omitted, matching the prelude's `...(title ? { title } : {})`).
fn ui_prompt_payload(event_type: &str, kind: &str, title: &str) -> JsonValue {
    let mut payload = serde_json::Map::with_capacity(4);
    payload.insert("type".to_owned(), JsonValue::String(event_type.to_owned()));
    payload.insert(
        "reason".to_owned(),
        JsonValue::String("ui_prompt".to_owned()),
    );
    payload.insert("kind".to_owned(), JsonValue::String(kind.to_owned()));
    if !title.is_empty() {
        payload.insert("title".to_owned(), JsonValue::String(title.to_owned()));
    }
    JsonValue::Object(payload)
}

/// One in-flight native UI prompt's event scope.
///
/// Upstream's runner wraps every extension UI dialog in `withUIPrompt`, which
/// emits `ui_prompt_start` for the OUTERMOST prompt and one matching
/// `ui_prompt_end` when the last nested prompt finishes (runner.ts:589-621).
/// The JS prelude already does that for JS dialogs; this guard is the native
/// service's half and shares the outermost depth on [`PluginHost`], so
/// concurrent/nested native dialogs on the same host produce exactly one pair
/// carrying the outer prompt's kind/title. It writes through
/// [`PluginHost::emit_native`] only: a native dialog's prompt events are the
/// native face's lifecycle, and the JS adapter must never observe a second
/// copy of an event its prelude did not produce.
struct NativeUiPrompt {
    host: Arc<PluginHost>,
    /// Set once the depth entry is registered: only then may a drop balance
    /// it with the matching end.
    depth_registered: bool,
    /// Set once `ui_prompt_start` was actually dispatched for the outermost
    /// prompt. `ui_prompt_end` must never be emitted when the start never was
    /// (a drop during the start emit would otherwise pair an end with nothing).
    start_emitted: bool,
    /// Set once the end was emitted (or scheduled by a drop): exactly-once.
    ended: bool,
}

impl NativeUiPrompt {
    fn new(host: Arc<PluginHost>) -> Self {
        Self {
            host,
            depth_registered: false,
            start_emitted: false,
            ended: false,
        }
    }

    /// Enter the shared prompt scope and dispatch `ui_prompt_start` only when
    /// this dialog is the outermost one.
    async fn start(&mut self, kind: &str, title: &str) {
        let outermost = self.host.begin_ui_prompt(kind, title);
        self.depth_registered = true;
        if outermost {
            let mut payload = ui_prompt_payload("ui_prompt_start", kind, title);
            self.host.emit_native("ui_prompt_start", &mut payload).await;
            // Only now is there a start for an end to balance. A drop while
            // the start emit was in flight balances the depth without
            // fabricating an end. M27: the fact is recorded on the SCOPE (not
            // only on this handle): the dialog that closes the outermost
            // depth may be a different, nested one.
            self.host.note_ui_prompt_start_emitted();
            self.start_emitted = true;
        }
    }

    /// Leave the shared prompt scope; the dialog that closes the OUTERMOST
    /// prompt dispatches the single `ui_prompt_end` with the outer
    /// kind/title (upstream `activeUIPrompt`).
    async fn finish(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        if !self.depth_registered {
            return;
        }
        // M27: `end_ui_prompt` returns the active identity ONLY when the
        // scope's start was emitted, so no per-dialog gating here — the
        // dialog closing the outermost depth can be a nested one.
        if let Some((kind, title)) = self.host.end_ui_prompt() {
            let mut payload = ui_prompt_payload("ui_prompt_end", &kind, &title);
            self.host.emit_native("ui_prompt_end", &mut payload).await;
        }
    }
}

impl Drop for NativeUiPrompt {
    fn drop(&mut self) {
        if self.ended || !self.depth_registered {
            return;
        }
        self.ended = true;
        // The dialog future was dropped (caller cancellation): the depth must
        // still be balanced and, when the start actually reached the native
        // face, the end event must reach it too. `Drop` cannot await, so
        // schedule the dispatch on the caller's runtime; without one there is
        // no executor to deliver it (the dialog itself could not have run
        // either), so the drop is logged rather than fabricated.
        let host = Arc::clone(&self.host);
        // M27: the shared scope decides whether a start exists to balance;
        // this handle may be the outer one being cancelled (its drop runs
        // FIRST) while a nested dialog still owns the depth.
        let end_payload = host
            .end_ui_prompt()
            .map(|(kind, title)| ui_prompt_payload("ui_prompt_end", &kind, &title));
        match (end_payload, tokio::runtime::Handle::try_current()) {
            (Some(mut payload), Ok(handle)) => {
                handle.spawn(async move {
                    host.emit_native("ui_prompt_end", &mut payload).await;
                });
            }
            (Some(_), Err(_)) => crate::ext_diag!(
                "[ext] ui_prompt_end for a dropped native dialog had no runtime to dispatch on"
            ),
            // A nested prompt closed, or the start never reached the native
            // face: the outermost dialog still owns the eventual end event.
            (None, _) => {}
        }
    }
}

/// Run one native dialog future inside the upstream `ui_prompt_start` /
/// `ui_prompt_end` bracket. Without a plugin host the dialog still runs; there
/// is simply no native face to notify.
async fn native_ui_prompt(
    host: Option<Arc<PluginHost>>,
    kind: String,
    title: String,
    dialog: ServiceFuture<'static, ServiceResult<Option<JsonValue>>>,
) -> ServiceResult<Option<JsonValue>> {
    let Some(host) = host else {
        return dialog.await;
    };
    let mut prompt = NativeUiPrompt::new(host);
    prompt.start(&kind, &title).await;
    let result = dialog.await;
    prompt.finish().await;
    result
}

/// One in-flight native dialog: the host reply cell entry plus the queue
/// handle needed to withdraw the request if the future is dropped first.
struct NativeDialogWait {
    cell: Arc<NativeDialogCell>,
    /// The runtime whose presentation queue holds the request (used only for
    /// cancellation cleanup).
    queue: ExtensionHandle,
    id: u64,
    rx: Option<tokio::sync::oneshot::Receiver<JsonValue>>,
    /// Request-level deadline (`DialogOptions::timeout`).
    timeout: Option<Duration>,
    capability: &'static str,
}

impl NativeDialogWait {
    async fn wait(mut self) -> ServiceResult<Option<JsonValue>> {
        let Some(mut rx) = self.rx.take() else {
            // One-shot by construction; a second poll is a host bug, not a
            // panic path.
            return Err(PluginServiceError::Failed(
                "native dialog wait was already consumed".to_owned(),
            ));
        };
        let replied = match self.timeout {
            Some(timeout) => match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    // A `Sleep` needs a timer context when constructed; build
                    // it under the caller's runtime, then race the wakers.
                    let sleep = {
                        let _entered = handle.enter();
                        tokio::time::sleep(timeout)
                    };
                    tokio::select! {
                        reply = &mut rx => Some(reply),
                        _ = sleep => None,
                    }
                }
                // No reactor: the caller's executor owns the clock. The wait
                // stays interruptible by the reply channel.
                Err(_) => Some(rx.await),
            },
            None => Some(rx.await),
        };
        match replied {
            Some(Ok(value)) => Ok(Some(value)),
            // The sender lives in the host cell; a closed channel means the
            // cell/host is gone rather than a user answer.
            Some(Err(_)) => Err(PluginServiceError::failed(format!(
                "ui `{}` dialog reply channel closed",
                self.capability
            ))),
            None => Err(PluginServiceError::failed(format!(
                "ui `{}` dialog timed out",
                self.capability
            ))),
        }
    }
}

impl Drop for NativeDialogWait {
    fn drop(&mut self) {
        self.cell.cancel(self.id);
        // Best effort: withdraw the request while it still sits in the shared
        // presentation queue. If the TUI already drained it into an overlay,
        // the overlay stays visible and its eventual reply finds no waiter
        // (`respond` returns false), so nothing leaks either way.
        let _ = self.queue.take_notifications(|notification| {
            matches!(
                notification,
                Notification::DialogRequest { id, .. } if *id == self.id
            )
        });
    }
}

/// One in-flight native `ctx.ui.custom` overlay: the ordinary dialog wait PLUS
/// ownership of the component registration the TUI takes when it admits the
/// request.
///
/// Dropping this future (caller cancellation, timeout, a session switch) drops
/// a registration the TUI never took, so the component is disposed exactly
/// once instead of leaking in the host-scoped registry. When the TUI took it,
/// the removal is a no-op.
struct CustomOverlayWait {
    inner: ServiceFuture<'static, ServiceResult<Option<JsonValue>>>,
    registries: Arc<NativeRegistries>,
    id: u64,
}

impl std::future::Future for CustomOverlayWait {
    type Output = ServiceResult<Option<JsonValue>>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        // Every field is `Unpin` (`Pin<Box<dyn Future>>` included), so the
        // projection needs no `unsafe`.
        let this = self.get_mut();
        match std::pin::Pin::new(&mut this.inner).poll(cx) {
            std::task::Poll::Ready(result) => {
                this.registries.remove_overlay_component(this.id);
                std::task::Poll::Ready(match result {
                    // `null` is the dismissal answer upstream resolves as
                    // `undefined`; everything else is the factory's
                    // `done(result)` value.
                    Ok(Some(JsonValue::Null)) | Ok(None) => Ok(None),
                    Ok(Some(value)) => Ok(Some(value)),
                    Err(error) => Err(error),
                })
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

impl Drop for CustomOverlayWait {
    fn drop(&mut self) {
        self.registries.remove_overlay_component(self.id);
    }
}

/// Add the request-level deadline to the shared dialog wire payload: the same
/// `timeout` key the JS prelude's `opts` spread carries and the TUI countdown
/// reads.
fn insert_dialog_timeout(
    payload: &mut serde_json::Map<String, JsonValue>,
    timeout: Option<Duration>,
) {
    if let Some(timeout) = timeout {
        payload.insert(
            "timeout".to_owned(),
            serde_json::json!(timeout.as_millis() as u64),
        );
    }
}

/// Carry `DialogOptions::blocked_kind` on the dialog payload as upstream's
/// `blockedKind` (types.ts:119-128). The TUI reads it into the OSC 7501
/// blocked status; absent means the dialog-kind default applies.
fn insert_dialog_blocked_kind(
    payload: &mut serde_json::Map<String, JsonValue>,
    kind: Option<crate::plugins::services::DialogBlockedKind>,
) {
    use crate::plugins::services::DialogBlockedKind;
    let Some(kind) = kind else {
        return;
    };
    let name = match kind {
        DialogBlockedKind::Permission => "permission",
        DialogBlockedKind::Question => "question",
        DialogBlockedKind::Auth => "auth",
    };
    payload.insert("blockedKind".to_owned(), JsonValue::String(name.to_owned()));
}

/// The TUI dock slot for a native widget placement (the prelude-normalized
/// wire values the `FactoryWidget` cache filters on).
///
/// `Overlay` has no dedicated dock surface: like the static-widget path
/// (`LiveUiService::set_widget_static`) it renders in the above-transcript
/// slot, which is the closest existing surface.
fn widget_slot(placement: WidgetPlacement) -> &'static str {
    match placement {
        WidgetPlacement::BelowEditor => "below_transcript",
        WidgetPlacement::AboveEditor | WidgetPlacement::Overlay => "above_transcript",
    }
}

/// `select` / `input` / `editor` result mapping: a string answer is the
/// value; `null` (Esc/cancel or a TUI timeout reply) and any non-string
/// payload are `None`.
fn string_dialog_reply(reply: Option<JsonValue>) -> Option<String> {
    match reply {
        Some(JsonValue::String(text)) => Some(text),
        _ => None,
    }
}

/// One native `ctx.ui.custom` request, shared by the legacy
/// [`UiService::custom`] method and the typed
/// [`crate::agent_session::NativeSessionHost::custom_overlay`] path.
///
/// `overlay` opts the request into the TUI's floating-overlay stack: the
/// payload carries the exact `overlay: true` + `overlayOptions` keys the JS
/// prelude emits and `tui::overlay_position::OverlayOptions::from_request`
/// already parses, so no TUI signature changes are involved. `handle`, when
/// present, is bound to the allocated dialog id before the request is queued
/// (hide/unhide and the `getBounds` cell).
///
/// A factory built as a [`crate::agent_session::NativeOverlayFactory`]
/// registers its option bag during `create`; it is consumed immediately after
/// the factory returns, which lets the EXISTING trait method float without
/// extending its signature.
/// One `ui.custom` request's inputs: the runtime handle, the plugin host, the
/// UI state, and the overlay spec (`options` + optional pre-allocated
/// `handle`).
struct CustomOverlayRequest {
    js: Option<ExtensionHandle>,
    host: Option<Arc<PluginHost>>,
    has_ui: bool,
    registries: Arc<NativeRegistries>,
    factory: Arc<dyn OverlayComponentFactory>,
    timeout: Option<Duration>,
    overlay: Option<NativeOverlayOptions>,
    handle: Option<NativeOverlayHandle>,
}

fn start_custom_overlay(
    request: CustomOverlayRequest,
) -> ServiceFuture<'static, ServiceResult<Option<JsonValue>>> {
    let CustomOverlayRequest {
        js,
        host,
        has_ui,
        registries,
        factory,
        timeout,
        overlay,
        handle,
    } = request;
    let Some(queue) = js else {
        return Box::pin(async move { Err(PluginServiceError::capability("ui", "custom")) });
    };
    if !has_ui {
        return Box::pin(async move { Err(PluginServiceError::capability("ui", "custom")) });
    }
    // The renderer re-entrancy window (see `start_dialog`): a dialog
    // requested from inside a renderer/factory callback would park a
    // request only the blocked UI thread could answer.
    if !queue.config().has_ui {
        return Box::pin(async move { Ok(None) });
    }
    let Some(host) = host else {
        return Box::pin(async move { Err(PluginServiceError::capability("ui", "custom")) });
    };
    let cell = host.native_dialogs();
    let (id, rx) = cell.register();
    // Build the component BEFORE publishing the request: a factory that
    // declines must not leave a request in the queue that the TUI would
    // answer with a dangling component.
    //
    // `done(result)` reports over the SAME reserved channel the JS face
    // uses; the TUI's drain settles the overlay (dispose + promote + reply
    // routing) exactly once, so both faces share one completion path.
    let done: OverlayDone = {
        let queue = queue.clone();
        Arc::new(move |value: JsonValue| {
            queue.push_notification(Notification::Status {
                key: CUSTOM_OVERLAY_EVENT_KEY.to_owned(),
                text: Some(
                    serde_json::json!({
                        "component": format!("native:{id}"),
                        "op": "done",
                        "result": value,
                    })
                    .to_string(),
                ),
            });
        })
    };
    let created = catch_native_callback("custom overlay factory", || factory.create(done));
    // Consume the option bag a `NativeOverlayFactory` registered during
    // `create` (one register per create, one consume per custom call). The
    // pointer is the trait object's data address, identical to the concrete
    // wrapper's allocation address.
    let spec = crate::extensions::overlay::take_overlay_factory_spec(
        Arc::as_ptr(&factory) as *const () as usize
    );
    let overlay = overlay.or_else(|| spec.as_ref().map(|spec| spec.options.clone()));
    let handle = handle.or_else(|| spec.map(|spec| spec.handle));
    let component = match created {
        Some(Some(component)) => component,
        // Declined or panicked: release the waiter slot and fail closed.
        Some(None) | None => {
            cell.cancel(id);
            return Box::pin(async move {
                Err(PluginServiceError::failed(
                    "ui `custom` factory did not produce a component",
                ))
            });
        }
    };
    registries.set_overlay_component(id, Arc::clone(&component));
    let mut payload = serde_json::Map::new();
    // The one wire field both faces share: which component the TUI shows.
    payload.insert(
        "component".to_owned(),
        JsonValue::String(format!("native:{id}")),
    );
    if let Some(options) = &overlay {
        // Upstream `showExtensionCustom`: float on the overlay stack,
        // positioned by the typed bag the TUI already parses.
        payload.insert("overlay".to_owned(), JsonValue::Bool(true));
        payload.insert("overlayOptions".to_owned(), options.to_wire());
    }
    if let Some(handle) = &handle {
        // Bind before the request is queued: a `hidden` set by the caller
        // rides the opening payload (the JS prelude's no-flash rule).
        handle.bind(id, &queue);
        if handle.is_hidden() {
            payload.insert("hidden".to_owned(), JsonValue::Bool(true));
        }
    }
    insert_dialog_timeout(&mut payload, timeout);
    queue.push_notification(Notification::DialogRequest {
        id,
        kind: crate::plugins::plugin::services::CUSTOM_OVERLAY_DIALOG_KIND.to_owned(),
        title: None,
        options: JsonValue::Object(payload),
    });
    let wait = NativeDialogWait {
        cell: Arc::clone(&cell),
        queue,
        id,
        rx: Some(rx),
        timeout,
        capability: "custom",
    }
    .wait();
    // The overlay registry entry belongs to this request: if the wait ends
    // without the TUI taking it (a queued request the waiter abandoned, a
    // timeout), drop the registration so the component is disposed exactly
    // once instead of leaking in the host-scoped registry.
    Box::pin(native_ui_prompt(
        Some(host),
        crate::plugins::plugin::services::CUSTOM_OVERLAY_DIALOG_KIND.to_owned(),
        String::new(),
        Box::pin(CustomOverlayWait {
            inner: Box::pin(wait),
            registries,
            id,
        }),
    ))
}

/// [`crate::agent_session::NativeSessionHost::custom_overlay`]'s execution
/// path: resolve the session's presentation queue + host-scoped registries and
/// hand the typed option bag to the one custom-overlay funnel.
pub fn native_custom_overlay_request(
    session: &AgentSession,
    factory: Arc<dyn OverlayComponentFactory>,
    options: NativeOverlayOptions,
    handle: NativeOverlayHandle,
    timeout: Option<Duration>,
) -> ServiceFuture<'static, ServiceResult<Option<JsonValue>>> {
    let js = session.extensions.clone();
    let has_ui = js.as_ref().is_some_and(|js| js.config().has_ui);
    let Some(host) = session.plugins.clone() else {
        return Box::pin(async move { Err(PluginServiceError::capability("ui", "custom")) });
    };
    let registries = shared_native_registries(&host);
    start_custom_overlay(CustomOverlayRequest {
        js,
        host: Some(host),
        has_ui,
        registries,
        factory,
        timeout,
        overlay: Some(options),
        handle: Some(handle),
    })
}

impl UiService for LiveUiService {
    fn notify(&self, level: NotifyLevel, message: &str) {
        self.push(Notification::Notify {
            message: message.to_owned(),
            level: level.as_str().to_owned(),
        });
    }

    fn select(
        &self,
        title: &str,
        options: &[SelectOption],
        dialog: DialogOptions,
    ) -> ServiceFuture<'static, ServiceResult<Option<String>>> {
        // The prelude's wire shape: string choices become `{value, label}`,
        // then `opts` (the request-level timeout) is spread in.
        let choices = options
            .iter()
            .map(|option| {
                serde_json::json!({
                    "value": option.value,
                    "label": option.label,
                })
            })
            .collect::<Vec<_>>();
        let mut payload = serde_json::Map::new();
        payload.insert("title".to_owned(), JsonValue::String(title.to_owned()));
        payload.insert("options".to_owned(), JsonValue::Array(choices));
        insert_dialog_timeout(&mut payload, dialog.timeout);
        insert_dialog_blocked_kind(&mut payload, dialog.blocked_kind);
        let request = self.start_dialog(
            "select",
            "select",
            title,
            JsonValue::Object(payload),
            dialog.timeout,
        );
        Box::pin(async move { Ok(string_dialog_reply(request.await?)) })
    }

    fn confirm(
        &self,
        title: &str,
        message: &str,
        dialog: DialogOptions,
    ) -> ServiceFuture<'static, ServiceResult<Option<bool>>> {
        let mut payload = serde_json::Map::new();
        payload.insert("title".to_owned(), JsonValue::String(title.to_owned()));
        payload.insert("message".to_owned(), JsonValue::String(message.to_owned()));
        insert_dialog_timeout(&mut payload, dialog.timeout);
        insert_dialog_blocked_kind(&mut payload, dialog.blocked_kind);
        let request = self.start_dialog(
            "confirm",
            "confirm",
            title,
            JsonValue::Object(payload),
            dialog.timeout,
        );
        Box::pin(async move {
            Ok(match request.await? {
                Some(JsonValue::Bool(value)) => Some(value),
                // `null` is Esc/cancel; a non-boolean answer is not a confirm
                // result (the JS face applies the same `typeof` check).
                _ => None,
            })
        })
    }

    fn input(
        &self,
        title: &str,
        placeholder: Option<&str>,
        dialog: DialogOptions,
    ) -> ServiceFuture<'static, ServiceResult<Option<String>>> {
        let mut payload = serde_json::Map::new();
        payload.insert("title".to_owned(), JsonValue::String(title.to_owned()));
        if let Some(placeholder) = placeholder {
            payload.insert(
                "placeholder".to_owned(),
                JsonValue::String(placeholder.to_owned()),
            );
        }
        insert_dialog_timeout(&mut payload, dialog.timeout);
        insert_dialog_blocked_kind(&mut payload, dialog.blocked_kind);
        let request = self.start_dialog(
            "input",
            "input",
            title,
            JsonValue::Object(payload),
            dialog.timeout,
        );
        Box::pin(async move { Ok(string_dialog_reply(request.await?)) })
    }

    fn editor(
        &self,
        title: &str,
        prefill: Option<&str>,
        dialog: DialogOptions,
    ) -> ServiceFuture<'static, ServiceResult<Option<String>>> {
        let mut payload = serde_json::Map::new();
        payload.insert("title".to_owned(), JsonValue::String(title.to_owned()));
        if let Some(prefill) = prefill {
            payload.insert("prefill".to_owned(), JsonValue::String(prefill.to_owned()));
        }
        // The native trait carries a deadline for every dialog; the TUI
        // honors the same `timeout` key for editor overlays (the JS prelude's
        // editor wrapper does not forward opts, so only native requests carry
        // it there).
        insert_dialog_timeout(&mut payload, dialog.timeout);
        insert_dialog_blocked_kind(&mut payload, dialog.blocked_kind);
        let request = self.start_dialog(
            "editor",
            "editor",
            title,
            JsonValue::Object(payload),
            dialog.timeout,
        );
        Box::pin(async move { Ok(string_dialog_reply(request.await?)) })
    }

    fn set_working_message(&self, message: Option<&str>) {
        // The JS host fn encodes "restore the default" as the empty string.
        self.push(Notification::WorkingMessage(
            message.unwrap_or_default().to_owned(),
        ));
    }

    fn set_working_visible(&self, visible: bool) {
        self.push(Notification::WorkingVisible(visible));
    }

    fn set_working_indicator(&self, options: Option<WorkingIndicator>) {
        // `None` restores the default spinner (`Null`); `Some` carries only
        // the fields the JS prelude would have serialized.
        let value = match options {
            None => JsonValue::Null,
            Some(indicator) => {
                let mut payload = serde_json::Map::new();
                if let Some(frames) = indicator.frames {
                    payload.insert("frames".to_owned(), serde_json::json!(frames));
                }
                if let Some(interval_ms) = indicator.interval_ms {
                    payload.insert("intervalMs".to_owned(), serde_json::json!(interval_ms));
                }
                JsonValue::Object(payload)
            }
        };
        self.push(Notification::WorkingIndicator(value));
    }

    fn set_hidden_thinking_label(&self, label: Option<&str>) {
        self.push(Notification::HiddenThinkingLabel(label.map(str::to_owned)));
    }

    /// `ctx.ui.custom(factory, options)` — the native face of upstream's
    /// custom component overlay (types.ts:213-229,
    /// `showExtensionCustom`, interactive-mode.ts:2966-3026).
    ///
    /// It rides the SAME request/reply path as
    /// [`Self::select`]/`confirm`/`input`/`editor` — one `DialogRequest`, one
    /// native dialog id, one bounded wait on [`NativeDialogCell`] — and the
    /// component itself is published in the host-scoped overlay registry,
    /// where the TUI's generic external-overlay slot takes it when it admits
    /// the request. Nothing here paints, routes keys or settles; the TUI's one
    /// overlay mechanism does all of it, exactly as it does for the typed
    /// prompts.
    ///
    /// Failure behaviour (all non-fatal, never a wedged await):
    /// - a factory that returns `None` or panics fails closed with
    ///   [`PluginServiceError::Failed`] and a transcript notice;
    /// - a dismissal/timeout resolves `Ok(None)` (JS `undefined`), which is
    ///   upstream's own dismissal contract.
    fn custom(
        &self,
        factory: Arc<dyn OverlayComponentFactory>,
        options: DialogOptions,
    ) -> ServiceFuture<'static, ServiceResult<Option<JsonValue>>> {
        // Floating options ride the factory when it is a native
        // `NativeOverlayFactory` (see `start_custom_overlay`); without one the
        // long-standing editor-slot default is unchanged.
        start_custom_overlay(CustomOverlayRequest {
            js: self.js().cloned(),
            host: self.state.host(),
            has_ui: self.state.has_ui,
            registries: Arc::clone(&self.state.factories),
            factory,
            timeout: options.timeout,
            overlay: None,
            handle: None,
        })
    }

    fn set_title(&self, title: &str) {
        self.push(Notification::SetTitle(title.to_owned()));
    }

    fn set_widget_static(&self, key: &str, lines: &[String], placement: WidgetPlacement) {
        // A static (re-)registration replaces a native factory under the same
        // key (upstream `setWidget` last-wins); retiring the native entry
        // first keeps the TUI's removal notification effective.
        self.state.factories.remove_widget(key);
        self.state
            .static_widgets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.to_owned());
        // The prelude's static-widget wire shape (TUI host):
        // `{text, placement: "above_transcript" | "below_transcript"}`.
        let placement = widget_slot(placement);
        self.push(Notification::Widget {
            id: key.to_owned(),
            content: serde_json::json!({
                "text": lines.join("\n"),
                "placement": placement,
            }),
        });
    }

    fn set_widget(&self, key: &str, factory: Arc<dyn WidgetFactory>, placement: WidgetPlacement) {
        // The factory lives in the host-scoped native registry (the renderer
        // service resolves it for the TUI); the SAME presentation
        // notification the JS prelude produces registers the key in the one
        // `FactoryWidget` cache (upsert + static retirement + dirty), so
        // there is no second cache and no second refresh loop.
        self.state.factories.set_widget(key, factory, placement);
        self.push(Notification::Widget {
            id: key.to_owned(),
            content: serde_json::json!({
                "factory": true,
                "placement": widget_slot(placement),
            }),
        });
    }

    fn clear_widget(&self, key: &str) {
        // Retire the native factory and/or static registration. A clear for a
        // key this live service never displayed is a no-op: hosts share one
        // notification queue, so an unconditional Null would leak a spurious
        // `setWidget(null)` event into RPC/JSON clients.
        let native_removed = self.state.factories.remove_widget(key);
        let static_removed = self
            .state
            .static_widgets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
        if self.js_factory_registered(RendererKind::Widget, key) {
            // A JS factory still owns this key: keep the cache entry, just
            // re-render it through the JS face on the next tick.
            self.push_factory_repaint();
        } else if native_removed || static_removed {
            // No JS factory: the same removal payload `setWidget(key,
            // undefined)` produces (the TUI drops the cache entry).
            self.push(Notification::Widget {
                id: key.to_owned(),
                content: JsonValue::Null,
            });
        }
    }

    fn set_footer(&self, factory: Option<Arc<dyn BarFactory>>) {
        match factory {
            Some(factory) => {
                self.state.factories.set_footer(Some(factory));
                // The same registration signal the JS `setFooter(factory)`
                // host fn emits: register the TUI's single factory slot.
                self.push(Notification::Footer(true));
            }
            None => {
                if !self.state.factories.set_footer(None) {
                    // Nothing native-owned: never clear a JS registration.
                    return;
                }
                if self.js_factory_registered(RendererKind::Footer, "") {
                    // A JS footer remains registered: re-render the slot
                    // through the JS face instead of clearing it.
                    self.push_factory_repaint();
                } else {
                    self.push(Notification::Footer(false));
                }
            }
        }
    }

    fn set_header(&self, factory: Option<Arc<dyn BarFactory>>) {
        match factory {
            Some(factory) => {
                self.state.factories.set_header(Some(factory));
                self.push(Notification::Header(true));
            }
            None => {
                if !self.state.factories.set_header(None) {
                    return;
                }
                if self.js_factory_registered(RendererKind::Header, "") {
                    self.push_factory_repaint();
                } else {
                    self.push(Notification::Header(false));
                }
            }
        }
    }

    fn paste_to_editor(&self, text: &str) {
        self.push(Notification::EditorPaste(text.to_owned()));
    }

    fn set_editor_text(&self, text: &str) {
        self.push(Notification::EditorSetText(text.to_owned()));
    }

    fn editor_text(&self) -> Arc<str> {
        // The TUI pushes the live editor snapshot (`update_editor_state`);
        // headless hosts never push, so this reads the same empty cell the JS
        // `ctx.ui.getEditorText()` reads.
        match self.js() {
            Some(js) => Arc::from(js.editor_text().as_str()),
            None => Arc::from(""),
        }
    }

    fn theme(&self) -> Option<Arc<ThemeSnapshot>> {
        let registry = self.theme_registry()?;
        let name = registry.get("current").and_then(JsonValue::as_str)?;
        let data = registry.get("snapshots")?.get(name)?.clone();
        Some(Arc::new(ThemeSnapshot {
            name: Arc::from(name),
            data: Arc::new(data),
        }))
    }

    fn themes(&self) -> Arc<[ThemeInfo]> {
        let Some(registry) = self.theme_registry() else {
            return Arc::from(Vec::new());
        };
        let rows = registry
            .get("themes")
            .and_then(JsonValue::as_array)
            .cloned()
            .unwrap_or_default();
        Arc::from(
            rows.iter()
                .filter_map(|row| {
                    let name = row.get("name").and_then(JsonValue::as_str)?;
                    let path = row
                        .get("path")
                        .and_then(JsonValue::as_str)
                        .map(|path| Arc::from(Path::new(path)));
                    Some(ThemeInfo {
                        name: Arc::from(name),
                        path,
                    })
                })
                .collect::<Vec<_>>(),
        )
    }

    fn set_theme(&self, name: &str) -> ThemeSetResult {
        // Mirror the JS `setThemeJson` host fn: validate against the pushed
        // theme registry, update its `current` slot, and queue the SAME
        // `SetTheme` notification the JS face produces so the TUI applies it.
        let Some(js) = self.js() else {
            return ThemeSetResult::Unavailable;
        };
        let registry = js.theme_registry();
        let known = registry
            .get("themes")
            .and_then(JsonValue::as_array)
            .is_some_and(|themes| {
                themes
                    .iter()
                    .any(|theme| theme.get("name").and_then(JsonValue::as_str) == Some(name))
            });
        if !known {
            return ThemeSetResult::NotFound;
        }
        js.set_current_theme(name);
        js.push_notification(Notification::SetTheme(name.to_owned()));
        ThemeSetResult::Applied
    }

    fn tools_expanded(&self) -> bool {
        // The JS face's `ctx.ui.getToolsExpanded` reads the SAME runtime cell
        // the TUI clones for Ctrl+O and tool-block rendering, so a native
        // read observes a live TUI toggle without a second copy.
        self.js().is_some_and(ExtensionHandle::tools_expanded)
    }

    fn set_tools_expanded(&self, expanded: bool) {
        // `ExtensionHandle::set_tools_expanded` writes the runtime cell the JS
        // host fn also writes; the TUI's drain sees the change on its next
        // tick (`tools_expanded_seen`) and restyles the transcript.
        if let Some(js) = self.js() {
            js.set_tools_expanded(expanded);
        }
    }

    fn on_terminal_input(
        &self,
        handler: Arc<dyn crate::plugins::services::TerminalInputHandler>,
    ) -> crate::plugins::services::Subscription {
        // The native half of upstream `ctx.ui.onTerminalInput`: the handler
        // joins the host's registration-order registry, which the TUI's input
        // producer consults on the same `terminal_input` dispatch as the JS
        // face. No host (or a host bound by an older build) keeps the documented
        // no-op subscription.
        match self.host() {
            Some(host) => host.on_terminal_input(handler),
            None => crate::plugins::services::Subscription::noop(),
        }
    }
}
