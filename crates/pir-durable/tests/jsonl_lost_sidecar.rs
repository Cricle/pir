//! A durable marker whose required sidecar never reached disk is a LOST batch,
//! not log corruption.
//!
//! Every commit appends its sidecar lines and then the main marker, and only
//! syncs when the store is opened with `fsync`. An unsynced store can therefore
//! lose the sidecar write while keeping the complete marker (power loss / host
//! crash). Recovery used to answer that with `Corruption("Missing confirmed
//! sidecar record …")`, which is indistinguishable from a damaged log and gave
//! the operator nothing to act on. It now returns `StorageError::Lost` naming
//! the sidecar file and the commit sequence that must be dropped, and the
//! production opener (`pir-core` `TaskHost::open_with_store_lock`) opts into
//! `fsync: true` so the unsynced shape is not the default there.

use pir_durable::{
    ConversationId, DocumentContent, DocumentCreate, DocumentFork, DocumentHistory, DocumentId,
    DocumentScope, JsonlStorage, Storage, StorageError, StorageWrite,
};
use serde_json::json;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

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
        kind: "pi.live".to_owned(),
        key: None,
        scope: DocumentScope::Conversation {
            conversation_id: ConversationId::from_raw(1),
        },
        history: Some(DocumentHistory::Latest),
        fork: Some(DocumentFork::Current),
    }
}

/// Remove the sidecar of the last commit's document, leaving its marker: the
/// exact on-disk shape a lost sidecar write leaves behind.
#[tokio::test]
async fn missing_sidecar_for_a_durable_marker_is_reported_as_lost() {
    let directory = temp_directory("lost-sidecar");
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create fixture directory");
    let storage = JsonlStorage::open(&directory)
        .await
        .expect("open fixture store");
    storage
        .commit(vec![StorageWrite::DocumentCreate {
            record: document_create(7),
            content: DocumentContent::Base {
                version: 1,
                value: serde_json::Map::from_iter([("count".to_owned(), json!(1))]),
            },
        }])
        .await
        .expect("document create");
    drop(storage);

    tokio::fs::remove_file(directory.join("doc-7.jsonl"))
        .await
        .expect("remove the sidecar, keeping the marker");

    let error = match JsonlStorage::open(&directory).await {
        Ok(_) => panic!("a store missing a confirmed sidecar must not open as complete"),
        Err(error) => error,
    };
    let StorageError::Lost(message) = &error else {
        panic!("expected a diagnosable Lost error, got: {error:?}");
    };
    assert!(
        message.contains("doc-7.jsonl"),
        "the diagnostic must name the lost sidecar: {message}"
    );
    assert!(
        message.contains("sequence 1"),
        "the diagnostic must name the commit to drop: {message}"
    );

    // The verdict is stable: the same repair is needed on every attempt, so
    // the caller sees the same diagnosable error, never a generic corruption.
    let again = match JsonlStorage::open(&directory).await {
        Ok(_) => panic!("the lost batch cannot reappear by reopening"),
        Err(error) => error,
    };
    assert!(
        matches!(again, StorageError::Lost(_)),
        "reopening must repeat the Lost verdict, got: {again:?}"
    );

    let _ = tokio::fs::remove_dir_all(&directory).await;
}
