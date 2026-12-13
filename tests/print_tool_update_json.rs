//! `tool_execution_update` wire projection (upstream
//! `ToolExecutionUpdateEvent`): JSON/print hosts and the extension dispatch
//! channel share one projector, so the frame shape is pinned here once.
//!
//! The stdout wiring is pinned END-TO-END below (`--mode json` over a real
//! `bash` call): upstream has exactly one producer for the frame
//! (`emitToolExecutionUpdate` → the agent loop's `emit` sink), and the print
//! host used to have two — the loop's `AgentEvent::ToolExecutionUpdate` AND a
//! second line written by the extension update channel — so every snapshot
//! appeared twice, once with the scheduler identity stamps left inside
//! `partialResult`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pir::agent::tool_execution::tool_update_payload;
use serde_json::{json, Value};

#[test]
fn projection_carries_the_call_identity_and_the_partial_result() {
    let partial = serde_json::json!({
        "content": [{ "type": "text", "text": "building…" }],
        "details": {},
        "isError": false,
        "toolCallId": "call-1",
        "toolName": "bash",
        "args": { "command": "make" }
    });
    let payload = tool_update_payload(&partial);
    assert_eq!(payload["type"], "tool_execution_update");
    assert_eq!(payload["toolCallId"], "call-1");
    assert_eq!(payload["toolName"], "bash");
    assert_eq!(payload["args"], serde_json::json!({ "command": "make" }));
    assert_eq!(
        payload["partialResult"], partial,
        "the tool-level snapshot is passed through verbatim"
    );
    assert!(
        payload.get("parentToolCallId").is_none(),
        "a root call carries no parent id: {payload}"
    );
}

#[test]
fn nested_call_ids_expose_the_parent_prefix() {
    let partial = serde_json::json!({
        "content": [],
        "toolCallId": "parent-call/2",
        "toolName": "grep",
        "args": {}
    });
    let payload = tool_update_payload(&partial);
    assert_eq!(payload["toolCallId"], "parent-call/2");
    assert_eq!(payload["parentToolCallId"], "parent-call");
}

#[test]
fn an_unstamped_partial_still_projects_the_result() {
    // A tool that calls its update sink without the scheduler's identity
    // stamps (defensive path): the frame stays well-formed and carries the
    // snapshot.
    let partial = serde_json::json!({ "content": [] });
    let payload = tool_update_payload(&partial);
    assert_eq!(
        payload,
        serde_json::json!({
            "type": "tool_execution_update",
            "partialResult": { "content": [] }
        })
    );
}

// ---------------------------------------------------------------------------
// End-to-end: one `tool_execution_update` line per snapshot in `--mode json`
// ---------------------------------------------------------------------------

const RUN_TIMEOUT: Duration = Duration::from_secs(120);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-tool-update-{label}-{}-{}",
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

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct MockProvider {
    base_url: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MockProvider {
    /// Answers the first POST with one `bash` tool call (`echo STREAM-ONE`),
    /// every later POST with a stop text. The real bash tool then emits at
    /// least the initial empty snapshot and the final output snapshot through
    /// the loop's update seam.
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock provider");
        listener
            .set_nonblocking(true)
            .expect("mock listener non-blocking");
        let addr = listener.local_addr().expect("mock local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut posts = 0usize;
            while !stopping.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = serve(stream, posts == 0);
                        posts += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{addr}/v1"),
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for MockProvider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn serve(mut stream: TcpStream, answer_with_tool_call: bool) -> Option<Value> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(position) = find_subslice(&buffer, b"\r\n\r\n") {
            break position + 4;
        }
        if buffer.len() > 1 << 20 {
            return None;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(_) => return None,
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    let mut body = buffer[head_end..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => body.extend_from_slice(&chunk[..read]),
            Err(_) => break,
        }
    }
    let is_post = head.starts_with("POST");
    let parsed = if is_post && !body.is_empty() {
        serde_json::from_slice::<Value>(&body).ok()
    } else {
        None
    };
    let response = if is_post {
        sse_response(answer_with_tool_call)
    } else {
        http_response(
            "application/json",
            br#"{"object":"list","data":[{"id":"mock-model","object":"model"}]}"#.to_vec(),
        )
    };
    let _ = stream.write_all(&response);
    let _ = stream.flush();
    parsed
}

fn http_response(content_type: &str, body: Vec<u8>) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncache-control: no-cache\r\n\
         connection: close\r\ncontent-length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(&body);
    response
}

fn chunk(delta: Value, finish_reason: Option<&str>, usage: Option<Value>) -> String {
    let mut payload = json!({
        "id": "mock-tool-update",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "mock-model",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }],
    });
    if let Some(usage) = usage {
        payload["usage"] = usage;
    }
    format!("data: {payload}\n\n")
}

fn sse_response(tool_call: bool) -> Vec<u8> {
    let mut body = String::new();
    if tool_call {
        body.push_str(&chunk(
            json!({ "role": "assistant", "content": "" }),
            None,
            None,
        ));
        body.push_str(&chunk(
            json!({
                "tool_calls": [{
                    "index": 0,
                    "id": "call_update_one",
                    "type": "function",
                    "function": { "name": "bash", "arguments": "{\"command\":\"echo STREAM-ONE\"}" },
                }]
            }),
            None,
            None,
        ));
        body.push_str(&chunk(
            json!({}),
            Some("tool_calls"),
            Some(json!({ "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 })),
        ));
    } else {
        body.push_str(&chunk(
            json!({ "role": "assistant", "content": "" }),
            None,
            None,
        ));
        body.push_str(&chunk(json!({ "content": "DONE" }), None, None));
        body.push_str(&chunk(
            json!({}),
            Some("stop"),
            Some(json!({ "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 })),
        ));
    }
    body.push_str("data: [DONE]\n\n");
    http_response("text/event-stream", body.into_bytes())
}

/// Read the JSONL stdout and return every `tool_execution_update` frame.
fn tool_update_frames(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if !line.starts_with('{') {
                return None;
            }
            let frame: Value = serde_json::from_str(line).ok()?;
            (frame.get("type").and_then(Value::as_str) == Some("tool_execution_update"))
                .then_some(frame)
        })
        .collect()
}

/// `--mode json` must carry ONE `tool_execution_update` line per live
/// snapshot. The print host used to write a second line from its extension
/// update channel on top of the loop's own event, so every snapshot reached
/// stdout twice — and the channel's copy left `toolCallId`/`toolName`/`args`
/// inside `partialResult`, where upstream carries only the tool's raw result.
#[test]
fn json_mode_emits_one_tool_execution_update_per_snapshot() {
    let stdout = run_json_case("json-once");

    let frames = tool_update_frames(&stdout);
    assert!(
        !frames.is_empty(),
        "the run must stream at least one tool_execution_update frame: {stdout}"
    );
    // The identity of a snapshot is (call id, partial CONTENT): the frame's
    // routing stamps are copied onto `partialResult` by the buggy channel, so
    // whole-object equality would miss the duplicate that differs only in
    // those stamps. The content is what the tool actually streamed.
    let mut seen: Vec<(String, String)> = Vec::new();
    for frame in &frames {
        let call_id = frame
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let content = frame
            .get("partialResult")
            .and_then(|partial| partial.get("content"))
            .cloned()
            .unwrap_or(Value::Null)
            .to_string();
        let identity = (call_id, content);
        assert!(
            !seen.contains(&identity),
            "the same tool update was streamed twice: {identity:?}\nall frames: {frames:#?}"
        );
        seen.push(identity);
    }
    // Upstream `partialResult` is the tool's raw snapshot: the scheduler's
    // routing stamps (`toolCallId`/`toolName`/`args`) live on the frame, not
    // inside the result.
    for frame in &frames {
        let partial = frame
            .get("partialResult")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for stamp in ["toolCallId", "toolName", "args"] {
            assert!(
                !partial.contains_key(stamp),
                "partialResult must not carry the scheduler stamp `{stamp}`: {frame}"
            );
        }
    }
}

/// `--mode json` announces the leading system declaration BEFORE the starting
/// user message, mirroring upstream `runAgentLoop`'s `initialMessages =
/// declareToolChanges(...)` (the declaration is inserted ahead of the prompts
/// and announced in that order). The print host used to push the declaration
/// after the starting message, so the stream said `message_start(user)` then
/// `message_start(system)` while the persisted transcript already said
/// `system → user` — a JSON/SDK consumer replaying the stream would open the
/// conversation with a user turn that had no prompt section attached.
#[test]
fn json_mode_announces_the_system_declaration_before_the_user_message() {
    let stdout = run_json_case("json-order");
    let roles: Vec<String> = stdout
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if !line.starts_with('{') {
                return None;
            }
            let frame: Value = serde_json::from_str(line).ok()?;
            (frame.get("type").and_then(Value::as_str) == Some("message_start")).then(|| {
                frame
                    .get("message")
                    .and_then(|message| message.get("role"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            })
        })
        .collect();
    let system = roles
        .iter()
        .position(|role| role == "system")
        .unwrap_or_else(|| {
            panic!("the stream must announce the system declaration: {roles:?}");
        });
    let user = roles
        .iter()
        .position(|role| role == "user")
        .unwrap_or_else(|| panic!("the stream must announce the starting user message: {roles:?}"));
    assert!(
        system < user,
        "the system declaration must be announced before the user message \
         (upstream `declareToolChanges` ordering): {roles:?}"
    );
}

/// Run one `pir print --mode json` against the loopback mock (one `bash`
/// call, then a text reply) and return its stdout.
fn run_json_case(label: &str) -> String {
    let provider = MockProvider::start();
    let root = TempDir::new(label);
    let agent = root.path().join("agent");
    let work = root.path().join("work");
    std::fs::create_dir_all(&agent).expect("create agent dir");
    std::fs::create_dir_all(&work).expect("create work dir");
    let models = json!({
        "providers": {
            "mock": {
                "name": "Mock",
                "baseUrl": provider.base_url.clone(),
                "api": "openai-completions",
                "apiKey": "sk-mock-tool-update-not-a-real-credential",
                "models": [{
                    "id": "mock-model",
                    "name": "Mock Model",
                    "reasoning": false,
                    "input": ["text"],
                    "contextWindow": 128000,
                    "maxTokens": 4096,
                }],
            }
        }
    });
    std::fs::write(agent.join("models.json"), models.to_string()).expect("write models.json");
    std::fs::write(
        agent.join("settings.json"),
        json!({
            "defaultProvider": "mock",
            "defaultModel": "mock-model",
            "defaultThinkingLevel": "off",
        })
        .to_string(),
    )
    .expect("write settings.json");

    let stdout_path = root.path().join("stdout.txt");
    let stderr_path = root.path().join("stderr.txt");
    let stdout_file = std::fs::File::create(&stdout_path).expect("create stdout file");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr file");
    let mut child = Command::new(env!("CARGO_BIN_EXE_pir"))
        .current_dir(&work)
        .env("PIR_AGENT_DIR", &agent)
        .env("PIR_CODING_AGENT_DIR", &agent)
        .env("PI_CODING_AGENT_DIR", &agent)
        .env("HOME", root.path())
        .env("USERPROFILE", root.path())
        .env("PI_OFFLINE", "1")
        .env("PI_SKIP_VERSION_CHECK", "1")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .args([
            "print",
            "--no-session",
            "--no-context-files",
            "--no-skills",
            "--no-prompt-templates",
            "--mode",
            "json",
            "--tools",
            "bash",
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "Run the echo.",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn the pir binary");
    let deadline = Instant::now() + RUN_TIMEOUT;
    let status = loop {
        match child.try_wait().expect("poll the pir child") {
            Some(status) => break Some(status),
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let stdout = std::fs::read_to_string(&stdout_path).unwrap_or_default();
    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    assert_eq!(
        status.and_then(|status| status.code()),
        Some(0),
        "pir print failed; stdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );
    stdout
}
