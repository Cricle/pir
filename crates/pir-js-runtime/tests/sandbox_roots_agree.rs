//! The sandbox root set has one computation ([`pir_js_runtime::paths::sandbox_roots`])
//! and every consumer must agree on it:
//!
//! 1. the fs/sqlite write fence (`NodeRuntime::effective_roots`),
//! 2. the `child_process` cwd fence (a spawn cwd the fence accepts),
//! 3. the loader-side roots the host installs at construction (the same
//!    `crate::paths` computation, observable through `effective_roots`).
//!
//! Plus the `process.chdir` override: `resolve_fs_path` joins relative paths
//! onto `NodeRuntime::cwd()`, so the root set the same check consults must
//! include that cwd too.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pir_js_runtime::pir_node::{NodeContext, NodeRuntime, NullHooks, SessionConfig};
use serde_json::{json, Value};

struct TestContext {
    cwd: PathBuf,
    generation: u64,
}

impl NodeContext for TestContext {
    fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }
    fn allowed_roots(&self) -> Vec<PathBuf> {
        Vec::new()
    }
    fn is_aborted(&self) -> bool {
        false
    }
    fn generation(&self) -> u64 {
        self.generation
    }
}

const GENERATION: u64 = 0x5111_0001;

fn runtime(allowed: Vec<PathBuf>, base: &Path) -> NodeRuntime {
    NodeRuntime::new(
        Arc::new(Mutex::new(allowed)),
        SessionConfig {
            cwd: base.to_path_buf(),
            mode: "print".to_owned(),
            has_ui: false,
            ..Default::default()
        },
        Arc::new(TestContext {
            cwd: base.to_path_buf(),
            generation: GENERATION,
        }),
        Arc::new(NullHooks),
    )
}

fn unique_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-js-roots-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create probe dir");
    dir
}

fn write_file(
    runtime: &NodeRuntime,
    path: &Path,
) -> Result<Value, pir_js_runtime::pir_node::NodeError> {
    runtime.invoke(
        "fs",
        "writeFile",
        &json!({ "path": path.to_string_lossy(), "dataText": "probe" }),
    )
}

fn spawn_in(
    runtime: &NodeRuntime,
    cwd: &Path,
) -> Result<Value, pir_js_runtime::pir_node::NodeError> {
    runtime.invoke(
        "child",
        "spawnStart",
        &json!({
            "cmd": "cmd",
            "args": ["/d", "/c", "exit 0"],
            "cwd": cwd.to_string_lossy(),
        }),
    )
}

/// Consumer agreement on the agent directory: `child_process` has always
/// accepted it; the fs fence (which advertises it in the module docs) must
/// accept exactly the same roots. This is the P1 reproduction: before the
/// consolidation `fs` answered EACCES while `child` spawned fine.
#[test]
fn fs_and_child_agree_on_the_agent_dir() {
    let base = unique_dir("base");
    let runtime = runtime(vec![base.clone()], &base);
    let agent = pir_js_runtime::paths::agent_dir();
    let probe = agent.join(format!("pir-roots-probe-{}.txt", std::process::id()));
    let written = write_file(&runtime, &probe);
    let spawned = spawn_in(&runtime, &agent);
    let _ = std::fs::remove_file(&probe);
    pir_js_runtime::pir_node::modules::child::release_generation(GENERATION);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(
        written.is_ok(),
        spawned.is_ok(),
        "fs fence and child_process cwd fence disagree on the agent dir: \
         fs={written:?} child={spawned:?}"
    );
    assert!(written.is_ok(), "fs write into the agent dir: {written:?}");
    assert!(
        spawned.is_ok(),
        "spawn with the agent dir as cwd: {spawned:?}"
    );
}

/// The documented root set (agent dir, `~/.pi` config root, OS temp, cwd):
/// both consumers accept a temp directory.
#[test]
fn fs_and_child_agree_on_the_temp_dir() {
    let base = unique_dir("base-temp");
    let scratch = unique_dir("scratch");
    let runtime = runtime(vec![base.clone()], &base);
    let written = write_file(&runtime, &scratch.join("probe.txt"));
    let spawned = spawn_in(&runtime, &scratch);
    pir_js_runtime::pir_node::modules::child::release_generation(GENERATION);
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&scratch);
    assert!(
        written.is_ok(),
        "fs write into the OS temp dir: {written:?}"
    );
    assert!(
        spawned.is_ok(),
        "spawn with an OS temp dir cwd: {spawned:?}"
    );
}

/// The root set is built from `NodeRuntime::cwd()` (the `process.chdir`
/// override) and keeps the immutable session base as a second entry.
#[test]
fn effective_roots_honor_process_chdir() {
    let base = unique_dir("base-chdir");
    // Make sure the chdir target is outside every implicit root (temp, agent
    // dir, `~/.pi`), so only the chdir-override entry can admit it.
    let outside_root = unique_dir_outside_temp("chdir-outside");
    let target = outside_root.join("chdir-target");
    std::fs::create_dir_all(&target).expect("create outside chdir target");

    let runtime = runtime(vec![base.clone()], &base);
    assert!(
        write_file(&runtime, &base.join("base-relative.txt")).is_ok(),
        "writes under the session base must stay allowed"
    );
    *runtime.cwd_override.lock().expect("cwd override lock") = Some(target.clone());
    let resolved_relative = runtime.cwd().join("relative.txt");
    let result = write_file(&runtime, &resolved_relative);
    assert!(
        result.is_ok(),
        "a relative write after process.chdir must be fenced by the runtime cwd \
         ({resolved_relative:?}): {result:?}"
    );
    assert!(resolved_relative.exists());
    let _ = std::fs::remove_dir_all(&outside_root);
    let _ = std::fs::remove_dir_all(&base);
}

/// A directory that is neither under the OS temp dir nor under the agent dir:
/// a unique leaf in the crate root (the test binary's cwd), which the test
/// removes. `target/` is not used: the crate-local directory is untracked and
/// a panic would leave build-tree litter behind.
fn unique_dir_outside_temp(tag: &str) -> PathBuf {
    let root = std::env::current_dir().expect("test cwd").join(format!(
        ".sandbox-roots-{tag}-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    std::fs::create_dir_all(&root).expect("create scratch dir");
    root
}

fn unique_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}
