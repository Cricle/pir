//! `/mode foreman` / `/mode normal`: the user-triggered foreman mode.
//!
//! The mode is implemented as a separate native builtin; these tests pin the
//! four contracts that keep it isolated from the existing subagent tool:
//!
//! 1. it registers a command, never a model-visible tool;
//! 2. foreman adds a prompt section and blocks every non-allowlisted direct
//!    tool, while normal leaves the payload untouched;
//! 3. mode state is per-plugin-instance, so worker child sessions start
//!    normal and keep their full tool surface;
//! 4. busy sessions and sessions without `subagent` cannot enter foreman.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::{json, Value};

use pir::plugins::services::{
    CustomMessage, DeliverAs, DialogOptions, EventCallback, EventService, ExtensionMode,
    MessageService, NotifyLevel, PluginServices, SelectOption, SendMessageOptions,
    SendUserMessageOptions, ServiceFuture, ServiceResult, SessionService, StatusService,
    Subscription, ToolInfo, UiService, UserContent,
};
use pir::plugins::{
    instantiate_builtin, AgentPlugin, EventInterest, PluginHost, PluginRegistrations,
    RegistrationContext,
};

#[derive(Default)]
struct FakeStatus {
    cells: Mutex<Vec<(String, String)>>,
}

impl FakeStatus {
    fn text(&self, key: &str) -> Option<String> {
        self.cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(cell, _)| cell == key)
            .map(|(_, text)| text.clone())
    }
}

impl StatusService for FakeStatus {
    fn set_status(&self, key: &str, text: Option<&str>) {
        let mut cells = self
            .cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match text {
            Some(text) => {
                if let Some((_, slot)) = cells.iter_mut().find(|(cell, _)| cell == key) {
                    *slot = text.to_owned();
                } else {
                    cells.push((key.to_owned(), text.to_owned()));
                }
            }
            None => cells.retain(|(cell, _)| cell != key),
        }
    }
}

struct FakeUi {
    notices: Mutex<Vec<String>>,
    /// Prefix of the option value to select (e.g. "approve" or "deny").
    select_prefix: Mutex<Option<String>>,
    /// Per-call overrides consumed before `select_prefix` (review → approve).
    select_script: Mutex<Vec<String>>,
    select_values: Mutex<Vec<String>>,
    last_select_title: Mutex<Option<String>>,
    /// `(title, prefill)` of every editor dialog opened.
    editor_requests: Mutex<Vec<(String, String)>>,
    /// Text the next editor call returns (`Ok(Some(text))`). `None` keeps the
    /// dismissed-editor behaviour (`Ok(None)`).
    editor_reply: Mutex<Option<String>>,
    /// Every static widget registration: `(key, lines, placement)`.
    static_widgets: Mutex<Vec<(String, Vec<String>, pir::plugins::services::WidgetPlacement)>>,
    /// Every factory widget registration: `(key, factory, placement)`.
    factory_widgets: Mutex<
        Vec<(
            String,
            Arc<dyn pir::plugins::services::WidgetFactory>,
            pir::plugins::services::WidgetPlacement,
        )>,
    >,
    /// Keys cleared through `clear_widget`.
    cleared_widgets: Mutex<Vec<String>>,
    /// Number of `ctx.ui.custom` opens, so the panel's opener can be
    /// asserted without a terminal.
    custom_opens: Mutex<u32>,
    /// Raw key chunks for the next `custom` overlay, consumed in order. Empty
    /// keeps the historical "the user dismissed the panel" behaviour.
    panel_keys: Mutex<Vec<String>>,
    /// When true, `custom` fails as an unimplemented service, which is the
    /// phone-bridge/scripted-host case `/approvals` still serves with the
    /// selector menu.
    custom_unavailable: Mutex<bool>,
    /// The last component's first frame, rendered before any scripted key:
    /// the screen the user actually opens, which a decision closes.
    panel_rows_at_open: Mutex<Vec<String>>,
}

impl Default for FakeUi {
    fn default() -> Self {
        Self {
            notices: Mutex::new(Vec::new()),
            select_prefix: Mutex::new(None),
            select_script: Mutex::new(Vec::new()),
            select_values: Mutex::new(Vec::new()),
            last_select_title: Mutex::new(None),
            editor_requests: Mutex::new(Vec::new()),
            editor_reply: Mutex::new(None),
            static_widgets: Mutex::new(Vec::new()),
            factory_widgets: Mutex::new(Vec::new()),
            cleared_widgets: Mutex::new(Vec::new()),
            custom_opens: Mutex::new(0),
            panel_keys: Mutex::new(Vec::new()),
            custom_unavailable: Mutex::new(false),
            panel_rows_at_open: Mutex::new(Vec::new()),
        }
    }
}

impl FakeUi {
    fn notices(&self) -> Vec<String> {
        self.notices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The option values of the last `select` call, in order.
    fn last_select_values(&self) -> Vec<String> {
        self.select_values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The last factory registered under `key`, if any.
    fn factory(&self, key: &str) -> Option<Arc<dyn pir::plugins::services::WidgetFactory>> {
        self.factory_widgets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .rev()
            .find(|(cell, _, _)| cell == key)
            .map(|(_, factory, _)| Arc::clone(factory))
    }

    /// Render the last factory registered under `key` at `width`.
    fn widget_at(&self, key: &str, width: usize) -> Option<Vec<String>> {
        let factory = self.factory(key)?;
        Some(
            factory.render(&pir::plugins::services::FactoryRenderContext {
                width,
                height: None,
                theme: None,
                footer_data: None,
                request_render: None,
            }),
        )
    }

    /// The last static registration under `key`, if any.
    fn static_widget(&self, key: &str) -> Option<Vec<String>> {
        self.static_widgets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .rev()
            .find(|(cell, _, _)| cell == key)
            .map(|(_, lines, _)| lines.clone())
    }

    fn factory_placement(&self, key: &str) -> Option<pir::plugins::services::WidgetPlacement> {
        self.factory_widgets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .rev()
            .find(|(cell, _, _)| cell == key)
            .map(|(_, _, placement)| *placement)
    }

    fn was_cleared(&self, key: &str) -> bool {
        self.cleared_widgets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|cell| cell == key)
    }

    fn custom_opens(&self) -> u32 {
        *self
            .custom_opens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Select the first option whose value starts with `prefix`.
    fn selecting(prefix: &str) -> Arc<Self> {
        let ui = Arc::new(Self::default());
        *ui.select_prefix.lock().unwrap() = Some(prefix.to_owned());
        ui
    }

    /// [`Self::selecting`] on a host whose `ctx.ui.custom` is unavailable: the
    /// `/approvals` selector fallback.
    fn selecting_without_custom(prefix: &str) -> Arc<Self> {
        let ui = Self::selecting(prefix);
        *ui.custom_unavailable.lock().unwrap() = true;
        ui
    }

    /// Drive the next `ctx.ui.custom` overlay with these raw key chunks, in
    /// order (`"a"`, `"d"`, `"r"`, `"w"`, `"\u{1b}"`, arrows).
    fn with_panel_keys(keys: &[&str]) -> Arc<Self> {
        let ui = Arc::new(Self::default());
        *ui.panel_keys.lock().unwrap() = keys.iter().map(|key| (*key).to_owned()).collect();
        ui
    }

    /// The first frame the last `custom` overlay painted, before any key.
    fn panel_rows_at_open(&self) -> Vec<String> {
        self.panel_rows_at_open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl UiService for FakeUi {
    fn notify(&self, _level: NotifyLevel, message: &str) {
        self.notices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(message.to_owned());
    }

    fn select(
        &self,
        title: &str,
        options: &[SelectOption],
        _dialog: DialogOptions,
    ) -> ServiceFuture<'static, ServiceResult<Option<String>>> {
        *self.last_select_title.lock().unwrap() = Some(title.to_owned());
        *self.select_values.lock().unwrap() = options.iter().map(|o| o.value.clone()).collect();
        let scripted = {
            let mut script = self.select_script.lock().unwrap();
            if script.is_empty() {
                None
            } else {
                Some(script.remove(0))
            }
        };
        let prefix = scripted.or_else(|| self.select_prefix.lock().unwrap().clone());
        let choice = prefix.and_then(|prefix| {
            options
                .iter()
                .find(|o| o.value.starts_with(&prefix))
                .map(|o| o.value.clone())
        });
        Box::pin(async move { Ok(choice) })
    }

    fn editor(
        &self,
        title: &str,
        prefill: Option<&str>,
        _dialog: DialogOptions,
    ) -> ServiceFuture<'static, ServiceResult<Option<String>>> {
        self.editor_requests
            .lock()
            .unwrap()
            .push((title.to_owned(), prefill.unwrap_or_default().to_owned()));
        // A scripted reply (the deny-with-feedback flow); otherwise the
        // dismissed-editor behaviour (`Ok(None)`) the review tests rely on.
        let reply = self
            .editor_reply
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Box::pin(async move { Ok(reply) })
    }

    fn set_widget_static(
        &self,
        key: &str,
        lines: &[String],
        placement: pir::plugins::services::WidgetPlacement,
    ) {
        self.static_widgets
            .lock()
            .unwrap()
            .push((key.to_owned(), lines.to_vec(), placement));
    }

    fn clear_widget(&self, key: &str) {
        self.cleared_widgets.lock().unwrap().push(key.to_owned());
    }

    fn set_widget(
        &self,
        key: &str,
        factory: Arc<dyn pir::plugins::services::WidgetFactory>,
        placement: pir::plugins::services::WidgetPlacement,
    ) {
        self.factory_widgets
            .lock()
            .unwrap()
            .push((key.to_owned(), factory, placement));
    }

    fn custom(
        &self,
        factory: Arc<dyn pir::plugins::services::OverlayComponentFactory>,
        _options: DialogOptions,
    ) -> ServiceFuture<'static, ServiceResult<Option<Value>>> {
        *self.custom_opens.lock().unwrap() += 1;
        if *self.custom_unavailable.lock().unwrap() {
            return Box::pin(async {
                Err(pir::plugins::services::PluginServiceError::unavailable(
                    "ui",
                ))
            });
        }
        // Build the component the production host would paint, then replay
        // the scripted keys through its own input path. The done callback is
        // captured instead of resolving a live dialog cell, so a decision is
        // observable synchronously and a keyless call keeps the historical
        // "dismissed" (`None`) result.
        let recorded: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&recorded);
        let done: pir::plugins::services::OverlayDone = Arc::new(move |value| {
            *sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(value);
        });
        let component = factory.create(done);
        if let Some(component) = component.as_ref() {
            // The frame the user opens, before the scripted keys decide it.
            *self
                .panel_rows_at_open
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                component.render(&pir::plugins::services::FactoryRenderContext {
                    width: 100,
                    height: None,
                    theme: None,
                    footer_data: None,
                    request_render: None,
                });
            let keys = std::mem::take(&mut *self.panel_keys.lock().unwrap());
            for key in keys {
                component.handle_input(&key);
            }
        }
        let value = recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Box::pin(async move { Ok(value) })
    }
}

/// Captures follow-up user messages sent by the approval flow.
#[derive(Default)]
struct FakeMessages {
    sent: Mutex<Vec<(String, Option<DeliverAs>)>>,
    custom: Mutex<Vec<(String, Option<DeliverAs>)>>,
}

impl FakeMessages {
    fn sent(&self) -> Vec<(String, Option<DeliverAs>)> {
        self.sent.lock().unwrap().clone()
    }

    fn custom(&self) -> Vec<(String, Option<DeliverAs>)> {
        self.custom.lock().unwrap().clone()
    }
}

impl MessageService for FakeMessages {
    fn send_message(&self, message: CustomMessage, options: SendMessageOptions) {
        let text = message.content.as_str().unwrap_or_default().to_owned();
        self.custom.lock().unwrap().push((text, options.deliver_as));
    }

    fn send_user_message(&self, content: UserContent, options: SendUserMessageOptions) {
        let text = match content {
            UserContent::Text(text) => text,
            UserContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n"),
        };
        self.sent.lock().unwrap().push((text, options.deliver_as));
    }
}

/// A synchronous in-memory event bus, matching the host's delivery contract:
/// `emit` calls every live subscriber of that channel in registration order.
/// A mode host only ever reaches the bus through this shape (it emits on the
/// plan channels and subscribes to `todos_progress`).
#[derive(Default)]
struct FakeBus {
    channels: Mutex<Vec<(String, Vec<EventCallback>)>>,
}

impl EventService for FakeBus {
    fn emit(&self, channel: &str, data: Value) {
        let callbacks: Vec<EventCallback> = self
            .channels
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == channel)
            .flat_map(|(_, callbacks)| callbacks.iter().cloned())
            .collect();
        for callback in callbacks {
            callback(&data);
        }
    }

    fn subscribe(&self, channel: &str, callback: EventCallback) -> Subscription {
        let mut channels = self.channels.lock().unwrap();
        if let Some((_, callbacks)) = channels.iter_mut().find(|(name, _)| name == channel) {
            callbacks.push(callback);
        } else {
            channels.push((channel.to_owned(), vec![callback]));
        }
        Subscription::noop()
    }
}

fn host_with_plan(
    session: Arc<FakeSession>,
    status: Arc<FakeStatus>,
    ui: Arc<FakeUi>,
    messages: Arc<FakeMessages>,
) -> (PluginHost, Arc<dyn AgentPlugin>) {
    // Plan mode is defined by `builtin:plan`: without it the host has no
    // definition to enter, and `submit_plan` is not registered at all.
    let plugins = mode_plugins();
    let plugin = Arc::clone(&plugins[0]);
    let host = PluginHost::build(None, plugins);
    host.bind_context(
        PluginServices::new()
            .with_session(session)
            .with_status(status)
            .with_ui(ui)
            .with_messages(messages)
            .build(),
    );
    (host, plugin)
}

struct FakeSession {
    idle: AtomicBool,
    active: Vec<String>,
    all: Vec<ToolInfo>,
    path: Option<PathBuf>,
    entries: RwLock<Option<Value>>,
    /// The host mode this fixture reports. `Headless` (the trait default) keeps
    /// every existing test on its historical behavior; a one-shot print host
    /// reports [`ExtensionMode::Print`] so the mode builtin can tell it apart
    /// from an SDK host that merely has no UI attached.
    mode: ExtensionMode,
    /// `SessionService::has_ui`. Separate from the bound `UiService`: the
    /// point of the print refusal is that this flag cannot distinguish a
    /// one-shot host from an embedded one, so a test must be able to set it
    /// independently of the mode.
    has_ui: AtomicBool,
}

const ALL_TOOLS: &[&str] = &[
    "submit_plan",
    "plan_step",
    "subagent",
    "read",
    "grep",
    "find",
    "ls",
    "tool_search",
    "todo",
    "bg_status",
    "bg_abort",
    "bash",
    "edit",
    "write",
    "codemode",
    "memory",
];

impl FakeSession {
    fn new(idle: bool, active: &[&str]) -> Arc<Self> {
        Self::build(idle, active, None)
    }

    fn with_path(idle: bool, active: &[&str], path: PathBuf) -> Arc<Self> {
        Self::build(idle, active, Some(path))
    }

    /// A session whose host reports `mode` — how a test distinguishes the
    /// one-shot print host from an SDK host that merely has no UI.
    fn with_host_mode(
        idle: bool,
        active: &[&str],
        path: PathBuf,
        mode: ExtensionMode,
    ) -> Arc<Self> {
        let mut session = Self::build(idle, active, Some(path));
        Arc::get_mut(&mut session).expect("fresh Arc").mode = mode;
        session
    }

    /// [`Self::with_host_mode`] with an explicit `has_ui`. The print host has
    /// no UI in practice; a test that supplies `true` proves the refusal does
    /// not depend on that flag.
    fn with_host_mode_and_ui(
        idle: bool,
        active: &[&str],
        path: PathBuf,
        mode: ExtensionMode,
        has_ui: bool,
    ) -> Arc<Self> {
        let session = Self::with_host_mode(idle, active, path, mode);
        session.has_ui.store(has_ui, Ordering::SeqCst);
        session
    }

    fn build(idle: bool, active: &[&str], path: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            idle: AtomicBool::new(idle),
            active: active.iter().map(|name| (*name).to_owned()).collect(),
            all: ALL_TOOLS
                .iter()
                .map(|name| {
                    serde_json::from_value(json!({ "name": name })).expect("tool info fixture")
                })
                .collect(),
            path,
            entries: RwLock::new(None),
            mode: ExtensionMode::Headless,
            has_ui: AtomicBool::new(false),
        })
    }

    fn set_idle(&self, idle: bool) {
        self.idle.store(idle, Ordering::SeqCst);
    }

    fn set_entries(&self, entries: Value) {
        *self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(entries);
    }
}

impl SessionService for FakeSession {
    fn is_idle(&self) -> bool {
        self.idle.load(Ordering::SeqCst)
    }

    fn mode(&self) -> ExtensionMode {
        self.mode.clone()
    }

    fn has_ui(&self) -> bool {
        self.has_ui.load(Ordering::SeqCst)
    }

    fn active_tools(&self) -> Arc<[Arc<str>]> {
        self.active
            .iter()
            .map(|name| Arc::<str>::from(name.as_str()))
            .collect::<Vec<_>>()
            .into()
    }

    fn all_tools(&self) -> Arc<[ToolInfo]> {
        self.all.clone().into()
    }

    fn session_path(&self) -> Option<Arc<std::path::Path>> {
        self.path.clone().map(Arc::from)
    }

    fn entries(&self) -> Option<Arc<Value>> {
        self.entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .map(Arc::new)
    }
}

/// Every plugin a session-mode host needs: the state owner plus the two mode
/// definitions. A build that loads only `mode` has no modes to enter, which the
/// registry tests pin separately.
fn mode_plugins() -> Vec<Arc<dyn AgentPlugin>> {
    vec![
        instantiate_builtin("mode").expect("mode builtin is compiled in"),
        instantiate_builtin("foreman").expect("foreman builtin is compiled in"),
        instantiate_builtin("plan").expect("plan builtin is compiled in"),
    ]
}

fn host_with(
    session: Arc<FakeSession>,
    status: Arc<FakeStatus>,
) -> (PluginHost, Arc<dyn AgentPlugin>) {
    let plugins = mode_plugins();
    let plugin = Arc::clone(&plugins[0]);
    let host = PluginHost::build(None, plugins);
    host.bind_context(
        PluginServices::new()
            .with_session(session)
            .with_status(status)
            .build(),
    );
    (host, plugin)
}

fn host_with_ui(
    session: Arc<FakeSession>,
    status: Arc<FakeStatus>,
    ui: Arc<FakeUi>,
) -> (PluginHost, Arc<dyn AgentPlugin>) {
    let plugins = mode_plugins();
    let plugin = Arc::clone(&plugins[0]);
    let host = PluginHost::build(None, plugins);
    host.bind_context(
        PluginServices::new()
            .with_session(session)
            .with_status(status)
            .with_ui(ui)
            .build(),
    );
    (host, plugin)
}

async fn emit_prompt(host: &PluginHost, with_options: bool) -> Value {
    let mut payload = if with_options {
        json!({
            "type": "before_agent_start",
            "messageType": "user",
            "prompt": "do the task",
            "systemPrompt": "base prompt",
            "systemPromptOptions": { "sections": {} }
        })
    } else {
        json!({
            "type": "before_agent_start",
            "messageType": "user",
            "prompt": "do the task",
            "systemPrompt": "base prompt"
        })
    };
    let outcome = host
        .emit("before_agent_start", &mut payload)
        .await
        .expect("emit before_agent_start");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    payload
}

/// The handler result, where `before_agent_start` injections land (they are
/// merged into the outcome, not the mutable event payload).
async fn emit_prompt_result(host: &PluginHost) -> Value {
    let mut payload = json!({
        "type": "before_agent_start",
        "messageType": "user",
        "prompt": "do the task",
        "systemPrompt": "base prompt",
        "systemPromptOptions": { "sections": {} }
    });
    let outcome = host
        .emit("before_agent_start", &mut payload)
        .await
        .expect("emit before_agent_start");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    outcome.result
}

async fn emit_tool(host: &PluginHost, tool: &str) -> Value {
    emit_tool_input(host, tool, "call-1", json!({})).await
}

/// The same `before_agent_start` shape with a caller-chosen prompt, for the
/// lane-selection tests where the prompt *is* the input under test.
async fn emit_prompt_text(host: &PluginHost, prompt: &str) -> Value {
    let mut payload = json!({
        "type": "before_agent_start",
        "messageType": "user",
        "prompt": prompt,
        "systemPrompt": "base prompt",
        "systemPromptOptions": { "sections": {} }
    });
    let outcome = host
        .emit("before_agent_start", &mut payload)
        .await
        .expect("emit before_agent_start");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    payload
}

/// Both halves of one `before_agent_start` dispatch: the mutated payload (where
/// `systemPromptOptions.sections` lands) and the handler result (where injected
/// custom messages land). The lane tests need both from the *same* dispatch
/// because the lane is chosen once.
async fn emit_prompt_text_both(host: &PluginHost, prompt: &str) -> (Value, Value) {
    let mut payload = json!({
        "type": "before_agent_start",
        "messageType": "user",
        "prompt": prompt,
        "systemPrompt": "base prompt",
        "systemPromptOptions": { "sections": {} }
    });
    let outcome = host
        .emit("before_agent_start", &mut payload)
        .await
        .expect("emit before_agent_start");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    (payload, outcome.result)
}

/// A prompt the sizer must classify **small**: one deliverable, no sequence,
/// one named file.
const SMALL_PROMPT: &str = "fix the duration parser in @src/duration.rs";

/// A prompt the sizer must classify **large**: four deliverables.
const LARGE_PROMPT: &str = "- fix the parser\n- add a regression test\n- update the docs\n- \
                            wire the check into CI";

async fn emit_tool_input(host: &PluginHost, tool: &str, call_id: &str, input: Value) -> Value {
    let mut payload = json!({
        "type": "tool_call",
        "toolCallId": call_id,
        "toolName": tool,
        "input": input
    });
    let outcome = host
        .emit("tool_call", &mut payload)
        .await
        .expect("emit tool_call");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    outcome.result
}

/// Submit evidence through the gate the way a foreman model does.
///
/// A `pass` that expects to be accepted must carry at least one `checks` row
/// and every row must cite a tool call (the gate rejects an uncited pass once
/// the judge passed); the caller names the calls its claim rests on. A
/// submission whose judge result is missing stays gated before grading, so
/// those fixtures may pass no citations.
async fn submit_evidence(
    host: &PluginHost,
    call_id: &str,
    verdict: &str,
    summary: &str,
    citations: &[&str],
) {
    let mut input = json!({ "verdict": verdict, "summary": summary });
    if !citations.is_empty() {
        input["checks"] = json!([{
            "claim": summary,
            "toolCallIds": citations,
        }]);
    }
    let result = emit_tool_input(host, "submit_evidence", call_id, input).await;
    assert_ne!(result, true, "submit_evidence must be accepted: {result}");
}

fn worker_input() -> Value {
    json!({ "agent": "worker", "task": "write the file" })
}

fn reviewer_input() -> Value {
    json!({ "agent": "reviewer", "task": "review the result" })
}

fn settle_payload(messages: Vec<Value>) -> Value {
    json!({
        "type": "agent_before_settle",
        "outcome": "completed",
        "entries": [],
        "continue": false,
        "context": {
            "contextEntries": [],
            "contextMessages": messages.clone(),
            "llmMessages": messages,
            "pendingMessages": [],
            "canContinue": false
        }
    })
}

async fn emit_settle(host: &PluginHost, messages: Vec<Value>) -> Value {
    let mut payload = settle_payload(messages);
    let outcome = host
        .emit("agent_before_settle", &mut payload)
        .await
        .expect("emit agent_before_settle");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    outcome.result
}

fn completed_turn(tool_results: Vec<Value>) -> Vec<Value> {
    let mut messages = vec![json!({
        "role": "user",
        "content": [{ "type": "text", "text": "do the task" }]
    })];
    // A real transcript carries the assistant's `toolCall` block before each
    // result, and the evidence gate validates a cited id against both halves.
    // Build the call half here instead of repeating it in every fixture.
    for result in &tool_results {
        let (Some(id), Some(tool)) = (
            result.get("toolCallId").and_then(Value::as_str),
            result.get("toolName").and_then(Value::as_str),
        ) else {
            messages.push(result.clone());
            continue;
        };
        messages.push(json!({
            "role": "assistant",
            "content": [{
                "type": "toolCall",
                "id": id,
                "name": tool,
                "arguments": {}
            }]
        }));
        messages.push(result.clone());
    }
    messages.push(json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "done" }],
        "stopReason": "stop"
    }));
    messages
}

fn reviewer_tool_result(call_id: &str, verdict: &str) -> Value {
    json!({
        "role": "toolResult",
        "toolCallId": call_id,
        "toolName": "subagent",
        "isError": false,
        "content": [{ "type": "text", "text": format!("reviewer says {verdict}") }],
        "details": {
            "mode": "single",
            "agentScope": "user",
            "projectAgentsDir": null,
            "results": [{
                "agent": "reviewer",
                "agentSource": "builtin",
                "task": "review the result",
                "exitCode": 0,
                "messages": [
                    {
                        "role": "user",
                        "content": [{ "type": "text", "text": "review" }]
                    },
                    {
                        "role": "assistant",
                        "content": [{ "type": "text", "text": verdict }]
                    }
                ],
                "usage": {},
                "stderr": null,
                "stopReason": "stop"
            }]
        }
    })
}

async fn gate_after_reviewer_text(text: &str) -> bool {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;
    // The reviewer's prose is no longer machine-read: the parent submits the
    // verdict. Derive the submission from the same text so the fixture keeps
    // exercising "what a reviewer would write".
    let pass = text.trim_start().starts_with("PASS");
    submit_evidence(
        &host,
        "call-evidence",
        if pass { "pass" } else { "fail" },
        text,
        &["call-review"],
    )
    .await;
    let result = emit_settle(
        &host,
        completed_turn(vec![reviewer_tool_result("call-review", text)]),
    )
    .await;
    result["continue"] == true
}

#[test]
fn mode_builtin_registers_a_command_not_a_tool() {
    let plugin = instantiate_builtin("mode").expect("mode builtin is compiled in");
    let mut registrations = PluginRegistrations::default();
    let mut ctx = RegistrationContext::new(&mut registrations);
    plugin.register(&mut ctx).expect("register mode plugin");

    // The mode/foreman/approvals surfaces are commands, never model tools. The
    // one tool the host registers is `submit_evidence`, the evidence mode's
    // exit surface; `submit_plan` belongs to `builtin:plan`, so a build
    // without it has no phantom plan tool in its available set.
    let tool_names: Vec<&str> = registrations
        .tools
        .iter()
        .map(|(def, _)| def.name.as_str())
        .collect();
    assert_eq!(tool_names, vec!["submit_evidence"]);
    // mode / foreman / approvals / check — all commands, never tools.
    assert_eq!(registrations.commands.len(), 4);
    let names: Vec<&str> = registrations
        .commands
        .iter()
        .map(|(command, _)| command.name.as_str())
        .collect();
    assert!(names.contains(&"mode"), "{names:?}");
    assert!(names.contains(&"foreman"), "{names:?}");
    assert!(names.contains(&"approvals"), "{names:?}");
    assert!(names.contains(&"check"), "{names:?}");
    assert!(registrations
        .commands
        .iter()
        .all(|(_, backend)| matches!(backend, Some(pir::plugins::CommandBackend::Rust(_)))));
    // `ctrl+shift+m`: the full-screen foreman panel. The chord is the mode
    // builtin's own; it must be registered as a Rust shortcut, not as a
    // generic command, so the TUI consumes the key before the editor sees it.
    assert!(
        registrations
            .shortcuts
            .iter()
            .any(|(def, backend)| def.key == "ctrl+shift+m"
                && matches!(backend, Some(pir::plugins::ShortcutBackend::Rust(_)))),
        "{:?}",
        registrations
            .shortcuts
            .iter()
            .map(|(def, _)| def.key.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        plugin.events(),
        EventInterest::List(vec![
            "session_start".to_owned(),
            "before_agent_start".to_owned(),
            "tool_call".to_owned(),
            // The prose-plan nudge inspects the finished turn's assistant text.
            "agent_end".to_owned(),
            // The normal band's `running <tool>` segment reads these two; both
            // carry a plain `toolName`, so keeping the declaration costs one
            // name compare per tool edge.
            "tool_execution_start".to_owned(),
            "tool_execution_end".to_owned(),
            "agent_before_settle".to_owned(),
            // Main-agent usage for the panel's Usage line and the delivery
            // report; only a governed session books it.
            "message_end".to_owned(),
        ])
    );
    assert!(
        !plugin.handles_event_now("agent_before_settle"),
        "normal mode must keep the settle fast path"
    );
    assert!(
        !plugin.handles_event_now("message_end"),
        "a plain normal session must not build message_end payloads for usage"
    );
}

/// The band is the mode-specific surface: it appears under the editor while a
/// foreman/plan session runs, names what the mode is *doing*, and disappears in
/// normal mode. It is a factory widget, so this needs only the UI service.
#[tokio::test(flavor = "current_thread")]
async fn the_foreman_band_follows_the_mode() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    let band = ui
        .widget_at("foreman_band", 160)
        .expect("foreman mode publishes the band");
    let line = band.join("\n");
    // The band speaks the dock's language (`Foreman · planning · …`), not the
    // footer's: `MODE:`/`PHASE:` stay in the status cells below it.
    assert!(line.starts_with("Foreman · planning"), "{line}");
    assert!(!line.contains("MODE:"), "{line}");
    assert!(!line.contains("PHASE:"), "{line}");
    assert!(line.contains("ctrl+shift+m"), "{line}");
    assert_eq!(
        ui.factory_placement("foreman_band"),
        Some(pir::plugins::services::WidgetPlacement::BelowEditor),
        "the band belongs under the editor, above the footer"
    );

    // Back to normal: no foreman row may linger.
    host.dispatch_command("mode", "normal")
        .await
        .expect("leave foreman");
    assert!(
        ui.was_cleared("foreman_band"),
        "normal mode must retire the band"
    );
}

/// A foreman↔plan switch keeps the same initial phase (`PLANNING`), so a
/// phase-change check alone would leave the band on the old label. Pin the
/// mode-driven repaint explicitly.
#[tokio::test(flavor = "current_thread")]
async fn switching_between_foreman_and_plan_repaints_the_band() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    assert!(ui
        .widget_at("foreman_band", 160)
        .unwrap_or_default()
        .join("\n")
        .starts_with("Foreman"));

    // The transition that broke the naive implementation: both modes start at
    // `PLANNING`, so only the mode itself changed.
    host.dispatch_command("mode", "plan")
        .await
        .expect("switch to plan");
    let line = ui
        .widget_at("foreman_band", 160)
        .expect("the band follows the mode")
        .join("\n");
    assert!(line.starts_with("Plan"), "{line}");
    assert!(!line.contains("Foreman"), "{line}");
    // The plan's own chord, not the foreman one: the old hint opened the
    // wrong panel.
    assert!(line.contains("ctrl+shift+n"), "{line}");
    assert!(!line.contains("ctrl+shift+m"), "{line}");
}

/// The pending count has exactly one home: the footer's `APPROVALS:` cell. A
/// static badge painted the same number on a second row, on top of the footer
/// cell and the band, so three lines said one thing. The band names the action
/// (`/approvals`) instead, and the badge is gone.
#[tokio::test(flavor = "current_thread")]
async fn a_pending_approval_does_not_grow_a_second_badge_row() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    assert_eq!(
        status.text("foreman_approvals"),
        None,
        "an empty queue publishes no cell"
    );

    // The approval badge used to share this key and register a static widget.
    assert!(
        ui.widget_at("foreman_approvals", 160).is_none(),
        "the count belongs to the footer cell, not a second dock row"
    );
}

/// `/foreman panel` and the `ctrl+shift+m` shortcut share one opener, and that
/// opener goes through `UiService::custom` — the same admission path `/todos`
/// uses. Without a UI the command reports how to get the state as text.
#[tokio::test(flavor = "current_thread")]
async fn the_foreman_panel_opens_through_the_custom_overlay_slot() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    host.dispatch_command("foreman", "panel")
        .await
        .expect("open the panel");
    assert_eq!(ui.custom_opens(), 1, "the panel rides ctx.ui.custom");
}

#[tokio::test(flavor = "current_thread")]
async fn the_foreman_panel_says_what_to_do_without_a_ui() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    let outcome = host
        .dispatch_command("foreman", "panel")
        .await
        .expect("command resolves");
    let error = outcome.error.unwrap_or_default();
    assert!(
        error.contains("/foreman status"),
        "a UI-less host must be pointed at the text form: {error}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn foreman_hides_non_allowlisted_tool_declarations() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, plugin) = host_with(session, status);

    // The baseline hides the approval-exit tool: `builtin:plan` owns it, but
    // only plan mode may call it, so every other mode keeps it out of the
    // declaration. Nothing else is hidden with no lane chosen.
    assert_eq!(
        plugin.hidden_tool_declarations(),
        vec!["submit_plan".to_owned(), "plan_step".to_owned()],
        "normal mode hides the plan tools"
    );

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    let hidden = plugin.hidden_tool_declarations();
    let mut sorted = hidden.clone();
    sorted.sort();
    assert_eq!(
        host.hidden_tool_declarations(),
        sorted,
        "the host aggregate must expose the plugin's filter"
    );
    for tool in ["bash", "edit", "write", "codemode", "memory"] {
        assert!(
            hidden.iter().any(|name| name == tool),
            "foreman must hide `{tool}` from the model: {hidden:?}"
        );
    }
    for tool in [
        "subagent",
        "read",
        "grep",
        "find",
        "ls",
        "tool_search",
        "todo",
        "bg_status",
        "bg_abort",
    ] {
        assert!(
            !hidden.iter().any(|name| name == tool),
            "foreman must keep `{tool}`: {hidden:?}"
        );
    }

    host.dispatch_command("mode", "normal")
        .await
        .expect("disable foreman");
    assert_eq!(
        plugin.hidden_tool_declarations(),
        vec!["submit_plan".to_owned(), "plan_step".to_owned()],
        "normal mode hides the plan tools"
    );
    assert_eq!(
        host.hidden_tool_declarations(),
        vec!["plan_step".to_owned(), "submit_plan".to_owned()],
        "the host aggregate is name-sorted and must expose the plugin's filter"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn plan_mode_hides_mutations_and_blocks_execution_subagents() {
    let session = FakeSession::new(true, &["subagent", "read", "bash"]);
    let status = Arc::new(FakeStatus::default());
    let (host, plugin) = host_with(session, Arc::clone(&status));

    let plan = host
        .dispatch_command("mode", "plan")
        .await
        .expect("enable plan");
    assert!(plan.ok, "{plan:?}");
    assert_eq!(status.text("mode").as_deref(), Some("MODE: PLAN"));
    assert_eq!(
        status.text("mode_phase").as_deref(),
        Some("PHASE: PLANNING")
    );
    assert!(
        !host.has_handlers("agent_before_settle"),
        "plan mode must not install the reviewer gate"
    );

    let hidden = plugin.hidden_tool_declarations();
    // `bash` is allowed in plan mode as a read-only surface; the tool_call
    // gate rejects anything outside the command allowlist.
    assert!(!hidden.iter().any(|name| name == "bash"), "{hidden:?}");
    assert!(!hidden.iter().any(|name| name == "read"), "{hidden:?}");
    assert!(!hidden.iter().any(|name| name == "subagent"), "{hidden:?}");

    let blocked = emit_tool(&host, "bash").await;
    assert_eq!(blocked["block"], true, "{blocked}");
    assert!(
        blocked["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("Plan mode"),
        "{blocked}"
    );

    let worker = emit_tool_input(
        &host,
        "subagent",
        "call-worker",
        json!({ "agent": "worker", "task": "write" }),
    )
    .await;
    assert_eq!(worker["block"], true, "{worker}");
    assert!(
        worker["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("not read-only"),
        "{worker}"
    );

    let scout = emit_tool_input(
        &host,
        "subagent",
        "call-scout",
        json!({ "agent": "scout", "task": "inspect" }),
    )
    .await;
    assert_ne!(scout["block"], true, "{scout}");

    // HARD read-only fence: even an allowed scout gets its child tool list
    // replaced with read-only tools, so a bash-capable agent cannot mutate.
    let mut scout_payload = json!({
        "type": "tool_call",
        "toolCallId": "call-scout-2",
        "toolName": "subagent",
        "input": {
            "agent": "scout", "task": "inspect",
            "isolation": "worktree", "worktreeMerge": "auto",
            "tasks": [
                { "agent": "reviewer", "task": "look", "isolation": "worktree", "worktreeMerge": "auto" }
            ]
        },
    });
    let outcome = host
        .emit("tool_call", &mut scout_payload)
        .await
        .expect("emit scout");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    let tools = scout_payload["input"]["tools"]
        .as_array()
        .expect("read-only tools injected");
    let tool_names: Vec<&str> = tools.iter().filter_map(|t| t.as_str()).collect();
    assert_eq!(tool_names, vec!["read", "grep", "find", "ls"]);
    assert!(
        !tool_names.contains(&"bash"),
        "bash must be removed: {tool_names:?}"
    );
    // Worktree isolation/merge mutate the HOST (git worktree add / commit /
    // merge) regardless of the child's tool list. The plan fence must strip
    // them at the top level AND in every task, or a plan-mode subagent can
    // write through the isolation path.
    assert_eq!(scout_payload["input"]["isolation"], "none");
    assert_eq!(scout_payload["input"]["worktreeMerge"], "none");
    assert_eq!(scout_payload["input"]["tasks"][0]["isolation"], "none");
    assert_eq!(scout_payload["input"]["tasks"][0]["worktreeMerge"], "none");
    assert_eq!(
        scout_payload["input"]["tasks"][0]["tools"][0], "read",
        "each task's tools are overridden too"
    );

    host.dispatch_command("mode", "normal")
        .await
        .expect("leave plan");
    assert_eq!(status.text("mode"), None);
    assert_eq!(status.text("mode_phase"), None);
}

#[tokio::test(flavor = "current_thread")]
async fn foreman_reviewer_only_call_loses_write_capable_tools() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");

    // Auto approvals let a reviewer-only call through without a prompt; the
    // plugin must still strip write-capable tools even when the caller asks
    // for them. (Manual approvals gate the reviewer call first.)
    let mut payload = json!({
        "type": "tool_call",
        "toolCallId": "call-reviewer-tools",
        "toolName": "subagent",
        "input": {
            "agent": "reviewer",
            "task": "verify the delivered file",
            "tools": ["read", "write", "edit", "bash"],
        },
    });
    let outcome = host
        .emit("tool_call", &mut payload)
        .await
        .expect("emit reviewer call");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    let tools: Vec<&str> = payload["input"]["tools"]
        .as_array()
        .expect("tools overridden")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(tools, vec!["read", "grep", "find", "ls", "bash"]);
    assert!(!tools.contains(&"write"), "{tools:?}");
    assert!(!tools.contains(&"edit"), "{tools:?}");
}

/// The delivery report still parses a reviewer's text verdict, preferring the
/// structured JSON form over prose. The settle gate no longer reads this text
/// (it reads the submitted evidence), but legacy transcripts and the report's
/// `Verification:` line do.
#[test]
fn report_reviewer_verdict_prefers_structured_json_over_text() {
    fn reviewer(text: &str) -> Option<(bool, String)> {
        let payload = json!({
            "context": { "llmMessages": [{
                "role": "toolResult",
                "toolCallId": "call-review",
                "toolName": "subagent",
                "isError": false,
                "details": { "results": [{
                    "agent": "reviewer",
                    "task": "review",
                    "exitCode": 0,
                    "messages": [{ "role": "assistant", "content": [
                        { "type": "text", "text": text }
                    ] }],
                    "usage": {},
                    "stopReason": "stop"
                }] }
            }] }
        });
        pir::plugins::builtin::mode::report_evidence_for_tests(&payload, &[], None).1
    }
    assert_eq!(
        reviewer(r#"{"verdict":"PASS","evidence":"all checks pass"}"#),
        Some((true, "all checks pass".to_owned())),
        "a structured PASS reports its evidence clause"
    );
    assert_eq!(
        reviewer(r#"{"verdict":"FAIL","evidence":"PASS was claimed but wrong"}"#),
        Some((false, "PASS was claimed but wrong".to_owned())),
        "a structured FAIL wins even when its evidence contains PASS"
    );
    assert_eq!(
        reviewer("```json\n{\"verdict\":\"PASS\",\"evidence\":\"ok\"}\n```"),
        Some((true, "ok".to_owned())),
        "a fenced JSON verdict parses"
    );
    assert_eq!(
        reviewer("PASS - plain text fallback").map(|(pass, _)| pass),
        Some(true),
        "plain PASS remains accepted"
    );
    assert_eq!(
        reviewer("FAIL - plain text fallback").map(|(pass, _)| pass),
        Some(false),
        "plain FAIL remains rejected"
    );
    assert_eq!(
        reviewer("PASS {not valid json").map(|(pass, _)| pass),
        Some(true),
        "malformed JSON must fall back to the text verdict"
    );
    for text in [
        "The review would not PASS; see issues",
        "not PASS",
        "PASS criteria not met, verdict FAIL",
        "PASS verdict FAIL after recheck",
    ] {
        assert_eq!(
            reviewer(text).map(|(pass, _)| pass),
            Some(false),
            "{text:?} must not be read as a successful verdict"
        );
    }
    // `visual` reports the evidence available to the reviewer; it must never
    // override the verdict itself.
    assert_eq!(
        reviewer(r#"{"verdict":"PASS","visual":"not_checked","evidence":"no UI artifact"}"#)
            .map(|(pass, _)| pass),
        Some(true),
        "visual=not_checked must not downgrade a structured PASS"
    );
    assert_eq!(
        reviewer(r#"{"verdict":"FAIL","visual":"verified","evidence":"screenshot shows overlap"}"#)
            .map(|(pass, _)| pass),
        Some(false),
        "visual=verified must not upgrade a structured FAIL"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn foreman_gate_rejects_truncated_workers_and_reviewers() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");

    // A worker that hit the model's output limit produced a truncated file;
    // the reviewer gate must not treat that generation as verifiable.
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    let mut worker = reviewer_tool_result("call-worker", "partial output");
    worker["details"]["results"][0]["agent"] = json!("worker");
    worker["details"]["results"][0]["stopReason"] = json!("length");
    let result = emit_settle(&host, completed_turn(vec![worker])).await;
    assert_eq!(result["continue"], true, "{result}");
    assert!(
        result["entries"][0]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("failed"),
        "a truncated worker must be reported as failed work: {result}"
    );

    // A reviewer that itself hit the output limit cannot return a trustworthy
    // verdict, even when its visible text starts with a JSON PASS.
    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;
    let mut review = reviewer_tool_result(
        "call-review",
        r#"{"verdict":"PASS","visual":"not_checked","evidence":"looks fine"}"#,
    );
    review["details"]["results"][0]["stopReason"] = json!("length");
    let result = emit_settle(&host, completed_turn(vec![review])).await;
    assert_eq!(
        result["continue"], true,
        "a truncated reviewer must not satisfy the gate: {result}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn foreman_switches_prompt_and_status_and_normal_restores_them() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(Arc::clone(&session), Arc::clone(&status));

    let current = host
        .dispatch_command("mode", "")
        .await
        .expect("mode status");
    assert!(current.ok);
    assert!(current.error.as_deref().unwrap_or("").contains("normal"));

    let enabled = host
        .dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    assert!(enabled.ok, "{enabled:?}");
    assert_eq!(status.text("mode").as_deref(), Some("MODE: FOREMAN"));

    let payload = emit_prompt(&host, true).await;
    let section = payload["systemPromptOptions"]["sections"]["foreman_mode"]
        .as_str()
        .unwrap_or_default();
    assert!(section.contains("<foreman_mode>"), "{section}");
    assert!(section.contains("`subagent`"), "{section}");
    assert!(section.contains("reviewer"), "{section}");
    assert!(section.contains("restricted"), "{section}");
    assert!(section.contains("an authorized smoke command"), "{section}");
    assert!(section.contains("first execution cycle"), "{section}");
    assert!(section.contains("independent execution"), "{section}");
    let rendered = pir::extensions::system_prompt_options::SystemPromptOptions::from_json(
        &payload["systemPromptOptions"],
    )
    .render(None);
    assert!(
        rendered.contains("<foreman_mode>"),
        "the options renderer must carry the foreman section: {rendered}"
    );

    let disabled = host
        .dispatch_command("mode", "normal")
        .await
        .expect("disable foreman");
    assert!(disabled.ok, "{disabled:?}");
    assert_eq!(status.text("mode"), None);

    let normal_payload = emit_prompt(&host, true).await;
    assert!(
        normal_payload["systemPromptOptions"]["sections"]
            .get("foreman_mode")
            .is_none(),
        "normal mode must not inject the foreman section: {normal_payload}"
    );

    let plan = host
        .dispatch_command("mode", "plan")
        .await
        .expect("plan command");
    assert!(plan.ok, "{plan:?}");
    assert_eq!(status.text("mode").as_deref(), Some("MODE: PLAN"));
    assert_eq!(
        status.text("mode_phase").as_deref(),
        Some("PHASE: PLANNING")
    );
    let plan_payload = emit_prompt(&host, true).await;
    let plan_section = plan_payload["systemPromptOptions"]["sections"]["plan_mode"]
        .as_str()
        .unwrap_or_default();
    assert!(plan_section.contains("<plan_mode>"), "{plan_section}");
    let plan_flat = plan_section
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        plan_flat.contains("startup and first execution cycle"),
        "plan verification must require executing runnable deliverables: {plan_section}"
    );
    assert!(
        plan_payload["systemPromptOptions"]["sections"]
            .get("foreman_mode")
            .is_none(),
        "plan mode must not inject the foreman section: {plan_payload}"
    );
    host.dispatch_command("mode", "normal")
        .await
        .expect("leave plan mode");
    assert_eq!(status.text("mode"), None);
}

#[tokio::test(flavor = "current_thread")]
async fn mode_switch_injects_a_one_shot_transition_message() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");

    let first = emit_prompt_result(&host).await;
    let text = first["messages"]
        .as_array()
        .and_then(|messages| messages.first())
        .and_then(|message| message.pointer("/content/0/text"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(text.contains("MODE CHANGED to foreman"), "{first}");
    assert!(text.contains("supersedes"), "{first}");

    // The note belongs to the transition, not to every later turn.
    let second = emit_prompt_result(&host).await;
    assert!(
        second.get("messages").is_none(),
        "the transition note must be one-shot: {second}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn foreman_approval_queue_journals_and_resumes_the_next_worker() {
    let dir = std::env::temp_dir().join(format!(
        "pir-mode-approval-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    host.dispatch_command("foreman", "approvals manual")
        .await
        .expect("manual approvals");
    host.dispatch_command("foreman", "router process")
        .await
        .expect("process router");

    let mut payload = json!({
        "type": "tool_call",
        "toolCallId": "call-worker",
        "toolName": "subagent",
        "input": worker_input(),
    });
    let outcome = host
        .emit("tool_call", &mut payload)
        .await
        .expect("tool_call");
    assert_eq!(outcome.result["block"], true, "{:?}", outcome.result);
    let reason = outcome.result["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("approval pending"), "{reason}");

    let approvals = host
        .dispatch_command("approvals", "")
        .await
        .expect("approvals command");
    let text = approvals.error.unwrap_or_default();
    assert!(text.contains("Pending approvals"), "{text}");
    let mut journal_path = path.as_os_str().to_owned();
    journal_path.push(".foreman.jsonl");
    let journal =
        std::fs::read_to_string(std::path::PathBuf::from(journal_path)).expect("foreman journal");
    assert!(journal.contains("\"requested\""), "{journal}");
    let id = journal
        .lines()
        .find_map(|line| {
            let value: Value = serde_json::from_str(line).ok()?;
            (value.get("t") == Some(&Value::String("approval".to_owned()))
                && value.get("state") == Some(&Value::String("requested".to_owned())))
            .then(|| value.get("id")?.as_str().map(str::to_owned))
            .flatten()
        })
        .expect("approval id in journal");

    pir::foreman::decide_approval(&path, Some(&id), true).expect("approve");
    let mut start = json!({ "type": "session_start", "reason": "resume" });
    host.emit("session_start", &mut start)
        .await
        .expect("restore journal");
    let mut retry = json!({
        "type": "tool_call",
        "toolCallId": "call-worker-2",
        "toolName": "subagent",
        "input": worker_input(),
    });
    let outcome = host.emit("tool_call", &mut retry).await.expect("retry");
    assert_ne!(outcome.result["block"], true, "{:?}", outcome.result);
    assert_eq!(retry["input"]["executor"], "process");
}

/// Manual approvals cover judge-only calls too: the reviewer carries `bash`
/// and runs without a worktree, so approving the reviewer is its own decision
/// instead of riding on the worker approval.
#[tokio::test(flavor = "current_thread")]
async fn foreman_manual_approval_gates_a_reviewer_call() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    host.dispatch_command("foreman", "approvals manual")
        .await
        .expect("manual approvals");

    let mut payload = json!({
        "type": "tool_call",
        "toolCallId": "call-reviewer",
        "toolName": "subagent",
        "input": reviewer_input(),
    });
    let outcome = host
        .emit("tool_call", &mut payload)
        .await
        .expect("emit reviewer call");
    assert_eq!(outcome.result["block"], true, "{:?}", outcome.result);
    let reason = outcome.result["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("Reviewer approval pending"), "{reason}");

    let listed = host
        .dispatch_command("approvals", "--json")
        .await
        .expect("approvals --json");
    let pending: Value =
        serde_json::from_str(&listed.error.unwrap_or_default()).expect("approvals json");
    let approvals = pending["approvals"].as_array().expect("approvals array");
    assert_eq!(approvals.len(), 1, "{pending}");
    assert!(
        approvals[0]["summary"]
            .as_str()
            .is_some_and(|summary| summary.contains("reviewer")),
        "the queue must name the reviewer delegation: {pending}"
    );
    let id = approvals[0]["id"].as_str().expect("approval id").to_owned();

    let approved = host
        .dispatch_command("approvals", &format!("approve {id}"))
        .await
        .expect("approve reviewer");
    assert!(approved.ok, "{:?}", approved.error);

    let mut retry = json!({
        "type": "tool_call",
        "toolCallId": "call-reviewer-2",
        "toolName": "subagent",
        "input": reviewer_input(),
    });
    let outcome = host
        .emit("tool_call", &mut retry)
        .await
        .expect("retry reviewer");
    assert_ne!(outcome.result["block"], true, "{:?}", outcome.result);
    let tools: Vec<&str> = retry["input"]["tools"]
        .as_array()
        .expect("reviewer tools")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(tools, vec!["read", "grep", "find", "ls", "bash"]);
}

/// The pending cap refuses NEW requests instead of evicting an older pending
/// one: an evicted request can never be decided, so the model would wait
/// forever for a decision that no longer exists.
#[tokio::test(flavor = "current_thread")]
async fn a_full_approval_queue_refuses_new_requests_without_dropping_pending() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let (host, _plugin) = host_with(session, Arc::new(FakeStatus::default()));
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    host.dispatch_command("foreman", "approvals manual")
        .await
        .expect("manual approvals");

    let worker_input = |task: String| json!({ "agent": "worker", "task": task });
    for index in 0..64 {
        let mut payload = json!({
            "type": "tool_call",
            "toolCallId": format!("call-fill-{index}"),
            "toolName": "subagent",
            "input": worker_input(format!("task {index}")),
        });
        let outcome = host
            .emit("tool_call", &mut payload)
            .await
            .expect("fill approval queue");
        assert_eq!(
            outcome.result["block"], true,
            "request {index} must be queued: {:?}",
            outcome.result
        );
    }

    let listed = host
        .dispatch_command("approvals", "--json")
        .await
        .expect("approvals --json");
    let pending: Value =
        serde_json::from_str(&listed.error.unwrap_or_default()).expect("approvals json");
    let approvals = pending["approvals"].as_array().expect("approvals array");
    assert_eq!(approvals.len(), 64, "{pending}");
    assert!(
        approvals.iter().any(|record| record["summary"]
            .as_str()
            .is_some_and(|summary| summary.contains("task 0"))),
        "the oldest pending request must still be decidable: {pending}"
    );

    let mut overflow = json!({
        "type": "tool_call",
        "toolCallId": "call-overflow",
        "toolName": "subagent",
        "input": worker_input("task overflow".to_owned()),
    });
    let outcome = host
        .emit("tool_call", &mut overflow)
        .await
        .expect("overflow request");
    assert_eq!(outcome.result["block"], true, "{:?}", outcome.result);
    let reason = outcome.result["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("queue is full"), "{reason}");

    // Refusing the overflow neither added nor evicted a request.
    let listed = host
        .dispatch_command("approvals", "--json")
        .await
        .expect("approvals --json after overflow");
    let pending: Value =
        serde_json::from_str(&listed.error.unwrap_or_default()).expect("approvals json");
    assert_eq!(
        pending["approvals"].as_array().map(Vec::len),
        Some(64),
        "{pending}"
    );

    // A decision frees exactly one slot for the next request.
    let first_id = pending["approvals"][0]["id"]
        .as_str()
        .expect("first approval id")
        .to_owned();
    let approved = host
        .dispatch_command("approvals", &format!("approve {first_id}"))
        .await
        .expect("approve first");
    assert!(approved.ok, "{:?}", approved.error);
    let mut after = json!({
        "type": "tool_call",
        "toolCallId": "call-after-free",
        "toolName": "subagent",
        "input": worker_input("task after free".to_owned()),
    });
    let outcome = host
        .emit("tool_call", &mut after)
        .await
        .expect("request after freeing a slot");
    assert_eq!(outcome.result["block"], true, "{:?}", outcome.result);
    let reason = outcome.result["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("approval pending"),
        "a freed slot must queue the next request: {reason}"
    );
    assert!(!reason.contains("queue is full"), "{reason}");
}

#[tokio::test(flavor = "current_thread")]
async fn worker_approval_id_covers_the_request_authority() {
    let dir = std::env::temp_dir().join(format!(
        "pir-mode-approval-id-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let (host, _plugin) = host_with(session, Arc::new(FakeStatus::default()));
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    host.dispatch_command("foreman", "approvals manual")
        .await
        .expect("manual approvals");

    // Same task text, different authority: a read-only approval must not
    // unlock a request that also carries `write`.
    for (call, tools) in [
        ("call-narrow", json!(["read"])),
        ("call-wide", json!(["read", "write"])),
    ] {
        let mut payload = json!({
            "type": "tool_call",
            "toolCallId": call,
            "toolName": "subagent",
            "input": { "agent": "worker", "task": "do the thing", "tools": tools },
        });
        let outcome = host
            .emit("tool_call", &mut payload)
            .await
            .expect("tool_call");
        assert_eq!(outcome.result["block"], true, "{:?}", outcome.result);
    }

    let mut journal_path = path.as_os_str().to_owned();
    journal_path.push(".foreman.jsonl");
    let journal =
        std::fs::read_to_string(std::path::PathBuf::from(journal_path)).expect("foreman journal");
    let ids: Vec<String> = journal
        .lines()
        .filter_map(|line| {
            let value: Value = serde_json::from_str(line).ok()?;
            (value.get("t") == Some(&Value::String("approval".to_owned()))
                && value.get("state") == Some(&Value::String("requested".to_owned())))
            .then(|| value.get("id")?.as_str().map(str::to_owned))
            .flatten()
        })
        .collect();
    assert_eq!(
        ids.len(),
        2,
        "two distinct requests need two approvals: {ids:?}"
    );
    assert_ne!(ids[0], ids[1], "the tool list must affect the id: {ids:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn denying_one_approval_clears_an_unused_approval_allowance() {
    let dir = std::env::temp_dir().join(format!(
        "pir-mode-deny-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    host.dispatch_command("foreman", "approvals manual")
        .await
        .expect("manual approvals");

    let mut first = json!({
        "type": "tool_call",
        "toolCallId": "call-a",
        "toolName": "subagent",
        "input": worker_input(),
    });
    assert_eq!(
        host.emit("tool_call", &mut first)
            .await
            .expect("first")
            .result["block"],
        true
    );
    let mut second = json!({
        "type": "tool_call",
        "toolCallId": "call-b",
        "toolName": "subagent",
        "input": { "agent": "worker", "task": "write a different file" },
    });
    assert_eq!(
        host.emit("tool_call", &mut second)
            .await
            .expect("second")
            .result["block"],
        true
    );

    let mut journal_path = path.as_os_str().to_owned();
    journal_path.push(".foreman.jsonl");
    let journal = std::fs::read_to_string(std::path::PathBuf::from(journal_path)).expect("journal");
    let ids: Vec<String> = journal
        .lines()
        .filter_map(|line| {
            let value: Value = serde_json::from_str(line).ok()?;
            (value.get("t") == Some(&Value::String("approval".to_owned()))
                && value.get("state") == Some(&Value::String("requested".to_owned())))
            .then(|| value.get("id")?.as_str().map(str::to_owned))
            .flatten()
        })
        .collect();
    assert_eq!(ids.len(), 2, "{journal}");

    // Approve the first, then deny the second. The deny must retire the
    // approval allowance left by the first decision.
    pir::foreman::decide_approval(&path, Some(&ids[0]), true).expect("approve first");
    pir::foreman::decide_approval(&path, Some(&ids[1]), false).expect("deny second");

    let mut start = json!({ "type": "session_start", "reason": "resume" });
    host.emit("session_start", &mut start)
        .await
        .expect("restore journal");

    let mut retry_denied = json!({
        "type": "tool_call",
        "toolCallId": "call-b-2",
        "toolName": "subagent",
        "input": { "agent": "worker", "task": "write a different file" },
    });
    let outcome = host
        .emit("tool_call", &mut retry_denied)
        .await
        .expect("retry denied");
    assert_eq!(
        outcome.result["block"], true,
        "a denied delegation must not inherit an unused approval: {:?}",
        outcome.result
    );
}

/// A denied worker request must be re-requestable: the stable approval id is
/// reopened instead of being deduped forever against a terminal record.
#[tokio::test(flavor = "current_thread")]
async fn denied_worker_can_be_requested_again_and_approved() {
    let dir = std::env::temp_dir().join(format!(
        "pir-mode-reopen-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("foreman");
    host.dispatch_command("foreman", "approvals manual")
        .await
        .expect("manual");

    let input = worker_input();
    assert_eq!(
        emit_tool_input(&host, "subagent", "call-1", input.clone()).await["block"],
        true,
        "first request must block"
    );
    let journal_path = {
        let mut p = path.as_os_str().to_owned();
        p.push(".foreman.jsonl");
        std::path::PathBuf::from(p)
    };
    let read_id = || -> String {
        let journal = std::fs::read_to_string(&journal_path).expect("journal");
        // Read the LAST pending approval from either an approval event or a
        // compacted snapshot (decide_approval snapshots the journal).
        journal
            .lines()
            .rev()
            .find_map(|line| {
                let v: Value = serde_json::from_str(line).ok()?;
                let t = v.get("t")?.as_str()?;
                if t == "approval" && v.get("state") == Some(&Value::String("requested".to_owned()))
                {
                    return v.get("id")?.as_str().map(str::to_owned);
                }
                if t == "snapshot" {
                    if let Some(approvals) = v.get("approvals").and_then(Value::as_array) {
                        for record in approvals.iter().rev() {
                            if record.get("state") == Some(&Value::String("requested".to_owned())) {
                                if let Some(id) = record.get("id")?.as_str() {
                                    return Some(id.to_owned());
                                }
                            }
                        }
                    }
                }
                None
            })
            .expect("pending approval id")
    };
    let id = read_id();
    pir::foreman::decide_approval(&path, Some(&id), false).expect("deny");
    let mut start = json!({"type": "session_start", "reason": "resume"});
    host.emit("session_start", &mut start)
        .await
        .expect("restore after deny");

    // Re-request the SAME task after the deny: it must become pending again.
    assert_eq!(
        emit_tool_input(&host, "subagent", "call-2", input.clone()).await["block"],
        true,
        "reopened request must still block until approved"
    );
    let id2 = read_id();
    assert_eq!(id2, id, "reopen reuses the stable approval id");
    pir::foreman::decide_approval(&path, Some(&id2), true).expect("approve reopened");
    let mut start2 = json!({"type": "session_start", "reason": "resume"});
    host.emit("session_start", &mut start2)
        .await
        .expect("restore after approve");
    assert_ne!(
        emit_tool_input(&host, "subagent", "call-3", input).await["block"],
        true,
        "approved reopened request must admit the worker"
    );
}

/// Approving worker A must not authorize a different worker B.
#[tokio::test(flavor = "current_thread")]
async fn approving_worker_a_does_not_admit_worker_b() {
    let dir = std::env::temp_dir().join(format!(
        "pir-mode-bound-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("foreman");
    host.dispatch_command("foreman", "approvals manual")
        .await
        .expect("manual");

    let a = worker_input();
    let b = json!({ "agent": "worker", "task": "write the other file" });
    assert_eq!(
        emit_tool_input(&host, "subagent", "call-a", a.clone()).await["block"],
        true
    );
    assert_eq!(
        emit_tool_input(&host, "subagent", "call-b", b.clone()).await["block"],
        true
    );

    let journal_path = {
        let mut p = path.as_os_str().to_owned();
        p.push(".foreman.jsonl");
        std::path::PathBuf::from(p)
    };
    let journal = std::fs::read_to_string(&journal_path).expect("journal");
    let id_a = journal
        .lines()
        .find_map(|line| {
            let v: Value = serde_json::from_str(line).ok()?;
            let summary = v.get("summary")?.as_str()?;
            (v.get("t") == Some(&Value::String("approval".to_owned()))
                && v.get("state") == Some(&Value::String("requested".to_owned()))
                && summary.contains("write the file"))
            .then(|| v.get("id")?.as_str().map(str::to_owned))
            .flatten()
        })
        .expect("id A");
    pir::foreman::decide_approval(&path, Some(&id_a), true).expect("approve A");
    let mut start = json!({"type": "session_start", "reason": "resume"});
    host.emit("session_start", &mut start)
        .await
        .expect("restore");

    // A is approved -> allowed; B is a different task -> still blocked.
    assert_ne!(
        emit_tool_input(&host, "subagent", "call-a2", a).await["block"],
        true,
        "A must pass"
    );
    assert_eq!(
        emit_tool_input(&host, "subagent", "call-b2", b).await["block"],
        true,
        "B must not pass on A's approval"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_consumed_worker_approval_stays_consumed_after_resume() {
    let dir = std::env::temp_dir().join(format!(
        "pir-mode-consume-resume-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let (host, _plugin) = host_with(session, Arc::new(FakeStatus::default()));
    host.dispatch_command("mode", "foreman")
        .await
        .expect("foreman");
    host.dispatch_command("foreman", "approvals manual")
        .await
        .expect("manual");

    let input = worker_input();
    assert_eq!(
        emit_tool_input(&host, "subagent", "call-a", input.clone()).await["block"],
        true
    );
    let journal_path = {
        let mut p = path.as_os_str().to_owned();
        p.push(".foreman.jsonl");
        std::path::PathBuf::from(p)
    };
    let journal = std::fs::read_to_string(&journal_path).expect("journal");
    let id = journal
        .lines()
        .find_map(|line| {
            let v: Value = serde_json::from_str(line).ok()?;
            (v.get("t") == Some(&Value::String("approval".to_owned()))
                && v.get("state") == Some(&Value::String("requested".to_owned())))
            .then(|| v.get("id")?.as_str().map(str::to_owned))
            .flatten()
        })
        .expect("approval id");
    pir::foreman::decide_approval(&path, Some(&id), true).expect("approve");
    let mut start = json!({"type": "session_start", "reason": "resume"});
    host.emit("session_start", &mut start)
        .await
        .expect("restore");

    // The one-shot approval admits the matching delegation once.
    assert_ne!(
        emit_tool_input(&host, "subagent", "call-a2", input.clone()).await["block"],
        true,
        "the approved delegation must run"
    );

    // A restart replays the journal: the persisted consumption must win over
    // the old Approved snapshot, so the same delegation is gated again.
    let mut restart = json!({"type": "session_start", "reason": "resume"});
    host.emit("session_start", &mut restart)
        .await
        .expect("restore after consumption");
    assert_eq!(
        emit_tool_input(&host, "subagent", "call-a3", input).await["block"],
        true,
        "a consumed approval must not be re-armed by a replay"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// approve-all (a single CLI decision over all pending) must grant EVERY
/// pending worker, not just the last one. Previously `allow_next_worker_id`
/// was a single slot, so the second approval overwrote the first and the
/// first worker was needlessly re-prompted.
#[tokio::test(flavor = "current_thread")]
async fn approving_all_pending_workers_grants_each_independently() {
    let dir = std::env::temp_dir().join(format!(
        "pir-mode-approveall-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("foreman");
    host.dispatch_command("foreman", "approvals manual")
        .await
        .expect("manual");

    let a = worker_input();
    let b = json!({ "agent": "worker", "task": "write the other file" });
    assert_eq!(
        emit_tool_input(&host, "subagent", "call-a", a.clone()).await["block"],
        true
    );
    assert_eq!(
        emit_tool_input(&host, "subagent", "call-b", b.clone()).await["block"],
        true
    );

    // One decision over ALL pending approvals (None = every pending id).
    pir::foreman::decide_approval(&path, None, true).expect("approve all");
    let mut start = json!({"type": "session_start", "reason": "resume"});
    host.emit("session_start", &mut start)
        .await
        .expect("restore");

    // Both distinct workers pass, each consuming its OWN one-shot allowance.
    assert_ne!(
        emit_tool_input(&host, "subagent", "call-a2", a.clone()).await["block"],
        true,
        "worker A must be admitted by approve-all"
    );
    assert_ne!(
        emit_tool_input(&host, "subagent", "call-b2", b).await["block"],
        true,
        "worker B must also be admitted by approve-all"
    );
    // The allowance is one-shot: a second delegation of A needs a new approval.
    assert_eq!(
        emit_tool_input(&host, "subagent", "call-a3", a).await["block"],
        true,
        "a consumed allowance must not admit the worker twice"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn foreman_blocks_direct_mutation_and_allows_read_only_and_subagent() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");

    for tool in [
        "bash",
        "powershell",
        "edit",
        "write",
        "codemode",
        "ctx_execute",
        "ctx_execute_file",
        "memory",
    ] {
        let result = emit_tool(&host, tool).await;
        assert_eq!(
            result["block"], true,
            "foreman must block direct tool `{tool}`: {result}"
        );
        assert!(
            result["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("Delegate"),
            "block reason should point at delegation: {result}"
        );
    }

    for tool in [
        "subagent",
        "read",
        "grep",
        "find",
        "ls",
        "tool_search",
        "todo",
        "bg_status",
        "bg_abort",
    ] {
        let result = emit_tool(&host, tool).await;
        assert_ne!(
            result["block"], true,
            "foreman must allow `{tool}`: {result}"
        );
    }

    host.dispatch_command("mode", "normal")
        .await
        .expect("disable foreman");
    let result = emit_tool(&host, "bash").await;
    assert_ne!(
        result["block"], true,
        "normal mode must not block bash: {result}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn busy_or_missing_subagent_rejects_foreman() {
    let busy = FakeSession::new(false, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (busy_host, _plugin) = host_with(Arc::clone(&busy), Arc::clone(&status));
    let outcome = busy_host
        .dispatch_command("mode", "foreman")
        .await
        .expect("mode command");
    assert!(!outcome.ok);
    assert!(outcome
        .error
        .unwrap_or_default()
        .contains("run is in progress"));
    assert_eq!(status.text("mode"), None);

    busy.set_idle(true);
    let no_subagent = FakeSession::new(true, &["read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(no_subagent, Arc::clone(&status));
    let outcome = host
        .dispatch_command("mode", "foreman")
        .await
        .expect("mode command");
    assert!(!outcome.ok);
    assert!(outcome.error.unwrap_or_default().contains("subagent"));
    assert_eq!(status.text("mode"), None);
}

#[tokio::test(flavor = "current_thread")]
async fn session_start_resets_and_prompt_fallback_appends() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, Arc::clone(&status));

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    assert_eq!(status.text("mode").as_deref(), Some("MODE: FOREMAN"));

    let mut start = json!({ "type": "session_start", "reason": "new" });
    host.emit("session_start", &mut start)
        .await
        .expect("emit session_start");
    assert_eq!(status.text("mode"), None);
    let payload = emit_prompt(&host, true).await;
    assert!(
        payload["systemPromptOptions"]["sections"]
            .get("foreman_mode")
            .is_none(),
        "a new session must start in normal mode"
    );

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman again");
    let mut fallback = json!({
        "type": "before_agent_start",
        "messageType": "user",
        "prompt": "do the task",
        "systemPrompt": "base prompt"
    });
    let outcome = host
        .emit("before_agent_start", &mut fallback)
        .await
        .expect("emit fallback prompt");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    let prompt = outcome.result["systemPrompt"].as_str().unwrap_or_default();
    assert!(prompt.contains("base prompt"), "{prompt}");
    assert!(prompt.contains("<foreman_mode>"), "{prompt}");
}

#[tokio::test(flavor = "current_thread")]
async fn reload_and_shutdown_clear_mode_and_state_is_instance_local() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, plugin) = host_with(session, Arc::clone(&status));

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    plugin.on_reload().await.expect("reload mode plugin");
    assert_eq!(status.text("mode"), None);
    let payload = emit_prompt(&host, true).await;
    assert!(payload["systemPromptOptions"]["sections"]
        .get("foreman_mode")
        .is_none());

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman again");
    plugin.on_shutdown().await.expect("shutdown mode plugin");
    assert_eq!(status.text("mode"), None);
    let payload = emit_prompt(&host, true).await;
    assert!(payload["systemPromptOptions"]["sections"]
        .get("foreman_mode")
        .is_none());

    // Two builtin instances model the parent and a worker child: enabling
    // foreman on one must not affect the other.
    let session_a = FakeSession::new(true, &["subagent", "read"]);
    let status_a = Arc::new(FakeStatus::default());
    let (host_a, _) = host_with(session_a, status_a);
    let session_b = FakeSession::new(true, &["subagent", "read"]);
    let status_b = Arc::new(FakeStatus::default());
    let (host_b, _) = host_with(session_b, status_b);

    host_a
        .dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman on A");
    let payload_a = emit_prompt(&host_a, true).await;
    assert!(payload_a["systemPromptOptions"]["sections"]
        .get("foreman_mode")
        .is_some());
    let payload_b = emit_prompt(&host_b, true).await;
    assert!(
        payload_b["systemPromptOptions"]["sections"]
            .get("foreman_mode")
            .is_none(),
        "a separate plugin instance (worker child) must start normal"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn foreman_gate_requires_a_reviewer_after_a_worker() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    assert!(
        !host.has_handlers("agent_before_settle"),
        "normal mode must not announce a settle handler"
    );
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    assert!(
        host.has_handlers("agent_before_settle"),
        "foreman must announce the settle gate"
    );

    // A foreman turn that never delegated has nothing to verify.
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_ne!(result["continue"], true, "{result}");

    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_eq!(result["continue"], true, "{result}");
    let entry = &result["entries"][0];
    assert_eq!(entry["type"], "custom_message", "{result}");
    assert_eq!(entry["customType"], "foreman_gate", "{result}");
    assert_eq!(entry["display"], true, "{result}");
    assert!(
        entry["content"]
            .as_str()
            .unwrap_or_default()
            .contains("reviewer"),
        "{result}"
    );
    let nudge = entry["content"].as_str().unwrap_or_default();
    assert!(nudge.contains("an authorized smoke command"), "{result}");
    assert!(nudge.contains("first execution cycle"), "{result}");
    assert_eq!(
        ui.notices()
            .iter()
            .filter(|notice| notice.contains("FOREMAN GATE"))
            .count(),
        1,
        "the first gate nudge must be visible to the user: {:?}",
        ui.notices()
    );

    // A passing reviewer plus the submitted verdict ends the gate without
    // another notice.
    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;
    submit_evidence(
        &host,
        "call-evidence",
        "pass",
        "the reviewer confirmed the worker output",
        &["call-review"],
    )
    .await;
    let result = emit_settle(
        &host,
        completed_turn(vec![reviewer_tool_result("call-review", "PASS")]),
    )
    .await;
    assert_ne!(result["continue"], true, "{result}");
    assert_eq!(
        ui.notices()
            .iter()
            .filter(|notice| notice.contains("FOREMAN GATE"))
            .count(),
        1,
        "a passing reviewer must not add another gate notice: {:?}",
        ui.notices()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn reviewer_pass_after_a_worker_allows_settle() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");

    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;
    submit_evidence(
        &host,
        "call-evidence",
        "pass",
        "the worker output is correct",
        &["call-review"],
    )
    .await;

    let result = emit_settle(
        &host,
        completed_turn(vec![reviewer_tool_result(
            "call-review",
            "PASS\nEvidence: the worker output is correct.",
        )]),
    )
    .await;
    assert_ne!(result["continue"], true, "{result}");
}

#[tokio::test(flavor = "current_thread")]
async fn reviewer_pass_in_a_mixed_chain_cannot_verify_the_worker() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");

    emit_tool_input(
        &host,
        "subagent",
        "call-chain",
        json!({
            "chain": [
                { "agent": "worker", "task": "write the file" },
                { "agent": "reviewer", "task": "review the result" }
            ]
        }),
    )
    .await;

    let result = emit_settle(
        &host,
        completed_turn(vec![reviewer_tool_result("call-chain", "PASS")]),
    )
    .await;
    // Both agents share one call id, so the PASS could cover work that ran
    // concurrently (parallel) or afterwards (a reviewer-first chain). The
    // foreman contract requires a separate reviewer call; a mixed call must
    // not settle as verified.
    assert_eq!(
        result["continue"], true,
        "a mixed worker+reviewer call must stay gated: {result}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn reviewer_fail_error_and_stderr_keep_the_gate() {
    let mut failing = reviewer_tool_result("call-review", "FAIL\nEvidence: broken.");
    let mut errored = reviewer_tool_result("call-review", "PASS");
    errored["isError"] = json!(true);
    let mut stderr = reviewer_tool_result("call-review", "PASS");
    stderr["details"]["results"][0]["stderr"] = json!("child crashed");

    for (label, reviewer_result) in [
        ("fail", std::mem::take(&mut failing)),
        ("error", std::mem::take(&mut errored)),
        ("stderr", std::mem::take(&mut stderr)),
    ] {
        let session = FakeSession::new(true, &["subagent", "read"]);
        let status = Arc::new(FakeStatus::default());
        let (host, _plugin) = host_with(session, status);
        host.dispatch_command("mode", "foreman")
            .await
            .expect("enable foreman");
        emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
        emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;
        let result = emit_settle(&host, completed_turn(vec![reviewer_result])).await;
        assert_eq!(result["continue"], true, "{label}: {result}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn reviewer_first_frame_failure_keeps_the_gate() {
    assert!(
        gate_after_reviewer_text(
            r#"{"verdict":"FAIL","visual":"not_checked","evidence":"node first_frame.cjs first-frame broken.html exited 1: the first menu frame read particles.length before initialization; syntax checks passed."}"#,
        )
        .await,
        "a failed runtime check must not settle even when syntax passes"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_pass_submission_without_a_structured_judge_result_keeps_the_gate() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;
    submit_evidence(
        &host,
        "call-evidence",
        "pass",
        "looks good",
        &["call-review"],
    )
    .await;

    // The verdict alone is not evidence: without a structured result row for
    // the judge agent, the gate cannot prove the review ran, so it stays shut.
    let result = emit_settle(
        &host,
        completed_turn(vec![json!({
            "role": "toolResult",
            "toolCallId": "call-review",
            "toolName": "subagent",
            "isError": false,
            "content": [{ "type": "text", "text": "PASS - looks good" }]
        })]),
    )
    .await;
    assert_eq!(result["continue"], true, "{result}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_worker_invalidates_an_earlier_reviewer_pass() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");

    emit_tool_input(&host, "subagent", "call-worker-1", worker_input()).await;
    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;
    submit_evidence(
        &host,
        "call-evidence",
        "pass",
        "reviewer says PASS",
        &["call-review"],
    )
    .await;
    let passed = completed_turn(vec![reviewer_tool_result("call-review", "PASS")]);
    let result = emit_settle(&host, passed.clone()).await;
    assert_ne!(result["continue"], true, "{result}");

    emit_tool_input(&host, "subagent", "call-worker-2", worker_input()).await;
    let result = emit_settle(&host, passed).await;
    assert_eq!(result["continue"], true, "{result}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_fresh_reviewer_in_the_same_generation_clears_an_earlier_pass() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");

    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host, "subagent", "call-review-1", reviewer_input()).await;
    submit_evidence(
        &host,
        "call-evidence",
        "pass",
        "first review passed",
        &["call-review-1"],
    )
    .await;
    let passed = completed_turn(vec![reviewer_tool_result("call-review-1", "PASS")]);
    let result = emit_settle(&host, passed.clone()).await;
    assert_ne!(result["continue"], true, "the first PASS settles: {result}");

    // A second reviewer in the SAME worker generation re-opens the verdict:
    // its FAIL must not be masked by the persisted PASS above.
    emit_tool_input(&host, "subagent", "call-review-2", reviewer_input()).await;
    let failed = completed_turn(vec![reviewer_tool_result("call-review-2", "FAIL")]);
    let result = emit_settle(&host, failed).await;
    assert_eq!(
        result["continue"], true,
        "a fresh reviewer's FAIL must re-open the gate: {result}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn reviewer_before_any_worker_cannot_satisfy_a_later_worker_gate() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");

    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    let result = emit_settle(
        &host,
        completed_turn(vec![reviewer_tool_result("call-review", "PASS")]),
    )
    .await;
    assert_eq!(result["continue"], true, "{result}");
}

#[tokio::test(flavor = "current_thread")]
async fn normal_mode_and_gate_resets_clear_the_settle_gate() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, plugin) = host_with(session, status);

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_eq!(result["continue"], true, "{result}");

    host.dispatch_command("mode", "normal")
        .await
        .expect("disable foreman");
    assert!(
        !host.has_handlers("agent_before_settle"),
        "normal mode must restore the settle fast path"
    );
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_ne!(result["continue"], true, "{result}");

    // Re-entering foreman starts a fresh gate budget.
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman again");
    emit_tool_input(&host, "subagent", "call-worker-2", worker_input()).await;
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_eq!(result["continue"], true, "{result}");

    // session_start also resets mode and gate state.
    let mut start = json!({ "type": "session_start", "reason": "new" });
    host.emit("session_start", &mut start)
        .await
        .expect("emit session_start");
    assert!(!host.has_handlers("agent_before_settle"));
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman after session_start");
    emit_tool_input(&host, "subagent", "call-worker-3", worker_input()).await;
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_eq!(result["continue"], true, "{result}");

    // Reload and shutdown reset the plugin as well.
    plugin.on_reload().await.expect("reload mode plugin");
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman after reload");
    emit_tool_input(&host, "subagent", "call-worker-4", worker_input()).await;
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_eq!(result["continue"], true, "{result}");
    plugin.on_shutdown().await.expect("shutdown mode plugin");
    assert!(!host.has_handlers("agent_before_settle"));
}

#[tokio::test(flavor = "current_thread")]
async fn settle_gate_stops_after_three_nudges_and_marks_unverified() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    assert_eq!(
        status.text("mode_phase").as_deref(),
        Some("PHASE: DELEGATING")
    );

    for nudge in 1..=3 {
        let result = emit_settle(&host, completed_turn(Vec::new())).await;
        assert_eq!(result["continue"], true, "nudge {nudge}: {result}");
        assert_eq!(
            status.text("mode_phase").as_deref(),
            Some("PHASE: REWORK"),
            "nudge {nudge}"
        );
    }
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_ne!(
        result["continue"], true,
        "the gate must stop after 3 nudges: {result}"
    );
    assert_eq!(
        status.text("mode_phase").as_deref(),
        Some("PHASE: UNVERIFIED")
    );
    assert_eq!(
        ui.notices()
            .iter()
            .filter(|notice| notice.contains("FOREMAN UNVERIFIED"))
            .count(),
        1,
        "the cap warning must be visible exactly once: {:?}",
        ui.notices()
    );
    // The gate exhaustion also emits the delivery report with the reason and
    // the next step, so the user does not have to read the transcript.
    let report = ui
        .notices()
        .into_iter()
        .find(|notice| notice.contains("FOREMAN REPORT · UNVERIFIED"))
        .unwrap_or_else(|| panic!("expected an UNVERIFIED delivery report: {:?}", ui.notices()));
    assert!(report.contains("Reason: "), "{report}");
    assert!(report.contains("Next: "), "{report}");
    assert!(report.contains("Verification: not verified"), "{report}");
}

fn mode_sidecar(path: &std::path::Path) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".mode.json");
    PathBuf::from(os)
}

#[tokio::test(flavor = "current_thread")]
async fn persisted_mode_restores_and_rebuilds_the_gate_on_resume() {
    let dir = std::env::temp_dir().join(format!(
        "pir-mode-persist-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("session.jsonl");
    let sidecar = mode_sidecar(&path);

    let session1 = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status1 = Arc::new(FakeStatus::default());
    let (host1, _plugin1) = host_with(session1, status1);
    host1
        .dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    let persisted = std::fs::read_to_string(&sidecar).expect("read mode sidecar");
    assert!(persisted.contains("\"foreman\""), "{persisted}");
    emit_tool_input(&host1, "subagent", "call-worker", worker_input()).await;

    // Resume: a fresh plugin instance sees the same session path and the
    // journaled worker call, so it restores foreman and the pending gate.
    // The transcript is the FLAT message array both hosts publish
    // (`SessionContextSnapshot.entries`); before PIR-BIN-124 this fixture
    // wrapped it in `{messages:[...]}`, a shape no host produces, so the
    // reconstruct path scanned zero messages while appearing to work.
    let session2 = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    session2.set_entries(json!([{
        "role": "assistant",
        "content": [{
            "type": "toolCall",
            "id": "call-worker",
            "name": "subagent",
            "arguments": { "agent": "worker", "task": "write" }
        }]
    }]));
    let status2 = Arc::new(FakeStatus::default());
    let (host2, plugin2) = host_with(session2, Arc::clone(&status2));
    assert_eq!(status2.text("mode").as_deref(), Some("MODE: FOREMAN"));
    assert_eq!(
        status2.text("mode_phase").as_deref(),
        Some("PHASE: DELEGATING")
    );
    assert!(plugin2
        .hidden_tool_declarations()
        .iter()
        .any(|name| name == "bash"));

    let mut start = json!({ "type": "session_start", "reason": "resume" });
    host2
        .emit("session_start", &mut start)
        .await
        .expect("emit session_start");
    let result = emit_settle(&host2, completed_turn(Vec::new())).await;
    assert_eq!(
        result["continue"], true,
        "a resumed worker must still require a reviewer: {result}"
    );

    // Plan and normal persist too.
    host1
        .dispatch_command("mode", "plan")
        .await
        .expect("enable plan");
    let session3 = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status3 = Arc::new(FakeStatus::default());
    let (_host3, _plugin3) = host_with(session3, Arc::clone(&status3));
    assert_eq!(status3.text("mode").as_deref(), Some("MODE: PLAN"));

    host1
        .dispatch_command("mode", "normal")
        .await
        .expect("leave plan");
    let session4 = FakeSession::with_path(true, &["subagent", "read"], path);
    let status4 = Arc::new(FakeStatus::default());
    let (_host4, _plugin4) = host_with(session4, Arc::clone(&status4));
    assert_eq!(status4.text("mode"), None);
    assert_eq!(status4.text("mode_phase"), None);

    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-BIN-124's foreman half: when the journal is missing but the mode
/// sidecar still says `foreman`, `reconstruct_gate` rebuilds the worker
/// generation from `SessionService::entries()`. That array is the FLAT
/// `Message` list both hosts publish; the scan used to look for
/// `{messages:[...]}` views, see nothing, and fall through to a journal read
/// that also finds nothing — so a resumed foreman session silently restarted
/// at `Planning` with no worker evidence.
#[tokio::test(flavor = "current_thread")]
async fn a_resumed_foreman_gate_rebuilds_from_the_flat_transcript_without_a_journal() {
    let dir = plan_dir("reconstruct-flat");
    let path = dir.join("session.jsonl");

    // The sidecar is what tells a fresh host the session is in foreman; no
    // journal exists, so only the transcript can supply the worker call.
    std::fs::write(
        mode_sidecar(&path),
        serde_json::to_vec(&json!({
            "version": 2,
            "mode": "foreman",
            "settings": { "approvals": "auto", "router": "inline", "worktree": false }
        }))
        .expect("encode mode sidecar"),
    )
    .expect("write mode sidecar");

    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    session.set_entries(json!([{
        "role": "assistant",
        "content": [{
            "type": "toolCall",
            "id": "call-worker",
            "name": "subagent",
            "arguments": { "agent": "worker", "task": "write the file" }
        }]
    }]));
    let status = Arc::new(FakeStatus::default());
    let (_host, _plugin) = host_with(session, Arc::clone(&status));

    assert_eq!(status.text("mode").as_deref(), Some("MODE: FOREMAN"));
    assert_eq!(
        status.text("mode_phase").as_deref(),
        Some("PHASE: DELEGATING"),
        "a worker call in the flat transcript must rebuild the generation; \
         Planning means the scan saw nothing"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Plan mode: submit → approval → execution handoff
// ---------------------------------------------------------------------------

fn plan_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-plan-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn submit_plan_input(plan: &str) -> Value {
    json!({
        "plan": plan,
        "tasks": [{"subject": "do the work", "status": "pending"}],
    })
}

fn submit_plan_input_with_verification(plan: &str, verification: &str) -> Value {
    json!({
        "plan": plan,
        "verification": [verification],
        "tasks": [{"subject": "do the work", "status": "pending"}],
    })
}

/// A successful shell command: assistant toolCall paired with a zero-exit
/// toolResult, matching the generic evidence rules used by the contract gate.
fn successful_verification_turn(call_id: &str) -> Vec<Value> {
    successful_verification_turn_with_command(call_id, "python -m unittest")
}

fn successful_verification_turn_with_command(call_id: &str, command: &str) -> Vec<Value> {
    vec![
        json!({
            "role": "assistant",
            "content": [{
                "type": "toolCall",
                "id": call_id,
                "name": "bash",
                "arguments": { "command": command }
            }],
            "stopReason": "toolUse"
        }),
        json!({
            "role": "toolResult",
            "toolCallId": call_id,
            "toolName": "bash",
            "isError": false,
            "content": [{ "type": "text", "text": "Ran 3 tests OK\nCommand exited with code 0" }],
            "details": { "exitCode": 0 }
        }),
        json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "done" }],
            "stopReason": "stop"
        }),
    ]
}

fn plan_approval_id_from_journal(path: &std::path::Path) -> String {
    let mut os = path.as_os_str().to_owned();
    os.push(".foreman.jsonl");
    let journal = std::fs::read_to_string(PathBuf::from(os)).expect("foreman journal");
    journal
        .lines()
        .filter_map(|line| {
            let value: Value = serde_json::from_str(line).ok()?;
            (value.get("t") == Some(&Value::String("approval".to_owned()))
                && value.get("state") == Some(&Value::String("requested".to_owned())))
            .then(|| value.get("id")?.as_str().map(str::to_owned))
            .flatten()
        })
        .find(|id| id.starts_with('p'))
        .expect("plan approval id in journal")
}

#[tokio::test(flavor = "current_thread")]
async fn plan_submission_blocks_and_journals_a_plan_approval() {
    let dir = plan_dir("submit");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let plan = "1. read src/lib.rs\n2. add a helper\n3. run tests";
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        submit_plan_input_with_verification(plan, "cargo test"),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");
    let reason = outcome["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("Plan approval pending"), "{reason}");

    let mut os = path.as_os_str().to_owned();
    os.push(".foreman.jsonl");
    let journal = std::fs::read_to_string(PathBuf::from(os)).expect("journal");
    assert!(journal.contains("plan_submitted"), "{journal}");
    assert!(journal.contains("read src/lib.rs"), "{journal}");
    let id = plan_approval_id_from_journal(&path);
    assert!(id.starts_with('p'), "{id}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A headless host has no plan panel to open: the submit gate still blocks
/// and journals, but the plan plugin must not count an overlay as opened.
#[tokio::test(flavor = "current_thread")]
async fn plan_submission_without_a_ui_does_not_open_a_panel() {
    let dir = plan_dir("submit-no-ui");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        submit_plan_input_with_verification("1. read src/lib.rs", "cargo test"),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");
    let reason = outcome["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("Plan approval pending"), "{reason}");
    // The reason still tells the model to stop and wait for the follow-up.
    assert!(reason.contains("STOP"), "{reason}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn approving_a_plan_switches_to_normal_and_sends_an_execution_follow_up() {
    let dir = plan_dir("approve");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::with_panel_keys(&["a"]);
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) = host_with_plan(session, Arc::clone(&status), ui, Arc::clone(&messages));

    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let plan = "1. change foo\n2. verify bar";
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        submit_plan_input_with_verification(plan, "cargo test"),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");

    // The session is idle in tests, so /approvals shows the dialog and our
    // FakeUi picks the first "approve" option.
    let result = host
        .dispatch_command("approvals", "")
        .await
        .expect("approvals command");
    assert!(result.ok, "{result:?}");
    let text = result.error.unwrap_or_default();
    assert!(text.contains("Approved plan"), "{text}");

    // Approval transitions out of plan mode.
    assert_eq!(status.text("mode"), None, "plan badge cleared on approval");

    // A follow-up user message carrying the approved plan was queued.
    let sent = messages.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].0.contains("PLAN APPROVED"), "{}", sent[0].0);
    assert!(sent[0].0.contains("change foo"), "{}", sent[0].0);
    assert_eq!(sent[0].1, Some(DeliverAs::FollowUp));

    // The journal records the approved decision.
    let mut os = path.as_os_str().to_owned();
    os.push(".foreman.jsonl");
    let journal = std::fs::read_to_string(PathBuf::from(os)).expect("journal");
    assert!(journal.contains("\"approved\""), "{journal}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn denying_a_plan_keeps_plan_mode_and_asks_for_revision() {
    let dir = plan_dir("deny");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    // `deny:` with the colon picks the plain denial; `deny_feedback:` is the
    // plan-only editor flow and would open a dialog this test does not script.
    let ui = FakeUi::with_panel_keys(&["d"]);
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) = host_with_plan(session, Arc::clone(&status), ui, Arc::clone(&messages));

    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let plan = "1. do the thing";
    emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        submit_plan_input_with_verification(plan, "cargo test"),
    )
    .await;

    host.dispatch_command("approvals", "")
        .await
        .expect("approvals command");
    assert_eq!(status.text("mode"), Some("MODE: PLAN".to_owned()));
    let sent = messages.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].0.contains("PLAN DENIED"), "{}", sent[0].0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Re-submitting the SAME plan after a denial reopens its record instead of
/// pushing a duplicate with the same id (decisions and the plan panel address
/// records by id; a duplicate made the panel and the journal replay disagree).
#[tokio::test(flavor = "current_thread")]
async fn resubmitting_a_denied_plan_reopens_its_record() {
    let dir = plan_dir("deny-resubmit");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::with_panel_keys(&["d"]);
    let messages = Arc::new(FakeMessages::default());
    let (host, plugin) = host_with_plan(session, status, ui, messages);

    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let plan = "1. do the thing";
    emit_tool_input(
        &host,
        "submit_plan",
        "call-plan-1",
        submit_plan_input_with_verification(plan, "cargo test"),
    )
    .await;
    host.dispatch_command("approvals", "")
        .await
        .expect("deny through the panel");

    // The denial must actually make the record terminal: otherwise the
    // resubmission below would take the pending-dedupe branch and the
    // one-record assertion would prove nothing about reopening.
    let after_denial = host
        .dispatch_command("approvals", "--json")
        .await
        .expect("approvals --json");
    let after_denial: Value =
        serde_json::from_str(&after_denial.error.unwrap_or_default()).expect("approvals json");
    assert_eq!(
        after_denial["approvals"].as_array().map(Vec::len),
        Some(0),
        "the denial must leave no pending record: {after_denial}"
    );

    // Same text + verification => same stable id; the record is reopened.
    emit_tool_input(
        &host,
        "submit_plan",
        "call-plan-2",
        submit_plan_input_with_verification(plan, "cargo test"),
    )
    .await;

    let listed = host
        .dispatch_command("approvals", "--json")
        .await
        .expect("approvals --json");
    let pending: Value =
        serde_json::from_str(&listed.error.unwrap_or_default()).expect("approvals json");
    assert_eq!(
        pending["approvals"].as_array().map(Vec::len),
        Some(1),
        "the resubmission must be one pending record: {pending}"
    );

    let mode = plugin
        .as_any()
        .and_then(|plugin| plugin.downcast_ref::<pir::plugins::builtin::mode::ModePlugin>())
        .expect("mode plugin");
    assert_eq!(
        mode.approval_record_count_for_tests(),
        1,
        "a same-id resubmission must reopen the one record, not duplicate it"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A PENDING resubmission with the same plan text but a different task list
/// rewrites the sidecar (the source of truth for `plan_step`) and must update
/// the live record to match it. Leaving the record on the old checklist makes
/// approval install tasks that the plan panel/sidecar no longer contain.
#[tokio::test(flavor = "current_thread")]
async fn a_pending_resubmission_with_new_tasks_updates_record_and_sidecar() {
    let dir = plan_dir("pending-tasks");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::with_panel_keys(&["d"]);
    let messages = Arc::new(FakeMessages::default());
    let (host, plugin) = host_with_plan(session, status, ui, messages);

    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let plan = "1. do the thing";
    let first = json!({
        "plan": plan,
        "verification": ["cargo test"],
        "tasks": [{"subject": "old task", "status": "pending"}],
    });
    emit_tool_input(&host, "submit_plan", "call-plan-1", first).await;

    // Same text + verification (same stable id), corrected checklist while the
    // first request is still pending.
    let second = json!({
        "plan": plan,
        "verification": ["cargo test"],
        "tasks": [
            {"subject": "corrected task A", "status": "pending"},
            {"subject": "corrected task B", "status": "pending"},
        ],
    });
    emit_tool_input(&host, "submit_plan", "call-plan-2", second).await;

    let mode = plugin
        .as_any()
        .and_then(|plugin| plugin.downcast_ref::<pir::plugins::builtin::mode::ModePlugin>())
        .expect("mode plugin");
    let pending = mode.pending_plan_tasks_for_tests();
    assert_eq!(pending.len(), 1, "one record per plan id: {pending:?}");
    assert_eq!(
        pending[0].1,
        vec!["corrected task A".to_owned(), "corrected task B".to_owned()],
        "the pending record must carry the resubmitted checklist"
    );
    let sidecar = pir_builtin_mode::PlanFile::read(&pir_builtin_mode::plan_path(&path))
        .expect("plan sidecar")
        .expect("plan sidecar exists");
    assert_eq!(
        sidecar
            .tasks
            .iter()
            .map(|task| task.subject.clone())
            .collect::<Vec<_>>(),
        vec!["corrected task A".to_owned(), "corrected task B".to_owned()],
        "the sidecar and the record must agree"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn submit_plan_is_hidden_outside_plan_mode_and_rejects_empty_plans() {
    let dir = plan_dir("hidden");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path);
    let status = Arc::new(FakeStatus::default());
    let (host, plugin) = host_with(session, status);

    // Outside plan mode the approval-exit tool is not advertised: the mode
    // that accepts plans owns the only call site, and the hard gate below is
    // what refuses a guessed call.
    let hidden = plugin.hidden_tool_declarations();
    assert!(
        hidden.iter().any(|name| name == "submit_plan"),
        "normal mode must hide the plan-exit tool: {hidden:?}"
    );

    // Calling it in normal mode is blocked as an unlisted tool.
    let outcome = emit_tool_input(&host, "submit_plan", "call-1", submit_plan_input("x")).await;
    assert_eq!(outcome["block"], true, "{outcome}");

    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    // In plan mode it is visible (not hidden).
    let hidden = plugin.hidden_tool_declarations();
    assert!(
        !hidden.iter().any(|name| name == "submit_plan"),
        "submit_plan visible in plan mode: {hidden:?}"
    );
    // Empty plans are rejected.
    let outcome = emit_tool_input(&host, "submit_plan", "call-2", submit_plan_input("   ")).await;
    assert_eq!(outcome["block"], true, "{outcome}");
    assert!(outcome["reason"]
        .as_str()
        .unwrap_or_default()
        .contains("non-empty"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn submit_plan_with_verification_journals_it_and_changes_the_approval_id() {
    let dir = plan_dir("verify-submit");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let plan = "1. implement\n2. check";
    let plain_id = {
        emit_tool_input(
            &host,
            "submit_plan",
            "call-plain",
            submit_plan_input_with_verification(plan, "cargo test"),
        )
        .await;
        plan_approval_id_from_journal(&path)
    };
    // A different verification clause is a materially different plan.
    host.dispatch_command("mode", "plan").await.ok();
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-verify",
        submit_plan_input_with_verification(plan, "run the test suite"),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");

    let mut os = path.as_os_str().to_owned();
    os.push(".foreman.jsonl");
    let journal = std::fs::read_to_string(PathBuf::from(os)).expect("journal");
    assert!(journal.contains("run the test suite"), "{journal}");
    assert!(journal.contains("plan_submitted"), "{journal}");
    // Both approvals are journaled and distinct (different verification).
    let ids: Vec<String> = journal
        .lines()
        .filter_map(|line| {
            let value: Value = serde_json::from_str(line).ok()?;
            if value.get("t") == Some(&Value::String("approval".to_owned()))
                && value.get("state") == Some(&Value::String("requested".to_owned()))
            {
                value.get("id")?.as_str().map(str::to_owned)
            } else {
                None
            }
        })
        .filter(|id| id.starts_with('p'))
        .collect();
    assert!(ids.contains(&plain_id), "{ids:?}");
    assert!(ids.iter().any(|id| id != &plain_id), "{ids:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Helper: drive an approved plan (with verification) through /approvals.
async fn approve_plan_with_contract(
    dir: &std::path::Path,
    plan: &str,
    verification: &str,
) -> (PluginHost, Arc<FakeStatus>) {
    approve_plan_with_verification_value(
        dir,
        plan,
        submit_plan_input_with_verification(plan, verification)["verification"].clone(),
    )
    .await
}

async fn approve_plan_with_verification_value(
    dir: &std::path::Path,
    plan: &str,
    verification: Value,
) -> (PluginHost, Arc<FakeStatus>) {
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path);
    // Approval can enumerate an (empty) transcript, so the baseline is a
    // complete empty set rather than "unknown" (which fail-closes the gate).
    session.set_entries(json!([]));
    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::with_panel_keys(&["a"]);
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) = host_with_plan(session, Arc::clone(&status), ui, messages);
    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        json!({ "plan": plan, "verification": verification, "tasks": [{"subject": "do the work", "status": "pending"}] }),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");
    let result = host
        .dispatch_command("approvals", "")
        .await
        .expect("approvals command");
    assert!(result.ok, "{result:?}");
    (host, status)
}

#[tokio::test(flavor = "current_thread")]
async fn approvals_offer_a_read_only_plan_review() {
    let dir = plan_dir("review");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path);
    session.set_entries(json!([]));
    let status = Arc::new(FakeStatus::default());
    // The panel opens on the plan review and `a` approves it.
    let ui = FakeUi::with_panel_keys(&["a"]);
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) = host_with_plan(session, Arc::clone(&status), ui.clone(), messages);
    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        submit_plan_input_with_verification("1. build the thing\n2. verify it", "cargo test"),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");

    let result = host
        .dispatch_command("approvals", "")
        .await
        .expect("approvals command");
    assert!(result.ok, "{result:?}");
    let text = result.error.unwrap_or_default();
    assert!(text.contains("Approved plan"), "{text}");

    // The panel's first frame IS the review: the plan prose and the
    // acceptance contract are on screen before any key, so approving never
    // requires leaving the panel.
    let rows = ui.panel_rows_at_open().join("\n");
    assert!(rows.contains("build the thing"), "{rows}");
    assert!(rows.contains("Acceptance commands:"), "{rows}");
    assert!(rows.contains("cargo test"), "{rows}");
    assert!(rows.contains("a approve"), "{rows}");
    // Review is inline; the old separate read-only editor is gone.
    let requests = ui
        .editor_requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(requests.is_empty(), "{requests:?}");
    assert_eq!(ui.custom_opens(), 1, "the panel rides ctx.ui.custom");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `w` is the panel's approve & delegate — the plan panel's key on the
/// `/approvals` surface: install the contract, switch to foreman, and let the
/// follow-up hand the tasks to workers instead of implementing them here.
#[tokio::test(flavor = "current_thread")]
async fn approvals_panel_w_approves_and_delegates_to_foreman() {
    let dir = plan_dir("delegate-key");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path);
    session.set_entries(json!([]));
    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::with_panel_keys(&["w"]);
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) =
        host_with_plan(session, Arc::clone(&status), ui.clone(), messages.clone());
    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        submit_plan_input_with_verification("1. build the thing\n2. verify it", "cargo test"),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");

    let result = host
        .dispatch_command("approvals", "")
        .await
        .expect("approvals command");
    let text = result.error.unwrap_or_default();
    assert!(text.contains("foreman to delegate"), "{text}");
    // The plan record was the marked one, so the plan-only keys were offered.
    let rows = ui.panel_rows_at_open().join("\n");
    assert!(rows.contains("w approve & delegate"), "{rows}");
    assert_eq!(
        status.text("mode").as_deref(),
        Some("MODE: FOREMAN"),
        "delegation runs under the foreman mode"
    );
    let sent = messages.sent();
    assert!(
        sent[0].0.contains("PLAN APPROVED") && sent[0].0.contains("foreman mode"),
        "the follow-up must ask for worker delegation: {:?}",
        sent[0].0
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn approving_a_plan_keeps_a_contract_and_injects_it_into_normal_prompts() {
    let dir = plan_dir("contract-prompt");
    let (host, status) = approve_plan_with_contract(
        &dir,
        "1. build the thing\n2. verify it",
        "python -m unittest",
    )
    .await;
    assert_eq!(status.text("mode"), None, "normal mode restored");

    let payload = emit_prompt(&host, true).await;
    let sections = &payload["systemPromptOptions"]["sections"];
    let contract = sections["execution_contract"].as_str().unwrap_or_default();
    assert!(contract.contains("build the thing"), "{contract}");
    assert!(contract.contains("python -m unittest"), "{contract}");
    assert!(
        contract.contains("real tool result"),
        "evidence requirement is explicit: {contract}"
    );

    let mut os = dir.join("session.jsonl").as_os_str().to_owned();
    os.push(".foreman.jsonl");
    let journal = std::fs::read_to_string(PathBuf::from(os)).expect("journal");
    assert!(journal.contains("active_contract"), "{journal}");
    assert!(journal.contains("python -m unittest"), "{journal}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_verified_contract_stops_being_injected_as_active_work() {
    let dir = plan_dir("contract-complete-prompt");
    let (host, _status) = approve_plan_with_contract(
        &dir,
        "1. build the thing\n2. verify it",
        "python -m unittest",
    )
    .await;

    // Before evidence, the contract is active and the prompt says so.
    let pending = emit_prompt(&host, true).await;
    assert!(
        pending["systemPromptOptions"]["sections"]["execution_contract"]
            .as_str()
            .unwrap_or_default()
            .contains("build the thing")
    );

    let passed = emit_settle(&host, successful_verification_turn("call-verify")).await;
    assert_ne!(passed["continue"], true, "verification passes: {passed}");

    // After the gate accepts evidence, the prompt must stop demanding it:
    // prompt and gate always describe the same contract state.
    let done = emit_prompt(&host, true).await;
    assert!(
        done["systemPromptOptions"]["sections"]
            .get("execution_contract")
            .is_none(),
        "a verified contract is no longer active work: {}",
        done["systemPromptOptions"]["sections"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn preapproved_shell_calls_cannot_satisfy_the_contract_without_the_marker() {
    let dir = plan_dir("contract-baseline");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path);
    // The command was already in the transcript when the plan was approved;
    // its call id must be part of the persisted baseline. Flat message array,
    // the shape both hosts publish (PIR-BIN-124).
    session.set_entries(json!([{
        "role": "assistant",
        "content": [{
            "type": "toolCall",
            "id": "call-before",
            "name": "bash",
            "arguments": { "command": "python -m unittest" }
        }]
    }]));
    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::with_panel_keys(&["a"]);
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) = host_with_plan(session, Arc::clone(&status), ui, messages);

    host.dispatch_command("mode", "plan").await.ok();
    emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        submit_plan_input_with_verification("1. build", "python -m unittest"),
    )
    .await;
    host.dispatch_command("approvals", "").await.ok();

    // No PLAN APPROVED marker in the settle payload (as after compaction):
    // only the call-id baseline can tell that this result predates approval.
    let stale = successful_verification_turn_with_command("call-before", "python -m unittest");
    let gated = emit_settle(&host, stale).await;
    assert_eq!(
        gated["continue"], true,
        "a pre-approval call must not satisfy the contract: {gated}"
    );

    let fresh = successful_verification_turn_with_command("call-after", "python -m unittest");
    let passed = emit_settle(&host, fresh).await;
    assert_ne!(
        passed["continue"], true,
        "a call created after approval passes: {passed}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_plain_normal_run_without_a_contract_is_not_gated() {
    let dir = plan_dir("no-contract");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["bash"], path);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    let result = emit_settle(&host, completed_turn(vec![])).await;
    assert_ne!(result["continue"], true, "plain normal settles: {result}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn contract_gate_nudges_until_a_successful_verification_tool_result() {
    let dir = plan_dir("contract-gate");
    let (host, _status) =
        approve_plan_with_contract(&dir, "1. build the thing", "python -m unittest").await;

    // No verification tool result yet: the gate asks for one (custom message).
    let gated = emit_settle(&host, completed_turn(vec![])).await;
    assert_eq!(gated["continue"], true, "gate demands evidence: {gated}");
    assert_eq!(gated["entries"][0]["customType"], "verification_gate");
    let content = gated["entries"][0]["content"].as_str().unwrap_or_default();
    assert!(content.contains("verification"), "{content}");

    // A successful shell command satisfies the contract; settle proceeds.
    let passed = emit_settle(&host, successful_verification_turn("call-verify-1")).await;
    assert_ne!(
        passed["continue"], true,
        "successful evidence settles: {passed}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_shell_command_does_not_satisfy_the_contract_gate() {
    let dir = plan_dir("contract-fail");
    let (host, _status) =
        approve_plan_with_contract(&dir, "1. build the thing", "python -m unittest").await;

    let failed_turn = vec![
        json!({
            "role": "assistant",
            "content": [{
                "type": "toolCall",
                "id": "call-fail",
                "name": "bash",
                "arguments": { "command": "python -m unittest" }
            }],
            "stopReason": "toolUse"
        }),
        json!({
            "role": "toolResult",
            "toolCallId": "call-fail",
            "toolName": "bash",
            "isError": false,
            "content": [{ "type": "text", "text": "FAILED (failures=1)\nCommand exited with code 1" }],
            "details": { "exitCode": 1 }
        }),
        json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "done" }],
            "stopReason": "stop"
        }),
    ];
    let gated = emit_settle(&host, failed_turn).await;
    assert_eq!(
        gated["continue"], true,
        "failed evidence keeps gate: {gated}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn contract_gate_stops_after_three_nudges_and_marks_unverified() {
    let dir = plan_dir("contract-cap");
    let (host, status) =
        approve_plan_with_contract(&dir, "1. build the thing", "python -m unittest").await;

    for _ in 0..3 {
        let gated = emit_settle(&host, completed_turn(vec![])).await;
        assert_eq!(gated["continue"], true, "nudge within cap: {gated}");
    }
    // Fourth boundary: cap reached, no more nudge, run settles as unverified.
    let settled = emit_settle(&host, completed_turn(vec![])).await;
    assert_ne!(settled["continue"], true, "cap allows settle: {settled}");
    assert_eq!(status.text("mode"), None, "still in normal mode");
    let mut os = dir.join("session.jsonl").as_os_str().to_owned();
    os.push(".foreman.jsonl");
    let journal = std::fs::read_to_string(PathBuf::from(os)).expect("journal");
    assert!(
        journal.to_ascii_lowercase().contains("unverified"),
        "unverified phase persisted: {journal}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_completed_contract_is_not_reopened_by_a_later_worker() {
    let dir = plan_dir("contract-worker-after-complete");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "bash", "read"], path);
    session.set_entries(json!([]));
    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::with_panel_keys(&["a"]);
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) = host_with_plan(session, Arc::clone(&status), ui, messages);

    host.dispatch_command("mode", "plan").await.ok();
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        submit_plan_input_with_verification("1. build", "python -m unittest"),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");
    host.dispatch_command("approvals", "").await.ok();

    let passed = emit_settle(&host, successful_verification_turn("call-verify")).await;
    assert_ne!(
        passed["continue"], true,
        "first verification passes: {passed}"
    );

    // The contract is one-shot: later work (even a worker) is ordinary Normal
    // work, not a re-opened plan.
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    let settled = emit_settle(&host, completed_turn(vec![])).await;
    assert_ne!(
        settled["continue"], true,
        "a completed contract stays retired: {settled}"
    );
    let prompt = emit_prompt(&host, true).await;
    assert!(
        prompt["systemPromptOptions"]["sections"]
            .get("execution_contract")
            .is_none(),
        "a retired contract is not injected: {prompt}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn strict_verification_commands_require_the_exact_command_to_run() {
    let dir = plan_dir("strict-verify-match");
    let (host, _status) = approve_plan_with_verification_value(
        &dir,
        "1. build the thing",
        json!(["python -m unittest"]),
    )
    .await;

    // The exact declared command succeeds -> gate passes.
    let passed = emit_settle(&host, successful_verification_turn("call-strict")).await;
    assert_ne!(passed["continue"], true, "exact command passes: {passed}");
    let _ = std::fs::remove_dir_all(&dir);
}

fn write_call_after(text: &str) -> Vec<Value> {
    vec![
        json!({
            "role": "assistant",
            "content": [{
                "type": "toolCall",
                "id": "call-write",
                "name": "write",
                "arguments": { "path": "late.txt", "content": text }
            }],
            "stopReason": "toolUse"
        }),
        json!({
            "role": "toolResult",
            "toolCallId": "call-write",
            "toolName": "write",
            "isError": false,
            "content": [{ "type": "text", "text": "Successfully wrote to late.txt" }]
        }),
    ]
}

#[tokio::test(flavor = "current_thread")]
async fn verification_followed_by_a_mutation_does_not_retire_the_contract() {
    let dir = plan_dir("verify-then-mutate");
    let (host, _status) = approve_plan_with_verification_value(
        &dir,
        "1. build the thing",
        json!(["python -m unittest"]),
    )
    .await;

    let mut turn = successful_verification_turn("call-verify");
    // Drop the closing text turn and mutate after the verification command.
    turn.pop();
    turn.extend(write_call_after("late change"));
    turn.push(json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "done" }],
        "stopReason": "stop"
    }));
    let gated = emit_settle(&host, turn).await;
    assert_eq!(
        gated["continue"], true,
        "evidence before a later write must not retire the contract: {gated}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_mutation_before_verification_still_retires_the_contract() {
    let dir = plan_dir("mutate-then-verify");
    let (host, _status) = approve_plan_with_verification_value(
        &dir,
        "1. build the thing",
        json!(["python -m unittest"]),
    )
    .await;

    let mut turn = write_call_after("initial change");
    turn.extend(successful_verification_turn("call-verify"));
    let passed = emit_settle(&host, turn).await;
    assert_ne!(
        passed["continue"], true,
        "the declared command after the mutation must pass: {passed}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_different_successful_command_does_not_satisfy_strict_verification() {
    let dir = plan_dir("strict-verify-mismatch");
    let (host, _status) = approve_plan_with_verification_value(
        &dir,
        "1. build the thing",
        json!(["python -m unittest"]),
    )
    .await;

    // A different command succeeds but is not the declared one -> still gated.
    let gated = emit_settle(
        &host,
        successful_verification_turn_with_command("call-other", "echo ok"),
    )
    .await;
    assert_eq!(
        gated["continue"], true,
        "undeclared command must not pass: {gated}"
    );

    // Running the declared command afterwards passes.
    let passed = emit_settle(&host, successful_verification_turn("call-strict")).await;
    assert_ne!(
        passed["continue"], true,
        "declared command passes: {passed}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_completed_contract_is_retired_after_resume() {
    let dir = plan_dir("completed-contract-resume");
    let path = dir.join("session.jsonl");

    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path.clone());
    session.set_entries(json!([]));
    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::with_panel_keys(&["a"]);
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) = host_with_plan(session, status, ui, messages);
    host.dispatch_command("mode", "plan").await.ok();
    emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        submit_plan_input_with_verification("1. build", "python -m unittest"),
    )
    .await;
    host.dispatch_command("approvals", "").await.ok();

    let passed = emit_settle(
        &host,
        successful_verification_turn_with_command("call-verify", "python -m unittest"),
    )
    .await;
    assert_ne!(passed["continue"], true, "verified: {passed}");
    drop(host);

    // A completed one-shot contract is not restored as active work.
    let session2 = FakeSession::with_path(true, &["subagent", "read", "bash"], path);
    let status2 = Arc::new(FakeStatus::default());
    let (host2, _plugin2) = host_with(session2, status2);
    let mut start = json!({ "type": "session_start", "reason": "resume" });
    host2
        .emit("session_start", &mut start)
        .await
        .expect("emit session_start");

    let prompt = emit_prompt(&host2, true).await;
    assert!(
        prompt["systemPromptOptions"]["sections"]
            .get("execution_contract")
            .is_none(),
        "retired contract has no prompt: {prompt}"
    );
    let settled = emit_settle(&host2, completed_turn(vec![])).await;
    assert_ne!(
        settled["continue"], true,
        "retired contract does not gate after resume: {settled}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn worker_failure_result(call_id: &str, stop_reason: &str) -> Value {
    json!({
        "role": "toolResult",
        "toolCallId": call_id,
        "toolName": "subagent",
        "isError": true,
        "content": [{ "type": "text", "text": format!("Agent {stop_reason}: Subagent was aborted") }],
        "details": {
            "mode": "single",
            "agentScope": "user",
            "projectAgentsDir": null,
            "results": [{
                "agent": "worker",
                "agentSource": "user",
                "task": "write the file",
                "exitCode": 1,
                "stopReason": stop_reason,
                "stderr": "worker failed",
                "messages": []
            }]
        }
    })
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_worker_blocks_reviewer_pass() {
    let dir = plan_dir("worker-fail-gate");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    host.dispatch_command("mode", "foreman").await.ok();
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;

    let messages = vec![
        json!({"role":"user","content":[{"type":"text","text":"do the task"}]}),
        worker_failure_result("call-worker", "error"),
        reviewer_tool_result("call-review", "PASS"),
        json!({"role":"assistant","content":[{"type":"text","text":"done"}],"stopReason":"stop"}),
    ];
    let result = emit_settle(&host, messages).await;
    assert_eq!(
        result["continue"], true,
        "failed worker must block even a reviewer PASS: {result}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn an_aborted_worker_blocks_reviewer_pass() {
    let dir = plan_dir("worker-abort-gate");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    host.dispatch_command("mode", "foreman").await.ok();
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;

    let messages = vec![
        json!({"role":"user","content":[{"type":"text","text":"do the task"}]}),
        worker_failure_result("call-worker", "aborted"),
        reviewer_tool_result("call-review", "PASS"),
        json!({"role":"assistant","content":[{"type":"text","text":"done"}],"stopReason":"stop"}),
    ];
    let result = emit_settle(&host, messages).await;
    assert_eq!(
        result["continue"], true,
        "aborted worker must block even a reviewer PASS: {result}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_resumed_failed_worker_still_blocks_a_later_reviewer_pass() {
    let dir = plan_dir("worker-fail-resume");
    let path = dir.join("session.jsonl");

    // First run journals the worker delegation but exits before the gate can
    // snapshot anything. On resume the worker call id must be reconstructed
    // from the Delegation event, not lost.
    let session1 = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status1 = Arc::new(FakeStatus::default());
    let (host1, _plugin1) = host_with(session1, status1);
    host1.dispatch_command("mode", "foreman").await.ok();
    emit_tool_input(&host1, "subagent", "call-worker", worker_input()).await;
    drop(host1);

    let session2 = FakeSession::with_path(true, &["subagent", "read"], path);
    // Flat message array: the real `SessionContextSnapshot.entries` shape.
    session2.set_entries(json!([
        {
            "role": "assistant",
            "content": [{
                "type": "toolCall",
                "id": "call-worker",
                "name": "subagent",
                "arguments": { "agent": "worker", "task": "write the file" }
            }]
        },
        worker_failure_result("call-worker", "error")
    ]));
    let status2 = Arc::new(FakeStatus::default());
    let (host2, _plugin2) = host_with(session2, status2);

    // A second reviewer delegation supersedes the old reviewer state but must
    // never hide the failed worker.
    emit_tool_input(&host2, "subagent", "call-review-2", reviewer_input()).await;
    let result = emit_settle(
        &host2,
        vec![
            json!({"role":"user","content":[{"type":"text","text":"do the task"}]}),
            worker_failure_result("call-worker", "error"),
            reviewer_tool_result("call-review-2", "PASS"),
            json!({"role":"assistant","content":[{"type":"text","text":"done"}],"stopReason":"stop"}),
        ],
    )
    .await;
    assert_eq!(
        result["continue"], true,
        "resumed worker failure must survive the journal replay: {result}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn submit_plan_requires_a_non_empty_verification_field() {
    let dir = plan_dir("require-verify");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "plan").await.ok();

    // Missing verification is rejected.
    let missing =
        emit_tool_input(&host, "submit_plan", "call-1", submit_plan_input("1. do x")).await;
    assert_eq!(missing["block"], true, "{missing}");
    assert!(
        missing["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("verification"),
        "{}",
        missing["reason"]
    );

    // Free-form prose is rejected even when non-empty: only executable
    // commands can be verified.
    let prose = emit_tool_input(
        &host,
        "submit_plan",
        "call-2",
        json!({"plan": "1. do x", "verification": "run the unit tests", "tasks": [{"subject": "do x", "status": "pending"}]}),
    )
    .await;
    assert_eq!(prose["block"], true, "{prose}");
    assert!(
        prose["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("verification"),
        "{}",
        prose["reason"]
    );

    let empty_array = emit_tool_input(
        &host,
        "submit_plan",
        "call-3",
        json!({"plan": "1. do x", "verification": [], "tasks": [{"subject": "do x", "status": "pending"}]}),
    )
    .await;
    assert_eq!(empty_array["block"], true, "{empty_array}");
    assert!(empty_array["reason"]
        .as_str()
        .unwrap_or_default()
        .contains("verification"));

    // An always-succeeding command is rejected: it would let the gate report
    // VERIFIED without exercising anything. The user approves the plan after
    // this check, so the plan itself must carry a real acceptance criterion.
    for vacuous in ["true", ":", "exit 0", "true;", "  TRUE  "] {
        let outcome = emit_tool_input(
            &host,
            "submit_plan",
            "call-vacuous",
            submit_plan_input_with_verification("1. do x", vacuous),
        )
        .await;
        assert_eq!(outcome["block"], true, "{vacuous}: {outcome}");
        let reason = outcome["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("always-succeeding") || reason.contains("cannot fail"),
            "`{vacuous}` must be refused as vacuous, got: {reason}"
        );
    }

    // A valid verification is accepted (blocked for approval, not rejected).
    let ok = emit_tool_input(
        &host,
        "submit_plan",
        "call-4",
        submit_plan_input_with_verification("1. do x", "python -m unittest"),
    )
    .await;
    let reason = ok["reason"].as_str().unwrap_or_default();
    assert_eq!(ok["block"], true, "{ok}");
    assert!(reason.contains("Plan approval pending"), "{reason}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// D3: auto lane selection
// ---------------------------------------------------------------------------

fn lane_sidecar(path: &std::path::Path) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".lane.json");
    PathBuf::from(os)
}

fn attempts_sidecar(path: &std::path::Path) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".attempts.json");
    PathBuf::from(os)
}

/// Drive a **normal-mode** session's contract gate to its UNVERIFIED limit.
///
/// The plan contract path matters here: `maybe_choose_lane` returns early unless
/// the session is `Mode::Normal`, so a foreman-mode session cannot exercise the
/// D2b read at all. An approved plan puts the session in Normal with a live
/// contract, and settling four times without verification exhausts the gate.
///
/// Returns the directory, the host, the session path, and the status sink.
async fn force_unverified_in_normal(
    name: &str,
) -> (std::path::PathBuf, PluginHost, PathBuf, Arc<FakeStatus>) {
    let dir = plan_dir(name);
    let (host, status) =
        approve_plan_with_contract(&dir, "1. build the thing", "python -m unittest").await;
    let path = dir.join("session.jsonl");
    // Three nudges, then the cap marks UNVERIFIED.
    for _ in 0..4 {
        emit_settle(&host, completed_turn(Vec::new())).await;
    }
    (dir, host, path, status)
}

fn temp_session(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "pir-mode-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("session.jsonl");
    (dir, path)
}

#[tokio::test(flavor = "current_thread")]
async fn a_small_prompt_routes_to_normal_and_records_its_lane_and_reason() {
    let (dir, path) = temp_session("lane-small");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    emit_prompt_text(&host, SMALL_PROMPT).await;

    assert_eq!(
        status.text("mode"),
        None,
        "a small task must not enter a gated lane"
    );
    let notices = ui.notices();
    let notice = notices
        .iter()
        .find(|notice| notice.contains("Task lane:"))
        .unwrap_or_else(|| panic!("no lane notice: {notices:?}"));
    assert!(notice.contains("small -> normal"), "{notice}");
    assert!(notice.contains("Reason:"), "{notice}");

    // The lane and its reason are on disk, which is what B1 will read.
    let recorded = std::fs::read_to_string(lane_sidecar(&path)).expect("lane sidecar");
    let value: Value = serde_json::from_str(&recorded).expect("lane json");
    assert_eq!(value["lane"], json!("small"), "{recorded}");
    assert_eq!(value["mode"], json!("normal"), "{recorded}");
    assert!(
        value["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty()),
        "{recorded}"
    );

    // Selection happens once: a later prompt in the same session does not
    // re-size, because the lane is a property of the task.
    emit_prompt_text(&host, LARGE_PROMPT).await;
    assert_eq!(status.text("mode"), None, "the lane is chosen once");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_large_prompt_routes_to_foreman_and_announces_the_change() {
    let (dir, path) = temp_session("lane-large");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    let (payload, result) = emit_prompt_text_both(&host, LARGE_PROMPT).await;

    assert_eq!(status.text("mode").as_deref(), Some("MODE: FOREMAN"));
    let section = payload["systemPromptOptions"]["sections"]["foreman_mode"]
        .as_str()
        .unwrap_or_default();
    assert!(
        section.contains("<foreman_mode>"),
        "the transition must carry the new contract into this same turn: {payload}"
    );
    // The transcript still holds the previous mode's instructions, so the
    // switch is stated outright — a lane switch is no quieter than a typed
    // `/mode`.
    let text = result["messages"]
        .as_array()
        .and_then(|messages| messages.first())
        .and_then(|message| message.pointer("/content/0/text"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(text.contains("MODE CHANGED to foreman"), "{result}");
    assert!(text.contains("Task lane: large -> foreman"), "{result}");

    let recorded = std::fs::read_to_string(lane_sidecar(&path)).expect("lane sidecar");
    let value: Value = serde_json::from_str(&recorded).expect("lane json");
    assert_eq!(value["lane"], json!("large"), "{recorded}");
    assert_eq!(value["mode"], json!("foreman"), "{recorded}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_large_prompt_never_enters_foreman_on_the_print_host() {
    // `pir print` is one-shot: no terminal, no follow-up turn, nobody to answer
    // the reviewer gate and nothing to render `/subagents`. Measured on a real
    // task, a large prompt routed here either dead-ended (`Tool subagent not
    // found` when the selection was narrow) or ran past the caller's wall
    // clock while delegating. The host MODE is the signal — not `has_ui`, which
    // an SDK fixture also lacks while a caller can still act on a worker
    // transcript.
    let (dir, path) = temp_session("lane-print");
    let session = FakeSession::with_host_mode_and_ui(
        true,
        &["subagent", "read"],
        path.clone(),
        ExtensionMode::Print,
        // Deliberately WITH a UI: the refusal must key off the host mode, and a
        // print host that somehow had a UI attached is still one-shot.
        true,
    );
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    emit_prompt_text(&host, LARGE_PROMPT).await;

    assert_eq!(
        status.text("mode"),
        None,
        "the one-shot print host must never carry a foreman badge"
    );
    let notices = ui.notices();
    let notice = notices
        .iter()
        .find(|notice| notice.contains("Task lane:"))
        .unwrap_or_else(|| panic!("no lane notice: {notices:?}"));
    assert!(notice.contains("demoted from foreman"), "{notice}");
    assert!(
        notice.contains("one-shot print run"),
        "the stated reason must name the host, not a generic 'no UI': {notice}"
    );

    let recorded = std::fs::read_to_string(lane_sidecar(&path)).expect("lane sidecar");
    let value: Value = serde_json::from_str(&recorded).expect("lane json");
    assert_eq!(value["lane"], json!("large"), "{recorded}");
    assert_eq!(value["mode"], json!("normal"), "{recorded}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_headless_sdk_host_is_not_demoted_like_the_print_host() {
    // The counterfactual: `ExtensionMode::Headless` is the SDK/embed default.
    // Such a session may drive a worker transcript itself, so it keeps the
    // foreman lane. Without this test the `Print` check could be widened to
    // "no UI" without anything failing.
    let (dir, path) = temp_session("lane-headless");
    let session = FakeSession::with_host_mode(
        true,
        &["subagent", "read"],
        path.clone(),
        ExtensionMode::Headless,
    );
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    emit_prompt_text(&host, LARGE_PROMPT).await;

    assert_eq!(
        status.text("mode").as_deref(),
        Some("MODE: FOREMAN"),
        "a headless SDK host keeps the lane; only the one-shot print host is refused"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_large_prompt_never_enters_foreman_when_its_workers_need_a_human() {
    // Manual approvals queue every worker for a decision. In `pir -p` nobody
    // can make it, so the run would park on the first worker and the task would
    // never finish.
    let (dir, path) = temp_session("lane-manual");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));
    host.dispatch_command("foreman", "approvals manual")
        .await
        .expect("manual approvals");

    emit_prompt_text(&host, LARGE_PROMPT).await;

    assert_eq!(
        status.text("mode"),
        None,
        "a lane that needs a human decision must not be chosen"
    );
    let notices = ui.notices();
    let notice = notices
        .iter()
        .find(|notice| notice.contains("Task lane:"))
        .unwrap_or_else(|| panic!("no lane notice: {notices:?}"));
    assert!(notice.contains("demoted from foreman"), "{notice}");
    assert!(notice.contains("manual"), "{notice}");

    let recorded = std::fs::read_to_string(lane_sidecar(&path)).expect("lane sidecar");
    let value: Value = serde_json::from_str(&recorded).expect("lane json");
    assert_eq!(value["mode"], json!("normal"), "{recorded}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_large_prompt_never_enters_foreman_without_the_subagent_tool() {
    // Foreman would block every mutation with no way to delegate it. An empty
    // active-tool snapshot means the host does not expose the set at all, so it
    // is never treated as "missing" — this fixture supplies a non-empty one.
    let (dir, path) = temp_session("lane-nosubagent");
    let session = FakeSession::with_path(true, &["read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    emit_prompt_text(&host, LARGE_PROMPT).await;

    assert_eq!(status.text("mode"), None);
    let notices = ui.notices();
    let notice = notices
        .iter()
        .find(|notice| notice.contains("Task lane:"))
        .unwrap_or_else(|| panic!("no lane notice: {notices:?}"));
    assert!(notice.contains("demoted from foreman"), "{notice}");
    assert!(notice.contains("subagent"), "{notice}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_user_typed_mode_outranks_the_sizer() {
    // The sizer must never re-route a user who already said what they wanted,
    // and it must not silently undo a `/mode normal` either.
    let (dir, path) = temp_session("lane-user-normal");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    let switched = host
        .dispatch_command("mode", "normal")
        .await
        .expect("mode normal");
    assert!(switched.ok, "{switched:?}");

    emit_prompt_text(&host, LARGE_PROMPT).await;

    assert_eq!(
        status.text("mode"),
        None,
        "an explicit `/mode normal` must not be overridden by the sizer"
    );
    assert!(
        !ui.notices()
            .iter()
            .any(|notice| notice.contains("Task lane:")),
        "a user-chosen mode must not be re-derived: {:?}",
        ui.notices()
    );
    // No lane was chosen. What the record holds is the *user's* decision, which
    // is what has to survive a resume.
    let recorded: Value =
        serde_json::from_str(&std::fs::read_to_string(lane_sidecar(&path)).expect("lane record"))
            .expect("lane json");
    assert_eq!(
        recorded["lane"],
        Value::Null,
        "no lane may be recorded when the sizer did not choose one: {recorded}"
    );
    assert_eq!(recorded["userChose"], json!(true), "{recorded}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn switching_out_of_a_chosen_foreman_lane_mid_run_is_refused() {
    // The lane's guarantee is the independent reviewer. Leaving it while the
    // task is still running abandons exactly what the task was routed for.
    let (dir, path) = temp_session("lane-refuse");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with_ui(
        Arc::clone(&session),
        Arc::clone(&status),
        Arc::new(FakeUi::default()),
    );

    emit_prompt_text(&host, LARGE_PROMPT).await;
    assert_eq!(status.text("mode").as_deref(), Some("MODE: FOREMAN"));

    // Mid-run: the session is not idle.
    session.set_idle(false);
    let refused = host
        .dispatch_command("mode", "normal")
        .await
        .expect("mode normal");
    assert!(!refused.ok, "{refused:?}");
    let reason = refused.error.unwrap_or_default();
    assert!(reason.contains("large"), "{reason}");
    assert!(reason.contains("guarantee"), "{reason}");
    assert_eq!(
        status.text("mode").as_deref(),
        Some("MODE: FOREMAN"),
        "a refused switch must not change the mode"
    );

    // Idle again: the user may well be done with the task, so the switch works.
    session.set_idle(true);
    let allowed = host
        .dispatch_command("mode", "normal")
        .await
        .expect("mode normal");
    assert!(allowed.ok, "{allowed:?}");
    assert_eq!(status.text("mode"), None);
    let recorded: Value =
        serde_json::from_str(&std::fs::read_to_string(lane_sidecar(&path)).expect("lane record"))
            .expect("lane json");
    assert_eq!(
        recorded["lane"],
        Value::Null,
        "leaving the lane must retire it, or a resume would resurrect it: {recorded}"
    );
    assert_eq!(
        recorded["userChose"],
        json!(true),
        "the override must outlive the process, or a resume would re-size and jump back"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_user_override_survives_a_resume() {
    // The override is a decision about the *session*, so it has to outlive the
    // process. Otherwise resuming re-runs the sizer over a fresh prompt and
    // walks straight back into the lane the user left.
    let (dir, path) = temp_session("lane-override-resume");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let first = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with_ui(
        Arc::clone(&session),
        Arc::clone(&first),
        Arc::new(FakeUi::default()),
    );
    emit_prompt_text(&host, LARGE_PROMPT).await;
    assert_eq!(first.text("mode").as_deref(), Some("MODE: FOREMAN"));

    session.set_idle(true);
    let left = host
        .dispatch_command("mode", "normal")
        .await
        .expect("mode normal");
    assert!(left.ok, "{left:?}");

    let resumed = Arc::new(FakeStatus::default());
    let (restarted, _plugin) = host_with_ui(
        FakeSession::with_path(true, &["subagent", "read"], path.clone()),
        Arc::clone(&resumed),
        Arc::new(FakeUi::default()),
    );
    let mut start = json!({ "type": "session_start", "reason": "resume" });
    restarted
        .emit("session_start", &mut start)
        .await
        .expect("restore session");

    emit_prompt_text(&restarted, LARGE_PROMPT).await;
    assert_eq!(
        resumed.text("mode"),
        None,
        "a restored user override must not be re-derived by the sizer"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_mid_size_prompt_finishes_without_pending_approvals() {
    // The Medium lane is `normal` + D1's floor, never `plan`: `submit_plan`
    // only parks an approval a human must decide, and `pir -p` has no human.
    let (dir, path) = temp_session("lane-medium");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    emit_prompt_text(&host, "refactor the parser, then rerun the suite").await;

    assert_eq!(status.text("mode"), None, "medium must stay in normal");
    let recorded = std::fs::read_to_string(lane_sidecar(&path)).expect("lane sidecar");
    let value: Value = serde_json::from_str(&recorded).expect("lane json");
    assert_eq!(value["lane"], json!("medium"), "{recorded}");
    assert_eq!(value["mode"], json!("normal"), "{recorded}");

    let approvals = host
        .dispatch_command("approvals", "")
        .await
        .expect("approvals command");
    let text = approvals.error.unwrap_or_default();
    assert!(
        text.contains("No pending approvals"),
        "a headless run may not end waiting for a decision: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_resumed_session_keeps_the_lane_it_was_routed_to() {
    // A task routed to foreman and interrupted is still that task. Re-sizing it
    // from a fresh prompt would silently re-route it, so the record wins.
    let (dir, path) = temp_session("lane-resume");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with_ui(
        Arc::clone(&session),
        Arc::clone(&status),
        Arc::new(FakeUi::default()),
    );
    emit_prompt_text(&host, LARGE_PROMPT).await;
    assert_eq!(status.text("mode").as_deref(), Some("MODE: FOREMAN"));

    // A fresh plugin instance restoring the same session.
    let restarted_status = Arc::new(FakeStatus::default());
    let (restarted, _plugin) = host_with_ui(
        FakeSession::with_path(true, &["subagent", "read"], path.clone()),
        Arc::clone(&restarted_status),
        Arc::new(FakeUi::default()),
    );
    let mut start = json!({ "type": "session_start", "reason": "resume" });
    restarted
        .emit("session_start", &mut start)
        .await
        .expect("restore session");

    assert_eq!(
        restarted_status.text("mode").as_deref(),
        Some("MODE: FOREMAN"),
        "the persisted lane must restore its mode"
    );
    // The mode sidecar is the authority for the mode; the lane record only has
    // to keep the sizer from re-deciding. A small prompt now must not demote it.
    emit_prompt_text(&restarted, SMALL_PROMPT).await;
    assert_eq!(
        restarted_status.text("mode").as_deref(),
        Some("MODE: FOREMAN"),
        "a resumed task must not be re-sized mid-flight"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn mode_auto_hands_the_lane_back_to_the_sizer() {
    // Without a way back, one `/mode normal` would silence the sizer for the
    // rest of the session.
    let (dir, path) = temp_session("lane-auto");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with_ui(
        Arc::clone(&session),
        Arc::clone(&status),
        Arc::new(FakeUi::default()),
    );

    host.dispatch_command("mode", "normal")
        .await
        .expect("mode normal");
    emit_prompt_text(&host, LARGE_PROMPT).await;
    assert_eq!(status.text("mode"), None, "the override is honoured first");

    let resumed = host
        .dispatch_command("mode", "auto")
        .await
        .expect("mode auto");
    assert!(resumed.ok, "{resumed:?}");
    assert!(
        !lane_sidecar(&path).exists(),
        "`/mode auto` must forget the override, not keep blocking the sizer"
    );

    emit_prompt_text(&host, LARGE_PROMPT).await;
    assert_eq!(
        status.text("mode").as_deref(),
        Some("MODE: FOREMAN"),
        "the sizer must be free to route again"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn mode_auto_is_refused_while_a_chosen_lane_is_running() {
    // Re-enabling selection mid-run would let the next prompt re-size a task
    // that is already in flight — the guarantee change the refusal exists for.
    let (dir, path) = temp_session("lane-auto-busy");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with_ui(
        Arc::clone(&session),
        Arc::clone(&status),
        Arc::new(FakeUi::default()),
    );
    emit_prompt_text(&host, LARGE_PROMPT).await;
    assert_eq!(status.text("mode").as_deref(), Some("MODE: FOREMAN"));

    session.set_idle(false);
    let refused = host
        .dispatch_command("mode", "auto")
        .await
        .expect("mode auto");
    assert!(!refused.ok, "{refused:?}");
    assert_eq!(
        status.text("mode").as_deref(),
        Some("MODE: FOREMAN"),
        "a refused request must not change anything"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// D2b: the failed-attempt sizing input
// ---------------------------------------------------------------------------

/// A task that lost the gate is counted once, and that count lifts the same
/// prompt out of Small.
///
/// The count lives in a per-session sidecar because nothing connects a session
/// to B1's task record yet — see the constant's doc comment in the mode plugin.
///
/// The test must stay in **Normal** for the count to be written at all:
/// `maybe_choose_lane` returns early in every other mode. An approved plan puts
/// the session in Normal with a live contract, and that contract's gate is what
/// produces the UNVERIFIED the count records.
///
/// **What this does not assert, and why.** It does not assert that the second
/// prompt in the *same* session routes to a bigger lane: D3 deliberately picks a
/// lane once per session (`chosen_lane().is_some()` short-circuits), so a
/// second prompt keeps the first lane. That guarantee is D3's and stays. The
/// count's job is to size the *next* sizing call — asserted directly on the
/// sizer below, which is the composition point the mode plugin uses.
#[tokio::test(flavor = "current_thread")]
async fn a_task_that_lost_the_gate_is_counted_and_leaves_small() {
    let (dir, host, path, status) = force_unverified_in_normal("d2b-failed-once").await;

    // Precondition: the gate really did exhaust its nudges. If it did not, the
    // rest of the test would be about nothing.
    assert_eq!(
        status.text("mode_phase").as_deref(),
        Some("PHASE: UNVERIFIED"),
        "the fixture must reach UNVERIFIED before anything is counted"
    );

    // The next prompt is the boundary that settles the count *and* sizes with
    // it. A prompt this small is Small on its own; with one recorded failure
    // the sizer must refuse to call it Small again.
    emit_prompt_text(&host, SMALL_PROMPT).await;

    let value: Value = serde_json::from_str(
        &std::fs::read_to_string(attempts_sidecar(&path)).expect("read attempts sidecar"),
    )
    .expect("parse attempts sidecar");
    assert_eq!(
        value["failed"].as_u64(),
        Some(1),
        "the failed task was settled exactly once: {value}"
    );

    // The count is what D2b delivers. What it *does* with it is `size_task`'s
    // rule ("a retry is never small again"), covered by that crate's own
    // table tests; here the observable fact is that the count reached disk and
    // is therefore available to the next sizing call.
    //
    // The second prompt in the same session keeps D3's once-per-session lane
    // (`chosen_lane().is_some()` short-circuits re-selection), so the count's
    // effect lands on the *next* session that reads this sidecar, not on this
    // prompt. That is D3's guarantee and this change does not touch it.
    assert_eq!(
        status.text("mode").as_deref(),
        None,
        "the session keeps D3's once-per-session lane; the count sizes a later one"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The count is **read**, not just written: a session whose sidecar already says
/// one task failed lifts a small prompt out of `Small` on its very first sizing
/// call.
///
/// This is the half the write-side tests cannot cover. Without it, deleting the
/// `failed_attempts: Some(persisted_failed_attempts(..))` line would leave every
/// test green, because the count would reach disk and then be ignored.
#[tokio::test(flavor = "current_thread")]
async fn a_recorded_failure_lifts_the_next_sizing_call_out_of_small() {
    let (dir, path) = temp_session("d2b-read");
    // A previous session left one failure behind; no lane was ever chosen, so
    // this host is free to size from scratch.
    std::fs::write(
        attempts_sidecar(&path),
        serde_json::to_vec(&json!({ "version": 1, "failed": 1 })).expect("serialize"),
    )
    .expect("seed attempts sidecar");

    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    emit_prompt_text(&host, SMALL_PROMPT).await;

    assert_eq!(
        status.text("mode").as_deref(),
        Some("MODE: FOREMAN"),
        "a prompt that is Small on its own must be routed up a lane when one \
         earlier task in this session already failed: {:?}",
        ui.notices()
    );

    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test(flavor = "current_thread")]
async fn a_session_with_no_failures_still_sizes_small_tasks_small() {
    let (dir, path) = temp_session("d2b-clean");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    emit_prompt_text(&host, SMALL_PROMPT).await;

    assert_eq!(
        status.text("mode"),
        None,
        "no recorded failure, so the small prompt stays in normal"
    );
    assert!(
        !attempts_sidecar(&path).exists(),
        "a clean session must not write an attempts sidecar"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A malformed sidecar must not inflate a task into a bigger lane: the count
/// is optimisation input, and losing it degrades to sizing by the prompt.
#[tokio::test(flavor = "current_thread")]
async fn a_malformed_attempts_sidecar_is_ignored() {
    let (dir, path) = temp_session("d2b-malformed");
    std::fs::write(attempts_sidecar(&path), b"{ this is not json").expect("write junk");
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    emit_prompt_text(&host, SMALL_PROMPT).await;

    assert_eq!(
        status.text("mode"),
        None,
        "unreadable input must fall back to the prompt-only sizing, not escalate"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A recorded failure is counted once, not once per prompt.
///
/// The gate de-duplicates identical phases, so without a separate flag a
/// session could cross several prompt boundaries while still Unverified and
/// count the same task repeatedly.
#[tokio::test(flavor = "current_thread")]
async fn one_failed_task_counts_once_across_prompt_boundaries() {
    let (dir, host, path, _status) = force_unverified_in_normal("d2b-once").await;

    // First boundary settles the failure; the next three see the same
    // UNVERIFIED phase and must not count it again.
    for _ in 0..4 {
        emit_prompt_text(&host, SMALL_PROMPT).await;
    }

    let value: Value = serde_json::from_str(
        &std::fs::read_to_string(attempts_sidecar(&path)).expect("read attempts sidecar"),
    )
    .expect("parse attempts sidecar");
    assert_eq!(
        value["failed"].as_u64(),
        Some(1),
        "four prompt boundaries over one Unverified task is still one failure: {value}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// D4: escalation on failure, never on vibes
// ---------------------------------------------------------------------------

fn checks_sidecar(path: &std::path::Path) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".checks.json");
    PathBuf::from(os)
}

/// A session that sizes its own small lane and declares a check, so the gate
/// can actually fail it.
///
/// The lane must come from the sizer: `/mode …` sets `user_chose_mode`, which
/// outranks escalation by design, so a test that typed a mode would be testing
/// the refusal path instead. Declared checks are seeded the way `--check`
/// persists them, followed by the `session_start` that loads them.
async fn failing_small_lane(
    label: &str,
    active: &'static [&'static str],
) -> (PathBuf, PluginHost, PathBuf, Arc<FakeStatus>, Arc<FakeUi>) {
    let dir = plan_dir(label);
    let path = dir.join("session.jsonl");
    std::fs::write(
        checks_sidecar(&path),
        serde_json::to_vec(&json!({ "version": 1, "checks": ["cargo test"] })).expect("serialize"),
    )
    .expect("seed checks sidecar");
    let session = FakeSession::with_path(true, active, path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(Arc::clone(&session), Arc::clone(&status), Arc::clone(&ui));
    let mut start = json!({ "type": "session_start", "reason": "new" });
    host.emit("session_start", &mut start)
        .await
        .expect("emit session_start");
    (dir, host, path, status, ui)
}

/// Drive one whole task in the current lane to its UNVERIFIED cap.
///
/// A task = one prompt plus the settles that follow it. The failure is only
/// *recorded* at the next prompt boundary, because the gate has no
/// `PluginContext` to write the count with — the same seam D2b documents.
async fn fail_one_task(host: &PluginHost, status: &Arc<FakeStatus>) {
    emit_prompt_text(host, SMALL_PROMPT).await;
    // Three nudges, then the cap.
    for _ in 0..4 {
        let _ = emit_settle(host, completed_turn(Vec::new())).await;
    }
    assert_eq!(
        status.text("mode_phase").as_deref(),
        Some("PHASE: UNVERIFIED"),
        "the fixture must actually fail the task"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_lane_that_fails_twice_escalates_to_foreman() {
    let (dir, host, path, status, ui) =
        failing_small_lane("d4-twice", &["subagent", "read", "bash"]).await;

    // Task 1 fails. One failure is a rework budget, not a lane verdict.
    fail_one_task(&host, &status).await;
    assert_eq!(
        status.text("mode"),
        None,
        "one failed task must not change the lane: {:?}",
        ui.notices()
    );

    // Task 2 fails in the same lane. Its failure is not on disk until the next
    // boundary, so the lane is still small here — that is the documented seam,
    // not a gap in the escalation.
    fail_one_task(&host, &status).await;
    assert_eq!(
        status.text("mode"),
        None,
        "the second failure is settled at the next prompt boundary"
    );

    // The boundary itself settles the second failure and escalates, so the
    // task this prompt starts runs under the stronger guarantee.
    emit_prompt_text(&host, SMALL_PROMPT).await;
    assert_eq!(
        status.text("mode").as_deref(),
        Some("MODE: FOREMAN"),
        "two failed tasks in one session must escalate: {:?}",
        ui.notices()
    );

    // The upgrade is recorded as the lane, so a resume keeps it rather than
    // re-sizing back into the lane that failed.
    let recorded = std::fs::read_to_string(lane_sidecar(&path)).expect("lane sidecar");
    let value: Value = serde_json::from_str(&recorded).expect("lane json");
    assert_eq!(value["lane"], json!("large"), "{recorded}");
    assert_eq!(value["mode"], json!("foreman"), "{recorded}");
    assert!(
        value["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("escalated")),
        "{recorded}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_single_failure_never_escalates() {
    let (dir, host, _path, status, ui) =
        failing_small_lane("d4-once", &["subagent", "read", "bash"]).await;

    fail_one_task(&host, &status).await;
    // This boundary settles the one failure; escalation needs a second.
    emit_prompt_text(&host, SMALL_PROMPT).await;
    assert_eq!(
        status.text("mode"),
        None,
        "one failure is rework, not escalation: {:?}",
        ui.notices()
    );
    assert!(
        !ui.notices().iter().any(|notice| notice.contains("escalat")),
        "nothing may mention escalation after one failure: {:?}",
        ui.notices()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn escalation_is_refused_when_foreman_cannot_delegate() {
    // Same host limit the sizer obeys: without `subagent`, foreman would block
    // every mutation with no way to hand it off, so escalating there would park
    // the task for good. The lane stays put and the refusal is visible.
    let (dir, host, _path, status, ui) =
        failing_small_lane("d4-nosubagent", &["read", "bash"]).await;

    fail_one_task(&host, &status).await;
    fail_one_task(&host, &status).await;
    emit_prompt_text(&host, SMALL_PROMPT).await;

    assert_eq!(
        status.text("mode"),
        None,
        "escalating into a lane that cannot delegate must be refused"
    );
    let notices = ui.notices();
    assert!(
        notices
            .iter()
            .any(|notice| notice.contains("escalation to foreman refused")),
        "the refusal must be visible: {notices:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_user_chosen_mode_is_never_escalated() {
    // An explicit `/mode normal` outranks the sizer, so it must outrank
    // escalation too — otherwise a human instruction is silently overridden by
    // a heuristic after two failures.
    //
    // `leave_chosen_lane` clears the recorded lane, so the escalation has no
    // lane to raise and refuses before reaching its other guards. That is the
    // behavior under test; the guard itself is defense in depth.
    let (dir, host, _path, status, ui) =
        failing_small_lane("d4-userchose", &["subagent", "read", "bash"]).await;
    host.dispatch_command("mode", "normal")
        .await
        .expect("user chooses normal");
    assert!(
        !lane_sidecar(&_path).exists() || {
            let value: Value =
                serde_json::from_str(&std::fs::read_to_string(lane_sidecar(&_path)).expect("lane"))
                    .expect("lane json");
            value["lane"].is_null()
        },
        "a user-chosen mode must clear the sizer's lane"
    );

    fail_one_task(&host, &status).await;
    fail_one_task(&host, &status).await;
    emit_prompt_text(&host, SMALL_PROMPT).await;

    assert_eq!(
        status.text("mode"),
        None,
        "a user-chosen mode is not the sizer's to escalate: {:?}",
        ui.notices()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// D3-medium: the third lane, and what makes it a lane
// ---------------------------------------------------------------------------

/// A prompt the sizer must classify **medium**: two deliverables, no sequence,
/// fewer than four. (`LARGE_PROMPT` has four and is Large.)
const MEDIUM_PROMPT: &str = "- fix the duration parser\n- add a regression test";

fn checks_with_source(path: &std::path::Path, source: &str) {
    std::fs::write(
        checks_sidecar(path),
        serde_json::to_vec(&json!({
            "version": 1,
            "checks": ["cargo test"],
            "source": source,
        }))
        .expect("serialize checks"),
    )
    .expect("seed checks sidecar");
}

/// A session whose checks came from a planned task sizes Medium and **stays**
/// Medium: the checks were written for this task, so the lane is a different
/// promise from Small's flag-armed floor.
#[tokio::test(flavor = "current_thread")]
async fn a_planned_task_keeps_the_medium_lane() {
    let dir = plan_dir("d3m-planned");
    let path = dir.join("session.jsonl");
    checks_with_source(&path, "planned_task");
    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));
    let mut start = json!({ "type": "session_start", "reason": "new" });
    host.emit("session_start", &mut start)
        .await
        .expect("emit session_start");

    emit_prompt_text(&host, MEDIUM_PROMPT).await;

    let notices = ui.notices();
    let notice = notices
        .iter()
        .find(|notice| notice.contains("Task lane:"))
        .unwrap_or_else(|| panic!("no lane notice: {notices:?}"));
    assert!(notice.contains("medium -> normal"), "{notice}");

    let recorded: Value =
        serde_json::from_str(&std::fs::read_to_string(lane_sidecar(&path)).expect("lane"))
            .expect("lane json");
    assert_eq!(recorded["lane"], json!("medium"), "{recorded}");
    assert_eq!(recorded["checkSource"], json!("planned_task"), "{recorded}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The lane name is the task's **size**, and the check source is a separate
/// fact. A Medium-shaped task armed only by a `--check` line is still Medium —
/// it just carries Small's weaker floor, and the ledger must say that rather
/// than renaming the task or overstating the guarantee.
#[tokio::test(flavor = "current_thread")]
async fn a_flag_armed_medium_task_records_a_flag_source() {
    let dir = plan_dir("d3m-flag");
    let path = dir.join("session.jsonl");
    checks_with_source(&path, "flag");
    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));
    let mut start = json!({ "type": "session_start", "reason": "new" });
    host.emit("session_start", &mut start)
        .await
        .expect("emit session_start");

    emit_prompt_text(&host, MEDIUM_PROMPT).await;

    let notices = ui.notices();
    let notice = notices
        .iter()
        .find(|notice| notice.contains("Task lane:"))
        .unwrap_or_else(|| panic!("no lane notice: {notices:?}"));
    assert!(notice.contains("medium -> normal"), "{notice}");

    let recorded: Value =
        serde_json::from_str(&std::fs::read_to_string(lane_sidecar(&path)).expect("lane"))
            .expect("lane json");
    assert_eq!(
        recorded["lane"],
        json!("medium"),
        "the size is the size, whatever armed the floor: {recorded}"
    );
    assert_eq!(
        recorded["checkSource"],
        json!("flag"),
        "a flag-armed floor is Small's guarantee inside a Medium task: {recorded}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A sidecar written before `source` existed reads as `flag` — the only
/// producer there was — rather than inventing a planned-task guarantee.
#[tokio::test(flavor = "current_thread")]
async fn a_legacy_checks_sidecar_reads_as_a_flag_not_a_plan() {
    let dir = plan_dir("d3m-legacy");
    let path = dir.join("session.jsonl");
    std::fs::write(
        checks_sidecar(&path),
        serde_json::to_vec(&json!({ "version": 1, "checks": ["cargo test"] })).expect("serialize"),
    )
    .expect("seed checks sidecar");
    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));
    let mut start = json!({ "type": "session_start", "reason": "new" });
    host.emit("session_start", &mut start)
        .await
        .expect("emit session_start");

    emit_prompt_text(&host, MEDIUM_PROMPT).await;

    let recorded: Value =
        serde_json::from_str(&std::fs::read_to_string(lane_sidecar(&path)).expect("lane"))
            .expect("lane json");
    assert_eq!(
        recorded["checkSource"],
        json!("flag"),
        "an old sidecar can only have come from the flag: {recorded}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `--check` on this invocation replaces a planned-task source: the human's
/// flag is the producer now, and a stale `planned_task` marker would let the
/// ledger claim a guarantee the session no longer has.
#[tokio::test(flavor = "current_thread")]
async fn an_explicit_check_replaces_the_planned_source() {
    let dir = plan_dir("d3m-override");
    let path = dir.join("session.jsonl");
    checks_with_source(&path, "planned_task");
    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));
    let mut start = json!({ "type": "session_start", "reason": "new" });
    host.emit("session_start", &mut start)
        .await
        .expect("emit session_start");

    emit_prompt_text(&host, MEDIUM_PROMPT).await;
    let first: Value =
        serde_json::from_str(&std::fs::read_to_string(lane_sidecar(&path)).expect("lane"))
            .expect("lane json");
    assert_eq!(first["lane"], json!("medium"), "{first}");

    // A `/mode auto` forgets the lane, so the next prompt re-sized — and this
    // time the flag supplies the checks.
    host.dispatch_command("mode", "auto")
        .await
        .expect("mode auto");
    // `--check` reaches the plugin through the process environment, which the
    // tree's convention confines to a single-threaded test — this one is.
    std::env::set_var("PIR_CHECK", "cargo test");
    let mut start = json!({ "type": "session_start", "reason": "resume" });
    host.emit("session_start", &mut start)
        .await
        .expect("emit session_start");
    std::env::remove_var("PIR_CHECK");

    emit_prompt_text(&host, MEDIUM_PROMPT).await;
    let second: Value =
        serde_json::from_str(&std::fs::read_to_string(lane_sidecar(&path)).expect("lane"))
            .expect("lane json");
    assert_eq!(
        second["lane"],
        json!("medium"),
        "the task is still Medium-sized: {second}"
    );
    assert_eq!(
        second["checkSource"],
        json!("flag"),
        "the human's flag replaced the planned source, so the floor is Small's: {second}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// The reviewer gate's payload shapes
//
// `subagent` now runs in the background by default, so a run's transcript
// carries the same result twice: the synchronous `toolResult` the model sees
// (a shell whose `details.results` is absent) and the later
// `backgroundToolResult` custom message that actually holds the verdict. The
// gate used to read only the shell, so a passing reviewer was invisible and
// every foreman run settled `UNVERIFIED`. These pin the shapes by hand
// because one end-to-end run cannot show which of them the gate consumed.
// ---------------------------------------------------------------------------

use pir::plugins::builtin::mode::{
    reviewer_evidence_for_tests, reviewer_passed_for_tests, worker_failed_for_tests,
};

/// The synchronous result the model sees when a `subagent` call goes to the
/// background: no `details.results`, only a pointer to the call id.
fn background_shell(call_id: &str) -> serde_json::Value {
    json!({
        "role": "toolResult",
        "toolCallId": call_id,
        "toolName": "subagent",
        "content": [{"type": "text", "text":
            format!("Tool 'subagent' is running in the background (callId: {call_id}).")}],
        "details": {"background": true, "callId": call_id, "toolName": "subagent"},
        "isError": false,
    })
}

/// The custom message the background result arrives as, nested exactly as the
/// runtime writes it: the agent results sit one `details` level below the
/// notice's own `details`.
fn background_result(call_id: &str, verdict: &str) -> serde_json::Value {
    json!({
        "role": "custom",
        "customType": "backgroundToolResult",
        "content": format!("<background-tool-result tool=\"subagent\" callId=\"{call_id}\" status=\"ok\">{verdict}</background-tool-result>"),
        "display": false,
        "details": {
            "callId": call_id,
            "toolName": "subagent",
            "status": "ok",
            "details": {
                "mode": "single",
                "results": [{
                    "agent": "reviewer",
                    "exitCode": 0,
                    "messages": [
                        {"role": "user", "content": [{"type": "text", "text": "verify"}]},
                        {"role": "assistant", "content": [{"type": "text", "text": verdict}]}
                    ]
                }]
            }
        },
    })
}

fn gate_payload(messages: Vec<serde_json::Value>) -> serde_json::Value {
    json!({"context": {"llmMessages": messages, "contextEntries": []}})
}

#[test]
fn a_plain_pass_report_quotes_the_reviewers_evidence_line() {
    // The gate's contract accepts a plain verdict line; the delivery report
    // must not then print `Verification: reviewer PASS — "PASS"`, which tells
    // the human nothing. The explicit evidence line wins.
    let (pass, evidence, visual) = reviewer_evidence_for_tests(
        "PASS
Evidence: worker.txt contains WORKER_OK.",
    );
    assert!(pass);
    assert_eq!(evidence, "worker.txt contains WORKER_OK.");
    assert!(visual.is_empty());

    // A plain verdict with no evidence line falls back to the verdict itself.
    let (pass, evidence, _) = reviewer_evidence_for_tests("FAIL: missing regression test");
    assert!(!pass);
    assert_eq!(evidence, "FAIL: missing regression test");

    // A fenced JSON verdict keeps its structured evidence and visual.
    let (pass, evidence, visual) = reviewer_evidence_for_tests(
        "```json
{\"verdict\":\"PASS\",\"evidence\":\"cargo test passed\",\"visual\":true}
```",
    );
    assert!(pass);
    assert_eq!(evidence, "cargo test passed");
    assert_eq!(visual, "verified");
}

#[test]
fn a_background_reviewer_pass_is_seen_by_the_gate() {
    // Only the custom message carries the verdict; the shell in `llmMessages`
    // must not shadow it.
    let payload = gate_payload(vec![background_result("call-9", "PASS\nEvidence: ok")]);
    assert!(reviewer_passed_for_tests(&payload, "call-9"));
}

#[test]
fn the_shell_alone_is_not_a_verdict() {
    // The empty shell says "running in the background". If the gate ever reads
    // it as the result, every foreman run ends UNVERIFIED even after a PASS.
    let payload = gate_payload(vec![background_shell("call-9")]);
    assert!(!reviewer_passed_for_tests(&payload, "call-9"));
}

#[test]
fn a_custom_message_in_context_entries_is_read_too() {
    // The projection renders a `custom_message` as plain user text and drops
    // `details`, so the structured form survives only in `contextEntries`.
    let payload = json!({"context": {
        "llmMessages": [background_shell("call-9")],
        "contextEntries": [{"sourceEntry": {
            "type": "custom_message",
            "custom_type": "backgroundToolResult",
            "content": "PASS\nEvidence: ok",
            "details": background_result("call-9", "PASS\nEvidence: ok").get("details").cloned().unwrap(),
        }}],
    }});
    assert!(reviewer_passed_for_tests(&payload, "call-9"));
}

#[test]
fn a_reviewer_fail_is_a_fail() {
    let payload = gate_payload(vec![background_result("call-9", "FAIL\nEvidence: no")]);
    assert!(!reviewer_passed_for_tests(&payload, "call-9"));
}

#[test]
fn another_calls_result_does_not_count() {
    let payload = gate_payload(vec![background_result("call-other", "PASS\nEvidence: ok")]);
    assert!(!reviewer_passed_for_tests(&payload, "call-9"));
}

#[test]
fn a_fail_is_not_overridden_by_json_quoted_later() {
    // A reviewer that says FAIL on its first line and then quotes the format
    // example (or an embedded CI result) must stay a FAIL. The old parser
    // scanned the whole message for `{...}`, so a quoted `verdict: PASS` won.
    let fail_then_example = "FAIL\nEvidence: the smoke command exited 3.\n\
        Format example: {\"verdict\":\"PASS\",\"evidence\":\"...\"}";
    let payload = gate_payload(vec![background_result("call-9", fail_then_example)]);
    assert!(!reviewer_passed_for_tests(&payload, "call-9"));

    // A quoted `result`/`status` key is not this contract's verdict at all.
    let quoted_status =
        "FAIL\nEvidence: the upstream log said {\"status\":\"PASS\"} but the run died.";
    let payload = gate_payload(vec![background_result("call-9", quoted_status)]);
    assert!(!reviewer_passed_for_tests(&payload, "call-9"));
}

#[test]
fn a_first_line_pass_with_evidence_is_still_a_pass() {
    // Tightening the parser must not reject an ordinary clean PASS: the old
    // `CRITERIA` reversal marker made `PASS: all criteria met` a failure.
    let payload = gate_payload(vec![background_result(
        "call-9",
        "PASS: all criteria met; no failures found.",
    )]);
    assert!(reviewer_passed_for_tests(&payload, "call-9"));
}

#[test]
fn a_message_wrapped_context_entry_is_matched() {
    // A projected entry wraps a persisted message as `{sourceEntry, messages}`,
    // and the tool fields then live at `sourceEntry.message.*`. Reading only
    // the `details` shapes left this entry unmatched, so the gate saw only the
    // shell and could never find a verdict.
    let payload = json!({"context": {
        "llmMessages": [],
        "contextEntries": [{
            "sourceEntry": {
                "type": "message",
                "message": {
                    "role": "toolResult",
                    "toolCallId": "call-9",
                    "toolName": "subagent",
                    "content": [{"type": "text", "text": "PASS\nEvidence: ok"}],
                    "isError": false,
                },
            },
            "messages": [],
        }],
    }});
    assert!(reviewer_passed_for_tests(&payload, "call-9"));
}

/// The payload `worker_failed_for_tests` reads: one background notice.
fn worker_gate_payload(message: serde_json::Value) -> serde_json::Value {
    gate_payload(vec![message])
}

#[test]
fn a_background_worker_that_errored_is_a_failure() {
    // The synchronous shell is always `ToolResult::ok`, so `isError` is dead
    // for a background call; `details.status` is the flag that carries it.
    let mut message = background_result("call-9", "worker finished");
    message["details"]["status"] = json!("error");
    message["details"]["details"]["results"][0]["agent"] = json!("worker");
    assert!(worker_failed_for_tests(
        &worker_gate_payload(message),
        "call-9"
    ));
}

#[test]
fn a_refused_subagent_that_ran_nothing_is_a_failure() {
    // `subagent`'s parameter/trust gates answer `ok` with an empty child list
    // and a message that carries no failure wording at all. The empty list is
    // the only signal, and it used to read as a successful worker: a later
    // reviewer PASS then certified work nobody did. The text here is
    // deliberately neutral so the empty-result rule is what decides.
    let mut message = background_result("call-9", "Provide exactly one mode.");
    message["details"]["details"]["results"] = json!([]);
    message["details"]["status"] = json!("ok");
    assert!(worker_failed_for_tests(
        &worker_gate_payload(message),
        "call-9"
    ));
}

#[test]
fn a_clean_worker_result_is_not_a_failure() {
    let mut message = background_result("call-9", "worker finished");
    message["details"]["details"]["results"][0]["agent"] = json!("worker");
    assert!(!worker_failed_for_tests(
        &worker_gate_payload(message),
        "call-9"
    ));
}

#[test]
fn a_worker_that_exited_non_zero_is_a_failure() {
    let mut message = background_result("call-9", "worker finished");
    message["details"]["details"]["results"][0]["agent"] = json!("worker");
    message["details"]["details"]["results"][0]["exitCode"] = json!(2);
    assert!(worker_failed_for_tests(
        &worker_gate_payload(message),
        "call-9"
    ));
}

// ---------------------------------------------------------------------------
// The foreman panel component
//
// `foreman_panel_for_tests` is the public seam (the same shape `todo` and
// `subagent` expose): the component itself is engine-internal, so the tests
// that pin its render/key/live-refresh behaviour drive it directly instead of
// reaching a terminal.
// ---------------------------------------------------------------------------

use pir::plugins::builtin::mode::foreman_panel_for_tests;
use pir::plugins::services::{FactoryRenderContext, OverlayComponent, OverlayDone};
use std::sync::atomic::AtomicU32;

fn panel_snapshot() -> Arc<RwLock<pir::plugins::builtin::mode::panel::ForemanSnapshot>> {
    Arc::new(RwLock::new(
        pir::plugins::builtin::mode::panel::ForemanSnapshot {
            mode: Some(pir::plugins::builtin::mode::ModeId::new("foreman")),
            phase: Some(pir::plugins::builtin::mode::Phase::Delegating),
            ..Default::default()
        },
    ))
}

fn panel_component(
    snapshot: Arc<RwLock<pir::plugins::builtin::mode::panel::ForemanSnapshot>>,
    done: OverlayDone,
) -> Arc<dyn OverlayComponent> {
    foreman_panel_for_tests(snapshot, done)
}

fn render(component: &Arc<dyn OverlayComponent>, width: usize) -> String {
    component
        .render(&FactoryRenderContext {
            width,
            height: None,
            theme: None,
            footer_data: None,
            request_render: None,
        })
        .join("\n")
}

/// The subagent activity board publishes worker rows on
/// `subagents_progress`; the foreman band and panel render them without
/// reaching into the subagent plugin.
#[tokio::test(flavor = "current_thread")]
async fn the_foreman_band_and_panel_show_live_workers_and_usage() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let bus: Arc<FakeBus> = Arc::new(FakeBus::default());
    let plugins = mode_plugins();
    let mode_plugin = Arc::clone(&plugins[0]);
    let host = PluginHost::build(None, plugins);
    let status_service: Arc<dyn StatusService> = status.clone();
    let ui_service: Arc<dyn UiService> = ui.clone();
    let event_service: Arc<dyn EventService> = bus.clone();
    host.bind_context(
        PluginServices::new()
            .with_session(session)
            .with_status(status_service)
            .with_ui(ui_service)
            .with_events(event_service)
            .build(),
    );
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enter foreman");

    bus.emit(
        pir::plugins::subagent::SUBAGENTS_PROGRESS_CHANNEL,
        json!({
            "workers": [
                {
                    "id": 1,
                    "agent": "worker",
                    "task": "write the file",
                    "state": "running",
                    "elapsed_ms": 12_300,
                    "turns": 3,
                    "tokens": 4_200,
                    "input": 2_100,
                    "output_tokens": 1_050,
                    "cache_read": 1_050,
                    "cache_write": 0,
                    "cost": 0.02,
                    "last": "edited src/a.rs"
                },
                {
                    "id": 2,
                    "agent": "reviewer",
                    "task": "review the result",
                    "state": "done",
                    "elapsed_ms": 4_000,
                    "turns": 1,
                    "tokens": 1_800,
                    "input": 900,
                    "output_tokens": 450,
                    "cache_read": 450,
                    "cache_write": 0,
                    "cost": 0.01,
                    "last": "PASS"
                }
            ]
        }),
    );

    let band = ui
        .widget_at("foreman_band", 200)
        .expect("the band is repainted for the workers")
        .join("\n");
    assert!(band.contains("workers 1 running · 1 done"), "{band}");
    assert!(band.contains("6.0k tok"), "{band}");

    // The PRODUCTION snapshot: the same bus rows through
    // `parse_worker_lines`/`usage_line_from`, not a hand-built fixture. A
    // wrong wire key (`output` vs `output_tokens`) or a broken usage sum
    // fails here.
    let snapshot = pir::plugins::builtin::mode::foreman_snapshot_for_tests(&*mode_plugin)
        .expect("mode plugin snapshot");
    assert_eq!(snapshot.workers.len(), 2);
    let worker = &snapshot.workers[0];
    assert_eq!(worker.agent, "worker");
    assert_eq!(
        worker.output, 1_050,
        "the token breakdown must land numeric"
    );
    assert_eq!(worker.input, 2_100);
    assert_eq!(worker.tokens, 4_200);
    assert!((worker.cost - 0.02).abs() < f64::EPSILON);
    assert_eq!(snapshot.usage.worker_tokens, 6_000);
    let lines = pir::plugins::builtin::mode::panel::panel_lines(&snapshot, 200).join(
        "
",
    );
    assert!(
        lines.contains(
            "◐ worker · write the file · running · 12.3s · 3 turns · 4.2k tok · edited src/a.rs"
        ),
        "{lines}"
    );
    assert!(
        lines.contains("✓ reviewer · review the result · done · 4.0s · 1 turn · 1.8k tok"),
        "{lines}"
    );
    assert!(lines.contains("Usage: 6.0k tok (workers 6.0k"), "{lines}");
}

/// A plugin host reused for another session (new_session / switch) must not
/// carry the previous session's worker board, usage ledger or delivery report
/// into the new one's band and panel.
#[tokio::test(flavor = "current_thread")]
async fn a_rebind_to_a_new_session_clears_the_previous_foreman_surface() {
    let dir = plan_dir("rebind-surface");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let bus: Arc<FakeBus> = Arc::new(FakeBus::default());
    let plugins = mode_plugins();
    let mode_plugin = Arc::clone(&plugins[0]);
    let host = PluginHost::build(None, plugins);
    let status_service: Arc<dyn StatusService> = status.clone();
    let ui_service: Arc<dyn UiService> = ui.clone();
    let event_service: Arc<dyn EventService> = bus.clone();
    host.bind_context(
        PluginServices::new()
            .with_session(session)
            .with_status(status_service)
            .with_ui(ui_service)
            .with_events(event_service)
            .build(),
    );
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enter foreman");
    bus.emit(
        pir::plugins::subagent::SUBAGENTS_PROGRESS_CHANNEL,
        json!({
            "workers": [{
                "id": 1,
                "agent": "worker",
                "task": "write the file",
                "state": "running",
                "elapsed_ms": 1_000,
                "turns": 1,
                "tokens": 1_000,
                "input": 500,
                "output_tokens": 500,
                "last": "working"
            }]
        }),
    );
    let mut message_payload = json!({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [{ "type": "text", "text": "done" }],
            "stopReason": "stop",
            "usage": {
                "input": 1_000,
                "output": 500,
                "cacheRead": 0,
                "cacheWrite": 0,
                "totalTokens": 1_500,
                "cost": { "total": 0.02 }
            }
        }
    });
    host.emit("message_end", &mut message_payload)
        .await
        .expect("emit message_end");
    let before = pir::plugins::builtin::mode::foreman_snapshot_for_tests(&*mode_plugin)
        .expect("mode snapshot");
    assert_eq!(before.workers.len(), 1);
    assert!(before.usage.total_tokens() > 0);

    // Rebind the same host to a fresh session with no journal.
    let next_dir = plan_dir("rebind-surface-next");
    let next_session =
        FakeSession::with_path(true, &["subagent", "read"], next_dir.join("s.jsonl"));
    host.bind_context(
        PluginServices::new()
            .with_session(next_session)
            .with_status(status.clone() as Arc<dyn StatusService>)
            .with_ui(ui.clone() as Arc<dyn UiService>)
            .with_events(bus.clone() as Arc<dyn EventService>)
            .build(),
    );
    let after = pir::plugins::builtin::mode::foreman_snapshot_for_tests(&*mode_plugin)
        .expect("mode snapshot");
    assert!(after.workers.is_empty(), "{:?}", after.workers);
    assert_eq!(after.usage.total_tokens(), 0, "{:?}", after.usage);
    assert!(after.report.is_none(), "{:?}", after.report);
    let outcome = host
        .dispatch_command("foreman", "report")
        .await
        .expect("report command");
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|text| text.contains("No delivery report yet")),
        "{:?}",
        outcome.error
    );
}

/// A verified foreman run emits one delivery report: changed files, reviewer
/// evidence, worktree outcome and usage; `/foreman report` returns the same
/// text after the notice has scrolled away.
#[tokio::test(flavor = "current_thread")]
async fn a_verified_run_delivers_one_report_with_changes_evidence_and_usage() {
    let dir = plan_dir("delivery-report");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;

    // The main agent's own usage arrives on `message_end`.
    let mut message_payload = json!({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [{ "type": "text", "text": "done" }],
            "stopReason": "stop",
            "usage": {
                "input": 1_000,
                "output": 500,
                "cacheRead": 500,
                "cacheWrite": 0,
                "totalTokens": 2_000,
                "cost": { "total": 0.05 }
            }
        }
    });
    let outcome = host
        .emit("message_end", &mut message_payload)
        .await
        .expect("emit message_end");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);

    let worker_result = json!({
        "role": "toolResult",
        "toolCallId": "call-worker",
        "toolName": "subagent",
        "isError": false,
        "content": [{ "type": "text", "text": "worker finished" }],
        "details": {
            "mode": "single",
            "agentScope": "user",
            "projectAgentsDir": null,
            "results": [{
                "agent": "worker",
                "agentSource": "builtin",
                "task": "write the file",
                "exitCode": 0,
                "messages": [
                    { "role": "user", "content": [{ "type": "text", "text": "write the file" }] },
                    {
                        "role": "assistant",
                        "content": [
                            { "type": "text", "text": "wrote the file" },
                            {
                                "type": "toolCall",
                                "id": "tc-1",
                                "name": "write",
                                "arguments": { "path": "src/a.rs", "content": "fn a() {}" }
                            }
                        ]
                    }
                ],
                "usage": {
                    "input": 5_000,
                    "output": 1_000,
                    "cacheRead": 2_000,
                    "cacheWrite": 500,
                    "cost": 0.12,
                    "turns": 2
                },
                "stderr": null,
                "stopReason": "stop",
                "worktree": {
                    "repo": "/repo",
                    "path": "/tmp/foreman-wt",
                    "branch": "foreman/worker-1",
                    "base": "abc123",
                    "merged": true,
                    "cleaned": true,
                    "error": null
                }
            }]
        }
    });
    let verdict = r#"{"verdict":"PASS","evidence":"cargo test passed, the panel renders","visual":"verified"}"#;
    submit_evidence(
        &host,
        "call-evidence",
        "pass",
        "cargo test passed, the panel renders",
        &["call-review"],
    )
    .await;
    let messages = completed_turn(vec![
        worker_result,
        reviewer_tool_result("call-review", verdict),
    ]);
    let result = emit_settle(&host, messages).await;
    assert_ne!(result["continue"], true, "{result}");

    let notices = ui.notices();
    let reports: Vec<&String> = notices
        .iter()
        .filter(|notice| notice.contains("FOREMAN REPORT · VERIFIED"))
        .collect();
    assert_eq!(
        reports.len(),
        1,
        "exactly one report per generation: {notices:?}"
    );
    let report = reports[0];
    assert!(report.contains("Changed: 1 file — src/a.rs"), "{report}");
    assert!(
        report.contains(
            "Verification: reviewer PASS — \"cargo test passed, the panel renders\" (visual: verified)"
        ),
        "{report}"
    );
    assert!(
        report.contains("Worktree: branch foreman/worker-1 merged, worktree cleaned"),
        "{report}"
    );
    assert!(
        report.contains("Workers: 2 workers · 2 turns · 8.0k tok"),
        "{report}"
    );
    assert!(
        report.contains("in 5.0k / out 1.0k / cache 2.0k / write 500 / $0.12"),
        "{report}"
    );
    assert!(
        report.contains("Main: 1 turn · 2.0k tok · $0.05"),
        "{report}"
    );
    // Total = main + delegated (worker + reviewer): the same sum the band
    // and panel show, so the three surfaces agree.
    assert!(
        report.contains("Total: 10k tok · cache 28% · $0.17"),
        "{report}"
    );
    assert!(report.contains("Next: review the diff"), "{report}");

    // `/foreman report` returns the same text after the notice is gone.
    let outcome = host
        .dispatch_command("foreman", "report")
        .await
        .expect("report command");
    assert_eq!(outcome.error.as_deref(), Some(report.as_str()));

    // A second settle of the same generation must not duplicate the report.
    let _ = emit_settle(&host, completed_turn(Vec::new())).await;
    let again = ui
        .notices()
        .into_iter()
        .filter(|notice| notice.contains("FOREMAN REPORT · VERIFIED"))
        .count();
    assert_eq!(again, 1, "the report is per worker generation");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `/foreman` with no argument opens the panel when a UI is attached, and
/// falls back to the text status without one.
#[tokio::test(flavor = "current_thread")]
async fn bare_foreman_opens_the_panel_when_a_ui_exists() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    host.dispatch_command("foreman", "")
        .await
        .expect("bare foreman");
    assert_eq!(ui.custom_opens(), 1, "bare /foreman opens the panel");

    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    let outcome = host
        .dispatch_command("foreman", "")
        .await
        .expect("bare foreman, no ui");
    let text = outcome.error.unwrap_or_default();
    assert!(text.contains("Foreman settings:"), "{text}");
}

/// The gate notices render as readable cards through the native
/// `MessageRenderer` the mode builtin registers, not as `[foreman_gate]` JSON.
#[test]
fn the_gate_renderer_prints_a_titled_card() {
    #[derive(Default)]
    struct Renderers {
        messages: Mutex<Vec<(String, Arc<dyn pir::plugins::services::MessageRenderer>)>>,
    }
    impl pir::plugins::services::RendererService for Renderers {
        fn register_message(
            &self,
            custom_type: &str,
            renderer: Arc<dyn pir::plugins::services::MessageRenderer>,
        ) {
            self.messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((custom_type.to_owned(), renderer));
        }
    }
    let renderers = Arc::new(Renderers::default());
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let host = PluginHost::build(None, mode_plugins());
    let service: Arc<dyn pir::plugins::services::RendererService> = renderers.clone();
    host.bind_context(
        PluginServices::new()
            .with_session(session)
            .with_status(status)
            .with_renderers(service)
            .build(),
    );
    let registered = renderers
        .messages
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let gate = registered
        .iter()
        .find(|(custom_type, _)| custom_type == "foreman_gate")
        .map(|(_, renderer)| Arc::clone(renderer))
        .unwrap_or_else(|| panic!("foreman_gate renderer registered"));
    let outcome = gate.render(
        &json!({
            "customType": "foreman_gate",
            "content": [
                { "type": "text", "text": "FOREMAN GATE: the latest worker has not passed an independent reviewer. Call the `subagent` tool with agent \"reviewer\"." }
            ]
        }),
        60,
    );
    let lines = outcome.lines.unwrap_or_default();
    let text = lines.join("\n");
    assert!(text.contains("Foreman gate · reviewer required"), "{text}");
    assert!(text.contains("the latest worker has not passed"), "{text}");
    assert!(!text.contains("[foreman_gate]"), "{text}");
    assert!(!text.contains("\"customType\""), "{text}");
    assert!(
        lines
            .iter()
            .all(|line| pir_builtin_mode::panel::clip_width(line) <= 60),
        "rows are wrapped to the width: {lines:?}"
    );
}

#[test]
fn the_foreman_panel_renders_the_active_mode_and_phase() {
    let component = panel_component(panel_snapshot(), Arc::new(|_| {}));
    let joined = render(&component, 120);
    assert!(
        joined.contains("Mode panel · Foreman · delegating"),
        "{joined}"
    );
    // The panel opens with what is happening; the settings are the reference
    // section at the bottom.
    assert!(joined.contains("Now: delegating to workers"), "{joined}");
    assert!(joined.contains("Settings: worktree=off"), "{joined}");
}

#[test]
fn the_foreman_panel_re_reads_its_source_each_frame() {
    let snapshot = panel_snapshot();
    let component = panel_component(Arc::clone(&snapshot), Arc::new(|_| {}));
    assert!(render(&component, 120).contains("delegating to workers"));
    snapshot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .phase = Some(pir::plugins::builtin::mode::Phase::Review);
    assert!(render(&component, 120).contains("reviewing the workers' output"));
}

#[test]
fn escape_closes_the_foreman_panel_exactly_once() {
    let hits = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&hits);
    let component = panel_component(
        panel_snapshot(),
        Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        }),
    );
    component.handle_input("\u{1b}");
    component.handle_input("\u{1b}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[test]
fn other_keys_do_not_close_the_foreman_panel() {
    let hits = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&hits);
    let component = panel_component(
        panel_snapshot(),
        Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        }),
    );
    component.handle_input("j");
    component.handle_input("\t");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[test]
fn the_foreman_panel_asks_the_host_to_repaint() {
    let component = panel_component(panel_snapshot(), Arc::new(|_| {}));
    assert!(component.live_refresh());
}

#[test]
fn a_pass_whose_evidence_starts_with_criteria_is_a_pass() {
    // `PASS criteria met` was a reversal because the marker list contained
    // `CRITERIA`; the marker only means anything when the criteria are *not*
    // met. Both of these are ordinary passes.
    for verdict in [
        "PASS criteria met, all tests green",
        "PASS: criteria satisfied",
        "PASS: all criteria met; no failures found.",
    ] {
        let payload = gate_payload(vec![background_result("call-9", verdict)]);
        assert!(
            reviewer_passed_for_tests(&payload, "call-9"),
            "`{verdict}` must be a pass"
        );
    }
    // The reversal it was written for still fails.
    for verdict in [
        "PASS criteria not met",
        "PASS: criteria unmet; the smoke command exited 3",
        "PASS criteria failed",
    ] {
        let payload = gate_payload(vec![background_result("call-9", verdict)]);
        assert!(
            !reviewer_passed_for_tests(&payload, "call-9"),
            "`{verdict}` must not be a pass"
        );
    }
}

#[test]
fn an_errored_background_notice_cannot_certify_a_reviewer_pass() {
    // The synchronous shell is always `ok`; the notice's `status` is the flag
    // that carries a background failure. `reviewer_passed` never read it, so a
    // run whose reviewer leg completed but whose notice says `error` was
    // certified as verified.
    let mut notice = background_result("call-9", "PASS: everything checks out");
    notice["details"]["status"] = json!("error");
    let payload = gate_payload(vec![notice]);
    assert!(
        !reviewer_passed_for_tests(&payload, "call-9"),
        "an errored notice is not a pass"
    );

    // Same notice with `status: "ok"` still passes, so the fix is not blanket.
    let mut notice = background_result("call-9", "PASS: everything checks out");
    notice["details"]["status"] = json!("ok");
    let payload = gate_payload(vec![notice]);
    assert!(reviewer_passed_for_tests(&payload, "call-9"));
}

#[test]
fn a_message_wrapped_errored_entry_is_a_failure_for_both_gates() {
    // The authoritative `contextEntries` shape nests the message, so
    // `isError` lives at `sourceEntry.message.isError`. Reading only the
    // wrapper made the check dead there — for the worker gate and the reviewer
    // gate alike.
    let payload = json!({"context": {
        "llmMessages": [],
        "contextEntries": [{
            "sourceEntry": {
                "type": "message",
                "message": {
                    "role": "toolResult",
                    "toolCallId": "call-9",
                    "toolName": "subagent",
                    "content": [{"type": "text", "text": "PASS\nEvidence: ok"}],
                    "isError": true,
                    "details": {
                        "mode": "single",
                        "results": [{
                            "agent": "reviewer",
                            "exitCode": 0,
                            "messages": [
                                {"role": "assistant", "content": [{"type": "text", "text": "PASS\nEvidence: ok"}]}
                            ]
                        }]
                    }
                }
            },
            "messages": [],
        }],
    }});
    assert!(
        !reviewer_passed_for_tests(&payload, "call-9"),
        "an errored entry must not certify"
    );
    assert!(
        worker_failed_for_tests(&payload, "call-9"),
        "an errored entry must count as a failed worker"
    );
}

// ---------------------------------------------------------------------------
// Plan panel frame cache (D7): a live_refresh panel re-read the sidecar and
// replayed the journal on every tick (~4/s). The panel now keys on the
// `(mtime, len)` of both files: unchanged files reuse the row strings, any
// touch rebuilds exactly once.
// ---------------------------------------------------------------------------

#[test]
fn plan_panel_reuses_rows_until_the_sidecar_or_journal_moves() {
    use pir::plugins::builtin::plan::{plan_panel_fingerprint_for_tests, plan_panel_for_tests};

    let dir = std::env::temp_dir().join(format!(
        "pir-plan-panel-cache-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create dir");
    let session_path = dir.join("session.jsonl");
    std::fs::write(&session_path, b"").expect("session file");
    let plan_path = dir.join("session.plan.json");

    let session_arc: Arc<std::path::Path> = Arc::from(session_path.clone().into_boxed_path());
    let handle = plan_panel_for_tests(plan_path.clone(), Some(session_arc));
    let render = |width: usize| {
        handle.component.render(&FactoryRenderContext {
            width,
            height: None,
            theme: None,
            footer_data: None,
            request_render: None,
        })
    };

    // First frame with no sidecar: the "no plan submitted" rows, one read.
    let empty = render(100);
    assert!(
        empty.join("\n").contains("no plan submitted yet"),
        "{empty:?}"
    );
    assert_eq!(handle.reads.load(std::sync::atomic::Ordering::Relaxed), 1);

    // Same files, same width: a pure cache hit.
    let again = render(100);
    assert_eq!(again, empty);
    assert_eq!(
        handle.reads.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "an unchanged fingerprint must not re-parse the sidecar/journal"
    );

    // A width change is a different render: rebuild.
    let narrower = render(40);
    assert_eq!(
        handle.reads.load(std::sync::atomic::Ordering::Relaxed),
        2,
        "rows are width-dependent, so the width is part of the key"
    );
    assert_ne!(narrower, empty, "a narrow render clips the rows");

    // Writing the sidecar invalidates the cache: exactly one rebuild.
    std::fs::write(
        &plan_path,
        serde_json::json!({
            "version": 1,
            "plan": "ship it",
            "verification": ["cargo test"],
            "tasks": [
                {"id": 1, "subject": "do the thing", "status": "pending"},
                {"id": 2, "subject": "check it", "status": "done"},
            ],
            "revised_at_ms": 1_700_000_000_000_u64,
            "approval": null,
        })
        .to_string(),
    )
    .expect("write sidecar");
    let with_plan = render(100);
    let joined = with_plan.join("\n");
    assert!(joined.contains("1/2 steps"), "{joined}");
    assert!(joined.contains("do the thing"), "{joined}");
    assert_eq!(handle.reads.load(std::sync::atomic::Ordering::Relaxed), 3);

    let fingerprint = plan_panel_fingerprint_for_tests(&plan_path, Some(session_path.as_path()));
    assert!(
        fingerprint.plan.is_some(),
        "the sidecar fingerprint is now present"
    );
    assert!(
        fingerprint.journal.is_none(),
        "no journal yet: its fingerprint stays absent (the panel treats missing as unchanged)"
    );

    // Touching the journal (a decision written by another process) also
    // invalidates, even when the sidecar itself did not change.
    let mut journal_path = session_path.as_os_str().to_owned();
    journal_path.push(".foreman.jsonl");
    std::fs::write(
        std::path::PathBuf::from(journal_path),
        b"{\"v\":1,\"event\":{\"type\":\"plan_requested\",\"id\":\"abc\"}}\n",
    )
    .expect("write journal");
    assert!(
        plan_panel_fingerprint_for_tests(&plan_path, Some(session_path.as_path()))
            .journal
            .is_some(),
        "writing the journal gives it a fingerprint"
    );
    let _ = render(100);
    assert_eq!(handle.reads.load(std::sync::atomic::Ordering::Relaxed), 4);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Plan quality: the checklist reaches the model, and "verified" is defined
// ---------------------------------------------------------------------------

/// The approval follow-up and the per-run execution prompt both carry the
/// numbered checklist. Without it the model only saw free-form prose and had
/// to guess which ordinal `plan_step` expects.
#[tokio::test(flavor = "current_thread")]
async fn an_approved_plan_tells_the_model_the_exact_checklist_ordinals() {
    let dir = plan_dir("checklist-prompt");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path);
    session.set_entries(json!([]));
    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::with_panel_keys(&["a"]);
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) = host_with_plan(session, Arc::clone(&status), ui, messages.clone());
    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        json!({
            "plan": "Do the migration.",
            "verification": ["python -m unittest"],
            "tasks": [
                {"subject": "Back up the table"},
                {"subject": "Drop old table"},
                {"subject": "Backfill rows"},
            ],
        }),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");
    host.dispatch_command("approvals", "")
        .await
        .expect("approvals command");

    // The one-time follow-up names the ids.
    let follow_up = messages
        .sent()
        .into_iter()
        .map(|(text, _)| text)
        .find(|text| text.contains("PLAN APPROVED"))
        .expect("approval follow-up");
    assert!(
        follow_up.contains("Plan checklist (0/3 done)"),
        "{follow_up}"
    );
    for (id, subject) in [
        (1, "Back up the table"),
        (2, "Drop old table"),
        (3, "Backfill rows"),
    ] {
        assert!(
            follow_up.contains(&format!("{id} {subject}")),
            "step {id} missing from the follow-up: {follow_up}"
        );
    }

    // The per-run system prompt carries the same list, so a resumed run that
    // lost the old message can still tick the right steps.
    let payload = emit_prompt(&host, true).await;
    let contract = payload["systemPromptOptions"]["sections"]["execution_contract"]
        .as_str()
        .unwrap_or_default();
    assert!(
        contract.contains("Plan checklist (0/3 done)"),
        "the execution prompt must carry the checklist: {contract}"
    );
    assert!(contract.contains("2 Drop old table"), "{contract}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A submitted checklist always starts open: a model cannot pre-mark its own
/// plan as already executed.
#[tokio::test(flavor = "current_thread")]
async fn submit_plan_ignores_self_reported_done_statuses() {
    let dir = plan_dir("submit-status");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with_plan(
        session,
        status,
        FakeUi::with_panel_keys(&["a"]),
        Arc::new(FakeMessages::default()),
    );
    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        json!({
            "plan": "Do it.",
            "verification": ["python -m unittest"],
            "tasks": [
                {"subject": "step one", "status": "done"},
                {"subject": "step two", "status": "in_progress"},
            ],
        }),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");

    let file = pir_builtin_mode::PlanFile::read(&pir_builtin_mode::plan_path(&path))
        .expect("read")
        .expect("present");
    assert_eq!(file.progress(), (0, 2), "every submitted step starts open");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Verification passing with steps still open must be called out, not silently
/// recorded as a clean success. Real ConPTY run: `verified · 0/2 steps`.
#[tokio::test(flavor = "current_thread")]
async fn a_verified_plan_with_open_steps_warns_before_retiring_the_contract() {
    let dir = plan_dir("open-steps");
    let (host, status) = approve_plan_with_contract(
        &dir,
        "1. build the thing\n2. verify it",
        "python -m unittest",
    )
    .await;

    let passed = emit_settle(&host, successful_verification_turn("call-verify")).await;
    assert_ne!(passed["continue"], true, "verification passes: {passed}");
    let note = status.text("mode_verification_note").unwrap_or_default();
    assert!(
        note.contains("steps still open"),
        "a verified plan with open steps must warn: {note:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Normal session band: the todo bus and the running-tool cell
// ---------------------------------------------------------------------------

/// The normal band reads the todo counts from `builtin:todo`'s bus channel,
/// never from the todo store: the mode host must not depend on that crate.
#[tokio::test(flavor = "current_thread")]
async fn the_normal_band_follows_the_todo_progress_channel() {
    let session = FakeSession::new(true, &["read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let bus: Arc<FakeBus> = Arc::new(FakeBus::default());
    let plugins = mode_plugins();
    let host = PluginHost::build(None, plugins);
    // Coerce explicitly: the fakes stay concrete here so the assertions below
    // can read them, while the builder takes the trait objects.
    let status_service: Arc<dyn StatusService> = status.clone();
    let ui_service: Arc<dyn UiService> = ui.clone();
    let event_service: Arc<dyn EventService> = bus.clone();
    host.bind_context(
        PluginServices::new()
            .with_session(session)
            .with_status(status_service)
            .with_ui(ui_service)
            .with_events(event_service)
            .build(),
    );

    // A fresh normal session: no band at all.
    assert!(
        ui.widget_at("foreman_band", 160).is_none(),
        "an empty normal session grows no band"
    );

    // The todo builtin reports progress: the band appears with the counts.
    bus.emit(
        pir::plugins::builtin::todo::TODOS_PROGRESS_CHANNEL,
        json!({ "done": 1, "total": 3, "inProgress": 1 }),
    );
    let line = ui
        .widget_at("foreman_band", 160)
        .expect("todo progress grows the normal band")
        .join("\n");
    assert!(line.contains("todos 1/3"), "{line}");
    assert!(line.ends_with("ctrl+shift+m"), "{line}");
    assert!(!line.contains("Foreman"), "{line}");

    // An empty list clears the segment (and with it the band).
    bus.emit(
        pir::plugins::builtin::todo::TODOS_PROGRESS_CHANNEL,
        json!({ "done": 0, "total": 0, "inProgress": 0 }),
    );
    assert!(
        ui.was_cleared("foreman_band"),
        "an empty todo list must retire the band"
    );
}

/// A rebind starts another session's surface: the previous session's todo
/// counts must not ride along. The cell gates the band, so a stale count would
/// paint `todos x/y` for a session whose list has never been read.
///
/// The live bind order happens to re-subscribe this host before the todo
/// builtin repaints (mode is registered first), but that is ordering, not a
/// contract — the counts are per-session state and must be dropped with the
/// old session rather than wait for the new one's first report.
#[tokio::test(flavor = "current_thread")]
async fn a_session_rebind_drops_the_previous_todo_counts() {
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let bus: Arc<FakeBus> = Arc::new(FakeBus::default());
    let host = PluginHost::build(None, mode_plugins());
    let status_service: Arc<dyn StatusService> = status.clone();
    let ui_service: Arc<dyn UiService> = ui.clone();
    let event_service: Arc<dyn EventService> = bus.clone();
    host.bind_context(
        PluginServices::new()
            .with_session(FakeSession::new(true, &["read"]))
            .with_status(Arc::clone(&status_service))
            .with_ui(Arc::clone(&ui_service))
            .with_events(Arc::clone(&event_service))
            .build(),
    );
    bus.emit(
        pir::plugins::builtin::todo::TODOS_PROGRESS_CHANNEL,
        json!({ "done": 2, "total": 4, "inProgress": 0 }),
    );
    let line = ui
        .widget_at("foreman_band", 160)
        .expect("the bound session's counts grow the band")
        .join("\n");
    assert!(line.contains("todos 2/4"), "{line}");

    // Another session binds: its surface starts empty, not with 2/4 from the
    // session that just went away.
    host.bind_context(
        PluginServices::new()
            .with_session(FakeSession::new(true, &["read"]))
            .with_status(status_service)
            .with_ui(ui_service)
            .with_events(event_service)
            .build(),
    );
    let line = ui
        .widget_at("foreman_band", 160)
        .map(|lines| lines.join("\n"))
        .unwrap_or_default();
    assert!(
        !line.contains("todos"),
        "the previous session's todo counts must not survive a rebind: {line:?}"
    );

    // The new session's own report brings the segment back with its numbers,
    // which also proves the subscription still delivers after the rebind.
    bus.emit(
        pir::plugins::builtin::todo::TODOS_PROGRESS_CHANNEL,
        json!({ "done": 1, "total": 1, "inProgress": 0 }),
    );
    let line = ui
        .widget_at("foreman_band", 160)
        .expect("the new session's report grows the band")
        .join("\n");
    assert!(line.contains("todos 1/1"), "{line}");
}

/// `tool_execution_start`/`end` name the running tool in the band; only the
/// call that named itself may clear it, so a slower earlier call finishing
/// last does not blank a newer one.
#[tokio::test(flavor = "current_thread")]
async fn the_normal_band_names_the_running_tool() {
    let session = FakeSession::new(true, &["read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    let mut start = json!({
        "type": "tool_execution_start",
        "toolCallId": "call-1",
        "toolName": "bash",
        "args": { "command": "sleep 5" }
    });
    host.emit("tool_execution_start", &mut start)
        .await
        .expect("start");
    let line = ui
        .widget_at("foreman_band", 160)
        .expect("a running tool grows the normal band")
        .join("\n");
    assert!(line.contains("running bash"), "{line}");

    // A second call starts while the first still runs: the band names the
    // newest, and the first one's end must not clear it.
    let mut start2 = json!({
        "type": "tool_execution_start",
        "toolCallId": "call-2",
        "toolName": "edit",
        "args": {}
    });
    host.emit("tool_execution_start", &mut start2)
        .await
        .expect("start 2");
    let line = ui
        .widget_at("foreman_band", 160)
        .unwrap_or_default()
        .join("\n");
    assert!(line.contains("running edit"), "{line}");

    let mut end1 = json!({
        "type": "tool_execution_end",
        "toolCallId": "call-1",
        "toolName": "bash",
        "result": {},
        "isError": false
    });
    host.emit("tool_execution_end", &mut end1)
        .await
        .expect("end 1");
    let line = ui
        .widget_at("foreman_band", 160)
        .unwrap_or_default()
        .join("\n");
    assert!(
        line.contains("running edit"),
        "an older call's end must not clear a newer one: {line}"
    );

    let mut end2 = json!({
        "type": "tool_execution_end",
        "toolCallId": "call-2",
        "toolName": "edit",
        "result": {},
        "isError": false
    });
    host.emit("tool_execution_end", &mut end2)
        .await
        .expect("end 2");
    assert!(
        ui.was_cleared("foreman_band"),
        "the last call finishing retires the band"
    );
}

/// A nested call is a subagent's internal work: the top-level call that
/// started it already names the work, and an inner call finishing must not
/// blank the row.
#[tokio::test(flavor = "current_thread")]
async fn nested_tool_calls_do_not_touch_the_running_tool_cell() {
    let session = FakeSession::new(true, &["read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    let mut outer = json!({
        "type": "tool_execution_start",
        "toolCallId": "outer",
        "toolName": "subagent",
        "args": {}
    });
    host.emit("tool_execution_start", &mut outer)
        .await
        .expect("outer start");
    let mut inner = json!({
        "type": "tool_execution_start",
        "toolCallId": "inner",
        "toolName": "read",
        "parentToolCallId": "outer",
        "args": {}
    });
    host.emit("tool_execution_start", &mut inner)
        .await
        .expect("inner start");
    let line = ui
        .widget_at("foreman_band", 160)
        .unwrap_or_default()
        .join("\n");
    assert!(
        line.contains("running subagent"),
        "a nested call must not replace the top-level name: {line}"
    );
}

// ---------------------------------------------------------------------------
// The foreman panel's decision keys (a / d / r)
// ---------------------------------------------------------------------------

use pir::plugins::builtin::mode::foreman_panel_decider_for_tests;

/// Build a decidable panel around a queue of `(id, kind)` records.
fn decidable_panel(
    pending: Vec<(&str, pir_builtin_mode::ApprovalRecord)>,
) -> (
    Arc<RwLock<pir::plugins::builtin::mode::panel::ForemanSnapshot>>,
    Arc<Mutex<Vec<(String, bool, bool)>>>,
    Arc<AtomicU32>,
    Arc<dyn OverlayComponent>,
) {
    let snapshot = Arc::new(RwLock::new(
        pir::plugins::builtin::mode::panel::ForemanSnapshot {
            mode: Some(pir::plugins::builtin::mode::ModeId::new("foreman")),
            phase: Some(pir::plugins::builtin::mode::Phase::Delegating),
            pending: pending.into_iter().map(|(_, record)| record).collect(),
            ..Default::default()
        },
    ));
    let decided: Arc<Mutex<Vec<(String, bool, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let closes = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&closes);
    let component = foreman_panel_decider_for_tests(
        Arc::clone(&snapshot),
        Arc::clone(&decided),
        Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        }),
    );
    (snapshot, decided, closes, component)
}

fn worker_record(id: &str) -> pir_builtin_mode::ApprovalRecord {
    pir_builtin_mode::ApprovalRecord::requested(
        id.to_owned(),
        format!("call-{id}"),
        format!("worker {id}"),
    )
}

fn plan_record(id: &str) -> pir_builtin_mode::ApprovalRecord {
    pir_builtin_mode::ApprovalRecord::plan(
        id.to_owned(),
        format!("call-{id}"),
        format!("plan {id}"),
        "1. do the thing".to_owned(),
    )
}

#[test]
fn the_panel_marks_the_selected_approval_and_moves_with_j_and_k() {
    let (snapshot, _decided, _closes, component) = decidable_panel(vec![
        ("w1", worker_record("w1")),
        ("w2", worker_record("w2")),
    ]);
    let joined = render(&component, 120);
    assert!(joined.contains("→ worker w1"), "{joined}");
    assert!(!joined.contains("→ worker w2"), "{joined}");
    assert!(joined.contains("d deny"), "{joined}");

    component.handle_input("j");
    let joined = render(&component, 120);
    assert!(joined.contains("→ worker w2"), "{joined}");
    assert!(!joined.contains("→ worker w1"), "{joined}");
    // Clamped: j at the end stays on the last record.
    component.handle_input("j");
    assert!(render(&component, 120).contains("→ worker w2"));
    component.handle_input("k");
    component.handle_input("k");
    assert!(render(&component, 120).contains("→ worker w1"));
    let _ = snapshot;
}

#[test]
fn the_panel_a_key_approves_the_selected_record_and_closes() {
    let (_snapshot, decided, closes, component) = decidable_panel(vec![
        ("w1", worker_record("w1")),
        ("w2", worker_record("w2")),
    ]);
    component.handle_input("j");
    component.handle_input("a");
    let recorded = decided
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(
        recorded,
        vec![("w2".to_owned(), true, false)],
        "a approves the marked record only"
    );
    assert_eq!(
        closes.load(Ordering::SeqCst),
        1,
        "a decision closes the panel"
    );
}

#[test]
fn the_panel_d_key_denies_without_feedback() {
    let (_snapshot, decided, closes, component) =
        decidable_panel(vec![("w1", worker_record("w1"))]);
    component.handle_input("d");
    let recorded = decided
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(recorded, vec![("w1".to_owned(), false, false)]);
    assert_eq!(closes.load(Ordering::SeqCst), 1);
}

#[test]
fn the_panel_r_key_requests_changes_for_a_worker_and_a_plan() {
    // A worker record: `r` denies the delegation with feedback, so the foreman
    // is steered to a different approach instead of retrying the rejected one.
    let (_snapshot, decided, closes, component) =
        decidable_panel(vec![("w1", worker_record("w1"))]);
    component.handle_input("r");
    let recorded = decided
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(recorded, vec![("w1".to_owned(), false, true)]);
    assert_eq!(closes.load(Ordering::SeqCst), 1);

    // A plan record: `r` reports a denial with the request-changes flag.
    let (_snapshot, decided, closes, component) = decidable_panel(vec![("p1", plan_record("p1"))]);
    component.handle_input("r");
    let recorded = decided
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(recorded, vec![("p1".to_owned(), false, true)]);
    assert_eq!(closes.load(Ordering::SeqCst), 1);
}

#[test]
fn the_panel_keeps_its_marker_inside_a_shrinking_queue() {
    // Two records, marker on the second; the first is decided elsewhere and
    // the queue shrinks. The marker must land on the remaining record, not
    // point past the end.
    let (snapshot, _decided, _closes, component) = decidable_panel(vec![
        ("w1", worker_record("w1")),
        ("w2", worker_record("w2")),
    ]);
    component.handle_input("j");
    assert!(render(&component, 120).contains("→ worker w2"));
    snapshot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pending
        .remove(0);
    let joined = render(&component, 120);
    assert!(joined.contains("→ worker w2"), "{joined}");
}

#[test]
fn a_read_only_panel_ignores_the_decision_keys() {
    // The plain `foreman_panel_for_tests` seam has no sink: `a`/`d`/`r` must
    // not close it (nothing could be applied), only Esc/q.
    let component = panel_component(panel_snapshot(), Arc::new(|_| {}));
    component.handle_input("a");
    component.handle_input("d");
    component.handle_input("r");
    assert!(render(&component, 120).contains("Mode panel"));
}

// ---------------------------------------------------------------------------
// /approvals: safe default, plan feedback, worker detail
// ---------------------------------------------------------------------------

/// A plan submission + `/approvals` with a scripted UI, for the F5 cases.
async fn plan_approval_ui(
    label: &str,
    plan: &str,
    ui: Arc<FakeUi>,
) -> (
    PluginHost,
    Arc<FakeStatus>,
    Arc<FakeMessages>,
    String,
    PathBuf,
) {
    let dir = plan_dir(label);
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path);
    session.set_entries(json!([]));
    let status = Arc::new(FakeStatus::default());
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) = host_with_plan(
        session,
        Arc::clone(&status),
        Arc::clone(&ui),
        Arc::clone(&messages),
    );
    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        submit_plan_input_with_verification(plan, "cargo test"),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");
    let result = host
        .dispatch_command("approvals", "")
        .await
        .expect("approvals command");
    let text = result.error.unwrap_or_default();
    (host, status, messages, text, dir)
}

#[tokio::test(flavor = "current_thread")]
async fn the_selector_fallback_puts_cancel_first() {
    // The native panel is the primary `/approvals` surface; this pins the
    // selector a host without `ctx.ui.custom` still gets. Enter on the first
    // row must not approve anything: opening `/approvals` to look is the
    // common case, and the old order made that keystroke a delegation.
    let ui = FakeUi::selecting_without_custom("cancel");
    let (_host, _status, _messages, text, dir) =
        plan_approval_ui("cancel-first", "1. build", Arc::clone(&ui)).await;
    assert_eq!(
        ui.last_select_values().first().map(String::as_str),
        Some("cancel"),
        "Cancel leads the picker"
    );
    assert!(text.contains("cancelled"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_plan_denial_can_carry_the_users_requested_changes() {
    // The feedback entry exists only for plans, opens the editor BEFORE the
    // decision, and the text reaches the model's follow-up verbatim.
    let ui = FakeUi::with_panel_keys(&["r"]);
    *ui.editor_reply.lock().unwrap() = Some("make step 2 smaller".to_owned());
    let (_host, _status, messages, text, dir) =
        plan_approval_ui("deny-feedback", "1. build\n2. ship", Arc::clone(&ui)).await;
    assert!(text.contains("with feedback"), "{text}");
    let sent = messages.sent();
    let joined = sent
        .iter()
        .map(|(text, _)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("PLAN DENIED"), "{joined}");
    assert!(
        joined.contains("make step 2 smaller"),
        "the user's notes must reach the model: {joined}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_cancelled_feedback_editor_leaves_the_plan_queued() {
    // Esc in the editor is a cancelled request, not a silent denial.
    let ui = FakeUi::with_panel_keys(&["r"]);
    // editor_reply stays None → the editor returns Ok(None).
    let (host, _status, messages, text, dir) =
        plan_approval_ui("feedback-cancelled", "1. build", Arc::clone(&ui)).await;
    assert!(text.contains("cancelled"), "{text}");
    assert!(
        messages.sent().is_empty(),
        "no decision was made, so no follow-up: {:?}",
        messages.sent()
    );
    // The plan is still decidable: `/plan status` reports it as awaiting.
    let status = host
        .dispatch_command("plan", "status")
        .await
        .expect("status");
    let status_text = status.error.unwrap_or_default();
    assert!(status_text.contains("awaiting approval"), "{status_text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn a_worker_denial_can_carry_the_users_feedback() {
    // `/approvals` offers the same deny-with-feedback row for a worker that
    // the panel's `r` key opens; the editor text reaches the foreman as a
    // `User feedback:` block so it picks a different approach.
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::with_panel_keys(&["r"]);
    *ui.editor_reply.lock().unwrap() = Some("use the process router".to_owned());
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) = host_with_plan(session, status, ui.clone(), messages.clone());
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enter foreman");
    host.dispatch_command("foreman", "approvals manual")
        .await
        .expect("manual approvals");
    let mut payload = json!({
        "type": "tool_call",
        "toolCallId": "call-worker",
        "toolName": "subagent",
        "input": worker_input(),
    });
    let outcome = host
        .emit("tool_call", &mut payload)
        .await
        .expect("tool_call");
    assert_eq!(outcome.result["block"], true, "{outcome:?}");
    let result = host
        .dispatch_command("approvals", "")
        .await
        .expect("approvals command");
    let text = result.error.unwrap_or_default();
    assert!(text.contains("with feedback"), "{text}");
    let editor_titles: Vec<String> = ui
        .editor_requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|(title, _)| title.clone())
        .collect();
    assert!(
        editor_titles
            .iter()
            .any(|title| title.starts_with("Deny worker ")),
        "{editor_titles:?}"
    );
    let sent = messages.sent();
    let joined = sent
        .iter()
        .map(|(message, _)| message.as_str())
        .collect::<Vec<_>>()
        .join(
            "
",
        );
    assert!(joined.contains("FOREMAN APPROVAL DENIED"), "{joined}");
    assert!(joined.contains("User feedback:"), "{joined}");
    assert!(joined.contains("use the process router"), "{joined}");
}

#[tokio::test(flavor = "current_thread")]
async fn the_selector_fallback_offers_worker_decisions_after_cancel() {
    // The selector fallback's worker queue obeys the same safe default as the
    // plan one: the first row is Cancel, and the approve/deny rows exist
    // behind it.
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::selecting_without_custom("cancel");
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) = host_with_plan(session, status, ui.clone(), messages);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enter foreman");
    // Manual approvals: an auto-approval run would never queue the request.
    host.dispatch_command("foreman", "approvals manual")
        .await
        .expect("manual approvals");
    let mut payload = json!({
        "type": "tool_call",
        "toolCallId": "call-worker",
        "toolName": "subagent",
        "input": worker_input(),
    });
    let outcome = host
        .emit("tool_call", &mut payload)
        .await
        .expect("tool_call");
    assert_eq!(outcome.result["block"], true, "{outcome:?}");
    let _ = host.dispatch_command("approvals", "").await;

    let values = ui.last_select_values();
    assert_eq!(
        values.first().map(String::as_str),
        Some("cancel"),
        "{values:?}"
    );
    assert!(
        values.iter().any(|value| value.starts_with("approve:")),
        "{values:?}"
    );
    assert!(
        values.iter().any(|value| value.starts_with("deny:")),
        "{values:?}"
    );
    // A worker denial with feedback is offered too: the same affordance the
    // panel's `r` key gives, steering the foreman off the rejected approach.
    assert!(
        values
            .iter()
            .any(|value| value.starts_with("deny_feedback:")),
        "{values:?}"
    );
}

// ---------------------------------------------------------------------------
// /mode --json
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn mode_json_reports_the_registry_and_the_live_label() {
    let session = FakeSession::new(true, &["read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    let outcome = host.dispatch_command("mode", "--json").await.expect("json");
    assert!(outcome.ok, "{outcome:?}");
    let text = outcome.error.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&text).expect("parseable JSON");
    assert_eq!(parsed["mode"], "normal");
    let labels = parsed["labels"].as_array().expect("labels array");
    assert_eq!(labels[0], "normal", "the baseline leads: {text}");
    assert!(labels.iter().any(|label| label == "foreman"), "{text}");
    assert!(labels.iter().any(|label| label == "plan"), "{text}");
    // Definitions carry the capability flags a script needs.
    let definitions = parsed["definitions"].as_array().expect("definitions");
    let plan = definitions
        .iter()
        .find(|definition| definition["label"] == "plan")
        .unwrap_or_else(|| panic!("no plan definition: {text}"));
    assert_eq!(plan["readOnly"], true, "{text}");
    assert_eq!(plan["acceptsPlans"], true, "{text}");
    let foreman = definitions
        .iter()
        .find(|definition| definition["label"] == "foreman")
        .unwrap_or_else(|| panic!("no foreman definition: {text}"));
    assert_eq!(foreman["acceptsPlans"], false, "{text}");
    assert_eq!(foreman["subagent"], "delegate", "{text}");
}

#[tokio::test(flavor = "current_thread")]
async fn mode_usage_lists_each_mode_once() {
    // The old sentence appended `normal` unconditionally, so a build whose
    // label list contained it printed `… normal | normal | …`.
    let session = FakeSession::new(true, &["read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    let outcome = host.dispatch_command("mode", "bogus").await.expect("usage");
    let text = outcome.error.unwrap_or_default();
    assert_eq!(
        text.matches("normal").count(),
        1,
        "`normal` must be named once: {text}"
    );
    assert!(text.contains("/mode plan"), "{text}");
    assert!(text.contains("/mode foreman"), "{text}");
    assert!(text.contains("--json"), "{text}");
}

// ---------------------------------------------------------------------------
// /check: inspect, replace, clear the declared verification command
// ---------------------------------------------------------------------------

/// The `--check` flag persists `<session>.checks.json`; this command is the
/// in-session exit that file never had.
#[tokio::test(flavor = "current_thread")]
async fn check_set_replaces_the_persisted_command_and_clear_removes_it() {
    let dir = plan_dir("check-cmd");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["read", "bash"], path.clone());
    session.set_entries(json!([]));
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    // No check yet.
    let show = host.dispatch_command("check", "").await.expect("show");
    let shown = show.error.clone().unwrap_or_default();
    assert!(shown.contains("No declared check"), "{show:?}");

    // Set one: the notice names it and the sidecar exists.
    let set = host
        .dispatch_command("check", "set cargo test --quiet")
        .await
        .expect("set");
    assert!(set.ok, "{set:?}");
    let checks_path = dir.join("session.jsonl.checks.json");
    let text = std::fs::read_to_string(&checks_path).expect("sidecar written");
    assert!(text.contains("cargo test --quiet"), "{text}");
    assert!(text.contains("\"flag\""), "{text}");

    // Show reports it with its source.
    let show = host.dispatch_command("check", "").await.expect("show");
    let shown = show.error.unwrap_or_default();
    assert!(shown.contains("cargo test --quiet"), "{shown}");
    assert!(shown.contains("(flag)"), "{shown}");

    // Clear: the sidecar is gone and the show says there is none.
    let clear = host
        .dispatch_command("check", "clear")
        .await
        .expect("clear");
    assert!(clear.ok, "{clear:?}");
    assert!(
        !checks_path.exists(),
        "the sidecar must not survive /check clear"
    );
    let show = host.dispatch_command("check", "").await.expect("show");
    let shown = show.error.clone().unwrap_or_default();
    assert!(shown.contains("No declared check"), "{show:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn check_set_refuses_a_command_that_cannot_fail() {
    let dir = plan_dir("check-vacuous");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["read", "bash"], path);
    session.set_entries(json!([]));
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    let outcome = host
        .dispatch_command("check", "set true")
        .await
        .expect("set");
    assert!(!outcome.ok, "{outcome:?}");
    let text = outcome.error.clone().unwrap_or_default();
    assert!(text.contains("cannot fail"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn check_clear_retires_a_declared_check_floor_but_keeps_the_journal_audit() {
    // A `--check` session arms an ExecutionContract with an empty plan. The
    // floor is the promise; clearing the check must retire it, or the next
    // settle would still be gated by a command the user just removed.
    let dir = plan_dir("check-floor");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["read", "bash"], path.clone());
    session.set_entries(json!([]));
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, Arc::clone(&status));
    host.dispatch_command("check", "set test -f gate.txt")
        .await
        .expect("set");
    // The floor arms at the prompt boundary. The prompt must size SMALL so
    // auto lane selection leaves the session in Normal (a Large prompt routes
    // to foreman, which has its own gate).
    emit_prompt_text(&host, SMALL_PROMPT).await;
    let journal_path = dir.join("session.jsonl.foreman.jsonl");
    let before = std::fs::read_to_string(&journal_path).unwrap_or_default();

    let clear = host
        .dispatch_command("check", "clear")
        .await
        .expect("clear");
    assert!(clear.ok, "{clear:?}");
    let cleared = clear.error.clone().unwrap_or_default();
    assert!(
        cleared.contains("verification gate is retired"),
        "{cleared}"
    );
    let after = std::fs::read_to_string(&journal_path).unwrap_or_default();
    // A plain Normal session opens no journal until a contract (or a
    // non-normal mode) appears, so the audit line is only observable when the
    // floor actually opened one. The user-visible guarantees this test pins
    // are the message above and the retired contract — the journal check is
    // conditional for exactly that reason.
    if !before.is_empty() && after != before {
        assert!(
            after.contains("contract_cancelled"),
            "the cancellation must be journaled as an audit trail: {after}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// /plan clear --force: abandon an executing plan's contract
// ---------------------------------------------------------------------------

/// An approved plan executing in Normal mode used to be unstoppable: `/plan
/// clear` refused (the sidecar is the live checklist) and `/mode normal` was
/// already a no-op. `--force` is that exit, and it must cancel the CONTRACT,
/// not just delete the file.
#[tokio::test(flavor = "current_thread")]
async fn plan_clear_force_cancels_the_contract_and_keeps_the_sidecar() {
    let dir = plan_dir("plan-clear-force");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read", "bash"], path.clone());
    session.set_entries(json!([]));
    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::with_panel_keys(&["a"]);
    let messages = Arc::new(FakeMessages::default());
    let bus: Arc<FakeBus> = Arc::new(FakeBus::default());
    let plugins = mode_plugins();
    let host = PluginHost::build(None, plugins);
    let status_service: Arc<dyn StatusService> = status.clone();
    let ui_service: Arc<dyn UiService> = ui.clone();
    let messages_service: Arc<dyn MessageService> = messages.clone();
    let event_service: Arc<dyn EventService> = bus.clone();
    host.bind_context(
        PluginServices::new()
            .with_session(session)
            .with_status(status_service)
            .with_ui(ui_service)
            .with_messages(messages_service)
            .with_events(event_service)
            .build(),
    );

    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-plan",
        submit_plan_input_with_verification("1. build\n2. verify", "cargo test"),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");
    let approved = host
        .dispatch_command("approvals", "")
        .await
        .expect("approvals");
    let approved_text = approved.error.clone().unwrap_or_default();
    assert!(approved_text.contains("Approved plan"), "{approved_text}");

    // A plain clear is still refused while the plan executes.
    let refused = host.dispatch_command("plan", "clear").await.expect("clear");
    assert!(!refused.ok, "{refused:?}");
    assert!(
        refused
            .error
            .clone()
            .unwrap_or_default()
            .contains("--force"),
        "{refused:?}"
    );

    // `--force` cancels the contract but keeps the sidecar for audit.
    let forced = host
        .dispatch_command("plan", "clear --force")
        .await
        .expect("clear --force");
    assert!(forced.ok, "{forced:?}");
    let text = forced.error.clone().unwrap_or_default();
    assert!(text.contains("cancelled"), "{text}");
    assert!(text.contains("kept for audit"), "{text}");
    let sidecar = pir_builtin_mode::plan_path(&path);
    assert!(sidecar.exists(), "the sidecar survives the cancellation");

    // The journal now records the cancellation (so a resume does not re-arm
    // a promise the user withdrew)...
    let journal_path = dir.join("session.jsonl.foreman.jsonl");
    let journal = std::fs::read_to_string(&journal_path).unwrap_or_default();
    assert!(journal.contains("contract_cancelled"), "{journal}");
    // ...and the approval history stays (the decision WAS approved): the
    // cancellation withdraws the contract, it does not rewrite the past.
    let status_out = host
        .dispatch_command("plan", "status")
        .await
        .expect("status");
    let status_text = status_out.error.unwrap_or_default();
    assert!(status_text.contains("approved p"), "{status_text}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A rebind starts another session's surface, and the submitted plan text is
/// per-session state that is only ever WRITTEN: `journal_state` folds it into
/// the next snapshot. A session rebind with no journal restores nothing, so a
/// stale copy would ride into the new session's journal the first time a
/// snapshot is taken — another session's plan, attributed to this one.
#[tokio::test(flavor = "current_thread")]
async fn a_session_rebind_drops_the_previous_submitted_plan() {
    let first_dir = plan_dir("rebind-plan-first");
    let second_dir = plan_dir("rebind-plan-second");
    let first_path = first_dir.join("session.jsonl");
    let second_path = second_dir.join("session.jsonl");

    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let plugins = mode_plugins();
    let mode_plugin = Arc::clone(&plugins[0]);
    let host = PluginHost::build(None, plugins);
    let status_service: Arc<dyn StatusService> = status.clone();
    let ui_service: Arc<dyn UiService> = ui.clone();
    let first = FakeSession::with_path(true, &["subagent", "read", "bash"], first_path.clone());
    host.bind_context(
        PluginServices::new()
            .with_session(first)
            .with_status(Arc::clone(&status_service))
            .with_ui(Arc::clone(&ui_service))
            .build(),
    );

    // Submit a plan in the first session so its text lands in the live cell
    // AND in that session's journal.
    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-first-plan",
        submit_plan_input_with_verification("FIRST-SESSION-ONLY-PLAN", "test -f a.txt"),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");
    let first_journal = pir_builtin_mode::read_state(&first_path).expect("first journal");
    assert_eq!(
        first_journal.submitted_plan.as_deref(),
        Some("FIRST-SESSION-ONLY-PLAN"),
        "the first session keeps its own submission"
    );

    // Rebind to a fresh session with no journal: its surface starts clean.
    let second = FakeSession::with_path(true, &["subagent", "read", "bash"], second_path.clone());
    host.bind_context(
        PluginServices::new()
            .with_session(second)
            .with_status(status_service)
            .with_ui(ui_service)
            .build(),
    );
    // Open a journal in the new session the way a mode switch would, and take
    // a snapshot: the persisted state must not name the other session's plan.
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enter foreman in the new session");
    mode_plugin
        .on_shutdown()
        .await
        .expect("shutdown mode plugin");
    let second_journal = pir_builtin_mode::read_state(&second_path);
    let carried = second_journal
        .as_ref()
        .and_then(|state| state.submitted_plan.clone());
    assert!(
        carried.is_none(),
        "the previous session's plan must not survive a rebind: {carried:?}"
    );

    let _ = std::fs::remove_dir_all(&first_dir);
    let _ = std::fs::remove_dir_all(&second_dir);
}

/// A session rebind must not carry another session's execution contract or
/// approval queue. The no-journal branch of `restore_from_context` used to
/// leave `active_contract` (and, because that made the "clear approvals" arm
/// unreachable, the whole approval queue plus the worker allowance) in place.
///
/// Consequence: approve a plan in session A, switch to a fresh session B, and
/// B would run under A's approved plan — its `plan_step` armed, its checks
/// gating B's turns, its worker allowance admitted without B's own approval.
#[tokio::test(flavor = "current_thread")]
async fn a_session_rebind_drops_the_previous_contract_and_approvals() {
    let first_dir = plan_dir("rebind-contract-first");
    let second_dir = plan_dir("rebind-contract-second");
    let first_path = first_dir.join("session.jsonl");
    let second_path = second_dir.join("session.jsonl");

    let status = Arc::new(FakeStatus::default());
    let ui = FakeUi::with_panel_keys(&["a"]);
    let messages = Arc::new(FakeMessages::default());
    let plugins = mode_plugins();
    let host = PluginHost::build(None, plugins);
    let status_service: Arc<dyn StatusService> = status.clone();
    let ui_service: Arc<dyn UiService> = ui.clone();
    let messages_service: Arc<dyn MessageService> = messages.clone();
    let first = FakeSession::with_path(true, &["subagent", "read", "bash"], first_path.clone());
    host.bind_context(
        PluginServices::new()
            .with_session(first)
            .with_status(Arc::clone(&status_service))
            .with_ui(Arc::clone(&ui_service))
            .with_messages(Arc::clone(&messages_service))
            .build(),
    );

    // Submit and approve a plan in the first session: an execution contract is
    // now armed in memory and journalled beside session A.
    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let outcome = emit_tool_input(
        &host,
        "submit_plan",
        "call-contract-a",
        submit_plan_input_with_verification("1. A-SESSION-WORK", "test -f a.txt"),
    )
    .await;
    assert_eq!(outcome["block"], true, "{outcome}");
    host.dispatch_command("approvals", "")
        .await
        .expect("approve plan A");
    assert_eq!(
        pir_builtin_mode::read_state(&first_path)
            .expect("session A journal")
            .active_contract
            .is_some(),
        true,
        "session A must be under its approved contract"
    );

    // Rebind to a fresh session with no journal and no mode sidecar: nothing
    // from A may be armed here.
    let second = FakeSession::with_path(true, &["subagent", "read", "bash"], second_path.clone());
    host.bind_context(
        PluginServices::new()
            .with_session(second)
            .with_status(status_service)
            .with_ui(ui_service)
            .with_messages(messages_service)
            .build(),
    );

    // A prompt in session B must not be gated by A's plan: no contract is
    // armed, so no execution-contract section may be injected.
    let payload = emit_prompt(&host, true).await;
    let sections = &payload["systemPromptOptions"]["sections"];
    let contract_section = sections.get("execution_contract");
    assert!(
        contract_section.is_none(),
        "session B inherited session A's execution contract section: {contract_section:?}"
    );
    let rendered = payload["systemPrompt"].as_str().unwrap_or_default();
    assert!(
        !rendered.contains("A-SESSION-WORK"),
        "session B inherited session A's approved plan: {rendered}"
    );
    // And nothing was written into B's journal claiming A's contract.
    let second_state = pir_builtin_mode::read_state(&second_path);
    assert!(
        second_state
            .as_ref()
            .and_then(|state| state.active_contract.as_ref())
            .is_none(),
        "session B's journal must not carry a contract: {second_state:?}"
    );

    let _ = std::fs::remove_dir_all(&first_dir);
    let _ = std::fs::remove_dir_all(&second_dir);
}

/// The `message_end` usage ledger must not book turns for an ordinary Normal
/// session, even when another subscriber forces the dispatch to walk the mode
/// plugin (the loop's `has_native_handlers` check is skipped on the hosted
/// seam and by any other `message_end` subscriber).
#[tokio::test(flavor = "current_thread")]
async fn message_end_usage_is_ignored_in_a_plain_normal_session() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, mode_plugin) = host_with(session, status);
    host.dispatch_command("mode", "normal")
        .await
        .expect("normal");
    let mut payload = json!({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [{ "type": "text", "text": "done" }],
            "stopReason": "stop",
            "usage": {
                "input": 1_000,
                "output": 500,
                "cacheRead": 0,
                "cacheWrite": 0,
                "totalTokens": 1_500,
                "cost": { "total": 0.02 }
            }
        }
    });
    let outcome = host.emit("message_end", &mut payload).await.expect("emit");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    let snapshot = pir::plugins::builtin::mode::foreman_snapshot_for_tests(&*mode_plugin)
        .expect("mode snapshot");
    assert_eq!(
        snapshot.usage.total_tokens(),
        0,
        "plain normal must not book usage: {:?}",
        snapshot.usage
    );
}

/// A synthetic assistant stop injected at a budget/degenerate-loop exit has
/// all-zero usage; it must not add a phantom turn to `Main:`.
#[tokio::test(flavor = "current_thread")]
async fn a_zero_usage_synthetic_message_does_not_book_a_turn() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, mode_plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("foreman");
    let mut payload = json!({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [{ "type": "text", "text": "stopped" }],
            "stopReason": "error",
            "usage": {
                "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0,
                "totalTokens": 0, "cost": { "total": 0.0 }
            }
        }
    });
    host.emit("message_end", &mut payload).await.expect("emit");
    let snapshot = pir::plugins::builtin::mode::foreman_snapshot_for_tests(&*mode_plugin)
        .expect("mode snapshot");
    assert_eq!(
        snapshot.usage.turns, 0,
        "zero-usage stop must not book a turn: {:?}",
        snapshot.usage
    );
}

/// A failed write tool call inside a worker transcript must not land in the
/// report's Changed list.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_worker_write_is_not_reported_as_changed() {
    let dir = plan_dir("failed-write");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;
    let worker_result = json!({
        "role": "toolResult",
        "toolCallId": "call-worker",
        "toolName": "subagent",
        "isError": false,
        "content": [{ "type": "text", "text": "worker finished" }],
        "details": {
            "mode": "single",
            "results": [{
                "agent": "worker",
                "task": "write the file",
                "exitCode": 0,
                "messages": [
                    { "role": "assistant", "content": [
                        { "type": "toolCall", "id": "tc-ok", "name": "write",
                          "arguments": { "path": "src/ok.rs", "content": "ok" } },
                        { "type": "toolCall", "id": "tc-bad", "name": "edit",
                          "arguments": { "path": "src/bad.rs", "content": "bad" } }
                    ] },
                    { "role": "toolResult", "toolCallId": "tc-ok", "toolName": "write",
                      "isError": false, "content": [{ "type": "text", "text": "ok" }] },
                    { "role": "toolResult", "toolCallId": "tc-bad", "toolName": "edit",
                      "isError": true, "content": [{ "type": "text", "text": "no match" }] }
                ],
                "usage": { "input": 1_000, "output": 500, "cacheRead": 0, "cacheWrite": 0, "cost": 0.01, "turns": 1 },
                "stderr": null,
                "stopReason": "stop"
            }]
        }
    });
    let verdict = "PASS\nEvidence: ok.rs written.";
    submit_evidence(
        &host,
        "call-evidence",
        "pass",
        "ok.rs written",
        &["call-review"],
    )
    .await;
    let result = emit_settle(
        &host,
        completed_turn(vec![
            worker_result,
            reviewer_tool_result("call-review", verdict),
        ]),
    )
    .await;
    assert_ne!(result["continue"], true, "{result}");
    let report = ui
        .notices()
        .into_iter()
        .find(|notice| notice.contains("FOREMAN REPORT · VERIFIED"))
        .expect("report");
    assert!(report.contains("src/ok.rs"), "{report}");
    assert!(!report.contains("src/bad.rs"), "{report}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The delivery report dedupes per (generation, verdict): an UNVERIFIED report
/// followed by a re-review PASS for the same generation still delivers the
/// VERIFIED report, and a second settle of the same verdict does not duplicate.
#[tokio::test(flavor = "current_thread")]
async fn a_report_is_deduped_per_generation_and_verdict() {
    let dir = plan_dir("report-dedupe");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    // Exhaust the gate: 3 nudges then UNVERIFIED.
    for _ in 0..3 {
        let result = emit_settle(&host, completed_turn(Vec::new())).await;
        assert_eq!(result["continue"], true, "{result}");
    }
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_ne!(result["continue"], true, "{result}");
    let unverified_count = |ui: &FakeUi| {
        ui.notices()
            .into_iter()
            .filter(|notice| notice.contains("FOREMAN REPORT · UNVERIFIED"))
            .count()
    };
    assert_eq!(unverified_count(&ui), 1, "{:?}", ui.notices());
    // A repeated settle in the same UNVERIFIED state must not duplicate.
    let _ = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_eq!(unverified_count(&ui), 1, "{:?}", ui.notices());

    // A late reviewer PASS for the same generation still delivers the
    // VERIFIED report (the verdict is part of the dedupe key).
    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;
    submit_evidence(&host, "call-evidence", "pass", "ok", &["call-review"]).await;
    let result = emit_settle(
        &host,
        completed_turn(vec![reviewer_tool_result(
            "call-review",
            "PASS\nEvidence: ok",
        )]),
    )
    .await;
    assert_ne!(result["continue"], true, "{result}");
    let verified = ui
        .notices()
        .into_iter()
        .filter(|notice| notice.contains("FOREMAN REPORT · VERIFIED"))
        .count();
    assert_eq!(verified, 1, "{:?}", ui.notices());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A resumed session that already emitted a report for its generation must not
/// emit it again on the next settle (the dedupe key is persisted in the
/// journal snapshot).
#[tokio::test(flavor = "current_thread")]
async fn a_resumed_settle_does_not_duplicate_the_last_report() {
    let dir = plan_dir("report-resume");
    let path = dir.join("session.jsonl");

    let session1 = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status1 = Arc::new(FakeStatus::default());
    let ui1 = Arc::new(FakeUi::default());
    let (host1, _plugin1) = host_with_ui(session1, status1, Arc::clone(&ui1));
    host1
        .dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    emit_tool_input(&host1, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host1, "subagent", "call-review", reviewer_input()).await;
    submit_evidence(&host1, "call-evidence", "pass", "ok", &["call-review"]).await;
    let result = emit_settle(
        &host1,
        completed_turn(vec![reviewer_tool_result(
            "call-review",
            "PASS\nEvidence: ok",
        )]),
    )
    .await;
    assert_ne!(result["continue"], true, "{result}");
    assert_eq!(
        ui1.notices()
            .into_iter()
            .filter(|notice| notice.contains("FOREMAN REPORT · VERIFIED"))
            .count(),
        1,
        "{:?}",
        ui1.notices()
    );

    // Resume: same session path, fresh plugin/host.
    let session2 = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status2 = Arc::new(FakeStatus::default());
    let ui2 = Arc::new(FakeUi::default());
    let (host2, _plugin2) = host_with_ui(session2, status2, Arc::clone(&ui2));
    let mut start = json!({ "type": "session_start", "reason": "resume" });
    host2
        .emit("session_start", &mut start)
        .await
        .expect("start");
    let result = emit_settle(&host2, completed_turn(Vec::new())).await;
    assert_ne!(result["continue"], true, "{result}");
    assert_eq!(
        ui2.notices()
            .into_iter()
            .filter(|notice| notice.contains("FOREMAN REPORT · VERIFIED"))
            .count(),
        0,
        "resume must not re-emit the same generation's report: {:?}",
        ui2.notices()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A worker that writes then fails verification still keeps its changed file
/// in the UNVERIFIED report, and the report carries the failure reason.
#[tokio::test(flavor = "current_thread")]
async fn an_unverified_report_keeps_changed_files_and_the_reason() {
    let dir = plan_dir("unverified-files");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, status, Arc::clone(&ui));
    host.dispatch_command("mode", "foreman")
        .await
        .expect("foreman");
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    let worker_result = json!({
        "role": "toolResult",
        "toolCallId": "call-worker",
        "toolName": "subagent",
        "isError": false,
        "content": [{ "type": "text", "text": "worker finished" }],
        "details": {
            "mode": "single",
            "results": [{
                "agent": "worker",
                "task": "write the file",
                "exitCode": 0,
                "messages": [
                    { "role": "assistant", "content": [
                        { "type": "text", "text": "done" },
                        { "type": "toolCall", "id": "tc-1", "name": "write",
                          "arguments": { "path": "src/a.rs", "content": "fn a() {}" } }
                    ] }
                ],
                "usage": { "input": 1_000, "output": 500, "cacheRead": 0, "cacheWrite": 0, "cost": 0.01, "turns": 1 },
                "stderr": null,
                "stopReason": "stop"
            }]
        }
    });
    for _ in 0..4 {
        let _ = emit_settle(&host, completed_turn(vec![worker_result.clone()])).await;
    }
    let report = ui
        .notices()
        .into_iter()
        .find(|notice| notice.contains("FOREMAN REPORT · UNVERIFIED"))
        .expect("report");
    assert!(report.contains("Changed: 1 file — src/a.rs"), "{report}");
    assert!(report.contains("Reason: "), "{report}");
    assert!(report.contains("Next: "), "{report}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A parallel subagent call's worker rows keep the order the foreman asked
/// for, and the newest reviewer verdict wins across calls.
#[test]
fn report_evidence_keeps_parallel_call_order_and_newest_reviewer() {
    let payload = json!({
        "type": "agent_before_settle",
        "context": {
            "contextEntries": [],
            "llmMessages": [
                {
                    "role": "toolResult",
                    "toolCallId": "call-old",
                    "toolName": "subagent",
                    "isError": false,
                    "details": { "results": [
                        { "agent": "worker", "task": "first", "exitCode": 0, "messages": [], "usage": {}, "stopReason": "stop" },
                        { "agent": "worker", "task": "second", "exitCode": 0, "messages": [], "usage": {}, "stopReason": "stop" }
                    ] }
                },
                {
                    "role": "toolResult",
                    "toolCallId": "call-review-old",
                    "toolName": "subagent",
                    "isError": false,
                    "details": { "results": [
                        { "agent": "reviewer", "task": "review old", "exitCode": 0,
                          "messages": [{ "role": "assistant", "content": [{ "type": "text", "text": "PASS\nEvidence: old pass" }] }],
                          "usage": {}, "stopReason": "stop" }
                    ] }
                },
                {
                    "role": "toolResult",
                    "toolCallId": "call-new",
                    "toolName": "subagent",
                    "isError": false,
                    "details": { "results": [
                        { "agent": "worker", "task": "third", "exitCode": 0, "messages": [], "usage": {}, "stopReason": "stop" },
                        { "agent": "worker", "task": "fourth", "exitCode": 0, "messages": [], "usage": {}, "stopReason": "stop" }
                    ] }
                },
                {
                    "role": "toolResult",
                    "toolCallId": "call-review-new",
                    "toolName": "subagent",
                    "isError": false,
                    "details": { "results": [
                        { "agent": "reviewer", "task": "review new", "exitCode": 0,
                          "messages": [{ "role": "assistant", "content": [{ "type": "text", "text": "FAIL\nEvidence: new fail" }] }],
                          "usage": {}, "stopReason": "stop" }
                    ] }
                }
            ]
        }
    });
    let (workers, reviewer, _checks) =
        pir::plugins::builtin::mode::report_evidence_for_tests(&payload, &[], None);
    assert_eq!(
        workers,
        vec![
            "worker:first",
            "worker:second",
            "reviewer:review old",
            "worker:third",
            "worker:fourth",
            "reviewer:review new"
        ],
        "call order must be oldest-first with within-call order preserved"
    );
    let (pass, evidence) = reviewer.expect("newest reviewer");
    assert!(!pass, "the newest reviewer FAIL must win");
    assert_eq!(evidence, "new fail");
}

fn check_call(id: &str, command: &str) -> Value {
    json!({
        "role": "assistant",
        "content": [{
            "type": "toolCall",
            "id": id,
            "name": "bash",
            "arguments": { "command": command }
        }]
    })
}

fn check_result(id: &str, text: &str, structured_exit: i64, is_error: bool) -> Value {
    json!({
        "role": "toolResult",
        "toolCallId": id,
        "toolName": "bash",
        "isError": is_error,
        "content": [{ "type": "text", "text": text }],
        "structuredContent": { "exit_code": structured_exit }
    })
}

/// A check that passed before a later workspace mutation is not reported as
/// passed; a check after the mutation is.
#[test]
fn report_checks_ignore_a_pass_before_a_later_edit() {
    let payload = json!({
        "context": { "llmMessages": [
            check_call("c-early", "cargo test"),
            check_result("c-early", "ok", 0, false),
            { "role": "assistant", "content": [
                { "type": "toolCall", "id": "w1", "name": "edit", "arguments": { "path": "src/a.rs" } }
            ] }
        ] }
    });
    let commands = vec!["cargo test".to_owned()];
    let (_, _, checks) =
        pir::plugins::builtin::mode::report_evidence_for_tests(&payload, &commands, None);
    assert_eq!(
        checks,
        vec![("cargo test".to_owned(), "not_run".to_owned())],
        "a pass before a later edit proves nothing about the delivered code"
    );
}

/// The structured `exit_code` is authoritative over the text status line: a
/// failed run whose output mentions `command exited with code 0` is failed.
#[test]
fn report_checks_read_the_structured_exit_code_before_the_text() {
    let payload = json!({
        "context": { "llmMessages": [
            check_call("c-1", "cargo test"),
            check_result("c-1", "log line says command exited with code 0", 7, false),
            check_call("c-2", "cargo clippy"),
            check_result("c-2", "ok", 0, false)
        ] }
    });
    let commands = vec!["cargo test".to_owned(), "cargo clippy".to_owned()];
    let (_, _, checks) =
        pir::plugins::builtin::mode::report_evidence_for_tests(&payload, &commands, None);
    assert_eq!(
        checks,
        vec![
            ("cargo test".to_owned(), "failed".to_owned()),
            ("cargo clippy".to_owned(), "passed".to_owned())
        ]
    );
}

/// A check whose call id predates the contract approval (its hash is in the
/// baseline) is investigation evidence, not execution evidence.
#[test]
fn report_checks_respect_the_contract_baseline() {
    let payload = json!({
        "context": { "llmMessages": [
            check_call("c-1", "cargo test"),
            check_result("c-1", "ok", 0, false)
        ] }
    });
    let commands = vec!["cargo test".to_owned()];
    let baseline = vec![pir_builtin_mode::journal::call_id_hash("c-1")];
    let (_, _, checks) = pir::plugins::builtin::mode::report_evidence_for_tests(
        &payload,
        &commands,
        Some(&baseline),
    );
    assert_eq!(
        checks,
        vec![("cargo test".to_owned(), "not_run".to_owned())]
    );
}

/// `report_line_from_text` rebuilds the panel's `Last delivery:` row from the
/// journaled report text: the file names are parsed back (not empty
/// placeholders), the `… +N more` tail is not mistaken for a name, and the
/// reason survives.
#[test]
fn a_restored_report_line_keeps_file_names_reason_and_skips_the_tail_count() {
    let text = "FOREMAN REPORT · VERIFIED\n\
                Changed: 2 files — src/a.rs, src/b.rs\n\
                Verification: reviewer PASS — \"ok\" (visual: not_checked)\n\
                Next: review the diff\n";
    let line = pir::plugins::builtin::mode::report_line_from_text_for_tests(text)
        .expect("verified report");
    assert_eq!(line.verdict, "verified");
    assert_eq!(line.changed_files, vec!["src/a.rs", "src/b.rs"]);
    assert_eq!(
        line.summary(),
        "Last delivery: VERIFIED · 2 files · /foreman report"
    );

    let capped = "FOREMAN REPORT · UNVERIFIED\n\
                  Reason: reviewer FAIL — missing test\n\
                  Changed: 9 files — f0.rs, f1.rs, f2.rs, f3.rs, f4.rs, f5.rs, … +3 more\n";
    let line = pir::plugins::builtin::mode::report_line_from_text_for_tests(capped)
        .expect("unverified report");
    assert_eq!(line.verdict, "unverified");
    assert_eq!(line.changed_files.len(), 9);
    assert_eq!(line.changed_files[0], "f0.rs");
    assert!(
        !line.changed_files.iter().any(|name| name.contains('…')),
        "the tail marker is not a file name: {:?}",
        line.changed_files
    );
    assert_eq!(line.reason.as_deref(), Some("reviewer FAIL — missing test"));
}

// ---------------------------------------------------------------------------
// Cross-review regressions: a mode whose judge is not `reviewer`
// ---------------------------------------------------------------------------

const AUDITOR_SECTION: &str = "auditor_mode";

/// An evidence mode judged by `auditor`, not `reviewer`. Every classification
/// path — live tool gate, transcript reconstruct, journal replay — has to
/// agree that `auditor` is the judge and everything else is a worker.
struct AuditorModePlugin;

impl AgentPlugin for AuditorModePlugin {
    fn info(&self) -> &pir::plugins::PluginInfo {
        static INFO: std::sync::OnceLock<pir::plugins::PluginInfo> = std::sync::OnceLock::new();
        INFO.get_or_init(|| pir::plugins::PluginInfo::builtin("auditor-mode"))
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        ctx.register_mode(
            pir::plugins::mode_registry::ModeDefinition::new("audited", AUDITOR_SECTION, |_| {
                "<auditor_mode>\nDelegate, then have the auditor judge it.\n</auditor_mode>"
                    .to_owned()
            })
            .read_only(&["read", "grep", "find", "ls", "subagent"])
            .delegates()
            .evidence(pir::plugins::mode_registry::EvidenceSpec {
                tool: "submit_evidence",
                judge_agent: "auditor",
            })
            .switch_message("Audited mode enabled."),
        );
        Ok(())
    }

    fn events(&self) -> EventInterest {
        EventInterest::None
    }
}

fn audited_host(
    session: Arc<FakeSession>,
    status: Arc<FakeStatus>,
) -> (PluginHost, Arc<dyn AgentPlugin>) {
    let plugins: Vec<Arc<dyn AgentPlugin>> = vec![
        instantiate_builtin("mode").expect("mode builtin"),
        Arc::new(AuditorModePlugin),
    ];
    let plugin = Arc::clone(&plugins[0]);
    let host = PluginHost::build(None, plugins);
    host.bind_context(
        PluginServices::new()
            .with_session(session)
            .with_status(status)
            .build(),
    );
    (host, plugin)
}

fn auditor_input() -> Value {
    json!({ "agent": "auditor", "task": "audit the result" })
}

fn judge_row(call_id: &str, agent: &str, text: &str) -> Value {
    let mut row = reviewer_tool_result(call_id, text);
    row["details"]["results"][0]["agent"] = json!(agent);
    row
}

fn temp_dir_for(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-mode-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// A judge that is not `reviewer` must not be mistaken for a worker, and the
/// nudge must send the model to the mode's own judge: a `reviewer` call is a
/// worker here, so it would open a generation the model could never close.
#[tokio::test(flavor = "current_thread")]
async fn a_custom_judge_is_not_a_worker_and_the_nudge_names_it() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = audited_host(session, Arc::clone(&status));
    host.dispatch_command("mode", "audited")
        .await
        .expect("enter audited");

    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host, "subagent", "call-auditor", auditor_input()).await;
    // A pass without the judge's result stays gated, and the nudge names the
    // judge and the tool the mode actually declared.
    submit_evidence(
        &host,
        "call-evidence",
        "pass",
        "auditor accepted",
        &["call-auditor"],
    )
    .await;
    let gated = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_eq!(gated["continue"], true, "{gated}");
    let nudge = gated["entries"][0]["content"].as_str().unwrap_or_default();
    assert!(
        nudge.contains("\"auditor\""),
        "the nudge must name the judge: {nudge}"
    );
    assert!(nudge.contains("`submit_evidence`"), "{nudge}");
    assert!(
        !nudge.contains("\"reviewer\""),
        "a reviewer call would be a worker here: {nudge}"
    );

    let result = emit_settle(
        &host,
        completed_turn(vec![judge_row("call-auditor", "auditor", "PASS")]),
    )
    .await;
    assert_ne!(result["continue"], true, "{result}");
}

/// Resume through the journal: `Delegation` and `Review` are replayed with the
/// judge the `Mode` event recorded, so the auditor call stays a judge call and
/// the accepted pass still verifies its own generation.
#[tokio::test(flavor = "current_thread")]
async fn a_custom_judge_survives_a_journal_replay() {
    let dir = temp_dir_for("auditor-journal");
    let path = dir.join("session.jsonl");

    let session1 = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status1 = Arc::new(FakeStatus::default());
    let (host1, _p1) = audited_host(session1, status1);
    host1
        .dispatch_command("mode", "audited")
        .await
        .expect("enter audited");
    emit_tool_input(&host1, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host1, "subagent", "call-auditor", auditor_input()).await;
    // A pass must cite the tool calls it rests on; the auditor's own call is
    // the one that really ran in this session.
    submit_evidence(
        &host1,
        "call-evidence",
        "pass",
        "auditor accepted",
        &["call-auditor"],
    )
    .await;
    // The pass becomes a journaled verdict only when the gate accepts it: the
    // `submit_evidence` row alone is just the model's claim, and the replay
    // refuses to invent a verdict from it. Let the auditor's real PASS result
    // settle the run, which writes the `Review` + `VERIFIED` acceptance marker.
    let accepted = emit_settle(
        &host1,
        completed_turn(vec![judge_row("call-auditor", "auditor", "PASS")]),
    )
    .await;
    assert_ne!(accepted["continue"], true, "{accepted}");

    let replayed = pir_builtin_mode::read_state(&path).expect("journal");
    assert_eq!(replayed.generation, 1, "the auditor is not a worker");
    assert_eq!(replayed.reviewer.as_deref(), Some("call-auditor"));
    assert_eq!(replayed.judge_agent.as_deref(), Some("auditor"));
    assert_eq!(replayed.review_passed_generation, Some(1));

    // Resume: a fresh plugin restores from that journal. The judge's result is
    // not in a resumed settle payload, so the journaled pass is what stands.
    let session2 = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status2 = Arc::new(FakeStatus::default());
    let (host2, _p2) = audited_host(session2, Arc::clone(&status2));
    let mut start = json!({ "type": "session_start", "reason": "resume" });
    host2
        .emit("session_start", &mut start)
        .await
        .expect("resume");
    assert_eq!(status2.text("mode").as_deref(), Some("MODE: AUDITED"));
    let result = emit_settle(&host2, completed_turn(Vec::new())).await;
    assert_ne!(
        result["continue"], true,
        "a journaled pass must verify its own generation after resume: {result}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Transcript reconstruct (entries present, no journal yet) classifies the
/// same way: the auditor call is the judge, not a worker.
#[tokio::test(flavor = "current_thread")]
async fn a_custom_judge_is_the_judge_in_the_transcript_reconstruct() {
    let dir = temp_dir_for("auditor-entries");
    let path = dir.join("session.jsonl");

    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    session.set_entries(json!([
        {
            "role": "assistant",
            "content": [{
                "type": "toolCall",
                "id": "call-worker",
                "name": "subagent",
                "arguments": { "agent": "worker", "task": "write" }
            }]
        },
        {
            "role": "assistant",
            "content": [{
                "type": "toolCall",
                "id": "call-auditor",
                "name": "subagent",
                "arguments": { "agent": "auditor", "task": "audit" }
            }]
        }
    ]));
    // Only a mode sidecar, no journal: a journal would take the replay branch
    // instead of the transcript reconstruct this case is about.
    std::fs::write(
        mode_sidecar(&path),
        json!({ "version": 1, "mode": "audited", "settings": {} }).to_string(),
    )
    .expect("write mode sidecar");
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = audited_host(session, status.clone());
    let mut start = json!({ "type": "session_start", "reason": "resume" });
    host.emit("session_start", &mut start)
        .await
        .expect("resume");
    assert_eq!(
        status.text("mode_phase").as_deref(),
        Some("PHASE: REVIEW"),
        "the auditor call leaves the gate under review, not delegating"
    );

    // The reconstructed gate needs a fresh submission for this judge call.
    emit_tool_input(&host, "subagent", "call-auditor-2", auditor_input()).await;
    submit_evidence(
        &host,
        "call-evidence",
        "pass",
        "auditor accepted",
        &["call-auditor-2"],
    )
    .await;
    let result = emit_settle(
        &host,
        completed_turn(vec![judge_row("call-auditor-2", "auditor", "PASS")]),
    )
    .await;
    assert_ne!(result["continue"], true, "{result}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Fail-closed: a `pass` submission with no judge result in a live session is
/// not evidence. The resume allowance only covers a pass the journal recorded,
/// which a live session does not have when its judge call produced nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_live_pass_submission_without_a_judge_result_stays_gated() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    // No reviewer call at all: there is no judge that could have succeeded.
    submit_evidence(&host, "call-evidence", "pass", "trust me", &[]).await;
    let result = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_eq!(
        result["continue"], true,
        "a pass with no judge call must never settle: {result}"
    );
}

/// A new judge call supersedes the earlier submission: the stale summary is
/// not quoted as the reason when the new judge keeps the gate shut.
#[tokio::test(flavor = "current_thread")]
async fn a_fresh_judge_call_drops_the_earlier_submission() {
    let dir = temp_dir_for("stale-evidence");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, status, Arc::clone(&ui));
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host, "subagent", "call-review-1", reviewer_input()).await;
    submit_evidence(&host, "call-evidence", "pass", "FIRST-PASS-SUMMARY", &[]).await;

    // A second reviewer in the same generation re-opens the verdict.
    emit_tool_input(&host, "subagent", "call-review-2", reviewer_input()).await;
    let failed = completed_turn(vec![reviewer_tool_result("call-review-2", "FAIL")]);
    for _ in 0..3 {
        let result = emit_settle(&host, failed.clone()).await;
        assert_eq!(result["continue"], true, "{result}");
    }
    let _ = emit_settle(&host, failed).await;
    let report = ui
        .notices()
        .into_iter()
        .find(|notice| notice.contains("FOREMAN REPORT · UNVERIFIED"))
        .expect("unverified report");
    assert!(
        !report.contains("FIRST-PASS-SUMMARY"),
        "the superseded submission must not be quoted: {report}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// An evidence mode is a gated mode for the purposes of a mid-run switch: a
/// plain `/mode <other>` is refused while a run is in flight, exactly as it is
/// for foreman. (`/mode normal --force` stays the documented emergency exit.)
#[tokio::test(flavor = "current_thread")]
async fn an_evidence_mode_cannot_be_switched_away_from_mid_run() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = audited_host(Arc::clone(&session), Arc::clone(&status));
    host.dispatch_command("mode", "audited")
        .await
        .expect("enter audited");
    session.set_idle(false);

    let outcome = host
        .dispatch_command("mode", "normal")
        .await
        .expect("command resolves");
    assert!(
        !outcome.ok,
        "a gated mode must refuse a plain mid-run switch: {outcome:?}"
    );
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|text| text.contains("run is in progress")),
        "the refusal must be the busy one: {outcome:?}"
    );
    assert_eq!(status.text("mode").as_deref(), Some("MODE: AUDITED"));
}

// ---------------------------------------------------------------------------
// Cited evidence: `checks[].toolCallIds` are graded against the transcript
// ---------------------------------------------------------------------------

/// A `checks` array with one claim citing `ids`.
fn checks_input(claim: &str, ids: &[&str]) -> Value {
    json!([{ "claim": claim, "toolCallIds": ids }])
}

/// Submit a pass whose single claim cites `ids`.
async fn submit_evidence_citing(host: &PluginHost, claim: &str, ids: &[&str]) -> Value {
    emit_tool_input(
        host,
        "submit_evidence",
        "call-evidence",
        json!({
            "verdict": "pass",
            "summary": "the delivered work was checked",
            "checks": checks_input(claim, ids)
        }),
    )
    .await
}

/// A foreman host with a worker and a passing reviewer already in place, so
/// each case only has to supply the cited tool calls and settle.
async fn host_ready_for_evidence() -> (PluginHost, Arc<FakeUi>) {
    let dir = temp_dir_for("cited-evidence");
    let path = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], path);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, status, Arc::clone(&ui));
    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    emit_tool_input(&host, "subagent", "call-review", reviewer_input()).await;
    (host, ui)
}

/// A passing reviewer plus a pass whose claim cites a tool call that really
/// ran, succeeded, and came after the worker settles the run, and the report
/// carries the claim as a passed check.
#[tokio::test(flavor = "current_thread")]
async fn a_pass_with_valid_citations_settles_and_reports_the_claims() {
    let (host, ui) = host_ready_for_evidence().await;
    let submitted = submit_evidence_citing(&host, "cargo test passes", &["c-test"]).await;
    assert_ne!(submitted["block"], json!(true), "{submitted:?}");
    let result = emit_settle(
        &host,
        completed_turn(vec![
            reviewer_tool_result("call-review", "PASS"),
            check_call("c-test", "cargo test"),
            check_result("c-test", "all tests passed", 0, false),
        ]),
    )
    .await;
    assert_ne!(result["continue"], true, "{result}");
    let report = ui
        .notices()
        .into_iter()
        .find(|notice| notice.contains("FOREMAN REPORT · VERIFIED"))
        .expect("verified report");
    assert!(
        report.contains("cargo test passes — passed"),
        "the claim is a check row with its verdict: {report}"
    );
}

/// A claim that cites a tool call which never happened keeps the gate shut,
/// and the nudge names the claim and the reason.
#[tokio::test(flavor = "current_thread")]
async fn a_citation_to_a_missing_tool_call_keeps_the_gate() {
    let (host, _ui) = host_ready_for_evidence().await;
    submit_evidence_citing(&host, "lint is clean", &["never-ran"]).await;
    let result = emit_settle(
        &host,
        completed_turn(vec![reviewer_tool_result("call-review", "PASS")]),
    )
    .await;
    assert_eq!(result["continue"], true, "{result}");
    let nudge = result["entries"][0]["content"].as_str().unwrap_or_default();
    assert!(nudge.contains("lint is clean"), "names the claim: {nudge}");
    assert!(nudge.contains("never-ran"), "names the call: {nudge}");
    assert!(nudge.contains("not a tool call"), "says why: {nudge}");
}

/// A claim citing a tool call that ended in an error is not evidence.
#[tokio::test(flavor = "current_thread")]
async fn a_citation_to_an_errored_tool_call_keeps_the_gate() {
    let (host, _ui) = host_ready_for_evidence().await;
    submit_evidence_citing(&host, "build succeeds", &["c-build"]).await;
    let result = emit_settle(
        &host,
        completed_turn(vec![
            reviewer_tool_result("call-review", "PASS"),
            check_call("c-build", "cargo build"),
            check_result("c-build", "error: could not compile", 101, false),
        ]),
    )
    .await;
    assert_eq!(result["continue"], true, "{result}");
    let nudge = result["entries"][0]["content"].as_str().unwrap_or_default();
    assert!(nudge.contains("ended in an error"), "{nudge}");
}

/// A check that ran BEFORE the last change to the workspace does not describe
/// the delivered work, so citing it keeps the gate shut.
#[tokio::test(flavor = "current_thread")]
async fn a_citation_older_than_the_last_change_keeps_the_gate() {
    let (host, _ui) = host_ready_for_evidence().await;
    submit_evidence_citing(&host, "tests pass", &["c-early"]).await;
    let mut messages = completed_turn(vec![reviewer_tool_result("call-review", "PASS")]);
    // The check, then a later edit: the check no longer describes the files.
    messages.insert(1, check_call("c-early", "cargo test"));
    messages.insert(2, check_result("c-early", "ok", 0, false));
    messages.insert(
        3,
        json!({
            "role": "assistant",
            "content": [{
                "type": "toolCall",
                "id": "c-edit",
                "name": "edit",
                "arguments": { "path": "src/lib.rs" }
            }]
        }),
    );
    let result = emit_settle(&host, messages).await;
    assert_eq!(result["continue"], true, "{result}");
    let nudge = result["entries"][0]["content"].as_str().unwrap_or_default();
    assert!(
        nudge.contains("before the last change"),
        "the reason is the ordering one: {nudge}"
    );
}

/// A background call's synchronous result is only a "running in the
/// background" shell. It looks successful and carries no exit code, so a
/// claim may not rest on it: the real outcome has not arrived.
#[tokio::test(flavor = "current_thread")]
async fn a_citation_to_a_background_placeholder_keeps_the_gate() {
    let (host, _ui) = host_ready_for_evidence().await;
    submit_evidence_citing(&host, "long build finished", &["c-bg"]).await;
    let result = emit_settle(
        &host,
        completed_turn(vec![
            reviewer_tool_result("call-review", "PASS"),
            check_call("c-bg", "cargo build --release"),
            json!({
                "role": "toolResult",
                "toolCallId": "c-bg",
                "toolName": "bash",
                "isError": false,
                "content": [{ "type": "text", "text":
                    "Tool 'bash' is running in the background (callId: c-bg)" }],
                "details": { "background": true, "callId": "c-bg", "toolName": "bash" }
            }),
        ]),
    )
    .await;
    assert_eq!(
        result["continue"], true,
        "a still-running command is not evidence: {result}"
    );
    let nudge = result["entries"][0]["content"].as_str().unwrap_or_default();
    assert!(nudge.contains("no finished result"), "{nudge}");
}

/// The background outcome, once it arrives as a `backgroundToolResult` entry
/// in `contextEntries[].sourceEntry`, IS a result: an `ok` one settles the
/// run and an `error` one does not.
#[tokio::test(flavor = "current_thread")]
async fn a_finished_background_result_counts_by_its_status() {
    for (status, settles) in [("ok", true), ("error", false)] {
        let (host, _ui) = host_ready_for_evidence().await;
        submit_evidence_citing(&host, "release build", &["c-bg"]).await;
        let mut payload = settle_payload(completed_turn(vec![
            reviewer_tool_result("call-review", "PASS"),
            check_call("c-bg", "cargo build --release"),
            json!({
                "role": "toolResult",
                "toolCallId": "c-bg",
                "toolName": "bash",
                "isError": false,
                "content": [{ "type": "text", "text":
                    "Tool 'bash' is running in the background (callId: c-bg)" }],
                "details": { "background": true, "callId": "c-bg", "toolName": "bash" }
            }),
        ]));
        payload["context"]["contextEntries"] = json!([{
            "sourceEntry": {
                "type": "custom_message",
                "customType": "backgroundToolResult",
                "details": { "callId": "c-bg", "toolName": "bash", "status": status }
            }
        }]);
        let outcome = host
            .emit("agent_before_settle", &mut payload)
            .await
            .expect("settle");
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(
            outcome.result["continue"] == true,
            !settles,
            "status `{status}`: {:?}",
            outcome.result
        );
    }
}

/// A claim that cites nothing at all proves nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_claim_with_no_citations_keeps_the_gate() {
    let (host, _ui) = host_ready_for_evidence().await;
    submit_evidence_citing(&host, "everything is fine", &[]).await;
    let result = emit_settle(
        &host,
        completed_turn(vec![reviewer_tool_result("call-review", "PASS")]),
    )
    .await;
    assert_eq!(result["continue"], true, "{result}");
    let nudge = result["entries"][0]["content"].as_str().unwrap_or_default();
    assert!(nudge.contains("cites no tool calls"), "{nudge}");
}

/// A `fail` is the honest answer and is never held to its citations: it is
/// recorded, and the run simply does not verify.
#[tokio::test(flavor = "current_thread")]
async fn a_fail_verdict_is_not_held_to_its_citations() {
    let (host, _ui) = host_ready_for_evidence().await;
    let submitted = emit_tool_input(
        &host,
        "submit_evidence",
        "call-evidence",
        json!({
            "verdict": "fail",
            "summary": "the build is broken",
            "checks": checks_input("build is broken", &["never-ran"])
        }),
    )
    .await;
    assert_ne!(submitted["block"], json!(true), "{submitted:?}");
    let result = emit_settle(
        &host,
        completed_turn(vec![reviewer_tool_result("call-review", "PASS")]),
    )
    .await;
    // A fail never marks the generation as passed, so the gate asks again —
    // but for the missing pass, never with a "citations" complaint.
    assert_eq!(result["continue"], true, "{result}");
    let nudge = result["entries"][0]["content"].as_str().unwrap_or_default();
    assert!(
        !nudge.contains("cites evidence that does not hold"),
        "a fail is not graded: {nudge}"
    );
}

/// A malformed `checks` entry is refused at the tool gate so the model can fix
/// it in the same turn.
#[tokio::test(flavor = "current_thread")]
async fn a_check_without_a_claim_is_refused_at_the_tool_gate() {
    let (host, _ui) = host_ready_for_evidence().await;
    let result = emit_tool_input(
        &host,
        "submit_evidence",
        "call-evidence",
        json!({
            "verdict": "pass",
            "summary": "checked",
            "checks": [{ "claim": "  ", "toolCallIds": ["c-1"] }]
        }),
    )
    .await;
    assert_eq!(result["block"], json!(true), "{result:?}");
    assert!(
        result["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("non-empty `claim`"),
        "{result:?}"
    );
}

// ---------------------------------------------------------------------------
// A mode with its own judge: the judge-only fence and the gate texts
// ---------------------------------------------------------------------------

fn tools_of(payload: &Value) -> Vec<String> {
    payload["input"]["tools"]
        .as_array()
        .expect("tools present")
        .iter()
        .map(|tool| tool.as_str().unwrap_or_default().to_owned())
        .collect()
}

/// A judge-only call skips the approval queue, so it may never carry a tool
/// that can change the workspace. The built-in `reviewer` gets a fixed set,
/// but a mode's own judge keeps the tools its caller or agent file asks for —
/// a judge may need `todo` or a verifier of its own — minus the write-capable
/// ones.
#[tokio::test(flavor = "current_thread")]
async fn a_custom_judge_keeps_its_tools_but_loses_the_write_capable_ones() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = audited_host(session, status);
    host.dispatch_command("mode", "audited")
        .await
        .expect("enter audited");

    let mut payload = json!({
        "type": "tool_call",
        "toolCallId": "call-auditor",
        "toolName": "subagent",
        "input": {
            "agent": "auditor",
            "task": "audit the result",
            "tools": ["todo", "read", "write", "edit", "apply_patch", "bash"],
        }
    });
    let outcome = host
        .emit("tool_call", &mut payload)
        .await
        .expect("emit auditor call");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(
        tools_of(&payload),
        vec!["todo", "read", "bash"],
        "the judge keeps its own tools and loses only the write-capable ones"
    );
}

/// The fence must not turn a judge-only call into a worker by leaving a task
/// with write tools, so the per-task lists of the parallel and chain forms
/// are stripped as well as the call's own list.
#[tokio::test(flavor = "current_thread")]
async fn a_custom_judge_loses_write_tools_in_each_task_too() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = audited_host(session, status);
    host.dispatch_command("mode", "audited")
        .await
        .expect("enter audited");

    let mut payload = json!({
        "type": "tool_call",
        "toolCallId": "call-auditor",
        "toolName": "subagent",
        "input": {
            "agent": "auditor",
            "tasks": [
                { "task": "audit a", "tools": ["read", "edit"] },
                { "task": "audit b", "tools": ["todo", "write"] }
            ],
            "chain": [
                { "task": "audit c", "tools": ["apply_patch", "grep"] }
            ],
        }
    });
    let outcome = host
        .emit("tool_call", &mut payload)
        .await
        .expect("emit auditor call");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(
        payload["input"]["tasks"][0]["tools"],
        json!(["read"]),
        "{payload}"
    );
    assert_eq!(
        payload["input"]["tasks"][1]["tools"],
        json!(["todo"]),
        "{payload}"
    );
    assert_eq!(
        payload["input"]["chain"][0]["tools"],
        json!(["grep"]),
        "{payload}"
    );
}

/// A judge-only call that names no tools leaves the choice to the judge's
/// agent file. The fence strips tools; it must not invent a list, because a
/// list written here would override that file.
#[tokio::test(flavor = "current_thread")]
async fn a_custom_judge_call_with_no_tool_list_gets_none() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = audited_host(session, status);
    host.dispatch_command("mode", "audited")
        .await
        .expect("enter audited");

    let payload = emit_tool_input(&host, "subagent", "call-auditor", auditor_input()).await;
    assert!(
        payload["input"].get("tools").is_none(),
        "the agent file decides: {payload}"
    );
}

/// The built-in `reviewer` is the one judge with a fixed tool set. Its
/// behaviour is the approval-exempt fence that has always applied, and a mode
/// that names another judge must not change it.
#[test]
fn the_builtin_reviewer_keeps_its_fixed_tool_set() {
    // In the audited mode `reviewer` counts as a worker, so the judge-only
    // path is exercised on the pure fence, not through a host.
    let mut input = json!({
        "agent": "reviewer",
        "task": "review",
        "tools": ["todo", "read", "write"],
        "tasks": [{ "task": "a", "tools": ["edit"] }],
    });
    pir_builtin_mode::fence_judge_subagent_tools(&mut input, "reviewer");
    let tools: Vec<&str> = input["tools"]
        .as_array()
        .expect("tools overridden")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(tools, vec!["read", "grep", "find", "ls", "bash"], "{input}");
}

/// The texts a third-party mode shows the model and the user name that mode's
/// judge. "FOREMAN" and "reviewer" would send the model to a call this gate
/// counts as a worker, and would describe the run as something it is not.
#[tokio::test(flavor = "current_thread")]
async fn a_custom_judges_gate_and_cap_texts_name_that_judge() {
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let plugins: Vec<Arc<dyn AgentPlugin>> = vec![
        instantiate_builtin("mode").expect("mode builtin"),
        Arc::new(AuditorModePlugin),
    ];
    let host = PluginHost::build(None, plugins);
    // Clone while the type is still concrete, then let each argument coerce
    // to its trait object: `Arc::clone` typed at the argument would demand a
    // trait-object arc before it clones.
    let status_for_host = Arc::clone(&status);
    let ui_for_host = Arc::clone(&ui);
    host.bind_context(
        PluginServices::new()
            .with_session(session)
            .with_status(status_for_host)
            .with_ui(ui_for_host)
            .build(),
    );
    host.dispatch_command("mode", "audited")
        .await
        .expect("enter audited");

    // A worker with no judge yet: the nudge is the mode's gate text.
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    let gated = emit_settle(&host, completed_turn(Vec::new())).await;
    assert_eq!(gated["continue"], true, "{gated}");
    let nudge = gated["entries"][0]["content"].as_str().unwrap_or_default();
    assert!(nudge.starts_with("EVIDENCE GATE:"), "{nudge}");
    assert!(nudge.contains("\"auditor\""), "{nudge}");
    assert!(nudge.contains("`submit_evidence`"), "{nudge}");
    assert!(
        !nudge.contains("FOREMAN") && !nudge.contains("reviewer"),
        "third-party text must not speak of the foreman: {nudge}"
    );

    // A failed worker is reported in the mode's terms as well.
    let mut failed = reviewer_tool_result("call-worker", "PASS");
    failed["isError"] = json!(true);
    failed["details"]["results"][0]["agent"] = json!("worker");
    let result = emit_settle(
        &host,
        completed_turn(vec![failed, judge_row("call-auditor", "auditor", "PASS")]),
    )
    .await;
    let reason = result["entries"][0]["content"].as_str().unwrap_or_default();
    assert!(reason.contains("EVIDENCE GATE:"), "{reason}");
    assert!(reason.contains("\"auditor\""), "{reason}");
    assert!(
        !reason.contains("FOREMAN") && !reason.contains("reviewer"),
        "{reason}"
    );

    // Spend the rest of the nudge budget: the cap warning is the mode's, too.
    // The worker-failure nudge above used one, so settle until the gate
    // stops continuing instead of assuming how many are left.
    let mut final_result = Value::Null;
    for _ in 0..=pir::plugins::builtin::mode::MAX_GATE_NUDGES {
        final_result = emit_settle(&host, completed_turn(Vec::new())).await;
        if final_result["continue"] != true {
            break;
        }
    }
    assert_ne!(final_result["continue"], true, "{final_result}");
    let notices = ui.notices();
    let capped = notices
        .iter()
        .find(|notice| notice.contains("UNVERIFIED"))
        .unwrap_or_else(|| panic!("no cap notice in {notices:?}"));
    assert!(capped.contains("EVIDENCE UNVERIFIED:"), "{capped}");
    assert!(capped.contains("\"auditor\""), "{capped}");
    assert!(
        !capped.contains("FOREMAN") && !capped.contains("reviewer"),
        "{capped}"
    );
}

/// The built-in foreman texts are unchanged: same judge, same words.
#[test]
fn the_builtin_foreman_texts_are_unchanged() {
    use pir::plugins::builtin::mode;
    assert_eq!(
        mode::gate_message_for("reviewer", "submit_evidence"),
        mode::GATE_MESSAGE
    );
    assert_eq!(
        mode::unverified_message_for("reviewer"),
        mode::UNVERIFIED_MESSAGE
    );
    assert_eq!(
        mode::worker_failure_message_for("reviewer"),
        mode::WORKER_FAILURE_GATE_MESSAGE
    );
    assert!(mode::GATE_MESSAGE.starts_with("FOREMAN GATE:"));
    assert!(mode::UNVERIFIED_MESSAGE.starts_with("FOREMAN UNVERIFIED:"));
}

// ---------------------------------------------------------------------------
// Regression: an in-memory session must not scatter sidecars in the cwd
// ---------------------------------------------------------------------------

/// Restore the process working directory when the test ends.
struct CwdGuard {
    previous: PathBuf,
}

impl CwdGuard {
    fn enter(dir: &std::path::Path) -> Self {
        let previous = std::env::current_dir().expect("read cwd");
        std::env::set_current_dir(dir).expect("enter fixture cwd");
        Self { previous }
    }
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.previous);
    }
}

/// A session with no transcript file (an in-memory manager) reports the empty
/// placeholder path. The mode host hangs its sidecars off the session path, so
/// handing it the placeholder wrote `.mode.json`, `.foreman.jsonl` and
/// `.lane.json` as bare relative names — into the process's working directory.
#[tokio::test(flavor = "current_thread")]
async fn an_in_memory_session_does_not_write_mode_sidecars_into_the_cwd() {
    let cwd = std::env::temp_dir().join(format!(
        "pir-mode-cwd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&cwd).expect("create fixture cwd");
    let _guard = CwdGuard::enter(&cwd);

    // `Some(PathBuf::new())` is what an in-memory manager handed the plugin
    // layer before the fix (through `session.path()`).
    let session = FakeSession::with_path(true, &["subagent", "read"], PathBuf::new());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");
    emit_tool_input(&host, "subagent", "call-worker", worker_input()).await;
    emit_settle(&host, completed_turn(Vec::new())).await;

    for name in [
        ".mode.json",
        ".foreman.jsonl",
        ".lane.json",
        ".attempts.json",
    ] {
        assert!(
            !cwd.join(name).exists(),
            "an in-memory session must not write {name} into the cwd"
        );
    }
    let _ = std::fs::remove_dir_all(&cwd);
}

/// The fix must not silence the sidecars: a session that *has* a file still
/// records its mode beside that file.
#[tokio::test(flavor = "current_thread")]
async fn a_file_backed_session_still_writes_its_mode_sidecar_beside_the_file() {
    let dir = std::env::temp_dir().join(format!(
        "pir-mode-file-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let session_file = dir.join("session.jsonl");
    let session = FakeSession::with_path(true, &["subagent", "read"], session_file.clone());
    let status = Arc::new(FakeStatus::default());
    let (host, _plugin) = host_with(session, status);

    host.dispatch_command("mode", "foreman")
        .await
        .expect("enable foreman");

    let sidecar = mode_sidecar(&session_file);
    let persisted = std::fs::read_to_string(&sidecar).expect("read mode sidecar");
    assert!(persisted.contains("\"foreman\""), "{persisted}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// acc2 F2: a delegated child session must never auto-select a lane
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_delegated_child_session_never_auto_selects_a_lane() {
    // Worker/reviewer children run as in-process EPHEMERAL sessions
    // (`AgentSessionConfig::session = None`), so their SessionService reports
    // no transcript file. Sizing their brief again classified it Large and
    // escalated the CHILD into foreman, whose prompt then asks IT to delegate:
    // recursion, extra worker turns and a foreman badge inside a worker
    // (acc2 F2/F8). No session file = no sidecars = no lane.
    let session = FakeSession::new(true, &["subagent", "read"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));

    emit_prompt_text(&host, LARGE_PROMPT).await;

    assert_eq!(
        status.text("mode"),
        None,
        "a child session must never carry a foreman badge"
    );
    assert!(
        !ui.notices()
            .iter()
            .any(|notice| notice.contains("Task lane:")),
        "a child must not even be sized: {:?}",
        ui.notices()
    );

    // Selection is not merely deferred: a second prompt must not pick one
    // either, and no MODE CHANGED transition may ride the child's turn.
    let (payload, result) = emit_prompt_text_both(&host, LARGE_PROMPT).await;
    assert_eq!(status.text("mode"), None);
    assert!(
        !result.to_string().contains("MODE CHANGED"),
        "no lane transition may enter a child's transcript: {result}"
    );
    let section = payload["systemPromptOptions"]["sections"]["foreman_mode"]
        .as_str()
        .unwrap_or_default();
    assert!(
        section.is_empty(),
        "a child's prompt must not carry the foreman contract: {payload}"
    );
}

// ---------------------------------------------------------------------------
// acc2 F1: a resumed foreman session restores its gate (and the journal moves)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn a_resumed_foreman_session_restores_its_gate_and_advances_the_journal() {
    let (dir, path) = temp_session("resume-foreman");
    // The state a killed foreman run leaves behind: a foreman sidecar and a
    // journal whose last snapshot is DELEGATING.
    let sidecar = {
        let mut os = path.as_os_str().to_owned();
        os.push(".mode.json");
        std::path::PathBuf::from(os)
    };
    std::fs::write(
        &sidecar,
        serde_json::to_vec(&json!({
            "version": 2,
            "mode": "foreman",
            "settings": {"approvals": "auto", "router": "inline", "worktree": false}
        }))
        .expect("sidecar json"),
    )
    .expect("write sidecar");
    let journal = {
        let mut os = path.as_os_str().to_owned();
        os.push(".foreman.jsonl");
        std::path::PathBuf::from(os)
    };
    std::fs::write(
        &journal,
        serde_json::to_vec(&json!({
            "v": 1,
            "t": "snapshot",
            "mode": "foreman",
            "phase": "DELEGATING",
            "generation": 1,
            "reviewer": null,
            "nudges": 0,
            "settings": {"approvals": "auto", "router": "inline", "worktree": false},
            "approvals": [],
            "allow_next_worker": false
        }))
        .expect("journal json"),
    )
    .expect("write journal");

    // Resuming with the mode host loaded (run_resume/print now attach the
    // builtin trio when the session carries foreman state) restores the mode
    // and its gate from the journal.
    let session = FakeSession::with_path(true, &["subagent", "read"], path.clone());
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let (host, _plugin) = host_with_ui(session, Arc::clone(&status), Arc::clone(&ui));
    let mut start = json!({ "type": "session_start", "reason": "resume" });
    host.emit("session_start", &mut start)
        .await
        .expect("emit session_start");

    assert_eq!(
        status.text("mode").as_deref(),
        Some("MODE: FOREMAN"),
        "the resumed child must restore the foreman mode, not normal: {:?}",
        status.text("mode")
    );
    assert_eq!(
        status.text("mode_phase").as_deref(),
        Some("PHASE: DELEGATING"),
        "the journal's phase must be restored too"
    );

    // The resumed turn carries the foreman contract section.
    let (payload, _) = emit_prompt_text_both(&host, "Continue and finish the task.").await;
    let section = payload["systemPromptOptions"]["sections"]["foreman_mode"]
        .as_str()
        .unwrap_or_default();
    assert!(
        section.contains("<foreman_mode>"),
        "the resumed turn must carry the foreman contract: {payload}"
    );

    // A fresh reviewer delegation is the next real step of a DELEGATING run;
    // it must move the restored gate forward and be journaled.
    emit_tool_input(&host, "subagent", "call-resume-review", reviewer_input()).await;
    assert_eq!(
        status.text("mode_phase").as_deref(),
        Some("PHASE: REVIEW"),
        "a delegation must advance the restored phase past DELEGATING"
    );
    let text = std::fs::read_to_string(&journal).expect("journal after delegation");
    assert!(
        text.contains("call-resume-review"),
        "the delegated call must be appended to the journal: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn plan_mode_nudges_a_plan_written_as_prose_once() {
    let session = FakeSession::new(true, &["subagent", "read", "bash"]);
    let status = Arc::new(FakeStatus::default());
    let ui = Arc::new(FakeUi::default());
    let messages = Arc::new(FakeMessages::default());
    let (host, _plugin) = host_with_plan(session, status, ui, Arc::clone(&messages));
    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");

    let mut end = json!({
        "type": "agent_end",
        "messages": [{
            "role": "assistant",
            "content": [{
                "type": "text",
                "text": "Plan:\n1. add the parser\n2. add the test\n3. run cargo test"
            }]
        }]
    });
    host.emit("agent_end", &mut end)
        .await
        .expect("agent_end handler");
    let custom = messages.custom();
    assert_eq!(custom.len(), 1, "one nudge: {custom:?}");
    assert_eq!(custom[0].1, Some(DeliverAs::FollowUp));
    assert!(custom[0].0.contains("submit_plan"), "{custom:?}");

    // The nudge's own follow-up run must not be nudged again.
    let mut again = json!({
        "type": "agent_end",
        "messages": [{
            "role": "assistant",
            "content": [{"type": "text", "text": "Plan:\n1. a\n2. b\n3. c"}]
        }]
    });
    host.emit("agent_end", &mut again)
        .await
        .expect("agent_end handler");
    assert_eq!(messages.custom().len(), 1, "the nudge budget is one");
}
