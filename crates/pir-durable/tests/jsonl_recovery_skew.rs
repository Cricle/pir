//! Recovery phase coherence: pass 1, the sidecar scan and pass 2 must describe
//! ONE `main.jsonl` prefix.
//!
//! `recover()` used to check only PASS 2's end offset against the file length.
//! A marker a second writer appended after pass 1 was therefore replayed
//! against pass-1 bookkeeping and a sidecar list read between the scans — and,
//! because every commit appends the sidecar BEFORE the marker, that interleaving
//! is the normal one. The replay then found no confirmed sidecar record for the
//! peer's `DocumentChange` and `open` returned
//! `Corruption("Missing confirmed sidecar record …")`: a false verdict on a
//! healthy log, retried by nobody because the length check passed.
//!
//! The fix requires both main scans to end at the same offset and abandons the
//! attempt (the fresh-instance retry in `open_with_options`) otherwise. This
//! test drives the exact window with the crate's `set_before_replay_hook` seam.

use pir_durable::storage::jsonl::set_before_replay_hook;
use pir_durable::{
    ConversationId, DocumentContent, DocumentCreate, DocumentFork, DocumentHistory, DocumentId,
    DocumentPoint, DocumentScope, JsonlStorage, Op, Seg, Seq, Storage, StorageWrite,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// The sidecar line and marker line of a `seq = 2` `DocumentChange` commit,
/// captured from a real commit so the interleaved append is byte-identical to
/// what a second writer produces.
#[derive(Debug)]
struct PeerCommit {
    sidecar_line: Vec<u8>,
    marker_line: Vec<u8>,
}

static PEER: OnceLock<PeerCommit> = OnceLock::new();

fn temp_directory(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("pir-jsonl-{tag}-{}-{stamp}", std::process::id()))
}

fn document_create(id: i64) -> DocumentCreate {
    DocumentCreate {
        id: DocumentId::from_raw(id),
        kind: "demo.doc".to_owned(),
        key: None,
        scope: DocumentScope::Conversation {
            conversation_id: ConversationId::from_raw(1),
        },
        history: Some(DocumentHistory::Rewindable),
        fork: Some(DocumentFork::Current),
    }
}

fn base(count: i64) -> DocumentContent {
    DocumentContent::Base {
        version: 1,
        value: serde_json::Map::from_iter([("count".to_owned(), json!(count))]),
    }
}

fn delta() -> DocumentContent {
    DocumentContent::Delta {
        version: 1,
        ops: vec![Op::Set(vec![Seg::Key("count".to_owned())], json!(2))],
    }
}

/// Capture the second line of a two-commit store: the `seq = 2` document
/// change's sidecar line and its commit marker.
async fn capture_peer_commit(scratch: &Path) {
    let template = JsonlStorage::open(scratch)
        .await
        .expect("open template store");
    template
        .commit(vec![StorageWrite::DocumentCreate {
            record: document_create(40),
            content: base(1),
        }])
        .await
        .expect("template document create");
    template
        .commit(vec![StorageWrite::DocumentChange {
            id: DocumentId::from_raw(40),
            content: delta(),
        }])
        .await
        .expect("template document change");

    let sidecar = tokio::fs::read_to_string(scratch.join("doc-40.jsonl"))
        .await
        .expect("read template sidecar");
    let main = tokio::fs::read_to_string(scratch.join("main.jsonl"))
        .await
        .expect("read template log");
    let mut sidecar_lines = sidecar.lines();
    let mut main_lines = main.lines();
    assert!(sidecar_lines.next().is_some(), "template base sidecar line");
    assert!(main_lines.next().is_some(), "template create marker");
    let sidecar_line = format!(
        "{}\n",
        sidecar_lines.next().expect("template change sidecar line")
    );
    let marker_line = format!("{}\n", main_lines.next().expect("template change marker"));
    assert!(
        sidecar_lines.next().is_none() && main_lines.next().is_none(),
        "the template store holds exactly two records per file"
    );
    PEER.set(PeerCommit {
        sidecar_line: sidecar_line.into_bytes(),
        marker_line: marker_line.into_bytes(),
    })
    .expect("peer commit captured once");
}

/// The "other writer": append the captured sidecar line first, then its marker
/// — the order every commit uses — after our sidecar scan has already run.
fn append_peer_commit(directory: &Path) {
    use std::io::Write;

    let peer = PEER.get().expect("peer commit captured");
    let mut sidecar = std::fs::OpenOptions::new()
        .append(true)
        .open(directory.join("doc-40.jsonl"))
        .expect("open sidecar for the interleaved append");
    sidecar
        .write_all(&peer.sidecar_line)
        .expect("append peer sidecar line");
    sidecar.flush().expect("flush peer sidecar line");
    let mut main = std::fs::OpenOptions::new()
        .append(true)
        .open(directory.join("main.jsonl"))
        .expect("open main log for the interleaved append");
    main.write_all(&peer.marker_line)
        .expect("append peer marker");
    main.flush().expect("flush peer marker");
}

/// A peer commit that lands after the sidecar scan but before the replay scan
/// must make `open` retry, not report the log as corrupt; the retry replays the
/// peer commit exactly once.
#[tokio::test]
async fn peer_commit_between_the_sidecar_scan_and_replay_is_retried_not_corrupt() {
    let scratch = temp_directory("skew-template");
    tokio::fs::create_dir_all(&scratch)
        .await
        .expect("create template directory");
    capture_peer_commit(&scratch).await;

    let directory = temp_directory("recovery-skew");
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create fixture directory");
    let storage = JsonlStorage::open(&directory)
        .await
        .expect("open fixture store");
    storage
        .commit(vec![StorageWrite::DocumentCreate {
            record: document_create(40),
            content: base(1),
        }])
        .await
        .expect("fixture document create");
    drop(storage);

    set_before_replay_hook(Some(Box::new(|directory: &Path| {
        append_peer_commit(directory);
    })));
    let reopened = match JsonlStorage::open(&directory).await {
        Ok(reopened) => reopened,
        Err(error) => {
            set_before_replay_hook(None);
            panic!(
                "a peer commit landing between recovery's scans is a retry, not corruption, got: {error}"
            );
        }
    };
    set_before_replay_hook(None);

    // Replayed: the peer's delta is part of the recovered document.
    let document = reopened
        .document(DocumentId::from_raw(40), DocumentPoint::Current)
        .await
        .expect("read recovered document")
        .expect("document present");
    assert_eq!(
        document.value.get("count"),
        Some(&json!(2)),
        "the peer's document change must be replayed by the retried recovery"
    );
    // Its sequence is spent, so the next commit must not reuse `seq = 2`.
    assert_eq!(
        reopened
            .commit(vec![])
            .await
            .expect("commit after recovery"),
        Seq::from_raw(3),
        "the retried recovery must account for the peer's marker"
    );
    drop(reopened);

    // Exactly once: a later open replays the same log without a duplicate
    // sequence and still sees the change.
    let again = JsonlStorage::open(&directory)
        .await
        .expect("reopen recovers without duplicate sequences");
    assert_eq!(
        again.commit(vec![]).await.expect("commit after reopen"),
        Seq::from_raw(4),
        "each marker is replayed once, so the sequence advances by one per commit"
    );

    let _ = tokio::fs::remove_dir_all(&directory).await;
    let _ = tokio::fs::remove_dir_all(&scratch).await;
}
