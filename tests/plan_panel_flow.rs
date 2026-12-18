//! Plan mode's interactive surfaces: the panel's body/scroll/decision keys,
//! the `/plan` decision subcommands, the `plan_step` sidecar update, and the
//! bus bridge that lets the panel decide an approval the mode host owns.
//!
//! These are integration tests over the builtin host: the panel component is
//! driven directly (the TUI supplies raw key chunks), and the plan plugin is
//! bound to a real `PluginHost` with the mode and foreman builtins so the
//! decision path is the production one.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use pir::plugins::builtin::plan::{
    plan_panel_for_tests, plan_panel_for_tests_with_events, plan_path_for_tests,
    PlanPanelTestHandle,
};
use pir::plugins::services::{
    DialogOptions, EventCallback, EventService, FactoryRenderContext, MessageService, NotifyLevel,
    PluginServices, SendUserMessageOptions, ServiceFuture, ServiceResult, SessionService,
    Subscription, UiService, UserContent,
};
use pir::plugins::{instantiate_builtin, AgentPlugin, PluginHost};

/// The plan panel as the host renders it: width 100.
fn render(handle: &PlanPanelTestHandle, height: Option<usize>) -> Vec<String> {
    handle.component.render(&FactoryRenderContext {
        width: 100,
        height,
        theme: None,
        footer_data: None,
        request_render: None,
    })
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-plan-flow-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn write_plan(session: &Path, plan: &str, tasks: Value, approval: Option<&str>) {
    let path = plan_path_for_tests(session);
    let mut value = json!({
        "version": 1,
        "plan": plan,
        "verification": ["cargo test"],
        "tasks": tasks,
        "revised_at_ms": 1_700_000_000_000_u64,
    });
    if let Some(id) = approval {
        value["approval"] = Value::String(id.to_owned());
    }
    std::fs::write(&path, value.to_string()).expect("write plan");
}

#[test]
fn the_panel_renders_one_screenful_and_scrolls_the_rest() {
    let dir = temp_dir("scroll");
    let session = dir.join("session.jsonl");
    std::fs::write(&session, b"").expect("session");
    let tasks: Vec<Value> = (1..=40)
        .map(|id| json!({"id": id, "subject": format!("step {id}"), "status": "pending"}))
        .collect();
    write_plan(&session, "The body.", json!(tasks), None);

    let handle = plan_panel_for_tests(
        plan_path_for_tests(&session),
        Some(Arc::from(session.clone().into_boxed_path())),
    );
    let first = render(&handle, Some(20));
    assert_eq!(
        first.len(),
        20,
        "a 20-row viewport paints 20 rows: {first:?}"
    );
    // The last row is the fixed key hint, and it reports the scroll position.
    let hint = first.last().expect("hint");
    assert!(hint.contains("PgUp/PgDn"), "{hint}");
    assert!(hint.contains("[1/"), "{hint}");

    // Page down moves the window; the hint's position moves with it.
    handle.component.handle_input("\u{1b}[6~");
    let second = render(&handle, Some(20));
    assert_ne!(first, second, "PgDn must move the window");
    assert!(
        second.last().expect("hint").contains("[20/"),
        "{:?}",
        second.last()
    );

    // G jumps to the end; g back to the start.
    handle.component.handle_input("G");
    let last = render(&handle, Some(20));
    assert_eq!(last.len(), 20);
    // The last page starts at `rows - viewport + 1` (50 body rows, 19-row
    // window): `G` shows the end, not the row after the first page.
    assert!(
        last.last().expect("hint").contains("[32/"),
        "{:?}",
        last.last()
    );
    handle.component.handle_input("g");
    assert_eq!(render(&handle, Some(20)), first);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_panel_shows_the_plan_body_and_step_glyphs() {
    let dir = temp_dir("body");
    let session = dir.join("session.jsonl");
    std::fs::write(&session, b"").expect("session");
    write_plan(
        &session,
        "Do the work carefully.\nThen verify it.",
        json!([
            {"id": 1, "subject": "first", "status": "done"},
            {"id": 2, "subject": "second", "status": "in_progress"},
            {"id": 3, "subject": "third", "status": "pending"},
        ]),
        None,
    );
    let handle = plan_panel_for_tests(
        plan_path_for_tests(&session),
        Some(Arc::from(session.clone().into_boxed_path())),
    );
    let joined = render(&handle, None).join("\n");
    assert!(joined.contains("Do the work carefully."), "{joined}");
    assert!(joined.contains("✓ 1. first"), "{joined}");
    assert!(joined.contains("◐ 2. second"), "{joined}");
    assert!(joined.contains("○ 3. third"), "{joined}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unreadable_sidecar_is_reported_not_hidden() {
    let dir = temp_dir("broken");
    let session = dir.join("session.jsonl");
    std::fs::write(&session, b"").expect("session");
    let plan_path = plan_path_for_tests(&session);
    std::fs::write(&plan_path, b"{not json").expect("write");
    let handle = plan_panel_for_tests(
        plan_path,
        Some(Arc::from(session.clone().into_boxed_path())),
    );
    let joined = render(&handle, None).join("\n");
    assert!(joined.contains("unreadable"), "{joined}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plan_step_writes_the_checklist_back_to_the_sidecar() {
    let dir = temp_dir("step");
    let session = dir.join("session.jsonl");
    std::fs::write(&session, b"").expect("session");
    write_plan(
        &session,
        "Do it.",
        json!([
            {"id": 1, "subject": "first", "status": "pending"},
            {"id": 2, "subject": "second", "status": "pending"},
        ]),
        None,
    );
    let plan_path = plan_path_for_tests(&session);
    let (done, total, changed) =
        pir::plugins::builtin::plan::plan_step::apply_step_updates_for_tests(
            &session,
            &[
                (1, pir_builtin_mode::PlanTaskStatus::Done),
                (2, pir_builtin_mode::PlanTaskStatus::InProgress),
            ],
        )
        .expect("update");
    assert_eq!((done, total, changed), (1, 2, true));
    let read = pir_builtin_mode::PlanFile::read(&plan_path)
        .expect("read")
        .expect("present");
    assert_eq!(read.progress(), (1, 2));
    assert_eq!(
        read.tasks[1].status,
        pir_builtin_mode::PlanTaskStatus::InProgress
    );

    // Re-applying the same statuses is a no-op (no rewrite, no journal line).
    let (done, total, changed) =
        pir::plugins::builtin::plan::plan_step::apply_step_updates_for_tests(
            &session,
            &[(1, pir_builtin_mode::PlanTaskStatus::Done)],
        )
        .expect("update");
    assert_eq!((done, total, changed), (1, 2, false));

    // An unknown ordinal is an ERROR, not a silent no-op: a model that used
    // the wrong id must not read "already up to date" as success.
    let error = pir::plugins::builtin::plan::plan_step::apply_step_updates_for_tests(
        &session,
        &[(99, pir_builtin_mode::PlanTaskStatus::Done)],
    )
    .expect_err("unknown id must be refused");
    assert!(error.contains("unknown step id"), "{error}");
    assert!(
        error.contains("1 (first)"),
        "names the valid steps: {error}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// The decision bridge: a panel key on the bus must reach the mode host.
// ---------------------------------------------------------------------------

/// A minimal synchronous bus: the production `NativeEventBus` shape, small
/// enough to see every delivery.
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

#[derive(Default)]
struct RecordingUi {
    notices: Mutex<Vec<String>>,
    editor_text: Mutex<Option<String>>,
    custom_opens: Mutex<u32>,
    /// When set, `custom` stays pending (the panel is still open) instead of
    /// resolving immediately like a dismissed overlay.
    hold_custom: std::sync::atomic::AtomicBool,
}

impl UiService for RecordingUi {
    fn notify(&self, _level: NotifyLevel, message: &str) {
        self.notices.lock().unwrap().push(message.to_owned());
    }

    fn set_editor_text(&self, text: &str) {
        *self.editor_text.lock().unwrap() = Some(text.to_owned());
    }

    fn custom(
        &self,
        _factory: Arc<dyn pir::plugins::services::OverlayComponentFactory>,
        _options: DialogOptions,
    ) -> ServiceFuture<'static, ServiceResult<Option<Value>>> {
        *self.custom_opens.lock().unwrap() += 1;
        if self.hold_custom.load(std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(std::future::pending::<ServiceResult<Option<Value>>>());
        }
        Box::pin(async { Ok(None) })
    }
}

#[derive(Default)]
struct RecordingMessages {
    sent: Mutex<Vec<String>>,
}

impl MessageService for RecordingMessages {
    fn send_user_message(&self, content: UserContent, _options: SendUserMessageOptions) {
        let text = match content {
            UserContent::Text(text) => text,
            UserContent::Blocks(_) => String::new(),
        };
        self.sent.lock().unwrap().push(text);
    }
}

struct FileSession {
    path: PathBuf,
}

impl SessionService for FileSession {
    fn session_path(&self) -> Option<Arc<Path>> {
        Some(Arc::from(self.path.clone().into_boxed_path()))
    }
}

struct Bound {
    host: PluginHost,
    bus: Arc<FakeBus>,
    ui: Arc<RecordingUi>,
    messages: Arc<RecordingMessages>,
    session: PathBuf,
}

fn bound_host(label: &str) -> Bound {
    let dir = temp_dir(label);
    let session = dir.join("session.jsonl");
    std::fs::write(&session, b"").expect("session");

    let ui = Arc::new(RecordingUi::default());
    let messages = Arc::new(RecordingMessages::default());
    let bus = Arc::new(FakeBus::default());
    let plugins: Vec<Arc<dyn AgentPlugin>> = vec![
        instantiate_builtin("mode").expect("mode"),
        instantiate_builtin("foreman").expect("foreman"),
        instantiate_builtin("plan").expect("plan"),
    ];
    let host = PluginHost::build(None, plugins);
    host.bind_context(
        PluginServices::new()
            .with_session(Arc::new(FileSession {
                path: session.clone(),
            }))
            .with_ui(Arc::clone(&ui) as Arc<dyn UiService>)
            .with_messages(Arc::clone(&messages) as Arc<dyn MessageService>)
            .with_events(Arc::clone(&bus) as Arc<dyn EventService>)
            .build(),
    );
    Bound {
        host,
        bus,
        ui,
        messages,
        session,
    }
}

/// Enter plan mode and submit a plan through the same `tool_call` gate the
/// model hits. Returns the approval id the gate wrote into the sidecar.
async fn submit_plan_in_mode(host: &PluginHost, session: &Path) -> String {
    host.dispatch_command("mode", "plan")
        .await
        .expect("enter plan mode");
    let mut payload = json!({
        "type": "tool_call",
        "toolCallId": "call-1",
        "toolName": "submit_plan",
        "input": {
            "plan": "1. do it",
            "verification": ["cargo test"],
            "tasks": [{"subject": "do it", "status": "pending"}],
        }
    });
    host.emit("tool_call", &mut payload)
        .await
        .expect("emit submit_plan");
    pir_builtin_mode::PlanFile::read(&plan_path_for_tests(session))
        .expect("read")
        .expect("present")
        .approval
        .expect("approval id")
}

#[tokio::test]
async fn a_panel_decision_reaches_the_mode_host_and_approves_the_plan() {
    let bound = bound_host("bridge");
    let id = submit_plan_in_mode(&bound.host, &bound.session).await;

    let handle = plan_panel_for_tests_with_events(
        plan_path_for_tests(&bound.session),
        Some(Arc::from(bound.session.clone().into_boxed_path())),
        Some(Arc::clone(&bound.bus) as Arc<dyn EventService>),
        Some(Arc::clone(&bound.ui) as Arc<dyn UiService>),
    );
    // `a` on a waiting plan emits and closes.
    handle.component.handle_input("a");

    // The decision must be visible where it matters: the journal's state and
    // the mode host's follow-up.
    let state = pir_builtin_mode::read_state(&bound.session).expect("journal state");
    assert!(
        state.approvals.iter().any(|record| {
            record.id == id && record.state == pir_builtin_mode::ApprovalState::Approved
        }),
        "{:?}",
        state.approvals
    );
    let sent = bound.messages.sent.lock().unwrap().clone();
    assert!(
        sent.iter().any(|text| text.contains("PLAN APPROVED")),
        "{sent:?}"
    );

    let _ = std::fs::remove_dir_all(bound.session.parent().unwrap());
}

#[tokio::test]
async fn deny_with_feedback_carries_it_to_the_revision_message() {
    let bound = bound_host("deny");
    let id = submit_plan_in_mode(&bound.host, &bound.session).await;

    // `r` hands the user an editable deny command rather than discarding
    // editor input; the command itself carries the feedback.
    let handle = plan_panel_for_tests_with_events(
        plan_path_for_tests(&bound.session),
        Some(Arc::from(bound.session.clone().into_boxed_path())),
        Some(Arc::clone(&bound.bus) as Arc<dyn EventService>),
        Some(Arc::clone(&bound.ui) as Arc<dyn UiService>),
    );
    handle.component.handle_input("r");
    assert_eq!(
        bound.ui.editor_text.lock().unwrap().as_deref(),
        Some(format!("/plan deny {id} ").as_str())
    );

    let result = bound
        .host
        .dispatch_command("plan", &format!("deny {id} make the second step smaller"))
        .await
        .expect("deny");
    assert!(result.ok, "{result:?}");
    let sent = bound.messages.sent.lock().unwrap().clone();
    let denied = sent
        .iter()
        .find(|text| text.contains("PLAN DENIED"))
        .unwrap_or_else(|| panic!("{sent:?}"));
    assert!(denied.contains("make the second step smaller"), "{denied}");

    let _ = std::fs::remove_dir_all(bound.session.parent().unwrap());
}

/// The submit_plan gate publishes `plan_panel_open` with the new approval id,
/// and the plan plugin (subscribed on bind) answers by opening the panel — no
/// chord, no `/plan panel`. The gate also asks for a UI: a headless host has
/// no panel to show and must not count as opened.
#[tokio::test]
async fn submitting_a_plan_opens_the_plan_panel_automatically() {
    let bound = bound_host("auto-open");
    // Keep the panel open (the production `ui.custom` resolves only when the
    // panel closes) so the duplicate-id guard is observable.
    bound
        .ui
        .hold_custom
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let id = submit_plan_in_mode(&bound.host, &bound.session).await;
    // The open spawns on the current runtime; give it a turn to run.
    tokio::task::yield_now().await;
    for _ in 0..50 {
        if *bound.ui.custom_opens.lock().unwrap() > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        *bound.ui.custom_opens.lock().unwrap() >= 1,
        "submit_plan must open the plan panel immediately (id {id})"
    );
    // The notice points at the panel and keeps the typed fallbacks.
    let notices = bound.ui.notices.lock().unwrap().clone();
    let notice = notices
        .iter()
        .find(|text| text.contains("PLAN APPROVAL"))
        .unwrap_or_else(|| panic!("no plan approval notice: {notices:?}"));
    assert!(notice.contains("Decide in the plan panel"), "{notice}");
    assert!(notice.contains("/approvals"), "{notice}");

    // A duplicate notification for the same id is ignored while the panel is
    // open (dedupe); emitting directly proves the guard lives in the plan
    // plugin, not only in the mode host's `created` check.
    bound.bus.emit(
        pir::plugins::builtin::plan::PLAN_PANEL_OPEN_CHANNEL,
        json!({ "id": id, "source": "submit_plan" }),
    );
    tokio::task::yield_now().await;
    assert_eq!(
        *bound.ui.custom_opens.lock().unwrap(),
        1,
        "the same approval id must open the panel once"
    );

    let _ = std::fs::remove_dir_all(bound.session.parent().unwrap());
}

/// A source other than `submit_plan` (a future explicit open request) does not
/// trigger the auto-open path.
#[tokio::test]
async fn only_the_submit_plan_source_auto_opens_the_panel() {
    let bound = bound_host("source");
    bound.bus.emit(
        pir::plugins::builtin::plan::PLAN_PANEL_OPEN_CHANNEL,
        json!({ "id": "p0000000000000001", "source": "something_else" }),
    );
    tokio::task::yield_now().await;
    assert_eq!(*bound.ui.custom_opens.lock().unwrap(), 0);

    let _ = std::fs::remove_dir_all(bound.session.parent().unwrap());
}
