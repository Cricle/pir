//! The cached append handle's per-row staleness check.
//!
//! The check is fused into ONE attribute-only open that yields BOTH the path's
//! length and its identity (`append_target_probe`), but it still runs on EVERY
//! appended row — never sampled, never throttled. These tests pin the three
//! shapes that matter: the same file (no reopen), a same-length replacement
//! under the live handle (reopen before the row is written, never into the
//! superseded inode), and a truncation under the live handle (reopen, no write
//! at the stale offset).

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use pir_ai_types::{ContentBlock, Message, TextContent, UserMessage, UserRole};
use pir_session::session_manager::{self, SessionManager};

fn temp_dir(name: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("pir-append-handle-{name}-{stamp}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn message(text: &str) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: vec![ContentBlock::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })],
        tools_added: None,
        tools_removed: None,
        timestamp: 1_767_000_000_000,
        sections: None,
    })
}

fn lines_of(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).expect("every line is complete JSON"))
        .collect()
}

fn last_user_text(lines: &[serde_json::Value]) -> &str {
    lines
        .last()
        .and_then(|line| line.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(|content| content.get(0))
        .and_then(|block| block.get("text"))
        .and_then(serde_json::Value::as_str)
        .expect("the last entry is a user message")
}

/// The reopen counter is process-global; these tests assert deltas around the
/// appends they perform, so they must not observe each other's reopens.
static APPEND_PROBE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Happy path: the cached handle keeps matching the same file, so no append
/// reopens (and re-scans) the transcript. This is what the fused probe must
/// not break: a spurious mismatch would reopen on every row.
#[test]
fn cached_handle_stays_valid_for_same_file_appends() {
    let _serial = APPEND_PROBE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let dir = TempDirGuard(temp_dir("happy"));
    let mut session = SessionManager::create("C:/repo", &dir.0).unwrap();
    session.append_message(message("first")).unwrap();
    let path = session.session_file().expect("session path").to_path_buf();
    let before = session_manager::session_append_reopens();
    for index in 0..3 {
        session
            .append_message(message(&format!("same-file {index}")))
            .unwrap();
    }
    assert_eq!(
        session_manager::session_append_reopens() - before,
        0,
        "appends to an unchanged file must reuse the cached handle"
    );
    let lines = lines_of(&path);
    assert_eq!(lines.len(), 5, "header + first + three appends");
    assert_eq!(last_user_text(&lines), "same-file 2");
}

/// A transcript REPLACED under the live handle (same byte length, new inode)
/// must be caught before the next row is written: the append lands in the
/// replacement and the superseded inode stays byte-identical.
#[test]
fn a_replaced_file_under_the_cached_handle_is_reopened_before_the_next_row() {
    let _serial = APPEND_PROBE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let dir = TempDirGuard(temp_dir("replace"));
    let mut session = SessionManager::create("C:/repo", &dir.0).unwrap();
    session.append_message(message("kept")).unwrap();
    let path = session.session_file().expect("session path").to_path_buf();
    // Keep the superseded inode reachable after the replacement unlinks it.
    let old_inode = dir.0.join("old-inode.jsonl");
    std::fs::hard_link(&path, &old_inode).unwrap();
    let old_bytes = std::fs::read(&old_inode).unwrap();

    // A same-length replacement published atomically over the path: length
    // alone cannot tell the two files apart, only the identity can.
    let original = std::fs::read_to_string(&path).unwrap();
    let replacement = original.replace("\"kept\"", "\"KEPT\"");
    assert_eq!(replacement.len(), original.len(), "same-length replacement");
    let temp = dir.0.join("replacement.tmp");
    std::fs::write(&temp, &replacement).unwrap();
    std::fs::rename(&temp, &path).unwrap();

    let before = session_manager::session_append_reopens();
    session.append_message(message("after replace")).unwrap();
    assert_eq!(
        session_manager::session_append_reopens() - before,
        1,
        "a replaced file must invalidate the cached handle exactly once"
    );
    let lines = lines_of(&path);
    assert_eq!(lines.len(), 3, "header + replacement + append");
    assert_eq!(last_user_text(&lines), "after replace");
    assert_eq!(
        std::fs::read(&old_inode).unwrap(),
        old_bytes,
        "the superseded inode must never receive the append"
    );
}

/// A transcript TRUNCATED under the live handle must be reopened (never
/// written at the stale offset); the repaired file holds the new row only.
#[test]
fn a_truncated_file_under_the_cached_handle_is_reopened_before_the_next_row() {
    let _serial = APPEND_PROBE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let dir = TempDirGuard(temp_dir("truncate"));
    let mut session = SessionManager::create("C:/repo", &dir.0).unwrap();
    session.append_message(message("lost")).unwrap();
    let path = session.session_file().expect("session path").to_path_buf();
    // Drop the LAST complete row externally, leaving a clean line boundary.
    let content = std::fs::read_to_string(&path).unwrap();
    let header_end = content.find('\n').unwrap() + 1;
    assert_eq!(
        content[header_end..].lines().count(),
        1,
        "fixture: header + one row"
    );
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(header_end as u64)
        .unwrap();

    let before = session_manager::session_append_reopens();
    session.append_message(message("after truncate")).unwrap();
    assert_eq!(
        session_manager::session_append_reopens() - before,
        1,
        "a truncated file must invalidate the cached handle exactly once"
    );
    let lines = lines_of(&path);
    assert_eq!(lines.len(), 2, "header + the append, not a resurrected row");
    assert_eq!(last_user_text(&lines), "after truncate");
}
