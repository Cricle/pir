//! `truncate_file` guards: a stale offset must never extend a file with NUL
//! bytes and never cut inside a line.
//!
//! Recovery and `append_file` compute the truncation offset from a scan that
//! finished earlier. If a peer's atomic sidecar rewrite (or its own recovery
//! cut) shrank the file in that window, the old `set_len` EXTENDED it and the
//! kernel filled the gap with NULs: one complete unparseable line, so the store
//! never opened again. If the file grew, the cut silently discarded confirmed
//! records. The guards make both cases a no-op, which the next recovery's
//! fresh scan repairs.

use pir_durable::storage::jsonl::truncate_file;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_directory(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("pir-jsonl-{tag}-{}-{stamp}", std::process::id()))
}

async fn fixture(directory: &PathBuf) -> PathBuf {
    tokio::fs::create_dir_all(directory)
        .await
        .expect("create fixture directory");
    let path = directory.join("sidecar.jsonl");
    tokio::fs::write(&path, b"aa\nbb\n")
        .await
        .expect("write fixture");
    path
}

/// The pre-fix failure: a stale offset beyond EOF made `set_len` grow the file
/// and NUL-fill the gap (`"aa\nbb\n\0\0\0\0"`), which the next open parses as
/// one unparseable line.
#[tokio::test]
async fn offset_beyond_eof_is_a_no_op_not_a_nul_fill() {
    let directory = temp_directory("truncate-extend");
    let path = fixture(&directory).await;

    truncate_file(&path, 10)
        .await
        .expect("a stale offset is not an error");

    let bytes = tokio::fs::read(&path).await.expect("read fixture");
    assert_eq!(
        bytes, b"aa\nbb\n",
        "a stale offset past EOF must leave the file untouched"
    );
    assert!(
        !bytes.contains(&0),
        "the file must never contain the NUL padding an extending set_len writes"
    );

    let _ = tokio::fs::remove_dir_all(&directory).await;
}

/// A cut inside a line is refused: the byte before the offset is not `\n`, so
/// the offset no longer names a line boundary (the file changed shape).
#[tokio::test]
async fn offset_inside_a_line_is_a_no_op() {
    let directory = temp_directory("truncate-midline");
    let path = fixture(&directory).await;

    truncate_file(&path, 4)
        .await
        .expect("a mid-line offset is not an error");

    assert_eq!(
        tokio::fs::read(&path).await.expect("read fixture"),
        b"aa\nbb\n",
        "a mid-line offset must not drop a partial line"
    );

    let _ = tokio::fs::remove_dir_all(&directory).await;
}

/// The guarded path still does its job: a real line-boundary offset cuts the
/// tail, and offset 0 empties the file.
#[tokio::test]
async fn line_boundary_offsets_still_truncate() {
    let directory = temp_directory("truncate-boundary");
    let path = fixture(&directory).await;

    truncate_file(&path, 3).await.expect("cut to a boundary");
    assert_eq!(
        tokio::fs::read(&path).await.expect("read fixture"),
        b"aa\n",
        "the boundary cut retains exactly the complete lines before it"
    );

    tokio::fs::write(&path, b"aa\nbb\n")
        .await
        .expect("rewrite fixture");
    truncate_file(&path, 0).await.expect("empty the file");
    assert_eq!(
        tokio::fs::read(&path).await.expect("read fixture"),
        b"",
        "offset 0 keeps nothing and needs no boundary byte"
    );

    let _ = tokio::fs::remove_dir_all(&directory).await;
}
