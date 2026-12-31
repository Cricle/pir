//! Sidecar rewrite temps: one owner per attempt, never a shared path, and a
//! live owner's temp is never reaped by a peer's recovery.
//!
//! Before the fix every rewrite used the fixed `<sidecar>.reclaim` name and
//! `recovery` deleted every `*.reclaim` it found. Two writers could truncate
//! each other's temp and install a mixed content; a peer's recovery could
//! delete a temp that was still being written.

use pir_durable::storage::jsonl::{replace_sidecar_file, replace_sidecar_suffix, RECLAIM_SUFFIX};
use pir_durable::{JsonlStorage, Storage};

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const LINES: usize = 4_000;
const WORKERS: usize = 6;
const ROUNDS: usize = 3;

fn temp_dir(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("pir-jsonl-{tag}-{}-{stamp}", std::process::id()))
}

/// A sidecar image and the byte offset of every line start.
fn seeded_image() -> (Vec<u8>, Vec<usize>) {
    let mut image = Vec::new();
    let mut offsets = Vec::new();
    for index in 0..LINES {
        offsets.push(image.len());
        image.extend_from_slice(format!("{{\"line\":{index}}}\n").as_bytes());
    }
    (image, offsets)
}

/// Names in `directory` that are reclaim temps (any shape).
fn reclaim_temps(names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|name| name.ends_with(RECLAIM_SUFFIX))
        .cloned()
        .collect()
}

async fn names(directory: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut entries = tokio::fs::read_dir(directory)
        .await
        .expect("list directory");
    while let Some(entry) = entries.next_entry().await.expect("entry") {
        if let Ok(name) = entry.file_name().into_string() {
            out.push(name);
        }
    }
    out.sort();
    out
}

/// Concurrent rewrites of one sidecar: the installed file must be exactly ONE
/// attempt's output, never a mix of two temps.
///
/// Pre-fix all attempts shared `<sidecar>.reclaim`, so a truncate/write
/// interleaving could install a mixture (racy, hence several rounds).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_rewrites_of_one_sidecar_never_install_a_mixed_temp() {
    let directory = temp_dir("reclaim-concurrent");
    tokio::fs::create_dir_all(&directory)
        .await
        .expect("create directory");
    let (image, offsets) = seeded_image();

    for round in 0..ROUNDS {
        tokio::fs::write(directory.join("doc-1.jsonl"), &image)
            .await
            .expect("seed sidecar");
        // Every valid final content: the suffix of the seed starting at a line
        // start, or one of this round's replacement payloads.
        let replacements: Vec<String> = (0..WORKERS)
            .filter(|worker| worker % 2 == 1)
            .map(|worker| format!("{{\"replacement\":\"{round}-{worker}\"}}\n"))
            .collect();
        let is_valid = |installed: &[u8]| -> bool {
            if replacements
                .iter()
                .any(|replacement| replacement.as_bytes() == installed)
            {
                return true;
            }
            // A suffix of the seed is valid only when it begins at a line
            // start; anything else is a mixture of two attempts.
            let Some(offset) = image.len().checked_sub(installed.len()) else {
                return false;
            };
            offsets.binary_search(&offset).is_ok() && image[offset..] == *installed
        };

        let mut tasks = Vec::new();
        for worker in 0..WORKERS {
            let directory = directory.clone();
            let offset = offsets[(worker * 977) % offsets.len()] as u64;
            let replacement = format!("{{\"replacement\":\"{round}-{worker}\"}}\n");
            tasks.push(tokio::spawn(async move {
                if worker % 2 == 0 {
                    replace_sidecar_suffix(&directory, false, "doc-1.jsonl", offset).await;
                } else {
                    replace_sidecar_file(&directory, false, "doc-1.jsonl", &replacement).await;
                }
            }));
        }
        for task in tasks {
            task.await.expect("rewrite worker");
        }

        let installed = tokio::fs::read(directory.join("doc-1.jsonl"))
            .await
            .expect("read installed sidecar");
        assert!(
            is_valid(&installed),
            "round {round}: the installed sidecar is a MIX of concurrent rewrites: {:?}",
            String::from_utf8_lossy(&installed[..installed.len().min(120)])
        );
        let leftover = reclaim_temps(&names(&directory).await);
        assert!(
            leftover.is_empty(),
            "round {round}: a completed rewrite left temps behind: {leftover:?}"
        );
    }

    let _ = tokio::fs::remove_dir_all(&directory).await;
}

/// Recovery must not delete a FRESH temp (its attempt may still be running),
/// and must reap one whose attempt is long gone (stale mtime).
#[tokio::test]
async fn recovery_keeps_a_fresh_temp_and_reaps_a_stale_one() {
    let directory = temp_dir("reclaim-live");
    JsonlStorage::open(&directory)
        .await
        .expect("open empty store")
        .close()
        .await
        .expect("close");

    let name = format!("doc-1.jsonl.{}.42{RECLAIM_SUFFIX}", std::process::id());
    let temporary = directory.join(&name);
    tokio::fs::write(
        &temporary,
        b"rewrite in progress
",
    )
    .await
    .expect("create temp");

    JsonlStorage::open(&directory)
        .await
        .expect("open while a peer may be rewriting")
        .close()
        .await
        .expect("close");
    assert!(
        temporary.exists(),
        "recovery unlinked a FRESH rewrite temp (a live peer's attempt)"
    );

    // The attempt is long gone: an old mtime makes the temp an orphan.
    let old = SystemTime::now() - std::time::Duration::from_secs(60 * 60);
    let handle = std::fs::OpenOptions::new()
        .write(true)
        .open(&temporary)
        .expect("open temp");
    handle
        .set_times(std::fs::FileTimes::new().set_modified(old))
        .expect("age the temp");
    drop(handle);
    JsonlStorage::open(&directory)
        .await
        .expect("open after the owner would have left")
        .close()
        .await
        .expect("close");
    assert!(
        !temporary.exists(),
        "a stale rewrite temp is reaped on the next open"
    );

    let _ = tokio::fs::remove_dir_all(&directory).await;
}
