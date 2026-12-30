//! Recovery watermark vs. scan coherence.
//!
//! `recover` replays `main.jsonl` in a streaming scan and then records the
//! file's length as the watermark its commits check against. The watermark
//! used to be read only after the whole sidecar replay, so a marker another
//! writer appended inside that window was counted by the watermark while being
//! absent from memory: the next commit passed its `actual_len == expected_len`
//! check, minted the same `Seq` the invisible marker had used, and the store
//! became unopenable ("Commit sequence does not strictly increase").
//!
//! These tests drive the exact interleaving with the crate's
//! `set_before_watermark_hook` seam, which runs between the replay scan and
//! the watermark read.

use pir_durable::storage::jsonl::set_before_watermark_hook;
use pir_durable::{
    ConversationId, ConversationRecord, JsonlStorage, Seq, Storage, StorageWrite,
};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// The exact bytes of a `seq = 2` commit marker, captured from a real commit
/// so the interleaved append is byte-identical to what a second writer would
/// produce.
static INTERLEAVED_MARKER: OnceLock<Vec<u8>> = OnceLock::new();

fn temp_directory(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("pir-jsonl-{tag}-{}-{stamp}", std::process::id()))
}

fn conversation(id: i64) -> ConversationRecord {
    ConversationRecord {
        id: ConversationId::from_raw(id),
        parent: None,
        owner: None,
    }
}

/// The "other writer": append the captured marker to `main.jsonl` exactly where
/// recovery has finished its replay scan but has not read the watermark yet.
fn append_interleaved_marker(main_path: &Path) {
    use std::io::Write;

    let line = INTERLEAVED_MARKER.get().expect("marker bytes captured");
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(main_path)
        .expect("open main log for the interleaved append");
    file.write_all(line).expect("append interleaved marker");
    file.flush().expect("flush interleaved marker");
}

/// Capture the marker line a real second commit writes, so the seam appends a
/// commit-shaped line (not hand-built JSON).
async fn capture_second_commit_marker(scratch: &Path) {
    let template = JsonlStorage::open(scratch)
        .await
        .expect("open template store");
    template
        .commit(vec![StorageWrite::Conversation {
            value: conversation(1),
        }])
        .await
        .expect("template commit 1");
    template
        .commit(vec![StorageWrite::Conversation {
            value: conversation(2),
        }])
        .await
        .expect("template commit 2");
    let text = tokio::fs::read_to_string(scratch.join("main.jsonl"))
        .await
        .expect("read template log");
    let mut lines = text.lines();
    assert!(lines.next().is_some(), "template commit 1 marker");
    let second = lines.next().expect("template commit 2 marker");
    assert!(
        lines.next().is_none(),
        "the template store holds exactly two markers"
    );
    INTERLEAVED_MARKER
        .set(format!("{second}\n").into_bytes())
        .expect("marker captured once");
}

/// A marker appended between the replay scan and the watermark read must be
/// replayed exactly once: it is visible after `open`, its sequence is not
/// minted again, and a later open does not find a duplicate sequence.
#[tokio::test]
async fn marker_appended_between_the_scan_and_the_watermark_is_replayed_once() {
    let scratch = temp_directory("watermark-template");
    tokio::fs::create_dir_all(&scratch)
        .await
        .expect("create template directory");
    capture_second_commit_marker(&scratch).await;

    let directory = temp_directory("recovery-watermark");
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create fixture directory");
    let storage = JsonlStorage::open(&directory)
        .await
        .expect("open fixture store");
    storage
        .commit(vec![StorageWrite::Conversation {
            value: conversation(1),
        }])
        .await
        .expect("fixture commit");
    drop(storage);

    set_before_watermark_hook(Some(Box::new(|main_path: &Path| {
        append_interleaved_marker(main_path);
    })));
    let reopened = match JsonlStorage::open(&directory).await {
        Ok(reopened) => reopened,
        Err(error) => {
            set_before_watermark_hook(None);
            panic!("recovery must replay the interleaved marker, got: {error}");
        }
    };

    // Replayed: the conversation the interleaved marker created exists.
    assert!(
        reopened
            .conversation(ConversationId::from_raw(2))
            .await
            .expect("read replayed conversation")
            .is_some(),
        "the marker appended between the scan and the watermark read must be replayed"
    );
    // Its sequence is spent, so the next commit must not reuse `seq = 2`.
    let seq = reopened
        .commit(vec![])
        .await
        .expect("commit after recovery");
    assert_eq!(
        seq,
        Seq::from_raw(3),
        "the replayed marker's sequence must not be minted again"
    );
    drop(reopened);

    // Exactly once: the log now holds the two original markers plus the empty
    // commit, and reopening replays them without a duplicate-sequence failure.
    let text = tokio::fs::read_to_string(directory.join("main.jsonl"))
        .await
        .expect("read recovered log");
    assert_eq!(
        text.lines().count(),
        3,
        "one marker per commit: no marker may be re-appended by recovery"
    );
    let again = JsonlStorage::open(&directory)
        .await
        .expect("reopen recovers without duplicate sequences");
    assert!(
        again
            .conversation(ConversationId::from_raw(2))
            .await
            .expect("read conversation after reopen")
            .is_some(),
        "the replayed state must survive a reopen"
    );
    assert_eq!(
        again.commit(vec![]).await.expect("commit after reopen"),
        Seq::from_raw(4),
        "each marker is replayed once, so the sequence advances by one per commit"
    );

    let _ = tokio::fs::remove_dir_all(&directory).await;
    let _ = tokio::fs::remove_dir_all(&scratch).await;
}
