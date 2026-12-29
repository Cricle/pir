//! Unit-level phone session helpers: bounded line reading, client command
//! parsing, and host-event windowing/truncation.
//!
//! Moved out of `src/plugins/builtin/phone/session.rs` (all tests live under
//! `tests/`). The helpers are exposed as `#[doc(hidden)]` seams.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;
use tokio::io::BufReader;

use pir::agent::tool_execution::ToolRegistry;
use pir::agent_session::{AgentSession, AgentSessionConfig};
use pir::ai::provider::ProviderRegistry;
use pir::ai::types::{
    ContentBlock, Message, Model, ModelCost, ModelCostRates, TextContent, ThinkingLevel,
    UserMessage, UserRole,
};
use pir::plugins::builtin::phone::session::{
    map_host_event, parse_client_message, read_bounded_line, BridgeConfig, MappedEvent,
    PhoneCommand,
};
use pir::session_manager::{FileEntry, SessionManager};

/// Session-level helpers for the `load-earlier-messages` tests below (the
/// per-test copies above predate this section; new tests share these).
fn page_test_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-phone-page-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn page_test_user_message(text: String) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: vec![ContentBlock::Text(TextContent {
            text,
            text_signature: None,
        })],
        tools_added: None,
        tools_removed: None,
        timestamp: 0,
        sections: None,
    })
}

fn page_test_system_message(text: &str) -> Message {
    Message::System(UserMessage {
        role: UserRole::System,
        content: vec![ContentBlock::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })],
        tools_added: None,
        tools_removed: None,
        sections: None,
        timestamp: 1,
    })
}

fn page_test_fake_model() -> Model {
    Model {
        id: "fake-model".into(),
        name: "Fake model".into(),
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

fn page_test_config(session: Option<SessionManager>) -> AgentSessionConfig {
    AgentSessionConfig {
        performance: Default::default(),
        provider_registry: Arc::new(ProviderRegistry::default()),
        model: page_test_fake_model(),
        api_key: None,
        thinking: ThinkingLevel::Off,
        tools: ToolRegistry::new(),
        session,
        compaction: None,
        max_turns: 4,
        system_prompt: None,
        cwd: None,
        event_stream: None,
        extensions: None,
        tool_selection: None,
        phone_child: None,
    }
}

/// Dispatch one `load-earlier-messages` and return the single broadcast
/// event it must produce.
async fn page_test_load_earlier(
    session: &Arc<AgentSession>,
    before: Option<usize>,
    count: Option<usize>,
) -> serde_json::Value {
    use pir::plugins::builtin::phone::session::{ForwardedCommand, HostReply};
    let reply: HostReply = Arc::clone(session)
        .phone_dispatch_command(ForwardedCommand {
            command: PhoneCommand::LoadEarlierMessages { before, count },
            raw: json!({ "type": "load-earlier-messages", "before": before, "count": count }),
            request_id: None,
            client_id: 0,
            active_session_id: None,
        })
        .await
        .expect("load-earlier-messages");
    assert_eq!(
        reply.broadcast.len(),
        1,
        "load-earlier-messages must broadcast one event: {:?}",
        reply.broadcast
    );
    let event = reply.broadcast[0].clone();
    assert_eq!(event["type"], json!("earlier-messages"));
    event
}

#[tokio::test(flavor = "current_thread")]
async fn bounded_line_caps_without_newline() {
    let mut reader = BufReader::new(&b"1234567890\nabc"[..]);
    let mut buffer = Vec::new();
    let first = read_bounded_line(&mut reader, &mut buffer, 4)
        .await
        .expect("read");
    assert_eq!(first, Some(true));
    assert_eq!(buffer, b"1234");
    let second = read_bounded_line(&mut reader, &mut buffer, 4)
        .await
        .expect("read");
    assert_eq!(second, Some(false));
    assert_eq!(buffer, b"abc");
}

#[test]
fn parses_scope_commands() {
    let prompt = parse_client_message(&json!({
        "kind": "rpc",
        "command": {
            "type": "prompt",
            "message": "hello",
            "images": [],
            "streamingBehavior": "steer",
        },
    }))
    .expect("prompt");
    assert!(matches!(
        prompt,
        PhoneCommand::Prompt {
            ref message,
            streaming_behavior: Some(ref behavior),
            ..
        } if message == "hello" && behavior == "steer"
    ));

    let reload = parse_client_message(&json!({
        "kind": "local-command",
        "command": "reload",
    }))
    .expect("reload");
    assert_eq!(reload, PhoneCommand::Reload);

    let tree = parse_client_message(&json!({
        "kind": "rpc",
        "command": { "type": "phone_get_tree" },
    }))
    .expect("tree");
    assert_eq!(tree, PhoneCommand::PhoneGetTree);
}

#[test]
fn snapshot_window_and_tool_cap() {
    let config = BridgeConfig::default();
    let messages: Vec<serde_json::Value> = (0..65)
        .map(|index| json!({ "role": "user", "content": index.to_string() }))
        .collect();
    let mapped = map_host_event(
        &json!({ "type": "snapshot", "messages": messages, "commands": [] }),
        &config,
    )
    .expect("snapshot");
    let MappedEvent::Snapshot { envelope, .. } = mapped else {
        panic!("expected snapshot");
    };
    assert_eq!(envelope["messages"].as_array().unwrap().len(), 60);
    assert_eq!(envelope["historyTruncated"], true);
    assert_eq!(envelope["totalMessageCount"], 65);

    let big = "x".repeat(40_000);
    let padded = map_host_event(
        &json!({
            "type": "tool_execution_end",
            "toolCallId": "tool-1",
            "result": { "content": [{ "type": "text", "text": big }] },
        }),
        &config,
    )
    .expect("tool");
    let MappedEvent::Line(envelope) = padded else {
        panic!("expected line");
    };
    let text = envelope["payload"]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("truncated"));
    assert!(text.chars().count() <= config.tool_text_cap_chars + 80);
}

/// The phone snapshot's `totalMessageCount` is an ABSOLUTE index into the
/// whole-history transcript (`load-earlier-messages` slices that projection).
/// A paged (tail-first / live-trimmed) manager must report the full count, not
/// its resident window, or the client pages the wrong range and can lose
/// earlier history entirely.
#[tokio::test(flavor = "current_thread")]
async fn a_paged_snapshot_reports_the_whole_transcript_total() {
    use std::path::PathBuf;
    use std::sync::Arc;

    use pir::agent::tool_execution::ToolRegistry;
    use pir::agent_session::{AgentSession, AgentSessionConfig};
    use pir::ai::provider::ProviderRegistry;
    use pir::ai::types::*;
    use pir::coding_agent::session_resolve::open_session_tail_first;
    use pir::session_manager::SessionManager;

    const TURNS: usize = 140;
    const PAYLOAD: usize = 16 * 1024;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pir-phone-paged-snapshot-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn user_message(text: String) -> Message {
        Message::User(UserMessage {
            role: UserRole::User,
            content: vec![ContentBlock::Text(TextContent {
                text,
                text_signature: None,
            })],
            tools_added: None,
            tools_removed: None,
            timestamp: 0,
            sections: None,
        })
    }

    fn fake_model() -> Model {
        Model {
            id: "fake-model".into(),
            name: "Fake model".into(),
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

    fn user_text(message: &serde_json::Value) -> Option<String> {
        let content = message.get("content")?.as_array()?;
        Some(
            content
                .iter()
                .filter(|block| {
                    block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                })
                .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
                .collect(),
        )
    }

    let dir = temp_dir("total");
    let mut manager = SessionManager::create("C:\repo", &dir).expect("create session");
    let path = manager.path().to_path_buf();
    for index in 0..TURNS {
        // Unique leading text + padding so the file clears the 512 KiB page cap.
        let text = format!("turn {index:04} {}", "x".repeat(PAYLOAD));
        manager
            .append_message(user_message(text))
            .expect("append turn");
    }
    drop(manager);

    let paged = open_session_tail_first(&path).expect("tail-first open");
    assert!(
        paged.is_paged(),
        "the fixture must really page (file over the tail cap)"
    );
    let agent = AgentSession::new_with_agent_dir(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(ProviderRegistry::default()),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session: Some(paged),
            compaction: None,
            max_turns: 4,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        },
        dir.join("agent"),
    );

    let snapshot = agent.phone_snapshot_json_for_tests().await;
    let messages = snapshot["messages"].as_array().expect("messages array");
    assert_eq!(messages.len(), 60, "the snapshot carries the tail window");
    assert_eq!(
        snapshot["totalMessageCount"],
        serde_json::json!(TURNS),
        "totalMessageCount must describe the whole transcript, not the resident window"
    );
    assert_eq!(snapshot["historyTruncated"], serde_json::Value::Bool(true));

    let texts: Vec<String> = messages.iter().filter_map(user_text).collect();
    assert_eq!(texts.len(), 60);
    assert!(
        texts[0].starts_with(&format!("turn {:04} ", TURNS - 60)),
        "the tail starts at the absolute index total-60: {}",
        texts[0]
    );
    assert!(
        texts[59].starts_with(&format!("turn {:04} ", TURNS - 1)),
        "the tail ends at the newest turn: {}",
        texts[59]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `phone get_fork_messages` answers from the RAW entry list, exactly like the
/// RPC handler (both call `agent_session::fork_messages`). The post-compaction
/// projection is the wrong source twice over: it starts at the cut point, so
/// the user turn the summary replaced silently stops being a fork point
/// (PIR-BIN-139), and it renders `custom` / `bashExecution` records (and the
/// summary itself) as `User` with no entry id of their own, so a fork selector
/// built from it offered rows that cannot be forked.
#[tokio::test(flavor = "current_thread")]
async fn phone_get_fork_messages_walks_raw_entries() {
    use std::path::PathBuf;
    use std::sync::Arc;

    use pir::agent::tool_execution::ToolRegistry;
    use pir::agent_session::{AgentSession, AgentSessionConfig};
    use pir::ai::provider::ProviderRegistry;
    use pir::ai::types::*;
    use pir::plugins::builtin::phone::session::{ForwardedCommand, PhoneCommand};
    use pir::session_manager::{BashExecutionRecord, SessionManager};

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pir-phone-fork-messages-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn user_message(text: String) -> Message {
        Message::User(UserMessage {
            role: UserRole::User,
            content: vec![ContentBlock::Text(TextContent {
                text,
                text_signature: None,
            })],
            tools_added: None,
            tools_removed: None,
            timestamp: 0,
            sections: None,
        })
    }

    fn fake_model() -> Model {
        Model {
            id: "fake-model".into(),
            name: "Fake model".into(),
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

    let dir = temp_dir("raw-entries");
    let cwd = dir.to_string_lossy().into_owned();
    let mut manager = SessionManager::create(&cwd, &dir).expect("create session");
    let old_turn = manager
        .append_message(user_message("OLD_TURN_BEFORE_COMPACTION".to_owned()))
        .expect("append pre-compaction turn");
    let kept_turn = manager
        .append_message(user_message("KEPT_TURN_AFTER_COMPACTION".to_owned()))
        .expect("append kept turn");
    // The cut lands on the SECOND user turn, so the first one only survives in
    // the raw entry list — exactly the row the projection path lost.
    manager
        .append_compaction("COMPACTION_SUMMARY", Some(&kept_turn), 900, None)
        .expect("append compaction");
    // Both records project into LLM context as `User` text but are not stored
    // user message entries, so neither may become a fork point (and neither
    // can supply a forkable entry id).
    manager
        .append_custom_message_entry(
            "test-note",
            json!([{ "type": "text", "text": "CUSTOM_UI_TEXT" }]),
            true,
            None,
        )
        .expect("append custom message");
    manager
        .append_bash_execution(BashExecutionRecord {
            command: "echo BASH_RECORD_TEXT",
            output: "BASH_RECORD_TEXT",
            exit_code: Some(0),
            cancelled: false,
            truncated: false,
            full_output_path: None,
            full_output_error: None,
            exclude_from_context: false,
            timestamp: 1,
        })
        .expect("append bash execution");

    // The fixture really did cut the first turn away from the projection; a
    // fork list read from the projection would therefore be missing it.
    let projected = serde_json::to_string(&manager.build_context_entries().expect("projection"))
        .expect("projection json");
    assert!(
        !projected.contains("OLD_TURN_BEFORE_COMPACTION"),
        "the fixture must actually cut the first turn: {projected}"
    );

    let agent = AgentSession::new_with_agent_dir(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(ProviderRegistry::default()),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session: Some(manager),
            compaction: None,
            max_turns: 4,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        },
        dir.join("agent"),
    );
    let reply = Arc::new(agent)
        .phone_dispatch_command(ForwardedCommand {
            command: PhoneCommand::Raw {
                command: json!({ "type": "get_fork_messages" }),
            },
            raw: json!({ "type": "get_fork_messages" }),
            request_id: None,
            client_id: 0,
            active_session_id: None,
        })
        .await
        .expect("get_fork_messages");
    let messages = reply
        .data
        .as_ref()
        .and_then(|data| data.get("messages"))
        .and_then(serde_json::Value::as_array)
        .unwrap_or_else(|| panic!("missing messages: {:?}", reply.data));

    let texts: Vec<&str> = messages
        .iter()
        .filter_map(|message| message["text"].as_str())
        .collect();
    assert!(
        texts.contains(&"OLD_TURN_BEFORE_COMPACTION"),
        "the summarized turn is still a fork point: {messages:?}"
    );
    assert!(
        texts.contains(&"KEPT_TURN_AFTER_COMPACTION"),
        "the kept turn is a fork point: {messages:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("CUSTOM_UI_TEXT")),
        "a custom record is not a stored user turn: {messages:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("BASH_RECORD_TEXT")),
        "a bashExecution record is not a stored user turn: {messages:?}"
    );
    // Every fork point is a stored user entry, so every row carries the entry
    // id `fork` needs (the projection path answered `<none>` for the summary
    // and custom rows).
    let ids: Vec<&str> = messages
        .iter()
        .map(|message| {
            message["entryId"]
                .as_str()
                .unwrap_or_else(|| panic!("fork point without an entry id: {message}"))
        })
        .collect();
    assert!(ids.iter().all(|id| !id.is_empty()), "{messages:?}");
    assert!(ids.contains(&old_turn.as_str()), "{messages:?}");
    assert!(ids.contains(&kept_turn.as_str()), "{messages:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phone raw `get_entries` mirrors the RPC handler
/// (`RpcServerState::handle_get_entries`): a tail-first (paged) session is
/// widened before the answer, and a `since` cursor is resolved on the entry
/// metadata instead of being silently ignored. The pre-fix passthrough always
/// returned its resident window from the first entry, so a client polling with
/// a cursor re-received (or missed) history depending on the page boundary.
#[tokio::test(flavor = "current_thread")]
async fn phone_get_entries_widens_paged_sessions_and_honours_since() {
    use std::path::PathBuf;
    use std::sync::Arc;

    use pir::agent::tool_execution::ToolRegistry;
    use pir::agent_session::{AgentSession, AgentSessionConfig};
    use pir::ai::provider::ProviderRegistry;
    use pir::ai::types::*;
    use pir::coding_agent::session_resolve::open_session_tail_first;
    use pir::plugins::builtin::phone::session::{ForwardedCommand, HostReply, PhoneCommand};
    use pir::session_manager::SessionManager;

    const TURNS: usize = 140;
    const PAYLOAD: usize = 16 * 1024;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pir-phone-entries-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn user_message(text: String) -> Message {
        Message::User(UserMessage {
            role: UserRole::User,
            content: vec![ContentBlock::Text(TextContent {
                text,
                text_signature: None,
            })],
            tools_added: None,
            tools_removed: None,
            timestamp: 0,
            sections: None,
        })
    }

    fn fake_model() -> Model {
        Model {
            id: "fake-model".into(),
            name: "Fake model".into(),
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

    fn raw(command: serde_json::Value) -> ForwardedCommand {
        ForwardedCommand {
            command: PhoneCommand::Raw {
                command: command.clone(),
            },
            raw: command,
            request_id: None,
            client_id: 0,
            active_session_id: None,
        }
    }

    async fn get_entries(
        session: &Arc<AgentSession>,
        command: serde_json::Value,
    ) -> Result<HostReply, String> {
        Arc::clone(session)
            .phone_dispatch_command(raw(command))
            .await
    }

    let dir = temp_dir("since");
    let mut manager = SessionManager::create("C:\\repo", &dir).expect("create session");
    let path = manager.path().to_path_buf();
    let mut ids = Vec::with_capacity(TURNS);
    for index in 0..TURNS {
        // Unique leading text + padding so the file clears the 512 KiB page cap.
        let text = format!("turn {index:04} {}", "x".repeat(PAYLOAD));
        ids.push(
            manager
                .append_message(user_message(text))
                .expect("append turn"),
        );
    }
    drop(manager);

    let paged = open_session_tail_first(&path).expect("tail-first open");
    assert!(
        paged.is_paged(),
        "the fixture must really page (file over the tail cap)"
    );
    let session = Arc::new(AgentSession::new_with_agent_dir(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(ProviderRegistry::default()),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session: Some(paged),
            compaction: None,
            max_turns: 4,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        },
        dir.join("agent"),
    ));

    // No cursor: the whole history, not the resident tail window.
    let whole = get_entries(&session, json!({ "type": "get_entries" }))
        .await
        .expect("get_entries");
    let whole = whole.data.expect("data");
    let whole_entries = whole["entries"].as_array().expect("entries array");
    assert_eq!(
        whole_entries.len(),
        TURNS,
        "get_entries answered a tail window"
    );
    assert_eq!(whole_entries[0]["id"], json!(ids[0]));
    assert_eq!(whole["leafId"], json!(ids[TURNS - 1]));

    // With a cursor: only the entries after it, even though it names an entry
    // the tail-first open did not load at first.
    let after = get_entries(&session, json!({ "type": "get_entries", "since": ids[0] }))
        .await
        .expect("get_entries with since");
    let after = after.data.expect("data");
    let after_entries = after["entries"].as_array().expect("entries array");
    assert_eq!(after_entries.len(), TURNS - 1);
    assert_eq!(after_entries[0]["id"], json!(ids[1]));

    // An unknown cursor is an honest error, not a silent full answer.
    assert!(get_entries(
        &session,
        json!({ "type": "get_entries", "since": "missing" })
    )
    .await
    .is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

/// `load-earlier-messages` answers from the PROJECTION PAGE: the client gets
/// exactly the `[startIndex, endIndex)` slice of `transcript_json()` (compared
/// byte for byte, including a boundary inside the compaction entry), with the
/// absolute `totalMessageCount`, and every clamp the full-transcript
/// implementation had is unchanged.
#[tokio::test(flavor = "current_thread")]
async fn load_earlier_messages_returns_the_projection_page() {
    use std::path::PathBuf;
    use std::sync::Arc;

    use pir::agent::tool_execution::ToolRegistry;
    use pir::agent_session::{AgentSession, AgentSessionConfig};
    use pir::ai::provider::ProviderRegistry;
    use pir::ai::types::*;
    use pir::plugins::builtin::phone::session::{
        ForwardedCommand, HostReply, PhoneCommand, EARLIER_MESSAGE_PAGE_MAX,
        SNAPSHOT_MESSAGE_WINDOW,
    };
    use pir::session_manager::SessionManager;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pir-phone-earlier-page-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn user_message(text: String) -> Message {
        Message::User(UserMessage {
            role: UserRole::User,
            content: vec![ContentBlock::Text(TextContent {
                text,
                text_signature: None,
            })],
            tools_added: None,
            tools_removed: None,
            timestamp: 0,
            sections: None,
        })
    }

    fn system_message(text: &str) -> Message {
        Message::System(UserMessage {
            role: UserRole::System,
            content: vec![ContentBlock::Text(TextContent {
                text: text.to_owned(),
                text_signature: None,
            })],
            tools_added: None,
            tools_removed: None,
            sections: None,
            timestamp: 1,
        })
    }

    fn fake_model() -> Model {
        Model {
            id: "fake-model".into(),
            name: "Fake model".into(),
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

    fn config(session: Option<SessionManager>) -> AgentSessionConfig {
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(ProviderRegistry::default()),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session,
            compaction: None,
            max_turns: 4,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        }
    }

    async fn load_earlier(
        session: &Arc<AgentSession>,
        before: Option<usize>,
        count: Option<usize>,
    ) -> serde_json::Value {
        let reply: HostReply = Arc::clone(session)
            .phone_dispatch_command(ForwardedCommand {
                command: PhoneCommand::LoadEarlierMessages { before, count },
                raw: json!({ "type": "load-earlier-messages", "before": before, "count": count }),
                request_id: None,
                client_id: 0,
                active_session_id: None,
            })
            .await
            .expect("load-earlier-messages");
        assert_eq!(
            reply.broadcast.len(),
            1,
            "load-earlier-messages must broadcast one event: {:?}",
            reply.broadcast
        );
        let event = reply.broadcast[0].clone();
        assert_eq!(event["type"], json!("earlier-messages"));
        event
    }

    let dir = temp_dir("page");
    let mut manager = SessionManager::in_memory("C:/repo", None).expect("in-memory session");
    manager
        .append_message(system_message("base prompt"))
        .expect("append prompt");
    let cut = manager
        .append_message(user_message("turn 0000".to_owned()))
        .expect("append turn");
    for index in 1..12 {
        manager
            .append_message(user_message(format!("turn {index:04}")))
            .expect("append turn");
    }
    // The compaction replays the system prompt and frames its summary: ONE
    // entry contributing TWO messages, so a page edge lands inside an entry.
    manager
        .append_compaction("compacted summary", Some(&cut), 10, None)
        .expect("append compaction");
    let agent = Arc::new(AgentSession::new_with_agent_dir(
        config(Some(manager)),
        dir.join("agent"),
    ));
    let full = agent.transcript_json().await;
    let total = full.len();
    assert!(total > 3, "fixture must span several messages: {total}");
    assert_eq!(full[0]["role"], json!("system"), "{}", full[0]);
    assert!(
        full[1].to_string().contains("compacted summary"),
        "the compaction must contribute a second message: {}",
        full[1]
    );

    let cases: [(Option<usize>, Option<usize>); 12] = [
        (Some(0), Some(5)),
        (Some(1), Some(1)),
        // Inside the compaction entry: only the framed summary.
        (Some(2), Some(1)),
        (Some(2), Some(2)),
        (Some(total / 2), Some(3)),
        (Some(total), Some(total + 1)),
        (Some(total + 50), Some(3)),
        (Some(total - 1), Some(7)),
        // The count clamps: 0 -> 1, 1000 -> EARLIER_MESSAGE_PAGE_MAX.
        (Some(3), Some(0)),
        (Some(3), Some(1000)),
        // No `before`: one snapshot window before the newest message.
        (None, None),
        (None, Some(1)),
    ];
    for (before, count) in cases {
        let event = load_earlier(&agent, before, count).await;
        let count = count
            .unwrap_or(SNAPSHOT_MESSAGE_WINDOW)
            .clamp(1, EARLIER_MESSAGE_PAGE_MAX);
        let end = before
            .map(|before| before.min(total))
            .unwrap_or_else(|| total.saturating_sub(SNAPSHOT_MESSAGE_WINDOW));
        let start = end.saturating_sub(count);
        let label = format!("before {before:?} count {count:?}");
        assert_eq!(event["totalMessageCount"], json!(total), "{label}");
        assert_eq!(event["startIndex"], json!(start), "{label}");
        assert_eq!(event["endIndex"], json!(end), "{label}");
        assert_eq!(event["hasMore"], json!(start > 0), "{label}");
        let messages = event["messages"]
            .as_array()
            .unwrap_or_else(|| panic!("missing messages: {event}"));
        assert_eq!(
            messages.as_slice(),
            &full[start..end],
            "the page must be the transcript slice ({label})"
        );
    }

    // The boundary page really starts at the summary, not the checkpoint.
    let inside = load_earlier(&agent, Some(2), Some(1)).await;
    assert_eq!(inside["startIndex"], json!(1));
    assert!(
        inside["messages"][0]
            .to_string()
            .contains("compacted summary"),
        "the page must start at the summary: {}",
        inside["messages"]
    );

    // An ephemeral (`--no-session`) session slices the same interval out of
    // its in-memory history.
    let ephemeral = Arc::new(AgentSession::new_with_agent_dir(
        config(None),
        dir.join("agent-ephemeral"),
    ));
    ephemeral.seed_ephemeral_history_for_test(
        (0..5)
            .map(|index| user_message(format!("ephemeral {index}")))
            .collect(),
    );
    let history = ephemeral.transcript_json().await;
    assert_eq!(history.len(), 5);
    let page = load_earlier(&ephemeral, Some(4), Some(2)).await;
    assert_eq!(page["totalMessageCount"], json!(5));
    assert_eq!(page["startIndex"], json!(2));
    assert_eq!(page["endIndex"], json!(4));
    assert_eq!(
        page["messages"].as_array().map(Vec::as_slice),
        Some(&history[2..4])
    );
    assert_eq!(page["hasMore"], json!(true));

    let _ = std::fs::remove_dir_all(&dir);
}

/// A tail-first (paged) session answers `load-earlier-messages` from the PAGED
/// projection page: the request itself widens the manager (exactly like the
/// snapshot's `transcript_json_window`), and the prefix / default-`before`
/// pages it then serves are slices of the whole widened transcript, never of
/// the resident tail window.
#[tokio::test(flavor = "current_thread")]
async fn load_earlier_messages_pages_a_paged_session_after_widening() {
    use std::path::PathBuf;
    use std::sync::Arc;

    use pir::agent::tool_execution::ToolRegistry;
    use pir::agent_session::{AgentSession, AgentSessionConfig};
    use pir::ai::provider::ProviderRegistry;
    use pir::ai::types::*;
    use pir::coding_agent::session_resolve::open_session_tail_first;
    use pir::plugins::builtin::phone::session::{
        ForwardedCommand, HostReply, PhoneCommand, SNAPSHOT_MESSAGE_WINDOW,
    };
    use pir::session_manager::SessionManager;

    const TURNS: usize = 140;
    const PAYLOAD: usize = 16 * 1024;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pir-phone-earlier-paged-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn user_message(text: String) -> Message {
        Message::User(UserMessage {
            role: UserRole::User,
            content: vec![ContentBlock::Text(TextContent {
                text,
                text_signature: None,
            })],
            tools_added: None,
            tools_removed: None,
            timestamp: 0,
            sections: None,
        })
    }

    fn fake_model() -> Model {
        Model {
            id: "fake-model".into(),
            name: "Fake model".into(),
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

    async fn load_earlier(
        session: &Arc<AgentSession>,
        before: Option<usize>,
        count: Option<usize>,
    ) -> serde_json::Value {
        let reply: HostReply = Arc::clone(session)
            .phone_dispatch_command(ForwardedCommand {
                command: PhoneCommand::LoadEarlierMessages { before, count },
                raw: json!({ "type": "load-earlier-messages", "before": before, "count": count }),
                request_id: None,
                client_id: 0,
                active_session_id: None,
            })
            .await
            .expect("load-earlier-messages");
        assert_eq!(reply.broadcast.len(), 1, "{:?}", reply.broadcast);
        reply.broadcast[0].clone()
    }

    let dir = temp_dir("page");
    let mut manager = SessionManager::create("C:\\repo", &dir).expect("create session");
    let path = manager.path().to_path_buf();
    for index in 0..TURNS {
        // Unique leading text + padding so the file clears the 512 KiB page cap.
        let text = format!("turn {index:04} {}", "x".repeat(PAYLOAD));
        manager
            .append_message(user_message(text))
            .expect("append turn");
    }
    drop(manager);

    let paged = open_session_tail_first(&path).expect("tail-first open");
    assert!(
        paged.is_paged(),
        "the fixture must really page (file over the tail cap)"
    );
    let session = Arc::new(AgentSession::new_with_agent_dir(
        AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(ProviderRegistry::default()),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session: Some(paged),
            compaction: None,
            max_turns: 4,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        },
        dir.join("agent"),
    ));

    // Default `before`: the page request widens the manager and ends one
    // snapshot window before the newest message.
    let default_page = load_earlier(&session, None, None).await;
    let full = session.transcript_json().await;
    let total = full.len();
    assert_eq!(
        total, TURNS,
        "the page request must widen the paged session to the whole transcript"
    );
    let end = total.saturating_sub(SNAPSHOT_MESSAGE_WINDOW);
    let start = end.saturating_sub(SNAPSHOT_MESSAGE_WINDOW);
    assert_eq!(default_page["totalMessageCount"], json!(total));
    assert_eq!(default_page["startIndex"], json!(start));
    assert_eq!(default_page["endIndex"], json!(end));
    assert_eq!(default_page["hasMore"], json!(true));
    assert_eq!(
        default_page["messages"].as_array().map(Vec::as_slice),
        Some(&full[start..end]),
        "the default page must be the widened transcript slice"
    );

    // An explicit prefix page: `before = 60`, the default count.
    let prefix = load_earlier(&session, Some(60), None).await;
    assert_eq!(prefix["totalMessageCount"], json!(total));
    assert_eq!(prefix["startIndex"], json!(0));
    assert_eq!(prefix["endIndex"], json!(60));
    assert_eq!(prefix["hasMore"], json!(false));
    assert_eq!(
        prefix["messages"].as_array().map(Vec::as_slice),
        Some(&full[0..60]),
        "the prefix page must be the widened transcript's first messages"
    );
    let first_text = prefix["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        first_text.starts_with("turn 0000 "),
        "the prefix page must start at the first turn: {first_text}"
    );

    // A last page anchored at the total.
    let last = load_earlier(&session, Some(total), None).await;
    assert_eq!(last["startIndex"], json!(total - 60));
    assert_eq!(last["endIndex"], json!(total));
    assert_eq!(
        last["messages"].as_array().map(Vec::as_slice),
        Some(&full[total - 60..total])
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phone page builder P3: a FAILED widen of a tail-first (paged) manager must
/// still answer `load-earlier-messages`, from the RESIDENT window and with the
/// windowed walk — exactly what `transcript_json` does on a failed widen
/// (PIR-BIN-103). The request returns a normal `earlier-messages` event whose
/// `total`/`start`/`end` describe the windowed projection (never the whole
/// file), and it must not panic.
///
/// The failure is injected by MOVING the session file away and placing a
/// DIRECTORY at its path, so the full re-read errors. Simply deleting the file
/// is NOT a widen failure today: `load_entries_from_file` treats a missing
/// path as an EMPTY session, so `widen_to_full` "succeeds" by replacing the
/// resident window with a fresh empty header (reported as a finding, not
/// pinned as desired behavior).
#[tokio::test(flavor = "current_thread")]
async fn load_earlier_messages_serves_the_windowed_page_when_widening_fails() {
    use pir::coding_agent::session_resolve::open_session_tail_first;
    use pir::plugins::builtin::phone::session::SNAPSHOT_MESSAGE_WINDOW;

    const TURNS: usize = 160;
    // 4 KiB per turn: the file (~700 KiB) clears the 512 KiB page cap while
    // the resident tail (~120 entries) still exceeds one snapshot window, so
    // the default page has a non-empty interval to assert on.
    const PAYLOAD: usize = 4 * 1024;

    let dir = page_test_temp_dir("widen-failure");
    let mut manager = SessionManager::create("C:\\repo", &dir).expect("create session");
    let path = manager.path().to_path_buf();
    for index in 0..TURNS {
        let text = format!("turn {index:04} {}", "x".repeat(PAYLOAD));
        manager
            .append_message(page_test_user_message(text))
            .expect("append turn");
    }
    drop(manager);

    // Independent oracle for the windowed projection: one more tail-first open
    // over the intact file, walked with the windowed (bridge OFF) rule.
    let oracle = open_session_tail_first(&path).expect("tail-first open");
    assert!(
        oracle.is_paged(),
        "the fixture must really page (file over the tail cap)"
    );
    let windowed = pir::session_manager::projection::build_session_context_json(
        oracle.resident_entries(),
        oracle.leaf_id(),
        false,
    );
    let window_total = windowed.len();
    assert!(
        window_total > SNAPSHOT_MESSAGE_WINDOW,
        "the resident window must exceed the snapshot window so the default page \
         is non-empty: {window_total}"
    );
    assert!(
        window_total < TURNS,
        "the window must hold only part of the file: {window_total}"
    );
    drop(oracle);

    let paged = open_session_tail_first(&path).expect("tail-first open");
    assert!(paged.is_paged());
    let session = Arc::new(AgentSession::new_with_agent_dir(
        page_test_config(Some(paged)),
        dir.join("agent"),
    ));

    // Break every full re-read: the path now names a directory, not the file.
    let moved = dir.join("moved-session.jsonl");
    std::fs::rename(&path, &moved).expect("move the session file away");
    std::fs::create_dir(&path).expect("placeholder directory at the session path");
    assert!(std::fs::metadata(&path)
        .map(|meta| meta.is_dir())
        .unwrap_or(false));

    // The default page (`before: None`, small count) must answer from the
    // resident window instead of erroring or panicking.
    let page = page_test_load_earlier(&session, None, Some(3)).await;
    assert!(
        session.older_transcript_cursor().await.is_some(),
        "the widen must have FAILED (a successful one clears the paged window)"
    );
    let end = window_total.saturating_sub(SNAPSHOT_MESSAGE_WINDOW);
    let start = end.saturating_sub(3);
    assert_eq!(
        page["totalMessageCount"],
        json!(window_total),
        "a failed widen must report the RESIDENT window total, not the whole file"
    );
    assert_eq!(page["startIndex"], json!(start));
    assert_eq!(page["endIndex"], json!(end));
    assert_eq!(page["hasMore"], json!(start > 0));
    assert_eq!(
        page["messages"].as_array().map(Vec::as_slice),
        Some(&windowed[start..end]),
        "the failed widen must serve the windowed projection's slice"
    );

    // A page anchored at the window end is the newest resident slice.
    let tail_page = page_test_load_earlier(&session, Some(window_total), Some(2)).await;
    assert_eq!(tail_page["totalMessageCount"], json!(window_total));
    assert_eq!(tail_page["startIndex"], json!(window_total - 2));
    assert_eq!(tail_page["endIndex"], json!(window_total));
    assert_eq!(tail_page["hasMore"], json!(true));
    assert_eq!(
        tail_page["messages"].as_array().map(Vec::as_slice),
        Some(&windowed[window_total - 2..window_total])
    );

    // Every other whole-history reader follows the same failed-widen rule.
    let full = session.transcript_json().await;
    assert_eq!(
        full, windowed,
        "a failed widen must keep transcript_json on the windowed walk (PIR-BIN-103)"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phone page builder P3: a live-trimmed session with the PIR-SDK-024
/// compaction anchor. The newest compaction checkpoint stays RESIDENT although
/// its line lies in the skipped prefix, so the windowed projection starts at
/// the checkpoint. `load-earlier-messages` widens before it pages, so its
/// `total`/`start`/`end` must be the WHOLE widened transcript's index space and
/// every page must be the matching `transcript_json()` slice — including the
/// page that ends inside the compaction entry (checkpoint + summary).
#[tokio::test(flavor = "current_thread")]
async fn load_earlier_messages_pages_a_live_trimmed_session_with_compaction_anchor() {
    use pir::plugins::builtin::phone::session::{
        EARLIER_MESSAGE_PAGE_MAX, SNAPSHOT_MESSAGE_WINDOW,
    };

    const PRE: usize = 30;
    const POST: usize = 100;
    const TAIL_ENTRIES: usize = 8;

    let dir = page_test_temp_dir("anchor-page");
    let mut manager = SessionManager::create("C:\\repo", &dir).expect("create session");
    manager
        .append_message(page_test_system_message("base prompt"))
        .expect("append system prompt");
    let first_kept = manager
        .append_message(page_test_user_message("pre turn 0000".to_owned()))
        .expect("append first pre turn");
    for index in 1..PRE {
        manager
            .append_message(page_test_user_message(format!("pre turn {index:04}")))
            .expect("append pre turn");
    }
    // The kept range starts at the FIRST pre turn, so the whole pre block stays
    // in the widened projection; the compaction still replays the system
    // prompt, making it contribute TWO messages (checkpoint + summary).
    manager
        .append_compaction("anchor compacted summary", Some(&first_kept), 10, None)
        .expect("append compaction");
    for index in 0..POST {
        manager
            .append_message(page_test_user_message(format!("post turn {index:04}")))
            .expect("append post turn");
    }

    // Live-tail trim to the newest 8 entries: the compaction's line is in the
    // skipped prefix, so it is carried as the PIR-SDK-024 resident ANCHOR.
    manager.enable_live_tail_trim(1, TAIL_ENTRIES);
    assert!(
        manager
            .trim_resident_tail(usize::MAX, TAIL_ENTRIES)
            .expect("trim"),
        "the trim must fire"
    );
    assert!(manager.is_paged(), "the trimmed manager must be paged");
    assert!(manager.is_live_trimmed(), "the window must be live-trimmed");
    assert_eq!(
        manager.resident_entries().len(),
        1 + 1 + TAIL_ENTRIES,
        "resident list = header + pinned compaction anchor + the tail window"
    );
    assert!(
        manager
            .resident_entries()
            .iter()
            .any(|entry| matches!(entry.as_ref(), FileEntry::Compaction(_))),
        "the compaction must stay resident as the PIR-SDK-024 anchor"
    );

    // Oracle for the WINDOWED projection: the anchor is the path root and the
    // tail window follows it (checkpoint + summary + 8 turns).
    let windowed = pir::session_manager::projection::build_session_context_json(
        manager.resident_entries(),
        manager.leaf_id(),
        false,
    );
    assert_eq!(
        windowed.len(),
        2 + TAIL_ENTRIES,
        "the anchor contributes its two messages before the tail window"
    );
    assert_eq!(windowed[0]["role"], json!("system"), "{}", windowed[0]);
    assert!(
        windowed[1].to_string().contains("anchor compacted summary"),
        "the anchor summary must lead the windowed projection: {}",
        windowed[1]
    );

    let session = Arc::new(AgentSession::new_with_agent_dir(
        page_test_config(Some(manager)),
        dir.join("agent"),
    ));

    // The page request itself widens: `before: None` answers the widened
    // transcript's default page, not the anchored window above.
    let default_page = page_test_load_earlier(&session, None, None).await;
    assert!(
        session.older_transcript_cursor().await.is_none(),
        "the page request must widen the live-trimmed manager"
    );
    let full = session.transcript_json().await;
    let total = full.len();
    assert_eq!(
        total,
        2 + PRE + POST,
        "the widened transcript is the compaction run plus every kept turn"
    );
    assert_eq!(full[0]["role"], json!("system"), "{}", full[0]);
    assert!(
        full[1].to_string().contains("anchor compacted summary"),
        "{}",
        full[1]
    );
    assert!(full[2].to_string().contains("pre turn 0000"), "{}", full[2]);
    assert!(
        full[total - 1]
            .to_string()
            .contains(&format!("post turn {:04}", POST - 1)),
        "{}",
        full[total - 1]
    );
    assert!(
        windowed.len() < total,
        "the fixture must distinguish the anchored window ({}) from the widened total ({total})",
        windowed.len()
    );
    assert_eq!(
        default_page["totalMessageCount"],
        json!(total),
        "the page must report the widened transcript total, not the anchored window"
    );

    let cases: [(Option<usize>, Option<usize>); 6] = [
        (None, None),
        (None, Some(5)),
        // Inside the compaction entry: only the framed summary.
        (Some(2), Some(2)),
        (Some(2), Some(1)),
        (Some(total), None),
        (Some(total + 40), Some(7)),
    ];
    for (before, count) in cases {
        let event = if before.is_none() && count.is_none() {
            default_page.clone()
        } else {
            page_test_load_earlier(&session, before, count).await
        };
        let count = count
            .unwrap_or(SNAPSHOT_MESSAGE_WINDOW)
            .clamp(1, EARLIER_MESSAGE_PAGE_MAX);
        let end = before
            .map(|before| before.min(total))
            .unwrap_or_else(|| total.saturating_sub(SNAPSHOT_MESSAGE_WINDOW));
        let start = end.saturating_sub(count);
        let label = format!("before {before:?} count {count}");
        assert_eq!(event["totalMessageCount"], json!(total), "{label}");
        assert_eq!(event["startIndex"], json!(start), "{label}");
        assert_eq!(event["endIndex"], json!(end), "{label}");
        assert_eq!(event["hasMore"], json!(start > 0), "{label}");
        assert_eq!(
            event["messages"].as_array().map(Vec::as_slice),
            Some(&full[start..end]),
            "the page must be the widened transcript slice ({label})"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ephemeral (`--no-session`) `load-earlier-messages`, beyond the existing
/// `Some(before)` case: `before: None` is the DEFAULT tail page one snapshot
/// window before the newest message (`PageEnd::FromTail`), the small `count`
/// still caps it, an explicit `Before(0)` is the empty prefix, and an empty
/// in-memory history answers the empty page at index 0.
#[tokio::test(flavor = "current_thread")]
async fn ephemeral_load_earlier_default_tail_and_empty_history() {
    use pir::plugins::builtin::phone::session::SNAPSHOT_MESSAGE_WINDOW;

    const HISTORY: usize = 70;

    let dir = page_test_temp_dir("ephemeral-default");
    let ephemeral = Arc::new(AgentSession::new_with_agent_dir(
        page_test_config(None),
        dir.join("agent"),
    ));
    ephemeral.seed_ephemeral_history_for_test(
        (0..HISTORY)
            .map(|index| page_test_user_message(format!("ephemeral {index:03}")))
            .collect(),
    );
    let history = ephemeral.transcript_json().await;
    assert_eq!(history.len(), HISTORY);

    // `before: None` -> FromTail(SNAPSHOT_MESSAGE_WINDOW): the messages the
    // client does not hold yet, still in the same absolute index space.
    let page = page_test_load_earlier(&ephemeral, None, None).await;
    let end = HISTORY - SNAPSHOT_MESSAGE_WINDOW;
    assert_eq!(page["totalMessageCount"], json!(HISTORY));
    assert_eq!(page["startIndex"], json!(0));
    assert_eq!(page["endIndex"], json!(end));
    assert_eq!(page["hasMore"], json!(false));
    assert_eq!(
        page["messages"].as_array().map(Vec::as_slice),
        Some(&history[0..end]),
        "the default page must be the pre-window slice of the history"
    );

    // The count still caps the default tail page.
    let small = page_test_load_earlier(&ephemeral, None, Some(4)).await;
    assert_eq!(small["totalMessageCount"], json!(HISTORY));
    assert_eq!(small["startIndex"], json!(end - 4));
    assert_eq!(small["endIndex"], json!(end));
    assert_eq!(small["hasMore"], json!(true));
    assert_eq!(
        small["messages"].as_array().map(Vec::as_slice),
        Some(&history[end - 4..end])
    );

    // An explicit empty prefix (`Before(0)`).
    let prefix = page_test_load_earlier(&ephemeral, Some(0), Some(4)).await;
    assert_eq!(prefix["totalMessageCount"], json!(HISTORY));
    assert_eq!(prefix["startIndex"], json!(0));
    assert_eq!(prefix["endIndex"], json!(0));
    assert_eq!(prefix["hasMore"], json!(false));
    assert_eq!(prefix["messages"], json!([]));

    // An empty in-memory history: every anchor is the empty page at index 0.
    let empty = Arc::new(AgentSession::new_with_agent_dir(
        page_test_config(None),
        dir.join("agent-empty"),
    ));
    assert!(empty.transcript_json().await.is_empty());
    for (before, count) in [(None, None), (None, Some(4)), (Some(3), Some(2))] {
        let page = page_test_load_earlier(&empty, before, count).await;
        assert_eq!(
            page["messages"],
            json!([]),
            "before {before:?} count {count:?}"
        );
        assert_eq!(
            page["startIndex"],
            json!(0),
            "before {before:?} count {count:?}"
        );
        assert_eq!(
            page["endIndex"],
            json!(0),
            "before {before:?} count {count:?}"
        );
        assert_eq!(
            page["hasMore"],
            json!(false),
            "before {before:?} count {count:?}"
        );
        assert_eq!(
            page["totalMessageCount"],
            json!(0),
            "before {before:?} count {count:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// An EMPTY persisted session answers one `load-earlier-messages` dispatch
/// with the empty page: no messages, `start == end == 0`, `hasMore: false`,
/// `totalMessageCount: 0` — never a panic and never a phantom one-message page
/// (`limit.max(1)` must stay bounded by the empty index space).
#[tokio::test(flavor = "current_thread")]
async fn empty_session_load_earlier_returns_the_empty_page() {
    let dir = page_test_temp_dir("empty-session");
    let manager = SessionManager::create("C:\\repo", &dir).expect("create empty session");
    let session = Arc::new(AgentSession::new_with_agent_dir(
        page_test_config(Some(manager)),
        dir.join("agent"),
    ));
    assert!(session.transcript_json().await.is_empty());
    assert_eq!(session.message_count().await, 0);

    for (before, count) in [(None, None), (Some(0), Some(4)), (Some(7), Some(200))] {
        let page = page_test_load_earlier(&session, before, count).await;
        assert_eq!(
            page["messages"],
            json!([]),
            "before {before:?} count {count:?}"
        );
        assert_eq!(
            page["startIndex"],
            json!(0),
            "before {before:?} count {count:?}"
        );
        assert_eq!(
            page["endIndex"],
            json!(0),
            "before {before:?} count {count:?}"
        );
        assert_eq!(
            page["hasMore"],
            json!(false),
            "before {before:?} count {count:?}"
        );
        assert_eq!(
            page["totalMessageCount"],
            json!(0),
            "before {before:?} count {count:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// The session-start reader behind the TUI tab title (audit P2):
/// `AgentSession::first_user_text` must answer the SESSION's first user prompt
/// on every storage shape the attach titles from, WITHOUT widening a paged
/// manager and without materializing the transcript:
///
/// - paged: the skipped prefix is streamed, so the session's first prompt
///   (which lives outside the resident window) wins over the window's first
///   user message;
/// - paged with no user text in the prefix: the resident branch path answers;
/// - non-paged: the first NON-EMPTY user message (unchanged behaviour);
/// - ephemeral (`--no-session`): the in-memory history answers.
#[tokio::test(flavor = "current_thread")]
async fn first_user_text_reads_the_session_start_without_widening() {
    use pir::coding_agent::session_resolve::open_session_tail_first;

    const PADDING: usize = 16 * 1024;
    const RESIDENT_TURNS: usize = 140;

    fn first_user_of(messages: &[Message]) -> Option<String> {
        messages.iter().find_map(|message| match message {
            Message::User(user) => user.content.iter().find_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            }),
            _ => None,
        })
    }

    // --- paged: the first prompt sits in the skipped prefix ---------------
    let dir = page_test_temp_dir("first-user-paged");
    let mut manager = SessionManager::create("C:\\repo", &dir).expect("create session");
    let path = manager.path().to_path_buf();
    let mut first_prompt = String::from("prefix first prompt marker\n");
    first_prompt.push_str(&"p".repeat(PADDING));
    manager
        .append_message(page_test_user_message(first_prompt.clone()))
        .expect("append first prompt");
    for index in 0..RESIDENT_TURNS {
        manager
            .append_message(page_test_user_message(format!(
                "resident {index} {}",
                "r".repeat(PADDING)
            )))
            .expect("append resident turn");
    }
    drop(manager);

    let paged = open_session_tail_first(&path).expect("tail-first open");
    assert!(paged.is_paged(), "fixture must page");
    let session =
        AgentSession::new_with_agent_dir(page_test_config(Some(paged)), dir.join("agent"));
    // The replay window's first user message is NOT the session's first prompt
    // — the shape the audited title bug read.
    let resident_first = first_user_of(&session.transcript_resident().await)
        .expect("the resident window holds user turns");
    assert!(
        !resident_first.starts_with("prefix first prompt marker"),
        "the fixture must place a different prompt at the window's head: {resident_first}"
    );
    assert_eq!(
        session.first_user_text().await.as_deref(),
        Some(first_prompt.as_str()),
        "a paged session reads its first prompt from the skipped prefix"
    );
    assert!(
        session
            .with_session_manager(|manager| manager.is_paged())
            .await
            .expect("session manager"),
        "first_user_text must not widen the paged manager"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // --- paged, no user text in the prefix: the resident branch answers ---
    let dir = page_test_temp_dir("first-user-prefix-system");
    let mut manager = SessionManager::create("C:\\repo", &dir).expect("create session");
    let path = manager.path().to_path_buf();
    // The prefix is bookkeeping only (system records carry no user text), and
    // the tail window still holds every user turn.
    for index in 0..60 {
        manager
            .append_message(page_test_system_message(&format!(
                "system {index} {}",
                "s".repeat(PADDING)
            )))
            .expect("append system");
    }
    for index in 0..8 {
        manager
            .append_message(page_test_user_message(format!("resident user {index}")))
            .expect("append user");
    }
    drop(manager);

    let paged = open_session_tail_first(&path).expect("tail-first open");
    assert!(paged.is_paged(), "fixture must page");
    let session =
        AgentSession::new_with_agent_dir(page_test_config(Some(paged)), dir.join("agent"));
    assert!(
        !session.transcript_resident().await.is_empty(),
        "the user turns must stay resident"
    );
    assert_eq!(
        session.first_user_text().await.as_deref(),
        Some("resident user 0"),
        "a prefix with no user text falls back to the resident branch path"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // --- non-paged: the first NON-EMPTY user message (unchanged) ----------
    let dir = page_test_temp_dir("first-user-plain");
    let mut manager = SessionManager::create("C:\\repo", &dir).expect("create session");
    let path = manager.path().to_path_buf();
    manager
        .append_message(page_test_user_message("   \n ".to_owned()))
        .expect("append blank prompt");
    manager
        .append_message(page_test_user_message("plain first prompt".to_owned()))
        .expect("append first prompt");
    drop(manager);
    let opened = SessionManager::open(&path).expect("full open");
    assert!(!opened.is_paged());
    let session =
        AgentSession::new_with_agent_dir(page_test_config(Some(opened)), dir.join("agent"));
    assert_eq!(
        session.first_user_text().await.as_deref(),
        Some("plain first prompt"),
        "a non-paged session keeps its first non-empty user message"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // --- ephemeral: the in-memory history answers -------------------------
    let dir = page_test_temp_dir("first-user-ephemeral");
    let session = AgentSession::new_with_agent_dir(page_test_config(None), dir.join("agent"));
    session.seed_ephemeral_history_for_test(vec![
        page_test_system_message("system prompt"),
        page_test_user_message("ephemeral first prompt".to_owned()),
        page_test_user_message("later prompt".to_owned()),
    ]);
    assert_eq!(
        session.first_user_text().await.as_deref(),
        Some("ephemeral first prompt"),
        "an ephemeral session reads its history snapshot"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
