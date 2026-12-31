//! Process-level coverage for the extended RPC command surface (upstream
//! `rpc-mode.ts` command list): every session-control command answers with a
//! well-formed response, and unknown/invalid commands fail without killing
//! the server.
//!
//! Contract coverage:
//! - events stream BARE at top level (no `{"type":"event",...}` wrapper);
//! - unknown commands report `Unknown command: <type>` (capital U);
//! - steer/follow_up carry the REAL session disposition; a prompt that
//!   arrives while the agent streams is REFUSED without an explicit
//!   `streamingBehavior` (upstream agent-session.ts:2014-2022) and QUEUED
//!   ("steer"/"followUp") with one;
//! - `get_tree` answers with the upstream `SessionTreeNode` forest (nested
//!   `children` nodes carrying their own `entry`), `get_entries` stays a
//!   flat entry list;
//! - `abort`/`get-state` answer with no data, `set_thinking_level` with bare
//!   success, `switch_session`/`clone`/`new_session` with `{cancelled}` only,
//!   `fork` with `{text, cancelled}` and optional `entryId`;
//! - `bash` accepts `excludeFromContext`;
//! - the pir-only background tool-call members
//!   (`background_calls`/`abort_background`/`abort_all_background`,
//!   `TOOL-BACKGROUND-SCOPE.md` §2.5) go through `attached()` like their
//!   neighbours and answer with their own payload shapes: an empty array, a
//!   `{inFlight}` boolean (false for an unknown/settled id, true for a call
//!   that was in flight) and a cancelled count.
//!
//! The process runs against the shared instant-401 sandbox endpoint
//! (`common::sandbox_endpoint()`), so failed prompts are fast and
//! deterministic (never a stalled unreachable host). Tests that prompt wait
//! for the run to settle (bare `agent_end` event) before forking or reading
//! entries.

use crate::common;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader as TokioBufReader};

use pir::agent::tool_batch::ToolResult;
use pir::agent::tool_execution::{AgentTool, BoxFuture, ToolContext, ToolRegistry};
use pir::agent_session::{AgentSession, AgentSessionConfig};
use pir::ai::auth::ApiKeyAuth;
use pir::ai::event_stream::AssistantMessageEventStream;
use pir::ai::provider::{Provider, ProviderRegistry};
use pir::ai::types::*;
use pir::coding_agent::rpc::{RpcServer, SessionFactory};
use pir::extensions::{ExtensionConfig, ExtensionHandle};
use pir::plugins::{AgentPlugin, PluginEvent, PluginEventOutcome, PluginFuture, PluginInfo};
use pir::session_manager::SessionManager;
use serde_json::json;

// ---------------------------------------------------------------------------
// Process-level helpers
// ---------------------------------------------------------------------------

/// A real 1x1 PNG. Steering fixtures must carry a decodable image: a queued
/// image is normalized at delivery (upstream `_normalizeQueuedMessageImages`),
/// which replaces an undecodable payload with the "omitted" hint.
const PNG_1X1_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mP4//8/AAX+Av4zEpUUAAAAAElFTkSuQmCC";

/// Minimal models.json pointed at the shared instant-401 sandbox endpoint:
/// the session factory builds a real AgentSession and any prompt fails fast
/// with a non-retryable auth error.
fn sandbox_models_json() -> String {
    let base_url = common::sandbox_endpoint();
    format!(
        r#"{{"providers":{{"bench":{{"name":"rpc test","baseUrl":"{base_url}","apiKey":"x","api":"openai-completions","models":[{{"id":"bench-model","name":"bench","api":"openai-completions","baseUrl":"{base_url}","reasoning":false,"contextWindow":4096,"maxTokens":256,"input":["text"]}}]}}}}}}"#
    )
}

fn spawn_rpc() -> (
    std::process::Child,
    BufReader<std::process::ChildStdout>,
    std::process::ChildStdin,
) {
    spawn_rpc_with_args(&[])
}

fn spawn_rpc_with_args(
    extra: &[&str],
) -> (
    std::process::Child,
    BufReader<std::process::ChildStdout>,
    std::process::ChildStdin,
) {
    // One home per spawned process: tests in this binary run in parallel, and
    // a shared `models.json` path could be observed truncated mid-write by a
    // sibling spawn (seen as "EOF while parsing a value" from create).
    static SPAWN_SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = SPAWN_SEQ.fetch_add(1, Ordering::SeqCst);
    let home = std::env::temp_dir().join(format!("pir-rpc-cmds-{}-{seq}", std::process::id()));
    let _ = std::fs::create_dir_all(&home);
    let agent_dir = home.join("agent");
    let _ = std::fs::create_dir_all(&agent_dir);
    let _ = std::fs::write(agent_dir.join("models.json"), sandbox_models_json());
    let mut command = Command::new(env!("CARGO_BIN_EXE_pir"));
    command
        .arg("rpc")
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("PIR_AGENT_DIR", &agent_dir);
    for (_provider, keys) in pir::ai::auth::env_api_keys::all() {
        for key in keys {
            command.env_remove(key);
        }
    }
    let mut child = command.spawn().expect("pir rpc should start");
    let stdout = child.stdout.take().expect("rpc stdout");
    let stdin = child.stdin.take().expect("rpc stdin");
    // Drain the child's stderr on a side thread: the pipe buffer is bounded,
    // and a chatty child (tracing warnings, [ext] diagnostics) that nobody
    // drains blocks on its next stderr write — which wedges the command loop
    // and makes the pending command never answer.
    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut stderr = stderr;
            let mut buffer = [0u8; 4096];
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) | Err(_) => return,
                    Ok(read) => {
                        std::io::stderr().write_all(&buffer[..read]).ok();
                    }
                }
            }
        });
    }
    (child, BufReader::new(stdout), stdin)
}

fn send(stdin: &mut std::process::ChildStdin, line: &str) {
    stdin
        .write_all(format!("{line}\n").as_bytes())
        .expect("write rpc line");
    stdin.flush().expect("flush rpc line");
}

/// Reap the rpc child after its stdin was closed.
///
/// A child that never attached a session exits at once. After a prompt, the
/// server's bounded writer drain (src/coding_agent/rpc.rs) may legitimately
/// sit in its full 5 s grace window even though every protocol response has
/// already been delivered and asserted. Paying that window in every
/// command-shape test is pure wall-clock: give a short grace, then kill and
/// reap. The clean-shutdown contract is covered by the dedicated
/// `rpc_extension_ui::extension_shutdown_*` tests, and reaping keeps
/// `pir.exe` unlocked on Windows either way.
fn wait_or_kill(child: &mut std::process::Child) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

/// Kill a wedged RPC child from the watchdog. Windows terminates the whole
/// tree with `taskkill`; Unix sends SIGKILL to the direct child, which closes
/// the stdout pipe the blocked reader is waiting on.
fn kill_wedged_child(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F", "/T"])
            .output();
    }
    #[cfg(unix)]
    {
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
}

fn read_line(reader: &mut BufReader<std::process::ChildStdout>) -> serde_json::Value {
    let mut line = String::new();
    reader.read_line(&mut line).expect("read rpc line");
    assert!(!line.is_empty(), "rpc stdout closed before a response");
    serde_json::from_str(line.trim()).expect("rpc line must be valid JSON")
}

/// Drain the event stream until the run settles: the terminal `agent_end`
/// event proves the spawned run (including the user-message append, which
/// happens at the start of the run) has finished, so follow-up commands that
/// read the session file (fork/clone/get_entries) cannot race it.
fn drain_until_agent_end(reader: &mut BufReader<std::process::ChildStdout>) {
    for _ in 0..500 {
        let value = read_line(reader);
        if value["type"] == "agent_end" {
            return;
        }
    }
    panic!("agent_end event never arrived");
}

/// Round-trip a command and assert the response succeeded.
fn expect_ok(
    reader: &mut BufReader<std::process::ChildStdout>,
    stdin: &mut std::process::ChildStdin,
    command: &str,
) -> serde_json::Value {
    send(stdin, &format!(r#"{{"type":"{command}","id":"c1"}}"#));
    let response = read_response(reader, command);
    assert_eq!(response["success"], true, "{response}");
    response
}

/// Read lines until the response for `command` arrives (skipping any bare
/// event lines and stray late frames a failed run may still emit). Every
/// skipped line must be a BARE event (never the `{"type":"event",...}`
/// wrapper).
fn read_response(
    reader: &mut BufReader<std::process::ChildStdout>,
    command: &str,
) -> serde_json::Value {
    for _ in 0..200 {
        let value = read_line(reader);
        assert_ne!(
            value["type"], "event",
            "events must not be wrapped: {value}"
        );
        if value["type"] == "response" && value["command"] == command {
            return value;
        }
    }
    panic!("no {command} response arrived");
}

/// [`read_response`] correlated by `id` instead of `command`.
///
/// Needed for the malformed-`type` cases: their `command` field carries the
/// client's raw JSON value (`123`, `null`, absent), which a string comparison
/// cannot address, while the string form is exactly what must NOT be matched.
fn read_response_by_id(
    reader: &mut BufReader<std::process::ChildStdout>,
    id: &str,
) -> serde_json::Value {
    for _ in 0..200 {
        let value = read_line(reader);
        assert_ne!(
            value["type"], "event",
            "events must not be wrapped: {value}"
        );
        if value["type"] == "response" && value["id"] == id {
            return value;
        }
    }
    panic!("no response for id {id} arrived");
}

// ---------------------------------------------------------------------------
// Session-control commands that need no model (process level)
// ---------------------------------------------------------------------------

#[test]
fn rpc_session_control_commands_answer_without_a_model() {
    let (mut child, mut reader, mut stdin) = spawn_rpc();

    // Every round-trip below reads with `read_response` (frame matching), NOT
    // a bare `read_line`: the session-event bridge streams bare event frames
    // (`queue_update`, …) from its own forwarder thread, so they legitimately
    // interleave with responses at ANY point — even with nothing visibly
    // pending (an idle-session queue drain can surface frames several
    // commands later). Assuming frame order here is the flake this test used
    // to have.
    send(&mut stdin, r#"{"type":"hello"}"#);
    let _ = read_response(&mut reader, "hello");

    // Attach a real (persisted) session; the model is never called.
    send(&mut stdin, r#"{"type":"create","id":"c0"}"#);
    let created = read_response(&mut reader, "create");
    assert_eq!(created["success"], true, "{created}");

    // get_state carries the upstream RpcSessionState shape.
    send(&mut stdin, r#"{"type":"get_state","id":"s1"}"#);
    let state = read_response(&mut reader, "get_state");
    assert_eq!(state["success"], true, "{state}");
    assert!(state["data"].get("model").is_some(), "{state}");
    assert!(state["data"].get("thinkingLevel").is_some(), "{state}");
    assert!(state["data"].get("steeringMode").is_some(), "{state}");
    assert!(
        state["data"].get("pendingMessageCount").is_some(),
        "{state}"
    );

    // The legacy kebab-case `get-state` alias answers with bare success, NO
    // state snapshot payload (upstream rpc-mode.ts parity).
    send(&mut stdin, r#"{"type":"get-state","id":"gs0"}"#);
    let response = read_response(&mut reader, "get-state");
    assert_eq!(response["success"], true, "{response}");
    assert!(response.get("data").is_none(), "{response}");

    // `abort` answers with bare success, no data payload.
    send(&mut stdin, r#"{"type":"abort","id":"a0"}"#);
    let response = read_response(&mut reader, "abort");
    assert_eq!(response["success"], true, "{response}");
    assert!(response.get("data").is_none(), "{response}");

    // `set_thinking_level` answers with bare success (no {level} payload).
    send(
        &mut stdin,
        r#"{"type":"set_thinking_level","id":"t0","level":"medium"}"#,
    );
    let response = read_response(&mut reader, "set_thinking_level");
    assert_eq!(response["success"], true, "{response}");
    assert!(response.get("data").is_none(), "{response}");

    // steer/follow_up ALWAYS answer `queued`: upstream's `_queueUserInput`
    // returns "queued" on every path that reaches the steer/follow-up queue
    // (agent-session.ts:2411), and "handled" only when an extension input
    // handler consumed the message. pir answered from `is_busy()`, so an idle
    // session reported "handled" for a message that had been parked.
    send(&mut stdin, r#"{"type":"steer","id":"s0","text":"later"}"#);
    // The steer enqueues through the session, whose queue_update event
    // streams BARE on stdout before the response.
    let response = read_response(&mut reader, "steer");
    assert_eq!(response["data"]["disposition"], "queued", "{response}");
    send(
        &mut stdin,
        r#"{"type":"follow_up","id":"f0","text":"after"}"#,
    );
    let response = read_response(&mut reader, "follow_up");
    assert_eq!(response["data"]["disposition"], "queued", "{response}");

    // get_fork_messages lists the user messages (empty for a fresh session).
    send(&mut stdin, r#"{"type":"get_fork_messages","id":"fm0"}"#);
    let response = read_response(&mut reader, "get_fork_messages");
    assert!(response["data"]["messages"].is_array(), "{response}");

    // get_commands enumerates extension/prompt/skill commands (never a
    // hardcoded empty vec: the arrays are always present).
    send(&mut stdin, r#"{"type":"get_commands","id":"gc0"}"#);
    let response = read_response(&mut reader, "get_commands");
    assert!(response["data"]["commands"].is_array(), "{response}");

    // Queue-mode setters: both spellings of the wire mode.
    send(
        &mut stdin,
        r#"{"type":"set_steering_mode","id":"m1","mode":"one-at-a-time"}"#,
    );
    let response = read_response(&mut reader, "set_steering_mode");
    assert_eq!(response["success"], true, "{response}");
    send(
        &mut stdin,
        r#"{"type":"set_follow_up_mode","id":"m2","mode":"all"}"#,
    );
    let response = read_response(&mut reader, "set_follow_up_mode");
    assert_eq!(response["success"], true, "{response}");
    // Invalid mode names are command errors, not crashes.
    send(
        &mut stdin,
        r#"{"type":"set_steering_mode","id":"m3","mode":"bogus"}"#,
    );
    let response = read_response(&mut reader, "set_steering_mode");
    assert_eq!(response["success"], false, "{response}");

    // Thinking-level listing is static and complete (upstream level set).
    let response = expect_ok(&mut reader, &mut stdin, "get_available_thinking_levels");
    assert!(
        response["data"]["levels"].as_array().is_some(),
        "{response}"
    );

    // Empty-session commands: clear_queue answers with both queue lists
    // (the emptied queue_update frame streams bare before the response).
    send(&mut stdin, r#"{"type":"clear_queue","id":"cq0"}"#);
    let response = read_response(&mut reader, "clear_queue");
    assert!(response["data"].get("steering").is_some(), "{response}");
    assert!(response["data"].get("followUp").is_some(), "{response}");

    // Feature toggles and their readbacks.
    send(
        &mut stdin,
        r#"{"type":"set_auto_compaction","id":"a1","enabled":false}"#,
    );
    let response = read_response(&mut reader, "set_auto_compaction");
    assert_eq!(response["success"], true, "{response}");
    send(
        &mut stdin,
        r#"{"type":"set_auto_retry","id":"a2","enabled":true}"#,
    );
    let response = read_response(&mut reader, "set_auto_retry");
    assert_eq!(response["success"], true, "{response}");
    let response = expect_ok(&mut reader, &mut stdin, "abort_retry");
    assert!(response.is_object(), "{response}");

    // Unknown commands carry the upstream capital-U text.
    send(
        &mut stdin,
        r#"{"type":"definitely-not-a-command","id":"u0"}"#,
    );
    let response = read_response(&mut reader, "definitely-not-a-command");
    assert_eq!(response["success"], false, "{response}");
    assert_eq!(
        response["error"], "Unknown command: definitely-not-a-command",
        "{response}"
    );

    // A malformed `type` still names what the client sent. Upstream echoes
    // `command.type` verbatim in both fields (`rpc-mode.ts:722-724`): a number
    // answers `command: 123` / `Unknown command: 123`, JSON null answers
    // `command: null` / `Unknown command: null`, and a MISSING `type` answers
    // no `command` field at all plus the text `undefined`.
    //
    // Matched by `id`: the helper's `command ==` filter compares JSON values,
    // so `123` and `"123"` are different answers and must not be confused.
    send(&mut stdin, r#"{"type":123,"id":"u1"}"#);
    let response = read_response_by_id(&mut reader, "u1");
    assert_eq!(response["success"], false, "{response}");
    assert_eq!(response["command"], 123, "{response}");
    assert_eq!(response["error"], "Unknown command: 123", "{response}");

    send(&mut stdin, r#"{"type":null,"id":"u2"}"#);
    let response = read_response_by_id(&mut reader, "u2");
    assert_eq!(response["success"], false, "{response}");
    assert_eq!(response["command"], serde_json::Value::Null, "{response}");
    assert_eq!(response["error"], "Unknown command: null", "{response}");

    send(&mut stdin, r#"{"id":"u3"}"#);
    let response = read_response_by_id(&mut reader, "u3");
    assert_eq!(response["success"], false, "{response}");
    assert!(
        response.get("command").is_none(),
        "upstream sends no command field when the client sent no type: {response}"
    );
    assert_eq!(
        response["error"], "Unknown command: undefined",
        "{response}"
    );

    drop(stdin);
    wait_or_kill(&mut child);
}

/// PIR-BIN-016: RPC `get_commands` must enumerate the NATIVE (Rust builtin)
/// slash commands too — the same snapshot the TUI slash menu and the phone
/// catalog expose. The builtins are loaded explicitly so the test also covers
/// the `--only-builtin` plan path (JS runtime commands stay empty here).
#[test]
fn rpc_get_commands_lists_native_builtin_commands() {
    let (mut child, mut reader, mut stdin) = spawn_rpc_with_args(&[
        "--only-builtin",
        "-e",
        "builtin:todo",
        "-e",
        "builtin:memory",
        "-e",
        "builtin:mcp",
        "-e",
        "builtin:phone",
        "--no-session",
        "--no-context-files",
    ]);
    send(&mut stdin, r#"{"type":"create","id":"c-native"}"#);
    let created = read_response(&mut reader, "create");
    assert_eq!(created["success"], true, "{created}");
    send(&mut stdin, r#"{"type":"get_commands","id":"gc-native"}"#);
    let response = read_response(&mut reader, "get_commands");
    assert_eq!(response["success"], true, "{response}");
    let entries = response["data"]["commands"]
        .as_array()
        .unwrap_or_else(|| panic!("commands must be an array: {response}"));
    let names: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    for expected in [
        "todos",
        "memory",
        "mcp",
        "phone-start",
        "phone-stop",
        "phone-status",
        "phone-token",
    ] {
        assert!(
            names.contains(&expected),
            "native command /{expected} missing from get_commands: {response}"
        );
    }
    let mut unique = names.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        unique.len(),
        names.len(),
        "get_commands returned duplicate names: {response}"
    );
    drop(stdin);
    wait_or_kill(&mut child);
}

/// The RPC `reload` command reaches `AgentSession::reload` and answers the
/// outcome flags instead of `Unknown command`.
#[test]
fn rpc_reload_runs_the_session_reload() {
    let (mut child, mut reader, mut stdin) = spawn_rpc_with_args(&[
        "--only-builtin",
        "-e",
        "builtin:todo",
        "--no-session",
        "--no-context-files",
    ]);
    send(&mut stdin, r#"{"type":"create","id":"c-reload"}"#);
    let created = read_response(&mut reader, "create");
    assert_eq!(created["success"], true, "{created}");
    send(&mut stdin, r#"{"type":"reload","id":"r1"}"#);
    let response = read_response(&mut reader, "reload");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(
        response["data"]["nativePluginsReloaded"], true,
        "{response}"
    );
    assert!(
        response["data"].get("extensionsReloaded").is_some(),
        "{response}"
    );
    // The session survived the reload: another control command still answers.
    send(&mut stdin, r#"{"type":"abort","id":"r2"}"#);
    let after = read_response(&mut reader, "abort");
    assert_eq!(after["success"], true, "{after}");
    drop(stdin);
    wait_or_kill(&mut child);
}

/// The RPC `slash-command` runs a registered plugin command and answers the
/// phone-shaped `{source, text}` payload (the pool child's `/mode` path).
#[test]
fn rpc_slash_command_runs_a_plugin_command() {
    let (mut child, mut reader, mut stdin) = spawn_rpc_with_args(&[
        "--only-builtin",
        "-e",
        "builtin:phone",
        "--no-session",
        "--no-context-files",
    ]);
    send(&mut stdin, r#"{"type":"create","id":"c-slash"}"#);
    let created = read_response(&mut reader, "create");
    assert_eq!(created["success"], true, "{created}");
    // `/phone-status` is a native builtin command with no UI dependency; the
    // reply carries the phone-shaped `{source,text}` payload.
    send(
        &mut stdin,
        r#"{"type":"slash-command","id":"s1","text":"/phone-status"}"#,
    );
    let response = read_response(&mut reader, "slash_command");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"]["source"], "extension", "{response}");
    assert!(
        response["data"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("Pi Phone")),
        "{response}"
    );
    drop(stdin);
    wait_or_kill(&mut child);
}

#[test]
fn rpc_set_model_and_bash_report_errors_not_crashes() {
    let (mut child, mut reader, mut stdin) = spawn_rpc();

    send(&mut stdin, r#"{"type":"hello"}"#);
    let _ = read_line(&mut reader);

    // An unknown model is a named error (upstream "Model not found: p/m").
    send(&mut stdin, r#"{"type":"create","id":"c0"}"#);
    let created = read_line(&mut reader);
    assert_eq!(created["success"], true, "{created}");
    send(
        &mut stdin,
        r#"{"type":"set_model","id":"sm1","provider":"nope","modelId":"none"}"#,
    );
    let response = read_line(&mut reader);
    assert_eq!(response["success"], false, "{response}");
    assert!(
        response["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Model not found"),
        "{response}"
    );

    // Out-of-loop bash executes a real command (no model needed); the
    // optional `excludeFromContext` flag is accepted.
    send(
        &mut stdin,
        r#"{"type":"bash","id":"b1","command":"echo RPC_BASH_OK","excludeFromContext":true}"#,
    );
    // The bash execution streams `bash_execution_update` frames (carrying
    // the request id) before the response; read past them.
    let response = read_response(&mut reader, "bash");
    assert_eq!(response["success"], true, "{response}");
    assert!(
        response["data"]["output"]
            .as_str()
            .unwrap_or_default()
            .contains("RPC_BASH_OK"),
        "{response}"
    );

    drop(stdin);
    wait_or_kill(&mut child);
}

// ---------------------------------------------------------------------------
// `bash` while the client's stdin stays OPEN (regression: the shell's stdin
// must never be the inherited JSON-RPC pipe — Git Bash blocks at startup on an
// inherited held-open pipe, so the command only runs once the client closes
// stdin; upstream bash.ts:116 spawns non-stdin transports with `stdio[0] =
// "ignore"`).
// ---------------------------------------------------------------------------

#[test]
fn rpc_bash_completes_while_stdin_stays_open() {
    let (mut child, mut reader, mut stdin) = spawn_rpc();

    // A session must be attached before `bash` (the command routes through the
    // session's out-of-loop shell execution). These round-trips happen BEFORE
    // the reader moves to its own thread.
    send(&mut stdin, r#"{"type":"hello"}"#);
    let _ = read_response(&mut reader, "hello");
    send(&mut stdin, r#"{"type":"create","id":"c0"}"#);
    let created = read_response(&mut reader, "create");
    assert_eq!(created["success"], true, "{created}");

    send(
        &mut stdin,
        r#"{"type":"bash","id":"b1","command":"echo RPC_BASH_STDIN_OPEN_OK"}"#,
    );
    // CRITICAL: `stdin` is deliberately NOT dropped/closed for the whole wait
    // below — holding the request pipe open is the regression condition. (The
    // original bash coverage read the response on this same thread with stdin
    // still open and passed only because the earlier round-trips never touched
    // a process that inherited it.)
    //
    // The read runs on a side thread so THIS thread can bound the wait: a
    // wedged child must fail as a clear timeout instead of blocking the suite
    // forever. The reader is moved, never cloned.
    let (line_tx, line_rx) = std::sync::mpsc::channel();
    let reader_thread = std::thread::spawn(move || {
        let response = read_response(&mut reader, "bash");
        let _ = line_tx.send(response);
    });

    // 30s budget: a healthy run is Git Bash process creation plus one `echo`
    // (~0.3-3s), so exceeding it means a hang, not slowness. On timeout the
    // child is killed (our own child, never a foreign process) so the reader
    // thread unblocks and nothing leaks.
    let response = match line_rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(response) => response,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader_thread.join();
            panic!("bash response did not arrive while stdin stayed open (hang reproduced)");
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader_thread.join();
            panic!("rpc stdout closed before the bash response arrived");
        }
    };
    assert_eq!(response["success"], true, "{response}");
    assert!(
        response["data"]["output"]
            .as_str()
            .unwrap_or_default()
            .contains("RPC_BASH_STDIN_OPEN_OK"),
        "{response}"
    );

    drop(stdin);
    wait_or_kill(&mut child);
    let _ = reader_thread.join();
}

// ---------------------------------------------------------------------------
// Session-swap payload shapes ({cancelled} only; fork {text, cancelled})
// ---------------------------------------------------------------------------

#[test]
fn rpc_control_command_shapes_match_upstream() {
    let (mut child, mut reader, mut stdin) = spawn_rpc();
    // Watchdog: a wedged rpc child must not hang the suite forever; killing
    // it closes stdout and the next read fails with a clear assertion. The
    // `done` flag lets the test cancel the watchdog the moment the child
    // exited on its own — otherwise join() below would wait out the full
    // 60s sleep even for a fast, healthy run.
    let watchdog_child = child.id();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_for_watchdog = std::sync::Arc::clone(&done);
    let watchdog = std::thread::spawn(move || {
        for _ in 0..600 {
            if done_for_watchdog.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // The child is moved into wait_or_kill below on success; a PID reuse
        // within 60s in the test pool is vanishingly unlikely, accept the
        // risk for a bounded suite.
        kill_wedged_child(watchdog_child);
        eprintln!("[watchdog] killed wedged rpc child {watchdog_child}");
    });

    send(&mut stdin, r#"{"type":"hello"}"#);
    let _ = read_line(&mut reader);

    send(&mut stdin, r#"{"type":"create","id":"c0"}"#);
    eprintln!("[progress] create sent");
    let created = read_line(&mut reader);
    assert_eq!(created["success"], true, "{created}");
    let session_path = created["data"]["path"]
        .as_str()
        .expect("session path")
        .to_owned();

    // Give the session content (the prompt fails fast against the 401
    // sandbox endpoint, but the user message persists), so fork/clone have a
    // real transcript to duplicate. Wait for the run to settle first: the
    // user-message append happens inside the spawned run, and a fork racing
    // it would read an empty (lazily created) session file.
    send(
        &mut stdin,
        r#"{"type":"prompt","id":"p0","text":"hello fork"}"#,
    );
    eprintln!("[progress] prompt sent");
    let response = read_line(&mut reader);
    eprintln!("[progress] prompt acked: {response}");
    assert_eq!(response["success"], true, "{response}");
    assert!(response["data"]["disposition"].is_string(), "{response}");
    eprintln!("[progress] draining until agent_end");
    drain_until_agent_end(&mut reader);
    eprintln!("[progress] settled");

    send(&mut stdin, r#"{"type":"fork","id":"fk0"}"#);
    eprintln!("[progress] fork sent");
    let response = read_response(&mut reader, "fork");
    eprintln!("[progress] fork answered");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"]["cancelled"], false, "{response}");
    // Forking at the current position reports an empty selected text.
    assert_eq!(response["data"]["text"], "", "{response}");
    assert!(response["data"].get("path").is_none(), "{response}");

    // `clone` returns {cancelled} only.
    send(&mut stdin, r#"{"type":"clone","id":"cl0"}"#);
    eprintln!("[progress] clone sent");
    let response = read_response(&mut reader, "clone");
    eprintln!("[progress] clone answered");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"]["cancelled"], false, "{response}");
    assert!(response["data"].get("path").is_none(), "{response}");

    // `switch_session` returns {cancelled} only (no path). Build the frame
    // with `json!`: the session path carries Windows backslashes, which a
    // raw `format!` embeds unescaped (`\U`, `\A` are invalid JSON escapes)
    // — the child would answer with a "parse" error no `read_response`
    // matches, wedging the test until the watchdog.
    send(
        &mut stdin,
        &json!({
            "type": "switch_session",
            "id": "sw0",
            "sessionPath": session_path,
        })
        .to_string(),
    );
    eprintln!("[progress] switch_session sent");
    let response = read_response(&mut reader, "switch_session");
    eprintln!("[progress] switch_session answered");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"]["cancelled"], false, "{response}");
    assert!(response["data"].get("path").is_none(), "{response}");

    // `new_session` accepts an optional parentSession and answers with
    // {cancelled} (json! for the same backslash-escaping reason).
    send(
        &mut stdin,
        &json!({
            "type": "new_session",
            "id": "ns0",
            "parentSession": session_path,
        })
        .to_string(),
    );
    eprintln!("[progress] new_session sent");
    let response = read_response(&mut reader, "new_session");
    eprintln!("[progress] new_session answered");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"]["cancelled"], false, "{response}");

    drop(stdin);
    eprintln!("[progress] stdin dropped, waiting for exit");
    wait_or_kill(&mut child);
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = watchdog.join();
}

#[test]
fn rpc_fork_with_entry_id_branches_and_reports_the_entry_text() {
    let (mut child, mut reader, mut stdin) = spawn_rpc();

    send(&mut stdin, r#"{"type":"hello"}"#);
    let _ = read_line(&mut reader);

    send(&mut stdin, r#"{"type":"create","id":"c0"}"#);
    let _ = read_line(&mut reader);

    // Persist one user message (the run itself fails fast against the 401
    // sandbox endpoint, but the message is stored first). Wait for the run to
    // settle (its `agent_end` terminal event) before reading the entries: the
    // user-message append happens inside the spawned run.
    send(
        &mut stdin,
        r#"{"type":"prompt","id":"p0","text":"FORK_ME_TEXT"}"#,
    );
    let _ = read_line(&mut reader);
    drain_until_agent_end(&mut reader);
    send(&mut stdin, r#"{"type":"get_entries","id":"ge0"}"#);
    let response = read_response(&mut reader, "get_entries");
    assert_eq!(response["success"], true, "{response}");
    let entry_id = response["data"]["entries"]
        .as_array()
        .and_then(|entries| {
            entries
                .iter()
                .find(|entry| {
                    entry
                        .get("message")
                        .map(|message| message.to_string().contains("FORK_ME_TEXT"))
                        .unwrap_or(false)
                })
                .and_then(|entry| entry.get("id").and_then(|id| id.as_str()))
        })
        .expect("user message entry")
        .to_owned();

    // get_tree answers with the upstream `SessionTreeNode` forest
    // (session-manager.ts:199-207): every node carries its own `entry` (the
    // same JSON shape `get_entries` returns — `entry.id` is the node id),
    // recursively nested `children` nodes, and the resolved `label`; the
    // legacy top-level `id` stays for compatibility.
    send(&mut stdin, r#"{"type":"get_tree","id":"gt0"}"#);
    let response = read_response(&mut reader, "get_tree");
    assert_eq!(response["success"], true, "{response}");
    let tree = response["data"]["tree"].as_array().expect("tree array");
    // PIR-BIN-091: the session now opens with pi's `model_change` +
    // `thinking_level_change` bootstrap rows, so the first user message is a
    // CHILD of that chain rather than a root — walk the tree recursively.
    fn find_node<'a>(nodes: &'a [serde_json::Value], id: &str) -> Option<&'a serde_json::Value> {
        for node in nodes {
            if node["entry"]["id"] == serde_json::Value::String(id.to_owned()) {
                return Some(node);
            }
            if let Some(children) = node["children"].as_array() {
                if let Some(found) = find_node(children, id) {
                    return Some(found);
                }
            }
        }
        None
    }
    let node =
        find_node(tree, entry_id.as_str()).expect("the user-message node is reachable in the tree");
    assert_eq!(node["entry"]["type"], "message", "{response}");
    assert_eq!(node["id"], entry_id.as_str(), "{response}");
    assert!(node["label"].is_null(), "{response}");
    assert!(
        node.get("entry").is_some() && node["children"].is_array(),
        "the node nests its entry and child nodes: {response}"
    );

    // fork(entryId) with the default "before" position branches at the
    // entry's PARENT and returns its user text (upstream rpc-mode.ts fork →
    // runtimeHost.fork → fork(entryId, undefined)). The entry here is the
    // FIRST user message (no parent), so the fork starts a fresh session
    // (upstream `SessionManager.create` + `newSession({parentSession})`) —
    // the branched-session view has no fork messages yet. `position: "at"`
    // branches at the entry itself, keeping the transcript.
    send(
        &mut stdin,
        &format!(r#"{{"type":"fork","id":"fk1","entryId":"{entry_id}","position":"at"}}"#),
    );
    let response = read_response(&mut reader, "fork");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"]["cancelled"], false, "{response}");
    assert!(response["data"].get("text").is_none(), "{response}");

    // get_fork_messages now reports the branched user message.
    send(&mut stdin, r#"{"type":"get_fork_messages","id":"fm1"}"#);
    let response = read_response(&mut reader, "get_fork_messages");
    assert_eq!(response["success"], true, "{response}");
    let messages = response["data"]["messages"].as_array().expect("messages");
    assert!(
        messages
            .iter()
            .any(|message| message["text"] == "FORK_ME_TEXT"),
        "{response}"
    );

    drop(stdin);
    wait_or_kill(&mut child);
}

/// Regression (real session): `pir rpc --session <file> --session-dir <dir>`
/// resumed the session, but an ENTRY fork (`fork {entryId}`, the shape the
/// `get_fork_messages` + `fork` client flow sends) wrote the branched file
/// into the header cwd's GLOBAL store under the agent dir
/// (`~/.pi/agent/sessions/...`) instead of the requested `--session-dir`.
///
/// The resumed manager now carries the custom directory, so the fork lands
/// next to the session it came from and the original file is left in place.
/// The current-position `fork` already used the host dir (`fork_current`), so
/// only the entry fork reproduces the bug.
#[test]
fn rpc_entry_fork_of_a_resumed_session_stays_in_the_custom_session_dir() {
    let temp = TempDir::new("fork-custom-dir");
    let custom = temp.0.join("sessions");
    std::fs::create_dir_all(&custom).expect("custom session dir");
    // Seed the session where `--session-dir` points: header + one user turn
    // (the fork point the repro listed with `get_fork_messages`).
    let cwd = temp.0.to_string_lossy().into_owned();
    let mut seeded = SessionManager::create(&cwd, &custom).expect("seed session");
    let seeded_entry = seed_user(&mut seeded, "FORK_CUSTOM_DIR");
    let original = seeded.path().to_path_buf();
    drop(seeded);

    let custom_text = custom.to_string_lossy().into_owned();
    let original_text = original.to_string_lossy().into_owned();
    let (mut child, mut reader, mut stdin) =
        spawn_rpc_with_args(&["--session-dir", &custom_text, "--session", &original_text]);

    send(&mut stdin, r#"{"type":"hello"}"#);
    let _ = read_response(&mut reader, "hello");

    send(&mut stdin, r#"{"type":"get_fork_messages","id":"fm0"}"#);
    let response = read_response(&mut reader, "get_fork_messages");
    assert_eq!(response["success"], true, "{response}");
    let entry_id = response["data"]["messages"]
        .as_array()
        .and_then(|messages| {
            messages
                .iter()
                .find_map(|message| message["entryId"].as_str())
        })
        .expect("the seeded user turn is a fork point")
        .to_owned();
    assert_eq!(entry_id, seeded_entry, "{response}");

    // `position: "at"` branches at the entry itself: the source transcript is
    // copied into a NEW file (the repro's forked file linked the original via
    // its header `parentSession`).
    send(
        &mut stdin,
        &format!(r#"{{"type":"fork","id":"fk0","entryId":"{entry_id}","position":"at"}}"#),
    );
    let response = read_response(&mut reader, "fork");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"]["cancelled"], false, "{response}");

    drop(stdin);
    wait_or_kill(&mut child);

    assert!(
        original.exists(),
        "the original session file must survive the fork: {original:?}"
    );
    let mut forks: Vec<std::path::PathBuf> = std::fs::read_dir(&custom)
        .expect("read the custom session dir")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
        .filter(|path| *path != original)
        .collect();
    assert_eq!(
        forks.len(),
        1,
        "exactly one fork file must exist in {custom:?}: {forks:?}"
    );
    let fork = forks.pop().expect("fork file");
    assert_eq!(
        fork.parent(),
        Some(custom.as_path()),
        "the fork must stay in --session-dir: {fork:?}"
    );
    // The fork's header links the resumed file (upstream `parentSession`).
    let content = std::fs::read_to_string(&fork).expect("read fork file");
    let header: serde_json::Value = serde_json::from_str(
        content
            .lines()
            .next()
            .expect("the fork file carries a header line"),
    )
    .expect("fork header is JSON");
    assert_eq!(
        header["parentSession"].as_str(),
        Some(original_text.as_str()),
        "the fork's parentSession names the resumed file: {header}"
    );
}

// ---------------------------------------------------------------------------
// In-process streaming race: a prompt that arrives while the agent streams
// requires an explicit `streamingBehavior` — without one it is refused with
// the upstream error, with "steer"/"followUp" it is QUEUED. Uses a scripted
// provider whose first turn parks inside a gate tool, so "streaming" is
// deterministic.
// ---------------------------------------------------------------------------

fn fake_model() -> Model {
    Model {
        id: "fake-model".into(),
        name: "Fake model".into(),
        api: "fake-api".into(),
        provider: "fake".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        thinking_level_map: None,
        input: vec!["text".into()],
        cost: ModelCost {
            rates: ModelCostRates {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            tiers: Vec::new(),
        },
        // 8192 is the smallest window the summarizer accepts (4096 context
        // safety + 1024 framing + 256 summary output + 256 chunk = 5632); the
        // compaction factories in this file must stay on a legal window.
        context_window: 8192,
        max_tokens: 256,
        sampling_params: None,
        headers: None,
        thinking_token_budget_field: None,
        input_limits: None,
        prompt_cache: None,
        sampling_params_by_thinking_level: None,
        model_type: None,
        compat: None,
    }
}

fn text(text: &str) -> ContentBlock {
    ContentBlock::Text(TextContent {
        text: text.into(),
        text_signature: None,
    })
}

fn assistant(content: Vec<ContentBlock>, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        api: "fake".into(),
        provider: "fake".into(),
        model: "fake-model".into(),
        content,
        stop_reason,
        timestamp: 1,
        ..Default::default()
    }
}

fn tool_call(id: &str, name: &str) -> ContentBlock {
    ContentBlock::ToolCall(ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: BTreeMap::new(),
        thought_signature: None,
        namespace: None,
        arguments_error: None,
    })
}

/// Responder signature: (call index, request context) -> assistant message.
type Responder = Arc<dyn Fn(usize, &Context) -> AssistantMessage + Send + Sync>;

/// A fake provider that answers every stream with a scripted message.
struct FakeProvider {
    calls: AtomicUsize,
    respond: Responder,
}

impl Provider for FakeProvider {
    fn id(&self) -> &str {
        "fake"
    }
    fn name(&self) -> &str {
        "Fake provider"
    }
    fn get_models(&self) -> Vec<Model> {
        vec![fake_model()]
    }
    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        vec![ApiKeyAuth::new("fake key", vec!["FAKE_TEST_KEY".into()])]
    }
    fn stream(
        &self,
        _model: &Model,
        context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let message = (self.respond)(index, &context);
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            message,
        ));
        stream
    }
}

fn fake_registry(respond: Responder) -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(FakeProvider {
        calls: AtomicUsize::new(0),
        respond,
    }));
    Arc::new(registry)
}

/// A tool whose run blocks until the gate opens or the context aborts.
/// `entered` counts run starts so tests can await tool entry.
#[derive(Clone)]
struct GateTool {
    gate: tokio::sync::watch::Receiver<bool>,
    entered: Arc<AtomicUsize>,
}

impl AgentTool for GateTool {
    fn name(&self) -> &'static str {
        "gate"
    }
    fn description(&self) -> &'static str {
        "blocks until released"
    }
    fn parameters(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({"type": "object"}))
    }
    fn run(&self, _args: &serde_json::Value, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let mut gate = self.gate.clone();
        let aborted = ctx.signal.clone();
        Box::pin(async move {
            loop {
                if aborted.as_ref().is_some_and(|signal| signal.is_aborted()) {
                    return ToolResult::error("aborted");
                }
                if *gate.borrow() {
                    return ToolResult::ok("gate open");
                }
                if tokio::time::timeout(std::time::Duration::from_millis(20), gate.changed())
                    .await
                    .is_err()
                {
                    continue;
                }
            }
        })
    }
}

fn tool_registry_with(
    gate: Option<(tokio::sync::watch::Receiver<bool>, Arc<AtomicUsize>)>,
) -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    if let Some((gate, entered)) = gate {
        tools.register(Arc::new(GateTool { gate, entered }));
    }
    tools
}

/// Factory whose first model turn requests the gate tool, parking the run
/// (shared `entered` counter) while the test injects concurrent input.
fn gated_factory(
    gate_rx: tokio::sync::watch::Receiver<bool>,
    entered: Arc<AtomicUsize>,
) -> SessionFactory {
    Arc::new(move |session: Option<SessionManager>| {
        let gate_rx = gate_rx.clone();
        let registry = fake_registry(Arc::new(|index, _context| {
            if index == 0 {
                assistant(vec![tool_call("call-1", "gate")], StopReason::ToolUse)
            } else {
                assistant(vec![text("rpc reply")], StopReason::Stop)
            }
        }));
        Ok(Arc::new(AgentSession::new(AgentSessionConfig {
            performance: Default::default(),
            provider_registry: registry,
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: tool_registry_with(Some((gate_rx, Arc::clone(&entered)))),
            session,
            compaction: None,
            max_turns: 4,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        })))
    })
}

/// Model-issued tool call carrying the scheduler's `background: true`
/// argument (preflight strips it before the tool ever sees it).
fn background_tool_call(id: &str, name: &str) -> ContentBlock {
    ContentBlock::ToolCall(ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: BTreeMap::from([("background".to_owned(), json!(true))]),
        thought_signature: None,
        namespace: None,
        arguments_error: None,
    })
}

/// Factory whose first model turn requests the gate tool with
/// `background: true`: the run settles on the synthesized placeholder while
/// the detached call stays parked in the session's background registry (the
/// gate never opens).
fn background_gated_factory(
    gate_rx: tokio::sync::watch::Receiver<bool>,
    entered: Arc<AtomicUsize>,
) -> SessionFactory {
    Arc::new(move |session: Option<SessionManager>| {
        let gate_rx = gate_rx.clone();
        let registry = fake_registry(Arc::new(|index, _context| {
            if index == 0 {
                assistant(
                    vec![background_tool_call("call-bg", "gate")],
                    StopReason::ToolUse,
                )
            } else {
                assistant(vec![text("rpc reply")], StopReason::Stop)
            }
        }));
        Ok(Arc::new(AgentSession::new(AgentSessionConfig {
            performance: Default::default(),
            provider_registry: registry,
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: tool_registry_with(Some((gate_rx, Arc::clone(&entered)))),
            session,
            compaction: None,
            max_turns: 4,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        })))
    })
}

/// Per-test temp session directory.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-rpc-cmds-suite-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Client half of an in-memory stdio pair: write JSON lines, read JSON lines.
struct RpcClient {
    writer: tokio::sync::mpsc::UnboundedSender<String>,
    reader: tokio::sync::mpsc::UnboundedReceiver<String>,
}

impl RpcClient {
    fn send(&self, value: serde_json::Value) {
        self.writer
            .send(serde_json::to_string(&value).expect("serialize"))
            .expect("send command");
    }

    /// Read lines until `predicate` matches. Every skipped line must be a
    /// BARE event (never the `{"type":"event",...}` wrapper).
    async fn wait_for(
        &mut self,
        predicate: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        for _ in 0..2000 {
            let line = self.reader.recv().await.expect("protocol line");
            let value: serde_json::Value =
                serde_json::from_str(&line).expect("rpc line must be valid JSON");
            assert_ne!(
                value["type"], "event",
                "events must not be wrapped: {value}"
            );
            if predicate(&value) {
                return value;
            }
        }
        panic!("expected protocol line never arrived");
    }

    /// [`Self::wait_for`] keeping every frame it read, in order, including the
    /// match. The PIR-BIN-073 tests need the ORDER of `agent_settled` relative
    /// to the `abort` response: the barrier contract says the settle frame is
    /// already on the wire when the response is (a skipped frame is exactly
    /// what a regression would hide).
    async fn collect_until(
        &mut self,
        predicate: impl Fn(&serde_json::Value) -> bool,
    ) -> Vec<serde_json::Value> {
        let mut frames = Vec::new();
        for _ in 0..2000 {
            let line = self.reader.recv().await.expect("protocol line");
            let value: serde_json::Value =
                serde_json::from_str(&line).expect("rpc line must be valid JSON");
            assert_ne!(
                value["type"], "event",
                "events must not be wrapped: {value}"
            );
            let matched = predicate(&value);
            frames.push(value);
            if matched {
                return frames;
            }
        }
        panic!("expected protocol line never arrived");
    }
}

async fn rpc_pair_with(label: &str, factory: SessionFactory) -> (RpcClient, TempDir) {
    let temp = TempDir::new(label);
    let server = RpcServer::new(temp.0.clone(), factory);
    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_stream);
    tokio::spawn(async move { server.serve(server_read, server_write).await });

    let (client_read, mut client_write) = tokio::io::split(client_stream);

    // Reader: forward server output lines to the client receiver.
    let (line_tx, line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let mut lines = TokioBufReader::new(client_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });

    // Writer: pull lines from the client sender and push them to the server.
    let (write_tx, mut write_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Some(mut line) = write_rx.recv().await {
            line.push('\n');
            if client_write.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            let _ = client_write.flush().await;
        }
    });

    (
        RpcClient {
            writer: write_tx,
            reader: line_rx,
        },
        temp,
    )
}

async fn wait_for_tool_entry(entered: &Arc<AtomicUsize>) {
    for _ in 0..2000 {
        if entered.load(Ordering::SeqCst) > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("gate tool never started");
}

#[tokio::test]
async fn rpc_prompt_while_streaming_requires_streaming_behavior() {
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    let entered = Arc::new(AtomicUsize::new(0));
    let (mut client, _temp) =
        rpc_pair_with("streaming-queue", gated_factory(gate_rx, entered.clone())).await;

    client.send(serde_json::json!({ "type": "create" }));
    let _created = client
        .wait_for(|value| value["command"] == "create" && value["success"] == true)
        .await;

    // First prompt: accepted, its run parks inside the gate tool.
    client.send(serde_json::json!({ "id": "p1", "type": "prompt", "text": "start" }));
    let first = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p1")
        .await;
    assert_eq!(first["success"], serde_json::json!(true), "{first}");
    assert_eq!(first["data"]["disposition"], "started", "{first}");
    wait_for_tool_entry(&entered).await;

    // steer while streaming reports the real "queued" disposition.
    client.send(serde_json::json!({ "type": "steer", "text": "redirect" }));
    let steered = client.wait_for(|value| value["command"] == "steer").await;
    assert_eq!(steered["success"], serde_json::json!(true), "{steered}");
    assert_eq!(steered["data"]["disposition"], "queued", "{steered}");

    // follow_up while streaming is also "queued".
    client.send(serde_json::json!({ "type": "follow_up", "text": "afterwards" }));
    let followed = client
        .wait_for(|value| value["command"] == "follow_up")
        .await;
    assert_eq!(followed["success"], serde_json::json!(true), "{followed}");
    assert_eq!(followed["data"]["disposition"], "queued", "{followed}");

    // A second PROMPT while the agent streams REQUIRES an explicit
    // streamingBehavior (upstream agent-session.ts:2014-2022): without one
    // the prompt is REFUSED with the upstream error, never silently steered.
    client.send(serde_json::json!({ "id": "p2", "type": "prompt", "text": "second" }));
    let refused = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p2")
        .await;
    assert_eq!(refused["success"], serde_json::json!(false), "{refused}");
    assert_eq!(
        refused["error"],
        serde_json::json!(
            "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
        ),
        "{refused}"
    );

    // With an explicit streamingBehavior the streaming prompt queues:
    // "steer" routes into the steering queue, "followUp" into the follow-up
    // queue; both report disposition "queued" and are acknowledged.
    client.send(serde_json::json!({
        "id": "p2s",
        "type": "prompt",
        "text": "second",
        "streamingBehavior": "steer"
    }));
    let steered_prompt = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p2s")
        .await;
    assert_eq!(
        steered_prompt["success"],
        serde_json::json!(true),
        "{steered_prompt}"
    );
    assert_eq!(
        steered_prompt["data"]["disposition"], "queued",
        "{steered_prompt}"
    );

    client.send(serde_json::json!({
        "id": "p2f",
        "type": "prompt",
        "text": "later",
        "streamingBehavior": "followUp"
    }));
    let followed_prompt = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p2f")
        .await;
    assert_eq!(
        followed_prompt["success"],
        serde_json::json!(true),
        "{followed_prompt}"
    );
    assert_eq!(
        followed_prompt["data"]["disposition"], "queued",
        "{followed_prompt}"
    );

    // Release the gate; the run settles. `agent_end` precedes the session's
    // idle transition, so wait for `agent_settled` (the idle edge) before
    // sending the next prompt: a prompt in that window is correctly refused
    // as "agent is streaming".
    let _ = gate_tx.send(true);
    client
        .wait_for(|value| value["type"] == "agent_settled")
        .await;

    // After the run settles the prompt claim is free again.
    client.send(serde_json::json!({ "id": "p3", "type": "prompt", "text": "third" }));
    let third = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p3")
        .await;
    assert_eq!(third["success"], serde_json::json!(true), "{third}");
    assert_eq!(third["data"]["disposition"], "started", "{third}");
}

// ---------------------------------------------------------------------------
// Background tool-call members (pir extension, TOOL-BACKGROUND-SCOPE.md §2.5)
// ---------------------------------------------------------------------------

#[test]
fn rpc_background_members_require_attachment_and_keep_their_shapes() {
    let (mut child, mut reader, mut stdin) = spawn_rpc();

    send(&mut stdin, r#"{"type":"hello"}"#);
    let _ = read_response(&mut reader, "hello");

    // Every member goes through `attached()`. The CLI's startup session is
    // attached before the first line is read (§2 #4), so each command answers
    // with its typed payload instead of the no-session error.
    send(&mut stdin, r#"{"type":"background_calls","id":"bg0"}"#);
    let response = read_response(&mut reader, "background_calls");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"], json!([]), "{response}");

    send(
        &mut stdin,
        r#"{"type":"abort_background","id":"bg1","callId":"call-x"}"#,
    );
    let response = read_response(&mut reader, "abort_background");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"]["inFlight"], false, "{response}");

    send(&mut stdin, r#"{"type":"abort_all_background","id":"bg2"}"#);
    let response = read_response(&mut reader, "abort_all_background");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"], json!(0), "{response}");

    // Attach a real (persisted) session; the model is never called.
    send(&mut stdin, r#"{"type":"create","id":"c0"}"#);
    let created = read_response(&mut reader, "create");
    assert_eq!(created["success"], true, "{created}");

    // Nothing in flight: an EMPTY ARRAY (not null, not an object wrapper).
    send(&mut stdin, r#"{"type":"background_calls","id":"bg3"}"#);
    let response = read_response(&mut reader, "background_calls");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"], json!([]), "{response}");

    // An unknown call id is a successful no-op: `inFlight: false`, never an
    // error (the call may simply have settled already).
    send(
        &mut stdin,
        r#"{"type":"abort_background","id":"bg4","callId":"call-missing"}"#,
    );
    let response = read_response(&mut reader, "abort_background");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"]["inFlight"], false, "{response}");

    // A missing `callId` is a named command error, not a crash.
    send(&mut stdin, r#"{"type":"abort_background","id":"bg5"}"#);
    let response = read_response(&mut reader, "abort_background");
    assert_eq!(response["success"], false, "{response}");
    assert!(
        response["error"]
            .as_str()
            .unwrap_or_default()
            .contains("callId"),
        "{response}"
    );

    // Nothing in flight: zero cancelled.
    send(&mut stdin, r#"{"type":"abort_all_background","id":"bg6"}"#);
    let response = read_response(&mut reader, "abort_all_background");
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(response["data"], json!(0), "{response}");

    // The process must survive and keep serving.
    send(&mut stdin, r#"{"type":"hello"}"#);
    let hello = read_response(&mut reader, "hello");
    assert_eq!(hello["command"], "hello", "{hello}");

    drop(stdin);
    wait_or_kill(&mut child);
}

#[tokio::test]
async fn rpc_background_calls_reports_a_detached_call_and_aborts_it() {
    // The gate never opens, so the detached call stays in flight for the
    // whole test (the run itself settles on the placeholder result).
    let (_gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    let entered = Arc::new(AtomicUsize::new(0));
    let (mut client, _temp) = rpc_pair_with(
        "background-members",
        background_gated_factory(gate_rx, Arc::clone(&entered)),
    )
    .await;

    client.send(json!({ "type": "create" }));
    let _created = client
        .wait_for(|value| value["command"] == "create" && value["success"] == true)
        .await;

    client.send(json!({ "id": "p1", "type": "prompt", "text": "start the background call" }));
    let started = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p1")
        .await;
    assert_eq!(started["success"], json!(true), "{started}");
    // The run completes on the placeholder while the real call keeps running:
    // a failure here means the session never installed its detach sink.
    client.wait_for(|value| value["type"] == "agent_end").await;
    wait_for_tool_entry(&entered).await;

    // The snapshot reports the in-flight call with the same camelCase keys
    // the `background_tool_end` event uses; a model-issued call has no
    // parent, so `parentToolCallId` is omitted.
    client.send(json!({ "type": "background_calls", "id": "bg0" }));
    let snapshot = client
        .wait_for(|value| value["command"] == "background_calls" && value["id"] == "bg0")
        .await;
    assert_eq!(snapshot["success"], json!(true), "{snapshot}");
    let calls = snapshot["data"].as_array().expect("snapshot array");
    assert_eq!(calls.len(), 1, "{snapshot}");
    assert_eq!(calls[0]["callId"], "call-bg", "{snapshot}");
    assert_eq!(calls[0]["toolName"], "gate", "{snapshot}");
    assert!(
        calls[0].get("parentToolCallId").is_none(),
        "a model-issued call carries no parentToolCallId: {snapshot}"
    );

    // Aborting the in-flight call reports `inFlight: true` and drops it from
    // the registry synchronously (a second snapshot is empty).
    client.send(json!({ "type": "abort_background", "id": "bg1", "callId": "call-bg" }));
    let aborted = client
        .wait_for(|value| value["command"] == "abort_background" && value["id"] == "bg1")
        .await;
    assert_eq!(aborted["success"], json!(true), "{aborted}");
    assert_eq!(aborted["data"]["inFlight"], json!(true), "{aborted}");

    client.send(json!({ "type": "background_calls", "id": "bg2" }));
    let empty = client
        .wait_for(|value| value["command"] == "background_calls" && value["id"] == "bg2")
        .await;
    assert_eq!(empty["data"], json!([]), "{empty}");

    // Re-aborting the now settled id is a no-op `false`, and nothing is left
    // to cancel-all.
    client.send(json!({ "type": "abort_background", "id": "bg3", "callId": "call-bg" }));
    let noop = client
        .wait_for(|value| value["command"] == "abort_background" && value["id"] == "bg3")
        .await;
    assert_eq!(noop["success"], json!(true), "{noop}");
    assert_eq!(noop["data"]["inFlight"], json!(false), "{noop}");

    client.send(json!({ "type": "abort_all_background", "id": "bg4" }));
    let none = client
        .wait_for(|value| value["command"] == "abort_all_background" && value["id"] == "bg4")
        .await;
    assert_eq!(none["success"], json!(true), "{none}");
    assert_eq!(none["data"], json!(0), "{none}");
}

// ---------------------------------------------------------------------------
// RPC prompt `images` (upstream `RpcCommand.prompt.images`) and the run
// settle event (`agent_settled`).
// ---------------------------------------------------------------------------

/// Factory that records the request context the model receives and answers
/// every call with plain text. Shared by the image-prompt and settle tests.
fn recording_factory(captured: Arc<std::sync::Mutex<Option<Context>>>) -> SessionFactory {
    Arc::new(move |session: Option<SessionManager>| {
        let captured = Arc::clone(&captured);
        let registry = fake_registry(Arc::new(move |_index, context| {
            *captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(context.clone());
            assistant(vec![text("saw images")], StopReason::Stop)
        }));
        Ok(Arc::new(AgentSession::new(AgentSessionConfig {
            performance: Default::default(),
            provider_registry: registry,
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session,
            compaction: None,
            max_turns: 2,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        })))
    })
}

/// The RPC prompt `images` array (wire shape
/// `{"type":"image","data":<base64>,"mimeType":<mime>}`) joins the user
/// message: prompt text first, images in order after it.
#[tokio::test]
async fn rpc_prompt_images_ride_the_user_message() {
    let captured: Arc<std::sync::Mutex<Option<Context>>> = Arc::new(std::sync::Mutex::new(None));
    let (mut client, _temp) =
        rpc_pair_with("prompt-images", recording_factory(Arc::clone(&captured))).await;

    client.send(json!({ "type": "create" }));
    let created = client
        .wait_for(|value| value["command"] == "create" && value["success"] == true)
        .await;
    assert_eq!(created["success"], json!(true), "{created}");

    client.send(json!({
        "id": "p1",
        "type": "prompt",
        "text": "look",
        "images": [{ "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" }]
    }));
    let started = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p1")
        .await;
    assert_eq!(started["success"], json!(true), "{started}");
    assert_eq!(started["data"]["disposition"], "started", "{started}");
    client.wait_for(|value| value["type"] == "agent_end").await;

    let context = captured
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .expect("the fake provider must receive the run context");
    let user = context
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::User(user) => Some(user),
            _ => None,
        })
        .expect("the request context must carry the starting user message");

    // The starting `user_message` is the prompt text followed by the ordered
    // image blocks (src/agent_session.rs `user_message`).
    assert_eq!(
        user.content,
        vec![
            text("look"),
            ContentBlock::Image(ImageContent {
                data: "aGVsbG8=".into(),
                mime_type: "image/png".into(),
            }),
        ],
        "the RPC images must ride the user message after the prompt text"
    );
}

/// A streaming `steer`/`follow_up` carrying `images` queues a USER message
/// that keeps the image blocks: upstream `session.steer(command.message,
/// command.images, …)` → `_queueSteer` builds
/// `{role: "user", content: [text, ...images]}` (agent-session.ts:2453-2478).
/// pir used to drop the images and queue the bare text.
#[tokio::test]
async fn rpc_steer_and_follow_up_images_ride_the_queued_user_message() {
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    let entered = Arc::new(AtomicUsize::new(0));
    let contexts: Arc<std::sync::Mutex<Vec<Context>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory: SessionFactory = {
        let captured = Arc::clone(&contexts);
        let registry = fake_registry(Arc::new(move |index, context| {
            captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(context.clone());
            if index == 0 {
                assistant(vec![tool_call("call-1", "gate")], StopReason::ToolUse)
            } else {
                assistant(vec![text("saw the steer")], StopReason::Stop)
            }
        }));
        let entered = Arc::clone(&entered);
        Arc::new(move |session: Option<SessionManager>| {
            Ok(Arc::new(AgentSession::new(AgentSessionConfig {
                performance: Default::default(),
                provider_registry: registry.clone(),
                model: fake_model(),
                api_key: None,
                thinking: ThinkingLevel::Off,
                tools: tool_registry_with(Some((gate_rx.clone(), Arc::clone(&entered)))),
                session,
                compaction: None,
                max_turns: 4,
                system_prompt: None,
                cwd: None,
                event_stream: None,
                extensions: None,
                tool_selection: None,
                phone_child: None,
            })))
        })
    };
    let (mut client, _temp) = rpc_pair_with("steer-images", factory).await;

    client.send(json!({ "type": "create" }));
    let created = client
        .wait_for(|value| value["command"] == "create" && value["success"] == true)
        .await;
    assert_eq!(created["success"], json!(true), "{created}");

    client.send(json!({ "id": "p1", "type": "prompt", "text": "start" }));
    let started = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p1")
        .await;
    assert_eq!(started["data"]["disposition"], "started", "{started}");
    wait_for_tool_entry(&entered).await;

    client.send(json!({
        "id": "s1",
        "type": "steer",
        "message": "redirect",
        // A real 1x1 PNG: the queue normalizes images at delivery
        // (`_normalizeQueuedMessageImages`), so a placeholder payload would be
        // replaced by the "omitted" hint instead of riding the message.
        "images": [{ "type": "image", "data": PNG_1X1_BASE64, "mimeType": "image/png" }]
    }));
    let steered = client
        .wait_for(|value| value["command"] == "steer" && value["id"] == "s1")
        .await;
    assert_eq!(steered["success"], json!(true), "{steered}");
    assert_eq!(steered["data"]["disposition"], "queued", "{steered}");

    client.send(json!({
        "id": "f1",
        "type": "follow_up",
        "message": "afterwards",
        "images": [{ "type": "image", "data": PNG_1X1_BASE64, "mimeType": "image/png" }]
    }));
    let followed = client
        .wait_for(|value| value["command"] == "follow_up" && value["id"] == "f1")
        .await;
    assert_eq!(followed["success"], json!(true), "{followed}");
    assert_eq!(followed["data"]["disposition"], "queued", "{followed}");

    let _ = gate_tx.send(true);
    client
        .wait_for(|value| value["type"] == "agent_settled")
        .await;

    // Every user message any request carried, flattened.
    let users: Vec<Vec<ContentBlock>> = contexts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .flat_map(|context| context.messages.iter())
        .filter_map(|message| match message {
            Message::User(user) => Some(user.content.clone()),
            _ => None,
        })
        .collect();
    let image_message = |image_data: &str, text_body: &str| {
        users.iter().any(|content| {
            content
                == &vec![
                    text(text_body),
                    ContentBlock::Image(ImageContent {
                        data: image_data.into(),
                        mime_type: "image/png".into(),
                    }),
                ]
        })
    };
    assert!(
        image_message(PNG_1X1_BASE64, "redirect"),
        "the steer image must ride its queued user message: {users:?}"
    );
    assert!(
        image_message(PNG_1X1_BASE64, "afterwards"),
        "the follow_up image must ride its queued user message: {users:?}"
    );
}

/// A successful run settles with `agent_settled { aborted: false }` on the
/// RPC event stream. The timeout turns a missing event (lane B not merged
/// yet) into a clear failure instead of an indefinitely parked test.
/// RPC attach mirrors upstream `assertSessionCwdExists`: a persisted session
/// whose stored cwd no longer exists is refused instead of failing later at
/// the first tool call (upstream `session-cwd.ts:54-59`).
#[tokio::test]
async fn rpc_attach_rejects_a_session_whose_cwd_is_gone() {
    let captured: Arc<std::sync::Mutex<Option<Context>>> = Arc::new(std::sync::Mutex::new(None));
    let (mut client, temp) =
        rpc_pair_with("missing-cwd", recording_factory(Arc::clone(&captured))).await;

    let missing = temp.0.join("gone-project");
    let mut seeded =
        SessionManager::create(missing.to_string_lossy().as_ref(), &temp.0).expect("create");
    seeded
        .append_message(Message::User(UserMessage {
            role: UserRole::User,
            content: vec![text("hello")],
            tools_added: None,
            tools_removed: None,
            timestamp: 1,
            sections: None,
        }))
        .expect("append");
    let path = seeded.path().to_path_buf();
    drop(seeded);

    client.send(json!({
        "id": "a1",
        "type": "attach",
        "session": path.to_string_lossy(),
    }));
    let response = client
        .wait_for(|value| value["command"] == "attach" && value["id"] == "a1")
        .await;
    assert_eq!(response["success"], json!(false), "{response}");
    let error = response["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("Stored session working directory does not exist"),
        "{response}"
    );
}

#[tokio::test]
async fn rpc_agent_settled_follows_the_run_with_aborted_false() {
    let captured: Arc<std::sync::Mutex<Option<Context>>> = Arc::new(std::sync::Mutex::new(None));
    let (mut client, _temp) = rpc_pair_with("agent-settled", recording_factory(captured)).await;

    client.send(json!({ "type": "create" }));
    let created = client
        .wait_for(|value| value["command"] == "create" && value["success"] == true)
        .await;
    assert_eq!(created["success"], json!(true), "{created}");

    client.send(json!({ "id": "p1", "type": "prompt", "text": "settle" }));
    let started = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p1")
        .await;
    assert_eq!(started["success"], json!(true), "{started}");
    assert_eq!(started["data"]["disposition"], "started", "{started}");

    let settled = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.wait_for(|value| value["type"] == "agent_settled"),
    )
    .await
    .expect("agent_settled must reach the RPC event stream (lane B)");
    assert_eq!(settled["aborted"], json!(false), "{settled}");
}

// ---------------------------------------------------------------------------
// §6 #13-#15: compact wire shape, get_commands sourceInfo, full get_messages
// ---------------------------------------------------------------------------

/// A session-manager fixture on disk (the file exists after the first append)
/// that the RPC host attaches by path.
fn seeded_session(
    label: &str,
    seed: impl FnOnce(&mut SessionManager),
) -> (TempDir, std::path::PathBuf) {
    let temp = TempDir::new(label);
    // The RPC `attach` path rejects a stored cwd that no longer exists
    // (`assertSessionCwdExists`), so the fixture's cwd must be the live temp
    // directory.
    let cwd = temp.0.to_string_lossy().into_owned();
    let mut manager = SessionManager::create(&cwd, &temp.0).expect("create session");
    seed(&mut manager);
    let path = manager.path().to_path_buf();
    assert!(
        path.exists(),
        "the seeded session file must exist: {path:?}"
    );
    (temp, path)
}

fn seed_user(manager: &mut SessionManager, body: &str) -> String {
    manager
        .append_message(Message::User(UserMessage {
            role: UserRole::User,
            content: vec![text(body)],
            tools_added: None,
            tools_removed: None,
            sections: None,
            timestamp: 1,
        }))
        .expect("append user")
}

fn seed_assistant(manager: &mut SessionManager, body: &str) -> String {
    manager
        .append_message(Message::Assistant(assistant(
            vec![text(body)],
            StopReason::Stop,
        )))
        .expect("append assistant")
}

async fn attach_path(client: &mut RpcClient, path: &std::path::Path) {
    client.send(json!({
        "type": "attach",
        "session": path.display().to_string(),
    }));
    // Match the response whatever its outcome (asserting on success only would
    // hide a failed attach behind the helper's next read).
    let attached = client.wait_for(|value| value["command"] == "attach").await;
    assert_eq!(attached["success"], json!(true), "{attached}");
}

/// `get_fork_messages` walks the RAW entry list, so a user turn a compaction
/// summarized stays a fork point: upstream `getUserMessagesForForking`
/// (`agent-session.ts:4378-4397`) iterates `sessionManager.getEntries()` and
/// keeps every `type:"message"` user entry with text. Reading the projected
/// (retained) context made the pre-compaction turn disappear from the
/// selector (PIR-BIN-139).
#[tokio::test]
async fn rpc_get_fork_messages_keeps_pre_compaction_user_turns() {
    let (temp, path) = seeded_session("fork-compaction", |manager| {
        seed_user(manager, "OLD_TURN_BEFORE_COMPACTION");
        seed_assistant(manager, "old reply");
        // The cut must land on the turn AFTER the summary: pointing
        // `firstKeptEntryId` at the old turn would keep it in the projection,
        // and the fixture would prove nothing.
        let kept = seed_user(manager, "KEPT_TURN_AFTER_COMPACTION");
        manager
            .append_compaction("COMPACTION_SUMMARY", Some(&kept), 900, None)
            .expect("append compaction");
        seed_assistant(manager, "new reply");
    });
    let (mut client, _server_temp) = rpc_pair_with(
        "fork-compaction",
        recording_factory(Arc::new(std::sync::Mutex::new(None))),
    )
    .await;
    attach_path(&mut client, &path).await;

    // The cut really happened: the projection starts at the kept turn.
    client.send(json!({ "id": "gm", "type": "get_messages", "view": "llm" }));
    let projected = client
        .wait_for(|value| value["command"] == "get_messages" && value["id"] == "gm")
        .await;
    assert_eq!(projected["success"], json!(true), "{projected}");
    let projected_text = projected["data"]["messages"].to_string();
    assert!(
        !projected_text.contains("OLD_TURN_BEFORE_COMPACTION"),
        "the fixture must actually cut the first turn: {projected}"
    );

    client.send(json!({ "id": "fm", "type": "get_fork_messages" }));
    let response = client
        .wait_for(|value| value["command"] == "get_fork_messages" && value["id"] == "fm")
        .await;
    assert_eq!(response["success"], json!(true), "{response}");
    let messages = response["data"]["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"));
    let texts: Vec<&str> = messages
        .iter()
        .filter_map(|message| message["text"].as_str())
        .collect();
    assert!(
        texts.contains(&"OLD_TURN_BEFORE_COMPACTION"),
        "the summarized turn is still a fork point: {response}"
    );
    assert!(texts.contains(&"KEPT_TURN_AFTER_COMPACTION"), "{response}");
    assert!(
        messages
            .iter()
            .all(|message| message["entryId"].as_str().is_some_and(|id| !id.is_empty())),
        "every fork point carries its entry id: {response}"
    );

    drop(client);
    drop(_server_temp);
    drop(temp);
}

/// Factory that records whether the attached manager was opened PAGED (the
/// tail-first attach of a large session) and answers every call with text —
/// no prompt runs here, the flag is all the `get_entries` widening test needs.
fn paged_observing_factory(observed: Arc<AtomicUsize>) -> SessionFactory {
    Arc::new(move |session: Option<SessionManager>| {
        observed.store(
            usize::from(session.as_ref().is_some_and(SessionManager::is_paged)),
            Ordering::SeqCst,
        );
        let registry = fake_registry(Arc::new(|_index: usize, _context: &Context| {
            assistant(vec![text("ok")], StopReason::Stop)
        }));
        Ok(Arc::new(AgentSession::new(AgentSessionConfig {
            performance: Default::default(),
            provider_registry: registry,
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session,
            compaction: None,
            max_turns: 2,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        })))
    })
}

/// The ids of one `get_entries` response, in response order.
fn entry_ids(response: &serde_json::Value) -> Vec<String> {
    response["data"]["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"))
        .iter()
        .filter_map(|entry| entry["id"].as_str().map(str::to_owned))
        .collect()
}

/// `get_entries` `since` is an ENTRY-ID cursor over the (header-less) resident
/// list: the response carries the entries AFTER it in file order. The middle
/// and last entry are the two boundaries of the slice rule, and an unknown id
/// is a command error (the server keeps answering afterwards).
#[tokio::test]
async fn rpc_get_entries_since_is_an_entry_cursor() {
    let (temp, path) = seeded_session("entries-since", |manager| {
        seed_user(manager, "SINCE first");
        seed_assistant(manager, "SINCE first reply");
        seed_user(manager, "SINCE second");
        seed_assistant(manager, "SINCE second reply");
    });
    let (mut client, _server_temp) = rpc_pair_with(
        "entries-since",
        recording_factory(Arc::new(std::sync::Mutex::new(None))),
    )
    .await;
    attach_path(&mut client, &path).await;

    client.send(json!({ "id": "all", "type": "get_entries" }));
    let all = client
        .wait_for(|value| value["command"] == "get_entries" && value["id"] == "all")
        .await;
    assert_eq!(all["success"], json!(true), "{all}");
    let ids = entry_ids(&all);
    assert!(ids.len() >= 4, "fixture entries: {ids:?}");

    // MIDDLE: everything strictly after entry #1.
    client.send(json!({ "id": "mid", "type": "get_entries", "since": ids[1] }));
    let middle = client
        .wait_for(|value| value["command"] == "get_entries" && value["id"] == "mid")
        .await;
    assert_eq!(middle["success"], json!(true), "{middle}");
    assert_eq!(
        entry_ids(&middle),
        ids[2..].to_vec(),
        "`since` must skip the cursor entry itself"
    );

    // LAST: the cursor names the newest entry — an empty (but successful) list.
    let last = ids.last().expect("fixture entries").clone();
    client.send(json!({ "id": "last", "type": "get_entries", "since": last }));
    let tail = client
        .wait_for(|value| value["command"] == "get_entries" && value["id"] == "last")
        .await;
    assert_eq!(tail["success"], json!(true), "{tail}");
    assert!(
        entry_ids(&tail).is_empty(),
        "nothing follows the last entry: {tail}"
    );

    // UNKNOWN: a command error naming the id (the client keeps the cursor and
    // retries), and the session stays usable afterwards.
    client.send(json!({
        "id": "unknown",
        "type": "get_entries",
        "since": "no-such-entry-id",
    }));
    let unknown = client
        .wait_for(|value| value["command"] == "get_entries" && value["id"] == "unknown")
        .await;
    assert_eq!(unknown["success"], json!(false), "{unknown}");
    assert!(
        unknown["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Entry not found: no-such-entry-id"),
        "the error must name the unknown cursor: {unknown}"
    );
    client.send(json!({ "id": "again", "type": "get_entries" }));
    let again = client
        .wait_for(|value| value["command"] == "get_entries" && value["id"] == "again")
        .await;
    assert_eq!(again["success"], json!(true), "{again}");
    assert_eq!(
        entry_ids(&again),
        ids,
        "the failed read must not disturb the list"
    );

    drop(client);
    drop(_server_temp);
    drop(temp);
}

/// A paged (tail-first) attach leaves the older entries on disk; `get_entries`
/// with a `since` naming an entry from that SKIPPED PREFIX must widen first
/// and resolve it, never answer `Entry not found` (which is what a
/// resident-window-only cursor lookup would return). The widened list equals
/// the whole file's entry list.
#[tokio::test]
async fn rpc_get_entries_since_resolves_a_prefix_id_after_widening() {
    const PAGED_TURNS: usize = 140;
    const PAYLOAD_BYTES: usize = 8 * 1024;
    let (temp, path) = seeded_session("entries-since-paged", |manager| {
        for index in 0..PAGED_TURNS {
            seed_user(
                manager,
                &format!("paged turn {index:03} {}", "x".repeat(PAYLOAD_BYTES)),
            );
        }
    });
    assert!(
        std::fs::metadata(&path).expect("stat").len() as usize
            > pir::session_manager::DEFAULT_TAIL_PAGE_BYTES,
        "the fixture must exceed the tail page byte cap"
    );
    // The entries the tail-first open keeps resident — the complement is the
    // skipped prefix the cursor must reach through.
    let paged = pir::coding_agent::session_resolve::open_session_tail_first(&path)
        .expect("tail-first open");
    assert!(paged.is_paged(), "the fixture must page");
    let resident: Vec<String> = paged
        .resident_entries()
        .iter()
        .filter_map(|entry| entry.id().map(str::to_owned))
        .collect();
    let full = SessionManager::open(&path).expect("full open");
    let full_ids: Vec<String> = full
        .entries()
        .iter()
        .filter(|entry| !entry.is_header())
        .filter_map(|entry| entry.id().map(str::to_owned))
        .collect();
    drop(full);
    drop(paged);
    let prefix_position = full_ids
        .iter()
        .position(|id| !resident.contains(id))
        .expect("the fixture must leave entries in the skipped prefix");
    let prefix_id = full_ids[prefix_position].clone();
    let expected_after: Vec<String> = full_ids[prefix_position + 1..].to_vec();

    let observed = Arc::new(AtomicUsize::new(0));
    let (mut client, _server_temp) = rpc_pair_with(
        "entries-since-paged",
        paged_observing_factory(Arc::clone(&observed)),
    )
    .await;
    attach_path(&mut client, &path).await;
    assert_eq!(
        observed.load(Ordering::SeqCst),
        1,
        "attach must open the huge session tail-first"
    );

    client.send(json!({
        "id": "prefix",
        "type": "get_entries",
        "since": prefix_id,
    }));
    let response = client
        .wait_for(|value| value["command"] == "get_entries" && value["id"] == "prefix")
        .await;
    assert_eq!(
        response["success"],
        json!(true),
        "a prefix cursor must resolve after the widen: {response}"
    );
    assert_eq!(
        entry_ids(&response),
        expected_after,
        "the widened read must answer the file's whole entry tail"
    );

    // The widen really happened: the uncursored read is the complete list too.
    client.send(json!({ "id": "all", "type": "get_entries" }));
    let all = client
        .wait_for(|value| value["command"] == "get_entries" && value["id"] == "all")
        .await;
    assert_eq!(all["success"], json!(true), "{all}");
    assert_eq!(entry_ids(&all), full_ids);

    drop(client);
    drop(_server_temp);
    drop(temp);
}

/// `get_messages` defaults to the COMPLETE upstream `session.messages` view:
/// extension `custom_message` records keep their `custom` role (customType,
/// display, details, timestamp) instead of being flattened into user text.
/// `view: "llm"` still answers the old LLM projection.
#[tokio::test]
async fn rpc_get_messages_defaults_to_the_full_session_view() {
    let (temp, path) = seeded_session("full-messages", |manager| {
        seed_user(manager, "HELLO_FROM_USER");
        manager
            .append_custom_message_entry(
                "test-note",
                json!([{ "type": "text", "text": "CUSTOM_UI_TEXT" }]),
                true,
                Some(json!({ "kind": "ui" })),
            )
            .expect("append custom message");
        seed_assistant(manager, "HELLO_FROM_ASSISTANT");
    });
    let (mut client, _server_temp) = rpc_pair_with(
        "full-messages",
        recording_factory(Arc::new(std::sync::Mutex::new(None))),
    )
    .await;
    attach_path(&mut client, &path).await;

    client.send(json!({ "id": "gm-full", "type": "get_messages" }));
    let response = client
        .wait_for(|value| value["command"] == "get_messages" && value["id"] == "gm-full")
        .await;
    assert_eq!(response["success"], json!(true), "{response}");
    let messages = response["data"]["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"));
    let custom = messages
        .iter()
        .find(|message| message["role"] == "custom")
        .unwrap_or_else(|| panic!("missing custom record: {response}"));
    assert_eq!(custom["customType"], json!("test-note"), "{custom}");
    assert_eq!(custom["display"], json!(true), "{custom}");
    assert_eq!(custom["details"], json!({ "kind": "ui" }), "{custom}");
    assert!(custom["timestamp"].is_number(), "{custom}");
    assert!(
        custom["content"].to_string().contains("CUSTOM_UI_TEXT"),
        "{custom}"
    );
    assert!(
        messages.iter().any(|message| message["role"] == "user"),
        "{response}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message["role"] == "assistant"),
        "{response}"
    );

    // The projection stays reachable explicitly.
    client.send(json!({ "id": "gm-llm", "type": "get_messages", "view": "llm" }));
    let response = client
        .wait_for(|value| value["command"] == "get_messages" && value["id"] == "gm-llm")
        .await;
    assert_eq!(response["success"], json!(true), "{response}");
    let messages = response["data"]["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"));
    assert!(
        messages.iter().all(|message| message["role"] != "custom"),
        "the LLM projection must not carry custom roles: {response}"
    );
    assert!(
        response["data"]["messages"]
            .to_string()
            .contains("CUSTOM_UI_TEXT"),
        "the projection renders the custom message as user text: {response}"
    );

    // An unknown view is a named error, not a silent fallback.
    client.send(json!({ "id": "gm-bad", "type": "get_messages", "view": "bogus" }));
    let response = client
        .wait_for(|value| value["command"] == "get_messages" && value["id"] == "gm-bad")
        .await;
    assert_eq!(response["success"], json!(false), "{response}");
    assert!(
        response["error"]
            .as_str()
            .unwrap_or_default()
            .contains("view"),
        "{response}"
    );

    drop(client);
    drop(_server_temp);
    drop(temp);
}

/// Factory whose provider answers every call (the summarizer included) with
/// one text response carrying a non-zero usage.
fn compact_factory() -> SessionFactory {
    Arc::new(move |session: Option<SessionManager>| {
        let registry = fake_registry(Arc::new(|_index, _context| {
            let mut message = assistant(vec![text("COMPACTED SUMMARY")], StopReason::Stop);
            message.usage = Usage {
                input: 111,
                output: 22,
                total_tokens: 133,
                ..Default::default()
            };
            message
        }));
        Ok(Arc::new(AgentSession::new(AgentSessionConfig {
            performance: Default::default(),
            provider_registry: registry,
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session,
            compaction: Some(pir::compaction::CompactionConfig {
                enabled: true,
                reserve_tokens: 1,
                keep_recent_tokens: 1,
            }),
            max_turns: 4,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        })))
    })
}

/// `compact` answers with the full upstream `CompactionResult`:
/// `usage` from the summarizer response and `details` (the persisted
/// `CompactionDetails` file lists), alongside the existing summary/token/cut
/// fields.
#[tokio::test]
async fn rpc_compact_returns_usage_and_details() {
    let (temp, path) = seeded_session("compact-wire", |manager| {
        for index in 0..4 {
            seed_user(
                manager,
                &format!("user turn {index} with some words to summarize"),
            );
            seed_assistant(manager, &format!("assistant reply {index}"));
        }
    });
    let (mut client, _server_temp) = rpc_pair_with("compact-wire", compact_factory()).await;
    attach_path(&mut client, &path).await;

    client.send(json!({
        "id": "compact-1",
        "type": "compact",
        "customInstructions": "keep it short",
    }));
    let response = client
        .wait_for(|value| value["command"] == "compact" && value["id"] == "compact-1")
        .await;
    assert_eq!(response["success"], json!(true), "{response}");
    let data = &response["data"];
    // The fixture forces a split turn, so the summarizer runs twice (history +
    // turn prefix) and the combined summary repeats the scripted text.
    assert!(
        data["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("COMPACTED SUMMARY"),
        "{data}"
    );
    assert!(data["tokensBefore"].is_number(), "{data}");
    assert!(data["estimatedTokensAfter"].is_number(), "{data}");
    assert!(data["firstKeptIndex"].is_number(), "{data}");
    assert!(
        data.get("firstKeptEntryId").is_some(),
        "firstKeptEntryId must be present (null when unpersisted): {data}"
    );
    let usage = data
        .get("usage")
        .and_then(|usage| usage.as_object())
        .unwrap_or_else(|| panic!("usage must be an object: {data}"));
    assert!(
        usage
            .get("input")
            .and_then(|input| input.as_u64())
            .is_some_and(|input| input >= 111),
        "usage must carry the summarizer response's input tokens: {data}"
    );
    let details = data
        .get("details")
        .and_then(|details| details.as_object())
        .unwrap_or_else(|| panic!("details must be an object: {data}"));
    assert!(details["readFiles"].is_array(), "{data}");
    assert!(details["modifiedFiles"].is_array(), "{data}");

    drop(client);
    drop(_server_temp);
    drop(temp);
}

/// `SourceInfo` provenance matches upstream `getDefaultSourceInfoForPath`
/// (user/project roots, temporary otherwise, synthetic prefixes) and only
/// fills fields the producer did not send.
#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "asserts Windows source provenance paths"
)]
fn command_source_info_reports_upstream_provenance() {
    use pir::extensions::SourceInfo;
    use std::path::Path;

    let cwd = Path::new("C:\\repo");
    let agent_dir = Path::new("C:\\home\\.pi\\agent");

    let user =
        SourceInfo::for_resource_path(agent_dir.join("prompts").join("deploy.md"), cwd, agent_dir);
    assert_eq!(user.source, "local");
    assert_eq!(user.scope, "user");
    assert_eq!(user.origin, "top-level");
    assert!(user.path.ends_with("deploy.md"), "{user:?}");
    assert!(
        user.base_dir
            .as_deref()
            .is_some_and(|dir| dir.ends_with("prompts")),
        "{user:?}"
    );

    let project = SourceInfo::for_resource_path(
        cwd.join(".pi").join("skills").join("foo").join("SKILL.md"),
        cwd,
        agent_dir,
    );
    assert_eq!(project.scope, "project", "{project:?}");
    assert_eq!(project.source, "local", "{project:?}");
    assert!(
        project
            .base_dir
            .as_deref()
            .is_some_and(|dir| dir.ends_with("skills")),
        "{project:?}"
    );

    let elsewhere = SourceInfo::for_resource_path("C:\\elsewhere\\notes\\x.md", cwd, agent_dir);
    assert_eq!(elsewhere.scope, "temporary", "{elsewhere:?}");
    assert_eq!(elsewhere.source, "local", "{elsewhere:?}");
    assert!(
        elsewhere
            .base_dir
            .as_deref()
            .is_some_and(|dir| dir.ends_with("notes")),
        "{elsewhere:?}"
    );

    let builtin = SourceInfo::for_resource_path("builtin:mcp", cwd, agent_dir);
    assert_eq!(builtin.source, "builtin", "{builtin:?}");
    assert_eq!(builtin.scope, "temporary", "{builtin:?}");
    assert!(builtin.base_dir.is_none(), "{builtin:?}");

    let inline = SourceInfo::for_resource_path("<inline:demo>", cwd, agent_dir);
    assert_eq!(inline.source, "inline", "{inline:?}");

    // A producer that sent richer metadata keeps every value it sent.
    let sent = SourceInfo {
        path: agent_dir
            .join("prompts")
            .join("deploy.md")
            .to_string_lossy()
            .into_owned(),
        source: "package".into(),
        scope: "project".into(),
        origin: "package".into(),
        base_dir: Some("C:\\pkg".into()),
    };
    let filled = sent.clone().filled_from_path(cwd, agent_dir);
    assert_eq!(filled, sent, "known fields must never be overwritten");

    // Unknown fields are omitted on the wire (never sent as empty strings).
    let value = serde_json::to_value(SourceInfo::from_path("x.md")).expect("serialize");
    assert_eq!(value, json!({ "path": "x.md" }), "{value}");
}

/// A `user_bash` handler that returns custom `BashOperations`: the RPC `bash`
/// command executes them through the session
/// (`execute_user_bash_operations`, upstream rpc-mode.ts:579-583) and answers
/// with the resulting `BashResult`, recorded exactly once.
const CUSTOM_OPERATIONS_EXTENSION: &str = r#"
export default function (pi) {
    pi.on("user_bash", async () => ({
        operations: {
            async exec(command, cwd, options) {
                options.onData(`out:${command}@${cwd}`);
                options.onData("!");
                return { exitCode: 7 };
            },
        },
    }));
}
"#;

async fn operations_factory(temp: &TempDir) -> SessionFactory {
    let extension_path = temp.0.join("custom-operations.ts");
    std::fs::write(&extension_path, CUSTOM_OPERATIONS_EXTENSION).expect("write extension");
    let handle = ExtensionHandle::start(ExtensionConfig {
        cwd: temp.0.clone(),
        mode: "rpc".to_string(),
        has_ui: false,
        limits: Some(Default::default()),
        ..Default::default()
    })
    .expect("extension runtime should start");
    let loaded = handle
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("extension load should not fail at the transport level");
    assert!(
        loaded.errors.is_empty(),
        "extension load errors: {:?}",
        loaded.errors
    );
    Arc::new(move |session: Option<SessionManager>| {
        Ok(Arc::new(AgentSession::new(AgentSessionConfig {
            performance: Default::default(),
            provider_registry: fake_registry(Arc::new(|_index, _context| {
                assistant(vec![text("unused")], StopReason::Stop)
            })),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session,
            compaction: None,
            max_turns: 2,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: Some(handle.clone()),
            tool_selection: None,
            phone_child: None,
        })))
    })
}

#[tokio::test]
async fn rpc_bash_executes_extension_custom_operations_once() {
    let temp = TempDir::new("bash-operations");
    let factory = operations_factory(&temp).await;
    let (mut client, _server_temp) = rpc_pair_with("bash-operations", factory).await;

    client.send(json!({ "type": "create" }));
    let created = client
        .wait_for(|value| value["command"] == "create" && value["success"] == true)
        .await;
    assert_eq!(created["success"], json!(true), "{created}");

    client.send(json!({
        "id": "ops-1",
        "type": "bash",
        "command": "echo hi",
        "excludeFromContext": false,
    }));
    let response = client
        .wait_for(|value| value["command"] == "bash" && value["id"] == "ops-1")
        .await;
    assert_eq!(response["success"], json!(true), "{response}");
    let data = &response["data"];
    let output = data["output"].as_str().unwrap_or_default();
    assert!(output.starts_with("out:echo hi@"), "{data}");
    assert!(output.contains('!'), "{data}");
    assert_eq!(data["exitCode"], json!(7), "{data}");
    assert_eq!(data["cancelled"], json!(false), "{data}");

    // The executor records the result itself: exactly ONE bashExecution entry,
    // visible in the full `get_messages` view.
    client.send(json!({ "id": "gm-ops", "type": "get_messages" }));
    let messages = client
        .wait_for(|value| value["command"] == "get_messages" && value["id"] == "gm-ops")
        .await;
    assert_eq!(messages["success"], json!(true), "{messages}");
    let records: Vec<&serde_json::Value> = messages["data"]["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| message["role"] == "bashExecution")
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(records.len(), 1, "recorded exactly once: {messages}");
    assert_eq!(records[0]["command"], json!("echo hi"), "{messages}");

    drop(client);
    drop(_server_temp);
    drop(temp);
}

/// The `session_compact` extension payload carries the full
/// `CompactionResult` under `compaction` — the field the prelude's
/// `ctx.compact({ onComplete })` settler reads (`payload.compaction ??
/// payload.result`). `onError` already carried `errorMessage`.
const COMPACT_PAYLOAD_EXTENSION: &str = r#"
export default function (pi) {
    pi.on("session_compact", (event) => {
        globalThis.__seenCompact = event;
    });
}
"#;

async fn compact_payload_factory(temp: &TempDir) -> (SessionFactory, ExtensionHandle) {
    let extension_path = temp.0.join("compact-payload.ts");
    std::fs::write(&extension_path, COMPACT_PAYLOAD_EXTENSION).expect("write extension");
    let handle = ExtensionHandle::start(ExtensionConfig {
        cwd: temp.0.clone(),
        mode: "rpc".to_string(),
        has_ui: false,
        limits: Some(Default::default()),
        ..Default::default()
    })
    .expect("extension runtime should start");
    let loaded = handle
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("extension load should not fail at the transport level");
    assert!(
        loaded.errors.is_empty(),
        "extension load errors: {:?}",
        loaded.errors
    );
    let session_handle = handle.clone();
    let factory: SessionFactory = Arc::new(move |session: Option<SessionManager>| {
        let registry = fake_registry(Arc::new(|_index, _context| {
            assistant(vec![text("COMPACTED SUMMARY")], StopReason::Stop)
        }));
        Ok(Arc::new(AgentSession::new(AgentSessionConfig {
            performance: Default::default(),
            provider_registry: registry,
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session,
            compaction: Some(pir::compaction::CompactionConfig {
                enabled: true,
                reserve_tokens: 1,
                keep_recent_tokens: 1,
            }),
            max_turns: 4,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: Some(session_handle.clone()),
            tool_selection: None,
            phone_child: None,
        })))
    });
    (factory, handle)
}

#[tokio::test]
async fn rpc_compact_event_carries_the_full_result_to_extensions() {
    let (temp, path) = seeded_session("compact-payload", |manager| {
        for index in 0..3 {
            seed_user(manager, &format!("user turn {index}"));
            seed_assistant(manager, &format!("assistant reply {index}"));
        }
    });
    let (factory, handle) = compact_payload_factory(&temp).await;
    assert!(
        handle.has_handlers("session_compact"),
        "the pi.on(\"session_compact\") handler must be registered"
    );
    // Sanity: the same handle dispatches the event and the probe sees it.
    let mut direct = json!({
        "type": "session_compact",
        "compaction": { "summary": "DIRECT_PROBE" },
    });
    handle
        .emit("session_compact", &mut direct)
        .await
        .expect("direct dispatch");
    let direct_probe = handle
        .eval_json("JSON.stringify(globalThis.__seenCompact ?? null)")
        .await
        .expect("probe direct dispatch");
    // `eval_json` parses the `JSON.stringify` result, so the probe arrives as
    // an object — not as raw JSON text.
    assert_eq!(
        direct_probe["compaction"]["summary"],
        json!("DIRECT_PROBE"),
        "direct dispatch must reach the handler: {direct_probe}"
    );
    let (mut client, _server_temp) = rpc_pair_with("compact-payload", factory).await;
    attach_path(&mut client, &path).await;

    client.send(json!({ "id": "compact-p", "type": "compact" }));
    let response = client
        .wait_for(|value| value["command"] == "compact" && value["id"] == "compact-p")
        .await;
    assert_eq!(response["success"], json!(true), "{response}");

    let seen = handle
        .eval_json("JSON.stringify(globalThis.__seenCompact ?? null)")
        .await
        .expect("probe the captured session_compact event");
    assert_eq!(seen["type"], json!("session_compact"), "{seen}");
    let compaction = &seen["compaction"];
    assert!(
        compaction["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("COMPACTED SUMMARY"),
        "the full result rides the event: {seen}"
    );
    assert!(compaction["usage"].is_object(), "{seen}");
    assert!(compaction["details"]["readFiles"].is_array(), "{seen}");
    assert!(compaction["estimatedTokensAfter"].is_number(), "{seen}");
    assert!(compaction.get("firstKeptEntryId").is_some(), "{seen}");

    drop(client);
    drop(_server_temp);
    drop(temp);
}

// ---------------------------------------------------------------------------
// RPC-ADMISSION: a prompt racing a manual compaction is answered BEFORE any
// `started` acknowledgement
// ---------------------------------------------------------------------------

/// Inline plugin that parks `session_before_compact` on a gate: the manual
/// compaction holds `SESSION_COMPACTING` deterministically while the test
/// sends a prompt through the RPC wire.
struct CompactGatePlugin {
    info: PluginInfo,
    entered: Arc<AtomicUsize>,
    gate: tokio::sync::watch::Receiver<bool>,
}

impl AgentPlugin for CompactGatePlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn events(&self) -> pir::plugins::EventInterest {
        pir::plugins::EventInterest::List(vec!["session_before_compact".into()])
    }

    fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
        if event.name != "session_before_compact" {
            return Box::pin(async { PluginEventOutcome::None });
        }
        let entered = Arc::clone(&self.entered);
        let mut gate = self.gate.clone();
        Box::pin(async move {
            entered.fetch_add(1, Ordering::SeqCst);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    if *gate.borrow() {
                        break;
                    }
                    if gate.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
            PluginEventOutcome::None
        })
    }
}

/// Factory for the RPC compaction race test: the summarizer answers with a
/// scripted summary; the compaction is parked in `session_before_compact`.
fn compact_gated_factory(
    gate: tokio::sync::watch::Receiver<bool>,
    entered: Arc<AtomicUsize>,
) -> SessionFactory {
    Arc::new(move |session: Option<SessionManager>| {
        // `SessionFactory` is an `Fn`: clone the receiver per built session
        // instead of moving it out of the captured factory state.
        let gate = gate.clone();
        let registry = fake_registry(Arc::new(|_index, context| {
            if context.system_prompt.as_deref()
                == Some(pir::compaction::prompts::SUMMARIZATION_SYSTEM_PROMPT)
            {
                return assistant(vec![text("RPC COMPACT SUMMARY")], StopReason::Stop);
            }
            assistant(vec![text("unused")], StopReason::Stop)
        }));
        Ok(Arc::new(AgentSession::new_with_plugins(
            AgentSessionConfig {
                performance: Default::default(),
                provider_registry: registry,
                model: fake_model(),
                api_key: None,
                thinking: ThinkingLevel::Off,
                tools: ToolRegistry::new(),
                session,
                compaction: Some(pir::compaction::CompactionConfig {
                    enabled: false,
                    reserve_tokens: 1,
                    keep_recent_tokens: 1,
                }),
                max_turns: 2,
                system_prompt: None,
                cwd: None,
                event_stream: None,
                extensions: None,
                tool_selection: None,
                phone_child: None,
            },
            vec![Arc::new(CompactGatePlugin {
                info: PluginInfo::inline("rpc-compact-gate"),
                entered: Arc::clone(&entered),
                gate,
            })],
        )))
    })
}

/// A prompt that arrives while a manual compaction owns the session is
/// answered `success:false` with the compaction error — never acknowledged as
/// `started` and then failed asynchronously (the pre-COMPACT-INPUT bug this
/// admission path exists to prevent). With `streamingBehavior` the same input
/// is queued instead, exactly like queued steering during a run.
#[tokio::test]
async fn rpc_prompt_during_manual_compaction_is_rejected_before_started() {
    let (temp, path) = seeded_session("prompt-during-compact", |manager| {
        for index in 0..4 {
            seed_user(
                manager,
                &format!("user turn {index} with words to summarize"),
            );
            seed_assistant(manager, &format!("assistant reply {index}"));
        }
    });
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    let entered = Arc::new(AtomicUsize::new(0));
    let (mut client, _server_temp) = rpc_pair_with(
        "prompt-during-compact-rpc",
        compact_gated_factory(gate_rx, Arc::clone(&entered)),
    )
    .await;
    attach_path(&mut client, &path).await;

    // The manual compaction claims SESSION_COMPACTING and parks before its
    // summarizer request.
    client.send(json!({ "id": "compact-1", "type": "compact" }));
    for _ in 0..2000 {
        if entered.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert!(
        entered.load(Ordering::SeqCst) > 0,
        "the compaction never reached session_before_compact"
    );

    // No streamingBehavior: synchronous rejection, no `started` ack.
    client.send(json!({ "id": "p1", "type": "prompt", "text": "BLOCKED_PROMPT" }));
    let rejected = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p1")
        .await;
    assert_eq!(rejected["success"], json!(false), "{rejected}");
    assert!(
        rejected["error"]
            .as_str()
            .unwrap_or_default()
            .contains("compaction is in progress"),
        "{rejected}"
    );
    assert!(
        rejected.get("data").is_none() || rejected["data"].is_null(),
        "a rejected prompt must not carry a disposition: {rejected}"
    );

    // With streamingBehavior the input is ordinary queued steering.
    client.send(json!({
        "id": "p2",
        "type": "prompt",
        "text": "QUEUED_PROMPT",
        "streamingBehavior": "steer",
    }));
    let queued = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p2")
        .await;
    assert_eq!(queued["success"], json!(true), "{queued}");
    assert_eq!(queued["data"]["disposition"], json!("queued"), "{queued}");

    // Release the compaction; both the compaction and the state snapshot must
    // observe the idle session afterwards.
    let _ = gate_tx.send(true);
    let compacted = client
        .wait_for(|value| value["command"] == "compact" && value["id"] == "compact-1")
        .await;
    assert_eq!(compacted["success"], json!(true), "{compacted}");
    client.send(json!({ "id": "state-1", "type": "get_state" }));
    let state = client
        .wait_for(|value| value["command"] == "get_state" && value["id"] == "state-1")
        .await;
    assert_eq!(state["success"], json!(true), "{state}");
    assert_eq!(state["data"]["isCompacting"], json!(false), "{state}");
    assert_eq!(state["data"]["isStreaming"], json!(false), "{state}");

    drop(client);
    drop(_server_temp);
    drop(temp);
}

// ---------------------------------------------------------------------------
// P1: a plain prompt sent immediately after `agent_end` is admitted
// ---------------------------------------------------------------------------

/// Inline plugin that parks the run inside its post-agent-loop settlement
/// window (`agent_settled` dispatch). `agent_end` has already been delivered
/// to the RPC client at that point, so this reproduces the exact window a
/// client reacts to.
struct SettleGatePlugin {
    info: PluginInfo,
    entered: Arc<AtomicUsize>,
    gate: tokio::sync::watch::Receiver<bool>,
}

impl AgentPlugin for SettleGatePlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn events(&self) -> pir::plugins::EventInterest {
        pir::plugins::EventInterest::List(vec!["agent_settled".into()])
    }

    fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
        if event.name != "agent_settled" {
            return Box::pin(async { PluginEventOutcome::None });
        }
        let entered = Arc::clone(&self.entered);
        let mut gate = self.gate.clone();
        Box::pin(async move {
            entered.fetch_add(1, Ordering::SeqCst);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    if *gate.borrow() {
                        break;
                    }
                    if gate.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
            PluginEventOutcome::None
        })
    }
}

/// Factory answering every request immediately, with the settle gate
/// installed so the post-loop window can be held open deterministically.
fn settle_gated_factory(
    gate: tokio::sync::watch::Receiver<bool>,
    entered: Arc<AtomicUsize>,
) -> SessionFactory {
    Arc::new(move |session: Option<SessionManager>| {
        let gate = gate.clone();
        let entered = Arc::clone(&entered);
        let registry = fake_registry(Arc::new(|_index, _context| {
            assistant(vec![text("settle reply")], StopReason::Stop)
        }));
        Ok(Arc::new(AgentSession::new_with_plugins(
            AgentSessionConfig {
                performance: Default::default(),
                provider_registry: registry,
                model: fake_model(),
                api_key: None,
                thinking: ThinkingLevel::Off,
                tools: ToolRegistry::new(),
                session,
                compaction: None,
                max_turns: 2,
                system_prompt: None,
                cwd: None,
                event_stream: None,
                extensions: None,
                tool_selection: None,
                phone_child: None,
            },
            vec![Arc::new(SettleGatePlugin {
                info: PluginInfo::inline("rpc-settle-gate"),
                entered,
                gate,
            })],
        )))
    })
}

/// `agent_end` is delivered from inside the agent loop, before the run
/// finishes persistence/extension settlement and releases its session claim.
/// A plain prompt sent right after that frame must be admitted (wait for the
/// idle edge), never answered with "Agent is already processing"; an explicit
/// `streamingBehavior` keeps its queue semantics.
#[tokio::test]
async fn rpc_prompt_after_agent_end_is_admitted_during_settlement() {
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    let entered = Arc::new(AtomicUsize::new(0));
    let (mut client, _temp) = rpc_pair_with(
        "prompt-after-agent-end",
        settle_gated_factory(gate_rx, Arc::clone(&entered)),
    )
    .await;

    client.send(json!({ "type": "create" }));
    let created = client
        .wait_for(|value| value["command"] == "create" && value["success"] == true)
        .await;
    assert_eq!(created["success"], json!(true), "{created}");

    client.send(json!({ "id": "p1", "type": "prompt", "text": "first turn" }));
    let first = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p1")
        .await;
    assert_eq!(first["success"], json!(true), "{first}");
    client.wait_for(|value| value["type"] == "agent_end").await;

    // `agent_end` is out; the run is now parked in its settle window.
    for _ in 0..2000 {
        if entered.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert!(
        entered.load(Ordering::SeqCst) > 0,
        "the run never reached its agent_settled settle window"
    );

    client.send(json!({ "id": "p2", "type": "prompt", "text": "second turn" }));
    // L49: no arbitrating sleep. `wait_for` matches p2's response either way,
    // so a regression's "Agent is already processing" busy error WOULD be the
    // frame it reads and the success assertion below fails deterministically.
    // The old 150 ms pause only delayed every healthy run.
    let _ = gate_tx.send(true);

    let second = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p2")
        .await;
    assert_eq!(
        second["success"],
        json!(true),
        "a prompt sent after agent_end must be admitted: {second}"
    );
    assert_eq!(second["data"]["disposition"], json!("started"), "{second}");
    client.wait_for(|value| value["type"] == "agent_end").await;
}

// ---------------------------------------------------------------------------
// P2: new_session during a streaming turn aborts and settles it first
// ---------------------------------------------------------------------------

/// Provider whose turn stays in flight until the request's abort signal
/// fires, then settles as an aborted assistant message.
struct HangingProvider;

impl Provider for HangingProvider {
    fn id(&self) -> &str {
        "fake"
    }
    fn name(&self) -> &str {
        "Fake provider"
    }
    fn get_models(&self) -> Vec<Model> {
        vec![fake_model()]
    }
    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }
    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let stream = AssistantMessageEventStream::new();
        let sender = stream.clone();
        let signal = options.signal.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn(async move {
                if let Some(signal) = signal {
                    // The session normally passes its abort signal here; the
                    // timeout keeps this fake from wedging the test (and the
                    // RPC command) if a build path omits it.
                    let _ =
                        tokio::time::timeout(std::time::Duration::from_secs(5), signal.cancelled())
                            .await;
                } else {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                let message = AssistantMessage {
                    stop_reason: StopReason::Aborted,
                    ..AssistantMessage::default()
                };
                sender.push(AssistantMessageEventStream::error_event(
                    ErrorReason::Aborted,
                    message,
                ));
            }));
        }
        stream
    }
}

fn hanging_factory() -> SessionFactory {
    Arc::new(|session: Option<SessionManager>| {
        let mut registry = ProviderRegistry::default();
        registry.set_provider(Arc::new(HangingProvider));
        Ok(Arc::new(AgentSession::new(AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(registry),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session,
            compaction: None,
            max_turns: 2,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        })))
    })
}

/// `new_session` must not succeed while the old agent can still emit: it
/// aborts and awaits the in-flight run, so the outgoing transcript ends with
/// an explicit aborted assistant message (never an orphan user line) and the
/// next prompt is accepted immediately.
#[tokio::test]
async fn rpc_new_session_mid_stream_aborts_and_preserves_the_outgoing_turn() {
    let (mut client, _temp) = rpc_pair_with("new-session-midstream", hanging_factory()).await;

    client.send(json!({ "type": "create" }));
    let created = client
        .wait_for(|value| value["command"] == "create" && value["success"] == true)
        .await;
    let old_path = created["data"]["path"]
        .as_str()
        .expect("created session path")
        .to_owned();

    client.send(json!({ "id": "p1", "type": "prompt", "text": "OLD_TURN" }));
    let first = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p1")
        .await;
    eprintln!("[p2-debug] prompt acked: {first}");
    assert_eq!(first["success"], json!(true), "{first}");

    // Wait until the spawned run owns the session claim.
    let mut streaming = false;
    for _ in 0..2000 {
        client.send(json!({ "id": "state", "type": "get_state" }));
        let state = client
            .wait_for(|value| value["command"] == "get_state" && value["id"] == "state")
            .await;
        if state["data"]["isStreaming"] == json!(true) {
            streaming = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    eprintln!("[p2-debug] streaming={streaming}");
    assert!(streaming, "the prompt run never became streaming");

    client.send(json!({ "id": "n1", "type": "new_session" }));
    eprintln!("[p2-debug] new_session sent");
    let switched = client
        .wait_for(|value| value["command"] == "new_session" && value["id"] == "n1")
        .await;
    eprintln!("[p2-debug] new_session answered: {switched}");
    assert_eq!(switched["success"], json!(true), "{switched}");
    assert_eq!(switched["data"]["cancelled"], json!(false), "{switched}");

    client.send(json!({ "id": "p2", "type": "prompt", "text": "NEW_TURN" }));
    let second = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p2")
        .await;
    assert_eq!(
        second["success"],
        json!(true),
        "the next prompt after new_session must be accepted: {second}"
    );
    assert_eq!(second["data"]["disposition"], json!("started"), "{second}");
    client.wait_for(|value| value["type"] == "agent_end").await;

    // The outgoing transcript kept the user turn and its explicit aborted
    // terminal assistant message.
    let old = std::fs::read_to_string(&old_path).expect("read the outgoing session file");
    assert!(
        old.contains("OLD_TURN"),
        "outgoing user turn missing: {old}"
    );
    assert!(
        old.contains("\"stopReason\":\"aborted\""),
        "outgoing transcript has no aborted assistant terminal: {old}"
    );
}

// ---------------------------------------------------------------------------
// PIR-BIN-073: the RPC `abort` response is an idle barrier, so a message
// submitted right after it cannot land out of order.
//
// The defect: `abort` answered ~1 ms in, while the run kept the session claimed
// for the settle window (~14-230 ms). A plain prompt in that window was
// rejected with "Agent is already processing", and an accepted `steer` /
// `followUp` was parked in the inbox, delivered only when the NEXT prompt
// started a run — and INSERTED AFTER that prompt's own message, i.e. the model
// saw the user's input out of order (`["first","second-plain","QUEUED-TEXT"]`).
// With no later prompt the text never ran at all.
//
// Upstream's contract (docs/rpc-commands.md "### abort": "Abort the current
// operation and wait for the session to become idle before responding";
// `agent-session.ts:2498-2508` awaits `waitForIdle()`) makes the response the
// barrier: after it, the aborted run is settled and the message runs as its own
// turn, in submission order. These tests assert the ORDER in the actual
// provider request bodies, not just the RPC dispositions.
// ---------------------------------------------------------------------------

/// Concatenated `user` text of one provider request, in message order.
fn user_texts(context: &Context) -> Vec<String> {
    context
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::User(user) => Some(
                user.content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
            ),
            _ => None,
        })
        .collect()
}

/// Provider whose first request hangs until its abort signal fires (settling as
/// `stopReason: aborted`), and whose later requests answer immediately. Every
/// request's user texts are recorded in request order.
fn abort_then_answer_factory(
    requests: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    entered: Arc<AtomicUsize>,
) -> SessionFactory {
    Arc::new(move |session: Option<SessionManager>| {
        let requests = Arc::clone(&requests);
        let entered = Arc::clone(&entered);
        let mut registry = ProviderRegistry::default();
        registry.set_provider(Arc::new(AbortThenAnswerProvider { requests, entered }));
        Ok(Arc::new(AgentSession::new(AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(registry),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session,
            compaction: None,
            max_turns: 8,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        })))
    })
}

/// See [`abort_then_answer_factory`]. The first request parks until the abort
/// signal fires; it never answers on its own, so the only way out is the abort
/// under test — the settle window is real, not simulated by a plugin gate.
struct AbortThenAnswerProvider {
    requests: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    entered: Arc<AtomicUsize>,
}

impl Provider for AbortThenAnswerProvider {
    fn id(&self) -> &str {
        "fake"
    }
    fn name(&self) -> &str {
        "Fake provider"
    }
    fn get_models(&self) -> Vec<Model> {
        vec![fake_model()]
    }
    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }
    fn stream(
        &self,
        _model: &Model,
        context: Context,
        options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let index = self
            .requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(user_texts(&context));
        self.entered.fetch_add(1, Ordering::SeqCst);
        let stream = AssistantMessageEventStream::new();
        let sender = stream.clone();
        if index > 0 {
            // Every request after the aborted one answers immediately, so the
            // ordering assertions never depend on timing.
            sender.push(AssistantMessageEventStream::done_event(
                TerminalReason::Stop,
                assistant(vec![text("answer two")], StopReason::Stop),
            ));
            return stream;
        }
        let signal = options.signal.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn(async move {
                match signal {
                    Some(signal) => signal.cancelled().await,
                    // No signal handed in (a build path that omits it): keep the
                    // request from answering at all, so the abort is the only
                    // exit and a missing wire-in fails the test's timeout
                    // instead of passing on a stale answer.
                    None => std::future::pending::<()>().await,
                }
                let message = AssistantMessage {
                    stop_reason: StopReason::Aborted,
                    ..AssistantMessage::default()
                };
                sender.push(AssistantMessageEventStream::error_event(
                    ErrorReason::Aborted,
                    message,
                ));
            }));
        }
        stream
    }
}

async fn wait_until_entered(entered: &Arc<AtomicUsize>, expected: usize) {
    for _ in 0..3000 {
        if entered.load(Ordering::SeqCst) >= expected {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    panic!("the fake provider never reached request {expected}");
}

fn recorded_requests(requests: &Arc<std::sync::Mutex<Vec<Vec<String>>>>) -> Vec<Vec<String>> {
    requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// The defect, at the provider boundary: `abort` must answer only once the run
/// has settled, so the very next plain prompt is ACCEPTED and starts its own
/// run instead of being rejected with the streaming error, and an accepted
/// steer runs in its own turn BEFORE the later prompt.
#[tokio::test]
async fn rpc_abort_answers_after_the_run_settles_so_the_next_prompt_is_accepted() {
    let requests: Arc<std::sync::Mutex<Vec<Vec<String>>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let entered = Arc::new(AtomicUsize::new(0));
    let (mut client, _temp) = rpc_pair_with(
        "abort-idle-barrier",
        abort_then_answer_factory(Arc::clone(&requests), Arc::clone(&entered)),
    )
    .await;

    client.send(json!({ "type": "create" }));
    client
        .wait_for(|value| value["command"] == "create" && value["success"] == true)
        .await;

    client.send(json!({ "id": "p1", "type": "prompt", "text": "first" }));
    let first = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p1")
        .await;
    assert_eq!(first["success"], json!(true), "{first}");
    assert_eq!(first["data"]["disposition"], "started", "{first}");
    // The first provider request is in flight (and will only end on abort).
    wait_until_entered(&entered, 1).await;

    client.send(json!({ "id": "ab", "type": "abort" }));
    let frames = client
        .collect_until(|value| value["command"] == "abort" && value["id"] == "ab")
        .await;
    let aborted = frames.last().expect("abort response");
    assert_eq!(aborted["success"], json!(true), "{aborted}");
    assert!(aborted.get("data").is_none(), "{aborted}");
    // The barrier: the aborted run's `agent_settled` (the idle edge) is already
    // on the wire BEFORE the abort response. A regression that answers while the
    // run still settles has not published it yet — that is the window
    // PIR-BIN-073 lived in.
    let settled_index = frames
        .iter()
        .position(|value| value["type"] == "agent_settled");
    let settled_index = settled_index.unwrap_or_else(|| {
        panic!("the abort response must not precede the run's agent_settled: {frames:?}")
    });
    assert_eq!(frames[settled_index]["aborted"], json!(true), "{frames:?}");
    // `frames` ends with the abort RESPONSE itself (`collect_until` keeps the
    // matching frame), so "the barrier held" means the settled frame is the
    // second-to-last one: response last, exactly one agent_settled before it.
    assert!(
        settled_index + 1 == frames.len() - 1,
        "the abort response must be the only frame after the single agent_settled \
         (settled at index {settled_index} of {}): {frames:?}",
        frames.len()
    );

    // A plain prompt right after the abort response: no `streamingBehavior`, no
    // retry loop. Upstream admits it; the defect rejected it.
    client.send(json!({ "id": "p2", "type": "prompt", "text": "second-plain" }));
    let second = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p2")
        .await;
    assert_eq!(
        second["success"],
        json!(true),
        "a prompt right after the abort response must be admitted: {second}"
    );
    assert_eq!(second["data"]["disposition"], "started", "{second}");
    client
        .wait_for(|value| value["type"] == "agent_settled")
        .await;

    let requests = recorded_requests(&requests);
    assert_eq!(
        requests,
        vec![
            vec!["first".to_owned()],
            vec!["first".to_owned(), "second-plain".to_owned()],
        ],
        "the aborted run's request, then the later prompt's own request"
    );
}

/// A steer accepted right after the abort response must not be deferred past a
/// later prompt. The probe shape (`.play/evidence/ab-round1/lane-ab-sdk2/
/// scripts/probe_steer_order.py`): abort, await its response, then submit
/// `QUEUED-TEXT` with `streamingBehavior: "steer"`, and only later a plain
/// prompt. The invariant: the steer runs in its OWN turn before that prompt, so
/// its request body is `["first","QUEUED-TEXT"]` and the later prompt is a
/// separate, later request — and it runs even though NO later prompt is needed
/// to make it happen.
#[tokio::test]
async fn rpc_steer_after_abort_runs_before_a_later_prompt() {
    let requests: Arc<std::sync::Mutex<Vec<Vec<String>>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let entered = Arc::new(AtomicUsize::new(0));
    let (mut client, _temp) = rpc_pair_with(
        "abort-steer-order",
        abort_then_answer_factory(Arc::clone(&requests), Arc::clone(&entered)),
    )
    .await;

    client.send(json!({ "type": "create" }));
    client
        .wait_for(|value| value["command"] == "create" && value["success"] == true)
        .await;

    client.send(json!({ "id": "p1", "type": "prompt", "text": "first" }));
    let first = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p1")
        .await;
    assert_eq!(first["success"], json!(true), "{first}");
    wait_until_entered(&entered, 1).await;

    client.send(json!({ "id": "ab", "type": "abort" }));
    let frames = client
        .collect_until(|value| value["command"] == "abort" && value["id"] == "ab")
        .await;
    let aborted = frames.last().expect("abort response");
    assert_eq!(aborted["success"], json!(true), "{aborted}");
    assert!(aborted.get("data").is_none(), "{aborted}");
    // The barrier promise: the aborted run settled BEFORE the response, with
    // exactly one `agent_settled{aborted:true}` on the wire.
    let settled_runs: Vec<&serde_json::Value> = frames
        .iter()
        .filter(|value| value["type"] == "agent_settled")
        .collect();
    assert_eq!(
        settled_runs.len(),
        1,
        "exactly one agent_settled precedes the abort response: {frames:?}"
    );
    assert_eq!(settled_runs[0]["aborted"], json!(true), "{frames:?}");

    // The probe's exact shape, inside what used to be the settle window: with
    // the barrier the session is idle, so this is its own run ("started"). A
    // regression parks it in the inbox ("queued") for the next prompt.
    client.send(json!({
        "id": "st",
        "type": "prompt",
        "text": "QUEUED-TEXT",
        "streamingBehavior": "steer"
    }));
    let steer = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "st")
        .await;
    assert_eq!(
        steer["success"],
        json!(true),
        "the steer must be accepted, never rejected: {steer}"
    );
    assert_eq!(
        steer["data"]["disposition"], "started",
        "an idle session runs the steer as its own turn (upstream pi answers \
         \"started\" here): {steer}"
    );
    // It runs to completion with NO further prompt: that is the "nothing is
    // silently dropped when no later prompt arrives" half of the invariant.
    wait_until_entered(&entered, 2).await;
    let steer_frames = client
        .collect_until(|value| value["type"] == "agent_settled")
        .await;
    let steer_settled = steer_frames.last().expect("steer settle");
    assert_eq!(steer_settled["aborted"], json!(false), "{steer_frames:?}");

    // NOW a later plain prompt. It must start its own run and must NOT carry
    // the steer message again.
    client.send(json!({ "id": "p2", "type": "prompt", "text": "second-plain" }));
    let second = client
        .wait_for(|value| value["command"] == "prompt" && value["id"] == "p2")
        .await;
    assert_eq!(second["success"], json!(true), "{second}");
    assert_eq!(second["data"]["disposition"], "started", "{second}");
    wait_until_entered(&entered, 3).await;
    let second_frames = client
        .collect_until(|value| value["type"] == "agent_settled")
        .await;
    let second_settled = second_frames.last().expect("second settle");
    assert_eq!(second_settled["aborted"], json!(false), "{second_frames:?}");
    // The steer's own run settled before this one started, and the aborted
    // run did not settle a second time.
    let aborted_settles = second_frames
        .iter()
        .filter(|value| value["type"] == "agent_settled" && value["aborted"] == json!(true))
        .count();
    assert_eq!(
        aborted_settles, 0,
        "the aborted run settles exactly once: {second_frames:?}"
    );

    let requests = recorded_requests(&requests);
    assert_eq!(
        requests.len(),
        3,
        "one request per turn, nothing dropped or duplicated: {requests:?}"
    );
    assert_eq!(
        requests[0],
        vec!["first".to_owned()],
        "the aborted run's request carries only its own message: {requests:?}"
    );
    assert_eq!(
        requests[1],
        vec!["first".to_owned(), "QUEUED-TEXT".to_owned()],
        "the steer must run as its own turn right after the abort, BEFORE any \
         later prompt — the defect produced \
         [\"first\",\"second-plain\",\"QUEUED-TEXT\"] in one request instead: {requests:?}"
    );
    assert_eq!(
        requests[2],
        vec![
            "first".to_owned(),
            "QUEUED-TEXT".to_owned(),
            "second-plain".to_owned()
        ],
        "the later prompt starts a separate later run and does not re-deliver \
         the steer: {requests:?}"
    );
}

/// PIR-BIN-138: a `user_bash` handler that throws must reach the client.
///
/// Upstream installs `onError` on the extension runtime
/// (`rpc-mode.ts:370-372`) and emits `{type:"extension_error", extensionPath,
/// event, error}`, then answers the request with the handler's message. pir
/// collapsed the failure into a generic `bash command aborted by an extension
/// handler` and emitted no frame, so the client never learned what the
/// extension said.
const THROWING_USER_BASH_EXTENSION: &str = r#"
export default function (pi) {
    pi.on("user_bash", () => { throw new Error("EXT_USER_BASH_EXPLODED"); });
}
"#;

async fn throwing_user_bash_factory(temp: &TempDir) -> SessionFactory {
    let extension_path = temp.0.join("throwing-user-bash.ts");
    std::fs::write(&extension_path, THROWING_USER_BASH_EXTENSION).expect("write extension");
    let handle = ExtensionHandle::start(ExtensionConfig {
        cwd: temp.0.clone(),
        mode: "rpc".to_string(),
        has_ui: false,
        limits: Some(Default::default()),
        ..Default::default()
    })
    .expect("extension runtime should start");
    let loaded = handle
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("extension load should not fail at the transport level");
    assert!(
        loaded.errors.is_empty(),
        "extension load errors: {:?}",
        loaded.errors
    );
    Arc::new(move |session: Option<SessionManager>| {
        let registry = fake_registry(Arc::new(|_index, _context| {
            assistant(vec![text("ok")], StopReason::Stop)
        }));
        Ok(Arc::new(AgentSession::new(AgentSessionConfig {
            performance: Default::default(),
            provider_registry: registry,
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session,
            compaction: None,
            max_turns: 2,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: Some(handle.clone()),
            tool_selection: None,
            phone_child: None,
        })))
    })
}

#[tokio::test]
async fn rpc_reports_a_throwing_user_bash_handler_with_its_own_message() {
    let temp = TempDir::new("throwing-user-bash");
    let factory = throwing_user_bash_factory(&temp).await;
    let (mut client, _server_temp) = rpc_pair_with("throwing-user-bash", factory).await;

    client.send(json!({ "type": "create" }));
    let created = client
        .wait_for(|value| value["command"] == "create" && value["success"] == true)
        .await;
    assert_eq!(created["success"], json!(true), "{created}");

    client.send(json!({ "id": "b1", "type": "bash", "command": "echo SHOULD_NOT_RUN" }));
    // The extension_error frame and the response may arrive in either order on
    // the wire (the frame rides the session-event bridge), so collect both.
    let frames = client
        .collect_until(|value| value["command"] == "bash" && value["id"] == "b1")
        .await;
    let frame = frames
        .iter()
        .find(|value| value["type"] == "extension_error")
        .unwrap_or_else(|| panic!("no extension_error frame: {frames:?}"));
    assert_eq!(frame["event"], json!("user_bash"), "{frame}");
    assert!(
        frame["error"]
            .as_str()
            .unwrap_or_default()
            .contains("EXT_USER_BASH_EXPLODED"),
        "the frame must carry the handler's message: {frame}"
    );
    assert!(
        frame["extensionPath"]
            .as_str()
            .is_some_and(|path| !path.is_empty()),
        "the frame names the extension: {frame}"
    );

    let response = frames
        .iter()
        .find(|value| value["command"] == "bash" && value["id"] == "b1")
        .unwrap_or_else(|| panic!("missing bash response: {frames:?}"));
    assert_eq!(response["success"], json!(false), "{response}");
    assert!(
        response["error"]
            .as_str()
            .unwrap_or_default()
            .contains("EXT_USER_BASH_EXPLODED"),
        "the refusal must quote the handler, not a generic sentence: {response}"
    );
    // The command itself never ran.
    assert!(
        !response.to_string().contains("SHOULD_NOT_RUN"),
        "a refused command must not execute: {response}"
    );
}
