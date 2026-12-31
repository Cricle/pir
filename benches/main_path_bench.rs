//! Main-path benchmarks added by the 2026-12-31 perf hunt.
//!
//! These cover the paths a user actually drives:
//!   * SDK: one full prompt run against a streaming in-process provider
//!     (`sdk_stream_turn_64`) and the transcript-growth shape of a longer
//!     conversation (`sdk_stream_transcript_10_turns`).
//!   * Interactive TUI: feeding 300 growing deltas into the assistant
//!     component and rendering a frame every 4 deltas (`tui_streaming_render_300`).
//!   * RPC / `--mode json` host wire: serializing 300 `message_update` events
//!     through the borrowed `AgentEventWire` (`rpc_message_update_wire_300`).
//!
//! Everything is offline, deterministic and hermetic (in-process provider,
//! temp agent dirs under the system temp directory).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use pir::agent::agent_loop::AgentEvent;
use pir::agent::tool_batch::ToolResult;
use pir::ai::auth::ApiKeyAuth;
use pir::ai::event_stream::AssistantMessageEventStream;
use pir::ai::provider::{Provider, ProviderRegistry};
use pir::ai::types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Context, Model, ModelCost,
    ModelCostRates, StopReason, StreamOptions, TerminalReason, TextContent, ThinkingLevel,
    ToolCall, Usage,
};
use pir::coding_agent::json::AgentEventWire;
use pir::sdk::{Agent, AgentBuilder};
use pir::tui::core::{Component, Rows};
use pir::tui::markdown::Markdown;

const DELTAS: usize = 64;

// ── Bench-only allocation probe ────────────────────────────────────────────
// Prints one `[mem]` line per measured section: allocation events, cumulative
// bytes and the per-thread live high-water mark. Off by default (one relaxed
// atomic load per allocation); the sections run outside the timed region.
struct CountingAlloc;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static EVENTS: Cell<u64> = const { Cell::new(0) };
    static BYTES: Cell<u64> = const { Cell::new(0) };
    static LIVE: Cell<u64> = const { Cell::new(0) };
    static PEAK: Cell<u64> = const { Cell::new(0) };
}
static MEASURING: AtomicBool = AtomicBool::new(false);

#[expect(
    unsafe_code,
    reason = "bench-only GlobalAlloc wrapper delegating to System"
)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if MEASURING.load(Ordering::Relaxed) {
            let _ = COUNTING.try_with(|on| {
                if on.get() {
                    let _ = EVENTS.try_with(|c| c.set(c.get() + 1));
                    let _ = BYTES.try_with(|c| c.set(c.get() + layout.size() as u64));
                    let _ = LIVE.try_with(|c| {
                        let next = c.get() + layout.size() as u64;
                        c.set(next);
                        let _ = PEAK.try_with(|p| p.set(p.get().max(next)));
                    });
                }
            });
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if MEASURING.load(Ordering::Relaxed) {
            let _ = COUNTING.try_with(|on| {
                if on.get() {
                    let _ = LIVE.try_with(|c| c.set(c.get().saturating_sub(layout.size() as u64)));
                }
            });
        }
        System.dealloc(ptr, layout);
    }
}

#[global_allocator]
static BENCH_ALLOC: CountingAlloc = CountingAlloc;

fn measure_allocs(label: &str, f: impl FnOnce()) {
    EVENTS.with(|c| c.set(0));
    BYTES.with(|c| c.set(0));
    LIVE.with(|c| c.set(0));
    PEAK.with(|c| c.set(0));
    COUNTING.with(|c| c.set(true));
    MEASURING.store(true, Ordering::Relaxed);
    f();
    MEASURING.store(false, Ordering::Relaxed);
    COUNTING.with(|c| c.set(false));
    let events = EVENTS.with(Cell::get);
    let bytes = BYTES.with(Cell::get);
    let peak = PEAK.with(Cell::get);
    eprintln!("[mem] {label} events={events} total_bytes={bytes} peak_bytes={peak}");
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

fn assistant_message(text: impl Into<String>, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        api: "bench-api".into(),
        provider: "bench".into(),
        model: "bench-model".into(),
        content: vec![text_block(text)],
        stop_reason,
        usage: Usage {
            input: 10,
            output: 5,
            total_tokens: 15,
            ..Usage::default()
        },
        ..AssistantMessage::default()
    }
}

/// Streams `deltas` text fragments and then a terminal `Done`, the wire shape
/// a real SSE provider produces.
struct StreamProvider {
    calls: AtomicUsize,
    deltas: usize,
}

impl StreamProvider {
    fn new(deltas: usize) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            deltas,
        }
    }
}

impl Provider for StreamProvider {
    fn id(&self) -> &str {
        "bench"
    }

    fn name(&self) -> &str {
        "bench provider"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![bench_model()]
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }

    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let stream = AssistantMessageEventStream::new();
        let mut text = String::new();
        for index in 0..self.deltas {
            let piece = format!("token{index:03} ");
            text.push_str(&piece);
            stream.push(AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: piece,
                partial: Arc::new(assistant_message(&text, StopReason::Stop)),
            });
        }
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            assistant_message(&text, StopReason::Stop),
        ));
        stream
    }
}

fn bench_registry(deltas: usize) -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(StreamProvider::new(deltas)));
    Arc::new(registry)
}

/// First request yields one tool call; after the tool result the follow-up
/// request streams 16 deltas and finishes. Full main-loop shape: stream ->
/// tool dispatch -> transcript append -> second request -> settle.
struct ToolLoopProvider {
    calls: AtomicUsize,
}

impl ToolLoopProvider {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }
}

impl Provider for ToolLoopProvider {
    fn id(&self) -> &str {
        "bench"
    }

    fn name(&self) -> &str {
        "bench provider"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![bench_model()]
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }

    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let call = self.calls.fetch_add(1, Ordering::Relaxed);
        let stream = AssistantMessageEventStream::new();
        if call == 0 {
            let mut message = assistant_message("calling bench_tool", StopReason::ToolUse);
            let mut arguments = std::collections::BTreeMap::new();
            arguments.insert("value".to_string(), serde_json::json!(1));
            message.content.push(ContentBlock::ToolCall(ToolCall {
                id: "call-bench-tool".into(),
                name: "bench_tool".into(),
                arguments,
                thought_signature: None,
                namespace: None,
                arguments_error: None,
            }));
            stream.push(AssistantMessageEvent::Done {
                reason: TerminalReason::ToolUse,
                message,
            });
            return stream;
        }
        let mut text = String::new();
        for index in 0..16 {
            let piece = format!("after-tool{index:03} ");
            text.push_str(&piece);
            stream.push(AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: piece,
                partial: Arc::new(assistant_message(&text, StopReason::Stop)),
            });
        }
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            assistant_message(&text, StopReason::Stop),
        ));
        stream
    }
}

fn tool_loop_agent(rt: &tokio::runtime::Runtime, dir: &Path) -> Agent {
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(ToolLoopProvider::new()));
    let registry = Arc::new(registry);
    rt.block_on(
        AgentBuilder::new()
            .with_registry(registry, bench_model())
            .agent_dir(dir)
            .no_session()
            .no_compaction()
            .thinking_level(ThinkingLevel::Off)
            .tool(
                "bench_tool",
                "bench tool",
                serde_json::json!({"type": "object", "properties": {"value": {"type": "number"}}}),
                |_args: serde_json::Value| async move {
                    ToolResult {
                        content: "ok".into(),
                        images: Vec::new(),
                        details: None,
                        structured_content: None,
                        is_error: false,
                        blocked: false,
                        terminate: false,
                    }
                },
            )
            .build(),
    )
    .expect("build tool-loop agent")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("bench runtime")
}

struct BenchDir {
    path: PathBuf,
}

impl BenchDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("pir-main-path-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("bench dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for BenchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn build_agent(
    rt: &tokio::runtime::Runtime,
    dir: &Path,
    registry: &Arc<ProviderRegistry>,
) -> Agent {
    rt.block_on(
        AgentBuilder::new()
            .with_registry(Arc::clone(registry), bench_model())
            .agent_dir(dir)
            .no_session()
            .no_compaction()
            .thinking_level(ThinkingLevel::Off)
            .build(),
    )
    .expect("build in-memory agent")
}

/// One SDK prompt run: request build, 64 streamed deltas through the loop, the
/// in-memory transcript append, and settle.
fn sdk_stream_turn(c: &mut Criterion) {
    let dir = BenchDir::new("sdk-turn");
    let rt = runtime();
    let registry = bench_registry(DELTAS);
    c.bench_function("sdk_stream_turn_64", |b| {
        b.iter_batched(
            || build_agent(&rt, dir.path(), &registry),
            |agent| {
                black_box(
                    rt.block_on(agent.prompt("main-path benchmark"))
                        .expect("prompt"),
                );
            },
            BatchSize::PerIteration,
        )
    });
    let probe_agent = build_agent(&rt, dir.path(), &registry);
    measure_allocs("sdk_stream_turn_64", || {
        rt.block_on(probe_agent.prompt("alloc probe"))
            .expect("prompt");
    });
}

/// Ten consecutive prompts on one agent: the transcript-growth shape of a
/// normal conversation (each request re-projects and re-serializes context).
fn sdk_stream_transcript_growth(c: &mut Criterion) {
    let dir = BenchDir::new("sdk-growth");
    let rt = runtime();
    let registry = bench_registry(16);
    c.bench_function("sdk_stream_transcript_10_turns", |b| {
        b.iter_batched(
            || build_agent(&rt, dir.path(), &registry),
            |agent| {
                for turn in 0..10 {
                    black_box(
                        rt.block_on(agent.prompt(format!("turn {turn}")))
                            .expect("prompt"),
                    );
                }
            },
            BatchSize::PerIteration,
        )
    });
}

/// Full loop with one tool call: model stream -> tool dispatch -> second
/// model stream -> settle (the shape every tool-using turn pays).
fn sdk_turn_with_tool_loop(c: &mut Criterion) {
    let dir = BenchDir::new("sdk-tool");
    let rt = runtime();
    c.bench_function("sdk_turn_with_tool_loop", |b| {
        b.iter_batched(
            || tool_loop_agent(&rt, dir.path()),
            |agent| {
                black_box(rt.block_on(agent.prompt("run bench_tool")).expect("prompt"));
            },
            BatchSize::PerIteration,
        )
    });
    let probe_agent = tool_loop_agent(&rt, dir.path());
    measure_allocs("sdk_turn_with_tool_loop", || {
        rt.block_on(probe_agent.prompt("alloc probe"))
            .expect("prompt");
    });
}

/// Interactive streaming render: 300 growing deltas into the assistant
/// component, with a frame rendered every 4 deltas (the TUI's coalesced
/// 60-30 fps shape).
fn tui_streaming_render(c: &mut Criterion) {
    let mut pool: Vec<String> = Vec::new();
    c.bench_function("tui_streaming_render_300", |b| {
        b.iter(|| {
            let markdown = Markdown::new("", 2, 0);
            for index in 0..300 {
                let piece = format!("token{index:03} ");
                markdown.set_text_growing_delta(&piece);
                if index % 4 == 0 {
                    let mut rows = Rows::new(&mut pool);
                    rows.rewind();
                    markdown.render_into(120, &mut rows);
                }
                black_box(pool.len());
            }
            black_box(markdown.get_text().len());
        })
    });
}

/// A longer streaming body (1000 deltas, 250 frames): pins that the markdown
/// incremental tail re-parse stays linear as the live message grows.
fn tui_streaming_render_long(c: &mut Criterion) {
    let mut pool: Vec<String> = Vec::new();
    c.bench_function("tui_streaming_render_1000", |b| {
        b.iter(|| {
            let markdown = Markdown::new("", 2, 0);
            for index in 0..1000 {
                let piece = format!("token{index:03} ");
                markdown.set_text_growing_delta(&piece);
                if index % 4 == 0 {
                    let mut rows = Rows::new(&mut pool);
                    rows.rewind();
                    markdown.render_into(120, &mut rows);
                }
                black_box(pool.len());
            }
            black_box(markdown.get_text().len());
        })
    });
    measure_allocs("tui_streaming_render_1000", || {
        let markdown = Markdown::new("", 2, 0);
        for index in 0..1000 {
            let piece = format!("token{index:03} ");
            markdown.set_text_growing_delta(&piece);
            if index % 4 == 0 {
                let mut rows = Rows::new(&mut pool);
                rows.rewind();
                markdown.render_into(120, &mut rows);
            }
        }
        black_box(markdown.get_text().len());
    });
}
/// through the borrowed wire view (one delta's bytes per line).
fn rpc_message_update_wire(c: &mut Criterion) {
    let mut events = Vec::with_capacity(300);
    let mut text = String::new();
    for index in 0..300 {
        let piece = format!("token{index:03} ");
        text.push_str(&piece);
        events.push(AgentEvent::StreamEvent {
            turn: 1,
            event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: piece,
                partial: Arc::new(assistant_message(&text, StopReason::Stop)),
            },
        });
    }
    c.bench_function("rpc_message_update_wire_300", |b| {
        let mut bytes = 0usize;
        b.iter(|| {
            for event in &events {
                let line =
                    serde_json::to_vec(&AgentEventWire::new(black_box(event))).expect("wire");
                bytes += line.len();
            }
            black_box(bytes)
        })
    });
    measure_allocs("rpc_message_update_wire_300", || {
        let mut bytes = 0usize;
        for event in &events {
            bytes += serde_json::to_vec(&AgentEventWire::new(event))
                .expect("wire")
                .len();
        }
        black_box(bytes);
    });
}

criterion_group!(
    main_path,
    sdk_stream_turn,
    sdk_stream_transcript_growth,
    sdk_turn_with_tool_loop,
    tui_streaming_render,
    tui_streaming_render_long,
    rpc_message_update_wire
);
criterion_main!(main_path);
