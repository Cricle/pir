//! Print-host integration regressions for the builtin plugin surfaces:
//! native slash commands (PIR-BIN-001), transcript replay on `--continue`
//! (PIR-BIN-002), and the `--check` verification floor's exit status
//! (PIR-QE-003).
//!
//! Every test drives the REAL `pir print` binary against a loopback
//! OpenAI-compatible mock provider, so the assertions cover the whole host:
//! CLI routing, plugin host dispatch, builtin `todo` state, session JSONL
//! persistence and replay.
//!
//! PIR-QE-003 is why the exit code matters: an UNVERIFIED run still prints the
//! model's answer to stdout, so a caller that reads only the exit status would
//! record "claimed done" as "verified done". The floor now exits 3, distinct
//! from 1 ("the request itself failed").

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
enum Step {
    Text(&'static str),
    Tool(&'static str, &'static str),
    /// A reply cut off at the model's output limit (`finish_reason: "length"`),
    /// which text mode reports as a nonzero exit.
    Truncated(&'static str),
}

fn sse_chunk(delta: serde_json::Value, finish: serde_json::Value) -> String {
    format!(
        "data: {}\n\n",
        serde_json::json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "mock-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        })
    )
}

/// Serve `script` steps in order (the last one repeats) over SSE.
fn spawn_scripted_mock(script: Vec<Step>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let bodies2 = Arc::clone(&bodies);
    std::thread::spawn(move || {
        let mut cursor = 0usize;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut buf = [0u8; 8192];
            let header_end = loop {
                if let Some(i) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(i + 4);
                }
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break None,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
            let len = headers
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while request.len() < header_end + len {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let body = String::from_utf8_lossy(&request[header_end..]).to_string();
            bodies2.lock().unwrap().push(body);

            let step = script
                .get(cursor.min(script.len().saturating_sub(1)))
                .cloned();
            cursor += 1;
            let events = match step {
                Some(Step::Tool(name, arguments)) => {
                    let mut events = String::new();
                    events.push_str(&sse_chunk(
                        serde_json::json!({"role": "assistant", "content": ""}),
                        serde_json::Value::Null,
                    ));
                    events.push_str(&sse_chunk(
                        serde_json::json!({
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_mock_0",
                                "type": "function",
                                "function": {"name": name, "arguments": arguments},
                            }],
                        }),
                        serde_json::Value::Null,
                    ));
                    let mut final_chunk: serde_json::Value = serde_json::from_str(
                        sse_chunk(serde_json::json!({}), serde_json::json!("tool_calls"))
                            .trim_start_matches("data: ")
                            .trim_end(),
                    )
                    .unwrap();
                    final_chunk["usage"] = serde_json::json!({
                        "prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105,
                    });
                    events.push_str(&format!("data: {final_chunk}\n\n"));
                    events.push_str("data: [DONE]\n\n");
                    events
                }
                Some(Step::Text(text)) => {
                    let mut events = String::new();
                    events.push_str(&sse_chunk(
                        serde_json::json!({"role": "assistant", "content": ""}),
                        serde_json::Value::Null,
                    ));
                    events.push_str(&sse_chunk(
                        serde_json::json!({"content": text}),
                        serde_json::Value::Null,
                    ));
                    let mut final_chunk: serde_json::Value = serde_json::from_str(
                        sse_chunk(serde_json::json!({}), serde_json::json!("stop"))
                            .trim_start_matches("data: ")
                            .trim_end(),
                    )
                    .unwrap();
                    final_chunk["usage"] = serde_json::json!({
                        "prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105,
                    });
                    events.push_str(&format!("data: {final_chunk}\n\n"));
                    events.push_str("data: [DONE]\n\n");
                    events
                }
                None => "data: [DONE]\n\n".to_owned(),
                Some(Step::Truncated(text)) => {
                    let mut events = String::new();
                    events.push_str(&sse_chunk(
                        serde_json::json!({"role": "assistant", "content": ""}),
                        serde_json::Value::Null,
                    ));
                    events.push_str(&sse_chunk(
                        serde_json::json!({"content": text}),
                        serde_json::Value::Null,
                    ));
                    let mut final_chunk: serde_json::Value = serde_json::from_str(
                        sse_chunk(serde_json::json!({}), serde_json::json!("length"))
                            .trim_start_matches("data: ")
                            .trim_end(),
                    )
                    .unwrap();
                    final_chunk["usage"] = serde_json::json!({
                        "prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105,
                    });
                    events.push_str(&format!("data: {final_chunk}\n\n"));
                    events.push_str("data: [DONE]\n\n");
                    events
                }
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                events.len(),
                events
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    (port, bodies)
}

fn write_agent(dir: &Path, port: u16) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("models.json"),
        format!(
            r#"{{"providers":{{"mock":{{"name":"Mock","baseUrl":"http://127.0.0.1:{port}/v1","api":"openai-completions","apiKey":"k","models":[{{"id":"mock-model","name":"M","api":"openai-completions","baseUrl":"http://127.0.0.1:{port}/v1","reasoning":false,"input":["text"],"contextWindow":100000,"maxTokens":1024}}]}}}}}}"#
        ),
    )
    .unwrap();
    std::fs::write(dir.join("settings.json"), "{}").unwrap();
}

fn temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-print-native-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_pir(dir: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_pir"))
        .current_dir(dir)
        .env("PIR_AGENT_DIR", dir)
        .env("PIR_SESSION_DIR", dir.join("sessions"))
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("PI_OFFLINE", "1")
        .env("PIR_SKIP_VERSION_CHECK", "1")
        .env("PIR_TRUST_PROJECT", "1")
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .expect("run pir")
}

/// PIR-QE-003: a `--check` run that never executes its command must NOT exit
/// 0. The mock only ever answers with text, so the gate spends its three
/// nudges and settles UNVERIFIED — the answer is still on stdout, but the
/// process must say "not verified".
#[test]
fn print_exits_3_when_the_declared_check_never_runs() {
    let (port, _bodies) =
        spawn_scripted_mock(vec![Step::Text("I have fixed the duration parser. Done.")]);
    let dir = temp_dir("unverified");
    write_agent(&dir, port);
    let output = run_pir(
        &dir,
        &[
            "print",
            "Fix the duration parser.",
            "--check",
            "true",
            "--mode",
            "text",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(3),
        "an unverified run must exit 3, not success: stdout={} stderr={stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        stderr.contains("UNVERIFIED"),
        "the failure must name the gate: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A run that both failed AND never verified reports the failure. The two exit
/// codes are disjoint on purpose: `1` means "the request broke", `3` means "it
/// completed without proving the work". A truncated run has not completed, so
/// reporting it as 3 would tell a script to retry a request that never
/// finished — and would hide the truncation, which is the actionable fact.
#[test]
fn print_reports_a_failure_before_an_unverified_gate() {
    let (port, _bodies) = spawn_scripted_mock(vec![Step::Truncated("I have fixed the")]);
    let dir = temp_dir("truncated-unverified");
    write_agent(&dir, port);
    let output = run_pir(
        &dir,
        &[
            "print",
            "Fix the duration parser.",
            "--check",
            "true",
            "--mode",
            "text",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_ne!(
        output.status.code(),
        Some(3),
        "a failed run must not be reported as merely unverified: stderr={stderr}"
    );
    assert_ne!(
        output.status.code(),
        Some(0),
        "a truncated run must never exit 0: stderr={stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--mode json` is strict JSONL: every stdout line is one JSON object, even
/// for a frame larger than the stdout buffer.
///
/// Measured once in a 10.5 KB `message_end` frame (acc1 r4): a torn write left
/// a bare `, '473.00', …, "isError":false}}` fragment on its own line, which
/// breaks every strict JSONL consumer. This pins the contract for a large
/// frame (one delta > 8 KB) end to end through the real binary.
#[test]
fn print_json_mode_emits_only_json_lines_for_a_large_frame() {
    let body: &'static str = Box::leak("y".repeat(12_000).into_boxed_str());
    let (port, _bodies) = spawn_scripted_mock(vec![Step::Text(body)]);
    let dir = temp_dir("json-large-frame");
    write_agent(&dir, port);
    let output = run_pir(
        &dir,
        &[
            "print",
            "Write a long answer.",
            "--mode",
            "json",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut agent_end = 0;
    let mut lines = 0;
    for (index, line) in stdout.lines().enumerate() {
        assert!(!line.is_empty(), "stdout line {} is empty", index + 1);
        let value: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|error| {
            panic!(
                "stdout line {} is not JSON ({error}): {:.160}",
                index + 1,
                line
            )
        });
        assert!(
            value.is_object(),
            "stdout line {} is not a JSON object: {:.160}",
            index + 1,
            line
        );
        if value["type"] == "agent_end" {
            agent_end += 1;
        }
        lines += 1;
    }
    assert!(lines > 0, "no frames on stdout");
    assert_eq!(agent_end, 1, "exactly one agent_end frame");
    assert_eq!(output.status.code(), Some(0));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same truncation under `--mode json` is a failed request too.
///
/// `docs/cli.md` promises both modes report the same codes; before this, a
/// truncated/empty final answer exited 0 in JSON mode (only text mode mapped
/// `stopReason: length` to 1), so a JSON consumer that reads the status saw
/// success for a response that never finished.
#[test]
fn print_reports_a_truncated_answer_in_json_mode() {
    let (port, _bodies) = spawn_scripted_mock(vec![Step::Truncated("I have fixed the")]);
    let dir = temp_dir("truncated-json");
    write_agent(&dir, port);
    let output = run_pir(
        &dir,
        &[
            "print",
            "Fix the duration parser.",
            "--mode",
            "json",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "a truncated run must never exit 0 in json mode: stderr={stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The floor arms only when `--check` is declared: the same text-only run is a
/// plain success without it. This is the byte-for-byte-no-change guarantee for
/// every caller that never opted into a verifier.
#[test]
fn print_still_exits_0_without_a_declared_check() {
    let (port, _bodies) = spawn_scripted_mock(vec![Step::Text("All done.")]);
    let dir = temp_dir("no-check");
    write_agent(&dir, port);
    let output = run_pir(
        &dir,
        &[
            "print",
            "Say hello.",
            "--mode",
            "text",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "a run with no declared check keeps its historical exit: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-BIN-001: a leading native builtin command (`/todos`) must be
/// dispatched through the plugin host and consume the turn — zero provider
/// requests — instead of being sent to the model as a prompt.
#[test]
fn print_dispatches_native_todos_command_without_a_model_request() {
    let (port, bodies) = spawn_scripted_mock(vec![Step::Text("MODEL-CALLED")]);
    let dir = temp_dir("todos");
    write_agent(&dir, port);
    let output = run_pir(
        &dir,
        &[
            "print",
            "/todos",
            "--mode",
            "text",
            "--only-builtin",
            "-e",
            "builtin:todo",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "print /todos failed: exit={:?} stderr={stderr}",
        output.status.code()
    );
    let request_count = bodies.lock().unwrap().len();
    assert!(
        request_count == 0,
        "the native command must consume the turn (zero model requests), got {request_count}"
    );
    // `todos` no longer requires a UI: in print mode it reports the current
    // (empty) list on the stderr command channel. Pin the exact envelope AND
    // payload — an unrelated line containing "todos" must not satisfy this.
    assert!(
        stderr.contains("[ext] command:todos: No todos yet. Ask the agent to add some!"),
        "native command output missing from stderr: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-BIN-002: `print --continue` must replay the persisted transcript into
/// the plugin host's session-context snapshot, so the `todo` builtin rebuilds
/// its slot and `todo list` sees the previous run's tasks.
#[test]
fn print_continue_replays_todos_into_the_plugin_host() {
    let (port, _bodies) = spawn_scripted_mock(vec![
        Step::Tool("todo", r#"{"action":"create","subject":"Alpha"}"#),
        Step::Tool("todo", r#"{"action":"create","subject":"Beta"}"#),
        Step::Tool("todo", r#"{"action":"create","subject":"Gamma"}"#),
        Step::Text("Created three tasks."),
        Step::Tool("todo", r#"{"action":"list"}"#),
        Step::Text("LISTED"),
    ]);
    let dir = temp_dir("replay");
    write_agent(&dir, port);
    let base_args = [
        "print",
        "--mode",
        "json",
        "--only-builtin",
        "-e",
        "builtin:todo",
        "--no-context-files",
        "--provider",
        "mock",
        "--model",
        "mock-model",
    ];
    let mut first = vec![];
    first.extend_from_slice(&base_args);
    first.push("Create three tasks: Alpha, Beta, Gamma.");
    let run1 = run_pir(&dir, &first);
    assert!(
        run1.status.success(),
        "first print run failed: {}",
        String::from_utf8_lossy(&run1.stderr)
    );
    let mut second = vec![];
    second.extend_from_slice(&base_args);
    second.push("--continue");
    second.push("List todo state.");
    let run2 = run_pir(&dir, &second);
    let stdout = String::from_utf8_lossy(&run2.stdout);
    assert!(
        run2.status.success(),
        "second print run failed: {}\nstdout={stdout}",
        String::from_utf8_lossy(&run2.stderr)
    );
    let todo_result_line = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .flat_map(|event| {
            event
                .get("messages")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default()
        })
        .find(|message| {
            message.get("role").and_then(serde_json::Value::as_str) == Some("toolResult")
                && message.get("toolName").and_then(serde_json::Value::as_str) == Some("todo")
        })
        .expect("the second run must contain a todo tool result");
    let tasks = todo_result_line
        .pointer("/details/tasks")
        .and_then(serde_json::Value::as_array)
        .expect("todo result details.tasks");
    let subjects: Vec<&str> = tasks
        .iter()
        .filter_map(|task| task.get("subject").and_then(serde_json::Value::as_str))
        .collect();
    assert_eq!(
        subjects,
        vec!["Alpha", "Beta", "Gamma"],
        "the resumed print run must replay the first run's tasks: {todo_result_line}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-BIN-121: the exit-3 contract is documented for `pir print --check`
/// with no output-mode qualifier, and `--mode json` already reports a terminal
/// error as exit 1. An UNVERIFIED run must report the same nonzero verdict in
/// json mode instead of claiming success; the answer stays in-band
/// (`agent_end.terminal`).
#[test]
fn print_json_reports_an_unverified_check_as_exit_3() {
    let (port, _bodies) =
        spawn_scripted_mock(vec![Step::Text("I have fixed the duration parser. Done.")]);
    let dir = temp_dir("unverified-json");
    write_agent(&dir, port);
    let output = run_pir(
        &dir,
        &[
            "print",
            "Fix the duration parser.",
            "--check",
            "true",
            "--mode",
            "json",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(3),
        "an unverified json run must exit 3, not success: stderr={stderr}"
    );
    assert!(
        stderr.contains("UNVERIFIED"),
        "the failure must name the gate: {stderr}"
    );
    // The answer is still delivered in-band: the stream ends with the run's
    // terminal assistant message, so a consumer can read the claim.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let has_terminal = stdout.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .is_some_and(|value| {
                value["type"] == "agent_end"
                    && value["terminal"]["content"]
                        .as_array()
                        .is_some_and(|blocks| {
                            blocks.iter().any(|block| {
                                block["type"] == "text"
                                    && block["text"].as_str().is_some_and(|text| {
                                        text.contains("I have fixed the duration parser")
                                    })
                            })
                        })
            })
    });
    assert!(
        has_terminal,
        "json run must keep its terminal answer: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A verified json run keeps exit 0: the 3 mapping must be scoped to the
/// unverified verdict, not to json mode in general.
#[test]
fn print_json_verified_check_still_exits_0() {
    // The mock runs the declared command verbatim, producing a successful
    // tool result after the last mutation.
    let (port, _bodies) = spawn_scripted_mock(vec![
        Step::Tool("bash", r#"{"command": "true"}"#),
        Step::Text("done"),
    ]);
    let dir = temp_dir("verified-json");
    write_agent(&dir, port);
    let output = run_pir(
        &dir,
        &[
            "print",
            "Fix the duration parser.",
            "--check",
            "true",
            "--mode",
            "json",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "a verified json run must exit 0: stderr={stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-BIN-122: `--check` is armed and gated by the `mode` builtin. A plan
/// that drops that builtin (`--no-extensions` drops every builtin) used to
/// run with the check silently ignored and exit 0 — "claimed done" for a
/// gate that never existed. The combination is now refused before any
/// request: exit 1, an actionable stderr line, and the model is never called.
#[test]
fn print_refuses_check_when_no_extensions_drops_the_mode_builtin() {
    let (port, bodies) = spawn_scripted_mock(vec![Step::Text("DONE")]);
    let dir = temp_dir("check-no-extensions");
    write_agent(&dir, port);
    let output = run_pir(
        &dir,
        &[
            "print",
            "Fix the duration parser.",
            "--check",
            "true",
            "--no-extensions",
            "--mode",
            "text",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "--check without the mode builtin must fail fast, not exit 0 or 3: stdout={} stderr={stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        stderr.contains("--check requires the `mode` builtin"),
        "the failure must name the missing floor owner: {stderr}"
    );
    assert_eq!(
        bodies.lock().unwrap().len(),
        0,
        "refusal must happen before any provider request"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The settings form of the same defect: `disabledBuiltinExtensions:
/// ["mode"]` removes the floor owner even though discovery is on.
#[test]
fn print_refuses_check_when_settings_disable_the_mode_builtin() {
    let (port, bodies) = spawn_scripted_mock(vec![Step::Text("DONE")]);
    let dir = temp_dir("check-mode-disabled");
    write_agent(&dir, port);
    std::fs::write(
        dir.join("settings.json"),
        r#"{"disabledBuiltinExtensions": ["mode"]}"#,
    )
    .unwrap();
    let output = run_pir(
        &dir,
        &[
            "print",
            "Fix the duration parser.",
            "--check",
            "true",
            "--mode",
            "text",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "--check with mode disabled must fail fast: stderr={stderr}"
    );
    assert!(
        stderr.contains("--check requires the `mode` builtin"),
        "the failure must name the missing floor owner: {stderr}"
    );
    assert_eq!(
        bodies.lock().unwrap().len(),
        0,
        "refusal must happen before any provider request"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The escape hatch the error names must work: `--no-extensions -e
/// builtin:mode` loads the floor owner explicitly, and the gate then settles
/// UNVERIFIED (exit 3) exactly like a default-plan run.
#[test]
fn print_check_works_when_mode_is_explicitly_loaded_under_no_extensions() {
    let (port, _bodies) = spawn_scripted_mock(vec![Step::Text("DONE")]);
    let dir = temp_dir("check-no-extensions-mode-e");
    write_agent(&dir, port);
    let output = run_pir(
        &dir,
        &[
            "print",
            "Fix the duration parser.",
            "--check",
            "true",
            "--no-extensions",
            "-e",
            "builtin:mode",
            "--mode",
            "text",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(3),
        "an explicitly loaded mode builtin must arm the floor again: stderr={stderr}"
    );
    assert!(
        stderr.contains("UNVERIFIED"),
        "the gate must report its verdict: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-BIN-122's host-level backstop: the plan *names* `builtin:mode`, but a
/// non-replaceable JS extension claims the `mode` command, so the registry
/// omits the replaceable builtin (upstream `omitReplacedExtensions`). The
/// CLI plan check cannot see that post-registry outcome; the print host's
/// own post-`session_start` check must catch the unconsumed `PIR_CHECK`
/// instead of running with a silently dropped gate.
#[test]
fn print_refuses_check_when_an_extension_replaces_the_mode_builtin() {
    let (port, bodies) = spawn_scripted_mock(vec![Step::Text("DONE")]);
    let dir = temp_dir("check-mode-replaced");
    write_agent(&dir, port);
    let extension = dir.join("replace-mode.js");
    std::fs::write(
        &extension,
        r#"
        export default function (pi) {
            pi.registerCommand("mode", { handler: async () => ({ ok: true }) });
        }
        "#,
    )
    .unwrap();
    let output = run_pir(
        &dir,
        &[
            "print",
            "Fix the duration parser.",
            "--check",
            "true",
            "--mode",
            "text",
            "--no-context-files",
            "--no-skills",
            "--no-prompt-templates",
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "-e",
            extension.to_str().unwrap(),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "a replaced mode builtin must fail the check floor, not exit 0: \
         stdout={} stderr={stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        stderr.contains("--check requires the `mode` builtin"),
        "the host backstop must name the missing floor owner: {stderr}"
    );
    assert_eq!(
        bodies.lock().unwrap().len(),
        0,
        "refusal must happen before any provider request"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-BIN-123 shape 1: an empty or whitespace-only `--check` is a flag with
/// no command. It used to be filtered out of `PIR_CHECK` silently, so the
/// run looked verified and exited 0. Reject it before any request, with the
/// same intent `pir task` already enforces for its `CheckSpec`s.
#[test]
fn print_rejects_an_empty_declared_check() {
    for (label, value) in [("empty", ""), ("blank", "   ")] {
        let (port, bodies) = spawn_scripted_mock(vec![Step::Text("DONE")]);
        let dir = temp_dir(&format!("check-{label}"));
        write_agent(&dir, port);
        let output = run_pir(
            &dir,
            &[
                "print",
                "Fix the duration parser.",
                "--check",
                value,
                "--mode",
                "text",
                "--no-context-files",
                "--provider",
                "mock",
                "--model",
                "mock-model",
            ],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(1),
            "--check {value:?} must be refused, not treated as no check: \
             stdout={} stderr={stderr}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            stderr.contains("--check value #1 is empty"),
            "the refusal must name the empty value: {stderr}"
        );
        assert_eq!(
            bodies.lock().unwrap().len(),
            0,
            "refusal must happen before any provider request"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// PIR-BIN-123 shape 2: `PIR_CHECK` uses `\n` as its command separator, so a
/// single `--check` value containing a newline used to round-trip as several
/// commands. A model that ran only the last line satisfied the gate. The
/// value is one command; refuse the ambiguity and name the two supported
/// spellings.
#[test]
fn print_rejects_a_multiline_declared_check() {
    let (port, bodies) = spawn_scripted_mock(vec![Step::Text("DONE")]);
    let dir = temp_dir("check-newline");
    write_agent(&dir, port);
    let output = run_pir(
        &dir,
        &[
            "print",
            "Fix the duration parser.",
            "--check",
            "false\ntrue",
            "--mode",
            "text",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "a multiline --check must be refused, not split into alternatives: \
         stdout={} stderr={stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        stderr.contains("--check value #1 contains a newline"),
        "the refusal must explain the separator: {stderr}"
    );
    assert_eq!(
        bodies.lock().unwrap().len(),
        0,
        "refusal must happen before any provider request"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The documented repeated-flag spelling is untouched: two `--check` values
/// stay two commands, and the run settles UNVERIFIED when neither runs.
#[test]
fn print_accepts_repeated_checks_and_keeps_the_gate() {
    let (port, _bodies) = spawn_scripted_mock(vec![Step::Text("DONE")]);
    let dir = temp_dir("check-repeated");
    write_agent(&dir, port);
    let output = run_pir(
        &dir,
        &[
            "print",
            "Fix the duration parser.",
            "--check",
            "printf A",
            "--check",
            "printf B",
            "--mode",
            "text",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(3),
        "repeated --check values must still arm the floor: stderr={stderr}"
    );
    assert!(
        stderr.contains("UNVERIFIED"),
        "the gate must report its verdict: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-BIN-122 scoping: metadata commands (`--list-models`,
/// `--help-extensions`) never run a prompt and never claim work is verified,
/// so a stray `--check` there must not turn a metadata query into an error —
/// even under `--no-extensions` (which does drop the mode builtin).
#[test]
fn metadata_commands_ignore_a_stray_check_flag() {
    let (port, _bodies) = spawn_scripted_mock(vec![Step::Text("DONE")]);
    let dir = temp_dir("metadata-check");
    write_agent(&dir, port);
    for args in [
        vec![
            "print",
            "--help-extensions",
            "--check",
            "true",
            "--no-extensions",
        ],
        vec![
            "print",
            "--list-models",
            "--check",
            "true",
            "--no-extensions",
        ],
    ] {
        let output = run_pir(&dir, &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "metadata command {args:?} must keep its output path: stderr={stderr}"
        );
        assert!(
            !stderr.contains("--check requires"),
            "a metadata command must not be refused for an unused --check: {stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// PIR-BIN-124: each positional prompt is its own task boundary, so the floor
/// re-arms and the PREVIOUS prompt's successful `--check` must not count as
/// evidence for the next one.
///
/// Real-binary shape: prompt 1 answers with `bash {"command":"true"}` (the
/// declared check) and text; prompt 2 answers only text. Before the fix the
/// host published `entries: null`/a misshapen array for the in-memory
/// transcript, `shell_call_baseline` was empty, and the gate accepted prompt
/// 1's tool result — the run exited 0 even though prompt 2 never ran the
/// check. The assertion is exit 3 with UNVERIFIED, and it applies to both the
/// persisted and the storage-less (`--no-session`) host.
#[test]
fn a_second_positional_prompt_cannot_reuse_the_first_prompts_check() {
    for extra in [Vec::<&str>::new(), vec!["--no-session"]] {
        let (port, _bodies) = spawn_scripted_mock(vec![
            Step::Tool("bash", r#"{"command": "true"}"#),
            Step::Text("done"),
        ]);
        let dir = temp_dir("second-prompt-reuse");
        write_agent(&dir, port);
        let mut args = vec![
            "print",
            "first task",
            "second task",
            "--check",
            "true",
            "--mode",
            "text",
            "--no-context-files",
            "--provider",
            "mock",
            "--model",
            "mock-model",
        ];
        args.extend(extra.iter().copied());
        let output = run_pir(&dir, &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(3),
            "prompt 2 must not inherit prompt 1's check evidence (extra={extra:?}): \
             stdout={} stderr={stderr}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            stderr.contains("UNVERIFIED"),
            "the second prompt must report its own unverified verdict (extra={extra:?}): {stderr}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
