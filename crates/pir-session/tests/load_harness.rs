//! perf-load-A in-process load harness (ignored by default; run explicitly).
//!
//! Drives the real `SessionManager` storage paths — the same code the CLI
//! uses — without process startup, so per-op costs of the session store can be
//! attributed under a multi-session / multi-agent shape.
//!
//! Run with:
//! ```text
//! cargo test -p pir-session --test load_harness -- --ignored --nocapture --test-threads=1
//! ```
//! Each test prints one `HARNESS {...}` JSON line; nothing here is a
//! correctness assertion (the crate's own suites keep that role).

use std::path::{Path, PathBuf};
use std::time::Instant;

use pir_ai_types::{ContentBlock, Message, TextContent, UserMessage, UserRole};
use pir_session::session_manager::SessionManager;

fn text_block(text: String) -> ContentBlock {
    ContentBlock::Text(TextContent {
        text,
        text_signature: None,
    })
}

fn user_message(turn: usize) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: vec![text_block(format!(
            "load turn {turn}: inspect the fixture and report the observable result \
             in one short paragraph so the transcript carries a representative body."
        ))],
        tools_added: None,
        tools_removed: None,
        timestamp: 1_767_000_000_000 + turn as u64,
        sections: None,
    })
}

fn pct(values: &mut [u128], p: f64) -> u128 {
    values.sort_unstable();
    let idx = ((values.len() as f64 - 1.0) * p).round() as usize;
    values[idx]
}

fn temp_root(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("pir-load-harness-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp root");
    dir
}

fn seed_session(dir: &Path, id: &str, turns: usize) -> PathBuf {
    let cwd = "C:/wp/empty/pir";
    let mut manager = SessionManager::create_with_id(cwd, dir, id).expect("seed session");
    for turn in 0..turns {
        manager
            .append_message(user_message(turn))
            .expect("seed append");
    }
    manager.sync_now().expect("sync seed");
    drop(manager);
    pir_session::session_manager::SessionManager::find_session_by_id(dir, id)
        .expect("seeded session file")
}

/// Lookup cost vs number of sessions in the directory: the resuming shape
/// (every process/agent resolves its `--session-id` before a turn).
#[test]
#[ignore]
fn harness_lookup_vs_dir_size() {
    for target in [0usize, 25, 100, 200] {
        let dir = temp_root(&format!("lookup-{target}"));
        for i in 0..target {
            let _ = seed_session(&dir, &format!("fleet-{i:04}"), 1);
        }
        let mut hit = Vec::new();
        let mut miss = Vec::new();
        for _ in 0..20 {
            let t = Instant::now();
            let found = SessionManager::find_session_by_id(&dir, "fleet-0000");
            hit.push(t.elapsed().as_micros());
            assert_eq!(found.is_some(), target > 0);
            let t = Instant::now();
            let found = SessionManager::find_session_by_id(&dir, "absent-id-9999");
            miss.push(t.elapsed().as_micros());
            assert!(found.is_none());
        }
        println!(
            "HARNESS {{\"case\":\"lookup_vs_dir_size\",\"existing\":{},\"hit_p50_us\":{},\"hit_p95_us\":{},\"miss_p50_us\":{},\"miss_p95_us\":{}}}",
            target,
            pct(&mut hit.clone(), 0.5),
            pct(&mut hit, 0.95),
            pct(&mut miss.clone(), 0.5),
            pct(&mut miss, 0.95)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Per-append cost, persisted vs in-memory, on a fresh session.
#[test]
#[ignore]
fn harness_append_costs() {
    let dir = temp_root("append");
    let mut persisted = SessionManager::create("C:/wp/empty/pir", &dir).expect("create");
    let mut samples = Vec::new();
    for turn in 0..40 {
        let t = Instant::now();
        persisted
            .append_message(user_message(turn))
            .expect("append");
        samples.push(t.elapsed().as_micros());
    }
    let mut mem = SessionManager::in_memory("C:/wp/empty/pir", None).expect("in-memory");
    let mut mem_samples = Vec::new();
    for turn in 0..40 {
        let t = Instant::now();
        mem.append_message(user_message(turn)).expect("append");
        mem_samples.push(t.elapsed().as_micros());
    }
    println!(
        "HARNESS {{\"case\":\"append_costs\",\"persisted_p50_us\":{},\"persisted_p95_us\":{},\"inmem_p50_us\":{},\"bytes\":{}}}",
        pct(&mut samples.clone(), 0.5),
        pct(&mut samples, 0.95),
        pct(&mut mem_samples, 0.5),
        std::fs::metadata(persisted.session_file().expect("path"))
            .map(|m| m.len())
            .unwrap_or(0)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// How append cost scales with transcript length (same manager, 400 rows).
#[test]
#[ignore]
fn harness_append_prefix_scaling() {
    let dir = temp_root("prefix");
    let mut manager = SessionManager::create("C:/wp/empty/pir", &dir).expect("create");
    let mut buckets: Vec<(usize, u128, u128)> = Vec::new();
    let mut samples = Vec::new();
    for turn in 0..400 {
        let t = Instant::now();
        manager.append_message(user_message(turn)).expect("append");
        samples.push(t.elapsed().as_micros());
        if (turn + 1) % 100 == 0 {
            buckets.push((
                turn + 1,
                pct(&mut samples.clone(), 0.5),
                pct(&mut samples.clone(), 0.95),
            ));
        }
    }
    println!(
        "HARNESS {{\"case\":\"append_prefix_scaling\",\"buckets\":{}}}",
        serde_json::json!(buckets
            .iter()
            .map(|(n, p50, p95)| serde_json::json!({"rows": n, "p50_us": p50, "p95_us": p95}))
            .collect::<Vec<_>>())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Create cost vs number of sessions already in the directory (the fleet
/// shape: one session dir with ~100 transcripts).
#[test]
#[ignore]
fn harness_create_vs_dir_size() {
    let cwd = "C:/wp/empty/pir";
    for target in [0usize, 25, 50, 100, 200] {
        let dir = temp_root(&format!("create-{target}"));
        for i in 0..target {
            let _ = seed_session(&dir, &format!("seed-{i:04}"), 1);
        }
        let mut samples = Vec::new();
        for i in 0..20 {
            let id = format!("new-{i:04}");
            let t = Instant::now();
            let manager = SessionManager::create_with_id(cwd, &dir, &id).expect("create");
            samples.push(t.elapsed().as_micros());
            drop(manager);
        }
        println!(
            "HARNESS {{\"case\":\"create_vs_dir_size\",\"existing\":{},\"p50_us\":{},\"p95_us\":{}}}",
            target,
            pct(&mut samples.clone(), 0.5),
            pct(&mut samples, 0.95)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Listing / open costs on a 100-session directory of 10-turn sessions.
#[test]
#[ignore]
fn harness_list_and_open() {
    let dir = temp_root("list");
    let mut one = None;
    for i in 0..100 {
        let path = seed_session(&dir, &format!("fleet-{i:04}"), 10);
        if i == 0 {
            one = Some(path);
        }
    }
    let cwd = "C:/wp/empty/pir";
    let mut samples = Vec::new();
    for _ in 0..20 {
        let t = Instant::now();
        let listed = SessionManager::list_sessions(&dir, Some(cwd));
        samples.push(t.elapsed().as_micros());
        assert_eq!(listed.len(), 100);
    }
    let list_p50 = pct(&mut samples.clone(), 0.5);
    let list_p95 = pct(&mut samples, 0.95);
    let mut hs = Vec::new();
    for _ in 0..20 {
        let t = Instant::now();
        let headers = SessionManager::list_session_headers(&dir, Some(cwd));
        hs.push(t.elapsed().as_micros());
        assert_eq!(headers.len(), 100);
    }
    let mut opens = Vec::new();
    let path = one.expect("one path");
    for _ in 0..20 {
        let t = Instant::now();
        let manager = SessionManager::open(&path).expect("open");
        opens.push(t.elapsed().as_micros());
        drop(manager);
    }
    println!(
        "HARNESS {{\"case\":\"list_and_open\",\"sessions\":100,\"list_p50_us\":{},\"list_p95_us\":{},\"headers_p50_us\":{},\"headers_p95_us\":{},\"open_p50_us\":{},\"open_p95_us\":{}}}",
        list_p50,
        list_p95,
        pct(&mut hs.clone(), 0.5),
        pct(&mut hs, 0.95),
        pct(&mut opens.clone(), 0.5),
        pct(&mut opens, 0.95)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Many agents at once: T threads, each its own session, same directory.
#[test]
#[ignore]
fn harness_multi_session_threads() {
    let cwd = "C:/wp/empty/pir";
    for threads in [5usize, 10, 25] {
        let dir = temp_root(&format!("threads-{threads}"));
        let start = Instant::now();
        let mut handles = Vec::new();
        for t in 0..threads {
            let dir = dir.clone();
            handles.push(std::thread::spawn(move || {
                let mut manager =
                    SessionManager::create_with_id(cwd, &dir, &format!("agent-{t:03}"))
                        .expect("create");
                let mut samples = Vec::new();
                for turn in 0..10 {
                    let t0 = Instant::now();
                    manager.append_message(user_message(turn)).expect("append");
                    samples.push(t0.elapsed().as_micros());
                }
                manager.sync_now().expect("sync");
                samples
            }));
        }
        let mut all = Vec::new();
        for h in handles {
            all.extend(h.join().expect("thread"));
        }
        let wall = start.elapsed().as_micros();
        println!(
            "HARNESS {{\"case\":\"multi_session_threads\",\"threads\":{},\"appends\":{},\"wall_us\":{},\"p50_us\":{},\"p95_us\":{}}}",
            threads,
            all.len(),
            wall,
            pct(&mut all.clone(), 0.5),
            pct(&mut all, 0.95)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The two raw probes the per-append staleness check pays for every row.
#[test]
#[ignore]
fn harness_identity_probe_cost() {
    let dir = temp_root("identity");
    let path = seed_session(&dir, "probe", 1);
    let mut metadata_samples = Vec::new();
    let mut identity_samples = Vec::new();
    let mut both_samples = Vec::new();
    let mut fused_samples = Vec::new();
    let mut lockstat_samples = Vec::new();
    let lock_path = path.with_extension("jsonl.lock");
    let _ = std::fs::write(
        &lock_path,
        "pid=0
token=probe
",
    );
    for _ in 0..200 {
        let t = Instant::now();
        let _len = std::fs::metadata(&path).map(|m| m.len());
        metadata_samples.push(t.elapsed().as_nanos());

        let t = Instant::now();
        let _id = pir_session::file_identity::identity_at(&path);
        identity_samples.push(t.elapsed().as_nanos());

        // OLD append staleness shape: two path opens.
        let t = Instant::now();
        let _len = std::fs::metadata(&path).map(|m| m.len());
        let _id = pir_session::file_identity::identity_at(&path);
        both_samples.push(t.elapsed().as_nanos());

        // NEW shape: ONE attribute-only open yields length AND identity.
        let t = Instant::now();
        let fused = fused_append_probe(&path);
        fused_samples.push(t.elapsed().as_nanos());
        assert!(fused.is_some(), "the fused probe resolves a live session");

        // OLD per-row lock-touch probe (`symlink_metadata` on the lock).
        let t = Instant::now();
        let _age = std::fs::symlink_metadata(&lock_path).ok();
        lockstat_samples.push(t.elapsed().as_nanos());
    }
    println!(
        "HARNESS {{\"case\":\"identity_probe_cost\",\"metadata_p50_ns\":{},\"identity_p50_ns\":{},\"both_p50_ns\":{},\"both_p95_ns\":{},\"fused_p50_ns\":{},\"fused_p95_ns\":{},\"lock_stat_p50_ns\":{}}}",
        pct(&mut metadata_samples, 0.5),
        pct(&mut identity_samples, 0.5),
        pct(&mut both_samples.clone(), 0.5),
        pct(&mut both_samples, 0.95),
        pct(&mut fused_samples.clone(), 0.5),
        pct(&mut fused_samples, 0.95),
        pct(&mut lockstat_samples, 0.5)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The production shape of `append_target_probe` (impl_1.rs), rebuilt from
/// public APIs: ONE `FILE_READ_ATTRIBUTES` open on which BOTH the length
/// (`File::metadata`) and the identity (`identity_of`) are read.
#[cfg(windows)]
fn fused_append_probe(path: &Path) -> Option<(pir_session::file_identity::FileIdentity, u64)> {
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
        .ok()?;
    let len = file.metadata().ok()?.len();
    Some((pir_session::file_identity::identity_of(&file)?, len))
}

#[cfg(unix)]
fn fused_append_probe(path: &Path) -> Option<(pir_session::file_identity::FileIdentity, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((
        pir_session::file_identity::FileIdentity::of_metadata(&metadata)?,
        metadata.len(),
    ))
}
