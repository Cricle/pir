//! Tests for the upstream-interoperable session manager (pi JSONL v3).
//!
//! Covers: golden record serialization (exact upstream line shapes), the
//! lazy file-creation rule, projection semantics (context edits, newest
//! compaction only), self-retaining compactions + branch copy semantics,
//! directory layout, and listing (old-format files are skipped).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pir::agent_session::{AgentSession, AgentSessionConfig};
use pir::ai::provider::ProviderRegistry;
use pir::ai::types::{
    AssistantMessage, ContentBlock, Message, Model, ModelCost, ModelCostRates, StopReason,
    TextContent, ThinkingLevel, ToolCall, ToolResultMessage, ToolResultRole, Usage, UserMessage,
    UserRole,
};
use pir::session_manager::{
    AppendFailure, BranchSummaryEntry, CompactionEntry, ContextEditEntry, ContextEditReplacement,
    FileEntry, LabelEntry, MessageEntry, SessionHeader, SessionInfoEntry, SessionManager,
    SessionSummary, StoredMessage, StoredSystemMessage, UsageEntry, CURRENT_SESSION_VERSION,
};

fn temp_dir(name: &str) -> PathBuf {
    let dir = crate::common::unique_temp_path(&format!("session-manager-{name}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn missing_session_cwd_issue_matches_upstream_shape() {
    let dir = temp_dir("missing-cwd");
    let missing = dir.join("gone-project");
    let mut session = SessionManager::create(missing.to_string_lossy().as_ref(), &dir).unwrap();
    session.append_message(user_message("hello")).unwrap();

    let issue = session
        .missing_session_cwd()
        .expect("a deleted stored cwd must be reported");
    assert_eq!(issue.session_cwd, missing.to_string_lossy());
    assert_eq!(issue.session_file.as_path(), session.path());
    let text = issue.error_message("C:/current");
    assert!(
        text.contains("Stored session working directory does not exist"),
        "{text}"
    );
    assert!(text.contains("Session file:"), "{text}");
    assert!(
        text.contains("Current working directory: C:/current"),
        "{text}"
    );

    // A cwd that still exists is not an issue.
    let present = SessionManager::create(dir.to_string_lossy().as_ref(), &dir).unwrap();
    assert!(present.missing_session_cwd().is_none());
}

fn user_message(text: &str) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: vec![ContentBlock::Text(TextContent {
            text: text.into(),
            text_signature: None,
        })],
        tools_added: None,
        tools_removed: None,
        timestamp: pir::ai::util::now_ms(),
        sections: None,
    })
}

fn assistant_message(text: &str, stop_reason: StopReason) -> Message {
    Message::Assistant(AssistantMessage {
        content: vec![ContentBlock::Text(TextContent {
            text: text.into(),
            text_signature: None,
        })],
        stop_reason,
        timestamp: pir::ai::util::now_ms(),
        ..Default::default()
    })
}

fn text_of(message: &Message) -> String {
    match message {
        Message::User(inner) => match inner.content.first() {
            Some(ContentBlock::Text(text)) => text.text.clone(),
            _ => String::new(),
        },
        Message::Assistant(inner) => match inner.content.first() {
            Some(ContentBlock::Text(text)) => text.text.clone(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

fn lines_of(path: &std::path::Path) -> Vec<serde_json::Value> {
    let content = std::fs::read_to_string(path).unwrap();
    content
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

// ---------------------------------------------------------------------------
// Golden serialization: upstream record shapes
// ---------------------------------------------------------------------------

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "resolves a Windows drive path relative to cwd on POSIX (Path::is_absolute is false there), so the recorded cwd differs"
)]
fn golden_record_serialization_matches_upstream_shapes() {
    let dir = temp_dir("golden");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();

    let user_id = session.append_message(user_message("hello")).unwrap();
    let assistant_id = session
        .append_message(assistant_message("hi", StopReason::Stop))
        .unwrap();
    session.append_thinking_level_change("medium").unwrap();
    session
        .append_model_change("anthropic", "claude-sonnet-4-5")
        .unwrap();
    session
        .append_usage(
            "cache_warm",
            "anthropic",
            "claude-sonnet-4-5",
            Usage {
                input: 3,
                output: 4,
                cache_read: 5,
                cache_write: 0,
                total_tokens: 12,
                ..Usage::default()
            },
            Some("warmed"),
        )
        .unwrap();
    let compaction_id = session
        .append_compaction("summary so far", Some(&user_id), 1234, None)
        .unwrap();
    session
        .append_custom_entry("my_data", Some(serde_json::json!({"foo": "bar"})))
        .unwrap();
    session.set_session_name(Some("demo")).unwrap();
    session.set_label(&user_id, Some("start")).unwrap();
    session
        .append_context_edit(&user_id, Some(serde_json::json!("edited prompt")))
        .unwrap();

    let lines = lines_of(session.path());
    // Line 1: header.
    let header = &lines[0];
    assert_eq!(header["type"], "session");
    assert_eq!(header["version"], CURRENT_SESSION_VERSION);
    assert_eq!(header["id"], session.id());
    assert_eq!(header["cwd"], "C:\\repo");
    assert!(header["timestamp"].as_str().unwrap().ends_with('Z'));
    assert!(header.get("parentSession").is_none());

    // Message entry: {type, id, parentId, timestamp, message}.
    let user_entry = &lines[1];
    assert_eq!(user_entry["type"], "message");
    assert_eq!(user_entry["id"], user_id.as_str());
    assert!(user_entry["parentId"].is_null());
    assert_eq!(user_entry["message"]["role"], "user");
    assert_eq!(user_entry["message"]["content"][0]["type"], "text");
    assert_eq!(user_entry["message"]["content"][0]["text"], "hello");

    let assistant_entry = &lines[2];
    assert_eq!(assistant_entry["id"], assistant_id.as_str());
    assert_eq!(assistant_entry["parentId"], user_id.as_str());
    assert_eq!(assistant_entry["message"]["role"], "assistant");
    assert_eq!(assistant_entry["message"]["stopReason"], "stop");

    // thinking_level_change / model_change.
    assert_eq!(lines[3]["type"], "thinking_level_change");
    assert_eq!(lines[3]["thinkingLevel"], "medium");
    assert_eq!(lines[4]["type"], "model_change");
    assert_eq!(lines[4]["provider"], "anthropic");
    assert_eq!(lines[4]["modelId"], "claude-sonnet-4-5");

    // usage entry: kind/provider/model/usage/note (camelCase usage fields).
    let usage_entry = &lines[5];
    assert_eq!(usage_entry["type"], "usage");
    assert_eq!(usage_entry["kind"], "cache_warm");
    assert_eq!(usage_entry["provider"], "anthropic");
    assert_eq!(usage_entry["model"], "claude-sonnet-4-5");
    assert_eq!(usage_entry["usage"]["input"], 3);
    assert_eq!(usage_entry["usage"]["cacheRead"], 5);
    assert_eq!(usage_entry["usage"]["totalTokens"], 12);
    assert_eq!(usage_entry["note"], "warmed");

    // compaction entry: firstKeptEntryId always a string; `details`/`usage`
    // stay optional, while `fromHook` is always present on a row this project
    // writes — pi passes the resolved `fromExtension` boolean at both
    // `appendCompaction` call sites (agent-session.ts:2911/3237) and its own
    // files carry the explicit `false` (fixture
    // `.play/evidence/s10-session-crosscompat/sessions/CB-pi-compacted.jsonl`
    // rows 8/10).
    let compaction_entry = &lines[6];
    assert_eq!(compaction_entry["type"], "compaction");
    assert_eq!(compaction_entry["id"], compaction_id.as_str());
    assert_eq!(compaction_entry["summary"], "summary so far");
    assert_eq!(compaction_entry["firstKeptEntryId"], user_id.as_str());
    assert_eq!(compaction_entry["tokensBefore"], 1234);
    assert!(compaction_entry.get("details").is_none());
    assert!(compaction_entry.get("usage").is_none());
    assert_eq!(compaction_entry["fromHook"], serde_json::json!(false));
    assert!(compaction_entry.get("systemMessage").is_none());

    // custom entry: customType/data precede id/parentId/timestamp.
    let custom_entry = &lines[7];
    assert_eq!(custom_entry["type"], "custom");
    assert_eq!(custom_entry["customType"], "my_data");
    assert_eq!(custom_entry["data"]["foo"], "bar");

    // session_info entry.
    assert_eq!(lines[8]["type"], "session_info");
    assert_eq!(lines[8]["name"], "demo");

    // label entry.
    assert_eq!(lines[9]["type"], "label");
    assert_eq!(lines[9]["targetId"], user_id.as_str());
    assert_eq!(lines[9]["label"], "start");

    // context_edit entry: replacement {content} (string normalized to a text
    // block for user targets? no 鈥?user keeps the string).
    let edit_entry = &lines[10];
    assert_eq!(edit_entry["type"], "context_edit");
    assert_eq!(edit_entry["targetId"], user_id.as_str());
    assert_eq!(edit_entry["replacement"]["content"], "edited prompt");

    // Entry ids are 8 hex chars (upstream generateId).
    for line in lines.iter().skip(1) {
        let id = line["id"].as_str().unwrap();
        assert_eq!(id.len(), 8, "id {id} is not 8 hex chars");
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn self_retaining_compaction_stores_its_own_id() {
    let dir = temp_dir("self-retain");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    session.append_message(user_message("hello")).unwrap();
    let compaction_id = session
        .append_compaction("only summary", None, 100, None)
        .unwrap();

    let lines = lines_of(session.path());
    let entry = lines.last().unwrap();
    assert_eq!(entry["type"], "compaction");
    assert_eq!(entry["id"], compaction_id.as_str());
    // null firstKeptEntryId 鈫?the entry's own id (self-retaining).
    assert_eq!(entry["firstKeptEntryId"], compaction_id.as_str());

    // Projection: the summary is the only context contribution; nothing is
    // retained from before.
    let context = session.build_context_entries().unwrap();
    assert_eq!(context.len(), 1);
    assert!(text_of(&context[0]).contains("only summary"));

    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// File-creation rule
// ---------------------------------------------------------------------------

#[test]
fn file_is_created_on_first_user_or_assistant_message() {
    let dir = temp_dir("file-rule");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let path = session.path().to_path_buf();

    // Setup entries alone stay in memory: no file yet.
    assert!(!path.exists());
    session.append_thinking_level_change("low").unwrap();
    session.append_model_change("anthropic", "claude").unwrap();
    session.append_custom_entry("note", None).unwrap();
    assert!(!path.exists(), "no file may exist before a conversation");

    // The first user message creates the file with ALL buffered entries.
    session
        .append_message(user_message("first prompt"))
        .unwrap();
    assert!(path.exists());
    let lines = lines_of(&path);
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0]["type"], "session");
    assert_eq!(lines[1]["type"], "thinking_level_change");
    assert_eq!(lines[2]["type"], "model_change");
    assert_eq!(lines[3]["type"], "custom");
    assert_eq!(lines[4]["type"], "message");
    assert_eq!(lines[4]["message"]["content"][0]["text"], "first prompt");

    // Aborting before any message leaves no file at all.
    let dir2 = temp_dir("file-rule-abort");
    let aborted = SessionManager::create("C:/repo", &dir2).unwrap();
    assert!(!aborted.path().exists());
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&dir2).unwrap();
}

// ---------------------------------------------------------------------------
// Round trip
// ---------------------------------------------------------------------------

#[test]
fn round_trip_create_append_reopen() {
    let dir = temp_dir("round-trip");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let user_id = session.append_message(user_message("hello")).unwrap();
    session
        .append_message(assistant_message("hi", StopReason::Stop))
        .unwrap();
    session.set_session_name(Some("demo")).unwrap();
    session.set_label(&user_id, Some("start")).unwrap();
    session
        .append_usage("cache_warm", "anthropic", "claude", Usage::default(), None)
        .unwrap();

    let reopened = SessionManager::open(session.path()).unwrap();
    assert_eq!(reopened.id(), session.id());
    assert_eq!(reopened.session_name().as_deref(), Some("demo"));
    assert_eq!(reopened.get_label(&user_id).as_deref(), Some("start"));
    let entries = reopened.entries();
    assert_eq!(entries.len(), 5);
    assert_eq!(entries[0].id(), Some(user_id.as_str()));
    assert_eq!(entries[1].parent_id(), Some(user_id.as_str()));
    // usage entries are kept (state entries, not context).
    assert!(matches!(entries[4], FileEntry::Usage(_)));

    // Messages survive the round trip.
    let context = reopened.build_context_entries().unwrap();
    let texts: Vec<String> = context.iter().map(text_of).collect();
    assert_eq!(texts, vec!["hello", "hi"]);

    // Reopening again stays stable.
    let again = SessionManager::open(session.path()).unwrap();
    assert_eq!(again.entries().len(), 5);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn torn_tail_is_repaired_and_non_sessions_are_rejected() {
    let dir = temp_dir("torn-tail");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    session.append_message(user_message("before")).unwrap();
    let path = session.path().to_path_buf();

    // Missing trailing newline is repaired on load (upstream behavior).
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{\"type\":\"message\",\"id\":\"deadbeef\"")
            .unwrap();
    }
    // The malformed final line is skipped, the file is repaired.
    let reopened = SessionManager::open(&path).unwrap();
    assert_eq!(reopened.entries().len(), 1);
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.ends_with('\n'));

    // A non-empty file that does not parse as a pi session fails without
    // being modified (upstream `_setSessionFile`).
    let v4_path = dir.join("legacy.jsonl");
    std::fs::write(
        &v4_path,
        "{\"v\":4,\"kind\":\"header\",\"id\":\"x\",\"storageVersion\":1,\"createdAt\":1,\"cwd\":\".\"}\n",
    )
    .unwrap();
    let error = SessionManager::open(&v4_path).unwrap_err();
    assert!(
        error.to_string().contains("not a valid pi session"),
        "unexpected error: {error}"
    );
    assert_eq!(
        std::fs::read_to_string(&v4_path).unwrap(),
        "{\"v\":4,\"kind\":\"header\",\"id\":\"x\",\"storageVersion\":1,\"createdAt\":1,\"cwd\":\".\"}\n",
        "the invalid file must not be modified"
    );

    // Empty file: initialized with a header.
    let empty_path = dir.join("empty.jsonl");
    std::fs::write(&empty_path, "").unwrap();
    let initialized = SessionManager::open(&empty_path).unwrap();
    assert_eq!(initialized.id().len(), 36);
    let header_line = std::fs::read_to_string(&empty_path).unwrap();
    let header: serde_json::Value = serde_json::from_str(header_line.trim()).unwrap();
    assert_eq!(header["type"], "session");
    assert_eq!(header["version"], CURRENT_SESSION_VERSION);
    drop(initialized);

    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// Projection: context edits and compaction
// ---------------------------------------------------------------------------

#[test]
fn context_edit_replaces_and_omits_targets() {
    let dir = temp_dir("context-edit");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let user_id = session
        .append_message(user_message("original question"))
        .unwrap();
    let tool_call_id = session
        .append_message(assistant_message("working", StopReason::ToolUse))
        .unwrap();
    session.append_message(user_message("follow up")).unwrap();

    // Replace the user message content.
    session
        .append_context_edit(&user_id, Some(serde_json::json!("redacted question")))
        .unwrap();
    let context = session.build_context_entries().unwrap();
    let texts: Vec<String> = context.iter().map(text_of).collect();
    assert_eq!(texts, vec!["redacted question", "working", "follow up"]);

    // Omit the tool-call assistant message entirely.
    session.append_context_edit(&tool_call_id, None).unwrap();
    let context = session.build_context_entries().unwrap();
    let texts: Vec<String> = context.iter().map(text_of).collect();
    assert_eq!(texts, vec!["redacted question", "follow up"]);

    // Assistant string replacements become text blocks (upstream rule).
    session
        .append_context_edit(&tool_call_id, Some(serde_json::json!("stand-in")))
        .unwrap();
    let context = session.build_context_entries().unwrap();
    assert_eq!(context.len(), 3);
    assert!(matches!(&context[1], Message::Assistant(a)
        if matches!(&a.content[..], [ContentBlock::Text(t)] if t.text == "stand-in")));

    // Editing an entry that is not on the active branch fails.
    let stray = session.append_message(user_message("stray")).unwrap();
    session.branch(&tool_call_id).unwrap();
    assert!(session.append_context_edit(&stray, None).is_err());
    assert!(session.append_context_edit("missing-id", None).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn compaction_projection_replays_summary_plus_kept_range() {
    let dir = temp_dir("projection");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    session.append_message(user_message("q1")).unwrap();
    session
        .append_message(assistant_message("a1", StopReason::Stop))
        .unwrap();
    let u2 = session.append_message(user_message("q2")).unwrap();
    session
        .append_message(assistant_message("a2", StopReason::Stop))
        .unwrap();
    // Keep from q2 onwards.
    session
        .append_compaction("earlier summarized", Some(&u2), 999, None)
        .unwrap();
    session.append_message(user_message("q3")).unwrap();

    let context = session.build_context_entries().unwrap();
    let texts: Vec<String> = context.iter().map(text_of).collect();
    // summary (framed like upstream) + kept (q2, a2) + after (q3).
    assert_eq!(texts.len(), 4);
    assert!(texts[0].contains("earlier summarized"), "{texts:?}");
    assert_eq!(
        &texts[1..],
        &["q2".to_owned(), "a2".to_owned(), "q3".to_owned()]
    );

    // A second compaction replaces the first (newest-compaction-only): its
    // own kept range is authoritative and older compactions contribute
    // nothing. Self-retaining (None) keeps only the summary + later entries.
    session
        .append_compaction("second summary", None, 100, None)
        .unwrap();
    session.append_message(user_message("q4")).unwrap();
    let context = session.build_context_entries().unwrap();
    let texts: Vec<String> = context.iter().map(text_of).collect();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[0].contains("second summary"));
    assert_eq!(texts[1], "q4");
}

#[test]
fn model_and_thinking_settings_are_tracked_from_the_branch() {
    let mut session = SessionManager::in_memory("C:\\repo", None).unwrap();
    session.append_thinking_level_change("high").unwrap();
    session
        .append_model_change("anthropic", "claude-opus-4-5")
        .unwrap();
    session.append_message(user_message("hi")).unwrap();
    let projection = session.build_session_projection().unwrap();
    assert_eq!(projection.thinking_level, "high");
    assert_eq!(
        projection.model,
        Some(("anthropic".to_owned(), "claude-opus-4-5".to_owned()))
    );
    // Assistant messages update the tracked model.
    session
        .append_message(assistant_message("hey", StopReason::Stop))
        .unwrap();
    let projection = session.build_session_projection().unwrap();
    assert_eq!(projection.model, Some((String::new(), String::new())));
}

#[test]
fn state_entries_contribute_no_context() {
    let dir = temp_dir("state-entries");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    session.append_message(user_message("hello")).unwrap();
    session.append_custom_entry("note", None).unwrap();
    session
        .append_usage("cache_warm", "anthropic", "claude", Usage::default(), None)
        .unwrap();
    let leaf = session.leaf_id().unwrap().to_owned();
    session.set_label(&leaf, Some("x")).unwrap();
    let context = session.build_context_entries().unwrap();
    assert_eq!(context.len(), 1);

    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// Branch / fork
// ---------------------------------------------------------------------------

#[test]
fn branch_moves_the_leaf_and_appends_form_a_new_child() {
    let dir = temp_dir("branch");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let root = session.append_message(user_message("root")).unwrap();
    let tail = session.append_message(user_message("tail")).unwrap();

    session.branch(&root).unwrap();
    let branched = session.append_message(user_message("branched")).unwrap();
    let context = session.build_context_entries().unwrap();
    let texts: Vec<String> = context.iter().map(text_of).collect();
    assert_eq!(texts, vec!["root", "branched"]);
    assert_eq!(session.leaf_id(), Some(branched.as_str()));

    // Unknown branch target fails.
    assert!(session.branch("missing-id").is_err());
    let _ = tail;

    // resetLeaf: the next append becomes a new root.
    session.reset_leaf();
    let new_root = session.append_message(user_message("new root")).unwrap();
    let entry = session.entry(&new_root).unwrap();
    assert!(entry.parent_id().is_none());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn branched_session_copies_path_and_preserves_self_retaining_compaction() {
    let dir = temp_dir("branched-file");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    session.append_message(user_message("dropped")).unwrap();
    let kept = session.append_message(user_message("kept")).unwrap();
    // A self-retaining compaction (firstKeptEntryId === own id).
    let compaction_id = session
        .append_compaction("checkpoint", None, 42, None)
        .unwrap();
    session.append_message(user_message("after")).unwrap();
    session.set_label(&kept, Some("keep-me")).unwrap();
    let previous_path = session.path().to_path_buf();

    // Branch at the compaction entry: the copied path is
    // root..compaction, so the self-retaining cut must survive the copy.
    let new_path = session
        .create_branched_session(&compaction_id)
        .unwrap()
        .unwrap();

    // New header with parentSession pointing at the source file.
    let lines = lines_of(&new_path);
    let header = &lines[0];
    assert_eq!(header["type"], "session");
    assert_eq!(header["version"], CURRENT_SESSION_VERSION);
    assert_eq!(
        header["parentSession"],
        previous_path.to_string_lossy().as_ref()
    );

    // The path contains kept..compaction..after, labels re-appended at the
    // end, and the compaction stays self-retaining.
    let entries: Vec<&serde_json::Value> = lines[1..].iter().collect();
    let compaction = entries
        .iter()
        .find(|entry| entry["type"] == "compaction")
        .unwrap();
    assert_eq!(compaction["id"], compaction_id.as_str());
    assert_eq!(compaction["firstKeptEntryId"], compaction_id.as_str());

    // The new manager replays the copied path.
    let branched = SessionManager::open(&new_path).unwrap();
    let context = branched.build_context_entries().unwrap();
    let texts: Vec<String> = context.iter().map(text_of).collect();
    // Self-retaining compaction replays ONLY its summary (nothing retained
    // before it, and nothing after it was copied).
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("checkpoint"));
    assert_eq!(branched.get_label(&kept).as_deref(), Some("keep-me"));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "resolves a Windows drive path relative to cwd on POSIX (Path::is_absolute is false there), so the recorded cwd differs"
)]
fn fork_from_source_copies_history_with_parent_session() {
    let dir = temp_dir("fork-src");
    let target_dir = temp_dir("fork-dst");
    let mut source = SessionManager::create("C:/repo", &dir).unwrap();
    source.append_message(user_message("one")).unwrap();
    source.append_message(user_message("two")).unwrap();

    let forked =
        SessionManager::fork_from_source(source.path(), "C:\\target-repo", &target_dir, None)
            .unwrap();
    assert_ne!(forked.id(), source.id());
    assert_eq!(
        forked.parent_session(),
        Some(source.path().to_string_lossy().as_ref())
    );
    assert_eq!(forked.cwd(), "C:\\target-repo");
    let context = forked.build_context_entries().unwrap();
    let texts: Vec<String> = context.iter().map(text_of).collect();
    assert_eq!(texts, vec!["one", "two"]);

    // Forks are appendable.
    let mut forked = forked;
    forked.append_message(user_message("three")).unwrap();

    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&target_dir).unwrap();
}

// ---------------------------------------------------------------------------
// Directory layout + listing
// ---------------------------------------------------------------------------

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "resolves a Windows drive path relative to cwd on POSIX (Path::is_absolute is false there), so the recorded cwd differs"
)]
fn session_directory_layout_matches_upstream_encoding() {
    // Upstream `getDefaultSessionDirPath`: `--` + resolved cwd with / \ :
    // replaced by '-' + `--`, under <agent-dir>/sessions.
    assert_eq!(
        pir::session_manager::encode_cwd_dir_name("C:\\Users\\x\\repo"),
        "--C--Users-x-repo--"
    );
    assert_eq!(
        pir::session_manager::encode_cwd_dir_name("/home/user/repo"),
        "--home-user-repo--"
    );
    let dir = pir::session_manager::default_session_dir_path("C:\\Users\\x\\repo");
    let encoded = dir.file_name().unwrap().to_str().unwrap();
    assert_eq!(encoded, "--C--Users-x-repo--");
    assert_eq!(
        dir.parent().unwrap().file_name().unwrap().to_str(),
        Some("sessions")
    );
}

#[test]
fn session_files_use_upstream_names() {
    let dir = temp_dir("file-name");
    let session = SessionManager::create("C:/repo", &dir).unwrap();
    let name = session.path().file_name().unwrap().to_str().unwrap();
    // <ISO with : and . replaced by ->_<session id>.jsonl
    let (stamp, rest) = name.split_once('_').unwrap();
    assert!(stamp.ends_with('Z') || stamp.contains('T'), "{stamp}");
    assert!(!stamp.contains(':') && !stamp.contains('.'));
    let (id, ext) = rest.split_once('.').unwrap();
    assert_eq!(ext, "jsonl");
    assert_eq!(id.len(), 36, "uuid v7 session id: {id}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "resolves a Windows drive path relative to cwd on POSIX (Path::is_absolute is false there), so the recorded cwd differs"
)]
fn list_sessions_walks_layout_and_skips_old_format_files() {
    let dir = temp_dir("listing");
    // Two upstream sessions for different cwds.
    let mut first = SessionManager::create("C:\\proj", &dir).unwrap();
    let first_id = first.id().to_owned();
    first.append_message(user_message("one")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let mut second = SessionManager::create("C:\\proj", &dir).unwrap();
    let second_id = second.id().to_owned();
    second.append_message(user_message("two")).unwrap();
    // A session for another cwd.
    let mut other = SessionManager::create("C:\\other", &dir).unwrap();
    other.append_message(user_message("other")).unwrap();
    // An old pir v4 file: must be skipped, not crash.
    std::fs::write(
        dir.join("legacy-v4.jsonl"),
        "{\"v\":4,\"kind\":\"header\",\"id\":\"legacy\",\"storageVersion\":1,\"createdAt\":1,\"cwd\":\"C:\\\\proj\"}\n",
    )
    .unwrap();
    // A garbage file: skipped.
    std::fs::write(dir.join("garbage.jsonl"), "not json at all\n").unwrap();
    // Non-jsonl files are ignored.
    std::fs::write(dir.join("notes.txt"), "ignore").unwrap();

    let all = SessionManager::list_sessions(&dir, None);
    let ids: Vec<&str> = all.iter().map(|summary| summary.id.as_str()).collect();
    assert_eq!(ids.len(), 3, "legacy/garbage files are skipped: {ids:?}");
    // Most recently modified first: `other` was appended last.
    assert_eq!(ids[0], other.id());
    assert_eq!(ids[2], first_id);

    let filtered = SessionManager::list_sessions(&dir, Some("C:\\proj"));
    assert_eq!(filtered.len(), 2);
    assert!(filtered.iter().all(|summary| summary.cwd == "C:\\proj"));

    // find_session_by_id matches exact header ids.
    assert_eq!(
        SessionManager::find_session_by_id(&dir, &first_id).unwrap(),
        first.path()
    );
    assert!(SessionManager::find_session_by_id(&dir, "missing").is_none());

    // continue_recent resumes the most recent matching session.
    let resumed = SessionManager::continue_recent(&dir, "C:\\proj").unwrap();
    assert_eq!(resumed.id(), second_id);

    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// Custom ids + usage/compaction typed access
// ---------------------------------------------------------------------------

#[test]
fn custom_session_ids_are_validated() {
    let dir = temp_dir("custom-id");
    let session = SessionManager::create_with_id("C:\\repo", &dir, "my-session.id").unwrap();
    assert_eq!(session.id(), "my-session.id");
    assert_eq!(session.header().unwrap().id, "my-session.id");
    assert!(SessionManager::create_with_id("C:\\repo", &dir, "bad id/").is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn typed_entry_accessors_read_back_what_was_written() {
    let dir = temp_dir("typed");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let user_id = session.append_message(user_message("hello")).unwrap();
    let compaction_id = session
        .append_compaction(
            "sum",
            Some(&user_id),
            10,
            Some(serde_json::json!({"readFiles": ["a"]})),
        )
        .unwrap();

    let reopened = SessionManager::open(session.path()).unwrap();
    match reopened.entry(&compaction_id).unwrap() {
        FileEntry::Compaction(CompactionEntry {
            summary,
            first_kept_entry_id,
            tokens_before,
            details,
            ..
        }) => {
            assert_eq!(summary, "sum");
            assert_eq!(first_kept_entry_id, &user_id);
            assert_eq!(*tokens_before, 10);
            assert_eq!(details.as_ref().unwrap()["readFiles"][0], "a");
        }
        other => panic!("expected compaction entry, got {other:?}"),
    }
    match reopened.entry(&user_id).unwrap() {
        FileEntry::Message(MessageEntry { message, .. }) => {
            assert!(text_of(&message.clone().into()).contains("hello"));
        }
        other => panic!("expected message entry, got {other:?}"),
    }

    // Unknown entry ids and duplicate compaction target validation.
    assert!(reopened.entry("ffffffff").is_none());

    // Label + session_info typed access (append order: label, then name).
    session.set_label(&user_id, Some("mark")).unwrap();
    session.set_session_name(Some("named")).unwrap();
    match reopened_settle(&session).as_slice() {
        [.., FileEntry::Label(LabelEntry {
            label, target_id, ..
        }), FileEntry::SessionInfo(SessionInfoEntry { name, .. })] => {
            assert_eq!(name.as_deref(), Some("named"));
            assert_eq!(label.as_deref(), Some("mark"));
            assert_eq!(target_id, &user_id);
        }
        other => panic!("unexpected tail entries: {other:?}"),
    }

    // Usage entries deserialize into UsageEntry.
    session
        .append_usage("cache_warm", "p", "m", Usage::default(), Some("n"))
        .unwrap();
    let reopened2 = SessionManager::open(session.path()).unwrap();
    assert!(matches!(
        reopened2.entries().last().unwrap(),
        FileEntry::Usage(UsageEntry { kind, note, .. })
            if kind == "cache_warm" && note.as_deref() == Some("n")
    ));

    std::fs::remove_dir_all(&dir).unwrap();
}

fn reopened_settle(session: &SessionManager) -> Vec<FileEntry> {
    SessionManager::open(session.path()).unwrap().entries()
}

// ---------------------------------------------------------------------------
// P1-3: v2 hookMessage migration + undeserializable-line preservation
// ---------------------------------------------------------------------------

fn write_v2_hook_session(path: &std::path::Path, extra_line: Option<&str>) {
    let mut content = String::from(
        "{\"type\":\"session\",\"version\":2,\"id\":\"11111111-2222-3333-4444-555555555555\",\
         \"timestamp\":\"2025-01-01T00:00:00.000Z\",\"cwd\":\"C:\\\\repo\"}\n",
    );
    content.push_str(
        "{\"type\":\"message\",\"id\":\"aa11bb22\",\"parentId\":null,\
         \"timestamp\":\"2025-01-01T00:00:01.000Z\",\
         \"message\":{\"role\":\"hookMessage\",\"content\":\"hook text\",\"timestamp\":1735689601000}}\n",
    );
    if let Some(line) = extra_line {
        content.push_str(line);
        if !line.ends_with('\n') {
            content.push('\n');
        }
    }
    std::fs::write(path, content).unwrap();
}

#[test]
fn v2_hook_message_migrates_to_custom_preserving_data() {
    let dir = temp_dir("hook-migrate");
    let path = dir.join("v2-hook.jsonl");
    write_v2_hook_session(&path, None);

    let mut reopened = SessionManager::open(&path).unwrap();
    let entries = reopened.entries();
    assert_eq!(entries.len(), 1);
    match &entries[0] {
        FileEntry::Message(MessageEntry { message, .. }) => {
            assert!(matches!(
                message,
                pir::session_manager::StoredMessage::Custom(_)
            ));
            assert_eq!(message.role(), "custom");
        }
        other => panic!("expected message entry, got {other:?}"),
    }

    // The migrated message contributes to LLM context like upstream.
    let context = reopened.build_context_entries().unwrap();
    let texts: Vec<String> = context.iter().map(text_of).collect();
    assert_eq!(texts, vec!["hook text"]);

    // The file was rewritten at v3 with the role renamed; the remaining
    // message fields (content, timestamp) are preserved verbatim.
    let lines = lines_of(&path);
    assert_eq!(lines[0]["type"], "session");
    assert_eq!(lines[0]["version"], CURRENT_SESSION_VERSION);
    assert_eq!(lines[1]["message"]["role"], "custom");
    assert_eq!(lines[1]["message"]["content"], "hook text");
    assert_eq!(lines[1]["message"]["timestamp"], 1_735_689_601_000u64);

    // The session stays appendable after the migration.
    reopened.append_message(user_message("after")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn undeserializable_lines_survive_migration_without_rewrite() {
    let dir = temp_dir("refuse-rewrite");
    let path = dir.join("v2-garbage.jsonl");
    let garbage = "this line is not json at all";
    write_v2_hook_session(&path, Some(garbage));
    let original = std::fs::read_to_string(&path).unwrap();

    // Loading succeeds; the parseable entries (with the hookMessage rename)
    // are usable in memory.
    let mut reopened = SessionManager::open(&path).unwrap();
    assert_eq!(reopened.entries().len(), 1);
    let context = reopened.build_context_entries().unwrap();
    let texts: Vec<String> = context.iter().map(text_of).collect();
    assert_eq!(texts, vec!["hook text"]);

    // The migration rewrite must be REFUSED: the on-disk file still holds
    // the v2 header, the original hookMessage line, and the garbage line.
    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(after, original, "file must not be rewritten");
    assert!(after.contains("\"version\":2"));
    assert!(after.contains("hookMessage"));
    assert!(after.contains(garbage));

    // Appends still work and never erase the preserved lines.
    reopened.append_message(user_message("next")).unwrap();
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.contains(garbage), "garbage line was erased");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn fork_from_source_carries_raw_text_for_unparseable_lines() {
    let dir = temp_dir("fork-raw-src");
    let target_dir = temp_dir("fork-raw-dst");
    let mut source = SessionManager::create("C:/repo", &dir).unwrap();
    source.append_message(user_message("kept")).unwrap();
    let source_path = source.path().to_path_buf();
    let garbage = "{\"type\":\"mystery\",\"payload\":{\"x\":[1,2,3]}}";
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&source_path)
            .unwrap();
        writeln!(file, "{garbage}").unwrap();
    }

    let forked =
        SessionManager::fork_from_source(&source_path, "C:\\dst", &target_dir, None).unwrap();
    assert_eq!(forked.entries().len(), 1, "only parsed entries replay");
    let forked_content = std::fs::read_to_string(forked.path()).unwrap();
    assert!(
        forked_content.contains(garbage),
        "raw unparseable line must be carried verbatim: {forked_content}"
    );
    // The forked session itself tolerates (and remembers) the raw line.
    let reopened = SessionManager::open(forked.path()).unwrap();
    assert_eq!(reopened.entries().len(), 1);

    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&target_dir).unwrap();
}

/// Upstream `SessionManager.forkFrom` resolves `sourcePath` before loading it
/// and writes the resolved path into `parentSession`. A relative argument must
/// therefore produce an absolute `parentSession` that a consumer can open
/// after changing cwd.
///
/// M52: process-cwd mutation is process-global. This test changes cwd twice, so
/// it must own the process: under plain `cargo test` it skips with a clear
/// marker instead of silently racing every sibling suite in this binary.
#[test]
fn fork_from_relative_source_records_absolute_parent_session() {
    if crate::common::skip_without_nextest(
        "session_manager::fork_from_relative_source_records_absolute_parent_session",
    ) {
        return;
    }
    struct CwdGuard(PathBuf);
    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    let cwd = std::env::current_dir().unwrap();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = cwd
        .join("target")
        .join(format!("fork-relative-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let mut source = SessionManager::create("C:/repo", &root.join("sessions")).unwrap();
    source.append_message(user_message("inherited")).unwrap();
    let source_path = source.path().to_path_buf();
    // The source was created under the process cwd, so a relative spelling is
    // valid for this call and exercises the resolution branch.
    let relative: PathBuf = source_path.strip_prefix(&cwd).unwrap().to_path_buf();
    assert!(!relative.is_absolute(), "fixture must use a relative path");

    let fork_dir = root.join("forks");
    let forked =
        SessionManager::fork_from_source(&relative, "C:\\target-repo", &fork_dir, None).unwrap();
    let parent = forked
        .parent_session()
        .expect("fork records its parent")
        .to_owned();
    assert!(
        Path::new(&parent).is_absolute(),
        "parentSession must be resolved, got {parent:?}"
    );
    assert_eq!(
        Path::new(&parent),
        source_path,
        "parentSession is the resolved source path"
    );

    // Open the recorded parent from an unrelated working directory.
    let guard = CwdGuard(cwd);
    std::env::set_current_dir(&fork_dir).unwrap();
    let reopened = SessionManager::open(Path::new(&parent)).expect("open parent from other cwd");
    assert_eq!(reopened.id(), source.id());
    assert_eq!(reopened.build_context_entries().unwrap().len(), 1);

    drop(reopened);
    drop(forked);
    drop(source);
    // The process cwd lives inside `root` until the guard restores it.
    drop(guard);
    std::fs::remove_dir_all(&root).unwrap();
}

// ---------------------------------------------------------------------------
// P1-4: streaming reads (no mid-line truncation, lossy UTF-8 tolerated)
// ---------------------------------------------------------------------------

#[test]
fn large_unterminated_final_line_parses_whole_and_is_repaired_once() {
    let dir = temp_dir("big-torn-line");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    session.append_message(user_message("first")).unwrap();
    let path = session.path().to_path_buf();

    // A final line larger than the 1 MiB read buffer with no trailing
    // newline: it must be read as ONE entry (never split) and repaired.
    let big_text = "x".repeat(2 * 1024 * 1024);
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let line = serde_json::json!({
            "type": "message",
            "id": "feedface",
            "parentId": null,
            "timestamp": "2025-01-01T00:00:00.000Z",
            "message": {"role": "user", "content": [{"type": "text", "text": big_text}],
                        "timestamp": 1735689600000u64}
        });
        write!(file, "{line}").unwrap();
    }
    let reopened = SessionManager::open(&path).unwrap();
    assert_eq!(reopened.entries().len(), 2);
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(content.ends_with('\n'));
    // Repairing twice must not happen (the repaired file ends in a newline).
    let reopened2 = SessionManager::open(&path).unwrap();
    assert_eq!(reopened2.entries().len(), 2);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), content);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn invalid_utf8_is_tolerated_lossily_without_losing_entries() {
    let dir = temp_dir("lossy-utf8");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    session.append_message(user_message("before")).unwrap();
    let path = session.path().to_path_buf();
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        // Torn tail with invalid UTF-8 and no trailing newline.
        file.write_all(b"\xff\xfe not utf8").unwrap();
    }
    let reopened = SessionManager::open(&path).unwrap();
    assert_eq!(reopened.entries().len(), 1, "lossy line is not an entry");
    // Repair ran; the lossy line's raw text is preserved in the file.
    let bytes = std::fs::read(&path).unwrap();
    let content = String::from_utf8_lossy(&bytes).into_owned();
    assert!(content.ends_with('\n'));
    assert!(content.contains("not utf8"));
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// P2-7: UNC paths resolve and encode like upstream
// ---------------------------------------------------------------------------

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "resolves a Windows drive path relative to cwd on POSIX (Path::is_absolute is false there), so the recorded cwd differs"
)]
fn unc_paths_resolve_and_encode_like_upstream() {
    use pir::session_manager::{encode_cwd_dir_name, resolve_path_str_with};
    use std::path::Path;
    // Explicit literal home/cwd: resolution must not consult the process
    // environment (every input below is absolute, so neither is joined).
    let cwd = Path::new("C:\\base");
    // UNC prefixes survive resolution (Node win32 path.resolve semantics).
    assert_eq!(
        resolve_path_str_with("\\\\server\\share\\dir\\sub", None, cwd),
        "\\\\server\\share\\dir\\sub"
    );
    assert_eq!(
        resolve_path_str_with("\\\\server\\share\\..\\other", None, cwd),
        "\\\\server\\share\\other"
    );
    // A root-relative path resolves onto the current drive's root, like
    // Node's win32 `path.resolve("/a/b/../c")` 鈫?`<cwd-drive>:\a\c`.
    assert_eq!(
        resolve_path_str_with("C:\\a\\b\\..\\c", None, cwd),
        "C:\\a\\c"
    );
    assert_eq!(resolve_path_str_with("C:\\a\\..\\b", None, cwd), "C:\\b");

    // Upstream getDefaultSessionDirPath strips exactly ONE leading separator
    // and maps the remaining / \ : to -, so `\\server\share\dir` keeps its
    // second leading separator only as a dash.
    assert_eq!(
        encode_cwd_dir_name("\\\\server\\share\\dir"),
        "---server-share-dir--"
    );
    assert_eq!(encode_cwd_dir_name("/home/u/repo"), "--home-u-repo--");
    assert_eq!(encode_cwd_dir_name("C:\\Users\\x"), "--C--Users-x--");
}

// ---------------------------------------------------------------------------
// P2-7b: the explicit-parameter core never reads the process environment
// ---------------------------------------------------------------------------

#[test]
fn resolve_path_str_with_uses_explicit_home_and_cwd_only() {
    use pir::session_manager::resolve_path_str_with;
    use std::path::Path;
    // `~` expands against the EXPLICIT home; no ambient `$HOME` /
    // `$USERPROFILE` can leak into the result.
    #[cfg(windows)]
    assert_eq!(
        resolve_path_str_with(
            "~/repo",
            Some(Path::new("C:\\home\\u")),
            Path::new("C:\\base")
        ),
        "C:\\home\\u\\repo"
    );
    #[cfg(not(windows))]
    assert_eq!(
        resolve_path_str_with("~/repo", Some(Path::new("/home/u")), Path::new("/base")),
        "/home/u/repo"
    );
    // `home = None` leaves the tilde verbatim (the path then lands on the
    // explicit cwd) instead of reading the process environment.
    assert_eq!(resolve_path_str_with("~", None, Path::new(".")), "~");
    // A relative path resolves onto the explicit cwd, not the process cwd.
    assert_eq!(
        resolve_path_str_with("sub/./file", None, Path::new("/base")),
        "/base/sub/file"
    );
}

// ---------------------------------------------------------------------------
// P2-8: open() of an empty file falls back to process cwd
// ---------------------------------------------------------------------------

#[test]
fn open_empty_file_uses_process_cwd_not_file_dir() {
    let dir = temp_dir("empty-cwd");
    let empty_path = dir.join("empty.jsonl");
    std::fs::write(&empty_path, "").unwrap();
    let manager = SessionManager::open(&empty_path).unwrap();
    // The expected value is the explicit-form resolve of the process cwd:
    // `None` home and a `.` base keep it immune to ambient `$HOME` /
    // `$USERPROFILE` (the path is absolute, so neither is consulted), while
    // the production `open()` boundary remains the subject under test.
    let process_cwd = std::env::current_dir().unwrap();
    let expected = pir::session_manager::resolve_path_str_with(
        &process_cwd.to_string_lossy(),
        None,
        std::path::Path::new("."),
    );
    assert_eq!(manager.cwd(), expected, "cwd must be process.cwd()");
    // The initialized header carries the same cwd.
    let header_line = std::fs::read_to_string(&empty_path).unwrap();
    let header: serde_json::Value = serde_json::from_str(header_line.trim()).unwrap();
    assert_eq!(header["cwd"], expected);
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// P2-9: header detection searches the whole entry list
// ---------------------------------------------------------------------------

#[test]
// M53: no platform gate. This test never resolves a path: `cwd()` echoes the
// header's `cwd` verbatim, so a POSIX run asserts the same string.
fn header_detection_searches_the_whole_entry_list() {
    let dir = temp_dir("header-search");
    let path = dir.join("header-late.jsonl");
    std::fs::write(&path, "").unwrap();
    let header = pir::session_manager::SessionHeader::new(
        "cafe1234",
        "C:\\late-cwd",
        "2025-01-01T00:00:00.000Z".to_owned(),
    );
    let message = FileEntry::Message(MessageEntry {
        id: "deadbeef".to_owned(),
        parent_id: None,
        timestamp: "2025-01-01T00:00:01.000Z".to_owned(),
        message: user_message("orphan").into(),
    });
    // The header is NOT the first entry; detection must still find it.
    let mut manager = SessionManager::open(&path).unwrap();
    manager
        .set_session_file(&path, Some(vec![message, FileEntry::Session(header)]))
        .unwrap();
    assert_eq!(manager.id(), "cafe1234");
    assert_eq!(manager.cwd(), "C:\\late-cwd");
    assert_eq!(manager.entries().len(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// P2-11: clear-value record byte shapes match upstream
// ---------------------------------------------------------------------------

#[test]
fn clear_value_records_match_upstream_byte_shapes() {
    let dir = temp_dir("clear-shapes");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let target = session.append_message(user_message("hi")).unwrap();
    let custom_id = session
        .append_custom_message_entry("note", serde_json::json!("ctx"), true, None)
        .unwrap();

    // Upstream appendLabelChange("") serializes `label: ""` and clears.
    session.set_label(&target, Some("mark")).unwrap();
    assert_eq!(session.get_label(&target).as_deref(), Some("mark"));
    session.set_label(&target, Some("")).unwrap();
    assert_eq!(session.get_label(&target), None, "empty label clears");
    // Upstream appendSessionInfo("") serializes `name: ""` and clears.
    session.set_session_name(Some("named")).unwrap();
    session.set_session_name(None).unwrap();
    // Upstream stores a string replacement on a custom_message target raw
    // ({content: "str"}), without normalizing it into a text block.
    session
        .append_context_edit(&custom_id, Some(serde_json::json!("raw string")))
        .unwrap();

    let lines = lines_of(session.path());
    let label = lines
        .iter()
        .rev()
        .find(|line| line["type"] == "label" && line["targetId"] == target.as_str())
        .unwrap();
    assert_eq!(
        label["label"], "",
        "clearing must serialize label:\"\" (not omit it)"
    );
    assert!(label.as_object().unwrap().contains_key("label"));
    let info = lines
        .iter()
        .rev()
        .find(|line| line["type"] == "session_info" && line.get("name").is_some())
        .unwrap();
    assert_eq!(info["name"], "", "clearing must serialize name:\"\"");
    let edit = lines
        .iter()
        .find(|line| line["type"] == "context_edit" && line["targetId"] == custom_id.as_str())
        .unwrap();
    assert_eq!(
        edit["replacement"]["content"], "raw string",
        "custom-target string replacements stay raw strings"
    );

    // Session name cleared by the empty string.
    assert_eq!(session.session_name(), None);
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// P2-6: timestamp parser strictness + short fractions
// ---------------------------------------------------------------------------

#[test]
fn ms_from_iso_rejects_invalid_clock_fields_and_parses_short_fractions() {
    use pir::session_manager::{iso_from_ms, ms_from_iso};

    // Round trip of pir's own writer output.
    assert_eq!(
        ms_from_iso("2025-06-15T12:34:56.789Z"),
        Some(1_749_990_896_789)
    );
    assert_eq!(
        ms_from_iso(&iso_from_ms(1_749_990_896_789)),
        Some(1_749_990_896_789)
    );

    // No fraction and no fraction-with-Z.
    assert_eq!(ms_from_iso("2025-06-15T12:34:56Z"), Some(1_749_990_896_000));

    // Short fractions weight like Date.parse: .5 鈫?500 ms, .05 鈫?50 ms.
    assert_eq!(
        ms_from_iso("2025-06-15T12:34:56.5Z"),
        Some(1_749_990_896_500)
    );
    assert_eq!(
        ms_from_iso("2025-06-15T12:34:56.05Z"),
        Some(1_749_990_896_050)
    );
    // Digits beyond milliseconds are truncated.
    assert_eq!(
        ms_from_iso("2025-06-15T12:34:56.123456Z"),
        Some(1_749_990_896_123)
    );
    // A lone dot with no digits is invalid.
    assert_eq!(ms_from_iso("2025-06-15T12:34:56.Z"), None);

    // Invalid clock fields are rejected (previously T99:99:99 parsed).
    assert_eq!(ms_from_iso("2025-06-15T99:00:00.000Z"), None);
    assert_eq!(ms_from_iso("2025-06-15T12:99:00.000Z"), None);
    assert_eq!(ms_from_iso("2025-06-15T12:34:99.000Z"), None);

    // Calendar validity: per-month day lengths and leap years.
    assert_eq!(ms_from_iso("2025-04-31T00:00:00.000Z"), None);
    assert!(ms_from_iso("2024-02-29T00:00:00.000Z").is_some());
    assert_eq!(ms_from_iso("2023-02-29T00:00:00.000Z"), None);
    assert_eq!(ms_from_iso("2025-13-01T00:00:00.000Z"), None);
    assert_eq!(ms_from_iso("2025-00-01T00:00:00.000Z"), None);

    // Malformed separators and garbage.
    assert_eq!(ms_from_iso("2025/06/15T12:34:56Z"), None);
    assert_eq!(ms_from_iso("not a timestamp"), None);
    assert_eq!(ms_from_iso(""), None);
}

#[test]
fn context_edit_typed_shape_round_trips() {
    let dir = temp_dir("edit-typed");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let user_id = session.append_message(user_message("hi")).unwrap();
    session
        .append_context_edit(
            &user_id,
            Some(serde_json::json!([{"type": "text", "text": "x"}])),
        )
        .unwrap();

    let reopened = SessionManager::open(session.path()).unwrap();
    match reopened.entries().last().unwrap() {
        FileEntry::ContextEdit(ContextEditEntry {
            target_id,
            replacement,
            ..
        }) => {
            assert_eq!(target_id, &user_id);
            let replacement = replacement.as_ref().unwrap();
            assert_eq!(replacement.content[0]["text"], "x");
        }
        other => panic!("expected context_edit entry, got {other:?}"),
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// append_compaction usage/from_hook + branchWithSummary (upstream
// session-manager.ts:1261-1287, 1600-1625)
// ---------------------------------------------------------------------------

#[test]
fn append_compaction_round_trips_usage_and_from_hook() {
    let dir = temp_dir("compaction-usage");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let user_id = session.append_message(user_message("hello")).unwrap();

    let usage = Usage {
        input: 10,
        output: 20,
        cache_read: 5,
        cache_write: 2,
        total_tokens: 37,
        ..Usage::default()
    };
    let extension_id = session
        .append_compaction_with_usage(
            "extension summary",
            Some(&user_id),
            100,
            None,
            Some(usage),
            true,
        )
        .unwrap();
    let pi_id = session
        .append_compaction_with_usage("pi summary", Some(&extension_id), 200, None, None, false)
        .unwrap();
    // The plain 4-arg method stays the pi-generated default.
    let plain_id = session
        .append_compaction("plain", Some(&pi_id), 300, None)
        .unwrap();

    let lines = lines_of(session.path());
    let extension_line = &lines
        .iter()
        .find(|line| line["id"] == extension_id.as_str())
        .unwrap();
    assert_eq!(extension_line["fromHook"], serde_json::json!(true));
    assert_eq!(extension_line["usage"]["input"], 10);
    assert_eq!(extension_line["usage"]["totalTokens"], 37);
    let pi_line = &lines
        .iter()
        .find(|line| line["id"] == pi_id.as_str())
        .unwrap();
    // pi records the flag for EVERY compaction: its only `appendCompaction`
    // call sites pass the resolved `fromExtension` boolean
    // (agent-session.ts:2911/3237), and a real pi-written file carries
    // `"fromHook": false` on pi-generated rows (fixture
    // `.play/evidence/s10-session-crosscompat/sessions/CB-pi-compacted.jsonl`
    // rows 8/10). `None` now means "written by an older/foreign writer".
    assert_eq!(pi_line["fromHook"], serde_json::json!(false));
    assert!(pi_line.get("usage").is_none());
    let plain_line = &lines
        .iter()
        .find(|line| line["id"] == plain_id.as_str())
        .unwrap();
    // The legacy wrapper (`append_compaction`) resolves `fromHook: false` too:
    // every row a pi-written file carries names the flag explicitly (same
    // fixtures as above), and only `usage` stays optional here.
    assert_eq!(plain_line["fromHook"], serde_json::json!(false));
    assert!(plain_line.get("usage").is_none());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn branch_with_summary_appends_a_branch_summary_entry() {
    let dir = temp_dir("branch-with-summary");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let user_id = session.append_message(user_message("start")).unwrap();
    let assistant_id = session
        .append_message(assistant_message("reply", StopReason::Stop))
        .unwrap();

    let usage = Usage {
        input: 1,
        output: 2,
        total_tokens: 3,
        ..Usage::default()
    };
    let summary_id = session
        .branch_with_summary(
            Some(&user_id),
            "the abandoned path discussed X",
            None,
            Some(false),
            Some(usage),
        )
        .unwrap();

    // The leaf moved to the branch point; the summary is a child of it.
    assert_eq!(session.leaf_id(), Some(summary_id.as_str()));
    match session.entry(&summary_id).unwrap() {
        FileEntry::BranchSummary(entry) => {
            assert_eq!(
                entry.from_id, assistant_id,
                "fromId is the leaf before branching"
            );
            assert_eq!(entry.parent_id.as_deref(), Some(user_id.as_str()));
            assert_eq!(entry.summary, "the abandoned path discussed X");
            assert_eq!(entry.usage.as_ref().unwrap().total_tokens, 3);
            assert_eq!(entry.from_hook, Some(false));
        }
        other => panic!("expected branch_summary entry, got {other:?}"),
    }

    // `None` entry id branches from before the first entry (upstream "root"
    // applies only when the leaf is empty); here the leaf is the first
    // summary, so fromId is that entry (upstream `fromId = leafId ?? "root"`).
    let root_summary = session
        .branch_with_summary(None, "before everything", None, None, None)
        .unwrap();
    match session.entry(&root_summary).unwrap() {
        FileEntry::BranchSummary(entry) => {
            assert_eq!(entry.from_id, summary_id.as_str());
            assert_eq!(entry.parent_id, None);
        }
        other => panic!("expected branch_summary entry, got {other:?}"),
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// SessionSummary fields (upstream SessionInfo, session-manager.ts:229-243)
// ---------------------------------------------------------------------------

#[test]
fn list_sessions_populates_name_first_message_count_and_parent() {
    let dir = temp_dir("summary-fields");
    let mut parent = SessionManager::create("C:\\proj", &dir).unwrap();
    parent.append_message(user_message("parent text")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));

    let mut child = SessionManager::create("C:\\proj", &dir).unwrap();
    child
        .append_message(user_message("first user words"))
        .unwrap();
    child
        .append_message(assistant_message("answer", StopReason::Stop))
        .unwrap();
    child
        .append_message(user_message("second user message"))
        .unwrap();
    child.set_session_name(Some("my session")).unwrap();
    // Capture the child path BEFORE branching: after the branch the manager
    // points at the branched file.
    let child_path = child.path().to_path_buf();
    // Branch: the branched session's header gains parentSession = child path.
    let leaf_id = child.leaf_id().unwrap().to_string();
    let branched = child.create_branched_session(&leaf_id).unwrap().unwrap();

    let summaries = SessionManager::list_sessions(&dir, Some("C:\\proj"));
    assert_eq!(summaries.len(), 3);
    let branched_summary = summaries
        .iter()
        .find(|summary| summary.id == SessionManager::open(&branched).unwrap().id())
        .unwrap();
    assert_eq!(branched_summary.name.as_deref(), Some("my session"));
    assert_eq!(branched_summary.first_message, "first user words");
    assert_eq!(branched_summary.message_count, 3);
    assert_eq!(
        branched_summary.parent_session_path.as_deref(),
        Some(child_path.to_string_lossy().as_ref())
    );

    // A session without session_info carries no name (upstream `undefined`).
    let parent_summary = summaries
        .iter()
        .find(|summary| summary.id != branched_summary.id && summary.first_message == "parent text")
        .unwrap();
    assert_eq!(parent_summary.name, None);
    assert_eq!(parent_summary.message_count, 1);
    assert_eq!(parent_summary.parent_session_path, None);

    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// Session selector search (upstream `session-selector-search.ts`)
// ---------------------------------------------------------------------------

/// The listing defers the selector corpus (R1-L3-013): `all_messages_text`
/// carries a lazy descriptor, and the search scans EVERY user/assistant
/// message on the first corpus-scanning query. The search implements the
/// upstream selector semantics: case-insensitive tokens matched with AND across
/// id/name/cwd/messages, quoted phrases with whitespace normalization,
/// `re:` regex mode, tiered scoring, and no result for a miss.
#[test]
fn session_search_matches_every_message_and_upstream_semantics() {
    use pir::session_manager::search::{match_session_search, SessionSearchQuery};

    let dir = temp_dir("selector-search");
    let mut session = SessionManager::create("C:\\proj", &dir).unwrap();
    session
        .append_message(user_message("Alpha first question"))
        .unwrap();
    session
        .append_message(assistant_message(
            "reply about Beta topic",
            StopReason::Stop,
        ))
        .unwrap();
    session
        .append_message(user_message("second user Gamma"))
        .unwrap();
    session.set_session_name(Some("Release Planning")).unwrap();

    let summary = SessionManager::list_sessions(&dir, None)
        .into_iter()
        .next()
        .expect("one session");
    assert!(
        summary.all_messages_text.len() < 512
            && !summary.all_messages_text.contains("Alpha first question"),
        "the listing stores a lazy corpus descriptor, not the joined transcript: {} bytes",
        summary.all_messages_text.len()
    );
    assert_eq!(summary.first_message, "Alpha first question");

    let fields = summary.search_fields();
    let matched =
        |query: &str| match_session_search(&fields, &SessionSearchQuery::parse(query)).is_some();

    // Empty query matches everything with a neutral score (upstream returns
    // the unmodified list before parsing).
    assert_eq!(
        match_session_search(&fields, &SessionSearchQuery::parse("   ")),
        Some(0.0)
    );

    // Case-insensitivity and a hit on a NON-first message.
    assert!(matched("beta"));
    assert!(matched("GAMMA"));

    // Multi-word queries are AND over tokens; tokens may hit different
    // messages/fields.
    assert!(matched("alpha gamma"));
    assert!(matched("first beta gamma"));
    assert!(!matched("alpha delta"));

    // Quoted phrase: whitespace is normalized, and a phrase cannot span a
    // field boundary.
    assert!(matched("\"beta   topic\""));
    assert!(!matched("\"beta gamma\""));

    // Regex mode is case-insensitive; an invalid pattern matches nothing.
    assert!(matched("re:^alpha"));
    assert!(matched("re:planning$"));
    assert!(!matched("re:["));

    // No result.
    assert!(!matched("nonexistent"));

    // Tiered scoring: a name hit beats a message-text hit, which beats a
    // scattered fuzzy match in the name/cwd.
    let name_score = match_session_search(&fields, &SessionSearchQuery::parse("release")).unwrap();
    let text_score = match_session_search(&fields, &SessionSearchQuery::parse("beta")).unwrap();
    assert!(
        name_score < text_score,
        "name hit {name_score} must outrank text hit {text_score}"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

/// The selector's `filter_rows` consumes the same search semantics: empty
/// query = every row, multi-word AND, case-insensitive, hits on ANY message,
/// no result on a miss, and relevance order is score-first (name hits beat
/// message hits even when the message hit is newer).
#[cfg(feature = "tui")]
#[test]
fn session_selector_filter_rows_uses_upstream_search_semantics() {
    use pir::coding_agent::session_pick::{filter_rows, SessionRow, SortMode};
    use pir::session_manager::SessionSummary;

    let summary =
        |id: &str, name: Option<&str>, all_messages_text: &str, modified_ms: u64| SessionSummary {
            path: PathBuf::from(format!("C:\\sessions\\{id}.jsonl")),
            id: id.to_owned(),
            cwd: "C:\\proj".to_owned(),
            modified: std::time::UNIX_EPOCH + std::time::Duration::from_millis(modified_ms),
            name: name.map(str::to_owned),
            first_message: all_messages_text.to_owned(),
            all_messages_text: all_messages_text.to_owned(),
            message_count: 2,
            parent_session_path: None,
        };
    let rows: Vec<SessionRow> = [
        summary("id-a", Some("Release notes"), "alpha", 2_000),
        summary("id-b", None, "release alpha", 3_000),
        summary("id-c", None, "first question second answer", 1_000),
    ]
    .iter()
    .map(SessionRow::from)
    .collect();

    // Empty query returns every row, newest first for Recent.
    assert_eq!(
        filter_rows(&rows, "   ", SortMode::Recent, false),
        vec![1, 0, 2]
    );

    // Multi-word AND, case-insensitive; a token may hit a later message.
    assert_eq!(
        filter_rows(&rows, "FIRST answer", SortMode::Recent, false),
        vec![2]
    );
    assert_eq!(
        filter_rows(&rows, "release ALPHA", SortMode::Recent, false),
        vec![1, 0]
    );

    // No result.
    assert!(filter_rows(&rows, "definitely-absent", SortMode::Recent, false).is_empty());

    // Relevance: the name hit (score tier 0) outranks the message-text hit
    // (tier 1) even though the message hit is newer.
    assert_eq!(
        filter_rows(&rows, "release", SortMode::Relevance, false),
        vec![0, 1]
    );

    // Named-only still composes with the query.
    assert_eq!(
        filter_rows(&rows, "alpha", SortMode::Relevance, true),
        vec![0]
    );
}

// ---------------------------------------------------------------------------
// Background tool results: resume/replay keeps BOTH entries
// (TOOL-BACKGROUND-SCOPE.md §2.4.1 / §7, foreman decision 2026-10-15)
// ---------------------------------------------------------------------------

/// RAII cleanup for one of the suite's [`temp_dir`] paths: the directory is
/// removed on drop, including when an assertion panics mid-test.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn guard_temp_dir(name: &str) -> TempDirGuard {
    TempDirGuard(temp_dir(name))
}

/// Provider call id of the backgrounded call in these fixtures.
const BACKGROUND_CALL_ID: &str = "call_bg_1";
/// Tool name of the backgrounded call.
const BACKGROUND_TOOL_NAME: &str = "bash";

/// The placeholder text the batch answers an adopted background call with
/// (`src/agent/tool_scheduler/execute.rs::background_placeholder`).
fn background_placeholder_text() -> String {
    format!(
        "Tool '{BACKGROUND_TOOL_NAME}' is running in the background (callId: {BACKGROUND_CALL_ID}). Its result will arrive as a separate message; do not wait for it."
    )
}

/// The framed model-facing completion text
/// (`src/agent_session/background.rs::background_result_frame`, §2.4.6).
fn background_result_frame() -> String {
    format!(
        "<background-tool-result tool=\"{BACKGROUND_TOOL_NAME}\" callId=\"{BACKGROUND_CALL_ID}\" status=\"ok\" durationMs=\"42\">\nstored output\n</background-tool-result>"
    )
}

/// The `details` object `background.rs::finish` persists with the custom entry
/// (§2.4.1): call metadata plus the tool result's own details.
fn background_result_details() -> serde_json::Value {
    serde_json::json!({
        "callId": BACKGROUND_CALL_ID,
        "toolName": BACKGROUND_TOOL_NAME,
        "status": "ok",
        "durationMs": 42,
        "details": {"exitCode": 0, "command": "echo hi"},
    })
}

fn background_tool_call_assistant() -> Message {
    Message::Assistant(AssistantMessage {
        content: vec![ContentBlock::ToolCall(ToolCall {
            id: BACKGROUND_CALL_ID.to_owned(),
            name: BACKGROUND_TOOL_NAME.to_owned(),
            arguments: [("command".to_owned(), serde_json::json!("sleep 5"))]
                .into_iter()
                .collect(),
            thought_signature: None,
            namespace: None,
            arguments_error: None,
        })],
        api: "anthropic-messages".into(),
        provider: "anthropic".into(),
        model: "claude-bg".into(),
        stop_reason: StopReason::ToolUse,
        timestamp: pir::ai::util::now_ms(),
        ..Default::default()
    })
}

fn background_placeholder_result_message() -> Message {
    Message::ToolResult(ToolResultMessage {
        role: ToolResultRole::ToolResult,
        tool_call_id: BACKGROUND_CALL_ID.to_owned(),
        tool_name: BACKGROUND_TOOL_NAME.to_owned(),
        content: vec![ContentBlock::Text(TextContent {
            text: background_placeholder_text(),
            text_signature: None,
        })],
        details: Some(serde_json::json!({
            "background": true,
            "callId": BACKGROUND_CALL_ID,
            "toolName": BACKGROUND_TOOL_NAME,
        })),
        usage: None,
        added_tool_names: Vec::new(),
        structured_content: None,
        nested_calls: None,
        is_error: false,
        duration_ms: None,
        timestamp: pir::ai::util::now_ms(),
    })
}

/// Append the four-entry fixture the resume pin works on: user, assistant
/// (tool_use = the backgrounded call), the placeholder tool_result the batch
/// answered with, and the later `backgroundToolResult` custom message.
fn append_background_exchange(session: &mut SessionManager) -> (String, String, String, String) {
    let user_id = session
        .append_message(user_message("run it in the background"))
        .unwrap();
    let assistant_id = session
        .append_message(background_tool_call_assistant())
        .unwrap();
    let result_id = session
        .append_message(background_placeholder_result_message())
        .unwrap();
    let custom_id = session
        .append_custom_message_entry(
            "backgroundToolResult",
            serde_json::Value::String(background_result_frame()),
            false,
            Some(background_result_details()),
        )
        .unwrap();
    (user_id, assistant_id, result_id, custom_id)
}

/// First text block of any message role (`text_of` covers only
/// user/assistant).
fn first_text_of(message: &Message) -> String {
    let content = match message {
        Message::User(inner) => &inner.content,
        Message::System(inner) => &inner.content,
        Message::Developer(inner) => &inner.content,
        Message::Assistant(inner) => &inner.content,
        Message::ToolResult(inner) => &inner.content,
    };
    content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// A model matching [`background_tool_call_assistant`], so the replay
/// transform takes its same-model path.
fn background_test_model() -> Model {
    Model {
        id: "claude-bg".into(),
        name: "claude-bg".into(),
        api: "anthropic-messages".into(),
        provider: "anthropic".into(),
        base_url: "https://example.test".into(),
        reasoning: false,
        thinking_level_map: None,
        input: vec!["text".to_owned()],
        cost: ModelCost {
            rates: ModelCostRates {
                input: 1.0,
                output: 2.0,
                cache_read: 0.1,
                cache_write: 0.2,
            },
            tiers: Vec::new(),
        },
        context_window: 128_000,
        max_tokens: 16_384,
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

/// Round-trip pin for the persisted `backgroundToolResult` entry
/// (TOOL-BACKGROUND-SCOPE.md §2.4.1): `[user, assistant(tool_use),
/// tool_result(placeholder), custom_message]` saves and reloads through the
/// real `SessionManager` with the exact on-disk shape — entry order, parent
/// chain, `customType`, the explicit `display: false` flag, the framed content
/// bytes, and the whole `details` object all survive.
#[test]
fn background_tool_result_round_trips_with_exact_on_disk_shape() {
    let dir = guard_temp_dir("background-round-trip");
    let mut session = SessionManager::create("C:/repo", &dir.0).unwrap();
    let (user_id, assistant_id, result_id, custom_id) = append_background_exchange(&mut session);

    let placeholder = background_placeholder_text();
    let framed = background_result_frame();
    let details = background_result_details();

    let lines = lines_of(session.path());
    assert_eq!(lines.len(), 5, "header + 4 entries");

    // The assistant entry carries the provider tool_use of the detached call.
    let assistant_line = &lines[2];
    assert_eq!(assistant_line["id"], assistant_id.as_str());
    assert_eq!(assistant_line["parentId"], user_id.as_str());
    assert_eq!(assistant_line["message"]["role"], "assistant");
    assert_eq!(assistant_line["message"]["stopReason"], "toolUse");
    assert_eq!(assistant_line["message"]["content"][0]["type"], "toolCall");
    assert_eq!(
        assistant_line["message"]["content"][0]["id"],
        BACKGROUND_CALL_ID
    );
    assert_eq!(
        assistant_line["message"]["content"][0]["name"],
        BACKGROUND_TOOL_NAME
    );

    // The placeholder tool_result answers that same call id.
    let result_line = &lines[3];
    assert_eq!(result_line["id"], result_id.as_str());
    assert_eq!(result_line["parentId"], assistant_id.as_str());
    assert_eq!(result_line["message"]["role"], "toolResult");
    assert_eq!(result_line["message"]["toolCallId"], BACKGROUND_CALL_ID);
    assert_eq!(result_line["message"]["toolName"], BACKGROUND_TOOL_NAME);
    assert_eq!(result_line["message"]["isError"], false);
    assert_eq!(result_line["message"]["content"][0]["type"], "text");
    assert_eq!(
        result_line["message"]["content"][0]["text"],
        placeholder.as_str()
    );
    assert_eq!(result_line["message"]["details"]["background"], true);
    assert_eq!(
        result_line["message"]["details"]["callId"],
        BACKGROUND_CALL_ID
    );

    // The custom entry: upstream line shape and upstream construction order
    // (`appendCustomMessageEntry`, session-manager.ts:1341-1351).
    let custom_line = &lines[4];
    assert_eq!(custom_line["type"], "custom_message");
    assert_eq!(custom_line["id"], custom_id.as_str());
    assert_eq!(custom_line["parentId"], result_id.as_str());
    assert_eq!(custom_line["customType"], "backgroundToolResult");
    assert_eq!(
        custom_line["content"],
        serde_json::Value::String(framed.clone())
    );
    assert_eq!(
        custom_line["display"], false,
        "display:false must be written, never omitted"
    );
    assert_eq!(custom_line["details"], details);
    let keys: Vec<&str> = custom_line
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "type",
            "customType",
            "content",
            "display",
            "details",
            "id",
            "parentId",
            "timestamp"
        ]
    );

    // Reload through the real manager: order, parent chain and every field
    // survive.
    let mut reopened = SessionManager::open(session.path()).unwrap();
    let entries = reopened.entries();
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[0].id(), Some(user_id.as_str()));
    assert_eq!(entries[1].id(), Some(assistant_id.as_str()));
    assert_eq!(entries[2].id(), Some(result_id.as_str()));
    assert_eq!(entries[3].id(), Some(custom_id.as_str()));
    assert_eq!(entries[1].parent_id(), Some(user_id.as_str()));
    assert_eq!(entries[2].parent_id(), Some(assistant_id.as_str()));
    assert_eq!(entries[3].parent_id(), Some(result_id.as_str()));
    assert_eq!(reopened.leaf_id(), Some(custom_id.as_str()));

    match &entries[1] {
        FileEntry::Message(MessageEntry {
            message: StoredMessage::Assistant(assistant),
            ..
        }) => {
            let call = assistant
                .content
                .iter()
                .find_map(|block| match block {
                    ContentBlock::ToolCall(call) => Some(call),
                    _ => None,
                })
                .expect("assistant tool_use survives the reload");
            assert_eq!(call.id, BACKGROUND_CALL_ID);
            assert_eq!(assistant.stop_reason, StopReason::ToolUse);
        }
        other => panic!("expected assistant message entry, got {other:?}"),
    }
    match &entries[2] {
        FileEntry::Message(MessageEntry {
            message: StoredMessage::ToolResult(result),
            ..
        }) => {
            assert_eq!(result.tool_call_id, BACKGROUND_CALL_ID);
            assert_eq!(result.tool_name, BACKGROUND_TOOL_NAME);
            assert!(!result.is_error);
            assert_eq!(
                result.content,
                vec![ContentBlock::Text(TextContent {
                    text: placeholder,
                    text_signature: None,
                })]
            );
            assert_eq!(result.details.as_ref().unwrap()["background"], true);
        }
        other => panic!("expected tool_result message entry, got {other:?}"),
    }
    match &entries[3] {
        FileEntry::CustomMessage(entry) => {
            assert_eq!(entry.custom_type, "backgroundToolResult");
            assert!(!entry.display);
            assert_eq!(entry.content, serde_json::Value::String(framed));
            assert_eq!(entry.details.as_ref(), Some(&details));
        }
        other => panic!("expected custom_message entry, got {other:?}"),
    }

    // A resumed turn appends from the custom entry (the reloaded leaf), so
    // the background result stays on the continued branch.
    let next = reopened
        .append_message(user_message("continue from here"))
        .unwrap();
    assert_eq!(
        reopened.entry(&next).unwrap().parent_id(),
        Some(custom_id.as_str())
    );
}

/// The foreman decision, pinned (2026-10-15): a resumed session that saw a
/// background call keeps BOTH entries — the placeholder tool_result the model
/// originally received AND the later `backgroundToolResult` custom message.
/// Nothing is suppressed; the custom message is honest history, exactly like
/// the `bashExecution` custom-message precedent
/// (`AgentSession::record_bash_result`).
///
/// The projection asserted here is the transcript `pir resume` / the TUI
/// consumes (`AgentSession::transcript` → `SessionManager::
/// build_session_projection`). `display: false` is a UI hint only, never a
/// context gate (upstream `sessionEntryToContextMessages` returns custom
/// messages unconditionally).
#[test]
fn resumed_projection_keeps_placeholder_and_background_result_both() {
    let dir = guard_temp_dir("background-projection");
    let mut session = SessionManager::create("C:/repo", &dir.0).unwrap();
    let (_user_id, _assistant_id, _result_id, custom_id) = append_background_exchange(&mut session);
    let path = session.path().to_path_buf();

    let reopened = SessionManager::open(&path).unwrap();
    let projection = reopened.build_session_projection().unwrap();

    // Four contributions, append order preserved: user, assistant(tool_use),
    // placeholder tool_result, then the custom result rendered as a user-role
    // text message (the same lowering `convertToLlm` applies upstream).
    assert_eq!(projection.messages.len(), 4, "{:?}", projection.messages);
    assert!(matches!(projection.messages[0], Message::User(_)));
    let assistant = match &projection.messages[1] {
        Message::Assistant(assistant) => assistant,
        other => panic!("expected assistant, got {other:?}"),
    };
    assert!(assistant.content.iter().any(|block| matches!(
        block,
        ContentBlock::ToolCall(call) if call.id == BACKGROUND_CALL_ID
    )));
    let result = match &projection.messages[2] {
        Message::ToolResult(result) => result,
        other => panic!("expected toolResult, got {other:?}"),
    };
    assert_eq!(result.tool_call_id, BACKGROUND_CALL_ID);
    assert_eq!(
        first_text_of(&projection.messages[2]),
        background_placeholder_text(),
        "the placeholder the model already saw is NOT suppressed"
    );
    assert_eq!(result.details.as_ref().unwrap()["background"], true);
    assert_eq!(
        first_text_of(&projection.messages[3]),
        background_result_frame(),
        "the later custom message is surfaced too"
    );

    // Source entries and per-entry contributions keep the append order; the
    // display:false custom entry still contributes exactly one message.
    assert!(matches!(
        *projection.entries[1].source_entry,
        FileEntry::Message(_)
    ));
    assert!(matches!(
        *projection.entries[2].source_entry,
        FileEntry::Message(_)
    ));
    match projection.entries[3].source_entry.as_ref() {
        FileEntry::CustomMessage(entry) => {
            assert_eq!(entry.custom_type, "backgroundToolResult");
            assert!(!entry.display, "display:false is a UI hint");
        }
        other => panic!("expected custom_message source entry, got {other:?}"),
    }
    assert_eq!(
        projection.entries[3].message_count(),
        1,
        "display:false still contributes context"
    );
    assert_eq!(reopened.leaf_id(), Some(custom_id.as_str()));

    // Both public context entry points agree (they share the projection).
    assert_eq!(
        reopened.build_context_entries().unwrap(),
        projection.messages
    );
}

/// Provider pairing is the load-bearing constraint
/// (TOOL-BACKGROUND-SCOPE.md §7, `src/ai/api/transform.rs`): the placeholder
/// is the ONLY tool_result for the backgrounded call, before and after the
/// provider replay transform — no duplicate, and no synthesized
/// `No result provided` — while the custom message rides along as an ordinary
/// context message.
#[test]
fn resumed_background_transcript_pairs_the_placeholder_exactly_once() {
    let dir = guard_temp_dir("background-pairing");
    let mut session = SessionManager::create("C:/repo", &dir.0).unwrap();
    append_background_exchange(&mut session);
    let path = session.path().to_path_buf();

    let reopened = SessionManager::open(&path).unwrap();
    let projection = reopened.build_session_projection().unwrap();

    let all_results = projection
        .messages
        .iter()
        .filter(|message| matches!(message, Message::ToolResult(_)))
        .count();
    assert_eq!(
        all_results, 1,
        "one tool_result total: {:?}",
        projection.messages
    );
    assert_eq!(
        first_text_of(&projection.messages[2]),
        background_placeholder_text()
    );

    // Replay through the real provider transform: it synthesizes tool results
    // only for ORPHANED tool_use blocks, so the placeholder must come out
    // unchanged (and alone).
    let model = background_test_model();
    let transformed =
        pir::ai::api::transform::transform_messages(&projection.messages, &model, None);
    let paired = transformed
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) if result.tool_call_id == BACKGROUND_CALL_ID => {
                Some(result)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(paired.len(), 1, "exactly one tool_result after replay");
    assert_eq!(
        first_text_of(&Message::ToolResult(paired[0].clone())),
        background_placeholder_text(),
        "the replayed result is the placeholder, not a synthetic one"
    );
    assert!(
        !transformed
            .iter()
            .any(|message| first_text_of(message).contains("No result provided")),
        "no orphan synthesis in the replayed transcript"
    );
    // No reordering: the assistant tool_use is immediately followed by its
    // result, and the custom message survives as the last context message.
    let assistant_index = transformed
        .iter()
        .position(|message| matches!(message, Message::Assistant(_)))
        .unwrap();
    assert!(matches!(
        transformed[assistant_index + 1],
        Message::ToolResult(_)
    ));
    assert_eq!(
        first_text_of(transformed.last().unwrap()),
        background_result_frame()
    );
}

/// INVARIANT (borrowed projection): `SessionManager::build_session_projection`
/// now walks the live `Arc<FileEntry>` list (header included) instead of a
/// deep-cloned [`SessionManager::entries`] snapshot. The two shapes must
/// produce the IDENTICAL projection — same retained entry list, same messages,
/// same settings — or the shared walk would silently change what the model
/// sees. A compaction (retained range + stale-compaction skip) and a
/// `context_edit` on a retained entry are both in the fixture.
#[test]
fn manager_projection_matches_the_owned_entry_view() {
    let mut session = SessionManager::in_memory("C:/repo", None).unwrap();
    let u1 = session.append_message(user_message("q1")).unwrap();
    session
        .append_message(assistant_message("a1", StopReason::Stop))
        .unwrap();
    let u2 = session.append_message(user_message("q2")).unwrap();
    session
        .append_message(assistant_message("a2", StopReason::Stop))
        .unwrap();
    session
        .append_compaction("earlier summarized", Some(&u2), 999, None)
        .unwrap();
    let q3 = session.append_message(user_message("q3")).unwrap();
    session
        .append_context_edit(&q3, Some(serde_json::json!("edited q3")))
        .unwrap();
    session.append_thinking_level_change("high").unwrap();
    // An edit on an entry the compaction did NOT retain: it must stay out of
    // the projection in both shapes.
    session
        .append_context_edit(&u1, Some(serde_json::json!("edited q1")))
        .unwrap();

    let borrowed = session.build_session_projection().unwrap();
    let owned = pir::session_manager::projection::build_session_projection(
        &session.entries(),
        session.leaf_id(),
    );
    assert_eq!(
        borrowed, owned,
        "the Arc-walk projection must equal the owned-entries projection"
    );
    assert_eq!(borrowed.messages, session.build_context_entries().unwrap());
    assert_eq!(borrowed.thinking_level, "high");
    // The fixture's kept range is (q2, a2) plus the edit-applied q3.
    let texts: Vec<String> = borrowed.messages.iter().map(text_of).collect();
    assert_eq!(
        texts,
        vec![
            "The conversation history before this point was compacted into the following summary:\n\n<summary>\nearlier summarized\n</summary>".to_owned(),
            "q2".to_owned(),
            "a2".to_owned(),
            "edited q3".to_owned(),
        ],
        "the borrowed walk keeps the exact retained range: {texts:?}"
    );
}

/// INVARIANT (header-transparent path walk): `build_session_path` is generic
/// over the entry container, so the manager can pass its raw `Arc<FileEntry>`
/// list (header first) where callers used to pass the header-filtered
/// `entries()` view. Both must walk identical paths — including the
/// stale-leaf fallback, which picks the last NON-header entry — and a
/// header-only list must still yield an empty path.
#[test]
fn path_walk_is_header_transparent_for_both_containers() {
    let mut session = SessionManager::in_memory("C:/repo", None).unwrap();
    session.append_message(user_message("only")).unwrap();
    let owned = session.entries();
    let header = session.header().expect("session header").clone();
    let mut arcs: Vec<std::sync::Arc<FileEntry>> =
        vec![std::sync::Arc::new(FileEntry::Session(header.clone()))];
    arcs.extend(owned.iter().cloned().map(std::sync::Arc::new));

    for leaf in [session.leaf_id(), Some("missing-entry-id")] {
        let via_arcs = pir::session_manager::projection::build_session_path(&arcs, leaf);
        let via_owned = pir::session_manager::projection::build_session_path(&owned, leaf);
        let arc_ids: Vec<&str> = via_arcs.iter().map(|entry| entry.entry_id()).collect();
        let owned_ids: Vec<&str> = via_owned.iter().map(|entry| entry.entry_id()).collect();
        assert_eq!(
            arc_ids, owned_ids,
            "leaf {leaf:?}: the Arc walk (header included) must match the owned view"
        );
        assert_eq!(
            arc_ids.len(),
            1,
            "leaf {leaf:?}: the single stored entry is always on the path"
        );
    }

    // Header-only: no id, no non-header fallback candidate, empty path.
    let header_only = vec![std::sync::Arc::new(FileEntry::Session(header))];
    assert!(pir::session_manager::projection::build_session_path(
        &header_only,
        Some("missing-entry-id")
    )
    .is_empty());
}

/// INVARIANT (single-copy branch walk): `branch_entries` returns exactly what
/// the old whole-snapshot walk returned — the leaf→root path, oldest first —
/// while cloning only the path members instead of the entire session.
#[test]
fn branch_entries_walks_the_live_arc_list() {
    let mut session = SessionManager::in_memory("C:/repo", None).unwrap();
    let u1 = session.append_message(user_message("q1")).unwrap();
    session
        .append_message(assistant_message("a1", StopReason::Stop))
        .unwrap();
    let u2 = session.append_message(user_message("q2")).unwrap();

    let branch = session.branch_entries(None).unwrap();
    let ids: Vec<&str> = branch.iter().map(|entry| entry.entry_id()).collect();
    // The leaf IS the tip: the path is every stored entry, oldest first — the
    // same list the old whole-snapshot walk produced.
    let expected: Vec<String> = session
        .entries()
        .iter()
        .map(|entry| entry.entry_id().to_owned())
        .collect();
    assert_eq!(
        ids.len(),
        expected.len(),
        "the tip-leaf path covers every entry"
    );
    for (id, expected_id) in ids.iter().zip(expected.iter()) {
        assert_eq!(id, expected_id);
    }
    assert_eq!(ids.first().copied(), Some(u1.as_str()));
    assert_eq!(ids.last().copied(), Some(u2.as_str()));
    // Explicit from_id: the path stops at that entry (no descendants).
    let partial = session.branch_entries(Some(&u2)).unwrap();
    assert_eq!(partial.len(), 3);
    assert_eq!(partial.last().unwrap().entry_id(), u2);
    assert_eq!(
        branch.last().unwrap().entry_id(),
        session.leaf_id().unwrap()
    );
}

// ---------------------------------------------------------------------------
// Branching a PAGED manager
// ---------------------------------------------------------------------------

/// `create_branched_session` copies the leaf path — on a paged manager
/// `branch_entries` walks the RESIDENT WINDOW only, so the "path" is a
/// truncated transcript (the window's oldest parent is in the skipped
/// prefix). The call must be refused BEFORE it replaces
/// entries/id/session_file; the old code bailed at the final `rewrite_file`
/// AFTER the mutation and left the manager pointing at a never-written file.
#[test]
fn branched_session_on_a_paged_manager_is_refused_before_any_state_changes() {
    let dir = temp_dir("paged-branch");
    let mut source = SessionManager::create("C:/repo", &dir).unwrap();
    let path = source.path().to_path_buf();
    for index in 0..80 {
        source
            .append_message(user_message(&format!(
                "question {index}: {}",
                "x".repeat(600)
            )))
            .unwrap();
        source
            .append_message(assistant_message("answer", StopReason::Stop))
            .unwrap();
    }
    drop(source);

    let mut paged = SessionManager::open_paged(&path, 8 * 1024, 16).expect("paged open");
    assert!(paged.is_paged(), "the fixture must exceed the page caps");
    let leaf_id = paged.leaf_id().expect("leaf").to_owned();
    // The window holds conversation, so the OLD flow reached the rewrite
    // guard — but only after replacing the manager's state.
    assert!(paged
        .entries()
        .iter()
        .any(|entry| matches!(entry, FileEntry::Message(_))));

    let before_id = paged.id().to_owned();
    let before_file = paged.session_file().map(std::path::Path::to_path_buf);
    let before_entries = paged.entries();
    let before_leaf = paged.leaf_id().map(str::to_owned);
    let before_window = paged.paged_window();

    let error = paged
        .create_branched_session(&leaf_id)
        .expect_err("a paged manager must refuse a branch rewrite");
    assert!(
        error.to_string().contains("tail page"),
        "the refusal names the paged mode: {error}"
    );

    assert_eq!(paged.id(), before_id, "the session id must be untouched");
    assert_eq!(
        paged.session_file(),
        before_file.as_deref(),
        "the session file must be untouched (never point at a never-written path)"
    );
    assert_eq!(
        paged.entries(),
        before_entries,
        "the entries must be untouched (no truncated transcript)"
    );
    assert_eq!(paged.leaf_id(), before_leaf.as_deref());
    assert_eq!(paged.paged_window(), before_window);
    assert!(paged.is_paged(), "the manager stays a tail page");
    std::fs::remove_dir_all(&dir).ok();
}

/// The silent case the guard could not catch: a branch at a
/// label/session_info id whose truncated path holds no user/assistant
/// message. The old flow returned `Ok(new_path)` and switched the manager to
/// the truncated transcript; it must be refused like every other paged
/// rewrite.
#[test]
fn branched_session_on_a_paged_manager_without_conversation_is_refused_too() {
    let dir = temp_dir("paged-branch-noconv");
    let mut source = SessionManager::create("C:/repo", &dir).unwrap();
    let path = source.path().to_path_buf();
    for index in 0..40 {
        source
            .append_message(user_message(&format!(
                "question {index}: {}",
                "x".repeat(600)
            )))
            .unwrap();
        source
            .append_message(assistant_message("answer", StopReason::Stop))
            .unwrap();
    }
    // Push every message out of a 16-entry tail window: the resident window
    // is a chain of session_info entries, so a branch at its tip has no
    // conversation and used to skip the rewrite guard entirely.
    for index in 0..20 {
        let name = format!("name {index}");
        source.set_session_name(Some(name.as_str())).unwrap();
    }
    drop(source);

    let mut paged = SessionManager::open_paged(&path, 8 * 1024, 16).expect("paged open");
    assert!(paged.is_paged(), "the fixture must exceed the page caps");
    assert!(
        !paged
            .entries()
            .iter()
            .any(|entry| matches!(entry, FileEntry::Message(_))),
        "the resident window must hold no conversation"
    );
    let leaf_id = paged.leaf_id().expect("leaf").to_owned();

    let before_id = paged.id().to_owned();
    let before_file = paged.session_file().map(std::path::Path::to_path_buf);
    let before_entries = paged.entries();
    let before_leaf = paged.leaf_id().map(str::to_owned);
    let before_window = paged.paged_window();

    let error = paged
        .create_branched_session(&leaf_id)
        .expect_err("a paged manager must refuse a branch rewrite without conversation too");
    assert!(
        error.to_string().contains("tail page"),
        "the refusal names the paged mode: {error}"
    );

    assert_eq!(paged.id(), before_id, "the session id must be untouched");
    assert_eq!(paged.session_file(), before_file.as_deref());
    assert_eq!(paged.entries(), before_entries);
    assert_eq!(paged.leaf_id(), before_leaf.as_deref());
    assert_eq!(paged.paged_window(), before_window);
    assert!(paged.is_paged());
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// `bashExecution` message entries (upstream core/messages.ts:29-44)
// ---------------------------------------------------------------------------

#[test]
fn bash_execution_entries_round_trip_as_upstream_role() {
    let dir = temp_dir("bash-execution");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    session.append_message(user_message("hi")).unwrap();
    let included_id = session
        .append_bash_execution(pir::session_manager::BashExecutionRecord {
            command: "echo hi",
            output: "hi\n",
            exit_code: Some(0),
            cancelled: false,
            truncated: false,
            full_output_path: None,
            full_output_error: None,
            exclude_from_context: false,
            timestamp: 1_700_000_000_000,
        })
        .unwrap();
    let excluded_id = session
        .append_bash_execution(pir::session_manager::BashExecutionRecord {
            command: "echo secret",
            output: "secret",
            exit_code: Some(0),
            cancelled: false,
            truncated: false,
            full_output_path: None,
            full_output_error: None,
            exclude_from_context: true,
            timestamp: 1_700_000_000_001,
        })
        .unwrap();

    // Wire shape: a normal message entry whose message role is bashExecution
    // (upstream `recordBashResult` -> `appendMessage`).
    let lines = lines_of(session.path());
    let included = lines
        .iter()
        .find(|line| {
            line["type"] == "message"
                && line["message"]["role"] == "bashExecution"
                && line["message"]["command"] == "echo hi"
        })
        .expect("bashExecution message line");
    assert_eq!(included["message"]["output"], "hi\n");
    assert_eq!(included["message"]["exitCode"], 0);
    assert_eq!(included["message"]["cancelled"], false);
    assert_eq!(included["message"]["truncated"], false);
    assert!(
        included["message"].get("excludeFromContext").is_none(),
        "false is omitted from the wire like upstream's undefined"
    );
    let excluded = lines
        .iter()
        .find(|line| {
            line["type"] == "message"
                && line["message"]["role"] == "bashExecution"
                && line["message"]["command"] == "echo secret"
        })
        .expect("excluded bashExecution line");
    assert_eq!(excluded["message"]["excludeFromContext"], true);

    // A reopened manager parses the entry as the typed variant (it must not
    // land in `unparsed_raw_lines`), and the projection renders the upstream
    // `bashExecutionToText` user text.
    let reopened = SessionManager::open(session.path()).unwrap();
    let entries = reopened.entries();
    let entry = entries
        .iter()
        .find(|entry| entry.id() == Some(included_id.as_str()))
        .expect("included entry");
    let FileEntry::Message(message) = entry else {
        panic!("expected a message entry");
    };
    let StoredMessage::BashExecution(bash) = &message.message else {
        panic!("expected a stored bashExecution message");
    };
    assert_eq!(bash.command, "echo hi");
    let projected = pir::session_manager::projection::session_entry_to_context_messages(entry);
    assert_eq!(projected.len(), 1);
    let Message::User(user) = &projected[0] else {
        panic!("bashExecution projects as a user message");
    };
    let ContentBlock::Text(text) = &user.content[0] else {
        panic!("text block");
    };
    // Upstream `bashExecutionToText` keeps the captured output verbatim, so
    // the trailing newline stays inside the fence (a blank line before the
    // closing fence).
    assert_eq!(text.text, "Ran `echo hi`\n```\nhi\n\n```");

    // `!!` records stay in the transcript but are skipped by the model
    // context (upstream `convertToLlm` honors `excludeFromContext`).
    let excluded_entry = entries
        .iter()
        .find(|entry| entry.id() == Some(excluded_id.as_str()))
        .expect("excluded entry");
    assert!(
        pir::session_manager::projection::session_entry_to_context_messages(excluded_entry)
            .is_empty()
    );
    assert_eq!(
        pir::session_manager::projection::projected_message_count(excluded_entry, None),
        0,
        "the metadata twin must agree with the projection"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Upstream `bashTruncationNote` (core/messages.ts:103-108): a truncated
/// `bashExecution` entry names the full-output file, or — when the spill
/// failed — says why it could not be saved. The stored field is
/// `fullOutputError` (`BashExecutionMessage`), set only when truncation
/// happened and the file was unwritable.
#[test]
fn bash_execution_entry_renders_full_output_error_when_the_spill_failed() {
    let dir = temp_dir("bash-execution-error");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    // The JSONL file is created lazily at the first CONVERSATION entry, so a
    // leading user message makes the bashExecution row land on disk.
    session.append_message(user_message("run it")).unwrap();
    let id = session
        .append_bash_execution(pir::session_manager::BashExecutionRecord {
            command: "seq 1 100000",
            output: "1
2
",
            exit_code: Some(0),
            cancelled: false,
            truncated: true,
            full_output_path: None,
            full_output_error: Some("could not create the full-output file at /tmp/x"),
            exclude_from_context: false,
            timestamp: 1_700_000_000_002,
        })
        .unwrap();

    let reopened = SessionManager::open(session.path()).unwrap();
    let entries = reopened.entries();
    let entry = entries
        .iter()
        .find(|entry| entry.id() == Some(id.as_str()))
        .expect("entry");
    let FileEntry::Message(message) = entry else {
        panic!("expected a message entry");
    };
    let StoredMessage::BashExecution(bash) = &message.message else {
        panic!("expected a stored bashExecution message");
    };
    assert_eq!(
        bash.full_output_error.as_deref(),
        Some("could not create the full-output file at /tmp/x"),
        "the reason must survive the JSONL round trip"
    );
    assert!(bash.full_output_path.is_none());

    let projected = pir::session_manager::projection::session_entry_to_context_messages(entry);
    let Message::User(user) = &projected[0] else {
        panic!("bashExecution projects as a user message");
    };
    let ContentBlock::Text(text) = &user.content[0] else {
        panic!("text block");
    };
    assert!(
        text.text.contains(
            "[Output truncated. Could not save the full output: could not create the full-output file at /tmp/x]"
        ),
        "the model must learn why the full output is missing: {:?}",
        text.text
    );
    assert!(
        !text.text.contains("Full output: "),
        "no path may be advertised when the file could not be written: {:?}",
        text.text
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// The bare `[Output truncated]` note: upstream falls through to it when the
/// result was truncated but recorded neither a path nor a failure reason
/// (the in-memory tail is an honest view of a stream with no spill).
#[test]
fn bash_execution_entry_renders_the_bare_truncation_note() {
    let text = pir::session_manager::types::bash_execution_to_text(
        "seq 1 10",
        "1
2
",
        Some(0),
        false,
        true,
        None,
        None,
    );
    assert!(
        text.ends_with("[Output truncated]"),
        "the fallback note must be the bare form: {text:?}"
    );
}

// ---------------------------------------------------------------------------
// Listing progress / cancellation (upstream
// `listSessions({ onProgress, signal })`, session-manager.ts:912-973)
// ---------------------------------------------------------------------------

fn seed_listed_sessions(dir: &std::path::Path, count: usize) {
    for index in 0..count {
        let mut session = SessionManager::create("C:\\repo", dir).unwrap();
        session
            .append_message(user_message(&format!("listed session {index}")))
            .unwrap();
    }
}

#[test]
fn list_sessions_reports_progress_and_keeps_the_old_api() {
    let dir = temp_dir("list-progress");
    seed_listed_sessions(&dir, 3);

    let mut calls: Vec<(usize, usize, Option<Vec<String>>)> = Vec::new();
    let mut progress =
        |loaded: usize, total: usize, partial: Option<&[pir::session_manager::SessionSummary]>| {
            calls.push((
                loaded,
                total,
                partial.map(|sessions| sessions.iter().map(|session| session.id.clone()).collect()),
            ));
        };
    let outcome = SessionManager::list_sessions_cancellable(&dir, None, Some(&mut progress), None);
    drop(progress);

    assert!(!outcome.cancelled, "no cancel signal means a full scan");
    assert_eq!(outcome.sessions.len(), 3);
    assert_eq!(calls.len(), 3, "one progress call per candidate file");
    assert_eq!((calls[0].0, calls[0].1), (1, 3));
    assert!(
        calls[0].2.as_ref().is_some_and(|ids| ids.len() == 1),
        "the first file publishes a partial listing"
    );
    assert!(
        calls[1].2.is_none(),
        "intermediate files only advance the counters"
    );
    assert!(
        calls[2].2.as_ref().is_some_and(|ids| ids.len() == 3),
        "the last file publishes the complete listing"
    );
    assert_eq!((calls[2].0, calls[2].1), (3, 3));

    // The two-argument API is the same scan without callbacks.
    let plain = SessionManager::list_sessions(&dir, None);
    assert_eq!(plain.len(), 3);
    let mut sorted_ids: Vec<String> = plain.iter().map(|session| session.id.clone()).collect();
    sorted_ids.sort();
    let mut outcome_ids: Vec<String> = outcome
        .sessions
        .iter()
        .map(|session| session.id.clone())
        .collect();
    outcome_ids.sort();
    assert_eq!(sorted_ids, outcome_ids);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn list_sessions_cancellation_returns_the_partial_list() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = temp_dir("list-cancel");
    seed_listed_sessions(&dir, 3);

    let processed = AtomicUsize::new(0);
    let mut progress = |_: usize, _: usize, _: Option<&[pir::session_manager::SessionSummary]>| {
        processed.fetch_add(1, Ordering::SeqCst);
    };
    // Cancelled between the first and second file: the scan stops with the
    // first loaded session instead of discarding everything.
    let cancel = || processed.load(Ordering::SeqCst) >= 1;
    let outcome =
        SessionManager::list_sessions_cancellable(&dir, None, Some(&mut progress), Some(&cancel));

    assert!(outcome.cancelled, "the cancel signal must be reported");
    assert_eq!(outcome.sessions.len(), 1);
    assert_eq!(processed.load(Ordering::SeqCst), 1);

    // Cancelled before the first file: an empty partial result, still flagged.
    let cancel_immediately = || true;
    let mut never = |_: usize, _: usize, _: Option<&[pir::session_manager::SessionSummary]>| {
        panic!("progress must not run for a cancelled scan")
    };
    let outcome = SessionManager::list_sessions_cancellable(
        &dir,
        None,
        Some(&mut never),
        Some(&cancel_immediately),
    );
    assert!(outcome.cancelled);
    assert!(outcome.sessions.is_empty());

    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// Off-thread session appends (blocking file I/O off the async runtime)
// ---------------------------------------------------------------------------

/// The user-message texts of a persisted session file, in file order.
fn session_user_texts(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .expect("session file is readable")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| entry.get("type").and_then(serde_json::Value::as_str) == Some("message"))
        .filter_map(|entry| {
            entry
                .get("message")?
                .get("content")?
                .get(0)?
                .get("text")?
                .as_str()
                .map(str::to_owned)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn off_thread_appends_are_serialized_and_keep_per_task_order() {
    const TASKS: usize = 6;
    const PER_TASK: usize = 20;
    let dir = temp_dir("off-thread-order");
    let session = SessionManager::create("C:/repo", &dir).unwrap();
    let path = session.path().to_path_buf();
    let session = Arc::new(tokio::sync::Mutex::new(session));

    let mut handles = Vec::new();
    for task in 0..TASKS {
        let session = Arc::clone(&session);
        handles.push(tokio::spawn(async move {
            let messages = (0..PER_TASK)
                .map(|index| user_message(&format!("task-{task}-{index}")))
                .collect::<Vec<_>>();
            SessionManager::append_messages_off_thread(&session, messages).await
        }));
    }
    for handle in handles {
        let ids = handle
            .await
            .expect("append task joins")
            .expect("append batch succeeds");
        assert_eq!(ids.len(), PER_TASK);
    }

    let texts = session_user_texts(&path);
    assert_eq!(texts.len(), TASKS * PER_TASK, "every append is persisted");
    for task in 0..TASKS {
        let prefix = format!("task-{task}-");
        let ordered: Vec<usize> = texts
            .iter()
            .filter_map(|text| text.strip_prefix(&prefix))
            .map(|index| index.parse().expect("index suffix"))
            .collect();
        assert_eq!(
            ordered,
            (0..PER_TASK).collect::<Vec<_>>(),
            "task {task}'s appends keep their order"
        );
    }

    // The mutex also serialized the in-memory index: one branch holding every
    // appended message, with no lost or duplicated leaf.
    let guard = session.lock().await;
    assert_eq!(guard.branch_entries(None).unwrap().len(), TASKS * PER_TASK);

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn off_thread_append_failure_rolls_back_and_keeps_the_leaf() {
    let dir = temp_dir("off-thread-failure");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let first_id = session.append_message(user_message("first")).unwrap();
    let path = session.path().to_path_buf();
    let session = Arc::new(tokio::sync::Mutex::new(session));
    let before = std::fs::read(&path).unwrap();

    {
        let mut guard = session.lock().await;
        guard.fail_next_append_for_test(AppendFailure::PartialWrite(10));
    }
    let error = SessionManager::append_message_off_thread(&session, user_message("second"))
        .await
        .expect_err("the injected failure propagates through the blocking task");
    assert!(
        error
            .to_string()
            .contains("injected session append failure"),
        "the original error is preserved: {error}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "a failed partial write is truncated back to the previous length"
    );
    {
        let guard = session.lock().await;
        assert_eq!(
            guard.leaf_id(),
            Some(first_id.as_str()),
            "a failed append never commits the in-memory leaf"
        );
    }

    // The failed append is retryable and does not duplicate the transcript.
    let third_id = SessionManager::append_message_off_thread(&session, user_message("third"))
        .await
        .expect("a later append succeeds");
    assert_ne!(first_id, third_id);
    assert_eq!(session_user_texts(&path), vec!["first", "third"]);

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn off_thread_append_leaves_the_async_runtime_responsive() {
    // The default `#[tokio::test]` runtime is single-threaded: a synchronous
    // sleep in the append path would starve this task entirely.
    let dir = temp_dir("off-thread-responsive");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    session.stall_next_append_for_test(Duration::from_millis(200));
    let path = session.path().to_path_buf();
    let session = Arc::new(tokio::sync::Mutex::new(session));

    let append = tokio::spawn({
        let session = Arc::clone(&session);
        async move { SessionManager::append_message_off_thread(&session, user_message("slow")).await }
    });
    // Let the spawned task submit its blocking work, then count how often the
    // async task gets polled while the blocking write is stalled.
    tokio::task::yield_now().await;
    let mut ticks = 0usize;
    while !append.is_finished() {
        ticks += 1;
        tokio::task::yield_now().await;
    }
    let id = append
        .await
        .expect("append task joins")
        .expect("append succeeds");
    assert!(!id.is_empty());
    assert!(
        ticks > 10,
        "the async runtime kept running while the blocking write was stalled (ticks={ticks})"
    );
    assert_eq!(session_user_texts(&path), vec!["slow"]);

    std::fs::remove_dir_all(&dir).ok();
}

/// A PAGED open must repair a torn trailing line before appending: a crash can
/// leave the last entry's bytes without their newline, and appending raw JSON
/// onto that line joins the two records — both then become unparseable on
/// every later load (the full-open path repairs the tail; the paged path used
/// to skip the repair it never ran).
#[test]
fn paged_open_repairs_a_torn_trailing_line_before_appending() {
    let dir = temp_dir("paged-torn-tail");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    for index in 0..60 {
        session
            .append_message(user_message(&format!(
                "message {index} {}",
                "x".repeat(2000)
            )))
            .unwrap();
    }
    let path = session.path().to_path_buf();
    drop(session);
    // Simulate the crash between the entry's line and its newline.
    let length = std::fs::metadata(&path).unwrap().len();
    assert!(length > 0);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(length - 1)
        .unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap().last(),
        Some(&b'}'),
        "the fixture must end on a complete record without its newline"
    );

    let mut paged = SessionManager::open_paged(&path, 4 * 1024, 8).expect("paged open");
    assert!(paged.is_paged(), "the fixture must exceed the page caps");
    let leaf = paged.leaf_id().expect("resident leaf").to_owned();
    paged
        .append_message(user_message("appended-after-torn-tail"))
        .expect("append after a paged open");
    drop(paged);

    let full = SessionManager::open(&path).expect("full open");
    assert!(
        full.entry(&leaf).is_some(),
        "the torn entry must stay loadable after the tail repair"
    );
    let texts: Vec<String> = full
        .build_context_entries()
        .expect("context")
        .iter()
        .map(text_of)
        .collect();
    assert!(
        texts.iter().any(|text| text == "appended-after-torn-tail"),
        "the appended entry must parse instead of joining the torn line: {texts:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// L1: the manager's own REOPEN path (a cached append handle that was dropped
/// or invalidated) must repair a torn tail before appending. The documented
/// behavior lived only on the full-open and paged-open loaders, so a manager
/// that had already dropped its handle could glue a fresh row onto an
/// unterminated one.
#[test]
fn reopen_repairs_a_torn_trailing_line_before_appending() {
    let dir = temp_dir("reopen-torn-tail");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    session.append_message(user_message("before")).unwrap();
    let path = session.path().to_path_buf();
    // Drop the cached handle so the next append takes the reopen path, then
    // tear the tail by one byte (the crash window the repair covers).
    session.drop_append_handle_for_test();
    let length = std::fs::metadata(&path).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(length - 1)
        .unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap().last(),
        Some(&b'}'),
        "the fixture must end on a complete record without its newline"
    );
    session
        .append_message(user_message("after-reopen"))
        .expect("append through the reopen path");
    drop(session);

    let full = SessionManager::open(&path).expect("full open");
    let texts: Vec<String> = full
        .build_context_entries()
        .expect("context")
        .iter()
        .map(text_of)
        .collect();
    assert!(
        texts.iter().any(|text| text == "before"),
        "the torn entry must survive: {texts:?}"
    );
    assert!(
        texts.iter().any(|text| text == "after-reopen"),
        "the appended entry must parse: {texts:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// D10: directory disk usage is metadata-only
// ---------------------------------------------------------------------------

/// `disk_usage` counts the `.jsonl` regular files and sums their lengths from
/// directory metadata. A file whose CONTENT is not a valid session still
/// counts (a header/peek scanner would reject it), which pins "never reads
/// file contents"; directories with a `.jsonl` extension are ignored.
#[test]
fn session_disk_usage_never_reads_file_contents() {
    let dir = temp_dir("disk-usage");
    let mut first = SessionManager::create("C:/repo", &dir).unwrap();
    first.append_message(user_message("first session")).unwrap();
    let mut second = SessionManager::create("C:/repo", &dir).unwrap();
    second
        .append_message(user_message("second session"))
        .unwrap();

    // Content-invalid session file: only a metadata-only scan can count it.
    let bogus = dir.join("bogus.jsonl");
    std::fs::write(&bogus, b"this is not a session file").unwrap();
    // A directory with the `.jsonl` extension is not a session file.
    std::fs::create_dir_all(dir.join("nested.jsonl")).unwrap();
    // Non-session extension is ignored.
    std::fs::write(dir.join("notes.txt"), b"ignored").unwrap();

    let usage = SessionManager::disk_usage(&dir);
    assert_eq!(usage.sessions, 3, "two sessions plus the bogus .jsonl file");
    let expected_bytes: u64 = [
        first.path().to_path_buf(),
        second.path().to_path_buf(),
        bogus.clone(),
    ]
    .iter()
    .map(|path| std::fs::metadata(path).unwrap().len())
    .sum();
    assert_eq!(usage.bytes, expected_bytes);

    let missing = SessionManager::disk_usage(&dir.join("does-not-exist"));
    assert_eq!((missing.sessions, missing.bytes), (0, 0));
    std::fs::remove_dir_all(&dir).ok();
}

/// `append_compaction` stores the same replayed system checkpoint whether it
/// walks the projection or the system-only entry view — WITHOUT materializing
/// the conversation.
///
/// The old implementation built a full `SessionProjection` (one clone of every
/// user/assistant/toolResult message) just to replay the system messages into
/// the compaction entry. This pins both halves: the checkpoint bytes are
/// unchanged, and `projection_build_count` does not move across the append.
#[test]
fn compaction_checkpoint_replays_system_entries_without_building_the_projection() {
    fn system_message(text: &str, timestamp: u64) -> Message {
        Message::System(UserMessage {
            role: UserRole::System,
            content: vec![ContentBlock::Text(TextContent {
                text: text.to_owned(),
                text_signature: None,
            })],
            tools_added: None,
            tools_removed: None,
            sections: None,
            timestamp,
        })
    }

    let mut session = SessionManager::in_memory("C:/repo", None).unwrap();
    session
        .append_message(system_message("base prompt", 1))
        .unwrap();
    session.append_message(user_message("hi")).unwrap();
    session
        .append_message(assistant_message("hello", StopReason::Stop))
        .unwrap();
    // A mid-conversation prompt update: the checkpoint is the REPLAY of both
    // system messages, not just the newest one.
    session
        .append_message(system_message("later instructions", 2))
        .unwrap();

    let expected = {
        let projection = session.build_session_projection().unwrap();
        pir::session_manager::projection::current_system_message(&projection.messages)
            .expect("the fixture carries system messages")
    };
    let builds_before = session.projection_build_count();

    session
        .append_compaction("summary", None, 100, None)
        .unwrap();

    assert_eq!(
        session.projection_build_count(),
        builds_before,
        "append_compaction must not materialize the transcript projection"
    );
    let entries = session.entries();
    let compaction = entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            FileEntry::Compaction(inner) => Some(inner),
            _ => None,
        })
        .expect("the compaction entry was appended");
    // The checkpoint's timestamp is deliberately the compaction's own stamp
    // (`ms_from_iso(&timestamp)`), not the replayed message's first timestamp;
    // every other field is the same replay the projection would produce.
    let stored = compaction
        .system_message
        .as_ref()
        .expect("the compaction stored a checkpoint");
    assert_eq!(
        stored.content, expected.content,
        "same replayed prompt text"
    );
    assert_eq!(stored.sections, expected.sections, "same sections");
    assert_eq!(stored.tools_added, expected.tools_added, "same tools");
    assert_eq!(
        stored.tools_removed, expected.tools_removed,
        "same removed tools"
    );
    assert!(stored.timestamp > 0, "the checkpoint carries a stamp");
    let text = stored.content.as_str();
    assert!(text.contains("base prompt"), "{text}");
    assert!(text.contains("later instructions"), "{text}");
}

/// `last_assistant_text` reads the same answer as the projection, including a
/// context-edit replacement, and does not materialize the transcript.
#[test]
fn last_assistant_text_matches_the_projection_without_building_it() {
    let mut session = SessionManager::in_memory("C:/repo", None).unwrap();
    session.append_message(user_message("q1")).unwrap();
    session
        .append_message(assistant_message("first answer", StopReason::Stop))
        .unwrap();
    session.append_message(user_message("q2")).unwrap();
    let second = session
        .append_message(assistant_message("second answer", StopReason::Stop))
        .unwrap();
    session
        .append_context_edit(&second, Some(serde_json::json!("rewritten answer")))
        .unwrap();
    session.append_message(user_message("q3")).unwrap();

    let expected = {
        let projection = session.build_session_projection().unwrap();
        projection
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Assistant(assistant) => Some(
                    assistant
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text(text) => Some(text.text.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .expect("an assistant message")
    };
    assert_eq!(expected, "rewritten answer");

    let builds_before = session.projection_build_count();
    assert_eq!(
        session.last_assistant_text().as_deref(),
        Some("rewritten answer")
    );
    assert_eq!(
        session.projection_build_count(),
        builds_before,
        "last_assistant_text must not build the projection"
    );

    // `replacement: null` removes the newest assistant from context, so the
    // read falls back to the earlier answer instead of returning the omitted
    // one or None.
    let mut omitted = SessionManager::in_memory("C:/repo", None).unwrap();
    omitted.append_message(user_message("q1")).unwrap();
    omitted
        .append_message(assistant_message("kept answer", StopReason::Stop))
        .unwrap();
    let dropped = omitted
        .append_message(assistant_message("dropped answer", StopReason::Stop))
        .unwrap();
    omitted.append_context_edit(&dropped, None).unwrap();
    assert_eq!(
        omitted.last_assistant_text().as_deref(),
        Some("kept answer")
    );
}

/// Upstream `getLastAssistantText` (`agent-session.ts:4564-4587`) reports the
/// last assistant message that either ENDED NORMALLY (`stopReason: "stop"`)
/// or carries text. A tool-call-only turn (`toolUse`, no text) and a failed
/// turn are skipped — the search continues to the previous reply. The RPC
/// `get_last_assistant_text` command reads this.
#[test]
fn last_assistant_text_skips_a_text_less_tool_turn_and_keeps_searching() {
    let mut session = SessionManager::in_memory("C:/repo", None).unwrap();
    session.append_message(user_message("q1")).unwrap();
    session
        .append_message(assistant_message("first answer", StopReason::Stop))
        .unwrap();
    session.append_message(user_message("q2")).unwrap();
    // Tool-call-only turn: no text block, stopReason `toolUse`.
    let tool_turn = Message::Assistant(AssistantMessage {
        content: vec![ContentBlock::ToolCall(ToolCall {
            id: "call-1".to_owned(),
            name: "bash".to_owned(),
            arguments: [("command".to_owned(), serde_json::json!("true"))]
                .into_iter()
                .collect(),
            thought_signature: None,
            namespace: None,
            arguments_error: None,
        })],
        stop_reason: StopReason::ToolUse,
        timestamp: pir::ai::util::now_ms(),
        ..Default::default()
    });
    session.append_message(tool_turn).unwrap();
    assert_eq!(
        session.last_assistant_text().as_deref(),
        Some("first answer"),
        "a text-less tool turn must not erase the previous reply"
    );

    // A failed turn is skipped the same way.
    let mut failed = SessionManager::in_memory("C:/repo", None).unwrap();
    failed.append_message(user_message("q1")).unwrap();
    failed
        .append_message(assistant_message("good answer", StopReason::Stop))
        .unwrap();
    failed
        .append_message(Message::Assistant(AssistantMessage {
            content: Vec::new(),
            stop_reason: StopReason::Error,
            timestamp: pir::ai::util::now_ms(),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(
        failed.last_assistant_text().as_deref(),
        Some("good answer"),
        "a failed text-less turn must fall back to the previous reply"
    );

    // A NORMAL stop without text stays the last reply (upstream's explicit
    // rule): the search must not step past it.
    let mut normal_empty = SessionManager::in_memory("C:/repo", None).unwrap();
    normal_empty.append_message(user_message("q1")).unwrap();
    normal_empty
        .append_message(assistant_message("older answer", StopReason::Stop))
        .unwrap();
    normal_empty
        .append_message(Message::Assistant(AssistantMessage {
            content: Vec::new(),
            stop_reason: StopReason::Stop,
            timestamp: pir::ai::util::now_ms(),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(
        normal_empty.last_assistant_text(),
        None,
        "a normally-stopped empty reply is still the last reply"
    );
}

// ---------------------------------------------------------------------------
// Linear paged prompt context (print's widen-free full transcript)
// ---------------------------------------------------------------------------

/// Serialize entries (header first) into a v3 JSONL session file.
fn write_session_file(path: &std::path::Path, entries: &[FileEntry]) {
    let mut text = String::new();
    for entry in entries {
        text.push_str(&serde_json::to_string(entry).unwrap());
        text.push('\n');
    }
    std::fs::write(path, text).unwrap();
}

fn message_entry(id: &str, parent: Option<&str>, message: Message) -> FileEntry {
    FileEntry::Message(MessageEntry {
        id: id.to_owned(),
        parent_id: parent.map(str::to_owned),
        timestamp: "2026-01-01T00:00:00.000Z".to_owned(),
        message: StoredMessage::from(message),
    })
}

#[test]
fn paged_prompt_context_equals_the_full_projection_and_keeps_the_manager_paged() {
    let dir = temp_dir("paged-prompt-context");
    let mut session = SessionManager::create(dir.to_string_lossy().as_ref(), &dir).unwrap();
    for index in 0..24 {
        session
            .append_message(user_message(&format!("user {index} {}", "u".repeat(300))))
            .unwrap();
        session
            .append_message(assistant_message(
                &format!("assistant {index} {}", "a".repeat(300)),
                StopReason::Stop,
            ))
            .unwrap();
    }
    let path = session.path().to_path_buf();
    let mut paged = SessionManager::open_paged(&path, 2 * 1024, 4).expect("paged open");
    assert!(paged.is_paged(), "the fixture must leave a skipped prefix");
    // A prompt appended while paged must be part of the streamed context,
    // exactly like the projection-based path that appends before projecting.
    paged
        .append_message(user_message("appended while paged"))
        .unwrap();

    let builds_before = paged.projection_build_count();
    let context = paged
        .build_paged_prompt_context()
        .expect("stream the paged context")
        .expect("a linear session is supported");
    assert!(
        paged.is_paged(),
        "the streaming builder must not widen the manager"
    );
    assert_eq!(
        paged.projection_build_count(),
        builds_before,
        "the streaming builder must not materialize a SessionProjection"
    );

    let full = SessionManager::open(&path)
        .expect("full open")
        .build_session_projection()
        .expect("full projection");
    assert_eq!(context.messages.len(), full.messages.len());
    assert_eq!(context.messages, full.messages);
    assert_eq!(
        text_of(context.messages.last().expect("last message")),
        "appended while paged"
    );
}

#[test]
fn paged_prompt_context_refuses_a_branched_session() {
    let dir = temp_dir("paged-prompt-branch");
    let path = dir.join("branch.jsonl");
    let header = FileEntry::Session(SessionHeader::new(
        "branch-session",
        dir.to_string_lossy().as_ref(),
        "2026-01-01T00:00:00.000Z".to_owned(),
    ));
    write_session_file(
        &path,
        &[
            header,
            message_entry("m1", None, user_message(&"root ".repeat(800))),
            message_entry(
                "m2",
                Some("m1"),
                assistant_message("main line", StopReason::Stop),
            ),
            message_entry(
                "m3",
                Some("m1"),
                assistant_message("side branch", StopReason::Stop),
            ),
        ],
    );
    let paged = SessionManager::open_paged(&path, 2 * 1024, 2).expect("paged open");
    assert!(paged.is_paged());
    assert!(
        paged
            .build_paged_prompt_context()
            .expect("scan the session")
            .is_none(),
        "a branch must take the widening fallback"
    );
}

#[test]
fn paged_prompt_context_refuses_a_context_edit_session() {
    let dir = temp_dir("paged-prompt-edit");
    let path = dir.join("edit.jsonl");
    let header = FileEntry::Session(SessionHeader::new(
        "edit-session",
        dir.to_string_lossy().as_ref(),
        "2026-01-01T00:00:00.000Z".to_owned(),
    ));
    let edit = FileEntry::ContextEdit(ContextEditEntry {
        id: "e1".to_owned(),
        parent_id: Some("m2".to_owned()),
        timestamp: "2026-01-01T00:00:00.000Z".to_owned(),
        target_id: "m1".to_owned(),
        replacement: None,
    });
    write_session_file(
        &path,
        &[
            header,
            message_entry("m1", None, user_message(&"root ".repeat(800))),
            message_entry(
                "m2",
                Some("m1"),
                assistant_message("answer", StopReason::Stop),
            ),
            edit,
        ],
    );
    let paged = SessionManager::open_paged(&path, 2 * 1024, 2).expect("paged open");
    assert!(paged.is_paged());
    assert!(
        paged
            .build_paged_prompt_context()
            .expect("scan the session")
            .is_none(),
        "a context edit must take the widening fallback"
    );
}

/// The JSON transcript view serializes the SAME values as the projection
/// without materializing its aggregate `Vec<Message>`.
///
/// `AgentSession::transcript_json` (RPC `get_messages`, SDK `transcript_json`,
/// `/export`) used to build the whole projection and then serialize the
/// clone. The fast walk must keep the exact upstream message objects for plain
/// message entries, context-edit replacements, custom messages and compaction
/// checkpoints.
#[test]
fn context_json_matches_the_projection_without_materializing_it() {
    let mut session = SessionManager::in_memory("C:/repo", None).unwrap();
    let first_user = session
        .append_message(user_message("first question"))
        .unwrap();
    session
        .append_message(assistant_message("first answer", StopReason::Stop))
        .unwrap();
    session
        .append_message(user_message("second question"))
        .unwrap();
    let edited = session
        .append_message(assistant_message("second answer", StopReason::Stop))
        .unwrap();
    session
        .append_context_edit(&edited, Some(serde_json::json!("rewritten answer")))
        .unwrap();
    session
        .append_custom_message_entry(
            "test.custom",
            serde_json::json!([{ "type": "text", "text": "custom payload" }]),
            false,
            None,
        )
        .unwrap();
    // A compaction cuts the retained range to `first_user` onward and replays
    // its summary + stored system message.
    session
        .append_compaction("compacted summary", Some(&first_user), 10, None)
        .unwrap();
    session
        .append_message(user_message("after compaction"))
        .unwrap();

    let projection = session.build_session_projection().unwrap();
    let expected: Vec<serde_json::Value> = projection
        .messages
        .iter()
        .map(|message| serde_json::to_value(message).unwrap())
        .collect();
    let actual = pir::session_manager::projection::build_session_context_json(
        session.resident_entries(),
        session.leaf_id(),
        true,
    );
    assert_eq!(actual, expected);
}

/// The direct stored-message fast path (no `Message` clone) stays
/// byte-identical on the common compaction-free transcript shape.
#[test]
fn context_json_matches_a_plain_projection_too() {
    let mut session = SessionManager::in_memory("C:/repo", None).unwrap();
    session.append_message(user_message("q1")).unwrap();
    session
        .append_message(assistant_message("a1", StopReason::Stop))
        .unwrap();
    session.append_message(user_message("q2")).unwrap();

    let projection = session.build_session_projection().unwrap();
    let expected: Vec<serde_json::Value> = projection
        .messages
        .iter()
        .map(|message| serde_json::to_value(message).unwrap())
        .collect();
    assert_eq!(
        pir::session_manager::projection::build_session_context_json(
            session.resident_entries(),
            session.leaf_id(),
            true,
        ),
        expected
    );
}

// ---------------------------------------------------------------------------
// Foreign-file context edits on summary targets (regression: full_messages_json)
// ---------------------------------------------------------------------------

/// A text-only model for projection-only sessions: these fixtures never run a
/// provider, so the catalog entry only has to exist.
fn projection_only_model() -> Model {
    Model {
        id: "fixture-model".into(),
        name: "Fixture model".into(),
        api: "fixture-api".into(),
        provider: "fixture".into(),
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

/// Open a hand-written session file through the public `AgentSession` read
/// path (`SessionManager::open` + `full_messages_json`).
fn full_view_agent(dir: &Path, path: &Path) -> AgentSession {
    AgentSession::new_with_agent_dir(
        AgentSessionConfig {
            provider_registry: Arc::new(ProviderRegistry::default()),
            model: projection_only_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: Default::default(),
            session: Some(SessionManager::open(path).expect("open the foreign session file")),
            compaction: None,
            max_turns: 4,
            performance: Default::default(),
            system_prompt: None,
            cwd: Some(dir.to_path_buf()),
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: Some(false),
        },
        dir,
    )
}

/// The foreign/imported file shape at the heart of the regression: a kept user
/// message, a compaction (with a stored system replay), a branch summary, and
/// one `context_edit` per summary target.
///
/// `append_context_edit` refuses compaction/branch-summary targets, so this
/// can only arrive through a hand-written or foreign session file — exactly
/// what `SessionManager::open` parses here. `replacement` is shared by both
/// edits: `None` is the `replacement: null` (omit) shape; `Some` the string
/// replacement shape.
fn foreign_summary_edit_entries(dir: &Path, replacement: Option<&str>) -> Vec<FileEntry> {
    let replacement = replacement.map(|text| ContextEditReplacement {
        content: serde_json::json!(text),
    });
    vec![
        FileEntry::Session(SessionHeader::new(
            "11111111-1111-4111-8111-111111111111",
            dir.to_string_lossy().as_ref(),
            "2026-01-01T00:00:00.000Z".to_owned(),
        )),
        message_entry("m1", None, user_message("kept question")),
        FileEntry::Compaction(CompactionEntry {
            id: "c1".to_owned(),
            parent_id: Some("m1".to_owned()),
            timestamp: "2026-01-01T00:00:01.000Z".to_owned(),
            summary: "compacted away".to_owned(),
            // `m1` stays retained, so the fixture keeps a real message beside
            // the summary records.
            first_kept_entry_id: "m1".to_owned(),
            first_kept_entry_index: None,
            tokens_before: 100,
            details: None,
            usage: None,
            from_hook: Some(false),
            system_message: Some(StoredSystemMessage {
                role: pir::session_manager::types::SystemRole::System,
                content: "checkpoint system prompt".to_owned(),
                sections: None,
                tools_added: None,
                tools_removed: None,
                timestamp: 1,
            }),
        }),
        FileEntry::BranchSummary(BranchSummaryEntry {
            id: "b1".to_owned(),
            parent_id: Some("c1".to_owned()),
            timestamp: "2026-01-01T00:00:02.000Z".to_owned(),
            from_id: "m1".to_owned(),
            summary: "branch summarized away".to_owned(),
            details: None,
            usage: None,
            from_hook: Some(false),
        }),
        FileEntry::ContextEdit(ContextEditEntry {
            id: "e1".to_owned(),
            parent_id: Some("b1".to_owned()),
            timestamp: "2026-01-01T00:00:03.000Z".to_owned(),
            target_id: "c1".to_owned(),
            replacement: replacement.clone(),
        }),
        FileEntry::ContextEdit(ContextEditEntry {
            id: "e2".to_owned(),
            parent_id: Some("e1".to_owned()),
            timestamp: "2026-01-01T00:00:04.000Z".to_owned(),
            target_id: "b1".to_owned(),
            replacement,
        }),
    ]
}

/// REGRESSION: `full_messages_json` (`session.messages`, upstream
/// `sessionEntryToContextMessages`) must apply a `replacement: null` context
/// edit to EVERY entry kind, not only the message/custom shapes its per-role
/// writer knows.
///
/// A hand-written file can target a compaction or branch_summary entry with
/// such an edit (`append_context_edit` refuses both targets), and the full
/// view used to keep the `compactionSummary`/`branchSummary` records the LLM
/// projection and `message_count` had already dropped — the full view and
/// `get_messages` disagreed about what the session still contains.
#[tokio::test]
async fn full_messages_json_applies_null_context_edits_to_summary_targets() {
    let dir = temp_dir("full-view-foreign-summary-null");

    let path = dir.join("null-edit.jsonl");
    write_session_file(&path, &foreign_summary_edit_entries(&dir, None));
    let agent = full_view_agent(&dir, &path);

    let full = agent.full_messages_json().await;
    let transcript = agent.transcript_json().await;
    let count = agent.message_count().await;

    // The null edits remove the compaction (its stored system replay AND its
    // summary record) and the branch summary; only the kept user message
    // survives.
    assert_eq!(
        count, 1,
        "message_count drops both summary targets: {full:#?}"
    );
    assert_eq!(
        full.len(),
        count,
        "the full view emits exactly the projected message count: {full:#?}"
    );
    assert_eq!(
        full, transcript,
        "with both summary entries omitted, the full view is the one kept record"
    );
    assert!(
        full.iter()
            .all(|record| record["role"] != "compactionSummary"),
        "a null-edited compaction contributes no compactionSummary record: {full:#?}"
    );
    assert!(
        full.iter().all(|record| record["role"] != "branchSummary"),
        "a null-edited branch summary contributes no branchSummary record: {full:#?}"
    );
    let dumped = serde_json::to_string(&full).unwrap();
    for dropped in [
        "compacted away",
        "branch summarized away",
        "checkpoint system prompt",
    ] {
        assert!(
            !dumped.contains(dropped),
            "the null-edited summary text {dropped:?} leaked into the full view: {full:#?}"
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// The same foreign shape with a string replacement on both summary targets:
/// the loader accepts it, the full view keeps both records (and its count
/// matches the other projections) instead of panicking, and the content
/// semantics stay those of `apply_context_edit` — content edits land only on
/// the editable `user`/`assistant`/`toolResult`/`custom` roles, so a
/// `compactionSummary`/`branchSummary` record keeps its stored `summary`
/// even though the LLM-flattened `transcript_json` rewrites its framed text.
#[tokio::test]
async fn full_messages_json_keeps_string_edited_summary_targets() {
    let dir = temp_dir("full-view-foreign-summary-string");

    let path = dir.join("string-edit.jsonl");
    write_session_file(
        &path,
        &foreign_summary_edit_entries(&dir, Some("replacement text")),
    );
    let agent = full_view_agent(&dir, &path);

    let full = agent.full_messages_json().await;
    let transcript = agent.transcript_json().await;
    let count = agent.message_count().await;

    // Compaction: system replay + compactionSummary. Kept user message: 1.
    // Branch summary: 1.
    assert_eq!(
        count, 4,
        "non-null edits keep every retained record: {full:#?}"
    );
    assert_eq!(
        full.len(),
        count,
        "the full view still matches the projected count: {full:#?}"
    );
    assert_eq!(
        transcript.len(),
        count,
        "the LLM projection agrees on the count: {transcript:#?}"
    );

    let compaction = full
        .iter()
        .find(|record| record["role"] == "compactionSummary")
        .unwrap_or_else(|| panic!("the string edit must keep the record, not panic: {full:#?}"));
    assert_eq!(
        compaction["summary"], "compacted away",
        "apply_context_edit leaves the compactionSummary summary untouched: {full:#?}"
    );
    assert!(
        full.iter().any(|record| record["role"] == "system"),
        "the compaction's stored system replay is still emitted: {full:#?}"
    );
    let branch = full
        .iter()
        .find(|record| record["role"] == "branchSummary")
        .unwrap_or_else(|| panic!("the string edit must keep the record, not panic: {full:#?}"));
    assert_eq!(
        branch["summary"], "branch summarized away",
        "apply_context_edit leaves the branchSummary summary untouched: {full:#?}"
    );

    // The LLM projection DOES apply the replacement content to the framed
    // summary user messages; the full view keeps the upstream record shape.
    let transcript_dump = serde_json::to_string(&transcript).unwrap();
    assert!(
        transcript_dump.contains("replacement text"),
        "the projection rewrites summary content: {transcript:#?}"
    );
    assert!(
        !serde_json::to_string(&full)
            .unwrap()
            .contains("replacement text"),
        "the full view never writes replacement content into a summary record: {full:#?}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// The projection fixture shared by the tail and page boundary tests: one of
/// each shape whose count or content a window edge must respect:
///
/// - a stored system prompt, replayed by the compaction entry, so that entry
///   contributes TWO messages (system + framed summary) — the only shape where
///   a boundary can land between messages of the same entry;
/// - an excluded (`!!`) bash record (in the transcript, out of the context);
/// - a branch summary (framed user message);
/// - a context edit with `replacement: null` (entry omitted entirely);
/// - a context edit with a string replacement (rewritten content).
fn context_boundary_fixture() -> SessionManager {
    fn system_message(text: &str, timestamp: u64) -> Message {
        Message::System(UserMessage {
            role: UserRole::System,
            content: vec![ContentBlock::Text(TextContent {
                text: text.to_owned(),
                text_signature: None,
            })],
            tools_added: None,
            tools_removed: None,
            sections: None,
            timestamp,
        })
    }

    let mut session = SessionManager::in_memory("C:/repo", None).unwrap();
    // The base prompt is pruned by the compaction below, which REPLAYS it as
    // its checkpoint: that is what makes the compaction contribute 2 messages.
    session
        .append_message(system_message("base prompt", 1))
        .unwrap();
    let first_user = session
        .append_message(user_message("first question"))
        .unwrap();
    session
        .append_message(assistant_message("first answer", StopReason::Stop))
        .unwrap();
    // Abandon the first answer and record the branch summary on the path.
    session
        .branch_with_summary(
            Some(&first_user),
            "abandoned branch summary",
            None,
            None,
            None,
        )
        .unwrap();
    session
        .append_message(user_message("second question"))
        .unwrap();
    let edited = session
        .append_message(assistant_message("second answer", StopReason::Stop))
        .unwrap();
    session
        .append_context_edit(&edited, Some(serde_json::json!("rewritten answer")))
        .unwrap();
    // `replacement: null` omits the entry from the model context entirely.
    let omitted = session
        .append_message(user_message("omitted question"))
        .unwrap();
    session.append_context_edit(&omitted, None).unwrap();
    // A `!!` record stays in the transcript but out of the context.
    session
        .append_bash_execution(pir::session_manager::BashExecutionRecord {
            command: "echo !!",
            output: "excluded output",
            exit_code: Some(0),
            cancelled: false,
            truncated: false,
            full_output_path: None,
            full_output_error: None,
            exclude_from_context: true,
            timestamp: 1,
        })
        .unwrap();
    session
        .append_custom_message_entry(
            "test.custom",
            serde_json::json!([{ "type": "text", "text": "custom payload" }]),
            false,
            None,
        )
        .unwrap();
    session
        .append_compaction("compacted summary", Some(&first_user), 10, None)
        .unwrap();
    session
        .append_message(user_message("after compaction"))
        .unwrap();
    session
}

/// The windowed builder is the full builder's suffix for EVERY boundary,
/// including limits that cut INSIDE a multi-message entry (see
/// [`context_boundary_fixture`] for the shapes it covers).
#[test]
fn context_json_tail_matches_the_full_suffix_at_every_boundary() {
    let session = context_boundary_fixture();

    let full = pir::session_manager::projection::build_session_context_json(
        session.resident_entries(),
        session.leaf_id(),
        true,
    );
    assert!(
        full.len() > 3,
        "fixture must span several entries: {}",
        full.len()
    );
    // The compaction entry is FIRST in the projection and contributes both its
    // system checkpoint and its framed summary: the boundary fixture exists.
    assert_eq!(full[0]["role"], serde_json::json!("system"), "{}", full[0]);
    assert!(
        full[1].to_string().contains("compacted summary"),
        "the compaction entry must contribute a second (summary) message: {}",
        full[1]
    );
    // The excluded bash record and the `replacement: null` entry are nowhere.
    let all_text = serde_json::Value::Array(full.clone()).to_string();
    assert!(
        !all_text.contains("excluded output"),
        "excluded bash leaked"
    );
    assert!(!all_text.contains("omitted question"), "null edit leaked");
    // The framed summaries and the rewritten content ARE in the projection.
    assert!(all_text.contains("abandoned branch summary"));
    assert!(all_text.contains("rewritten answer"));

    for limit in 1..=full.len() + 1 {
        let (total, tail) = pir::session_manager::projection::build_session_context_json_tail(
            session.resident_entries(),
            session.leaf_id(),
            true,
            limit,
        );
        assert_eq!(total, full.len(), "limit {limit}");
        let start = full.len().saturating_sub(limit);
        assert_eq!(
            tail,
            full[start..].to_vec(),
            "the tail must be the full builder's suffix (limit {limit})"
        );
    }
    // The BOUNDARY branch (a window start INSIDE an entry's message run) is
    // exercised by `limit = full.len() - 1`: the tail begins at the compaction
    // entry's SECOND message, which only the scratch-and-drop path produces.
    let (total, boundary_tail) = pir::session_manager::projection::build_session_context_json_tail(
        session.resident_entries(),
        session.leaf_id(),
        true,
        full.len() - 1,
    );
    assert_eq!(total, full.len());
    assert_eq!(boundary_tail, full[1..].to_vec());
    assert!(
        boundary_tail[0].to_string().contains("compacted summary"),
        "the boundary window must start at the summary, not the system message"
    );
    assert_ne!(boundary_tail[0], full[0]);

    // `limit == 0` is the empty tail — the plain meaning of "no messages".
    let (total, empty_tail) = pir::session_manager::projection::build_session_context_json_tail(
        session.resident_entries(),
        session.leaf_id(),
        true,
        0,
    );
    assert_eq!(total, full.len());
    assert!(
        empty_tail.is_empty(),
        "limit 0 must not sneak a message through: {empty_tail:?}"
    );
    // `AgentSession::message_count` uses the manager's dedicated count over
    // the same walk; it must agree with both the serialized projection and
    // the metadata vector it replaced.
    let metadata_total: usize = session
        .projection_entry_meta()
        .iter()
        .map(|entry| entry.message_count)
        .sum();
    assert_eq!(metadata_total, full.len());
    assert_eq!(
        session.projected_message_count_for_leaf(session.leaf_id()),
        metadata_total,
        "the projection count must match the per-entry metadata sum"
    );
}

/// [`build_session_context_json_page`] is the full builder's `[start, end)`
/// slice at EVERY boundary, for both anchors.
///
/// Pins the paging contract phone `load-earlier-messages` relies on: the
/// returned `total`/`start`/`end` are the ABSOLUTE index space of
/// `build_session_context_json`, a page never exceeds `limit` messages (and
/// never drops below one on a non-empty index space, `limit == 0` included),
/// and cutting inside a multi-message entry (the compaction checkpoint)
/// yields the same bytes as slicing the full projection.
#[test]
fn context_json_page_matches_the_full_slice_at_every_boundary() {
    use pir::session_manager::projection::{
        build_session_context_json_page, ContextJsonPage, PageEnd,
    };

    let session = context_boundary_fixture();
    let full = pir::session_manager::projection::build_session_context_json(
        session.resident_entries(),
        session.leaf_id(),
        true,
    );
    let total = full.len();
    assert!(total > 3, "fixture must span several entries: {total}");
    // INDEPENDENT ORACLE for the page/full JSON walk: the typed projection
    // materializes `Message`s through the same retention rules but its own
    // serialization tail (`build_session_projection`), so a drift in the
    // shared push helper that made page and full wrong in the same way would
    // still show up here.
    let projection = session.build_session_projection().expect("projection");
    let projection_json: Vec<serde_json::Value> = projection
        .messages
        .iter()
        .map(|message| serde_json::to_value(message).expect("projection message json"))
        .collect();
    assert_eq!(
        full, projection_json,
        "the full context JSON must equal the typed projection's messages"
    );
    let limits = [0usize, 1, 2, 3, 7, 60, 200, total + 1];
    let page = |end: PageEnd, limit: usize| -> ContextJsonPage {
        build_session_context_json_page(
            session.resident_entries(),
            session.leaf_id(),
            true,
            end,
            limit,
        )
    };

    for limit in limits {
        for before in 0..=total + 1 {
            let page = page(PageEnd::Before(before), limit);
            let label = format!("before {before} limit {limit}");
            assert_eq!(page.total, total, "{label}");
            assert_eq!(page.end, before.min(total), "{label}");
            assert_eq!(page.start, page.end.saturating_sub(limit.max(1)), "{label}");
            assert_eq!(
                page.messages,
                full[page.start..page.end].to_vec(),
                "the page must be the full builder's slice ({label})"
            );
            assert_eq!(
                page.messages.as_slice(),
                &projection_json[page.start..page.end],
                "the page must be the typed projection's slice ({label})"
            );
            assert_eq!(page.messages.len(), page.end - page.start, "{label}");
        }
    }

    // `FromTail(skip)` ends `skip` messages before the newest one: the same
    // interval `Before(total - skip)` asks for (clamped at zero).
    for skip in [0usize, 1, 2, 3, 7, 60, total, total + 5] {
        for limit in limits {
            let from_tail = page(PageEnd::FromTail(skip), limit);
            let anchored = page(PageEnd::Before(total.saturating_sub(skip)), limit);
            assert_eq!(
                from_tail, anchored,
                "FromTail({skip}) must equal Before(total - skip) (limit {limit})"
            );
            assert_eq!(from_tail.end, total.saturating_sub(skip), "skip {skip}");
        }
    }

    // The fixture really exercises the boundary branch: a one-message window
    // ending after the compaction's FIRST message starts at index 1 (the
    // framed summary), which only the scratch-and-drain path produces.
    let inside = page(PageEnd::Before(2), 1);
    assert_eq!((inside.start, inside.end), (1, 2));
    assert_eq!(inside.messages, full[1..2].to_vec());
    assert!(
        inside.messages[0].to_string().contains("compacted summary"),
        "a boundary page must start at the summary, not the checkpoint: {:?}",
        inside.messages
    );
    assert_ne!(inside.messages[0], full[0]);
    // The whole compaction run (checkpoint + summary) is one page when the
    // limit covers it, and the page does not leak the excluded/null entries.
    let compaction_run = page(PageEnd::Before(2), 2);
    assert_eq!((compaction_run.start, compaction_run.end), (0, 2));
    assert_eq!(compaction_run.messages, full[0..2].to_vec());
    let all_text = serde_json::Value::Array(compaction_run.messages.clone()).to_string();
    assert!(
        !all_text.contains("excluded output"),
        "excluded bash leaked"
    );
    assert!(!all_text.contains("omitted question"), "null edit leaked");

    // An empty session: every anchor resolves to the empty page at index 0.
    let empty = SessionManager::in_memory("C:/repo", None).unwrap();
    for end in [
        PageEnd::Before(0),
        PageEnd::Before(5),
        PageEnd::FromTail(0),
        PageEnd::FromTail(60),
    ] {
        for limit in [0usize, 1, 60] {
            let page = build_session_context_json_page(
                empty.resident_entries(),
                empty.leaf_id(),
                true,
                end,
                limit,
            );
            assert_eq!(
                (page.total, page.start, page.end),
                (0, 0, 0),
                "{end:?} limit {limit}"
            );
            assert!(page.messages.is_empty(), "{end:?} limit {limit}");
        }
    }
}

// ---------------------------------------------------------------------------
// Memory shape (allocation-cost pins)
// ---------------------------------------------------------------------------

/// Pin the element sizes that drive the session loaders' per-line buffers.
///
/// The full-open loader reserves `Vec<Option<FileEntry>>` slots from the file
/// size (`len / 256`, capped at 16 384), so [`FileEntry`]'s size IS the open
/// path's reservation cost: the `message` variant dominates, and every session
/// entry lives in an `Arc<FileEntry>` allocation of exactly this size. This
/// test exists so a variant payload change cannot silently re-inflate the
/// open/widen peak (measured 2026-11-02: a 2 MB fixture's widen reserved one
/// 5.4 MB `Vec<Option<FileEntry>>` block because `FileEntry` was 664 B).
///
/// Boxing `AssistantMessage.deferred`/`ToolResultMessage.nested_calls` shrank
/// the message slot sizes to 408/400/400 B (`Message`/`AssistantMessage`/
/// `ToolResultMessage`) on 64-bit, and `FileEntry`/`StoredMessage` to 528/408 B.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<Message>() == 408);
    assert!(std::mem::size_of::<AssistantMessage>() == 400);
    assert!(std::mem::size_of::<ToolResultMessage>() == 400);
};

#[test]
fn session_entry_element_sizes_stay_small() {
    use std::mem::size_of;
    let file_entry = size_of::<FileEntry>();
    let stored = size_of::<StoredMessage>();
    println!("size_of(FileEntry) = {file_entry}");
    println!("size_of(StoredMessage) = {stored}");
    println!("size_of(MessageEntry) = {}", size_of::<MessageEntry>());
    println!(
        "size_of(CompactionEntry) = {}",
        size_of::<CompactionEntry>()
    );
    println!("size_of(Message) = {}", size_of::<Message>());
    // M60: the bounds now MATCH the sizes documented above (528/408). They
    // used to allow 560/440 while the doc claimed 528/408, so a regression of
    // 32 B per entry passed silently - exactly what this test exists to stop.
    // The loader's reserve multiplies these by the entry count and
    // Arc<FileEntry> by every resident entry, so per-entry growth compounds.
    assert!(
        file_entry <= 528,
        "FileEntry grew to {file_entry} B (documented max 528); box the \
         dominant variant payload instead of re-inflating every allocation"
    );
    assert!(
        stored <= 408,
        "StoredMessage grew to {stored} B (documented max 408); box the \
         dominant variant payload"
    );
}

// ---------------------------------------------------------------------------
// PIR-BIN-092: one unparsable row must not erase the branch prefix
// ---------------------------------------------------------------------------
//
// A line that fails `FileEntry` deserialization is skipped by the loader (and
// preserved verbatim for rewrites). Before the fix, the NEXT surviving row's
// `parentId` named an id the index never saw, so the leaf->root walk stopped
// there: every earlier row silently disappeared from the TUI transcript AND
// from the model context. Upstream pi loads such a row at all (`JSON.parse` +
// a type cast: a missing `isError` is `undefined`, i.e. falsy), and the
// broken-chain bridge keeps the prefix for rows that genuinely cannot be
// parsed.

/// The app-written 4-row session the PIR-BIN-092 shapes start from: user,
/// assistant tool call, tool result (`isError: false`), assistant reply. Every
/// row goes through `append_message`, so the tests damage bytes the app itself
/// wrote.
struct CycleSession {
    path: PathBuf,
    lines: Vec<String>,
    user_id: String,
    call_id: String,
    result_id: String,
    reply_id: String,
}

impl CycleSession {
    fn build(dir: &Path, with_reply: bool) -> Self {
        let mut session = SessionManager::create("C:/repo", dir).unwrap();
        let user_id = session.append_message(user_message("user one")).unwrap();
        let call_id = session
            .append_message(Message::Assistant(AssistantMessage {
                content: vec![ContentBlock::ToolCall(ToolCall {
                    id: "call-1".to_owned(),
                    name: "read".to_owned(),
                    arguments: std::collections::BTreeMap::new(),
                    thought_signature: None,
                    namespace: None,
                    arguments_error: None,
                })],
                stop_reason: StopReason::ToolUse,
                timestamp: 2,
                ..Default::default()
            }))
            .unwrap();
        let result_id = session
            .append_message(Message::ToolResult(ToolResultMessage {
                role: ToolResultRole::ToolResult,
                tool_call_id: "call-1".to_owned(),
                tool_name: "read".to_owned(),
                content: vec![ContentBlock::Text(TextContent {
                    text: "tool body".to_owned(),
                    text_signature: None,
                })],
                details: None,
                usage: None,
                added_tool_names: Vec::new(),
                structured_content: None,
                nested_calls: None,
                is_error: false,
                duration_ms: None,
                timestamp: 2,
            }))
            .unwrap();
        let reply_id = if with_reply {
            session
                .append_message(assistant_message("final reply", StopReason::Stop))
                .unwrap()
        } else {
            String::new()
        };
        let path = session.path().to_path_buf();
        drop(session);
        let lines: Vec<String> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        Self {
            path,
            lines,
            user_id,
            call_id,
            result_id,
            reply_id,
        }
    }

    fn line(&self, id: &str) -> &str {
        let needle = format!("\"id\":\"{id}\"");
        self.lines
            .iter()
            .find(|line| line.contains(&needle))
            .map(String::as_str)
            .unwrap_or_else(|| panic!("no line carries {needle}"))
    }

    fn write_lines(&self, lines: &[&str]) {
        std::fs::write(&self.path, format!("{}\n", lines.join("\n"))).unwrap();
    }

    /// Drop `"isError":false` from the tool-result row — the exact corruption
    /// the issue reports (a row that lost one field).
    fn damage_is_error(&self) {
        let text = std::fs::read_to_string(&self.path).unwrap();
        assert!(
            text.contains("\"isError\":false"),
            "the app writer always emits isError"
        );
        let damaged = text.replace("\"isError\":false,", "");
        assert_ne!(damaged, text, "the row must actually lose the field");
        std::fs::write(&self.path, damaged).unwrap();
    }
}

/// Readable text of any projected conversation message (tool results and
/// tool-call-only assistant rows included).
fn projected_text(message: &Message) -> String {
    let content = match message {
        Message::User(inner) => &inner.content,
        Message::Assistant(inner) => &inner.content,
        Message::ToolResult(inner) => &inner.content,
        _ => return String::new(),
    };
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

fn projected_texts(messages: &[Message]) -> Vec<String> {
    messages.iter().map(projected_text).collect()
}

fn stored_tool_error(entry: &FileEntry) -> Option<bool> {
    match entry {
        FileEntry::Message(inner) => match &inner.message {
            StoredMessage::ToolResult(result) => Some(result.is_error),
            _ => None,
        },
        _ => None,
    }
}

/// Shape 2 (the issue's fixture): the damaged row sits in the MIDDLE. Before
/// the fix the leaf->root walk stopped at its missing `parentId` and the whole
/// prefix vanished from `build_context_entries` (the TUI replay and the model
/// context both ride this projection).
#[test]
fn a_row_that_lost_is_error_keeps_the_whole_earlier_history() {
    let dir = guard_temp_dir("p14-lost-is-error-middle");
    let cycle = CycleSession::build(&dir.0, true);
    cycle.damage_is_error();

    let reopened = SessionManager::open(&cycle.path).unwrap();
    let entries = reopened.entries();
    assert_eq!(
        entries.len(),
        4,
        "every row stays resident; the damaged one loads with isError = false \
         (upstream reads it as `undefined`, i.e. falsy)"
    );
    assert_eq!(
        stored_tool_error(
            entries
                .iter()
                .find(|entry| entry.entry_id() == cycle.result_id)
                .expect("tool-result row is resident")
        ),
        Some(false),
    );
    assert_eq!(
        reopened.leaf_id(),
        Some(cycle.reply_id.as_str()),
        "the leaf is still the last row"
    );
    let context = reopened.build_context_entries().unwrap();
    assert_eq!(
        projected_texts(&context),
        vec!["user one", "", "tool body", "final reply"],
        "no row before the damaged one may disappear"
    );
    // The public whole-history read (the TUI replay source) uses the same walk.
    assert_eq!(
        projected_texts(&reopened.build_session_messages()),
        projected_texts(&context)
    );
}

/// Shape 1: the damaged row is the file's LAST row. The prefix must survive
/// AND the row itself must stay resident (before the fix the projection ended
/// at the assistant tool call, so the model saw a synthetic "No result
/// provided" tool answer instead of the stored tool body).
#[test]
fn a_damaged_row_at_the_tail_keeps_the_row_and_the_earlier_history() {
    let dir = guard_temp_dir("p14-lost-is-error-tail");
    let cycle = CycleSession::build(&dir.0, false);
    cycle.damage_is_error();

    let reopened = SessionManager::open(&cycle.path).unwrap();
    let entries = reopened.entries();
    assert_eq!(entries.len(), 3);
    let leaf = entries.last().expect("a leaf");
    assert!(
        matches!(
            leaf,
            FileEntry::Message(inner) if matches!(inner.message, StoredMessage::ToolResult(_))
        ),
        "the damaged tail row is the leaf again"
    );
    assert_eq!(reopened.leaf_id(), Some(leaf.entry_id()));
    assert_eq!(
        projected_texts(&reopened.build_context_entries().unwrap()),
        vec!["user one", "", "tool body"]
    );
}

/// Shape 3: the damaged row is the ONLY row. It must still be the session's
/// single message (upstream keeps it; pir used to project an empty transcript).
#[test]
fn a_damaged_row_that_is_the_only_row_is_kept() {
    let dir = guard_temp_dir("p14-lost-is-error-only");
    let cycle = CycleSession::build(&dir.0, false);
    cycle.damage_is_error();
    // Header + the tool-result row alone; its parentId is reparented to the
    // root so the fixture is a self-contained one-row session.
    let result_line = cycle.line(&cycle.result_id).replace(
        &format!("\"parentId\":\"{}\"", cycle.call_id),
        "\"parentId\":null",
    );
    cycle.write_lines(&[&cycle.lines[0], &result_line]);

    let reopened = SessionManager::open(&cycle.path).unwrap();
    let entries = reopened.entries();
    assert_eq!(entries.len(), 1, "the only row stays resident");
    assert_eq!(reopened.leaf_id(), Some(entries[0].entry_id()));
    assert_eq!(
        projected_texts(&reopened.build_context_entries().unwrap()),
        vec!["tool body"]
    );
}

/// Shape 4: a corrupt HEADER line. The file is not a session (upstream drops
/// the whole file and starts a fresh session; pir refuses loudly), and the
/// refusal must not modify the bytes.
#[test]
fn an_unparsable_header_refuses_the_file_without_touching_it() {
    let dir = guard_temp_dir("p14-bad-header");
    let cycle = CycleSession::build(&dir.0, true);
    let truncated = &cycle.lines[0][..cycle.lines[0].len() / 2];
    let damaged: Vec<String> = std::iter::once(truncated.to_owned())
        .chain(cycle.lines[1..].iter().cloned())
        .collect();
    let damaged_text = format!("{}\n", damaged.join("\n"));
    std::fs::write(&cycle.path, &damaged_text).unwrap();

    let error = SessionManager::open(&cycle.path).unwrap_err();
    assert!(
        error.to_string().contains("not a valid pi session"),
        "the refusal must name the problem: {error}"
    );
    assert_eq!(
        std::fs::read_to_string(&cycle.path).unwrap(),
        damaged_text,
        "a refused file is never rewritten"
    );
}

/// Shape 5: a genuinely truncated FINAL line (no trailing newline). Whatever
/// parsed is kept, the missing newline is repaired once, and the torn text
/// stays in the file.
#[test]
fn a_truncated_final_line_keeps_what_parsed_and_is_repaired_once() {
    let dir = guard_temp_dir("p14-truncated-tail");
    let cycle = CycleSession::build(&dir.0, true);
    let result_line = cycle.line(&cycle.result_id);
    let torn = format!(
        "{}\n{}\n{}\n{}",
        cycle.lines[0],
        cycle.line(&cycle.user_id),
        cycle.line(&cycle.call_id),
        &result_line[..result_line.len() / 2]
    );
    std::fs::write(&cycle.path, &torn).unwrap();

    let reopened = SessionManager::open(&cycle.path).unwrap();
    assert_eq!(reopened.entries().len(), 2, "header + two parsed rows");
    assert_eq!(
        projected_texts(&reopened.build_context_entries().unwrap()),
        vec!["user one", ""]
    );
    let repaired = std::fs::read_to_string(&cycle.path).unwrap();
    assert!(
        repaired.ends_with('\n'),
        "the torn tail is newline-repaired"
    );
    assert!(
        repaired.contains(&result_line[..result_line.len() / 2]),
        "the torn text itself is preserved verbatim"
    );
    // The repair happens once: a second open sees the same two rows.
    let again = SessionManager::open(&cycle.path).unwrap();
    assert_eq!(again.entries().len(), 2);
}

/// Shape 6 (control, beyond upstream): the middle row is not JSON at all, so
/// nothing about it is recoverable. Upstream silently truncates the branch
/// here; pir joins the prefix across the hole (the nearest surviving row
/// before the orphan is the row the skipped line was appended after) and the
/// loader warns. The one row that is gone stays gone — only rows that parsed
/// are ever projected.
#[test]
fn a_json_broken_middle_row_joins_the_prefix_through_surviving_rows() {
    let dir = guard_temp_dir("p14-json-broken-middle");
    let cycle = CycleSession::build(&dir.0, true);
    let broken_row = format!(
        "{{\"type\":\"message\",\"id\":\"{}\",\"parentId\":\"{}\" \"message\":{{",
        cycle.result_id, cycle.call_id
    );
    cycle.write_lines(&[
        &cycle.lines[0],
        cycle.line(&cycle.user_id),
        cycle.line(&cycle.call_id),
        &broken_row,
        cycle.line(&cycle.reply_id),
    ]);

    let reopened = SessionManager::open(&cycle.path).unwrap();
    let entries = reopened.entries();
    assert_eq!(entries.len(), 3, "the unparsable row is skipped");
    assert_eq!(
        reopened.leaf_id(),
        Some(cycle.reply_id.as_str()),
        "the walk reaches the last row"
    );
    assert_eq!(
        projected_texts(&reopened.build_context_entries().unwrap()),
        vec!["user one", "", "final reply"],
        "the prefix is joined through the skipped row, not dropped"
    );
}

/// The file-streamed OpenAI body walk (`SessionMessageSource`, the print widen
/// fallback) mirrors the resident walk; a damaged row must produce the same
/// messages through both.
#[test]
fn the_file_streamed_walk_matches_the_resident_walk_across_a_damaged_row() {
    use pir::ai::types::MessageSource;

    let dir = guard_temp_dir("p14-streamed-parity");
    let cycle = CycleSession::build(&dir.0, true);
    cycle.damage_is_error();

    let manager = SessionManager::open(&cycle.path).unwrap();
    let resident = manager.build_session_messages();
    let source =
        pir::ai::api::openai::SessionMessageSource::build_from_file(&cycle.path, manager.leaf_id())
            .unwrap();
    let streamed: Vec<Message> = source
        .messages()
        .map(|message| message.expect("no read error").message().clone())
        .collect();
    assert_eq!(projected_texts(&streamed), projected_texts(&resident));
    assert_eq!(
        projected_texts(&streamed),
        vec!["user one", "", "tool body", "final reply"]
    );
}

/// PIR-BIN-093 regression: a 2000-file directory must list with the exact
/// sequential contract — same set, same modified-descending order (mtime ties
/// keep the path-descending candidate order), same header fields — through the
/// bounded worker pool, inside a wall-clock budget, and with the same
/// per-file progress contract (one call per candidate, `loaded` counting
/// 1..=total, partial publishes only at the first / every
/// `SESSION_LIST_PUBLISH_INTERVAL` / last file).
#[test]
fn list_sessions_scales_to_2000_files_with_stable_order() {
    use std::io::Write as _;

    const COUNT: usize = 2000;
    // Headerless garbage: opened once, skipped, never listed.
    const SKIPPED: [usize; 2] = [3, 1005];
    let dir = temp_dir("listing-2000");
    let base = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for index in 0..COUNT {
        // The FILE NAME descends with the index (`row-01999` … `row-00001`)
        // while the MTIME and the message activity ascend by bucket, so name
        // order and id order disagree; seven files share one bucket.
        let path = dir.join(format!("row-{:05}.jsonl", COUNT - index));
        // PIR-BIN-056: listing order is the newest in-file message timestamp,
        // not mtime. Mirror the mtime buckets so this fixture keeps asserting
        // the stable bucket/path order under the activity contract.
        let activity = 1_700_000_000_000_u64 + ((index / 7) as u64) * 1_000;
        let mut content = String::new();
        if SKIPPED.contains(&index) {
            content.push_str("not json at all\n");
        } else {
            content.push_str(
                &serde_json::json!({
                    "type": "session",
                    "version": 3,
                    "id": format!("20000000-0000-4000-8000-{index:012}"),
                    "timestamp": "2026-02-01T00:00:00.000Z",
                    "cwd": "C:\\proj",
                })
                .to_string(),
            );
            content.push('\n');
            content.push_str(
                &serde_json::json!({
                    "type": "message",
                    "id": format!("m{index:05}"),
                    "parentId": serde_json::Value::Null,
                    "timestamp": "2026-02-01T00:00:00.000Z",
                    "message": {
                        "role": "user",
                        "content": [{"type": "text", "text": format!("scale {index:04}")}],
                        "timestamp": activity,
                    },
                })
                .to_string(),
            );
            content.push('\n');
        }
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        file.flush().unwrap();
        let modified = base + Duration::from_secs((index / 7) as u64);
        file.set_modified(modified).unwrap();
    }

    // Ground truth: mtime buckets descend; each 7-way tie keeps the
    // path-descending candidate order, i.e. ascending index inside a bucket.
    let mut expected: Vec<usize> = Vec::new();
    for bucket in (0..=((COUNT - 1) / 7)).rev() {
        for index in (bucket * 7)..=(bucket * 7 + 6).min(COUNT - 1) {
            if !SKIPPED.contains(&index) {
                expected.push(index);
            }
        }
    }
    let expected_ids: Vec<String> = expected
        .iter()
        .map(|index| format!("20000000-0000-4000-8000-{index:012}"))
        .collect();

    // Warm-up listing: the first read of freshly written files pays the
    // OS/AV first-read cost, which is not the listing's own throughput.
    assert_eq!(
        SessionManager::list_sessions(&dir, None).len(),
        COUNT - SKIPPED.len()
    );

    let started = std::time::Instant::now();
    let listed = SessionManager::list_sessions(&dir, None);
    let elapsed = started.elapsed();
    let ids: Vec<String> = listed.iter().map(|session| session.id.clone()).collect();
    assert_eq!(
        ids, expected_ids,
        "the 2000-file listing must keep the sequential modified-desc order (path-desc ties)"
    );
    let newest = &listed[0];
    assert_eq!(newest.cwd, "C:\\proj");
    assert_eq!(newest.message_count, 1);
    assert_eq!(newest.first_message, format!("scale {:04}", expected[0]));
    assert!(newest.name.is_none());
    // M59: no wall-clock throughput gate. A 5s "budget" on a 2000-file
    // listing measured the CI machine, not the code: it flaked under load and
    // said nothing about the ORDER contract this test exists for. Keep only a
    // hang detector, far outside any plausible runtime; throughput changes
    // need a dedicated benchmark, not a correctness suite.
    assert!(
        elapsed < Duration::from_secs(120),
        "listing 2000 sessions must terminate (took {elapsed:?})"
    );

    let mut progress_calls = 0usize;
    let mut progress_partials: Vec<usize> = Vec::new();
    let mut last_partial_len = None;
    let mut last_partial_sorted = true;
    let mut progress = |loaded: usize, total: usize, partial: Option<&[SessionSummary]>| {
        progress_calls += 1;
        assert_eq!(total, COUNT, "the candidate total is known up front");
        assert_eq!(
            loaded, progress_calls,
            "loaded counts completed files 1..=total"
        );
        if let Some(sessions) = partial {
            progress_partials.push(loaded);
            last_partial_len = Some(sessions.len());
            last_partial_sorted = sessions
                .windows(2)
                .all(|window| window[0].modified >= window[1].modified);
        }
    };
    let outcome = SessionManager::list_sessions_cancellable(&dir, None, Some(&mut progress), None);
    drop(progress);
    assert!(!outcome.cancelled);
    assert_eq!(progress_calls, COUNT, "every candidate is reported");
    assert_eq!(progress_partials.first(), Some(&1));
    assert_eq!(progress_partials.last(), Some(&COUNT));
    assert!(
        progress_partials.iter().all(|loaded| *loaded == 1
            || loaded % pir::session_manager::SESSION_LIST_PUBLISH_INTERVAL == 0
            || *loaded == COUNT),
        "partial publishes only at the upstream points: {progress_partials:?}"
    );
    assert_eq!(
        last_partial_len,
        Some(COUNT - SKIPPED.len()),
        "the last publish carries every listed session"
    );
    assert!(last_partial_sorted, "partial lists are activity-sorted");
    let outcome_ids: Vec<String> = outcome
        .sessions
        .iter()
        .map(|session| session.id.clone())
        .collect();
    assert_eq!(outcome_ids, expected_ids);

    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// Skipped-line warning bounds (PIR-BIN-092): the loader names at most
// `UNPARSED_LINE_WARN_LIMIT` (5) skipped lines individually with their 1-based
// physical line number and a preview, collapses any remainder into one summary
// carrying the exact total, and caps every preview at 160 characters + "...".
// ---------------------------------------------------------------------------

/// A valid v3 session header. Its only parsed entry makes the loader accept the
/// fixture as a real session, which is the condition for the per-line skip
/// warnings to fire (a non-session file is refused with its own error instead).
const WARN_HEADER: &str = "{\"type\":\"session\",\"version\":3,\"id\":\"aaaabbbb-1111-2222-3333-444455556666\",\"timestamp\":\"2025-01-01T00:00:00.000Z\",\"cwd\":\"C:/repo\"}";

/// Write a header (physical line 1) followed by one hand-written line per
/// entry; `SessionManager::open` then sees each non-blank unparsable row as a
/// skipped line at physical lines `2..=lines.len() + 1`.
fn write_skipped_line_session(path: &Path, lines: &[String]) {
    let mut content = String::from(WARN_HEADER);
    content.push('\n');
    for line in lines {
        content.push_str(line);
        content.push('\n');
    }
    std::fs::write(path, content).unwrap();
}

/// Run `body` (which writes and opens one fixture at the handed path) with a
/// thread-local tracing subscriber that captures the loader's warnings into a
/// file. Thread-local (`with_default`) keeps this out of every other test in
/// the merged `g_agent` binary; the caller filters the log by its fixture name
/// so parallel captures cannot bleed into each other.
fn capture_open_warnings(file_name: &str, body: impl FnOnce(&Path)) -> String {
    let dir = temp_dir("warn-bounds-capture");
    let session_path = dir.join(file_name);
    let log_path = dir.join("warnings.log");
    let log_file = std::fs::File::create(&log_path).unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::sync::Arc::new(log_file))
        .finish();
    tracing::subscriber::with_default(subscriber, || body(&session_path));
    let captured = std::fs::read_to_string(&log_path).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    captured
}

/// Every captured log line naming this fixture (the warning text embeds the
/// session path, so the fixture file name is the unique correlation key).
fn warnings_for<'a>(log: &'a str, file_name: &str) -> Vec<&'a str> {
    log.lines()
        .filter(|line| line.contains(file_name))
        .collect()
}

fn named_skip_warnings<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    lines
        .iter()
        .copied()
        .filter(|line| line.contains("skipping undeserializable line"))
        .collect()
}

/// Exactly the limit's worth of skipped rows: every one is named individually
/// with its 1-based line number and a preview, and no summary line appears (the
/// boundary is inclusive: `>` the limit collapses, `==` does not).
#[test]
fn warn_unparsed_lines_names_each_skipped_row_up_to_the_limit() {
    const FILE: &str = "warn-at-limit.jsonl";
    const ROWS: [(&str, usize); 5] = [
        ("not json one", 2),
        ("{\"broken\": two", 3),
        ("still not json three", 4),
        ("not json four", 5),
        ("{\"also\": broken", 6),
    ];
    let log = capture_open_warnings(FILE, |path| {
        let lines: Vec<String> = ROWS.iter().map(|(raw, _)| (*raw).to_owned()).collect();
        write_skipped_line_session(path, &lines);
        let manager = SessionManager::open(path).unwrap();
        assert!(
            manager.entries().is_empty(),
            "only the header parses; every fixture row is skipped"
        );
    });

    let lines = warnings_for(&log, FILE);
    let named = named_skip_warnings(&lines);
    assert_eq!(
        named.len(),
        ROWS.len(),
        "each skipped row below the limit is named exactly once: {lines:?}"
    );
    for (raw, line_number) in ROWS {
        let needle = format!("skipping undeserializable line {line_number} (");
        let row = *named
            .iter()
            .find(|line| line.contains(&needle))
            .unwrap_or_else(|| panic!("no warning names physical line {line_number}: {named:?}"));
        assert!(
            row.contains(raw),
            "the line {line_number} warning previews its raw text: {row}"
        );
    }
    assert!(
        !lines
            .iter()
            .any(|line| line.contains("undeserializable line(s) in total")),
        "a load at the limit has no remainder to summarize: {lines:?}"
    );
}

/// Beyond the limit: the first five skipped rows are named individually, the
/// remainder is not, and exactly one summary line carries the exact total and
/// the earliest skipped line number.
#[test]
fn warn_unparsed_lines_beyond_the_limit_collapses_to_one_summary_with_the_total() {
    const FILE: &str = "warn-over-limit.jsonl";
    const SKIPPED: usize = 8;
    let log = capture_open_warnings(FILE, |path| {
        let lines: Vec<String> = (1..=SKIPPED)
            .map(|row| format!("not json row {row}"))
            .collect();
        write_skipped_line_session(path, &lines);
        let _ = SessionManager::open(path).unwrap();
    });

    let lines = warnings_for(&log, FILE);
    let named = named_skip_warnings(&lines);
    assert_eq!(
        named.len(),
        5,
        "only the first 5 skipped rows are named individually: {named:?}"
    );
    // Physical lines 2..=6 are the first five skipped rows (line 1 is the header).
    for line_number in 2..=6 {
        let needle = format!("skipping undeserializable line {line_number} (");
        assert!(
            named.iter().any(|line| line.contains(&needle)),
            "physical line {line_number} must be named: {named:?}"
        );
    }
    for line_number in 7..=9 {
        let needle = format!("skipping undeserializable line {line_number} (");
        assert!(
            !named.iter().any(|line| line.contains(&needle)),
            "physical line {line_number} must be collapsed, not named: {named:?}"
        );
    }

    let summaries: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| line.contains("undeserializable line(s) in total"))
        .collect();
    assert_eq!(
        summaries.len(),
        1,
        "the remainder collapses into exactly one summary line: {lines:?}"
    );
    let summary = summaries[0];
    assert!(
        summary.contains(&format!("{SKIPPED} undeserializable line(s) in total")),
        "the summary carries the exact total: {summary}"
    );
    assert!(
        summary.contains("the first 5 are listed above"),
        "the summary states the naming bound: {summary}"
    );
    assert!(
        summary.contains("the earliest is line 2"),
        "the summary names the earliest skipped line: {summary}"
    );
}

/// A very long skipped line is previewed with exactly 160 characters followed
/// by the three-dot suffix, so its raw tail never reaches the log.
#[test]
fn warn_unparsed_line_preview_is_capped_and_ellipsized() {
    const FILE: &str = "warn-preview-cap.jsonl";
    let long_raw = format!("{{not-json:{}", "x".repeat(400));
    let log = capture_open_warnings(FILE, |path| {
        write_skipped_line_session(path, std::slice::from_ref(&long_raw));
        let _ = SessionManager::open(path).unwrap();
    });

    let lines = warnings_for(&log, FILE);
    let named = named_skip_warnings(&lines);
    assert_eq!(
        named.len(),
        1,
        "one long skipped row yields one named warning: {lines:?}"
    );
    let warning = named[0];
    assert!(
        warning.ends_with("..."),
        "the capped preview ends with an ellipsis: {warning}"
    );
    let preview = warning
        .rsplit("): ")
        .next()
        .expect("the warning carries a preview");
    assert_eq!(
        preview.chars().count(),
        160 + 3,
        "160 preview characters plus the 3-dot suffix: {preview:?}"
    );
    assert!(
        !warning.contains(&"x".repeat(161)),
        "the raw tail beyond the cap must not leak into the log: {warning}"
    );
}

// ---------------------------------------------------------------------------
// PIR-BIN-101: a windowed slice must NOT be walked with the PIR-BIN-092 bridge
// ---------------------------------------------------------------------------

/// A paged/live-trimmed manager holds only a tail window, and every leaf-path
/// view of that window must STOP where the parent leaves the slice
/// ([`pir::session_manager::projection::build_session_path_windowed`];
/// `projected_branch_path` passes `bridge_missing_parents = !is_paged()` for
/// exactly that reason: on a window a missing parent means "the rest of the
/// branch is on disk", not "a line was skipped"). `retained_context` at the
/// time of writing hardcodes the file-wide bridge (`true`), so when the live
/// branch point falls inside the skipped prefix and ABANDONED rows sit just
/// before the window's first live-path entry, the projection joins those
/// file-order predecessors across the boundary: the model context of a window
/// gains an exchange from a branch the user left, while the same prompt's
/// branch snapshot (the thing the compaction gate prices) stops at the
/// boundary. The windowed walk is the contract (upstream pi stops at the
/// missing parent; pre-fa6e498 pir stopped too).
///
/// RED on purpose (PIR-BIN-101, filed 2026-11-14 by lane v1): the fixture and
/// the windowed-walk assertion pass; the projection assertions fail until
/// `retained_context` takes the windowed flag.
#[test]
fn windowed_projection_stops_at_the_page_start_pir_bin_101() {
    let dir = temp_dir("bin101-windowed-bridge");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let u1 = session.append_message(user_message("live-u1")).unwrap();
    session
        .append_message(assistant_message("live-a1", StopReason::Stop))
        .unwrap();
    session
        .append_message(user_message("abandoned-b2"))
        .unwrap();
    session
        .append_message(assistant_message("abandoned-b3", StopReason::Stop))
        .unwrap();
    session.branch(&u1).unwrap();
    let c2 = session.append_message(user_message("live-c2")).unwrap();
    let c3 = session
        .append_message(assistant_message("live-c3", StopReason::Stop))
        .unwrap();
    let path = session.path().to_path_buf();
    drop(session);

    // The window is the header plus the last four entries, so it starts inside
    // the ABANDONED tail: [b2, b3, c2, c3] — the live branch point u1 stays on
    // disk.
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let tail_four_bytes: usize = lines[lines.len() - 4..]
        .iter()
        .map(|line| line.len() + 1)
        .sum();
    let paged = SessionManager::open_paged(&path, tail_four_bytes + 1, 4).expect("paged open");
    assert!(paged.is_paged(), "the fixture must exceed the page caps");
    assert_eq!(paged.leaf_id(), Some(c3.as_str()));

    let windowed = |manager: &SessionManager| -> Vec<String> {
        manager
            .projected_branch_path(None)
            .iter()
            .map(|entry| entry.entry_id().to_owned())
            .collect()
    };
    let projected = |manager: &SessionManager| -> (Vec<String>, Vec<String>) {
        let projection = manager.build_session_projection().expect("projection");
        (
            projection
                .entries
                .iter()
                .map(|entry| entry.source_entry.entry_id().to_owned())
                .collect(),
            projection.messages.iter().map(text_of).collect(),
        )
    };

    assert_eq!(
        windowed(&paged),
        vec![c2.clone(), c3.clone()],
        "projected_branch_path is the documented windowed budget"
    );
    let (projected_ids, projected_texts) = projected(&paged);
    assert_eq!(
        projected_ids,
        vec![c2.clone(), c3.clone()],
        "the projection over the same window must stop where the windowed walk stops (PIR-BIN-101)"
    );
    assert_eq!(
        projected_texts,
        vec!["live-c2".to_owned(), "live-c3".to_owned()],
        "the model context of a window must never carry the abandoned branch (PIR-BIN-101): {projected_texts:?}"
    );

    // The live-trimmed SDK shape (PIR-SDK-018 R46: prompt_loop keeps the
    // window, never widens) takes the same walk with the same window.
    let mut trimmed = SessionManager::open(&path).unwrap();
    trimmed.enable_live_tail_trim(1, 4);
    assert!(
        trimmed.trim_resident_tail(usize::MAX, 4).unwrap(),
        "the trim must fire"
    );
    assert!(trimmed.is_live_trimmed());
    assert_eq!(
        windowed(&trimmed),
        vec![c2.clone(), c3.clone()],
        "the live-trim windowed walk"
    );
    let (projected_ids, projected_texts) = projected(&trimmed);
    assert_eq!(
        projected_ids,
        vec![c2, c3],
        "the live-trimmed projection must stop at the window boundary (PIR-BIN-101)"
    );
    assert_eq!(
        projected_texts,
        vec!["live-c2".to_owned(), "live-c3".to_owned()],
        "the live-trimmed model context must never carry the abandoned branch (PIR-BIN-101): {projected_texts:?}"
    );
}

/// PIR-BIN-104: the R3 park guard compares the SLICE IDENTITY (the storage
/// generation the token was minted under), not the `is_paged` boolean. A
/// widen followed by a re-trim into a NEW window restores
/// `is_paged() == true` while the token's proven base describes the OLD
/// window, so the boolean guard would accept a stale-base proof. The
/// differential probe reports `(guard, fast, full)` for exactly that
/// transition: the unguarded fast walk still concludes on the stale base
/// (fast=Some(true)) while the full validation rejects it (full=false) —
/// the mismatch the guard must refuse (guard=None -> full validation).
#[test]
fn park_guard_refuses_a_token_from_before_a_widen_then_retrim() {
    let dir = temp_dir("park-widen-retrim");
    let mut session = SessionManager::create(".", &dir).unwrap();
    for turn in 0..6 {
        session
            .append_message(user_message(&format!("turn {turn}")))
            .unwrap();
    }
    session.enable_live_tail_trim(1, 4);
    assert!(
        session.trim_resident_tail(usize::MAX, 4).unwrap(),
        "the live-trim window must arm"
    );

    let appended = [user_message("run question"), user_message("run answer")];
    let (guard, fast, full) = session
        .park_guard_widen_then_retrim_probe_for_test(&appended, 3)
        .expect("the live-trimmed fixture mints a token and re-trims");
    assert!(
        !full,
        "the full validation must reject the stale-base state: fast={fast:?}"
    );
    assert_eq!(
        fast,
        Some(true),
        "the unguarded fast walk still concludes on the stale base — the reason PIR-BIN-104's guard exists: full={full}"
    );
    assert_eq!(
        guard, None,
        "a token minted before the widen+re-trim must fall back to the full validation (PIR-BIN-104)"
    );
}

// ---------------------------------------------------------------------------
// PIR-BIN-101 companion pin (lane w1, review of 44ea612): the windowed stop
// must hold through every PUBLIC windowed reader, and `widen_to_full` must
// restore the whole-file bridge (PIR-BIN-092) — the two directions of the
// same `bridge_missing_parents` flag.
// ---------------------------------------------------------------------------

/// [`windowed_projection_stops_at_the_page_start_pir_bin_101`] pins
/// `build_session_projection` on the open_paged and live-trim arms. This
/// companion pins the OTHER public windowed readers over the same fixture
/// (`build_session_messages`, `build_context_entries`,
/// `projection_entry_meta`, `last_assistant_text`, `branch_path_shared`), and
/// the other end of the flag: once the manager is WIDENED (the whole file is
/// resident), the walk must bridge a PIR-BIN-092 hole again — and still must
/// never graft the abandoned-branch rows.
#[test]
fn windowed_readers_pin_the_flag_and_widening_restores_the_bridge() {
    let dir = temp_dir("bin101-windowed-readers");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let u1 = session.append_message(user_message("live-u1")).unwrap();
    session
        .append_message(assistant_message("live-a1", StopReason::Stop))
        .unwrap();
    session
        .append_message(user_message("abandoned-b2"))
        .unwrap();
    session
        .append_message(assistant_message("abandoned-b3", StopReason::Stop))
        .unwrap();
    session.branch(&u1).unwrap();
    let c2 = session.append_message(user_message("live-c2")).unwrap();
    let c3 = session
        .append_message(assistant_message("live-c3", StopReason::Stop))
        .unwrap();
    let path = session.path().to_path_buf();
    drop(session);

    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let tail_four_bytes: usize = lines[lines.len() - 4..]
        .iter()
        .map(|line| line.len() + 1)
        .sum();

    let branch_ids = |manager: &SessionManager| -> Vec<String> {
        manager
            .projected_branch_path(None)
            .iter()
            .map(|entry| entry.entry_id().to_owned())
            .collect()
    };
    let shared_ids = |manager: &SessionManager| -> Vec<String> {
        manager
            .branch_path_shared(None)
            .iter()
            .map(|entry| entry.entry().entry_id().to_owned())
            .collect()
    };
    let projection_ids = |manager: &SessionManager| -> Vec<String> {
        manager
            .build_session_projection()
            .expect("projection")
            .entries
            .iter()
            .map(|entry| entry.source_entry.entry_id().to_owned())
            .collect()
    };
    let meta_ids = |manager: &SessionManager| -> Vec<String> {
        manager
            .projection_entry_meta()
            .iter()
            .map(|meta| meta.source_entry.entry_id().to_owned())
            .collect()
    };
    let texts = |messages: &[Message]| -> Vec<String> { messages.iter().map(text_of).collect() };
    // PIR-BIN-103: the transcript_json seam must follow the same slice rule —
    // it reads the flag AFTER its widen attempt, so a windowed manager gets
    // the windowed walk (the projection below is the windowed oracle) and a
    // widened one the whole-file walk.
    let context_json = |manager: &SessionManager| -> Vec<serde_json::Value> {
        pir::session_manager::projection::build_session_context_json(
            manager.resident_entries(),
            manager.leaf_id(),
            !manager.is_paged(),
        )
    };
    let expected_json = |manager: &SessionManager| -> Vec<serde_json::Value> {
        manager
            .build_session_projection()
            .expect("projection")
            .messages
            .iter()
            .map(|message| serde_json::to_value(message).unwrap())
            .collect()
    };
    let live_texts = vec!["live-c2".to_owned(), "live-c3".to_owned()];

    let assert_windowed = |manager: &SessionManager, arm: &str| {
        assert_eq!(
            branch_ids(manager),
            vec![c2.clone(), c3.clone()],
            "{arm}: projected_branch_path"
        );
        assert_eq!(
            shared_ids(manager),
            vec![c2.clone(), c3.clone()],
            "{arm}: branch_path_shared"
        );
        assert_eq!(
            projection_ids(manager),
            vec![c2.clone(), c3.clone()],
            "{arm}: build_session_projection"
        );
        assert_eq!(
            texts(&manager.build_session_messages()),
            live_texts,
            "{arm}: build_session_messages"
        );
        assert_eq!(
            texts(&manager.build_context_entries().unwrap()),
            live_texts,
            "{arm}: build_context_entries"
        );
        assert_eq!(
            meta_ids(manager),
            vec![c2.clone(), c3.clone()],
            "{arm}: projection_entry_meta"
        );
        assert_eq!(
            manager.last_assistant_text().as_deref(),
            Some("live-c3"),
            "{arm}: last_assistant_text"
        );
        assert_eq!(
            context_json(manager),
            expected_json(manager),
            "{arm}: build_session_context_json follows the windowed walk (PIR-BIN-103)"
        );
    };

    let paged = SessionManager::open_paged(&path, tail_four_bytes + 1, 4).expect("paged open");
    assert!(paged.is_paged(), "the fixture must exceed the page caps");
    assert_windowed(&paged, "open_paged");

    let mut trimmed = SessionManager::open(&path).unwrap();
    trimmed.enable_live_tail_trim(1, 4);
    assert!(
        trimmed.trim_resident_tail(usize::MAX, 4).unwrap(),
        "the trim must fire"
    );
    assert_windowed(&trimmed, "live-trim");

    // Widening restores the whole-file walk: the live branch point u1 joins
    // the path again, and the abandoned b2/b3 stay OUT (the bridge is not a
    // sibling-join).
    let mut widened =
        SessionManager::open_paged(&path, tail_four_bytes + 1, 4).expect("paged open");
    widened.widen_to_full().unwrap();
    assert!(!widened.is_paged());
    assert_eq!(
        branch_ids(&widened),
        vec![u1.clone(), c2.clone(), c3.clone()],
        "a widened manager must walk the whole live branch"
    );
    assert_eq!(
        projection_ids(&widened),
        vec![u1.clone(), c2.clone(), c3.clone()],
        "a widened projection must match the widened branch"
    );
    assert_eq!(
        texts(&widened.build_session_messages()),
        vec![
            "live-u1".to_owned(),
            "live-c2".to_owned(),
            "live-c3".to_owned()
        ],
        "a widened model context must never carry the abandoned branch"
    );
    assert_eq!(
        context_json(&widened),
        expected_json(&widened),
        "a widened build_session_context_json follows the widened walk"
    );

    // The PIR-BIN-092 recovery the whole-file bridge exists for: an entry
    // whose parent names a line the loader skipped. Whole file = joined;
    // window = stopped at the boundary; widened window = joined again.
    let dir = temp_dir("bin101-widened-bridge");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    let hole_u1 = session.append_message(user_message("hole-u1")).unwrap();
    session
        .append_message(assistant_message("hole-a1", StopReason::Stop))
        .unwrap();
    let hole_path = session.path().to_path_buf();
    drop(session);
    let text = std::fs::read_to_string(&hole_path).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    lines.insert(lines.len() - 1, "not json at all".to_owned());
    for line in lines.iter_mut().skip(1) {
        if line == "not json at all" {
            continue;
        }
        let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
        if value.get("parentId").and_then(|parent| parent.as_str()) == Some(hole_u1.as_str()) {
            value["parentId"] = serde_json::Value::String("ghost-id".to_owned());
        }
        *line = serde_json::to_string(&value).unwrap();
    }
    std::fs::write(&hole_path, lines.join("\n") + "\n").unwrap();

    let full = SessionManager::open(&hole_path).unwrap();
    assert_eq!(
        full.projected_branch_path(None).len(),
        2,
        "PIR-BIN-092: the whole-file walk must join across the skipped line"
    );
    let last_one_bytes = lines[lines.len() - 1].len() + 1;
    let mut windowed =
        SessionManager::open_paged(&hole_path, last_one_bytes + 1, 1).expect("paged open");
    assert!(windowed.is_paged());
    assert_eq!(
        windowed.projected_branch_path(None).len(),
        1,
        "a resident window must stop where the parent leaves the slice"
    );
    windowed.widen_to_full().unwrap();
    assert_eq!(
        windowed.projected_branch_path(None).len(),
        2,
        "widening must restore the whole-file bridge (PIR-BIN-092)"
    );
}

/// PIR-BIN-056: listing/`-c` ordering uses the newest in-file entry
/// timestamp, not the file mtime (upstream `SessionInfo.modified`,
/// session-manager.ts:859-873). Mtimes are forced opposite to activity.
#[test]
fn listing_and_continue_recent_order_by_in_file_activity() {
    let dir = temp_dir("activity-order");
    // L52: the old literal was "C:\repo", which Rust parses as "C:" + CR
    // + "epo" (a carriage return, not a backslash). A raw string spells the
    // intended Windows path.
    let cwd = r"C:\repo";
    // B first (older activity), then A (newer activity).
    let mut b = SessionManager::create_with_id(cwd, &dir, "0192f100-2222-4222-8222-222222222222")
        .expect("create B");
    b.append_message(user_message("B prompt"))
        .expect("append B");
    let b_path = b.path().to_path_buf();
    std::thread::sleep(Duration::from_millis(5));
    let mut a = SessionManager::create_with_id(cwd, &dir, "0192f100-1111-4111-8111-111111111111")
        .expect("create A");
    a.append_message(user_message("A prompt"))
        .expect("append A");
    let a_path = a.path().to_path_buf();

    let set_mtime = |path: &Path, secs: u64| {
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open session")
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
            .expect("set mtime");
    };
    // File mtimes disagree with activity: A is older on disk.
    set_mtime(&a_path, 1_700_000_000);
    set_mtime(&b_path, 1_700_000_100);

    let listed = SessionManager::list_sessions(&dir, Some(cwd));
    assert_eq!(
        listed.first().map(|summary| summary.id.as_str()),
        Some(a.id()),
        "the newer in-file activity leads the listing: {listed:?}"
    );
    let recent = SessionManager::continue_recent(&dir, cwd).expect("continue recent");
    assert_eq!(
        recent.id(),
        a.id(),
        "-c must agree with activity order, not mtime"
    );
}

// ---------------------------------------------------------------------------
// `pi.appendUsage` accounting (upstream v1.8.0 `ExtensionAPI.appendUsage`)
// ---------------------------------------------------------------------------

/// Appended usage is a first-class session entry that the stats and the
/// per-model breakdown count, but that never enters the model context.
///
/// Upstream contract (agent-session.ts:3632-3635, usage-totals.ts:66-102,
/// session-manager.ts:439-466):
/// * the record persists as a `type:"usage"` JSONL entry and survives reopen;
/// * `getSessionStats` sums it into the SAME pools as the CLI's own messages —
///   no `kind` filter anywhere, so a `kind` upstream does not now use still
///   counts;
/// * an appended record whose `provider`/`model` matches an assistant message
///   lands in that SAME `provider/model` bucket (additive, not its own row),
///   and a distinct pair gets its own row;
/// * `Usage` totals are re-summed from input/output/cacheRead/cacheWrite —
///   `totalTokens` is stored but never used by any total;
/// * usage entries do not build context messages and do not increment
///   `totalMessages`.
#[test]
fn appended_usage_counts_in_stats_and_the_per_model_breakdown() {
    let dir = temp_dir("append-usage");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();

    session.append_message(user_message("hello")).unwrap();
    let mut assistant = assistant_message("hi", StopReason::Stop);
    if let Message::Assistant(inner) = &mut assistant {
        inner.provider = "anthropic".to_owned();
        inner.model = "claude-sonnet-4-5".to_owned();
        inner.usage = Usage {
            input: 100,
            output: 20,
            cache_read: 30,
            cache_write: 10,
            total_tokens: 160,
            cost: pir::ai::types::Cost {
                input: 0.1,
                output: 0.2,
                cache_read: 0.03,
                cache_write: 0.01,
                total: 0.34,
                total_from_provider: None,
            },
            ..Usage::default()
        };
    }
    session.append_message(assistant).unwrap();

    // A subagent's own run in another session, on the SAME provider/model as
    // the assistant message above: one shared bucket.
    session
        .append_usage(
            "subagent",
            "anthropic",
            "claude-sonnet-4-5",
            Usage {
                input: 5,
                output: 2,
                cache_read: 0,
                cache_write: 0,
                // A deliberately WRONG totalTokens: totals re-sum components,
                // so this value must not influence them.
                total_tokens: 999,
                cost: pir::ai::types::Cost {
                    input: 0.05,
                    output: 0.02,
                    cache_read: 0.0,
                    cache_write: 0.0,
                    total: 0.07,
                    total_from_provider: None,
                },
                ..Usage::default()
            },
            Some("explorer"),
        )
        .unwrap();
    // A kind the CLI does not itself use: still counted (no kind filter).
    session
        .append_usage(
            "some_future_kind",
            "openrouter",
            "kimi-k2",
            Usage {
                input: 7,
                output: 3,
                cache_read: 1,
                cache_write: 1,
                total_tokens: 12,
                cost: pir::ai::types::Cost {
                    input: 0.007,
                    output: 0.003,
                    cache_read: 0.0001,
                    cache_write: 0.0001,
                    total: 0.0102,
                    total_from_provider: None,
                },
                ..Usage::default()
            },
            None,
        )
        .unwrap();

    // Persisted and reloadable as `type:"usage"` lines.
    let reopened = SessionManager::open(session.path()).unwrap();
    let reopened_entries = reopened.entries();
    let usage_entries: Vec<&UsageEntry> = reopened_entries
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::Usage(inner) => Some(inner),
            _ => None,
        })
        .collect();
    assert_eq!(usage_entries.len(), 2, "both records persisted");
    assert_eq!(usage_entries[0].kind, "subagent");
    assert_eq!(usage_entries[0].note.as_deref(), Some("explorer"));
    assert_eq!(usage_entries[1].kind, "some_future_kind");
    assert_eq!(usage_entries[1].note, None, "an empty note is not stored");

    // Usage entries never enter the model context.
    let context = reopened.build_context_entries().unwrap();
    let texts: Vec<String> = context.iter().map(text_of).collect();
    assert_eq!(texts, vec!["hello", "hi"], "usage entries build no message");

    let lines = lines_of(session.path());
    let usage_line = lines
        .iter()
        .find(|line| line["type"] == "usage")
        .expect("the entry is persisted under type:\"usage\"");
    assert_eq!(usage_line["kind"], "subagent");
    assert_eq!(usage_line["provider"], "anthropic");
    assert_eq!(usage_line["model"], "claude-sonnet-4-5");
    assert_eq!(usage_line["note"], "explorer");
    assert_eq!(usage_line["usage"]["totalTokens"], 999);

    // Per-model breakdown: the appended record joins the assistant bucket, the
    // odd kind gets its own row, and the cost order is descending.
    let breakdown = pir::agent_session::usage_cost_breakdown(&reopened.entries());
    let keyed: Vec<(&str, f64, u64)> = breakdown
        .iter()
        .map(|entry| (entry.key.as_str(), entry.cost, entry.tokens))
        .collect();
    assert_eq!(keyed.len(), 2, "{keyed:?}");
    assert_eq!(keyed[0].0, "anthropic/claude-sonnet-4-5");
    assert_eq!(
        keyed[0].2, 167,
        "the CLI message (160) and the appended record (7) share one bucket"
    );
    assert!(
        (keyed[0].1 - 0.41).abs() < 1e-9,
        "costs add: {}",
        keyed[0].1
    );
    assert_eq!(
        keyed[1].0, "openrouter/kimi-k2",
        "a distinct provider/model gets its own row, whatever its kind"
    );
    assert_eq!(keyed[1].2, 12);
    assert!((keyed[1].1 - 0.0102).abs() < 1e-9, "{}", keyed[1].1);

    // The same re-summed components are what `AgentSession::session_stats`
    // folds (`usage-totals.ts:22-28` adds components, never `totalTokens`);
    // that aggregate is asserted in `agent_session_accounting.rs`.
}

// ---------------------------------------------------------------------------
// M26: switching files drops the outgoing tail-window state
// ---------------------------------------------------------------------------

/// M26: `set_session_file` must clear the paged tail window.
///
/// The window describes the OUTGOING file. Keeping it made the replacement
/// transcript answer `is_paged() == true` forever: whole-file rewrites were
/// refused as "paged cannot rewrite", `has_system_message` reported the stale
/// skip flag, and the next prompt tried to widen a window that no longer named
/// anything.
#[test]
fn switching_session_files_clears_the_paged_window() {
    let dir = temp_dir("page-switch");
    // A large paged source: > 4 KiB so `open_paged` keeps a tail window.
    let mut source = SessionManager::create("C:/repo", &dir).unwrap();
    source
        .append_message(user_message(&"x".repeat(6_000)))
        .unwrap();
    source
        .append_message(assistant_message("done", StopReason::Stop))
        .unwrap();
    let source_path = source.path().to_path_buf();

    let mut paged = SessionManager::open_paged(&source_path, 512, 1).unwrap();
    assert!(
        paged.is_paged(),
        "the fixture must arm a tail window (file: {} bytes)",
        std::fs::metadata(&source_path).unwrap().len()
    );

    // A second, small session to switch to.
    let mut target = SessionManager::create("C:/repo", &dir).unwrap();
    target.append_message(user_message("small")).unwrap();
    let target_path = target.path().to_path_buf();

    paged.set_session_file(&target_path, None).unwrap();
    assert!(
        !paged.is_paged(),
        "the tail window belongs to the outgoing file and must be dropped"
    );
    assert!(paged.paged_window().is_none());
    // The switch is fully usable: the replacement transcript is whole-resident.
    assert_eq!(
        paged.build_session_messages().len(),
        1,
        "the switched manager addresses the replacement transcript"
    );
}

// ---------------------------------------------------------------------------
// M35: a failed startup pair never leaves a lone `model_change` root
// ---------------------------------------------------------------------------

/// M35: when the SECOND startup row fails, the FIRST is rolled back — memory
/// AND bytes.
///
/// The pair is one startup state. A surviving lone `model_change` root made a
/// later open read "the startup rows are already recorded", so the transcript
/// permanently lacked its thinking-level row. The test also pins the byte
/// side: the orphaned line must be truncated, or the next append would glue a
/// second row onto a file that already claims one.
///
/// The fixture opens a HEADER-ONLY file — the shape where startup rows
/// actually reach disk (`append_startup_state` is otherwise a memory-only
/// leading-rows list until the first conversation message creates the file) —
/// and arms the seam on the SECOND append, i.e. the pair's thinking-level row.
fn header_only_session(dir: &Path, label: &str) -> SessionManager {
    let path = dir.join(format!("{label}.jsonl"));
    std::fs::write(&path, "").expect("create empty session file");
    let session = SessionManager::open(&path).expect("open normalizes it to a header");
    // (`entries()` hides the header, so a header-only manager reports none.)
    assert!(session.entries().is_empty(), "header only");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap().lines().count(),
        1,
        "the header line is on disk"
    );
    session
}

#[test]
fn a_failed_startup_pair_rolls_back_the_first_row() {
    let dir = temp_dir("startup-rollback");
    let mut session = header_only_session(&dir, "startup");
    let path = session.path().to_path_buf();
    let before = std::fs::read_to_string(&path).expect("header bytes");

    // Let the pair's first append (model_change) land; fail the second.
    session.fail_append_after_for_test(1, AppendFailure::BeforeWrite);
    assert!(
        session
            .append_startup_state("anthropic", "claude-sonnet-4-5", "high")
            .is_err(),
        "the pair reports the injected failure"
    );

    // Memory state: the first row is gone again, so the transcript is a fresh
    // session (nothing but the header).
    assert!(
        session.entries().is_empty(),
        "the rolled-back pair left no rows: {:?}",
        session.entries()
    );

    // Byte state: the orphaned model_change line was truncated, so the file is
    // the header alone again (an orphan would make the next open see
    // "already recorded" and drop the thinking-level row forever).
    session.sync_now().ok();
    let after = std::fs::read_to_string(&path).expect("after rollback");
    assert_eq!(
        after, before,
        "the orphaned model_change line must be truncated away"
    );
}

/// M35 (retry): after the rollback the same pair can be appended again, and
/// the reopened transcript carries BOTH rows in order.
#[test]
fn startup_state_can_be_retried_after_a_failed_pair() {
    let dir = temp_dir("startup-retry");
    let mut session = header_only_session(&dir, "retry");

    session.fail_append_after_for_test(1, AppendFailure::BeforeWrite);
    assert!(
        session
            .append_startup_state("anthropic", "claude-sonnet-4-5", "high")
            .is_err(),
        "the first attempt fails on its second row"
    );
    assert!(
        session
            .append_startup_state("anthropic", "claude-sonnet-4-5", "high")
            .unwrap(),
        "the retry must see a fresh session and append both rows"
    );

    let path = session.path().to_path_buf();
    session.sync_now().unwrap();
    let lines = lines_of(&path);
    let model_rows = lines
        .iter()
        .filter(|line| line["type"] == "model_change")
        .count();
    let thinking_rows = lines
        .iter()
        .filter(|line| line["type"] == "thinking_level_change")
        .count();
    assert_eq!(model_rows, 1, "exactly one model_change line: {lines:#?}");
    assert_eq!(
        thinking_rows, 1,
        "the retry's thinking-level row landed: {lines:#?}"
    );
    // The file is valid JSONL: reopening sees both rows and no orphan.
    let reopened = SessionManager::open(&path).unwrap();
    let types: Vec<&str> = reopened
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::ModelChange(_) => Some("model_change"),
            FileEntry::ThinkingLevelChange(_) => Some("thinking_level"),
            _ => None,
        })
        .collect();
    assert_eq!(
        types,
        vec!["model_change", "thinking_level"],
        "reopen order"
    );
}

/// Seam self-check: the "fail from append N on" window must fail the Nth
/// append and every later one, while earlier appends land.
#[test]
fn persistent_append_seam_fails_from_the_armed_index_on() {
    let dir = temp_dir("seam-check");
    let mut session = SessionManager::create("C:/repo", &dir).unwrap();
    session.append_message(user_message("first")).unwrap();
    session.fail_appends_after_for_test(1, AppendFailure::BeforeWrite);
    // Append 2 (skip=1 -> one more passes) lands.
    session.append_message(user_message("second")).unwrap();
    // Appends 3 and 4 fail, and the seam does not consume itself.
    assert!(session.append_message(user_message("third")).is_err());
    assert!(session.append_message(user_message("fourth")).is_err());
    assert_eq!(
        session.entries().len(),
        2,
        "only the two pre-seam appends are stored"
    );
}
