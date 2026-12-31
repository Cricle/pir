//! Header-only listing (`SessionManager::list_session_headers`): ONE open per
//! transcript, with the same header, name and last-activity the two-open shape
//! produced.
//!
//! Before the fix the listing read every file twice — header + `session_info`
//! scan through one open, last-activity tail through a second — so a listing
//! of N sessions paid 2N opens (29.6 ms p50 per 100 sessions against 10.9 ms
//! for the single-open `list_sessions`). These tests pin the observable result
//! (id, cwd, name, activity, including the documented fallback to the file
//! mtime when the final row is longer than the activity tail window) and the
//! one-open claim itself.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use pir_ai_types::{ContentBlock, Message, TextContent, UserMessage, UserRole};
use pir_session::session_manager::{self, SessionManager};

fn temp_dir(name: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("pir-header-listing-{name}-{stamp}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn message(turn: u64, text: &str) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: vec![ContentBlock::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })],
        tools_added: None,
        tools_removed: None,
        timestamp: 1_767_000_000_000 + turn,
        sections: None,
    })
}

/// The open counter is process-global; the tests that assert it serialize.
static OPEN_PROBE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn seed(dir: &Path, id: &str, turns: u64) -> PathBuf {
    let mut manager = SessionManager::create_with_id("C:/repo", dir, id).expect("seed session");
    for turn in 0..turns {
        manager
            .append_message(message(turn, &format!("listing turn {turn}")))
            .expect("seed append");
    }
    manager.sync_now().expect("sync seed");
    manager.session_file().expect("session path").to_path_buf()
}

/// One open per file, and the listing carries the header identity plus the
/// numeric activity clock (not the mtime) for every session.
#[test]
fn header_listing_reports_header_name_and_activity_with_one_open_per_file() {
    let _serial = OPEN_PROBE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let dir = TempDirGuard(temp_dir("shape"));
    let mut paths = Vec::new();
    for index in 0..3u64 {
        paths.push(seed(&dir.0, &format!("fleet-{index}"), 2));
    }
    // Give one session a name through a `session_info` row.
    let mut named = SessionManager::open(&paths[0]).expect("open named session");
    named
        .append_session_info("alpha")
        .expect("name the session");
    named.sync_now().expect("sync named");
    drop(named);

    session_manager::reset_session_header_list_opens();
    session_manager::reset_session_header_list_file_reads();
    let headers = SessionManager::list_session_headers(&dir.0, Some("C:/repo"));
    assert_eq!(headers.len(), 3, "all three sessions are listed");
    assert_eq!(
        session_manager::session_header_list_opens(),
        3,
        "one open per session file"
    );
    assert_eq!(
        session_manager::session_header_list_file_reads(),
        3,
        "the header scan still counts one open per file"
    );

    for index in 0..3 {
        let id = format!("fleet-{index}");
        let summary = headers
            .iter()
            .find(|summary| summary.id == id)
            .unwrap_or_else(|| panic!("session {id} listed"));
        assert!(
            summary
                .cwd
                .replace(std::path::MAIN_SEPARATOR, "/")
                .eq_ignore_ascii_case("C:/repo"),
            "header cwd: {}",
            summary.cwd
        );
        assert_eq!(
            summary.modified,
            SystemTime::UNIX_EPOCH + Duration::from_millis(1_767_000_000_001),
            "activity is the newest numeric timestamp in the final row, not the mtime"
        );
    }
    let named = headers
        .iter()
        .find(|summary| summary.id == "fleet-0")
        .expect("named session listed");
    assert_eq!(named.name.as_deref(), Some("alpha"));
}

/// The documented fallback: a final row longer than the activity window
/// (`ACTIVITY_TAIL_BYTES` = 256 KiB) whose only numeric timestamp sits BEFORE
/// that window yields no timestamp, so the listing keeps the file mtime.
#[test]
fn activity_falls_back_to_mtime_when_the_final_row_exceeds_the_tail_window() {
    let _serial = OPEN_PROBE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let dir = TempDirGuard(temp_dir("tail-fallback"));
    let path = seed(&dir.0, "huge-tail", 1);
    let header_line = {
        let content = std::fs::read_to_string(&path).unwrap();
        content.lines().next().expect("header line").to_owned()
    };
    // A `session_info` row BEFORE the giant line: the name scan reads the whole
    // file on the same handle, so it must still find it.
    let info = "{\"type\":\"session_info\",\"id\":\"info-1\",\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"name\":\"tail-window\"}";
    // > 256 KiB after the only numeric timestamp: the window cannot see it.
    let mut huge = String::with_capacity(320 * 1024);
    huge.push_str("{\"type\":\"message\",\"timestamp\":1767000000123,\"padding\":\"");
    huge.push_str(&"a".repeat(300 * 1024));
    huge.push_str("\"}");
    let content = format!("{header_line}\n{info}\n{huge}\n");
    std::fs::write(&path, content.as_bytes()).unwrap();
    assert!(
        std::fs::metadata(&path).unwrap().len() > 256 * 1024,
        "the fixture must exceed the activity tail window"
    );

    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(mtime))
        .unwrap();
    // A concurrent append must not have moved the mtime we control.
    std::thread::sleep(Duration::from_millis(20));

    let headers = SessionManager::list_session_headers(&dir.0, None);
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].id, "huge-tail");
    assert_eq!(headers[0].name.as_deref(), Some("tail-window"));
    assert_eq!(
        headers[0].modified, mtime,
        "a final row longer than the tail window keeps the mtime fallback"
    );
}

/// A file that GROWS while it is being listed: the activity tail is read from
/// the same handle after the header scan, so a length movement between the
/// directory scan and the tail read must not produce an epoch/garbage value —
/// the listing keeps the newest timestamp it can see, or the mtime.
#[test]
fn listing_survives_a_file_growing_between_the_header_and_tail_reads() {
    let _serial = OPEN_PROBE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let dir = TempDirGuard(temp_dir("growing"));
    let path = seed(&dir.0, "growing", 1);
    let start_activity = SystemTime::UNIX_EPOCH + Duration::from_millis(1_767_000_000_000);
    let writer_path = path.clone();
    let writer = std::thread::spawn(move || {
        let mut manager = SessionManager::open(&writer_path).expect("writer open");
        for turn in 2..60u64 {
            manager
                .append_message(message(turn, "growth row"))
                .expect("append during listing");
        }
        manager.sync_now().expect("sync writer");
    });
    for _ in 0..40 {
        let headers = SessionManager::list_session_headers(&dir.0, None);
        assert_eq!(headers.len(), 1, "the growing file stays listed");
        assert_eq!(headers[0].id, "growing");
        assert!(
            headers[0].modified >= start_activity,
            "activity must never fall back to the epoch/garbage: {:?}",
            headers[0].modified
        );
    }
    writer.join().expect("writer thread");
}
