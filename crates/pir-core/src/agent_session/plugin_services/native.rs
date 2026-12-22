use super::*;

/// Parse one CLI `--flag[=value]` argument against the registered flag type
/// (the native twin of the extension loader's parser).
pub(super) fn parse_flag_value(flag_type: &str, raw: &str) -> Option<FlagValue> {
    match flag_type {
        "boolean" => match raw {
            "" | "true" => Some(FlagValue::Bool(true)),
            "false" => Some(FlagValue::Bool(false)),
            _ => None,
        },
        _ if raw.is_empty() => None,
        _ => Some(FlagValue::Str(raw.to_owned())),
    }
}

// ---------------------------------------------------------------------------
// RendererService / CompletionService (native registries shared per host)
// ---------------------------------------------------------------------------

/// One host's native renderer + completion registries.
///
/// The registries are host-scoped, not binding-scoped: [`shared_native_registries`]
/// keeps one weak cell per `PluginHost` address, so calling `bind_context`
/// again for the same host (the documented invalidation seam) reuses the
/// registrations instead of dropping them. A dropped host removes the cell on
/// the next lookup (no strong reference is held here, so the session/host
/// cycle rule stays intact).
#[derive(Default)]
pub(super) struct NativeRegistries {
    message_renderers: RwLock<HashMap<String, Arc<dyn MessageRenderer>>>,
    entry_renderers: RwLock<HashMap<String, Arc<dyn EntryRenderer>>>,
    markdown_transformers: RwLock<Vec<Arc<dyn MarkdownTransformer>>>,
    tool_renderers: RwLock<HashMap<String, Vec<Arc<dyn ToolRendererResolver>>>>,
    tool_fallback_renderers: RwLock<Vec<Arc<dyn ToolRendererResolver>>>,
    argument_completions: RwLock<HashMap<String, Arc<dyn ArgumentCompletions>>>,
    autocomplete_providers: RwLock<Vec<Arc<dyn AutocompleteProvider>>>,
    /// Native factory widgets in registration order (a key keeps its position
    /// on re-registration, matching the TUI cache's insertion order). The
    /// host-scoped cell is shared by `LiveUiService` (writes) and
    /// `NativeRendererService` (reads), so the TUI resolves the exact factory
    /// the plugin assigned.
    widget_factories: RwLock<Vec<(String, NativeWidgetFactory)>>,
    /// The native footer factory slot (`None` = no native registration).
    footer_factory: RwLock<Option<Arc<dyn BarFactory>>>,
    /// The native header factory slot (`None` = no native registration).
    header_factory: RwLock<Option<Arc<dyn BarFactory>>>,
    /// Native custom-overlay registrations awaiting their `DialogRequest`
    /// (`ctx.ui.custom`): dialog id → component. `LiveUiService::custom`
    /// writes one; the TUI takes it when it admits the request. One entry per
    /// in-flight request — no second overlay store lives in the TUI.
    overlay_components: RwLock<HashMap<u64, Arc<dyn OverlayComponent>>>,
}

/// One native widget factory registration: the factory plus its placement.
pub(super) struct NativeWidgetFactory {
    factory: Arc<dyn WidgetFactory>,
    placement: WidgetPlacement,
}

impl NativeRegistries {
    /// Register (or replace, keeping its slot position) one native widget
    /// factory. Last registration per key wins.
    pub(super) fn set_widget(
        &self,
        key: &str,
        factory: Arc<dyn WidgetFactory>,
        placement: WidgetPlacement,
    ) {
        let mut widgets = self
            .widget_factories
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, slot)) = widgets.iter_mut().find(|(slot, _)| slot == key) {
            *slot = NativeWidgetFactory { factory, placement };
        } else {
            widgets.push((key.to_owned(), NativeWidgetFactory { factory, placement }));
        }
    }

    /// Retire a native widget factory. Returns whether the native face owned
    /// the key (the caller uses that to decide between the JS fallback and the
    /// widget removal notification).
    pub(super) fn remove_widget(&self, key: &str) -> bool {
        let mut widgets = self
            .widget_factories
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = widgets.len();
        widgets.retain(|(slot, _)| slot != key);
        widgets.len() != before
    }

    /// Install/clear the native footer slot. Returns whether a native
    /// registration was present before the call.
    pub(super) fn set_footer(&self, factory: Option<Arc<dyn BarFactory>>) -> bool {
        let mut slot = self
            .footer_factory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let was_registered = slot.is_some();
        *slot = factory;
        was_registered
    }

    /// Install/clear the native header slot. Returns whether a native
    /// registration was present before the call.
    pub(super) fn set_header(&self, factory: Option<Arc<dyn BarFactory>>) -> bool {
        let mut slot = self
            .header_factory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let was_registered = slot.is_some();
        *slot = factory;
        was_registered
    }

    pub(super) fn has_widgets(&self) -> bool {
        !self
            .widget_factories
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    pub(super) fn has_widget(&self, key: &str) -> bool {
        self.widget_factories
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|(slot, _)| slot == key)
    }

    pub(super) fn widget_placement(&self, key: &str) -> Option<WidgetPlacement> {
        self.widget_factories
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(slot, _)| slot == key)
            .map(|(_, registration)| registration.placement)
    }

    pub(super) fn has_footer(&self) -> bool {
        self.footer_factory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    pub(super) fn has_header(&self) -> bool {
        self.header_factory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Store the component a native `ctx.ui.custom` request will show.
    pub(super) fn set_overlay_component(&self, id: u64, component: Arc<dyn OverlayComponent>) {
        self.overlay_components
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, component);
    }

    /// Take the component for `id` (one registration, one overlay).
    fn take_overlay_component(&self, id: u64) -> Option<Arc<dyn OverlayComponent>> {
        self.overlay_components
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id)
    }

    /// Drop a registration that never surfaced (cancelled/timeout), disposing
    /// the component exactly once.
    pub(super) fn remove_overlay_component(&self, id: u64) {
        let component = self.take_overlay_component(id);
        if let Some(component) = component {
            catch_native_callback("custom overlay component", || component.dispose());
        }
    }

    /// Render one native widget factory. `None` = not registered or the
    /// factory panicked (isolated; the caller falls back to the JS face).
    fn render_widget(&self, key: &str, context: &FactoryRenderContext<'_>) -> Option<Vec<String>> {
        let factory = self
            .widget_factories
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(slot, _)| slot == key)
            .map(|(_, registration)| Arc::clone(&registration.factory))?;
        catch_native_callback("widget factory", || factory.render(context))
    }

    fn render_footer(&self, context: &FactoryRenderContext<'_>) -> Option<Vec<String>> {
        let factory = self
            .footer_factory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        catch_native_callback("footer factory", || factory.render(context))
    }

    fn render_header(&self, context: &FactoryRenderContext<'_>) -> Option<Vec<String>> {
        let factory = self
            .header_factory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        catch_native_callback("header factory", || factory.render(context))
    }
}

/// Weak per-host registry cells: `PluginHost` address → registries. Pruned on
/// every lookup; no strong references, so a dropped host is collectable.
type NativeRegistryCells = Mutex<HashMap<usize, Weak<NativeRegistries>>>;

fn native_registry_cells() -> &'static NativeRegistryCells {
    static CELLS: OnceLock<NativeRegistryCells> = OnceLock::new();
    CELLS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Get (or create) the native registries for one host.
pub(super) fn shared_native_registries(host: &Arc<PluginHost>) -> Arc<NativeRegistries> {
    let key = Arc::as_ptr(host) as usize;
    let mut cells = native_registry_cells()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cells.retain(|_, weak| weak.strong_count() > 0);
    if let Some(registries) = cells.get(&key).and_then(Weak::upgrade) {
        return registries;
    }
    let registries = Arc::new(NativeRegistries::default());
    cells.insert(key, Arc::downgrade(&registries));
    registries
}

/// Run one native plugin callback with panic isolation. A panicking renderer
/// or completion provider is logged and reported as "unhandled"/empty, so the
/// caller falls back to the JS/built-in path instead of unwinding through the
/// TUI frame or the completion dispatcher.
pub(super) fn catch_native_callback<T>(
    what: &'static str,
    callback: impl FnOnce() -> T,
) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)) {
        Ok(value) => Some(value),
        Err(_) => {
            tracing::error!(
                callback = what,
                "native plugin callback panicked; isolating"
            );
            None
        }
    }
}

/// Await one native completion future with panic isolation.
pub(super) async fn catch_native_completion(
    future: ServiceFuture<'static, Vec<AutocompleteItem>>,
) -> Vec<AutocompleteItem> {
    use futures_util::FutureExt;
    match std::panic::AssertUnwindSafe(future).catch_unwind().await {
        Ok(items) => items,
        Err(_) => {
            tracing::error!("native completion provider panicked; isolating");
            Vec::new()
        }
    }
}

/// Append `next` suggestions, keeping the first item per `value` (the same
/// prefix dedupe the TUI applies when it merges the JS chain).
pub(super) fn merge_native_items(
    mut items: Vec<AutocompleteItem>,
    next: Vec<AutocompleteItem>,
) -> Vec<AutocompleteItem> {
    let mut seen: std::collections::HashSet<String> =
        items.iter().map(|item| item.value.clone()).collect();
    for item in next {
        if seen.insert(item.value.clone()) {
            items.push(item);
        }
    }
    items
}

/// Whether a tool's extra metadata declares a live JS renderer (upstream
/// `ToolDefinition.renderCall`/`renderResult`).
pub(super) fn tool_extra_has_renderers(extra: JsonValue) -> bool {
    extra.get("renderCall").and_then(JsonValue::as_bool) == Some(true)
        || extra.get("renderResult").and_then(JsonValue::as_bool) == Some(true)
}

/// Whether the render request carries no settled output yet (the tool block is
/// still on its call half).
pub(super) fn tool_render_result_is_empty(result: &JsonValue) -> bool {
    result
        .get("output")
        .and_then(JsonValue::as_str)
        .is_none_or(str::is_empty)
}

/// Live native renderer registry.
pub(super) struct NativeRendererService {
    pub(super) registries: Arc<NativeRegistries>,
    /// The JS runtime face: a tool's own `renderCall`/`renderResult` live in
    /// QuickJS and are dispatched through the actor mailbox, not the native
    /// registries (upstream `ToolDefinition.renderCall`/`renderResult`).
    pub(super) js: Option<ExtensionHandle>,
}

impl RendererService for NativeRendererService {
    fn register_message(&self, custom_type: &str, renderer: Arc<dyn MessageRenderer>) {
        // First registration per custom type wins (the JS registry's rule).
        self.registries
            .message_renderers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(custom_type.to_owned())
            .or_insert(renderer);
    }

    fn register_entry(&self, custom_type: &str, renderer: Arc<dyn EntryRenderer>) {
        self.registries
            .entry_renderers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(custom_type.to_owned())
            .or_insert(renderer);
    }

    fn register_markdown(&self, transformer: Arc<dyn MarkdownTransformer>) {
        self.registries
            .markdown_transformers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(transformer);
    }

    fn register_tool(&self, tool_name: Option<&str>, resolver: Arc<dyn ToolRendererResolver>) {
        match tool_name {
            Some(tool_name) => self
                .registries
                .tool_renderers
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(tool_name.to_owned())
                .or_default()
                .push(resolver),
            None => self
                .registries
                .tool_fallback_renderers
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(resolver),
        }
    }

    fn has(&self, kind: RendererKind, key: &str) -> bool {
        match kind {
            RendererKind::Message => self
                .registries
                .message_renderers
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(key),
            RendererKind::Entry => self
                .registries
                .entry_renderers
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(key),
            RendererKind::Markdown => !self
                .registries
                .markdown_transformers
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            RendererKind::Tool => {
                self.registries
                    .tool_renderers
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains_key(key)
                    // A tool's own renderCall/renderResult (JS face) also
                    // makes the slot renderable.
                    || self
                        .js
                        .as_ref()
                        .and_then(|handle| handle.tool_extra(key))
                        .is_some_and(tool_extra_has_renderers)
                    || !self
                        .registries
                        .tool_fallback_renderers
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .is_empty()
            }
            // Native factory slots written by `LiveUiService`; the TUI
            // resolves them through the factory renderer below, before the JS
            // `__pir_callRenderer` bridge.
            RendererKind::Widget => self.registries.has_widget(key),
            RendererKind::Footer => self.registries.has_footer(),
            RendererKind::Header => self.registries.has_header(),
        }
    }

    fn has_native_factories(&self) -> bool {
        self.registries.has_widgets()
            || self.registries.has_footer()
            || self.registries.has_header()
    }

    // -- native custom overlay components (`ctx.ui.custom`) -------------------
    //
    // The TUI resolves `DialogRequest { kind: "custom", options.component }`
    // by taking the component here when the key names a native registration
    // (`options.component` = `native:<dialog id>`); otherwise the request is
    // the JS face's and the prelude's component key is used. One registry,
    // one lookup, whichever face opened the overlay.
    fn has_overlay_component(&self, id: u64) -> bool {
        self.registries
            .overlay_components
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&id)
    }

    fn take_overlay_component(&self, id: u64) -> Option<Arc<dyn OverlayComponent>> {
        self.registries.take_overlay_component(id)
    }

    fn widget_placement(&self, key: &str) -> Option<WidgetPlacement> {
        self.registries.widget_placement(key)
    }

    fn render_widget(&self, key: &str, context: &FactoryRenderContext<'_>) -> Option<Vec<String>> {
        self.registries.render_widget(key, context)
    }

    fn render_footer(&self, context: &FactoryRenderContext<'_>) -> Option<Vec<String>> {
        self.registries.render_footer(context)
    }

    fn render_header(&self, context: &FactoryRenderContext<'_>) -> Option<Vec<String>> {
        self.registries.render_header(context)
    }

    fn render_message(
        &self,
        custom_type: &str,
        message: &JsonValue,
        width: usize,
    ) -> RendererOutcome {
        let renderer = self
            .registries
            .message_renderers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(custom_type)
            .cloned();
        match renderer {
            Some(renderer) => {
                catch_native_callback("message renderer", || renderer.render(message, width))
                    .unwrap_or_default()
            }
            None => RendererOutcome::default(),
        }
    }

    fn render_entry(&self, custom_type: &str, entry: &JsonValue, width: usize) -> RendererOutcome {
        let renderer = self
            .registries
            .entry_renderers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(custom_type)
            .cloned();
        match renderer {
            Some(renderer) => {
                catch_native_callback("entry renderer", || renderer.render(entry, width))
                    .unwrap_or_default()
            }
            None => RendererOutcome::default(),
        }
    }

    fn transform_markdown(&self, markdown: &str) -> Option<String> {
        self.transform_markdown_with_context(markdown, &MarkdownTransformContext::default())
    }

    fn transform_markdown_with_context(
        &self,
        markdown: &str,
        context: &MarkdownTransformContext,
    ) -> Option<String> {
        let transformers: Vec<Arc<dyn MarkdownTransformer>> = self
            .registries
            .markdown_transformers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if transformers.is_empty() {
            return None;
        }
        let mut text = markdown.to_string();
        let mut changed = false;
        for transformer in transformers {
            // `None` keeps the current text; `Some` feeds the next
            // transformer in registration order.
            if let Some(Some(next)) = catch_native_callback("markdown transformer", || {
                transformer.transform_with_context(&text, context)
            }) {
                text = next;
                changed = true;
            }
        }
        changed.then_some(text)
    }

    fn markdown_transformer_count(&self) -> usize {
        self.registries
            .markdown_transformers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    fn render_tool(&self, request: &ToolRenderRequest<'_>) -> RendererOutcome {
        self.render_tool_with_shell(request).outcome
    }

    fn render_tool_with_shell(&self, request: &ToolRenderRequest<'_>) -> RendererCallOutcome {
        let mut resolvers = self
            .registries
            .tool_renderers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(request.tool_name)
            .cloned()
            .unwrap_or_default();
        resolvers.extend(
            self.registries
                .tool_fallback_renderers
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .cloned(),
        );
        for resolver in resolvers {
            let outcome = match catch_native_callback("tool renderer", || {
                resolver.render_with_shell(request)
            }) {
                Some(outcome) => outcome,
                None => continue,
            };
            if !outcome.is_unhandled() {
                return outcome;
            }
        }
        // The tool's own `renderCall`/`renderResult` (JS face). Native
        // resolvers run first; an unhandled outcome delegates here exactly
        // like upstream's renderer chain. The split between the two kinds is
        // observable only through the result payload: a settled block renders
        // `result`, a running call renders `call`.
        if let Some(js) = &self.js {
            if let Some(extra) = js.tool_extra(request.tool_name) {
                let has_call = extra.get("renderCall").and_then(JsonValue::as_bool) == Some(true);
                let has_result =
                    extra.get("renderResult").and_then(JsonValue::as_bool) == Some(true);
                let settled = !tool_render_result_is_empty(request.result);
                let render_kind = match (has_result, has_call) {
                    (true, _) if settled => "result",
                    (true, false) => "result",
                    (false, true) => "call",
                    _ => return RendererCallOutcome::default(),
                };
                let payload = serde_json::json!({
                    "args": request.args,
                    "result": request.result,
                    "isError": request.is_error,
                    "width": request.width,
                });
                if let Ok(outcome) = js.call_tool_renderer_sync_full(
                    request.tool_name,
                    render_kind,
                    &payload,
                    // Matches the TUI's bounded renderer call; the actor
                    // mailbox enforces its own long-call budget.
                    std::time::Duration::from_secs(2),
                ) {
                    if !outcome.is_unhandled() {
                        return outcome;
                    }
                }
            }
        }
        RendererCallOutcome::default()
    }
}

/// Live native completion registry.
pub(super) struct NativeCompletionService {
    pub(super) registries: Arc<NativeRegistries>,
}

impl CompletionService for NativeCompletionService {
    fn register_argument(&self, command: &str, provider: Arc<dyn ArgumentCompletions>) {
        // First registration per command wins (the JS lookup's rule: first
        // extension in load order that registered the command).
        self.registries
            .argument_completions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(command.to_owned())
            .or_insert(provider);
    }

    fn register_provider(&self, provider: Arc<dyn AutocompleteProvider>) {
        self.registries
            .autocomplete_providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(provider);
    }

    fn has_argument_provider(&self, command: &str) -> bool {
        self.registries
            .argument_completions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(command)
    }

    fn has_providers(&self) -> bool {
        !self
            .registries
            .autocomplete_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    fn argument_completions(
        &self,
        command: &str,
        prefix: &str,
    ) -> ServiceFuture<'static, Vec<AutocompleteItem>> {
        let provider = self
            .registries
            .argument_completions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(command)
            .cloned();
        let prefix = prefix.to_owned();
        Box::pin(async move {
            match provider {
                Some(provider) => catch_native_completion(provider.complete(&prefix)).await,
                None => Vec::new(),
            }
        })
    }

    fn suggest(
        &self,
        context: &CompletionContext,
    ) -> ServiceFuture<'static, Vec<AutocompleteItem>> {
        let providers: Vec<Arc<dyn AutocompleteProvider>> = self
            .registries
            .autocomplete_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let context = context.clone();
        Box::pin(async move {
            let mut merged = Vec::new();
            // Registration order; one failing/panicking provider contributes
            // nothing and never skips the providers after it.
            for provider in providers {
                let items = catch_native_completion(provider.suggest(&context)).await;
                merged = merge_native_items(merged, items);
            }
            merged
        })
    }
}

// ---------------------------------------------------------------------------
// StatusService
// ---------------------------------------------------------------------------

/// Live status cells: one insertion-ordered map, one bounded lock write per
/// `set_status`, and an `Arc` snapshot per read. A repeated `set_status` for
/// one key overwrites in place (latest set wins) and keeps its position, so a
/// footer renders a stable order.
///
/// Lock discipline: `cells` is a leaf lock. Every method holds it only for the
/// duration of a `Vec` update/scan and never calls plugin or host code while
/// it is held, so a status consumer (including a plugin callback that polls
/// [`StatusService::statuses`] and then writes a cell) cannot re-enter the
/// lock or invert an order with another lock. [`PluginHost::statuses`] reads
/// this map once after collecting the polled plugin entries; there is no
/// callback path inside the service to deadlock with.
#[derive(Default)]
pub(super) struct NativeStatusService {
    cells: Mutex<Vec<StatusEntry>>,
}

impl StatusService for NativeStatusService {
    fn set_status(&self, key: &str, text: Option<&str>) {
        let mut cells = self
            .cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match cells.iter().position(|(cell, _)| cell.as_ref() == key) {
            Some(index) => match text {
                Some(text) => cells[index].1 = Arc::from(text),
                None => {
                    cells.remove(index);
                }
            },
            None => {
                if let Some(text) = text {
                    cells.push((Arc::from(key), Arc::from(text)));
                }
            }
        }
    }

    fn statuses(&self) -> StatusSnapshot {
        Arc::from(
            self.cells
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
    }

    fn status(&self, key: &str) -> Option<Arc<str>> {
        self.cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(cell, _)| cell.as_ref() == key)
            .map(|(_, text)| Arc::clone(text))
    }
}

// ---------------------------------------------------------------------------
// EventService (`pi.events` bus)
// ---------------------------------------------------------------------------

/// The `pi.events` bus: synchronous, per-channel subscriber lists.
///
/// Ordering contract: callbacks run inline on the emitting thread in
/// subscription order (FIFO per subscriber); there is no ordering guarantee
/// across subscribers or channels beyond that. The fan-out is bounded at
/// [`MAX_EVENT_SUBSCRIBERS_PER_CHANNEL`] subscribers per channel.
///
/// Panic isolation: each callback runs inside
/// [`std::panic::catch_unwind`], so a panicking subscriber is logged and the
/// remaining subscribers still receive the event. The subscriber list is
/// cloned and the channel lock released before any callback runs, so a panic
/// can neither poison the mutex nor unwind into the emitting plugin/tool.
#[derive(Default)]
pub(super) struct NativeEventBus {
    channels: EventChannels,
    next_subscription: AtomicU64,
}

impl EventService for NativeEventBus {
    fn emit(&self, channel: &str, data: JsonValue) {
        // Clone the callback `Arc`s under the lock, release it, then invoke:
        // a callback may subscribe/emit/cancel without deadlocking, and a
        // panic cannot poison the map's mutex because it is not held here.
        let callbacks: Vec<EventCallback> = self
            .channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(channel)
            .map(|subscribers| {
                subscribers
                    .iter()
                    .map(|(_, callback)| Arc::clone(callback))
                    .collect()
            })
            .unwrap_or_default();
        let data = &data;
        for callback in callbacks {
            // A subscriber is plugin-authored native code: isolate its panic
            // so it neither unwinds into the caller nor skips later
            // subscribers. Delivery order is unchanged.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(data))).is_err() {
                tracing::error!(
                    channel,
                    "plugin event-bus subscriber panicked; continuing delivery"
                );
            }
        }
    }

    fn subscribe(&self, channel: &str, callback: EventCallback) -> Subscription {
        let id = self.next_subscription.fetch_add(1, Ordering::Relaxed);
        let channels = Arc::clone(&self.channels);
        {
            let mut channels_guard = channels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let subscribers = channels_guard.entry(channel.to_owned()).or_default();
            if subscribers.len() >= MAX_EVENT_SUBSCRIBERS_PER_CHANNEL {
                // Bounded fan-out: refuse instead of growing without limit.
                return Subscription::noop();
            }
            subscribers.push((id, callback));
        }
        let channel = channel.to_owned();
        Subscription::new(move || {
            let mut channels_guard = channels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(subscribers) = channels_guard.get_mut(&channel) {
                subscribers.retain(|(subscription, _)| *subscription != id);
                if subscribers.is_empty() {
                    channels_guard.remove(&channel);
                }
            }
        })
    }
}
