//! Caller-side deadlines must bound the JS body, not only the mailbox wait.
//!
//! `ExtensionHandle::call_tool` / `dispatch_command*` / `invoke_shortcut` /
//! `call_bash_operations` allocate a dispatch epoch and carry it into the
//! actor. A caller that stops waiting marks the epoch abandoned; the actor
//! skips a command that was still queued and drops the late `pi.*` /
//! `ctx.ui.*` side effects of one that keeps running. These tests pin both
//! halves with a real QuickJS runtime.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use pir::extensions::{ExtensionConfig, ExtensionHandle, ExtensionLimits, Notification};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-ext-epochs-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn start_and_load(
    temp: &TempDir,
    source: &str,
    call_timeout: Duration,
    hook_timeout: Duration,
) -> ExtensionHandle {
    let entry = temp.0.join("extension.js");
    std::fs::write(&entry, source).expect("write extension fixture");
    let handle = ExtensionHandle::start(ExtensionConfig {
        cwd: temp.0.clone(),
        mode: "headless".to_owned(),
        has_ui: false,
        model: None,
        session_id: None,
        system_prompt: String::new(),
        is_idle: true,
        limits: Some(ExtensionLimits {
            call_timeout,
            hook_timeout,
            ..ExtensionLimits::default()
        }),
        allow_process_exit: false,
        agent_dir: None,
    })
    .expect("start the extension actor");
    handle.load(&[entry]).await.expect("load the extension");
    handle
}

fn has_late_status(handle: &ExtensionHandle) -> bool {
    handle.has_notification(|notification| {
        matches!(
            notification,
            Notification::Status { key, .. } if key == "epoch-probe"
        )
    })
}

/// Tool, command and shortcut handlers that await past the caller budget and
/// then publish a status. The status must never reach the host queue.
const SLOW_SURFACES: &str = r#"
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
export default function (pi) {
    globalThis.__ran = { tool: 0, command: 0, shortcut: 0 };
    pi.registerTool({
        name: "slow_tool",
        parameters: { type: "object", properties: {} },
        execute: async (_id, _params, _signal, _onUpdate, ctx) => {
            await sleep(1200);
            globalThis.__ran.tool += 1;
            ctx.ui.setStatus("epoch-probe", "tool-late");
            return { content: [{ type: "text", text: "late" }] };
        },
    });
    pi.registerTool({
        name: "quick_tool",
        parameters: { type: "object", properties: {} },
        execute: async () => ({ content: [{ type: "text", text: "quick" }] }),
    });
    pi.registerCommand("slow_cmd", {
        handler: async (_args, ctx) => {
            await sleep(1200);
            globalThis.__ran.command += 1;
            ctx.ui.setStatus("epoch-probe", "command-late");
        },
    });
    pi.registerCommand("quick_cmd", { handler: async () => {} });
    pi.registerShortcut("ctrl+shift+e", {
        description: "slow",
        handler: async (ctx) => {
            await sleep(1200);
            globalThis.__ran.shortcut += 1;
            ctx.ui.setStatus("epoch-probe", "shortcut-late");
        },
    });
    pi.registerShortcut("ctrl+shift+q", {
        description: "quick",
        handler: async () => {},
    });
}
"#;

#[tokio::test(flavor = "current_thread")]
async fn a_timed_out_tool_call_drops_its_late_side_effects() {
    let temp = TempDir::new("tool");
    let handle = start_and_load(
        &temp,
        SLOW_SURFACES,
        Duration::from_millis(250),
        Duration::from_secs(5),
    )
    .await;

    let error = handle
        .call_tool("slow_tool", "c1", &json!({}))
        .await
        .expect_err("the tool body outlives the caller budget");
    assert!(error.to_string().contains("timed out"), "{error}");

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !has_late_status(&handle),
        "the timed-out tool must not publish its late status"
    );
    handle
        .call_tool("quick_tool", "c2", &json!({}))
        .await
        .expect("the runtime stays usable after a timed-out call");
}

#[tokio::test(flavor = "current_thread")]
async fn a_timed_out_command_drops_its_late_side_effects() {
    let temp = TempDir::new("command");
    let handle = start_and_load(
        &temp,
        SLOW_SURFACES,
        Duration::from_millis(250),
        Duration::from_secs(5),
    )
    .await;

    let error = handle
        .dispatch_command("slow_cmd", "")
        .await
        .expect_err("the command body outlives the caller budget");
    assert!(error.to_string().contains("timed out"), "{error}");

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !has_late_status(&handle),
        "the timed-out command must not publish its late status"
    );
    let outcome = handle
        .dispatch_command("quick_cmd", "")
        .await
        .expect("the runtime stays usable");
    assert!(outcome.ok, "{outcome:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_timed_out_shortcut_drops_its_late_side_effects() {
    let temp = TempDir::new("shortcut");
    let handle = start_and_load(
        &temp,
        SLOW_SURFACES,
        Duration::from_millis(250),
        Duration::from_secs(5),
    )
    .await;

    let error = handle
        .invoke_shortcut("ctrl+shift+e")
        .await
        .expect_err("the shortcut body outlives the caller budget");
    assert!(error.to_string().contains("timed out"), "{error}");

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !has_late_status(&handle),
        "the timed-out shortcut must not publish its late status"
    );
    let outcome = handle
        .invoke_shortcut("ctrl+shift+q")
        .await
        .expect("the runtime stays usable");
    assert!(outcome.ok, "{outcome:?}");
}

/// A synchronous host fn wedges the actor thread; the tool call queued behind
/// it has already timed out by the time the actor drains. The queued command
/// must be skipped WITHOUT running its JS body.
const WEDGED_ACTOR: &str = r#"
import { spawnSync } from "node:child_process";

export default function (pi) {
    let blocked = false;
    pi.on("session_start", () => {
        if (blocked) return;
        blocked = true;
        const command = process.platform === "win32"
            ? "ping -n 3 127.0.0.1 > NUL"
            : "sleep 2";
        // No `timeout` option: the host fn blocks the actor un-interruptibly.
        spawnSync(command, [], { shell: true });
    });
    pi.registerTool({
        name: "record",
        parameters: { type: "object", properties: {} },
        execute: async () => {
            globalThis.__record_ran = (globalThis.__record_ran ?? 0) + 1;
            return { content: [{ type: "text", text: "ran" }] };
        },
    });
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_queued_past_its_deadline_never_runs() {
    let temp = TempDir::new("queued");
    let handle = start_and_load(
        &temp,
        WEDGED_ACTOR,
        Duration::from_millis(200),
        Duration::from_secs(5),
    )
    .await;

    let emitter = {
        let handle = handle.clone();
        tokio::spawn(async move {
            let mut payload = json!({ "type": "session_start", "reason": "wedge" });
            handle
                .emit_with_timeout("session_start", &mut payload, Duration::from_secs(10))
                .await
        })
    };
    // Let the actor reach the synchronous host fn before queueing the tool.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        handle.pending_commands_for_tests() >= 1,
        "the wedging dispatch must already be in flight"
    );

    let error = handle
        .call_tool("record", "queued-1", &json!({}))
        .await
        .expect_err("the queued tool call must time out");
    assert!(error.to_string().contains("timed out"), "{error}");

    let _ = tokio::time::timeout(Duration::from_secs(10), emitter)
        .await
        .expect("the wedging dispatch finishes")
        .expect("join the emitter");
    // Drain: the actor skips the abandoned command before running any JS.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let ran = handle
        .eval_json("JSON.stringify({ n: globalThis.__record_ran ?? -1 })")
        .await
        .expect("probe eval");
    assert_eq!(
        ran.get("n"),
        Some(&json!(-1)),
        "an abandoned queued command must not execute its JS body"
    );

    handle
        .call_tool("record", "after-1", &json!({}))
        .await
        .expect("a later call still runs");
    let ran = handle
        .eval_json("JSON.stringify({ n: globalThis.__record_ran ?? -1 })")
        .await
        .expect("probe eval");
    assert_eq!(
        ran.get("n"),
        Some(&json!(1)),
        "the next call must run exactly once"
    );
}

/// `BashOperations.exec` runs under the long hook budget, and that budget too
/// must bound the JS body: a late `pi.sendMessage` from a timed-out exec is
/// dropped.
const SLOW_BASH: &str = r#"
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
export default function (pi) {
    pi.on("user_bash", async () => ({
        operations: {
            async exec() {
                await sleep(1200);
                pi.sendMessage({ role: "user", content: "bash-late" });
                return { exitCode: 0 };
            },
        },
    }));
}
"#;

#[tokio::test(flavor = "current_thread")]
async fn a_timed_out_bash_operations_exec_drops_its_late_side_effects() {
    let temp = TempDir::new("bash");
    let handle = start_and_load(
        &temp,
        SLOW_BASH,
        Duration::from_secs(5),
        Duration::from_millis(200),
    )
    .await;

    let mut payload = json!({
        "type": "user_bash",
        "command": "echo hi",
        "excludeFromContext": false,
        "cwd": "/tmp",
    });
    let outcome = handle
        .emit("user_bash", &mut payload)
        .await
        .expect("dispatch user_bash");
    let operations = outcome.result["operations"].clone();
    let result = pir::extensions::user_bash::execute(
        &handle,
        &operations,
        "echo hi",
        std::path::Path::new("/tmp"),
        Arc::new(|_| {}),
    )
    .await;
    assert!(result.error.is_some(), "{result:?}");
    assert!(
        result.cancelled,
        "a hook timeout is a cancellation, not a hard failure: {result:?}"
    );

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !handle.has_notification(|notification| matches!(
            notification,
            Notification::SendMessage { payload }
                if payload["message"]["content"] == "bash-late"
        )),
        "the timed-out exec must not deliver its late message"
    );
}

/// The Rust epoch scope is poll-scoped: two dispatches interleaved on one
/// thread each observe their OWN epoch, even when the later-created future
/// completes first. A lifetime stack would pop the wrong entry and hand the
/// first completion the second dispatch's epoch.
#[tokio::test(flavor = "current_thread")]
async fn overlapping_epoch_scopes_keep_their_own_tag() {
    use pir::extensions::runtime::{current_dispatch_epoch, with_dispatch_epoch};

    let first = with_dispatch_epoch(101, async {
        tokio::time::sleep(Duration::from_millis(15)).await;
        current_dispatch_epoch()
    });
    let second = with_dispatch_epoch(202, async {
        tokio::time::sleep(Duration::from_millis(40)).await;
        current_dispatch_epoch()
    });
    let (first, second) = tokio::join!(first, second);
    assert_eq!(
        first, 101,
        "the first dispatch must see its own epoch, not the interleaved one"
    );
    assert_eq!(second, 202);
    assert_eq!(
        current_dispatch_epoch(),
        0,
        "the poll-scoped epoch is restored after delivery"
    );
}

/// The prelude's exported-`exec` table size (`__pir_bashOperationCount`).
/// `eval_json` JSON-parses the JS string, so the count arrives as a number.
async fn bash_operation_count(handle: &ExtensionHandle) -> Option<u64> {
    handle
        .eval_json("String(__pir_bashOperationCount())")
        .await
        .ok()?
        .as_u64()
}

/// A wedged actor plus an exported `BashOperations.exec`: the queued command's
/// caller times out, so the actor skips the JS body. Skipping must also drop
/// the exported closure — nothing else would: the `exec` wrapper's `finally`
/// never runs when the wrapper itself never starts.
const BASH_OPERATIONS_WEDGE: &str = r#"
import { spawnSync } from "node:child_process";

export default function (pi) {
    let blocked = false;
    pi.on("session_start", () => {
        if (blocked) return;
        blocked = true;
        const command = process.platform === "win32"
            ? "ping -n 3 127.0.0.1 > NUL"
            : "sleep 2";
        spawnSync(command, [], { shell: true });
    });
    pi.on("user_bash", async () => ({
        operations: {
            async exec() {
                globalThis.__bash_ran = (globalThis.__bash_ran ?? 0) + 1;
                return { exitCode: 0 };
            },
        },
    }));
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_abandoned_bash_operations_command_releases_its_js_closure() {
    let temp = TempDir::new("bash-abandoned");
    let handle = start_and_load(
        &temp,
        BASH_OPERATIONS_WEDGE,
        Duration::from_millis(200),
        Duration::from_millis(200),
    )
    .await;

    // Export the closure while the actor is idle.
    let mut payload = json!({
        "type": "user_bash",
        "command": "echo hi",
        "excludeFromContext": false,
        "cwd": "/tmp",
    });
    let outcome = handle
        .emit("user_bash", &mut payload)
        .await
        .expect("dispatch user_bash");
    let token = outcome.result["operations"]["__pirBashOperations"]
        .as_str()
        .expect("exported operations token")
        .to_owned();
    let count = bash_operation_count(&handle).await;
    assert_eq!(count, Some(1), "the closure is registered");

    // Wedge the actor in a synchronous host fn.
    let wedge = {
        let handle = handle.clone();
        tokio::spawn(async move {
            let mut payload = json!({ "type": "session_start", "reason": "wedge" });
            handle
                .emit_with_timeout("session_start", &mut payload, Duration::from_secs(10))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The command queues behind the wedge; its caller times out and marks the
    // dispatch abandoned.
    let error = handle
        .call_bash_operations(&token, &json!({ "command": "echo hi", "cwd": "/tmp" }))
        .await
        .expect_err("queued bash operations must time out");
    assert!(error.to_string().contains("timed out"), "{error}");

    let _ = tokio::time::timeout(Duration::from_secs(10), wedge)
        .await
        .expect("the wedging dispatch finishes")
        .expect("join the wedge dispatch");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while bash_operation_count(&handle).await != Some(0) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        bash_operation_count(&handle).await,
        Some(0),
        "an abandoned command must release its exported closure"
    );
    let ran = handle
        .eval_json("JSON.stringify({ n: globalThis.__bash_ran ?? -1 })")
        .await
        .expect("probe");
    assert_eq!(
        ran.get("n"),
        Some(&json!(-1)),
        "the abandoned exec must not run its JS body"
    );
}

/// When the host cannot claim an operations token (it is already in use, or a
/// stale result), it never runs the closure; `execute` must release it instead
/// of retaining it until the bounded table evicts it.
#[tokio::test(flavor = "current_thread")]
async fn a_claim_failure_releases_the_exported_bash_operations_closure() {
    let temp = TempDir::new("bash-claim");
    let handle = start_and_load(
        &temp,
        BASH_OPERATIONS_WEDGE,
        Duration::from_millis(200),
        Duration::from_millis(200),
    )
    .await;

    let mut payload = json!({
        "type": "user_bash",
        "command": "echo hi",
        "excludeFromContext": false,
        "cwd": "/tmp",
    });
    let outcome = handle
        .emit("user_bash", &mut payload)
        .await
        .expect("dispatch user_bash");
    let operations = outcome.result["operations"].clone();
    let token = operations["__pirBashOperations"]
        .as_str()
        .expect("exported operations token")
        .to_owned();

    // Occupy the token so `execute`'s claim fails.
    let _held =
        pir::extensions::user_bash::claim_sink(&token, Arc::new(|_| {})).expect("hold the token");

    let result = pir::extensions::user_bash::execute(
        &handle,
        &operations,
        "echo hi",
        std::path::Path::new("/tmp"),
        Arc::new(|_| {}),
    )
    .await;
    assert!(result.error.is_some(), "{result:?}");

    // The release is a mailbox command; wait for it to land.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while bash_operation_count(&handle).await != Some(0) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        bash_operation_count(&handle).await,
        Some(0),
        "a claim failure must release the exported closure"
    );
}
