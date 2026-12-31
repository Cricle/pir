//! One torn-tail fixture drives every path to the same accepted offset.
//!
//! The policy is `torn_tail_accepted_len`: a JSONL log's accepted prefix is its
//! bytes through the last `\n`. Recovery's watermark, the explicit repair and
//! `append_file` must all stop at that byte for the same fixture — before the
//! unification each site re-derived the rule independently.

use pir_durable::storage::jsonl::{repair_torn_tail, sidecar_files, torn_tail_accepted_len};
use pir_durable::{
    ConversationId, DocumentContent, DocumentCreate, DocumentFork, DocumentHistory, DocumentId,
    DocumentScope, JsonlStorage, Op, Seg, Storage, StorageWrite,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A newline-less tail that would be a valid marker prefix plus the fragment
/// that never finished: a crash mid-append.
const TORN: &[u8] = b"{\"format\":1,\"type\":\"commit\",\"seq\":99,\"writ";

fn temp_dir(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("pir-jsonl-{tag}-{}-{stamp}", std::process::id()))
}

/// One document commit: a `main.jsonl` marker plus one `doc-50.jsonl` sidecar.
async fn seed(directory: &Path) {
    let storage = JsonlStorage::open(directory)
        .await
        .expect("open seed store");
    storage
        .commit(vec![StorageWrite::DocumentCreate {
            record: DocumentCreate {
                id: DocumentId::from_raw(50),
                kind: "torn.doc".to_owned(),
                key: None,
                scope: DocumentScope::Conversation {
                    conversation_id: ConversationId::from_raw(1),
                },
                history: Some(DocumentHistory::Rewindable),
                fork: Some(DocumentFork::Current),
            },
            content: DocumentContent::Base {
                version: 1,
                value: serde_json::Map::from_iter([("n".to_owned(), json!(1))]),
            },
        }])
        .await
        .expect("seed commit");
    storage.close().await.expect("close seed store");
}

async fn copy_directory(from: &Path, to: &Path) {
    tokio::fs::create_dir_all(to).await.expect("create copy");
    let mut entries = tokio::fs::read_dir(from).await.expect("list source");
    while let Some(entry) = entries.next_entry().await.expect("directory entry") {
        if entry.file_type().await.expect("file type").is_file() {
            tokio::fs::copy(entry.path(), to.join(entry.file_name()))
                .await
                .expect("copy file");
        }
    }
}

/// Append the torn fragment to a log; returns the whole torn byte image.
async fn tear(path: &Path) -> Vec<u8> {
    let mut bytes = tokio::fs::read(path).await.expect("read log");
    bytes.extend_from_slice(TORN);
    tokio::fs::write(path, &bytes)
        .await
        .expect("write torn log");
    bytes
}

async fn read(path: &Path) -> Vec<u8> {
    tokio::fs::read(path).await.expect("read log")
}

async fn cleanup(paths: &[PathBuf]) {
    for path in paths {
        let _ = tokio::fs::remove_dir_all(path).await;
    }
}

#[tokio::test]
async fn one_torn_fixture_drives_recovery_repair_and_append_to_the_same_offset() {
    let base = temp_dir("torn-policy");
    seed(&base).await;

    let main_torn = tear(&base.join("main.jsonl")).await;
    let sidecars = sidecar_files(&base).await.expect("list sidecars");
    assert_eq!(sidecars.len(), 1, "one document sidecar: {sidecars:?}");
    let sidecar_name = sidecars[0].clone();
    let sidecar_torn = tear(&base.join(&sidecar_name)).await;

    // The policy on the byte images: the accepted prefix stops before the torn
    // fragment on both logs.
    let accepted_main = torn_tail_accepted_len(&main_torn) as usize;
    let accepted_sidecar = torn_tail_accepted_len(&sidecar_torn) as usize;
    assert_eq!(accepted_main, main_torn.len() - TORN.len());
    assert_eq!(accepted_sidecar, sidecar_torn.len() - TORN.len());
    assert_eq!(main_torn[accepted_main - 1], b'\n');
    assert_eq!(sidecar_torn[accepted_sidecar - 1], b'\n');

    // Two IDENTICAL copies of the one fixture: one drives recovery, one the
    // explicit repair.
    let via_recovery = temp_dir("torn-policy-recovery");
    let via_repair = temp_dir("torn-policy-repair");
    copy_directory(&base, &via_recovery).await;
    copy_directory(&base, &via_repair).await;

    // Path A — recovery: pass 1 cuts the torn marker tail through the policy,
    // and the published watermark is the accepted prefix it replayed.
    let storage = JsonlStorage::open(&via_recovery)
        .await
        .expect("a torn tail must not fail the open");
    let recovered_main = read(&via_recovery.join("main.jsonl")).await;
    assert_eq!(
        recovered_main,
        main_torn[..accepted_main].to_vec(),
        "recovery cuts exactly the policy offset"
    );
    // A sidecar scan is deliberately read-only, so recovery leaves the torn
    // sidecar for the append path to cut.
    assert_eq!(
        read(&via_recovery.join(&sidecar_name)).await,
        sidecar_torn,
        "recovery must not touch a sidecar tail"
    );

    // Path B — the explicit repair of the same fixture.
    repair_torn_tail(&via_repair.join("main.jsonl"), "main.jsonl")
        .await
        .expect("repair main");
    let repaired_main = read(&via_repair.join("main.jsonl")).await;
    assert_eq!(
        repaired_main, recovered_main,
        "ONE fixture, ONE offset: repair == recovery"
    );

    // Path C — the write path: `append_file` cuts the same torn sidecar tail
    // before appending, so the fragment is never terminated or fused with the
    // new record.
    storage
        .commit(vec![StorageWrite::DocumentChange {
            id: DocumentId::from_raw(50),
            content: DocumentContent::Delta {
                version: 1,
                ops: vec![Op::Set(vec![Seg::Key("n".to_owned())], json!(2))],
            },
        }])
        .await
        .expect("append after a torn sidecar tail");
    let appended = read(&via_recovery.join(&sidecar_name)).await;
    assert_eq!(
        &appended[..accepted_sidecar],
        &sidecar_torn[..accepted_sidecar],
        "the retained prefix is untouched"
    );
    assert!(
        appended.len() > accepted_sidecar,
        "the new sidecar record is appended at the policy offset"
    );
    assert!(
        !appended.windows(TORN.len()).any(|window| window == TORN),
        "the torn fragment is cut, never terminated or fused"
    );
    storage.close().await.expect("close");

    // The append path left a well-formed log: it reopens and replays.
    let reopened = JsonlStorage::open(&via_recovery)
        .await
        .expect("reopen after the repaired append");
    reopened.close().await.expect("close reopened");

    cleanup(&[base, via_recovery, via_repair]).await;
}
