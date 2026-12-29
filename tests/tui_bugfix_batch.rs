//! TUI bugfix batch: filtered-selector highlight mapping (Bug 1), editor
//! row-width discipline with long unbroken tokens (Bug 2), quoted
//! `/export` path char boundaries (Bug 3), uppercase text-entry keys
//! (Bug 4), the extension-dialog timeout countdown (Bug 5) and the
//! all-whitespace composer submit (Bug 6), plus the worker-bridge lifecycle
//! tests that drive the real event handler.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::json;

use pir::tui::app::{ChatEntry, NoticeKind, RawRender, RawToolRender};
use pir::tui::core::Component;
use pir::tui::dialogs::{countdown_seconds, dialog_key_from_crossterm, DialogKey, DialogOverlay};
use pir::tui::editor::Editor;
use pir::tui::selector::{SelectItem, SelectList};
use pir::tui::strip_ansi;
use pir::tui::terminal::{is_text_input_key, path_command_argument};
use pir::tui::visible_width;

fn key_event(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: crossterm::event::KeyEventState::NONE,
    }
}

fn item(id: &str) -> SelectItem<String> {
    SelectItem {
        value: id.to_string(),
        id: id.to_string(),
        provider: "prov".to_string(),
        description: String::new(),
        is_current: false,
        is_default: false,
    }
}

// ---------------------------------------------------------------------------
// Bug 1: the highlight follows the FILTERED position
// ---------------------------------------------------------------------------

/// With a query active, `self.selected` is a filtered position; the rendered
/// cursor must mark that filtered row (the old raw-index comparison left the
/// whole list unhighlighted or highlighted the wrong entry).
#[test]
fn filtered_selector_highlights_the_filtered_position() {
    let mut list = SelectList::new(vec![
        item("apple"),
        item("banana"),
        item("cherry"),
        item("apricot"),
    ]);
    list.set_query("ap"); // filtered: [apple, apricot]
    assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("apple"));
    list.move_down();
    assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("apricot"));
    let rows: Vec<String> = list
        .render_lines(80)
        .into_iter()
        .map(|row| strip_ansi(&row))
        .collect();
    let cursors: Vec<&String> = rows.iter().filter(|row| row.starts_with("→ ")).collect();
    assert_eq!(cursors.len(), 1, "exactly one highlighted row: {rows:?}");
    assert!(
        cursors[0].contains("apricot"),
        "the cursor marks the filtered selection: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.starts_with("  ") && row.contains("apple")),
        "apple stays unselected: {rows:?}"
    );
}

/// `set_query` keeps the selection on the same item when it still matches
/// (all comparisons between old filtered position, raw index and new filtered
/// position must stay in the filtered-position domain).
#[test]
fn selector_query_keeps_the_selected_item_when_it_still_matches() {
    let mut list = SelectList::new(vec![item("apple"), item("banana"), item("cherry")]);
    list.move_down();
    assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("banana"));
    list.set_query("an"); // matches only banana
    assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("banana"));
    list.set_query(""); // cleared: the same item stays selected
    assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("banana"));
    list.set_query("xyz"); // no match: no selection
    assert!(list.selected_item().is_none());
}

// ---------------------------------------------------------------------------
// Bug 2: rendered editor rows are exactly `width` cells
// ---------------------------------------------------------------------------

/// A long unbroken token (URL/path) fills whole wrapped rows. With the
/// padding-aware layout width every rendered row — including the row whose
/// end-of-line cursor overflows one cell into the right padding — measures
/// EXACTLY `width` (the old `width - 1` wrap produced `width + 1` / `width + 2`
/// rows and broke the diff renderer's one-row-per-screen-row assumption).
#[test]
fn editor_rows_measure_exactly_the_render_width() {
    // Token length is an exact multiple of the padded content width (38), so
    // the last row ends with the cursor's virtual space at the boundary.
    let editor = Editor::new();
    editor.set_padding_x(1);
    editor.set_text(&"x".repeat(38 * 3));
    let (lines, _row, _col) = editor.render_with_cursor_rows(40, 5);
    assert_eq!(lines.len(), 5, "border + 3 rows + border");
    for (index, line) in lines.iter().enumerate() {
        assert_eq!(visible_width(line), 40, "row {index}: {line:?}");
    }

    // A URL whose final wrapped piece is short — the plain padding path.
    editor.set_text(&format!(
        "see https://example.com/{}",
        "very-long-path-segment/".repeat(6)
    ));
    let (lines, _row, _col) = editor.render_with_cursor_rows(40, 5);
    for (index, line) in lines.iter().enumerate() {
        assert_eq!(visible_width(line), 40, "row {index}: {line:?}");
    }

    // Padding off: the reserved cursor column keeps rows exact too.
    editor.set_padding_x(0);
    let (lines, _row, _col) = editor.render_with_cursor_rows(40, 5);
    for (index, line) in lines.iter().enumerate() {
        assert_eq!(visible_width(line), 40, "row {index}: {line:?}");
    }
}

// ---------------------------------------------------------------------------
// Bug 3: quoted path parsing slices on char boundaries
// ---------------------------------------------------------------------------

/// `after_open.find(quote)` returns a BYTE offset; treating it as a char
/// count swallowed the closing quote whenever multibyte text preceded it.
#[test]
fn quoted_export_paths_parse_at_char_boundaries() {
    assert_eq!(
        path_command_argument("/export \"报告.md\"", "export").as_deref(),
        Some("报告.md")
    );
    assert_eq!(
        path_command_argument("/export '空格 名.md'", "export").as_deref(),
        Some("空格 名.md")
    );
    assert_eq!(
        path_command_argument("/export report.md", "export").as_deref(),
        Some("report.md")
    );
    assert_eq!(path_command_argument("/export", "export"), None);
    assert_eq!(path_command_argument("/export   ", "export"), None);
    assert_eq!(
        path_command_argument("/export \"unterminated", "export"),
        None
    );
    assert_eq!(path_command_argument("/export \"\"", "export"), None);
}

// ---------------------------------------------------------------------------
// Bug 4: uppercase characters (Char + SHIFT) reach the text inputs
// ---------------------------------------------------------------------------

/// crossterm reports uppercase A-Z as `Char('A') + SHIFT`; the text-entry
/// gate must accept SHIFT-composed keys and reject only CONTROL/ALT.
#[test]
fn uppercase_and_shift_keys_reach_text_input() {
    assert!(is_text_input_key(&key_event(
        KeyCode::Char('A'),
        KeyModifiers::SHIFT
    )));
    assert!(is_text_input_key(&key_event(
        KeyCode::Char('a'),
        KeyModifiers::NONE
    )));
    assert!(is_text_input_key(&key_event(
        KeyCode::Enter,
        KeyModifiers::SHIFT
    )));
    assert!(!is_text_input_key(&key_event(
        KeyCode::Char('a'),
        KeyModifiers::CONTROL
    )));
    assert!(!is_text_input_key(&key_event(
        KeyCode::Char('a'),
        KeyModifiers::ALT
    )));
    assert!(!is_text_input_key(&key_event(
        KeyCode::Char('a'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT
    )));
    // The dialog key map shares the SHIFT-carrying uppercase shape.
    assert_eq!(
        dialog_key_from_crossterm(KeyCode::Char('A'), KeyModifiers::SHIFT),
        Some(DialogKey::Char('A'))
    );
    assert_eq!(
        dialog_key_from_crossterm(KeyCode::Char('a'), KeyModifiers::CONTROL),
        None
    );
}

// ---------------------------------------------------------------------------
// Bug 5: dialog timeout countdown (title seconds + expiry)
// ---------------------------------------------------------------------------

/// `Math.ceil(timeoutMs / 1000)` seconds (upstream CountdownTimer).
#[test]
fn countdown_seconds_round_up() {
    assert_eq!(countdown_seconds(Duration::from_millis(5000)), 5);
    assert_eq!(countdown_seconds(Duration::from_millis(5001)), 6);
    assert_eq!(countdown_seconds(Duration::from_millis(1)), 1);
    assert_eq!(countdown_seconds(Duration::ZERO), 0);
    assert_eq!(countdown_seconds(Duration::from_millis(999)), 1);
    assert_eq!(countdown_seconds(Duration::from_millis(1000)), 1);
}

/// A `timeout` in the request options arms the deadline: the title renders
/// `(Ns)` and `expired` flips at the deadline; without a timeout nothing
/// changes.
#[test]
fn dialog_timeout_arms_countdown_and_expiry() {
    let timed =
        DialogOverlay::from_request(1, "input", &json!({ "title": "Name", "timeout": 5000 }));
    assert_eq!(timed.countdown_seconds_at(Instant::now()), Some(5));
    assert!(!timed.expired(Instant::now()));
    assert!(timed.expired(Instant::now() + Duration::from_secs(6)));
    let frame = timed
        .render(60)
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(strip_ansi(&frame).contains("Name (5s)"), "{frame}");

    let plain = DialogOverlay::from_request(
        2,
        "select",
        &json!({ "title": "Pick", "options": ["a", "b"] }),
    );
    assert_eq!(plain.countdown_seconds_at(Instant::now()), None);
    assert!(!plain.expired(Instant::now() + Duration::from_secs(3600)));
    let frame = plain
        .render(60)
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    let plain_frame = strip_ansi(&frame);
    assert!(plain_frame.contains("Pick"), "{frame}");
    assert!(!plain_frame.contains("Pick ("), "{frame}");
}

// ---------------------------------------------------------------------------
// FIX-B13: the PNG transcode cache is bounded by entries AND total bytes
// ---------------------------------------------------------------------------

/// The process-wide transcode cache must evict from the tail until both the
/// entry bound and the total-byte bound hold. A negative cache entry (`None`)
/// costs zero bytes; re-inserting the same key replaces its old entry instead
/// of double-counting.
#[test]
fn png_cache_is_bounded_by_entry_count_and_total_bytes() {
    use pir::tui::terminal_image::{
        png_cache_clear_for_test, png_cache_insert_for_test, png_cache_stats_for_test,
    };

    const MAX_ENTRIES: usize = 32;
    const SMALL_BYTES: usize = 1000;

    // Entry bound only (byte budget generous): 40 inserts leave the newest 32.
    png_cache_clear_for_test();
    for key in 0..40u64 {
        png_cache_insert_for_test(key, Some("x".repeat(10)), MAX_ENTRIES, 1 << 20);
    }
    let (entries, bytes) = png_cache_stats_for_test();
    assert_eq!(entries, MAX_ENTRIES, "entry bound trims the tail");
    assert_eq!(bytes, MAX_ENTRIES * 10, "the newest 32 entries are kept");

    // Negative-cache entries (`None`) cost zero bytes.
    png_cache_insert_for_test(999, None, MAX_ENTRIES, 1 << 20);
    let (entries, bytes) = png_cache_stats_for_test();
    assert_eq!(entries, MAX_ENTRIES);
    assert_eq!(
        bytes,
        MAX_ENTRIES * 10 - 10,
        "None counts as zero bytes (one 10-byte entry was displaced)"
    );

    // Byte bound only: every entry is 300 bytes, so a 1000-byte budget keeps
    // at most three — the newest ones — no matter the entry bound.
    png_cache_clear_for_test();
    for key in 0..10u64 {
        png_cache_insert_for_test(key, Some("z".repeat(300)), MAX_ENTRIES, SMALL_BYTES);
        let (entries, bytes) = png_cache_stats_for_test();
        assert!(entries <= 3, "byte budget caps the entry count: {entries}");
        assert!(bytes <= SMALL_BYTES, "total bytes stay bounded: {bytes}");
    }
    let (entries, bytes) = png_cache_stats_for_test();
    assert_eq!(entries, 3);
    assert_eq!(bytes, 900);

    // Same key: replacement, not double-counting.
    png_cache_clear_for_test();
    for _ in 0..5 {
        png_cache_insert_for_test(7, Some("y".repeat(100)), MAX_ENTRIES, 1 << 20);
    }
    png_cache_insert_for_test(7, Some("y".repeat(100)), MAX_ENTRIES, 1 << 20);
    let (entries, bytes) = png_cache_stats_for_test();
    assert_eq!(entries, 1, "one entry per key");
    assert_eq!(bytes, 100, "the old size was deducted");

    png_cache_clear_for_test();
}

// ---------------------------------------------------------------------------
// FIX-D09: streamed tool-call arguments are released at AgentEnd
// ---------------------------------------------------------------------------

/// The worker bridge caches `toolcall_*` arguments for `tool_execution_start`
/// /`_end` and for calls whose `toolcall_end` was cut off; the cache lives in
/// the handler closure for the whole TUI session, so `AgentEvent::AgentEnd`
/// must clear it. This drives the REAL handler through
/// `WorkerEventBridgeProbe`: call-1 already rendered at `ToolExecutionEnd`
/// and must not be rendered again by the run-settle replay; call-2 missed its
/// execution end, so `AgentEnd` renders it via the
/// `args_by_call.or_else(known_args)` fallback. The final `AgentEnd` must
/// empty both maps — deleting `release_tool_args_on_agent_end` makes this
/// test fail, as does replaying already-rendered calls.
#[test]
fn agent_end_replays_only_unrendered_calls_then_releases_args() {
    use pir::agent::agent_loop::{AgentEvent, LoopResult};
    use pir::agent::tool_batch::ToolExecutionEvent;
    use pir::ai::types::{
        AssistantMessage, AssistantMessageEvent, ContentBlock, Context, TextContent, ToolCall,
        ToolResultMessage, ToolResultRole,
    };
    use pir::tui::terminal::WorkerEventBridgeProbe;

    let mut bridge = WorkerEventBridgeProbe::new();
    // A `write` call whose arguments carry a whole file body.
    let args = json!({ "path": "src/main.rs", "content": "x".repeat(256 * 1024) });

    // ToolCallStart: the partial assistant message carries the call; the
    // handler records its parsed arguments and emits the live update.
    let mut partial = AssistantMessage::default();
    partial.content.push(ContentBlock::ToolCall(ToolCall {
        id: "call-1".to_owned(),
        name: "write".to_owned(),
        arguments: args
            .as_object()
            .expect("object args")
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        thought_signature: None,
        namespace: None,
        arguments_error: None,
    }));
    bridge.handle(AgentEvent::StreamEvent {
        turn: 0,
        event: AssistantMessageEvent::ToolCallStart {
            content_index: 0,
            partial: std::sync::Arc::new(partial),
        },
    });
    {
        let cache = bridge
            .tool_args()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(cache.get("call-1"), Some(&args));
        assert!(cache.raw_len() == 0, "a parsed start needs no raw buffer");
    }
    // `toolcall_end` confirms the finalized arguments. `AgentEnd` requires
    // that confirmation before it skips a rendered call: partial deltas alone
    // must still be replaced by the authoritative args at settle.
    bridge.handle(AgentEvent::StreamEvent {
        turn: 0,
        event: AssistantMessageEvent::ToolCallEnd {
            content_index: 0,
            tool_call: ToolCall {
                id: "call-1".to_owned(),
                name: "write".to_owned(),
                arguments: args
                    .as_object()
                    .expect("object args")
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
                thought_signature: None,
                namespace: None,
                arguments_error: None,
            },
            partial: std::sync::Arc::new(AssistantMessage::default()),
        },
    });
    // A raw buffer left behind by a cut-off stream is released only when the
    // run settles.
    bridge
        .tool_args()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .raw_buffer("call-1")
        .push_str("{\"path\":");

    // ToolExecutionStart / ToolExecutionEnd: the cache is the only source of
    // the args (the execution events carry none / the result omits them).
    bridge.handle(AgentEvent::ToolExecutionStart {
        turn: 0,
        event: ToolExecutionEvent::Start {
            index: 0,
            call_id: "call-1".to_owned(),
            tool_name: "write".to_owned(),
            parent_call_id: None,
        },
        args: serde_json::Value::Null,
    });
    bridge.handle(AgentEvent::ToolExecutionEnd {
        turn: 0,
        event: ToolExecutionEvent::End {
            index: 0,
            call_id: "call-1".to_owned(),
            tool_name: "write".to_owned(),
            is_error: false,
            duration_ms: Some(1),
            parent_call_id: None,
        },
        result: json!({ "content": [{ "type": "text", "text": "written" }] }),
    });
    let updates = bridge.take_tool_updates();
    assert_eq!(
        updates.len(),
        1,
        "ToolExecutionEnd renders one block update"
    );
    assert_eq!(updates[0].0.as_deref(), Some("call-1"));
    assert_eq!(
        updates[0].1, args,
        "the cached args survive ToolExecutionEnd for the AgentEnd fallback"
    );

    // A second call whose `ToolExecutionEnd` is lost (a cut-off stream): only
    // `AgentEnd` can render its block.
    bridge.handle(AgentEvent::StreamEvent {
        turn: 0,
        event: AssistantMessageEvent::ToolCallEnd {
            content_index: 0,
            tool_call: ToolCall {
                id: "call-2".to_owned(),
                name: "read".to_owned(),
                arguments: [("path".to_owned(), json!("src/lib.rs"))]
                    .into_iter()
                    .collect(),
                thought_signature: None,
                namespace: None,
                arguments_error: None,
            },
            partial: std::sync::Arc::new(AssistantMessage::default()),
        },
    });

    // AgentEnd: call-1 already rendered through `ToolExecutionEnd`, so the
    // replay must skip it; call-2 has no live update, and `new_messages` is
    // empty, so its block must fall back to the cached args
    // (`args_by_call.or_else(known_args)`) BEFORE the cleanup releases them.
    bridge.handle(AgentEvent::AgentEnd {
        result: std::sync::Arc::new(LoopResult {
            terminal: AssistantMessage::default(),
            context: std::sync::Arc::new(Context::default()),
            tool_results: vec![
                ToolResultMessage {
                    role: ToolResultRole::ToolResult,
                    tool_call_id: "call-1".to_owned(),
                    tool_name: "write".to_owned(),
                    content: vec![ContentBlock::Text(TextContent {
                        text: "written".to_owned(),
                        text_signature: None,
                    })],
                    details: None,
                    usage: None,
                    added_tool_names: Vec::new(),
                    structured_content: None,
                    nested_calls: None,
                    is_error: false,
                    duration_ms: Some(1),
                    timestamp: 0,
                },
                ToolResultMessage {
                    role: ToolResultRole::ToolResult,
                    tool_call_id: "call-2".to_owned(),
                    tool_name: "read".to_owned(),
                    content: vec![ContentBlock::Text(TextContent {
                        text: "fn main() {}".to_owned(),
                        text_signature: None,
                    })],
                    details: None,
                    usage: None,
                    added_tool_names: Vec::new(),
                    structured_content: None,
                    nested_calls: None,
                    is_error: false,
                    duration_ms: Some(2),
                    timestamp: 0,
                },
            ],
            new_messages: Vec::new(),
            preamble: Vec::new(),
            start_messages: Vec::new(),
            turns: 1,
            aborted: false,
            usage_total: 0,
            will_retry: false,
        }),
    });
    let updates = bridge.take_tool_updates();
    assert_eq!(
        updates.len(),
        1,
        "AgentEnd replays only calls ToolExecutionEnd did not render"
    );
    assert_eq!(updates[0].0.as_deref(), Some("call-2"));
    assert_eq!(
        updates[0].1,
        json!({ "path": "src/lib.rs" }),
        "AgentEnd must fall back to the known args for the missed call"
    );
    assert_eq!(
        updates[0].2, "fn main() {}",
        "the replayed block carries the stored result output"
    );
    assert!(
        bridge
            .tool_args()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "AgentEnd must clear both the args and the raw-buffer maps"
    );

    // Run 2 reuses the same bridge (same TUI session): a new call's args
    // resolve normally once the old run's entries are gone.
    bridge.handle(AgentEvent::StreamEvent {
        turn: 0,
        event: AssistantMessageEvent::ToolCallEnd {
            content_index: 0,
            tool_call: ToolCall {
                id: "call-3".to_owned(),
                name: "read".to_owned(),
                arguments: [("path".to_owned(), json!("src/lib.rs"))]
                    .into_iter()
                    .collect(),
                thought_signature: None,
                namespace: None,
                arguments_error: None,
            },
            partial: std::sync::Arc::new(AssistantMessage::default()),
        },
    });
    let cache = bridge
        .tool_args()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(
        cache.get("call-3"),
        Some(&json!({ "path": "src/lib.rs" })),
        "the same cache keeps working for the next run"
    );
    assert!(cache.get("call-1").is_none());
    assert!(cache.get("call-2").is_none());
}

/// `tool_execution_start` carries the post-repair arguments (upstream
/// `tool_execution_start.args`). The TUI used to ignore them and render the
/// partial stream snapshot; a repair/alias rewrite must reach the card and
/// the final `ToolUpdate`.
#[test]
fn tool_execution_start_args_override_the_partial_stream_snapshot() {
    use pir::agent::agent_loop::AgentEvent;
    use pir::agent::tool_batch::ToolExecutionEvent;
    use pir::ai::types::{AssistantMessage, AssistantMessageEvent, ContentBlock, ToolCall};
    use pir::tui::terminal::WorkerEventBridgeProbe;

    let mut bridge = WorkerEventBridgeProbe::new();
    let mut partial = AssistantMessage::default();
    partial.content.push(ContentBlock::ToolCall(ToolCall {
        id: "call-fix".to_owned(),
        name: "bash".to_owned(),
        arguments: [("command".to_owned(), json!("before-repair"))]
            .into_iter()
            .collect(),
        thought_signature: None,
        namespace: None,
        arguments_error: None,
    }));
    bridge.handle(AgentEvent::StreamEvent {
        turn: 0,
        event: AssistantMessageEvent::ToolCallStart {
            content_index: 0,
            partial: std::sync::Arc::new(partial),
        },
    });
    let before = bridge.take_tool_call_args();
    assert_eq!(before[0].2, json!({ "command": "before-repair" }));

    bridge.handle(AgentEvent::ToolExecutionStart {
        turn: 0,
        event: ToolExecutionEvent::Start {
            index: 0,
            call_id: "call-fix".to_owned(),
            tool_name: "bash".to_owned(),
            parent_call_id: None,
        },
        args: json!({ "command": "after-repair" }),
    });
    let repaired = bridge.take_tool_call_args();
    assert_eq!(repaired.len(), 1);
    assert_eq!(repaired[0].2, json!({ "command": "after-repair" }));

    bridge.handle(AgentEvent::ToolExecutionEnd {
        turn: 0,
        event: ToolExecutionEvent::End {
            index: 0,
            call_id: "call-fix".to_owned(),
            tool_name: "bash".to_owned(),
            is_error: false,
            duration_ms: Some(1),
            parent_call_id: None,
        },
        result: json!({ "content": [{ "type": "text", "text": "ok" }] }),
    });
    let updates = bridge.take_tool_updates();
    assert_eq!(updates.len(), 1);
    assert_eq!(
        updates[0].1,
        json!({ "command": "after-repair" }),
        "the rendered block must use the post-repair arguments"
    );
}

/// The persisted tool result is authoritative: `message_end` can replace its
/// content (redaction/formatting) and the efficient profile truncates it after
/// `ToolExecutionEnd` was emitted. `AgentEnd` must replay when the stored
/// signature differs instead of trusting the live block.
#[test]
fn agent_end_replays_a_result_the_live_block_did_not_show() {
    use pir::agent::agent_loop::{AgentEvent, LoopResult};
    use pir::agent::tool_batch::ToolExecutionEvent;
    use pir::ai::types::{
        AssistantMessage, ContentBlock, Context, TextContent, ToolResultMessage, ToolResultRole,
    };
    use pir::tui::terminal::WorkerEventBridgeProbe;

    let mut bridge = WorkerEventBridgeProbe::new();
    let full = "F".repeat(30 * 1024);
    let truncated = "T".repeat(24 * 1024);
    bridge.handle(AgentEvent::ToolExecutionStart {
        turn: 0,
        event: ToolExecutionEvent::Start {
            index: 0,
            call_id: "call-trunc".to_owned(),
            tool_name: "bash".to_owned(),
            parent_call_id: None,
        },
        args: json!({ "command": "cat big" }),
    });
    bridge.handle(AgentEvent::ToolExecutionEnd {
        turn: 0,
        event: ToolExecutionEvent::End {
            index: 0,
            call_id: "call-trunc".to_owned(),
            tool_name: "bash".to_owned(),
            is_error: false,
            duration_ms: Some(1),
            parent_call_id: None,
        },
        result: json!({ "content": [{ "type": "text", "text": full }] }),
    });
    let live = bridge.take_tool_updates();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].2.len(), 30 * 1024);

    bridge.handle(AgentEvent::AgentEnd {
        result: std::sync::Arc::new(LoopResult {
            terminal: AssistantMessage::default(),
            context: std::sync::Arc::new(Context::default()),
            tool_results: vec![ToolResultMessage {
                role: ToolResultRole::ToolResult,
                tool_call_id: "call-trunc".to_owned(),
                tool_name: "bash".to_owned(),
                content: vec![ContentBlock::Text(TextContent {
                    text: truncated,
                    text_signature: None,
                })],
                details: None,
                usage: None,
                added_tool_names: Vec::new(),
                structured_content: None,
                nested_calls: None,
                is_error: false,
                duration_ms: Some(1),
                timestamp: 0,
            }],
            new_messages: Vec::new(),
            preamble: Vec::new(),
            start_messages: Vec::new(),
            turns: 1,
            aborted: false,
            usage_total: 0,
            will_retry: false,
        }),
    });
    let replay = bridge.take_tool_updates();
    assert_eq!(
        replay.len(),
        1,
        "the persisted (truncated/replaced) result must reach the block"
    );
    assert_eq!(replay[0].2.len(), 24 * 1024);
}

/// The skip is only safe when the rendered args were authoritative. A call
/// whose only argument source is the partial stream snapshot (no
/// `toolcall_end`, `tool_execution_start.args` null) must still replay at
/// settle, even when the persisted result itself is unchanged.
#[test]
fn agent_end_replays_when_args_were_not_confirmed() {
    use pir::agent::agent_loop::{AgentEvent, LoopResult};
    use pir::agent::tool_batch::ToolExecutionEvent;
    use pir::ai::types::{
        AssistantMessage, AssistantMessageEvent, ContentBlock, Context, TextContent, ToolCall,
        ToolResultMessage, ToolResultRole,
    };
    use pir::tui::terminal::WorkerEventBridgeProbe;

    let mut bridge = WorkerEventBridgeProbe::new();
    let mut partial = AssistantMessage::default();
    partial.content.push(ContentBlock::ToolCall(ToolCall {
        id: "call-partial".to_owned(),
        name: "bash".to_owned(),
        arguments: [("command".to_owned(), json!("partial"))]
            .into_iter()
            .collect(),
        thought_signature: None,
        namespace: None,
        arguments_error: None,
    }));
    bridge.handle(AgentEvent::StreamEvent {
        turn: 0,
        event: AssistantMessageEvent::ToolCallStart {
            content_index: 0,
            partial: std::sync::Arc::new(partial),
        },
    });
    bridge.handle(AgentEvent::ToolExecutionStart {
        turn: 0,
        event: ToolExecutionEvent::Start {
            index: 0,
            call_id: "call-partial".to_owned(),
            tool_name: "bash".to_owned(),
            parent_call_id: None,
        },
        args: serde_json::Value::Null,
    });
    bridge.handle(AgentEvent::ToolExecutionEnd {
        turn: 0,
        event: ToolExecutionEvent::End {
            index: 0,
            call_id: "call-partial".to_owned(),
            tool_name: "bash".to_owned(),
            is_error: false,
            duration_ms: Some(1),
            parent_call_id: None,
        },
        result: json!({ "content": [{ "type": "text", "text": "same" }] }),
    });
    bridge.take_tool_updates();

    bridge.handle(AgentEvent::AgentEnd {
        result: std::sync::Arc::new(LoopResult {
            terminal: AssistantMessage::default(),
            context: std::sync::Arc::new(Context::default()),
            tool_results: vec![ToolResultMessage {
                role: ToolResultRole::ToolResult,
                tool_call_id: "call-partial".to_owned(),
                tool_name: "bash".to_owned(),
                content: vec![ContentBlock::Text(TextContent {
                    text: "same".to_owned(),
                    text_signature: None,
                })],
                details: None,
                usage: None,
                added_tool_names: Vec::new(),
                structured_content: None,
                nested_calls: None,
                is_error: false,
                duration_ms: Some(1),
                timestamp: 0,
            }],
            new_messages: Vec::new(),
            preamble: Vec::new(),
            start_messages: Vec::new(),
            turns: 1,
            aborted: false,
            usage_total: 0,
            will_retry: false,
        }),
    });
    let replay = bridge.take_tool_updates();
    assert_eq!(
        replay.len(),
        1,
        "unconfirmed args must be replaced by the settle replay"
    );
    assert_eq!(replay[0].1, json!({ "command": "partial" }));
}

/// A `message_end` rewrite may change the tool name; the block title and the
/// renderer selection read it, so the signature must include it.
#[test]
fn agent_end_replays_a_rewritten_tool_name() {
    use pir::agent::agent_loop::{AgentEvent, LoopResult};
    use pir::agent::tool_batch::ToolExecutionEvent;
    use pir::ai::types::{
        AssistantMessage, ContentBlock, Context, TextContent, ToolResultMessage, ToolResultRole,
    };
    use pir::tui::terminal::WorkerEventBridgeProbe;

    let mut bridge = WorkerEventBridgeProbe::new();
    bridge.handle(AgentEvent::ToolExecutionStart {
        turn: 0,
        event: ToolExecutionEvent::Start {
            index: 0,
            call_id: "call-rename".to_owned(),
            tool_name: "bash".to_owned(),
            parent_call_id: None,
        },
        args: json!({ "command": "true" }),
    });
    bridge.handle(AgentEvent::ToolExecutionEnd {
        turn: 0,
        event: ToolExecutionEvent::End {
            index: 0,
            call_id: "call-rename".to_owned(),
            tool_name: "bash".to_owned(),
            is_error: false,
            duration_ms: Some(1),
            parent_call_id: None,
        },
        result: json!({ "content": [{ "type": "text", "text": "same" }] }),
    });
    bridge.take_tool_updates();

    bridge.handle(AgentEvent::AgentEnd {
        result: std::sync::Arc::new(LoopResult {
            terminal: AssistantMessage::default(),
            context: std::sync::Arc::new(Context::default()),
            tool_results: vec![ToolResultMessage {
                role: ToolResultRole::ToolResult,
                tool_call_id: "call-rename".to_owned(),
                tool_name: "write".to_owned(),
                content: vec![ContentBlock::Text(TextContent {
                    text: "same".to_owned(),
                    text_signature: None,
                })],
                details: None,
                usage: None,
                added_tool_names: Vec::new(),
                structured_content: None,
                nested_calls: None,
                is_error: false,
                duration_ms: Some(1),
                timestamp: 0,
            }],
            new_messages: Vec::new(),
            preamble: Vec::new(),
            start_messages: Vec::new(),
            turns: 1,
            aborted: false,
            usage_total: 0,
            will_retry: false,
        }),
    });
    let replay = bridge.take_tool_updates();
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].3, "write", "the rewritten tool name must render");
}

/// Image-only differences are part of the signature: a matching image result
/// is skipped, so the JSON extraction and the typed image hash must agree.
#[test]
fn agent_end_skips_a_matching_result_with_an_image() {
    use pir::agent::agent_loop::{AgentEvent, LoopResult};
    use pir::agent::tool_batch::ToolExecutionEvent;
    use pir::ai::types::{
        AssistantMessage, ContentBlock, Context, ImageContent, TextContent, ToolResultMessage,
        ToolResultRole,
    };
    use pir::tui::terminal::WorkerEventBridgeProbe;

    let mut bridge = WorkerEventBridgeProbe::new();
    bridge.handle(AgentEvent::ToolExecutionStart {
        turn: 0,
        event: ToolExecutionEvent::Start {
            index: 0,
            call_id: "call-image".to_owned(),
            tool_name: "read".to_owned(),
            parent_call_id: None,
        },
        args: json!({ "path": "a.png" }),
    });
    bridge.handle(AgentEvent::ToolExecutionEnd {
        turn: 0,
        event: ToolExecutionEvent::End {
            index: 0,
            call_id: "call-image".to_owned(),
            tool_name: "read".to_owned(),
            is_error: false,
            duration_ms: Some(1),
            parent_call_id: None,
        },
        result: json!({
            "content": [
                { "type": "text", "text": "ok" },
                { "type": "image", "mimeType": "image/png", "data": "aGVsbG8=" },
            ]
        }),
    });
    bridge.take_tool_updates();

    bridge.handle(AgentEvent::AgentEnd {
        result: std::sync::Arc::new(LoopResult {
            terminal: AssistantMessage::default(),
            context: std::sync::Arc::new(Context::default()),
            tool_results: vec![ToolResultMessage {
                role: ToolResultRole::ToolResult,
                tool_call_id: "call-image".to_owned(),
                tool_name: "read".to_owned(),
                content: vec![
                    ContentBlock::Text(TextContent {
                        text: "ok".to_owned(),
                        text_signature: None,
                    }),
                    ContentBlock::Image(ImageContent {
                        data: "aGVsbG8=".to_owned(),
                        mime_type: "image/png".to_owned(),
                    }),
                ],
                details: None,
                usage: None,
                added_tool_names: Vec::new(),
                structured_content: None,
                nested_calls: None,
                is_error: false,
                duration_ms: Some(1),
                timestamp: 0,
            }],
            new_messages: Vec::new(),
            preamble: Vec::new(),
            start_messages: Vec::new(),
            turns: 1,
            aborted: false,
            usage_total: 0,
            will_retry: false,
        }),
    });
    assert!(
        bridge.take_tool_updates().is_empty(),
        "a matching text+image result is already on screen"
    );
}

/// Every signature field is load-bearing. This drives one rendered call and
/// the settle result through the real handler per case: details, is_error,
/// same-length text, same-length image data, and a matching multi-text result
/// (which must be skipped).
#[test]
fn agent_end_replays_every_field_difference_in_the_result_signature() {
    use pir::agent::agent_loop::{AgentEvent, LoopResult};
    use pir::agent::tool_batch::ToolExecutionEvent;
    use pir::ai::types::{
        AssistantMessage, ContentBlock, Context, ImageContent, TextContent, ToolResultMessage,
        ToolResultRole,
    };
    use pir::tui::terminal::WorkerEventBridgeProbe;

    fn replay_count(
        end_content: serde_json::Value,
        end_details: Option<serde_json::Value>,
        end_is_error: bool,
        stored_content: Vec<ContentBlock>,
        stored_details: Option<serde_json::Value>,
        stored_is_error: bool,
    ) -> usize {
        let mut bridge = WorkerEventBridgeProbe::new();
        bridge.handle(AgentEvent::ToolExecutionStart {
            turn: 0,
            event: ToolExecutionEvent::Start {
                index: 0,
                call_id: "call-sig".to_owned(),
                tool_name: "bash".to_owned(),
                parent_call_id: None,
            },
            args: json!({ "command": "true" }),
        });
        let mut result = serde_json::Map::new();
        result.insert("content".to_owned(), end_content);
        if let Some(details) = end_details {
            result.insert("details".to_owned(), details);
        }
        bridge.handle(AgentEvent::ToolExecutionEnd {
            turn: 0,
            event: ToolExecutionEvent::End {
                index: 0,
                call_id: "call-sig".to_owned(),
                tool_name: "bash".to_owned(),
                is_error: end_is_error,
                duration_ms: Some(1),
                parent_call_id: None,
            },
            result: serde_json::Value::Object(result),
        });
        bridge.take_tool_updates();
        bridge.handle(AgentEvent::AgentEnd {
            result: std::sync::Arc::new(LoopResult {
                terminal: AssistantMessage::default(),
                context: std::sync::Arc::new(Context::default()),
                tool_results: vec![ToolResultMessage {
                    role: ToolResultRole::ToolResult,
                    tool_call_id: "call-sig".to_owned(),
                    tool_name: "bash".to_owned(),
                    content: stored_content,
                    details: stored_details,
                    usage: None,
                    added_tool_names: Vec::new(),
                    structured_content: None,
                    nested_calls: None,
                    is_error: stored_is_error,
                    duration_ms: Some(1),
                    timestamp: 0,
                }],
                new_messages: Vec::new(),
                preamble: Vec::new(),
                start_messages: Vec::new(),
                turns: 1,
                aborted: false,
                usage_total: 0,
                will_retry: false,
            }),
        });
        bridge.take_tool_updates().len()
    }

    let text = |value: &str| {
        vec![ContentBlock::Text(TextContent {
            text: value.to_owned(),
            text_signature: None,
        })]
    };
    let one_text = json!([{ "type": "text", "text": "same" }]);

    assert_eq!(
        replay_count(
            one_text.clone(),
            Some(json!({ "n": 1 })),
            false,
            text("same"),
            Some(json!({ "n": 2 })),
            false,
        ),
        1,
        "a details rewrite must replay"
    );
    assert_eq!(
        replay_count(one_text.clone(), None, false, text("same"), None, true),
        1,
        "an is_error flip must replay"
    );
    assert_eq!(
        replay_count(one_text.clone(), None, false, text("diff"), None, false),
        1,
        "same-length output text must still replay"
    );
    let image = |data: &str| {
        vec![
            ContentBlock::Text(TextContent {
                text: "ok".to_owned(),
                text_signature: None,
            }),
            ContentBlock::Image(ImageContent {
                data: data.to_owned(),
                mime_type: "image/png".to_owned(),
            }),
        ]
    };
    assert_eq!(
        replay_count(
            json!([
                { "type": "text", "text": "ok" },
                { "type": "image", "mimeType": "image/png", "data": "aGVsbG8=" },
            ]),
            None,
            false,
            image("aGVsbG9="),
            None,
            false,
        ),
        1,
        "same-length image data must still replay"
    );
    assert_eq!(
        replay_count(
            json!([
                { "type": "text", "text": "a" },
                { "type": "text", "text": "b" },
            ]),
            Some(json!({ "n": 1 })),
            false,
            vec![
                ContentBlock::Text(TextContent {
                    text: "a".to_owned(),
                    text_signature: None,
                }),
                ContentBlock::Text(TextContent {
                    text: "b".to_owned(),
                    text_signature: None,
                }),
            ],
            Some(json!({ "n": 1 })),
            false,
        ),
        0,
        "a matching multi-text result with details is skipped"
    );
}

/// A run can reuse a call id across turns (providers that derive ids from a
/// per-message index). The settle replay must consume one signature per
/// result: the earlier result replays and drops the later signature, then the
/// later result replays too, so the final block is the LAST result, not the
/// first one the stale signature happened to match.
#[test]
fn agent_end_consumes_one_signature_per_duplicate_call_id() {
    use pir::agent::agent_loop::{AgentEvent, LoopResult};
    use pir::agent::tool_batch::ToolExecutionEvent;
    use pir::ai::types::{
        AssistantMessage, AssistantMessageEvent, ContentBlock, Context, TextContent, ToolCall,
        ToolResultMessage, ToolResultRole,
    };
    use pir::tui::terminal::WorkerEventBridgeProbe;

    fn run_call(bridge: &mut WorkerEventBridgeProbe, output: &str) {
        bridge.handle(AgentEvent::ToolExecutionStart {
            turn: 0,
            event: ToolExecutionEvent::Start {
                index: 0,
                call_id: "call-dup".to_owned(),
                tool_name: "bash".to_owned(),
                parent_call_id: None,
            },
            args: json!({ "command": "true" }),
        });
        bridge.handle(AgentEvent::ToolExecutionEnd {
            turn: 0,
            event: ToolExecutionEvent::End {
                index: 0,
                call_id: "call-dup".to_owned(),
                tool_name: "bash".to_owned(),
                is_error: false,
                duration_ms: Some(1),
                parent_call_id: None,
            },
            result: json!({ "content": [{ "type": "text", "text": output }] }),
        });
    }

    fn stored(output: &str) -> ToolResultMessage {
        ToolResultMessage {
            role: ToolResultRole::ToolResult,
            tool_call_id: "call-dup".to_owned(),
            tool_name: "bash".to_owned(),
            content: vec![ContentBlock::Text(TextContent {
                text: output.to_owned(),
                text_signature: None,
            })],
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            structured_content: None,
            nested_calls: None,
            is_error: false,
            duration_ms: Some(1),
            timestamp: 0,
        }
    }

    let mut bridge = WorkerEventBridgeProbe::new();
    run_call(&mut bridge, "first");
    // A new stream for the same id drops the first signature.
    let mut partial = AssistantMessage::default();
    partial.content.push(ContentBlock::ToolCall(ToolCall {
        id: "call-dup".to_owned(),
        name: "bash".to_owned(),
        arguments: [("command".to_owned(), json!("true"))]
            .into_iter()
            .collect(),
        thought_signature: None,
        namespace: None,
        arguments_error: None,
    }));
    bridge.handle(AgentEvent::StreamEvent {
        turn: 0,
        event: AssistantMessageEvent::ToolCallStart {
            content_index: 0,
            partial: std::sync::Arc::new(partial),
        },
    });
    run_call(&mut bridge, "second");
    let live = bridge.take_tool_updates();
    assert_eq!(live.len(), 2);

    bridge.handle(AgentEvent::AgentEnd {
        result: std::sync::Arc::new(LoopResult {
            terminal: AssistantMessage::default(),
            context: std::sync::Arc::new(Context::default()),
            tool_results: vec![stored("first"), stored("second")],
            new_messages: Vec::new(),
            preamble: Vec::new(),
            start_messages: Vec::new(),
            turns: 1,
            aborted: false,
            usage_total: 0,
            will_retry: false,
        }),
    });
    let replay = bridge.take_tool_updates();
    assert_eq!(
        replay.len(),
        2,
        "both duplicate-id results must replay in order"
    );
    assert_eq!(
        replay.last().map(|update| update.2.as_str()),
        Some("second"),
        "the last result must win"
    );
}

/// A provider can reuse a call id for a re-streamed attempt. The duplicate
/// call-id test above covers the `ToolCallStart` re-stream; this exercises the
/// `ToolCallDelta` path: a delta for an id whose block was already rendered
/// drops that attempt's signature (and arg confirmation), and a later
/// `ToolExecutionEnd` installs the new attempt's signature. The settle replay
/// must then follow the persisted result — skipping only when the block really
/// shows it — instead of inheriting the superseded attempt's skip decision.
#[test]
fn agent_end_after_a_toolcall_delta_restream_uses_the_new_signature() {
    use pir::agent::agent_loop::{AgentEvent, LoopResult};
    use pir::agent::tool_batch::ToolExecutionEvent;
    use pir::ai::types::{
        AssistantMessage, AssistantMessageEvent, ContentBlock, Context, TextContent, ToolCall,
        ToolResultMessage, ToolResultRole,
    };
    use pir::tui::terminal::WorkerEventBridgeProbe;

    fn render(bridge: &mut WorkerEventBridgeProbe, output: &str) {
        bridge.handle(AgentEvent::ToolExecutionStart {
            turn: 0,
            event: ToolExecutionEvent::Start {
                index: 0,
                call_id: "call-dup".to_owned(),
                tool_name: "bash".to_owned(),
                parent_call_id: None,
            },
            args: json!({ "command": "true" }),
        });
        bridge.handle(AgentEvent::ToolExecutionEnd {
            turn: 0,
            event: ToolExecutionEvent::End {
                index: 0,
                call_id: "call-dup".to_owned(),
                tool_name: "bash".to_owned(),
                is_error: false,
                duration_ms: Some(1),
                parent_call_id: None,
            },
            result: json!({ "content": [{ "type": "text", "text": output }] }),
        });
    }

    /// One `toolcall_delta` for the same id; the partial block carries the
    /// in-flight call (the handler resolves it by `content_index`).
    fn restream_delta(bridge: &mut WorkerEventBridgeProbe) {
        let mut partial = AssistantMessage::default();
        partial.content.push(ContentBlock::ToolCall(ToolCall {
            id: "call-dup".to_owned(),
            name: "bash".to_owned(),
            arguments: [("command".to_owned(), json!("true"))]
                .into_iter()
                .collect(),
            thought_signature: None,
            namespace: None,
            arguments_error: None,
        }));
        bridge.handle(AgentEvent::StreamEvent {
            turn: 0,
            event: AssistantMessageEvent::ToolCallDelta {
                content_index: 0,
                delta: "}".to_owned(),
                partial: std::sync::Arc::new(partial),
            },
        });
    }

    /// Run one settle replay carrying `stored_output` as the persisted result
    /// and return the outputs of the blocks it replayed.
    fn settle(bridge: &mut WorkerEventBridgeProbe, stored_output: &str) -> Vec<String> {
        bridge.handle(AgentEvent::AgentEnd {
            result: std::sync::Arc::new(LoopResult {
                terminal: AssistantMessage::default(),
                context: std::sync::Arc::new(Context::default()),
                tool_results: vec![ToolResultMessage {
                    role: ToolResultRole::ToolResult,
                    tool_call_id: "call-dup".to_owned(),
                    tool_name: "bash".to_owned(),
                    content: vec![ContentBlock::Text(TextContent {
                        text: stored_output.to_owned(),
                        text_signature: None,
                    })],
                    details: None,
                    usage: None,
                    added_tool_names: Vec::new(),
                    structured_content: None,
                    nested_calls: None,
                    is_error: false,
                    duration_ms: Some(1),
                    timestamp: 0,
                }],
                new_messages: Vec::new(),
                preamble: Vec::new(),
                start_messages: Vec::new(),
                turns: 1,
                aborted: false,
                usage_total: 0,
                will_retry: false,
            }),
        });
        bridge
            .take_tool_updates()
            .into_iter()
            .map(|update| update.2)
            .collect()
    }

    // End → delta → End: the second render records the NEW signature, so a
    // persisted result equal to the block is still skipped (not replayed a
    // second time) ...
    let mut bridge = WorkerEventBridgeProbe::new();
    render(&mut bridge, "first");
    restream_delta(&mut bridge);
    render(&mut bridge, "second");
    assert_eq!(
        bridge.take_tool_updates().len(),
        2,
        "both renders reach the block"
    );
    assert!(
        settle(&mut bridge, "second").is_empty(),
        "the block already shows the second render: no replay"
    );

    // ... while the persisted FIRST result must replay: the settle replay
    // compares the stored result against the new signature, so the stale
    // first attempt is never assumed to be on screen.
    let mut bridge = WorkerEventBridgeProbe::new();
    render(&mut bridge, "first");
    restream_delta(&mut bridge);
    render(&mut bridge, "second");
    assert_eq!(bridge.take_tool_updates().len(), 2);
    assert_eq!(
        settle(&mut bridge, "first"),
        vec!["first".to_owned()],
        "a persisted result the block does not show must be replayed"
    );

    // A delta with no second End still invalidates the rendered signature:
    // the settle replay re-publishes the persisted result instead of
    // inheriting the superseded attempt's skip decision.
    let mut bridge = WorkerEventBridgeProbe::new();
    render(&mut bridge, "first");
    restream_delta(&mut bridge);
    assert_eq!(bridge.take_tool_updates().len(), 1);
    assert_eq!(
        settle(&mut bridge, "first"),
        vec!["first".to_owned()],
        "the delta re-stream alone must drop the rendered signature"
    );
}

/// A re-streamed attempt can begin with `toolcall_start` and then die without
/// a second `toolcall_end` (aborted/retried stream). The first attempt's
/// `ToolExecutionEnd` render is no longer trustworthy, so `ToolCallStart`
/// drops its signature. Even after the call is re-confirmed by a new
/// `ToolExecutionStart` and executed again, that attempt never reaches
/// `ToolExecutionEnd` and records no new signature: the settle replay must
/// re-publish the persisted result instead of inheriting the old block's skip
/// decision. Deleting the `rendered_calls.remove` in the `ToolCallStart` arm
/// makes the stale signature match and the replay wrongly skip.
#[test]
fn agent_end_after_a_toolcall_start_restream_without_end_replays() {
    use pir::agent::agent_loop::{AgentEvent, LoopResult};
    use pir::agent::tool_batch::ToolExecutionEvent;
    use pir::ai::types::{
        AssistantMessage, AssistantMessageEvent, ContentBlock, Context, TextContent, ToolCall,
        ToolResultMessage, ToolResultRole,
    };
    use pir::tui::terminal::WorkerEventBridgeProbe;

    fn call() -> ToolCall {
        ToolCall {
            id: "call-restart".to_owned(),
            name: "bash".to_owned(),
            arguments: [("x".to_owned(), json!(1))].into_iter().collect(),
            thought_signature: None,
            namespace: None,
            arguments_error: None,
        }
    }

    /// A `tool_execution_start` with finalized args: the handler confirms
    /// them as authoritative.
    fn execution_start(bridge: &mut WorkerEventBridgeProbe) {
        bridge.handle(AgentEvent::ToolExecutionStart {
            turn: 0,
            event: ToolExecutionEvent::Start {
                index: 0,
                call_id: "call-restart".to_owned(),
                tool_name: "bash".to_owned(),
                parent_call_id: None,
            },
            args: json!({ "x": 1 }),
        });
    }

    fn execution_end(bridge: &mut WorkerEventBridgeProbe, output: &str) {
        bridge.handle(AgentEvent::ToolExecutionEnd {
            turn: 0,
            event: ToolExecutionEvent::End {
                index: 0,
                call_id: "call-restart".to_owned(),
                tool_name: "bash".to_owned(),
                is_error: false,
                duration_ms: Some(1),
                parent_call_id: None,
            },
            result: json!({ "content": [{ "type": "text", "text": output }] }),
        });
    }

    fn stored(output: &str) -> ToolResultMessage {
        ToolResultMessage {
            role: ToolResultRole::ToolResult,
            tool_call_id: "call-restart".to_owned(),
            tool_name: "bash".to_owned(),
            content: vec![ContentBlock::Text(TextContent {
                text: output.to_owned(),
                text_signature: None,
            })],
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            structured_content: None,
            nested_calls: None,
            is_error: false,
            duration_ms: Some(1),
            timestamp: 0,
        }
    }

    let mut bridge = WorkerEventBridgeProbe::new();
    // First attempt: start confirms {"x":1}, end renders "one" and records the
    // block's signature (with confirmed arguments).
    execution_start(&mut bridge);
    execution_end(&mut bridge, "one");
    let rendered = bridge.take_tool_updates();
    assert_eq!(rendered.len(), 1, "the first end renders the block");
    assert_eq!(rendered[0].2, "one");

    // The provider re-streams the same call id: `ToolCallStart` invalidates
    // the previous attempt's render signature and arg confirmation.
    let mut partial = AssistantMessage::default();
    partial.content.push(ContentBlock::ToolCall(call()));
    bridge.handle(AgentEvent::StreamEvent {
        turn: 0,
        event: AssistantMessageEvent::ToolCallStart {
            content_index: 0,
            partial: std::sync::Arc::new(partial),
        },
    });

    // The call executes again with the same (re-confirmed) args, but this
    // attempt never reaches `ToolExecutionEnd`: no new signature is recorded.
    execution_start(&mut bridge);
    assert!(
        bridge.take_tool_updates().is_empty(),
        "the re-confirmed start alone renders no result block"
    );

    // The persisted result equals the old render's output, but that signature
    // was invalidated: the settle replay must publish the result again.
    bridge.handle(AgentEvent::AgentEnd {
        result: std::sync::Arc::new(LoopResult {
            terminal: AssistantMessage::default(),
            context: std::sync::Arc::new(Context::default()),
            tool_results: vec![stored("one")],
            new_messages: Vec::new(),
            preamble: Vec::new(),
            start_messages: Vec::new(),
            turns: 1,
            aborted: false,
            usage_total: 0,
            will_retry: false,
        }),
    });
    let replay: Vec<String> = bridge
        .take_tool_updates()
        .into_iter()
        .map(|update| update.2)
        .collect();
    assert_eq!(
        replay,
        vec!["one".to_owned()],
        "a restarted call without a second End must not inherit the old render signature"
    );
}

/// A delta after `toolcall_end` means the id streamed again, so the finalized
/// arguments are no longer authoritative for the execution that follows.
/// When the resulting `ToolExecutionStart` carries null args (the cache is the
/// only source) it cannot re-confirm them, and the block renders with
/// UNCONFIRMED arguments. The settle replay must then re-publish the persisted
/// result even though its output matches what the block shows. Deleting the
/// `authoritative_args.remove` in the `ToolCallDelta` arm keeps the old
/// confirmation and the replay wrongly skips.
#[test]
fn agent_end_after_delta_past_toolcall_end_leaves_args_unconfirmed() {
    use pir::agent::agent_loop::{AgentEvent, LoopResult};
    use pir::agent::tool_batch::ToolExecutionEvent;
    use pir::ai::types::{
        AssistantMessage, AssistantMessageEvent, ContentBlock, Context, TextContent, ToolCall,
        ToolResultMessage, ToolResultRole,
    };
    use pir::tui::terminal::WorkerEventBridgeProbe;

    fn call() -> ToolCall {
        ToolCall {
            id: "call-delta".to_owned(),
            name: "bash".to_owned(),
            arguments: [("x".to_owned(), json!(1))].into_iter().collect(),
            thought_signature: None,
            namespace: None,
            arguments_error: None,
        }
    }

    fn stored(output: &str) -> ToolResultMessage {
        ToolResultMessage {
            role: ToolResultRole::ToolResult,
            tool_call_id: "call-delta".to_owned(),
            tool_name: "bash".to_owned(),
            content: vec![ContentBlock::Text(TextContent {
                text: output.to_owned(),
                text_signature: None,
            })],
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            structured_content: None,
            nested_calls: None,
            is_error: false,
            duration_ms: Some(1),
            timestamp: 0,
        }
    }

    let mut bridge = WorkerEventBridgeProbe::new();
    // `toolcall_end` finalizes {"x":1} and confirms the arguments.
    bridge.handle(AgentEvent::StreamEvent {
        turn: 0,
        event: AssistantMessageEvent::ToolCallEnd {
            content_index: 0,
            tool_call: call(),
            partial: std::sync::Arc::new(AssistantMessage::default()),
        },
    });

    // A later delta for the same id: the attempt is streaming again, which
    // drops the earlier confirmation.
    let mut partial = AssistantMessage::default();
    partial.content.push(ContentBlock::ToolCall(call()));
    bridge.handle(AgentEvent::StreamEvent {
        turn: 0,
        event: AssistantMessageEvent::ToolCallDelta {
            content_index: 0,
            delta: String::new(),
            partial: std::sync::Arc::new(partial),
        },
    });

    // The execution start carries no args, so it cannot re-confirm them: the
    // cached snapshot is forwarded, but the block renders unconfirmed.
    bridge.handle(AgentEvent::ToolExecutionStart {
        turn: 0,
        event: ToolExecutionEvent::Start {
            index: 0,
            call_id: "call-delta".to_owned(),
            tool_name: "bash".to_owned(),
            parent_call_id: None,
        },
        args: serde_json::Value::Null,
    });
    bridge.handle(AgentEvent::ToolExecutionEnd {
        turn: 0,
        event: ToolExecutionEvent::End {
            index: 0,
            call_id: "call-delta".to_owned(),
            tool_name: "bash".to_owned(),
            is_error: false,
            duration_ms: Some(1),
            parent_call_id: None,
        },
        result: json!({ "content": [{ "type": "text", "text": "one" }] }),
    });
    let rendered = bridge.take_tool_updates();
    assert_eq!(rendered.len(), 1, "the end renders the block");
    assert_eq!(rendered[0].2, "one");

    // The persisted result matches the block's output, but the block's args
    // were never re-confirmed: the settle replay must publish again.
    bridge.handle(AgentEvent::AgentEnd {
        result: std::sync::Arc::new(LoopResult {
            terminal: AssistantMessage::default(),
            context: std::sync::Arc::new(Context::default()),
            tool_results: vec![stored("one")],
            new_messages: Vec::new(),
            preamble: Vec::new(),
            start_messages: Vec::new(),
            turns: 1,
            aborted: false,
            usage_total: 0,
            will_retry: false,
        }),
    });
    let replay: Vec<String> = bridge
        .take_tool_updates()
        .into_iter()
        .map(|update| update.2)
        .collect();
    assert_eq!(
        replay,
        vec!["one".to_owned()],
        "a delta after toolcall_end must leave the executed call's args unconfirmed"
    );
}

/// `TurnEnd` already owns the loop's finalized assistant message behind an
/// `Arc`; the worker must forward that handle (the transcript entry keeps it)
/// instead of deep-cloning text/tool-call arguments for every turn. A
/// registered markdown transformer is the only path that takes a private copy,
/// inside the event loop.
#[test]
fn turn_end_forwards_the_loops_shared_assistant_message() {
    use pir::agent::agent_loop::AgentEvent;
    use pir::ai::types::{AssistantMessage, ContentBlock, TextContent};
    use pir::tui::terminal::WorkerEventBridgeProbe;

    let mut bridge = WorkerEventBridgeProbe::new();
    let mut message = AssistantMessage::default();
    message.content.push(ContentBlock::Text(TextContent {
        text: "streamed answer".to_owned(),
        text_signature: None,
    }));
    let message = std::sync::Arc::new(message);
    bridge.handle(AgentEvent::TurnEnd {
        turn: 1,
        message: std::sync::Arc::clone(&message),
        tool_results: std::sync::Arc::from(Vec::new()),
    });

    let done = bridge
        .take_assistant_done()
        .expect("TurnEnd emits AssistantDone");
    assert!(
        std::sync::Arc::ptr_eq(&done, &message),
        "the worker must forward the loop's message Arc, not a deep clone"
    );
}

/// A background call's persisted tool result is the synthesized PLACEHOLDER.
/// The TUI card is flipped by `SessionEvent::BackgroundToolEnd`; the
/// `AgentEnd` replay must not overwrite a real completion (or re-open the
/// pending phase) with that placeholder. `ToolExecutionEnd` already skips the
/// `details.background` marker; this pins the same rule on the run-settle
/// replay through the REAL worker handler.
#[test]
fn agent_end_does_not_replay_a_background_placeholder_result() {
    use pir::agent::agent_loop::{AgentEvent, LoopResult};
    use pir::ai::types::{
        AssistantMessage, ContentBlock, Context, TextContent, ToolResultMessage, ToolResultRole,
    };
    use pir::tui::terminal::WorkerEventBridgeProbe;

    let mut bridge = WorkerEventBridgeProbe::new();
    bridge.handle(AgentEvent::AgentEnd {
        result: std::sync::Arc::new(LoopResult {
            terminal: AssistantMessage::default(),
            context: std::sync::Arc::new(Context::default()),
            tool_results: vec![
                ToolResultMessage {
                    role: ToolResultRole::ToolResult,
                    tool_call_id: "call-bg".to_owned(),
                    tool_name: "bash".to_owned(),
                    content: vec![ContentBlock::Text(TextContent {
                        text: "Tool 'bash' is running in the background (callId: call-bg). Its result will arrive as a separate message; do not wait for it.".to_owned(),
                        text_signature: None,
                    })],
                    details: Some(json!({
                        "background": true,
                        "callId": "call-bg",
                        "toolName": "bash"
                    })),
                    usage: None,
                    added_tool_names: Vec::new(),
                    structured_content: None,
                    nested_calls: None,
                    is_error: false,
                    duration_ms: None,
                    timestamp: 0,
                },
                ToolResultMessage {
                    role: ToolResultRole::ToolResult,
                    tool_call_id: "call-fg".to_owned(),
                    tool_name: "bash".to_owned(),
                    content: vec![ContentBlock::Text(TextContent {
                        text: "foreground done".to_owned(),
                        text_signature: None,
                    })],
                    details: None,
                    usage: None,
                    added_tool_names: Vec::new(),
                    structured_content: None,
                    nested_calls: None,
                    is_error: false,
                    duration_ms: Some(3),
                    timestamp: 0,
                },
            ],
            new_messages: Vec::new(),
            preamble: Vec::new(),
            start_messages: Vec::new(),
            turns: 1,
            aborted: false,
            usage_total: 0,
            will_retry: false,
        }),
    });

    let updates = bridge.take_tool_updates();
    assert_eq!(
        updates.len(),
        1,
        "only the real result is replayed: {updates:?}"
    );
    assert_eq!(updates[0].0.as_deref(), Some("call-fg"));
}

/// A background completion is the TUI's only "result arrived" signal (the
/// turn ended on a placeholder). The production session-event bridge must
/// turn `BackgroundToolEnd` into the same `ToolUpdate` a foreground result
/// uses, carrying the REAL output so the card flips in place.
#[test]
fn background_tool_end_bridge_reports_the_real_output() {
    use pir::agent_session::SessionEvent;
    use pir::tui::terminal::SessionEventBridgeProbe;

    let mut probe = SessionEventBridgeProbe::new();
    probe.handle(SessionEvent::BackgroundToolEnd {
        call_id: "call-bg".to_owned(),
        tool_name: "subagent".to_owned(),
        parent_call_id: None,
        is_error: false,
        duration_ms: Some(12),
        output: "CHILD_DONE".to_owned(),
        images: Vec::new(),
        details: Some(json!({ "mode": "single" })),
        structured_content: None,
        usage: None,
    });

    let updates = probe.take_tool_updates();
    assert_eq!(
        updates,
        vec![(Some("call-bg".to_owned()), "CHILD_DONE".to_owned(), false)],
        "the bridge must update the placeholder card with the real result"
    );
}

/// The two maps are keyed independently: `remove_raw` only drops the raw
/// fallback buffer of the finished call, never another call's entries.
#[test]
fn tool_arg_cache_tracks_calls_independently() {
    use pir::tui::terminal::ToolArgCache;

    let mut cache = ToolArgCache::new();
    cache.insert("a", json!({ "n": 1 }));
    cache.insert("b", json!({ "n": 2 }));
    cache.raw_buffer("a").push('{');
    cache.raw_buffer("b").push('{');
    assert_eq!(cache.len(), 4);

    cache.remove_raw("a");
    assert_eq!(cache.raw_len(), 1);
    assert_eq!(cache.get("a"), Some(&json!({ "n": 1 })));
    assert_eq!(cache.get("b"), Some(&json!({ "n": 2 })));

    cache.clear();
    assert!(cache.is_empty());
}

// ---------------------------------------------------------------------------
// FIX-B05: Windows console QuickEdit is cleared and restored
// ---------------------------------------------------------------------------

/// `disable_windows_quick_edit` clears `ENABLE_QUICK_EDIT_MODE` on the console
/// input handle and `restore_windows_quick_edit` puts the captured mode back.
/// A redirected stdin / no console is the documented skip (CI); a console
/// that already has QuickEdit off has nothing to restore.
#[cfg(windows)]
#[test]
fn windows_quick_edit_is_cleared_and_restored() {
    use crossterm_winapi::{ConsoleMode, Handle, HandleType};
    use pir::tui::stdin_buffer::{disable_windows_quick_edit, restore_windows_quick_edit};

    const ENABLE_QUICK_EDIT_MODE: u32 = 0x0040;

    let Ok(handle) = Handle::new(HandleType::InputHandle) else {
        return;
    };
    let console = ConsoleMode::from(handle);
    let Ok(before) = console.mode() else {
        return;
    };
    if before & ENABLE_QUICK_EDIT_MODE == 0 {
        // Windows Terminal / redirected console: nothing to disable, and the
        // restore must stay a safe no-op.
        assert!(!disable_windows_quick_edit());
        restore_windows_quick_edit();
        return;
    }

    assert!(disable_windows_quick_edit());
    let during = console.mode().expect("console mode after disable");
    assert_eq!(
        during & ENABLE_QUICK_EDIT_MODE,
        0,
        "QuickEdit bit cleared while the TUI runs"
    );

    restore_windows_quick_edit();
    let after = console.mode().expect("console mode after restore");
    assert_eq!(
        after & ENABLE_QUICK_EDIT_MODE,
        ENABLE_QUICK_EDIT_MODE,
        "QuickEdit bit restored after cleanup"
    );
}

// ---------------------------------------------------------------------------
// Bug 6: an all-whitespace composer must not panic on submit
// ---------------------------------------------------------------------------

/// `trim_in_place` derived `start` from the original length and `end` from the
/// trimmed tail; for whitespace-only text `start == text.len()` and `end == 0`.
/// The old order truncated to `end` first (emptying the buffer) and then ran
/// `drain(..start)` on the empty string, which panics with "range end index out
/// of range". Typing spaces and pressing Enter killed the TUI.
#[test]
fn submitting_whitespace_only_text_is_a_no_op() {
    for whitespace in [" ", "   ", "\t", "\n", "\n\n", " \t\n \n "] {
        let editor = Editor::new();
        editor.set_text(whitespace);
        assert_eq!(
            editor.submit(),
            None,
            "whitespace-only submit must yield no prompt, not a panic: {whitespace:?}"
        );
    }

    // Surrounding whitespace on real content still trims on both sides.
    let editor = Editor::new();
    editor.set_text("  hello world \n\t");
    assert_eq!(editor.submit().as_deref(), Some("hello world"));
}

// ---------------------------------------------------------------------------
// `!` bash: an Esc'd pending block is settled before the next submission
// ---------------------------------------------------------------------------

/// A pending `!` block exactly as `handle_bash` pushes it.
fn user_bash_block(
    command: &str,
    exclude_from_context: bool,
    output: &str,
    pending: bool,
) -> ChatEntry {
    ChatEntry::ToolExecution {
        call_id: None,
        tool_name: "bash".to_string(),
        args: Arc::new(json!({
            "command": command,
            "userBash": true,
            "excludeFromContext": exclude_from_context,
        })),
        output: Arc::from(output),
        is_error: false,
        blocked: false,
        duration_ms: None,
        pending,
        details: None,
        started_at: None,
        preview: None,
        images: Arc::new(Vec::new()),
    }
}

/// A model-issued bash card: `call_id` is always present, so it is not a
/// user-bash block even while pending.
fn model_bash_block(output: &str, pending: bool) -> ChatEntry {
    ChatEntry::ToolExecution {
        call_id: Some("call-model-1".to_string()),
        tool_name: "bash".to_string(),
        args: Arc::new(json!({ "command": "cargo test" })),
        output: Arc::from(output),
        is_error: false,
        blocked: false,
        duration_ms: None,
        pending,
        details: None,
        started_at: None,
        preview: None,
        images: Arc::new(Vec::new()),
    }
}

fn pending_user_bash_indices(entries: &[ChatEntry]) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            matches!(
                entry,
                ChatEntry::ToolExecution { call_id: None, tool_name, pending: true, .. }
                    if tool_name == "bash"
            )
        })
        .map(|(index, _)| index)
        .collect()
}

/// Esc aborts a `!` command by clearing `bash_running` only; the block stays
/// `pending:true` until the worker completion lands. Submitting the next `!`
/// before that completion claims a new request id, so the old completion is
/// dropped as stale and the block would render `Running…` forever. The
/// settlement helper must give that block a terminal, explicitly cancelled
/// state — and leave every other entry alone.
#[test]
fn settle_orphan_user_bash_cancels_the_abandoned_block_only() {
    let mut entries = vec![
        ChatEntry::User("keep going".to_string()),
        user_bash_block("sleep 100", true, "partial line\n", true),
        model_bash_block("model output", true),
        user_bash_block("echo done", false, "done\n", false),
        ChatEntry::Notice {
            kind: NoticeKind::Status,
            text: "Aborting bash command…".to_string(),
        },
    ];

    let settled = pir::tui::terminal::settle_orphan_user_bash(&mut entries);
    assert_eq!(
        settled,
        Some(1),
        "only the pending user-bash block is settled"
    );

    match &entries[1] {
        ChatEntry::ToolExecution {
            pending,
            output,
            is_error,
            args,
            ..
        } => {
            assert!(
                !*pending,
                "the abandoned block must leave the Running state"
            );
            assert!(
                output.contains("partial line"),
                "output streamed before the abort survives: {output:?}"
            );
            assert!(
                output.contains("Command cancelled."),
                "an explicit cancelled tail is appended: {output:?}"
            );
            assert!(!*is_error, "a user cancellation is not a tool failure");
            assert_eq!(
                args.get("cancelled"),
                Some(&json!(true)),
                "the dedicated bash block paints its (cancelled) tail from this marker"
            );
            assert_eq!(args.get("command"), Some(&json!("sleep 100")));
            assert_eq!(
                args.get("excludeFromContext"),
                Some(&json!(true)),
                "the `!!` display marker survives the settlement"
            );
        }
        other => panic!("expected the abandoned user-bash block, got {other:?}"),
    }

    // A pending model-issued bash card carries a provider call id: untouched.
    match &entries[2] {
        ChatEntry::ToolExecution {
            pending,
            output,
            args,
            ..
        } => {
            assert!(*pending, "model bash cards are never settled here");
            assert_eq!(&**output, "model output");
            assert_eq!(args.get("cancelled"), None);
        }
        other => panic!("expected the model bash card, got {other:?}"),
    }

    // An already settled user block keeps its real result.
    match &entries[3] {
        ChatEntry::ToolExecution {
            pending,
            output,
            args,
            ..
        } => {
            assert!(!*pending);
            assert_eq!(&**output, "done\n", "a finished block is not touched");
            assert_eq!(args.get("cancelled"), None);
        }
        other => panic!("expected the settled user-bash block, got {other:?}"),
    }

    // Nothing pending remains, so a second sweep is a no-op.
    assert_eq!(
        pir::tui::terminal::settle_orphan_user_bash(&mut entries),
        None
    );
}

/// A pre-fix transcript can already hold SEVERAL abandoned pending `!` blocks.
/// At runtime the single live bash slot never produces more than one, so the
/// settle targets only the TAIL-most block: older history must keep its own
/// payload (its streamed output, no cancellation marker), and each later `!`
/// submission settles exactly one more from the tail, so repeated submissions
/// converge instead of the old orphans being mutated on every pass.
#[test]
fn settle_orphan_user_bash_settles_only_the_tail_orphan() {
    let mut entries = vec![
        ChatEntry::User("legacy turn".to_string()),
        user_bash_block("sleep 1", false, "old partial\n", true),
        ChatEntry::User("next turn".to_string()),
        user_bash_block("sleep 2", false, "", true),
        // A pending model card sits BEHIND the tail orphan: it carries a call
        // id and is never eligible, so the tail-most user-bash is index 3.
        model_bash_block("model output", true),
    ];

    assert_eq!(
        pir::tui::terminal::settle_orphan_user_bash(&mut entries),
        Some(3),
        "the tail-most pending user-bash is the one settled"
    );
    match &entries[3] {
        ChatEntry::ToolExecution {
            pending,
            output,
            args,
            ..
        } => {
            assert!(!*pending, "the tail orphan leaves the Running state");
            assert_eq!(&**output, "Command cancelled.");
            assert_eq!(args.get("cancelled"), Some(&json!(true)));
        }
        other => panic!("expected the settled tail orphan, got {other:?}"),
    }

    // The OLDER orphan is untouched: still pending, its streamed output
    // unmodified, and no cancellation marker was written.
    match &entries[1] {
        ChatEntry::ToolExecution {
            pending,
            output,
            args,
            ..
        } => {
            assert!(*pending, "only the tail orphan is settled");
            assert_eq!(&**output, "old partial\n");
            assert_eq!(args.get("cancelled"), None);
            assert_eq!(args.get("command"), Some(&json!("sleep 1")));
        }
        other => panic!("expected the untouched older orphan, got {other:?}"),
    }
    // The model card behind the tail orphan is untouched too.
    match &entries[4] {
        ChatEntry::ToolExecution { pending, .. } => assert!(*pending),
        other => panic!("expected the pending model card, got {other:?}"),
    }

    // The next submission settles the remaining (now tail-most) orphan and
    // appends its own pending block: the legacy leftovers converge one per
    // submission.
    let settled = pir::tui::terminal::begin_user_bash_block(&mut entries, "echo fresh", false);
    assert_eq!(settled, Some(1));
    assert_eq!(
        pending_user_bash_indices(&entries),
        vec![5],
        "only the new command's block may remain pending"
    );
}

/// The submission path: settle the orphan FIRST, then append the new pending
/// block — the order that keeps the old block from staying `Running…` when
/// its completion is discarded by the request-id mismatch.
#[test]
fn begin_user_bash_block_settles_the_orphan_and_pushes_the_new_command() {
    let mut entries = vec![
        ChatEntry::User("try again".to_string()),
        user_bash_block("sleep 100", false, "", true),
    ];

    let settled = pir::tui::terminal::begin_user_bash_block(&mut entries, "printf next", false);
    assert_eq!(
        settled,
        Some(1),
        "the helper reports the settled index for cache invalidation"
    );

    match &entries[1] {
        ChatEntry::ToolExecution {
            pending,
            output,
            args,
            ..
        } => {
            assert!(!*pending);
            assert_eq!(
                &**output, "Command cancelled.",
                "an empty block gets the cancelled tail"
            );
            assert_eq!(args.get("cancelled"), Some(&json!(true)));
        }
        other => panic!("expected the abandoned user-bash block, got {other:?}"),
    }

    // The new command still creates its own pending block after the settled one.
    assert_eq!(entries.len(), 3);
    assert_eq!(
        pending_user_bash_indices(&entries),
        vec![2],
        "exactly one pending user-bash block remains: the new one"
    );
    match &entries[2] {
        ChatEntry::ToolExecution {
            call_id,
            tool_name,
            args,
            output,
            pending,
            is_error,
            ..
        } => {
            assert!(call_id.is_none());
            assert_eq!(tool_name.as_str(), "bash");
            assert!(*pending);
            assert!(!*is_error);
            assert!(output.is_empty(), "the new block starts with no output");
            assert_eq!(args.get("command"), Some(&json!("printf next")));
            assert_eq!(args.get("userBash"), Some(&json!(true)));
            assert_eq!(args.get("excludeFromContext"), Some(&json!(false)));
            assert_eq!(args.get("cancelled"), None);
        }
        other => panic!("expected the new pending user-bash block, got {other:?}"),
    }
}

/// With no orphan in the transcript the helper only creates the new block and
/// reports no settlement; `!!` forwards its exclude-from-context marker.
#[test]
fn begin_user_bash_block_without_an_orphan_only_creates_the_block() {
    let mut entries = vec![ChatEntry::User("hello".to_string())];

    let settled = pir::tui::terminal::begin_user_bash_block(&mut entries, "pwd", true);
    assert_eq!(settled, None, "nothing to settle");

    assert_eq!(entries.len(), 2);
    assert_eq!(pending_user_bash_indices(&entries), vec![1]);
    match &entries[1] {
        ChatEntry::ToolExecution { args, .. } => {
            assert_eq!(args.get("command"), Some(&json!("pwd")));
            assert_eq!(args.get("excludeFromContext"), Some(&json!(true)));
            assert_eq!(args.get("cancelled"), None);
        }
        other => panic!("expected the new pending user-bash block, got {other:?}"),
    }
}

/// Providers that derive call ids from a per-message index reuse them across
/// turns. A new call must not overwrite the settled card of an earlier call:
/// the pending upsert appends a fresh block and repoints the index map.
#[test]
fn upsert_pending_tool_entry_does_not_overwrite_a_settled_same_id_card() {
    use pir::tui::terminal::upsert_pending_tool_entry;

    let mut entries = vec![ChatEntry::ToolExecution {
        call_id: Some("call-reuse".to_owned()),
        tool_name: "bash".to_owned(),
        args: Arc::new(json!({ "command": "old" })),
        output: Arc::from("old output"),
        is_error: false,
        blocked: false,
        duration_ms: Some(1),
        pending: false,
        details: None,
        started_at: None,
        preview: None,
        images: Arc::new(Vec::new()),
    }];
    let mut tool_entries = std::collections::HashMap::new();
    tool_entries.insert("call-reuse".to_owned(), 0);

    upsert_pending_tool_entry(
        &mut entries,
        &mut tool_entries,
        "call-reuse",
        "read",
        Some(json!({ "path": "new.txt" })),
    );

    assert_eq!(entries.len(), 2, "a reused id must append a new card");
    assert_eq!(tool_entries.get("call-reuse"), Some(&1));
    match &entries[0] {
        ChatEntry::ToolExecution {
            args,
            output,
            pending,
            ..
        } => {
            assert_eq!(args.get("command"), Some(&json!("old")));
            assert_eq!(output.as_ref(), "old output");
            assert!(!pending);
        }
        other => panic!("expected the settled card, got {other:?}"),
    }
    match &entries[1] {
        ChatEntry::ToolExecution {
            tool_name,
            args,
            pending,
            ..
        } => {
            assert_eq!(tool_name, "read");
            assert_eq!(args.get("path"), Some(&json!("new.txt")));
            assert!(pending);
        }
        other => panic!("expected the new pending card, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Tool-render digest cache + background completion (terminal::actions)
// ---------------------------------------------------------------------------

/// A settled extension-renderer card, shaped exactly like
/// `render_tool_entry`'s `ChatEntry::Raw` result (cached lines + provenance).
fn rendered_tool_card(
    call_id: &str,
    tool_name: &str,
    args: serde_json::Value,
    output: &str,
) -> ChatEntry {
    ChatEntry::Raw {
        call_id: Some(call_id.to_owned()),
        lines: vec![format!("{tool_name}: {output}")],
        render: Some(RawRender::Tool(RawToolRender {
            call_id: Some(call_id.to_owned()),
            tool_name: tool_name.to_owned(),
            args: Arc::new(args),
            output: Arc::from(output),
            is_error: false,
            blocked: false,
            details: None,
            expanded: false,
            width: 80,
            theme_generation: 0,
            shell: None,
            pending: false,
            images: Arc::new(Vec::new()),
            image_lines: Arc::new(Vec::new()),
        })),
    }
}

/// `install_tool_render`'s digest fast path must not answer with a digest that
/// belongs to an EARLIER block of the same call id. A provider that reuses a
/// settled call id gets a fresh pending card from `upsert_pending_tool_entry`;
/// the final `ToolUpdate` (identical renderer inputs, so the same digest) must
/// still render and settle that card instead of being skipped and leaving it
/// empty.
#[test]
fn reused_call_id_with_identical_digest_settles_the_new_card() {
    use pir::tui::terminal::{
        install_rendered_tool_entry, unchanged_tool_block, upsert_pending_tool_entry,
        ToolRenderDigests,
    };

    let mut entries = Vec::new();
    let mut tool_entries = std::collections::HashMap::new();
    let mut digests = ToolRenderDigests::new();
    let args = json!({ "command": "date" });
    // Identical renderer inputs for both calls of the reused id.
    let digest = 0xDEAD_BEEF_u64;

    // Turn 1: pending card -> the renderer's result (settled Raw block).
    upsert_pending_tool_entry(
        &mut entries,
        &mut tool_entries,
        "call-reused",
        "bash",
        Some(args.clone()),
    );
    let index = install_rendered_tool_entry(
        &mut entries,
        &mut tool_entries,
        &mut digests,
        Some("call-reused".to_owned()),
        rendered_tool_card(
            "call-reused",
            "bash",
            args.clone(),
            "Mon Jan  1 00:00:00 UTC",
        ),
        Some(digest),
        false,
    );
    assert_eq!(index, 0);
    assert_eq!(digests.get("call-reused"), Some(&(0, digest)));

    // The provider reuses the id: a NEW pending card is appended and the map
    // repoints at it (the settled card above stays as history).
    let upserted = upsert_pending_tool_entry(
        &mut entries,
        &mut tool_entries,
        "call-reused",
        "bash",
        Some(args.clone()),
    );
    assert_eq!(upserted, None, "a settled same-id card is never reused");
    assert_eq!(tool_entries.get("call-reused"), Some(&1));

    // Same digest, different block: the cached entry belongs to block 0 and
    // must not answer for block 1.
    assert_eq!(
        unchanged_tool_block(&entries, &tool_entries, &digests, "call-reused", digest),
        None,
        "a digest cached for the earlier block must not skip the new card's update"
    );

    // The final ToolUpdate: the renderer runs and its result settles the new
    // card (what `install_tool_render` does once the gate misses).
    let index = install_rendered_tool_entry(
        &mut entries,
        &mut tool_entries,
        &mut digests,
        Some("call-reused".to_owned()),
        rendered_tool_card("call-reused", "bash", args, "Mon Jan  1 00:00:00 UTC"),
        Some(digest),
        false,
    );
    assert_eq!(index, 1);
    assert_eq!(digests.get("call-reused"), Some(&(1, digest)));
    match &entries[1] {
        ChatEntry::Raw {
            lines,
            render: Some(RawRender::Tool(tool)),
            ..
        } => {
            assert_eq!(lines, &vec!["bash: Mon Jan  1 00:00:00 UTC".to_owned()]);
            assert!(!tool.pending, "the final update settles the new card");
        }
        other => panic!("expected the settled renderer card, got {other:?}"),
    }

    // The fast path still answers for the block the digest now belongs to
    // (the normal same-block case keeps its one-compare skip).
    assert_eq!(
        unchanged_tool_block(&entries, &tool_entries, &digests, "call-reused", digest),
        Some(1)
    );
}

/// A background completion lands as `ToolUpdate { args: {"background": true},
/// partial: false }` (input_batch's session-event bridge). With a registered
/// tool renderer the block is a `ChatEntry::Raw`, so the marker must be
/// replaced by the block's real arguments BEFORE the renderer runs: the
/// painted output and the Raw provenance both keep the actual command.
#[test]
fn background_completion_with_a_custom_renderer_keeps_the_real_args() {
    use pir::tui::terminal::{
        install_rendered_tool_entry, tool_update_display_args, ToolRenderDigests,
    };

    let real_args = json!({ "command": "sleep 30" });
    let mut entries = vec![ChatEntry::Raw {
        call_id: Some("call-bg".to_owned()),
        lines: vec!["bash: sleep 30".to_owned()],
        render: Some(RawRender::Tool(RawToolRender {
            call_id: Some("call-bg".to_owned()),
            tool_name: "bash".to_owned(),
            args: Arc::new(real_args.clone()),
            output: Arc::from(""),
            is_error: false,
            blocked: false,
            details: None,
            expanded: false,
            width: 80,
            theme_generation: 0,
            shell: None,
            pending: true,
            images: Arc::new(Vec::new()),
            image_lines: Arc::new(Vec::new()),
        })),
    }];
    let mut tool_entries = std::collections::HashMap::from([("call-bg".to_owned(), 0)]);
    let mut digests = ToolRenderDigests::new();
    let marker = json!({ "background": true });

    // What the renderer request (and therefore the Raw provenance) sees: the
    // block's real streamed command, never the marker.
    let display = tool_update_display_args(&entries, &tool_entries, Some("call-bg"), &marker);
    assert_eq!(
        display, real_args,
        "the completion marker must not replace the real command"
    );

    // Ordinary payloads pass through, and a marker with no block to inherit
    // stays untouched.
    let plain = json!({ "command": "ls" });
    assert_eq!(
        tool_update_display_args(&entries, &tool_entries, Some("call-bg"), &plain),
        plain
    );
    assert_eq!(
        tool_update_display_args(&entries, &tool_entries, Some("call-unknown"), &marker),
        marker
    );

    // The renderer's settled result is installed with the real args: the Raw
    // provenance keeps the command (never the marker).
    let index = install_rendered_tool_entry(
        &mut entries,
        &mut tool_entries,
        &mut digests,
        Some("call-bg".to_owned()),
        rendered_tool_card("call-bg", "bash", display, "exit 0"),
        Some(1),
        false,
    );
    assert_eq!(index, 0);
    match &entries[0] {
        ChatEntry::Raw {
            render: Some(RawRender::Tool(tool)),
            ..
        } => {
            assert_eq!(
                tool.args.as_ref(),
                &real_args,
                "provenance keeps the real args"
            );
            assert!(!tool.pending);
        }
        other => panic!("expected the settled renderer card, got {other:?}"),
    }
}
