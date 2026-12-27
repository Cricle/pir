//! Unit-level phone session helpers: bounded line reading, client command
//! parsing, and host-event windowing/truncation.
//!
//! Moved out of `src/plugins/builtin/phone/session.rs` (all tests live under
//! `tests/`). The helpers are exposed as `#[doc(hidden)]` seams.

use serde_json::json;
use tokio::io::BufReader;

use pir::plugins::builtin::phone::session::{
    map_host_event, parse_client_message, read_bounded_line, BridgeConfig, MappedEvent,
    PhoneCommand,
};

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
        // Unique leading text + padding so the file clears the 1 MiB page cap.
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
