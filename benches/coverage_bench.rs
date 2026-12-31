//! Breadth coverage benches: one measured path per DISTINCT product area.
//!
//! `main_path_bench.rs` covers the SDK turn, the tool loop, TUI streaming and
//! the RPC wire. This file adds the other areas a user drives, each through a
//! public API and a hermetic fixture (temp dirs under `std::env::temp_dir`,
//! in-process grep engine / extension runtime, no network, no model):
//!
//! | area | bench id |
//! | --- | --- |
//! | session store (resume + branch/projection) | `session_resume_projection`, `session_resume_open_300`, `session_projection_build_300`, `session_branch_path_300` |
//! | compaction trigger/estimate | `compaction_estimate`, `compaction_estimate_tokens` |
//! | native grep tool | `grep_native_search` |
//! | extension tool bridge (Rust → QuickJS) | `extension_tool_bridge_call` |
//! | server service-update fanout | `server_fanout_turn` |
//! | print host event shaping (json vs plain) | `print_plain_vs_json/json_line`, `print_plain_vs_json/plain_text` |
//! | session HTML export | `export_html_session` |
//!
//! Dropped on purpose: `sed_native_edit`. The native sed subset lives in
//! `pir::native_cli::sed::run` as `pub(crate)`; its only public entry point
//! `pir::native_cli::run_sed` ends the process (`fallback::exit_with` →
//! `std::process::exit`) and writes to real stdout, so it cannot be measured
//! in-process without editing `src/`.
//!
//! Fixtures are deliberately small (300 session entries, 24 grep files,
//! 240 ~1 KiB compaction messages) so the whole binary stays inside the
//! short-run envelope (`--sample-size 10 --warm-up-time 1
//! --measurement-time 2`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use pir::agent::agent_loop::AgentEvent;
use pir::agent::tool_execution::{AgentTool, ToolContext};
use pir::ai::types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Context, Message, Model, ModelCost,
    ModelCostRates, StopReason, TextContent, Tool, Usage, UserMessage, UserRole,
};
use pir::coding_agent::export_html::export_session_to_html;
use pir::coding_agent::json::to_json_event_line;
use pir::coding_agent::tools::GrepTool;
use pir::compaction::{estimate_request_context_tokens, should_compact, CompactionConfig};
use pir::protocol::{
    encode_cbor, encode_server_envelope, CborOptions, FrameOptions, ServerEnvelope,
    ServiceUpdateFrame,
};
use pir::session_manager::SessionManager;
use serde_json::json;

/// Session fixture size: 300 entries (<= the 300-entry budget).
const SESSION_ENTRIES: usize = 300;
/// Small session used by the HTML export bench (one entry every ~2 lines).
const EXPORT_ENTRIES: usize = 60;
/// Compaction fixture: messages of ~1 KiB each.
const COMPACTION_MESSAGES: usize = 240;
/// One delta per streamed token of the print bench's turn.
const TURN_DELTAS: usize = 64;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// A removed-on-drop temp directory. Same shape as `benchmark.rs`'s
/// `BenchFixture` (kept local: bench binaries are separate crates).
struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pir-coverage-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create coverage fixture directory");
        Self { dir }
    }

    fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.file(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture subdirectory");
        }
        std::fs::write(&path, contents).expect("write coverage fixture file");
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn bench_model() -> Model {
    Model {
        id: "bench-model".into(),
        name: "Bench model".into(),
        api: "bench-api".into(),
        provider: "bench".into(),
        base_url: "http://127.0.0.1:1".into(),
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
        context_window: 32_768,
        max_tokens: 4_096,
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

fn text_block(text: impl Into<String>) -> ContentBlock {
    ContentBlock::Text(TextContent {
        text: text.into(),
        text_signature: None,
    })
}

fn user_message(text: impl Into<String>, timestamp: u64) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: vec![text_block(text)],
        tools_added: None,
        tools_removed: None,
        sections: None,
        timestamp,
    })
}

fn assistant_message(text: impl Into<String>) -> Message {
    Message::Assistant(AssistantMessage {
        api: "bench-api".into(),
        provider: "bench".into(),
        model: "bench-model".into(),
        content: vec![text_block(text)],
        stop_reason: StopReason::Stop,
        usage: Usage {
            input: 10,
            output: 5,
            total_tokens: 15,
            ..Usage::default()
        },
        ..AssistantMessage::default()
    })
}

/// Build a REAL session JSONL through `SessionManager` (header + 150 user /
/// 150 assistant entries on one linear branch), then drop the manager so each
/// measured `open` is a cold file read. Returns the session file path.
fn build_session_fixture(fixture: &Fixture, entries: usize) -> PathBuf {
    let mut manager = SessionManager::create_with_id(".", fixture.dir(), "coverage-session")
        .expect("create coverage session");
    for index in 0..entries {
        let message = if index % 2 == 0 {
            user_message(
                format!(
                    "coverage user message {index:03}: the quick brown fox jumps over the lazy dog"
                ),
                index as u64,
            )
        } else {
            assistant_message(format!(
                "coverage assistant reply {index:03}: {}",
                "lorem ipsum dolor sit amet ".repeat(8)
            ))
        };
        manager
            .append_message(message)
            .expect("append coverage session message");
    }
    let path = manager.path().to_path_buf();
    assert!(
        path.is_file(),
        "coverage session file must exist after appends"
    );
    drop(manager);
    path
}

// ---------------------------------------------------------------------------
// 1. Session store: resume (open) + branch path / projection build
// ---------------------------------------------------------------------------

/// `SessionManager::open` on a 300-entry JSONL is the resume path: read the
/// file, split lines, parse every entry, rebuild the leaf/parent index and the
/// entry positions. The measured end-to-end id adds the two projections every
/// resumed turn builds: `build_session_projection` (the model-visible message
/// aggregate) and `projected_branch_path` (the leaf chain).
fn session_resume_projection(c: &mut Criterion) {
    let fixture = Fixture::new("session");
    let path = build_session_fixture(&fixture, SESSION_ENTRIES);
    let bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    assert!(
        bytes > 0 && bytes <= 1_048_576,
        "session fixture must stay under 1 MiB, got {bytes} B"
    );

    // Fail loudly at setup rather than benching a broken fixture.
    let probe = SessionManager::open(&path).expect("coverage session opens");
    assert_eq!(
        probe.entries().len(),
        SESSION_ENTRIES,
        "fixture must reopen with every entry"
    );
    let projection = probe.build_session_projection().expect("fixture projects");
    assert!(
        !projection.messages.is_empty(),
        "fixture projection must carry messages"
    );
    let branch = probe.projected_branch_path(None);
    assert_eq!(
        branch.len(),
        SESSION_ENTRIES,
        "linear fixture branch is the whole session"
    );
    drop(probe);

    c.bench_function("session_resume_projection", |b| {
        b.iter(|| {
            let manager =
                SessionManager::open(black_box(&path)).expect("open coverage session fixture");
            let projection = manager
                .build_session_projection()
                .expect("project coverage session");
            let branch = manager.projected_branch_path(None);
            black_box((projection.messages.len(), branch.len()))
        })
    });

    c.bench_function("session_resume_open_300", |b| {
        b.iter(|| black_box(SessionManager::open(black_box(&path)).expect("open session")))
    });

    let manager = SessionManager::open(&path).expect("open session for projection benches");
    c.bench_function("session_projection_build_300", |b| {
        b.iter(|| {
            black_box(
                manager
                    .build_session_projection()
                    .expect("build projection"),
            )
        })
    });
    c.bench_function("session_branch_path_300", |b| {
        b.iter(|| black_box(manager.projected_branch_path(black_box(None)).len()))
    });
}

// ---------------------------------------------------------------------------
// 2. Compaction trigger / estimate
// ---------------------------------------------------------------------------

/// A request-sized context: 240 ~1 KiB messages (240 KiB), a 12 KiB system
/// prompt and 8 tool declarations, which is what the loop estimates before
/// every turn and what the compaction trigger reads.
fn large_compaction_context() -> Context {
    let mut messages = Vec::with_capacity(COMPACTION_MESSAGES);
    for index in 0..COMPACTION_MESSAGES {
        let body = format!(
            "message {index:03}: the quick brown fox jumps over the lazy dog. {}",
            "context payload line.\n".repeat(42)
        );
        messages.push(if index % 2 == 0 {
            user_message(body, index as u64)
        } else {
            assistant_message(body)
        });
    }
    let tools = (0..8)
        .map(|index| Tool {
            name: format!("bench_tool_{index}"),
            description: format!(
                "Bench tool {index}: {}",
                "accepts a JSON object and returns text. ".repeat(20)
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Target path for the tool" },
                    "content": { "type": "string", "description": "Payload to apply" },
                },
                "required": ["path"],
            }),
            constrained_sampling: None,
        })
        .collect();
    Context {
        system_prompt: Some(format!(
            "You are a bench agent.\n{}",
            "System prompt rule.\n".repeat(600)
        )),
        messages,
        tools: Some(tools),
    }
}

/// `should_compact` is the trigger the agent loop calls: the FULL request
/// estimate under pi's compaction weight plus the `context_window -
/// reserve_tokens` threshold.
fn compaction_estimate(c: &mut Criterion) {
    let context = large_compaction_context();
    let model = bench_model();
    let config = CompactionConfig::default();
    assert!(
        should_compact(&context, &model, &config),
        "compaction fixture must be over the trigger threshold"
    );
    c.bench_function("compaction_estimate", |b| {
        b.iter(|| {
            black_box(should_compact(
                black_box(&context),
                &model,
                black_box(&config),
            ))
        })
    });
    c.bench_function("compaction_estimate_tokens", |b| {
        b.iter(|| black_box(estimate_request_context_tokens(black_box(&context)).tokens))
    });
}

// ---------------------------------------------------------------------------
// 3. Native grep tool
// ---------------------------------------------------------------------------

/// The `grep` tool over a small fixture tree (24 files × 40 lines, one match
/// every 10 lines): registry-level dispatch, workspace path resolution,
/// directory metadata, the in-process ripgrep walk (24 files) and the capped
/// result rendering.
fn grep_native_search(c: &mut Criterion) {
    let fixture = Fixture::new("grep");
    for file in 0..24 {
        let mut body = String::new();
        for line in 0..40 {
            if line % 10 == 0 {
                body.push_str(&format!(
                    "line {line:03} in file {file:02}: needle for the coverage bench\n"
                ));
            } else {
                body.push_str(&format!(
                    "line {line:03} in file {file:02}: filler text without a hit\n"
                ));
            }
        }
        fixture.write(&format!("src/file_{file:02}.txt"), &body);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("grep bench runtime");
    let tool = GrepTool::new();
    let context = ToolContext::new(fixture.dir());
    let arguments = json!({ "pattern": "needle", "path": "." });
    let probe = runtime.block_on(tool.run(&arguments, &context));
    assert!(
        !probe.is_error,
        "grep bench probe failed: {}",
        probe.content
    );
    assert!(
        probe.content.contains("needle"),
        "grep bench probe must match the fixture: {}",
        probe.content
    );
    c.bench_function("grep_native_search", |b| {
        b.iter(|| black_box(runtime.block_on(tool.run(black_box(&arguments), &context))))
    });
}

// ---------------------------------------------------------------------------
// 4. Extension tool bridge (Rust -> QuickJS)
// ---------------------------------------------------------------------------

/// Inline JS extension: one echo tool registered at factory time whose
/// `execute` returns a single text block. Same fixture as
/// `benchmark.rs`'s `extension_tool_bridge_fixed_run`, re-measured here so
/// the product area appears in the coverage suite.
const BRIDGE_TOOL_TS: &str = r#"
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

export default function benchBridgeExtension(pi: ExtensionAPI) {
    pi.registerTool({
        name: "bench_bridge_echo",
        label: "Bench Bridge Echo",
        description: "Fixed-cost probe: echoes one string across the QuickJS bridge.",
        parameters: {
            type: "object",
            properties: { message: { type: "string", description: "Message to echo" } },
            required: ["message"],
        },
        async execute(_toolCallId, params) {
            return { content: [{ type: "text", text: `[bench] ${params.message}` }] };
        },
    });
}
"#;

/// One round trip across the Rust → QuickJS tool bridge:
/// `ExtensionRuntime::call_tool` serializes the params, invokes
/// `__pir_callTool` (schema check + JS `execute`), serializes the result and
/// parses it back into the Rust `ToolResult`. Runtime construction, transpile
/// and load are setup (untimed, once). A setup failure skips the bench with a
/// printed note instead of aborting the binary.
fn extension_tool_bridge_call(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("extension bench runtime");
    let fixture = Fixture::new("ext-bridge");
    let skip = |error: &dyn std::fmt::Display| {
        eprintln!("[bench] skipping extension_tool_bridge_call: {error}");
    };
    let Some(js_runtime) = runtime.block_on(async {
        let extension =
            match pir::extensions::ExtensionRuntime::new(pir::extensions::ExtensionConfig {
                cwd: fixture.dir().to_path_buf(),
                mode: "headless".to_string(),
                has_ui: false,
                model: Some("bench".to_string()),
                session_id: Some("bench-session".to_string()),
                system_prompt: "bench".to_string(),
                is_idle: true,
                // `None`: the runtime resolves the limits from the global
                // settings + `PI_EXT_*` env, like every host construction path.
                limits: None,
                // A benchmark harness must never exit the process through the
                // raw host bridge.
                allow_process_exit: false,
                agent_dir: None,
            })
            .await
            {
                Ok(extension) => extension,
                Err(error) => {
                    skip(&format!("extension runtime construction failed: {error}"));
                    return None;
                }
            };
        if let Err(error) = extension.seed_module("pir-ext:bench-bridge.ts", BRIDGE_TOOL_TS) {
            skip(&format!("seed failed: {error}"));
            return None;
        }
        if let Err(error) = extension.seeded_load("pir-ext:bench-bridge.ts").await {
            skip(&format!("load failed: {error}"));
            return None;
        }
        Some(extension)
    }) else {
        return;
    };
    let arguments = json!({ "message": "bench" });
    let probe = match runtime.block_on(js_runtime.call_tool(
        "bench_bridge_echo",
        "bench-call-1",
        &arguments,
    )) {
        Ok(result) => result,
        Err(error) => {
            skip(&format!("probe call failed: {error}"));
            return;
        }
    };
    assert_eq!(
        probe.content.first().map(|item| item.text.as_str()),
        Some("[bench] bench")
    );
    c.bench_function("extension_tool_bridge_call", |b| {
        b.iter(|| {
            let result = runtime
                .block_on(js_runtime.call_tool(
                    black_box("bench_bridge_echo"),
                    black_box("bench-call-1"),
                    black_box(&arguments),
                ))
                .expect("bridge tool call");
            black_box(result.content.len())
        })
    });
}

// ---------------------------------------------------------------------------
// 5. Server service-update fanout
// ---------------------------------------------------------------------------

/// One turn-shaped service update broadcast to 8 subscribers, through the
/// public protocol encoder: the broadcast body is CBOR-encoded ONCE (the live
/// forwarder's shared-body shape), then each subscriber gets its own
/// `ServiceUpdateFrame` envelope (the API carries an owned `Value`, so the
/// per-subscriber clone is unavoidable) and a full `encode_server_envelope`.
/// The update carries an 8 KiB payload, the shape of a turn state push.
fn server_fanout_turn(c: &mut Criterion) {
    const SUBSCRIBERS: usize = 8;
    let update = json!({
        "t": "state",
        "m": "turn",
        "as": "ops",
        "ops": [["r", {
            "id": "bench-session",
            "phase": "turn",
            "payload": "x".repeat(8192),
        }]],
    });
    let options = FrameOptions::default();
    let cbor_options = CborOptions::default();
    c.bench_function("server_fanout_turn", |b| {
        b.iter(|| {
            let body = encode_cbor(black_box(&update), cbor_options).expect("encode update body");
            let mut bytes = body.len();
            for index in 0..SUBSCRIBERS {
                let envelope = ServerEnvelope::ServiceUpdate(ServiceUpdateFrame {
                    type_: "service_update".to_string(),
                    subscription_id: format!("sub-{index}"),
                    update: update.clone(),
                });
                bytes += encode_server_envelope(&envelope, options)
                    .expect("encode service update")
                    .len();
            }
            black_box(bytes)
        })
    });
}

// ---------------------------------------------------------------------------
// 6. Print host event shaping: JSON line vs plain text
// ---------------------------------------------------------------------------

/// One streamed turn as the loop emits it: `TurnStart`, `StreamStart`, 64
/// `text_delta` updates, `StreamEnd`, `TurnEnd`.
fn turn_events(deltas: usize) -> (Vec<AgentEvent>, AssistantMessage) {
    let mut events = Vec::with_capacity(deltas + 4);
    let mut text = String::new();
    let mut partial = AssistantMessage {
        api: "bench-api".into(),
        provider: "bench".into(),
        model: "bench-model".into(),
        ..AssistantMessage::default()
    };
    events.push(AgentEvent::TurnStart {
        turn: 1,
        context: Arc::new(Context {
            system_prompt: None,
            messages: Vec::new(),
            tools: None,
        }),
    });
    events.push(AgentEvent::StreamStart {
        turn: 1,
        message: partial.clone(),
    });
    for index in 0..deltas {
        let piece = format!("token{index:03} ");
        text.push_str(&piece);
        partial.content = vec![text_block(text.clone())];
        events.push(AgentEvent::StreamEvent {
            turn: 1,
            event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: piece,
                partial: Arc::new(partial.clone()),
            },
        });
    }
    let final_message = AssistantMessage {
        stop_reason: StopReason::Stop,
        ..partial
    };
    events.push(AgentEvent::StreamEnd {
        turn: 1,
        message: final_message.clone(),
    });
    events.push(AgentEvent::TurnEnd {
        turn: 1,
        message: Arc::new(final_message.clone()),
        tool_results: Arc::from(Vec::new()),
    });
    (events, final_message)
}

/// The text-mode shaping of one turn, mirroring the print host: text mode
/// emits NO per-event lines — every `text_delta` is written through verbatim
/// (`write_stdout_text(delta)`) as it arrives and the final assistant text is
/// never re-emitted (the host only inspects it for the exit status). Writes
/// land in a caller-owned buffer instead of stdout so the measurement is the
/// shaping work, not the terminal.
fn shape_plain_turn(events: &[AgentEvent], out: &mut Vec<u8>) -> usize {
    out.clear();
    for event in events {
        if let AgentEvent::StreamEvent {
            event: AssistantMessageEvent::TextDelta { delta, .. },
            ..
        } = event
        {
            out.extend_from_slice(delta.as_bytes());
        }
    }
    out.len()
}

/// The same turn shaped both ways: `--mode json` serializes one JSON line per
/// event through `to_json_event_line` (the print host's line writer), text
/// mode passes the deltas through. Reported as two ids under one prefix so
/// `-- print_plain_vs_json` selects the pair.
fn print_plain_vs_json(c: &mut Criterion) {
    let (events, terminal) = turn_events(TURN_DELTAS);
    let json_probe = events
        .iter()
        .map(|event| to_json_event_line(event).expect("event line").len())
        .sum::<usize>();
    assert!(json_probe > 0, "JSON shaping must produce bytes");
    let mut plain = Vec::new();
    let plain_probe = shape_plain_turn(&events, &mut plain);
    let terminal_text: usize = terminal
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.text.len(),
            _ => 0,
        })
        .sum();
    assert_eq!(
        plain_probe, terminal_text,
        "plain shaping must emit exactly the streamed text"
    );

    c.bench_function("print_plain_vs_json/json_line", |b| {
        b.iter(|| {
            let mut bytes = 0usize;
            for event in &events {
                bytes += to_json_event_line(black_box(event))
                    .expect("event line")
                    .len();
            }
            black_box(bytes)
        })
    });
    c.bench_function("print_plain_vs_json/plain_text", |b| {
        let mut out = Vec::new();
        b.iter(|| black_box(shape_plain_turn(black_box(&events), &mut out)))
    });
}

// ---------------------------------------------------------------------------
// 7. Session HTML export
// ---------------------------------------------------------------------------

/// `export_session_to_html` over a 60-entry session: open the JSONL, rebuild
/// the entries, markdown-render every message into the template, and write
/// the self-contained page to a temp file (overwritten each iteration).
fn export_html_session(c: &mut Criterion) {
    let fixture = Fixture::new("export");
    let path = build_session_fixture(&fixture, EXPORT_ENTRIES);
    let output = fixture.file("session.html");
    let probe = export_session_to_html(&path, Some(&output)).expect("export fixture session");
    let probe_bytes = std::fs::metadata(&probe)
        .map(|meta| meta.len())
        .unwrap_or(0);
    assert!(probe_bytes > 0, "export must write a non-empty page");
    c.bench_function("export_html_session", |b| {
        b.iter(|| {
            black_box(
                export_session_to_html(black_box(&path), Some(black_box(&output)))
                    .expect("export session to html"),
            )
        })
    });
}

criterion_group!(
    coverage,
    session_resume_projection,
    compaction_estimate,
    grep_native_search,
    extension_tool_bridge_call,
    server_fanout_turn,
    print_plain_vs_json,
    export_html_session
);
criterion_main!(coverage);
