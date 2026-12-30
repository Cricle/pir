//! Agent-to-agent messaging: the parent ↔ child coordination channel.
//!
//! The subagent tool's child has always been a full ephemeral
//! `AgentSession`, but its handle never left the `run_child` future. These
//! tests pin the contract that closed the loop:
//!
//! 1. a live child is reachable from the run board by run id and by agent
//!    name, and unreachable once it settled (the board holds a WEAK handle);
//! 2. `send_to_agent` queues onto the CHILD's own session, so the message is
//!    real input at its next turn boundary — not a tool-side echo;
//! 3. `send_to_parent` queues onto the PARENT's session;
//! 4. the exchange is recorded on the run board (`note_chat`), which is what
//!    the full-screen view renders as the coordination thread;
//! 5. a host without a parent session (print) says so instead of dropping the
//!    message silently.

use std::sync::Arc;

use pir::agent::tool_execution::{AgentTool, ToolContext, ToolRegistry};
use pir::agent_session::{AgentSession, AgentSessionConfig};
use pir::ai::provider::ProviderRegistry;
use pir::ai::types::{Model, ModelCost, ModelCostRates, ThinkingLevel};
use pir::plugins::subagent::{
    ProcessSendToParentTool, SendToAgentTool, SendToParentTool, SubagentActivity,
};
use serde_json::json;

fn fake_model() -> Model {
    Model {
        id: "fake".into(),
        name: "fake".into(),
        api: "fake-api".into(),
        provider: "fake".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        thinking_level_map: None,
        input: vec!["text".into()],
        cost: ModelCost {
            rates: ModelCostRates {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            tiers: Vec::new(),
        },
        context_window: 4096,
        max_tokens: 256,
        sampling_params: None,
        headers: None,
        thinking_token_budget_field: None,
        input_limits: None,
        prompt_cache: None,
        sampling_params_by_thinking_level: None,
        model_type: None,
        compat: None,
    }
}

/// A minimal session: no storage, no extensions, an explicit system prompt so
/// the build never runs ambient context discovery.
fn session(cwd: &std::path::Path) -> Arc<AgentSession> {
    // `AgentSession::new` returns `Self`; the live handle here stands in for
    // the `Arc` a host wraps its session in before `bind_child`.
    Arc::new(AgentSession::new(AgentSessionConfig {
        performance: Default::default(),
        provider_registry: Arc::new(ProviderRegistry::default()),
        model: fake_model(),
        api_key: None,
        thinking: ThinkingLevel::Off,
        tools: ToolRegistry::new(),
        session: None,
        compaction: None,
        max_turns: 1,
        system_prompt: Some("a2a test".to_owned()),
        cwd: Some(cwd.to_path_buf()),
        event_stream: None,
        extensions: None,
        tool_selection: None,
        phone_child: None,
    }))
}

fn scratch_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-a2a-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

async fn call_tool(tool: &dyn AgentTool, args: serde_json::Value) -> pir::agent::ToolResult {
    let ctx = ToolContext::new(std::env::temp_dir());
    tool.run(&args, &ctx).await
}

// ---------------------------------------------------------------------------
// The board's live-child registry
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_live_child_is_addressable_by_run_id_and_by_unique_agent_name() {
    let dir = scratch_dir("addressable");
    let activity = Arc::new(SubagentActivity::new());
    let child = session(&dir);
    let run = activity.begin("reviewer", "check the parser", "single", None);
    activity.bind_child(run.id, "reviewer", Arc::downgrade(&child));

    let by_id = activity.live_child(Some(run.id), None).expect("by run id");
    assert_eq!(by_id.run_id, run.id);
    assert_eq!(by_id.agent, "reviewer");

    let by_name = activity
        .live_child(None, Some("reviewer"))
        .expect("by agent name");
    assert_eq!(by_name.run_id, run.id);

    // Unknown names resolve to nothing rather than to a wrong run.
    assert!(activity.live_child(None, Some("nobody")).is_none());
    assert!(activity.live_child(Some(run.id + 100), None).is_none());
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn an_ambiguous_agent_name_resolves_to_nothing() {
    let dir = scratch_dir("ambiguous");
    let activity = Arc::new(SubagentActivity::new());
    let first = session(&dir);
    let second = session(&dir);
    let a = activity.begin("worker", "one", "parallel", None);
    let b = activity.begin("worker", "two", "parallel", None);
    activity.bind_child(a.id, "worker", Arc::downgrade(&first));
    activity.bind_child(b.id, "worker", Arc::downgrade(&second));

    assert!(
        activity.live_child(None, Some("worker")).is_none(),
        "two live runs of one agent must not be guessed between"
    );
    // The run id is still an unambiguous target.
    assert_eq!(
        activity
            .live_child(Some(b.id), None)
            .map(|child| child.run_id),
        Some(b.id)
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn a_settled_child_drops_off_the_board() {
    let dir = scratch_dir("settled");
    let activity = Arc::new(SubagentActivity::new());
    let run = activity.begin("worker", "task", "single", None);
    {
        // Dropping the only strong handle is exactly what a finished
        // `run_child` future does.
        let child = session(&dir);
        activity.bind_child(run.id, "worker", Arc::downgrade(&child));
        assert!(activity.live_child(Some(run.id), None).is_some());
    }
    assert!(
        activity.live_child(Some(run.id), None).is_none(),
        "a dropped child session must not remain addressable"
    );
    // The board sweeps the dead entry on the next read.
    assert!(activity.live_children().is_empty());
    std::fs::remove_dir_all(dir).ok();
}

// ---------------------------------------------------------------------------
// Parent → child
// ---------------------------------------------------------------------------

#[tokio::test]
async fn send_to_agent_queues_onto_the_child_session() {
    let dir = scratch_dir("parent-to-child");
    let activity = Arc::new(SubagentActivity::new());
    let child = session(&dir);
    let run = activity.begin("reviewer", "check the parser", "single", None);
    activity.bind_child(run.id, "reviewer", Arc::downgrade(&child));

    let tool = SendToAgentTool::new(Arc::clone(&activity));
    let result = call_tool(
        &tool,
        json!({
            "runId": run.id,
            "message": "Focus on the error branch first.",
            "delivery": "steer",
        }),
    )
    .await;

    assert!(!result.is_error, "{}", result.content);
    assert!(result.content.contains("reviewer"), "{}", result.content);
    assert!(result.content.contains("steer"), "{}", result.content);

    // The message is REAL input: it sits in the child's own steering queue,
    // visible to the same mirror `queue_update` reports.
    let pending = child.pending_steering_messages();
    assert!(
        pending.iter().any(|text| text.contains("error branch")),
        "child steering queue: {pending:?}"
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn send_to_agent_records_the_exchange_on_the_run_board() {
    let dir = scratch_dir("record");
    let activity = Arc::new(SubagentActivity::new());
    let child = session(&dir);
    let run = activity.begin("reviewer", "task", "single", None);
    activity.bind_child(run.id, "reviewer", Arc::downgrade(&child));

    let tool = SendToAgentTool::new(Arc::clone(&activity));
    call_tool(
        &tool,
        json!({ "runId": run.id, "message": "Use the smaller fixture." }),
    )
    .await;

    let snapshot = activity
        .snapshots()
        .into_iter()
        .find(|snapshot| snapshot.id == run.id)
        .expect("run snapshot");
    assert_eq!(snapshot.chat.len(), 1, "one recorded exchange");
    let entry = &snapshot.chat[0];
    assert_eq!(entry["from"], "parent");
    assert_eq!(entry["kind"], "steer");
    assert_eq!(entry["text"], "Use the smaller fixture.");
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn send_to_agent_refuses_a_target_that_is_not_live() {
    let dir = scratch_dir("no-target");
    let activity = Arc::new(SubagentActivity::new());
    let tool = SendToAgentTool::new(Arc::clone(&activity));

    let no_target = call_tool(&tool, json!({ "message": "hello" })).await;
    assert!(no_target.is_error);
    assert!(
        no_target.content.contains("Missing target"),
        "{}",
        no_target.content
    );

    let unknown = call_tool(&tool, json!({ "runId": 42, "message": "hello" })).await;
    assert!(unknown.is_error);
    assert!(
        unknown.content.contains("No live subagent"),
        "{}",
        unknown.content
    );

    // An empty body is refused rather than burning a receiver turn.
    let empty = call_tool(&tool, json!({ "runId": 42, "message": "   " })).await;
    assert!(empty.is_error);
    assert!(
        empty.content.contains("Missing `message`"),
        "{}",
        empty.content
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn send_to_agent_rejects_an_unknown_delivery_mode() {
    let dir = scratch_dir("bad-delivery");
    let activity = Arc::new(SubagentActivity::new());
    let child = session(&dir);
    let run = activity.begin("worker", "task", "single", None);
    activity.bind_child(run.id, "worker", Arc::downgrade(&child));
    let tool = SendToAgentTool::new(Arc::clone(&activity));

    let result = call_tool(
        &tool,
        json!({ "runId": run.id, "message": "hi", "delivery": "now" }),
    )
    .await;
    assert!(result.is_error);
    assert!(
        result.content.contains("Invalid delivery"),
        "{}",
        result.content
    );
    // Nothing was delivered by the refused call.
    assert!(child.pending_steering_messages().is_empty());
    std::fs::remove_dir_all(dir).ok();
}

// ---------------------------------------------------------------------------
// Child → parent
// ---------------------------------------------------------------------------

#[tokio::test]
async fn send_to_parent_queues_onto_the_parent_session() {
    let dir = scratch_dir("child-to-parent");
    let activity = Arc::new(SubagentActivity::new());
    let parent = session(&dir);
    let run = activity.begin("worker", "task", "single", None);

    let tool = SendToParentTool::new(run.id, Arc::clone(&activity), Some(Arc::clone(&parent)));
    let result = call_tool(
        &tool,
        json!({ "message": "The parser cache is stale; should I clear it?", "delivery": "followUp" }),
    )
    .await;

    assert!(!result.is_error, "{}", result.content);
    assert!(result.content.contains("followUp"), "{}", result.content);
    let pending = parent.get_follow_up_messages().await;
    assert!(
        pending.iter().any(|text| text.contains("stale")),
        "parent follow-up queue: {pending:?}"
    );
    assert!(
        pending.iter().any(|text| text.starts_with("[subagent #")),
        "the parent transcript must tag a child report: {pending:?}"
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn send_to_parent_without_a_parent_session_says_so() {
    let dir = scratch_dir("orphan");
    let activity = Arc::new(SubagentActivity::new());
    let run = activity.begin("worker", "task", "single", None);

    // The print host binds no session, so a child there has nobody to report
    // to; the tool must say that rather than pretend it delivered.
    let tool = SendToParentTool::new(run.id, Arc::clone(&activity), None);
    let result = call_tool(&tool, json!({ "message": "status: half done" })).await;
    assert!(result.is_error);
    assert!(
        result.content.contains("No live parent session"),
        "{}",
        result.content
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn the_coordination_thread_is_capped() {
    let dir = scratch_dir("cap");
    let activity = Arc::new(SubagentActivity::new());
    let run = activity.begin("worker", "task", "single", None);
    for index in 0..200 {
        activity.note_chat(run.id, "parent", "steer", &format!("message {index}"));
    }
    let snapshot = activity
        .snapshots()
        .into_iter()
        .find(|snapshot| snapshot.id == run.id)
        .expect("run snapshot");
    assert!(
        snapshot.chat.len() <= 64,
        "the thread must not grow without bound: {}",
        snapshot.chat.len()
    );
    // The cap keeps the NEWEST entries: the last message survives.
    assert_eq!(snapshot.chat.last().unwrap()["text"], "message 199");
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn send_to_agent_steers_a_process_worker_over_stdin() {
    let dir = scratch_dir("process-steer");
    let activity = Arc::new(SubagentActivity::new());
    let run = activity.begin("worker", "task", "single", None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    activity.bind_process_child(run.id, "worker", tx);

    let tool = SendToAgentTool::new(Arc::clone(&activity));
    let result = call_tool(
        &tool,
        json!({ "runId": run.id, "message": "go left", "delivery": "steer" }),
    )
    .await;
    assert!(!result.is_error, "{}", result.content);

    let line = rx.recv().await.expect("one control line");
    let value: serde_json::Value = serde_json::from_str(&line).expect("JSON line");
    assert_eq!(value["type"], "steer");
    assert_eq!(value["text"], "go left");

    activity.unbind_child(run.id);
    assert!(rx.recv().await.is_none(), "unbind closes the channel");
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn the_process_report_tool_writes_a_marker_line() {
    let tool = ProcessSendToParentTool::new(7);
    let result = call_tool(
        &tool,
        json!({ "message": "half done", "delivery": "followUp" }),
    )
    .await;
    assert!(!result.is_error, "{}", result.content);
    assert!(result.content.contains("followUp"), "{}", result.content);
}

#[tokio::test]
async fn the_coordination_thread_is_persisted_next_to_the_session() {
    let dir = scratch_dir("journal");
    let path = dir.join("session.jsonl.agents.jsonl");
    let activity = Arc::new(SubagentActivity::new());
    activity.bind_journal(Some(path.clone()));
    let run = activity.begin("worker", "task", "single", None);
    activity.note_chat(run.id, "parent", "steer", "check the log");
    activity.note_chat(run.id, "child", "follow_up", "found it");

    let text = std::fs::read_to_string(&path).expect("journal written");
    let rows: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("journal row"))
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["runId"], run.id);
    assert_eq!(rows[0]["from"], "parent");
    assert_eq!(rows[1]["text"], "found it");
    std::fs::remove_dir_all(dir).ok();
}
