//! [P1] Runtime teardown must kill the whole process tree, not just the direct
//! child.
//!
//! Repro: a `shell: true` child runs `cmd.exe /C start /b <probe> /c ping …`,
//! which exits immediately and leaves the probe (a copy of `cmd.exe` with a
//! unique image name) running as a grandchild. After
//! `child::release_generation` — the `/reload` / session-quit teardown — the
//! grandchild must be gone.
//!
//! Before the fix only `Child::kill()` ran on the direct child, which had
//! already exited, so the probe survived. Now each runtime generation owns a
//! Windows Job Object with `KILL_ON_JOB_CLOSE`; every spawned child is assigned
//! to it, so closing the job on teardown terminates the tree.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pir_js_runtime::pir_node::{NodeContext, NodeRuntime, NullHooks, SessionConfig};
use serde_json::json;

const GENERATION: u64 = 0x5111_0002;

struct TestContext {
    cwd: PathBuf,
}

impl NodeContext for TestContext {
    fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }
    fn allowed_roots(&self) -> Vec<PathBuf> {
        vec![self.cwd.clone()]
    }
    fn is_aborted(&self) -> bool {
        false
    }
    fn generation(&self) -> u64 {
        GENERATION
    }
}

fn runtime(base: &Path) -> NodeRuntime {
    NodeRuntime::new(
        Arc::new(Mutex::new(vec![base.to_path_buf()])),
        SessionConfig {
            cwd: base.to_path_buf(),
            mode: "print".to_owned(),
            has_ui: false,
            ..Default::default()
        },
        Arc::new(TestContext {
            cwd: base.to_path_buf(),
        }),
        Arc::new(NullHooks),
    )
}

fn unique_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-js-tree-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create probe dir");
    dir
}

/// `tasklist` image-name probe: is a process with this exact image name alive?
fn probe_running(image: &str) -> bool {
    let filter = format!("IMAGENAME eq {image}");
    let output = std::process::Command::new("tasklist")
        .args(["/NH", "/FI", &filter])
        .output();
    match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout)
            .to_lowercase()
            .contains(&image.to_lowercase()),
        // A failed probe must not read as "alive": the wait loops would then
        // time out with a misleading message.
        Err(_) => false,
    }
}

fn wait_until(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    condition()
}

/// Kills and deletes the probe on every exit path, including a failed assert.
struct ProbeGuard {
    image: String,
    path: PathBuf,
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/IM", &self.image])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        // The image may still be locked for a moment after taskkill.
        let _ = std::fs::remove_file(&self.path);
    }
}

#[test]
fn teardown_kills_grandchildren() {
    let work = unique_dir("grandchild");
    let probe = work.join(format!("pir_tree_probe_{}.exe", std::process::id()));
    std::fs::copy(r"C:\Windows\System32\cmd.exe", &probe).expect("copy probe executable");
    let image = probe
        .file_name()
        .expect("probe file name")
        .to_string_lossy()
        .into_owned();
    let guard = ProbeGuard {
        image: image.clone(),
        path: probe.clone(),
    };

    let runtime = runtime(&work);
    // `shell: true`: the direct child is `cmd.exe /d /s /c "<line>"`; `start`
    // detaches the probe and the wrapper exits immediately — the exact orphan
    // shape the finding describes.
    let line = format!(
        "start \"\" /b \"{}\" /c ping -n 60 127.0.0.1",
        probe.display()
    );
    let started = runtime
        .invoke(
            "child",
            "spawnStart",
            &json!({ "cmd": line, "shell": true }),
        )
        .expect("spawn the shell wrapper");
    let id = started["id"].as_u64().expect("child id");

    assert!(
        wait_until(Duration::from_secs(15), || probe_running(&image)),
        "the grandchild never started; the repro is invalid"
    );
    eprintln!("[tree-kill] grandchild {image} alive before teardown: true");
    // Let the module observe the wrapper's exit, like a real spawnPoll pump.
    for _ in 0..20 {
        let _ = runtime.invoke("child", "spawnPoll", &json!({ "id": id, "waitMs": 10 }));
        std::thread::sleep(Duration::from_millis(10));
    }

    // Normal teardown: /reload, session quit, actor Shutdown.
    pir_js_runtime::pir_node::modules::child::release_generation(GENERATION);

    let gone = wait_until(Duration::from_secs(10), || !probe_running(&image));
    eprintln!(
        "[tree-kill] grandchild {image} alive after teardown: {}",
        !gone
    );
    assert!(
        gone,
        "the grandchild survived release_generation (orphan tree: {image})"
    );
    drop(guard);
    let _ = std::fs::remove_dir_all(&work);
}
