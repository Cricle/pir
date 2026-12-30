//! Behavior tests for session-id discovery (`find_session_by_id` /
//! `create_with_id`): the name fast path must never override the header, a
//! foreign file name must still resolve through the full scan, and a duplicate
//! id must still be refused.
//!
//! These pin the exact answers the pre-perf implementation produced; the
//! perf-load-A harness shows the scan count they no longer pay.

use std::path::{Path, PathBuf};

use pir_ai_types::{ContentBlock, Message, TextContent, UserMessage, UserRole};
use pir_session::session_manager::SessionManager;

const CWD: &str = "C:/wp/empty/pir";

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-session-id-lookup-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn user_message(turn: usize) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: vec![ContentBlock::Text(TextContent {
            text: format!("lookup test turn {turn}"),
            text_signature: None,
        })],
        tools_added: None,
        tools_removed: None,
        timestamp: 1_767_000_000_000 + turn as u64,
        sections: None,
    })
}

/// Write one hand-made session file whose FIRST LINE is a session header with
/// `header_id` (the only part discovery reads).
fn write_header_only_session(dir: &Path, file_name: &str, header_id: &str) -> PathBuf {
    let path = dir.join(file_name);
    let line = format!(
        "{{\"type\":\"session\",\"version\":3,\"id\":\"{header_id}\",\
         \"timestamp\":\"2026-12-30T00:00:00.000Z\",\"cwd\":\"{CWD}\"}}\n"
    );
    std::fs::write(&path, line).expect("write hand-made session");
    path
}

#[test]
fn find_session_by_id_resolves_pir_named_file() {
    let dir = temp_dir("pir-named");
    let id = "11111111-2222-3333-4444-555555555555";
    let mut manager = SessionManager::create_with_id(CWD, &dir, id).expect("create session");
    manager.append_message(user_message(0)).expect("append");

    let found = SessionManager::find_session_by_id(&dir, id).expect("lookup by id");
    assert_eq!(
        Some(found.clone()),
        manager.session_file().map(Path::to_path_buf),
        "the lookup must return the created file"
    );
    assert!(
        found
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(&format!("_{id}.jsonl"))),
        "pir names its file after the id: {}",
        found.display()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn find_session_by_id_falls_back_to_header_for_foreign_names() {
    let dir = temp_dir("foreign-name");
    let hand = write_header_only_session(&dir, "legacy-export.jsonl", "legacy-id-0001");

    assert_eq!(
        SessionManager::find_session_by_id(&dir, "legacy-id-0001"),
        Some(hand),
        "a file whose NAME does not encode the id must resolve through its header"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn find_session_by_id_does_not_trust_a_matching_name() {
    let dir = temp_dir("untrusted-name");
    // The name claims `ghost-id`, the header says otherwise: the header is the
    // authority, exactly as before the fast path existed.
    write_header_only_session(
        &dir,
        "2026-01-01T00-00-00-000Z_ghost-id.jsonl",
        "other-id-0001",
    );

    assert_eq!(
        SessionManager::find_session_by_id(&dir, "ghost-id"),
        None,
        "a name-only match with a different header id is not a session"
    );
    assert!(
        SessionManager::find_session_by_id(&dir, "other-id-0001").is_some(),
        "the same file still resolves under its real header id"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn duplicate_create_is_still_rejected() {
    let dir = temp_dir("duplicate");
    let id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let mut first = SessionManager::create_with_id(CWD, &dir, id).expect("first create");
    first.append_message(user_message(0)).expect("append");
    first.sync_now().expect("sync");
    drop(first);

    let error = SessionManager::create_with_id(CWD, &dir, id)
        .expect_err("a second transcript for one id must be refused");
    assert!(
        error.to_string().contains("already exists"),
        "unexpected error: {error}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_id_is_none_in_a_fleet_directory() {
    let dir = temp_dir("fleet");
    for i in 0..25 {
        let mut manager = SessionManager::create_with_id(CWD, &dir, &format!("fleet-{i:04}"))
            .expect("create fleet session");
        manager.append_message(user_message(i)).expect("append");
        manager.sync_now().expect("sync");
    }
    assert_eq!(SessionManager::find_session_by_id(&dir, "not-there"), None);
    for i in 0..25 {
        assert!(
            SessionManager::find_session_by_id(&dir, &format!("fleet-{i:04}")).is_some(),
            "fleet session {i} must resolve"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
