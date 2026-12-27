//! Hook-coverage gates for the native plugin surface.
//!
//! Three kinds of checks live here:
//!
//! 1. **Documentation gate** — `docs/hooks.md` declares the wired and
//!    unsupported native events in marker blocks. Those blocks must match
//!    `pir::plugins::coverage` exactly, and every upstream `ExtensionEvent`
//!    name must be accounted for (wired or explicitly unsupported). A hook
//!    that is added to the dispatcher without updating the doc (or removed
//!    from the doc without removing the wiring) fails here instead of
//!    silently regressing.
//! 2. **Static emit-site gate** — every name in `WIRED_NATIVE_EVENTS` must
//!    have at least one plausible dispatch site in non-test `src/**/*.rs`
//!    (an emit helper call or a direct `PluginEvent::new`, beside the exact
//!    event-name literal), or be a `SessionEvent` wire `type` consumed by the
//!    ordered `NativeEventBridge`. This catches a name that stays in the
//!    registry/doc after its last emitter was deleted, which the doc↔registry
//!    equality check alone cannot see. The check is name-level and
//!    deliberately tolerant of moved lines, shared emit helpers, and the
//!    bridge's wire-name mapping; its limits are documented on the test.
//! 3. **Live dispatch** — the newly wired fan-outs, each observed exactly
//!    once by a native recorder in a builtin-only plan and, where a JS face
//!    exists, alongside a real QuickJS runtime with a JS handler:
//!    `ui_prompt_start`/`_end` around native dialogs (ok/cancel/timeout/drop,
//!    and not double-emitted for JS dialogs), `session_shutdown` before
//!    `on_shutdown`, `context` / `context_with_system`, print's
//!    `agent_settled` / `provider_stream_event`, `mcp_servers_change` from
//!    the MCP registry rebuild (JS keeps its direct-handle copy, native gets
//!    one `emit_native` copy), and `session_before_tree` (cancel keeps the
//!    leaf and skips summarization on both faces).
//!
//! All fixtures are in-memory plus a session file under `std::env::temp_dir`.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use pir::agent::agent_loop::{run_with_options, EventStreamFn, LoopDeps, LoopOptions};
use pir::agent::tool_execution::ToolRegistry;
use pir::agent::tool_scheduler::{ToolScheduler, ToolSchedulerConfig};
use pir::agent_session::{AgentSession, AgentSessionConfig};
use pir::ai::event_stream::AssistantMessageEventStream;
use pir::ai::provider::ProviderRegistry;
use pir::ai::types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Context, Message, Model, ModelCost,
    ModelCostRates, StopReason, TerminalReason, TextContent, ThinkingLevel, UserMessage, UserRole,
};
use pir::coding_agent::print::{dispatch_print_agent_settled, print_transport_hooks_with_model};
use pir::extensions::{ExtensionConfig, ExtensionHandle, Notification, SessionContextSnapshot};
use pir::plugins::coverage::{SYNTHETIC_EVENTS, UNSUPPORTED_NATIVE_EVENTS, WIRED_NATIVE_EVENTS};
use pir::plugins::plugin::PluginContext;
use pir::plugins::services::{DialogOptions, SelectOption, TerminalInputAction, UiService};
use pir::plugins::{
    AgentPlugin, EventInterest, PluginEvent, PluginEventOutcome, PluginFuture, PluginHost,
    PluginInfo,
};
use pir::session_manager::SessionManager;

// ---------------------------------------------------------------------------
// Documentation gate
// ---------------------------------------------------------------------------

fn hooks_doc() -> String {
    // `hooks.md` is the live handbook page: it carries the machine-checked
    // event matrix that `crates/pir-core/src/plugins/coverage.rs` is compared
    // against, so it lives next to the other handbook pages.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let path = root.join("docs/hooks.md");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

/// The events of one `<!-- marker --> ... <!-- /marker -->` block, in file
/// order. Blank lines are ignored; each remaining line's first whitespace
/// token is the event name.
fn doc_marker_events(marker: &str) -> Vec<String> {
    let doc = hooks_doc();
    let open = format!("<!-- {marker} -->");
    let close = format!("<!-- /{marker} -->");
    let body = doc
        .split_once(&open)
        .unwrap_or_else(|| panic!("docs/hooks.md is missing `{open}`"))
        .1
        .split_once(&close)
        .unwrap_or_else(|| panic!("docs/hooks.md is missing `{close}`"))
        .0;
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.split_whitespace()
                .next()
                .expect("a non-empty marker line")
                .to_owned()
        })
        .collect()
}

#[test]
fn doc_wired_block_matches_the_dispatch_registry() {
    let mut doc = doc_marker_events("wired-native-events");
    let mut registry: Vec<String> = WIRED_NATIVE_EVENTS
        .iter()
        .map(|event| (*event).to_owned())
        .collect();
    doc.sort();
    registry.sort();
    assert_eq!(
        doc, registry,
        "docs/hooks.md `wired-native-events` must list exactly \
         src/plugins/coverage.rs::WIRED_NATIVE_EVENTS"
    );
}

#[test]
fn doc_unsupported_block_matches_the_registry() {
    let mut doc = doc_marker_events("unsupported-native-events");
    let mut registry: Vec<String> = UNSUPPORTED_NATIVE_EVENTS
        .iter()
        .map(|(event, _)| (*event).to_owned())
        .collect();
    doc.sort();
    registry.sort();
    assert_eq!(
        doc, registry,
        "docs/hooks.md `unsupported-native-events` must list exactly \
         src/plugins/coverage.rs::UNSUPPORTED_NATIVE_EVENTS"
    );
}

#[test]
fn every_upstream_extension_event_is_accounted_for() {
    // upstream `ExtensionEvent` / `ExtensionAPI.on` names
    // (dist/core/extensions/types.d.ts). Keep this list in upstream spelling.
    const UPSTREAM: &[&str] = &[
        "project_trust",
        "resources_discover",
        "mcp_servers_change",
        "session_start",
        "session_info_changed",
        "session_before_switch",
        "session_before_fork",
        "session_before_compact",
        "session_compact",
        "session_compact_failed",
        "session_shutdown",
        "session_before_tree",
        "session_tree",
        "context",
        "context_with_system",
        "cache_warming_decision",
        "before_provider_request",
        "before_provider_headers",
        "after_provider_response",
        "provider_stream_event",
        "before_agent_start",
        "agent_start",
        "agent_end",
        "agent_before_settle",
        "agent_settled",
        "ui_prompt_start",
        "ui_prompt_end",
        "turn_start",
        "turn_end",
        "message_start",
        "message_update",
        "message_end",
        "tool_execution_start",
        "tool_execution_update",
        "tool_execution_end",
        "model_select",
        "thinking_level_select",
        "tool_call",
        "tool_result",
        "user_bash",
        "input",
    ];
    let unsupported: Vec<&str> = UNSUPPORTED_NATIVE_EVENTS
        .iter()
        .map(|(event, _)| *event)
        .collect();
    for event in UPSTREAM {
        assert!(
            WIRED_NATIVE_EVENTS.contains(event) || unsupported.contains(event),
            "upstream hook `{event}` is neither wired natively nor documented as \
             unsupported in src/plugins/coverage.rs"
        );
    }
    for event in WIRED_NATIVE_EVENTS {
        assert!(
            !unsupported.contains(event),
            "`{event}` is listed as both wired and unsupported"
        );
    }
}

// ---------------------------------------------------------------------------
// Static emit-site gate
// ---------------------------------------------------------------------------

/// Tokens that make an event-name literal a plausible dispatch site.
///
/// This is intentionally name-level rather than line-number-level: an emit
/// call may move, and shared helpers such as `emit_plugin_event`,
/// `emit_extension_lazy`, `emit_with_runtime`, or `emit_read_only_json` take
/// the event name from their caller. The check only fails when a wired name
/// has no dispatch-shaped occurrence *anywhere* in non-test `src/**/*.rs`.
const DISPATCH_MARKERS: &[&str] = &[
    ".emit(",           // host.emit / runtime.emit / js.emit
    "::emit(",          // Type::emit
    "emit_",            // emit_native / emit_with_runtime / emit_plugin_event / ...
    "dispatch_",        // dispatch_hosted_event / dispatch_event_to_faces / ...
    "PluginEvent::new", // direct native dispatch (terminal_input)
];

fn read_source(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn collect_rust_sources(dir: &Path, files: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("read dir {}: {error}", dir.display()));
    for entry in entries {
        let entry = entry.expect("source dir entry");
        let path = entry.path();
        if path.is_dir() {
            collect_rust_sources(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}

/// `Some((prefix_len, hashes))` when `index` starts a raw string
/// (`r"…"`, `r#"…"#`, `br#"…"#`); `prefix_len` ends just before the opening
/// quote.
fn raw_string_prefix(chars: &[char], index: usize) -> Option<(usize, usize)> {
    if index > 0 {
        let previous = chars[index - 1];
        if previous.is_alphanumeric() || previous == '_' {
            return None;
        }
    }
    let mut cursor = index;
    if chars.get(cursor) == Some(&'b') {
        cursor += 1;
    }
    if chars.get(cursor) != Some(&'r') {
        return None;
    }
    cursor += 1;
    let mut hashes = 0;
    while chars.get(cursor) == Some(&'#') {
        hashes += 1;
        cursor += 1;
    }
    if chars.get(cursor) == Some(&'"') {
        Some((cursor - index, hashes))
    } else {
        None
    }
}

/// Replace Rust comments (and raw-string *contents*) with spaces while
/// preserving line breaks and ordinary string literals. Comments must not be
/// able to satisfy the gate, and raw strings in this tree are data/fixtures,
/// not dispatch code.
fn strip_rust_comments(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut index = 0;
    let mut block_depth = 0usize;
    let mut line_comment = false;
    let mut in_string = false;
    let mut escaped = false;

    while index < chars.len() {
        let current = chars[index];

        if line_comment {
            if current == '\n' {
                line_comment = false;
                out.push('\n');
            } else {
                out.push(' ');
            }
            index += 1;
            continue;
        }

        if block_depth > 0 {
            if current == '/' && chars.get(index + 1) == Some(&'*') {
                block_depth += 1;
                out.push(' ');
                out.push(' ');
                index += 2;
            } else if current == '*' && chars.get(index + 1) == Some(&'/') {
                block_depth -= 1;
                out.push(' ');
                out.push(' ');
                index += 2;
            } else {
                out.push(if current == '\n' { '\n' } else { ' ' });
                index += 1;
            }
            continue;
        }

        if in_string {
            out.push(current);
            if escaped {
                escaped = false;
            } else if current == '\\' {
                escaped = true;
            } else if current == '"' {
                in_string = false;
            }
            index += 1;
            continue;
        }

        if let Some((prefix_len, hashes)) = raw_string_prefix(&chars, index) {
            let content_start = index + prefix_len + 1; // past the opening quote
            for ch in &chars[index..content_start] {
                out.push(if *ch == '\n' { '\n' } else { ' ' });
            }
            let mut cursor = content_start;
            while cursor < chars.len() {
                let value = chars[cursor];
                if value == '"' {
                    let mut closing = cursor + 1;
                    let mut matched = 0;
                    while matched < hashes && chars.get(closing) == Some(&'#') {
                        matched += 1;
                        closing += 1;
                    }
                    if matched == hashes {
                        for ch in &chars[cursor..closing] {
                            out.push(if *ch == '\n' { '\n' } else { ' ' });
                        }
                        cursor = closing;
                        break;
                    }
                }
                out.push(if value == '\n' { '\n' } else { ' ' });
                cursor += 1;
            }
            index = cursor;
            continue;
        }

        // `'"'` is a char literal, not the start of a string.
        if current == '\''
            && chars.get(index + 1) == Some(&'"')
            && chars.get(index + 2) == Some(&'\'')
        {
            out.push('\'');
            out.push('"');
            out.push('\'');
            index += 3;
            continue;
        }

        if current == '/' && chars.get(index + 1) == Some(&'/') {
            line_comment = true;
            out.push(' ');
            index += 1;
            continue;
        }
        if current == '/' && chars.get(index + 1) == Some(&'*') {
            block_depth = 1;
            out.push(' ');
            index += 1;
            continue;
        }
        if current == '"' {
            in_string = true;
            out.push(current);
            index += 1;
            continue;
        }

        out.push(current);
        index += 1;
    }

    out
}

/// The body of the first top-level function whose signature contains
/// `signature`, from its opening `{` to the first `\n}\n` (the crate's style
/// closes top-level functions at column 0).
fn function_body<'a>(source: &'a str, signature: &str) -> Option<&'a str> {
    let start = source.find(signature)?;
    let open = start + source[start..].find('{')?;
    let end = open + source[open..].find("\n}\n")?;
    Some(&source[open..end])
}

/// Every `"type": "<name>"` value in `session_event_to_json`, the canonical
/// `SessionEvent` → wire mapping consumed by `NativeEventBridge`.
fn session_event_wire_names(source: &str) -> Vec<String> {
    let Some(body) = function_body(source, "fn session_event_to_json") else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let mut rest = body;
    while let Some(position) = rest.find("\"type\"") {
        rest = &rest[position + "\"type\"".len()..];
        let Some(after_colon) = rest.trim_start().strip_prefix(':') else {
            continue;
        };
        let Some(after_quote) = after_colon.trim_start().strip_prefix('"') else {
            continue;
        };
        let Some(end) = after_quote.find('"') else {
            continue;
        };
        names.push(after_quote[..end].to_owned());
        rest = &after_quote[end..];
    }
    names
}

/// The bridge must still derive the dispatch name from `payload["type"]` and
/// fan it out to both faces; otherwise a wire mapping is not an emit site.
fn session_event_bridge_dispatches_wire_names(source: &str) -> bool {
    source.contains("session_event_to_json")
        && source.contains(".get(\"type\")")
        && source.contains("plugins.emit(&event")
        && source.contains("plugins.emit_native(&event")
}

fn camel_to_snake(name: &str) -> String {
    let mut out = String::new();
    for (index, character) in name.chars().enumerate() {
        if character.is_uppercase() {
            if index > 0 {
                out.push('_');
            }
            out.extend(character.to_lowercase());
        } else {
            out.push(character);
        }
    }
    out
}

/// Wire names the bridge explicitly rejects because their direct emit site
/// already owns both faces. Those cannot use the wire-mapping allowance.
fn session_event_bridge_skipped_names(source: &str) -> BTreeSet<String> {
    let Some(body) = function_body(source, "fn native_event_bridge") else {
        return BTreeSet::new();
    };
    let Some(start) = body.find("if matches!(") else {
        return BTreeSet::new();
    };
    let block = &body[start..];
    let end = block.find(") {").unwrap_or(block.len());
    let mut names = BTreeSet::new();
    let mut rest = &block[..end];
    while let Some(position) = rest.find("SessionEvent::") {
        rest = &rest[position + "SessionEvent::".len()..];
        let end = rest
            .find(|character: char| !(character.is_alphanumeric() || character == '_'))
            .unwrap_or(rest.len());
        names.insert(camel_to_snake(&rest[..end]));
        rest = &rest[end..];
    }
    names
}

/// A literal counts when a dispatch marker sits on the same line or within
/// four lines either way (multi-line emit calls put them on separate lines).
fn has_dispatch_near(dispatch_lines: &[bool], index: usize) -> bool {
    let start = index.saturating_sub(4);
    let end = (index + 5).min(dispatch_lines.len());
    dispatch_lines[start..end].iter().any(|value| *value)
}

/// Brace depth *before* each line, ignoring braces inside strings and the
/// `'"'` char literal. Used to find the function that encloses a literal.
fn brace_depths(lines: &[&str]) -> Vec<usize> {
    let mut depth = 0usize;
    let mut depths = Vec::with_capacity(lines.len());
    let mut in_string = false;
    let mut escaped = false;
    for line in lines {
        depths.push(depth);
        let chars: Vec<char> = line.chars().collect();
        let mut index = 0;
        while index < chars.len() {
            let character = chars[index];
            if in_string {
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == '"' {
                    in_string = false;
                }
                index += 1;
                continue;
            }
            if character == '\''
                && chars.get(index + 1) == Some(&'"')
                && chars.get(index + 2) == Some(&'\'')
            {
                index += 3;
                continue;
            }
            match character {
                '"' => in_string = true,
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            index += 1;
        }
    }
    depths
}

fn is_function_header(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("fn ")
        || trimmed.starts_with("pub fn ")
        || trimmed.starts_with("pub(crate) fn ")
        || trimmed.starts_with("pub(super) fn ")
        || trimmed.starts_with("const fn ")
        || trimmed.starts_with("pub const fn ")
        || trimmed.starts_with("async fn ")
        || trimmed.starts_with("pub async fn ")
        || trimmed.starts_with("pub(crate) async fn ")
        || trimmed.starts_with("pub(super) async fn ")
        || trimmed.starts_with("unsafe fn ")
        || trimmed.starts_with("pub unsafe fn ")
}

/// Line ranges of all function bodies (`fn` headers, including multi-line
/// signatures, paired with their closing brace at the same depth).
fn function_ranges(lines: &[&str], depths: &[usize]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    for start in 0..lines.len() {
        if !is_function_header(lines[start]) {
            continue;
        }
        let base = depths[start];
        let mut body_open = None;
        for candidate in start..lines.len() {
            if candidate > start && depths[candidate] < base {
                break;
            }
            if depths[candidate] == base {
                if lines[candidate].contains('{') {
                    body_open = Some(candidate);
                    break;
                }
                // A body-less declaration (`fn f();`) must not borrow the
                // next function's brace.
                if lines[candidate].trim_end().ends_with(';') {
                    break;
                }
            }
        }
        let Some(body_open) = body_open else {
            continue;
        };
        let end = depths
            .iter()
            .enumerate()
            .skip(body_open + 1)
            .find_map(|(candidate, depth)| (*depth <= base).then_some(candidate.saturating_sub(1)))
            .unwrap_or(lines.len() - 1);
        if end >= body_open {
            ranges.push((start, end));
        }
    }
    ranges
}

/// The innermost function range containing `index`.
fn enclosing_function_range(ranges: &[(usize, usize)], index: usize) -> Option<(usize, usize)> {
    ranges
        .iter()
        .filter(|(start, end)| *start <= index && index <= *end)
        .min_by_key(|(start, end)| end - start)
        .copied()
}

/// A literal counts when a dispatch marker is in the same function (payload
/// construction can sit many lines above the emit) or, for literals outside a
/// function body, within four lines either way.
fn has_dispatch_for_literal(
    dispatch_lines: &[bool],
    ranges: &[(usize, usize)],
    index: usize,
) -> bool {
    if let Some((start, end)) = enclosing_function_range(ranges, index) {
        if dispatch_lines[start..=end].iter().any(|value| *value) {
            return true;
        }
    }
    has_dispatch_near(dispatch_lines, index)
}

/// Statically prove that every wired event still has an emit site.
///
/// Shape of the proof (the strongest deterministic check available without a
/// proc-macro/registry at every emit call):
///
/// * scan every non-test `src/**/*.rs` file (comments removed, inline
///   `#[cfg(test)]` tails excluded, `src/plugins/coverage.rs` excluded because
///   it is the registry itself);
/// * accept an exact quoted event literal when a dispatch helper token
///   (`DISPATCH_MARKERS`) appears in the same enclosing function (payloads can
///   be built many lines above the emit), or within four lines outside a
///   function body; this covers direct calls, shared helpers that take the
///   name as a parameter, and the direct `PluginEvent::new` native dispatch;
/// * additionally accept a `SessionEvent` wire `"type"` when the canonical
///   `session_event_to_json` defines it and `NativeEventBridge` still reads
///   `payload["type"]` and dispatches it to both faces.
///
/// It cannot see event names assembled dynamically at runtime or behind a
/// non-`src` build script; those would need the emit helpers themselves to
/// record a registry (follow-up if one is ever added).
#[test]
fn every_wired_event_has_a_static_emit_site() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-core/src");
    let mut files = Vec::new();
    collect_rust_sources(&root, &mut files);
    files.sort();

    let coverage_path = root.join("plugins").join("coverage.rs");
    let events_source =
        strip_rust_comments(&read_source(&root.join("agent_session").join("events.rs")));
    let notifications_source = strip_rust_comments(&read_source(
        &root.join("agent_session").join("notifications.rs"),
    ));
    let wire_names = session_event_wire_names(&events_source);
    let bridge_maps_wire_names = session_event_bridge_dispatches_wire_names(&notifications_source);
    let bridge_skipped_names = session_event_bridge_skipped_names(&notifications_source);

    let mut found: BTreeSet<&str> = BTreeSet::new();
    for path in files {
        if path == coverage_path {
            continue;
        }
        let source = strip_rust_comments(&read_source(&path));
        let lines: Vec<&str> = source.lines().collect();
        // Inline test modules are terminal in this tree; stop there so test
        // fixtures cannot satisfy the production gate.
        let limit = lines
            .iter()
            .position(|line| line.trim_start().starts_with("#[cfg(test)]"))
            .unwrap_or(lines.len());
        let lines = &lines[..limit];
        let dispatch_lines: Vec<bool> = lines
            .iter()
            .map(|line| DISPATCH_MARKERS.iter().any(|marker| line.contains(marker)))
            .collect();
        let depths = brace_depths(lines);
        let ranges = function_ranges(lines, &depths);
        for (index, line) in lines.iter().enumerate() {
            if !line.contains('"') || !has_dispatch_for_literal(&dispatch_lines, &ranges, index) {
                continue;
            }
            for event in WIRED_NATIVE_EVENTS {
                if line.contains(&format!("\"{event}\"")) {
                    found.insert(*event);
                }
            }
        }
    }

    if bridge_maps_wire_names {
        for event in &wire_names {
            if bridge_skipped_names.contains(event.as_str()) {
                continue;
            }
            if let Some(wired) = WIRED_NATIVE_EVENTS
                .iter()
                .find(|wired| **wired == event.as_str())
            {
                found.insert(*wired);
            }
        }
    }

    let missing: Vec<&str> = WIRED_NATIVE_EVENTS
        .iter()
        .copied()
        .filter(|event| !found.contains(event))
        .collect();
    assert!(
        missing.is_empty(),
        "WIRED_NATIVE_EVENTS entries with no statically visible emit site in \
         non-test src/**/*.rs: {missing:?}. Expected the exact quoted name \
         beside `emit`/`emit_native`/`emit_with_runtime`/`emit_read_only_json`/\
         `dispatch_hosted_event`/`PluginEvent::new`/another `DISPATCH_MARKERS` \
         token, or a `session_event_to_json` wire `type` consumed by \
         `NativeEventBridge`. If an emitter moved behind a shared helper or a \
         new mapping path, extend this gate instead of deleting it."
    );
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-hook-coverage-{label}-{}-{}",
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

type Recorded = Arc<Mutex<Vec<(String, Value)>>>;

/// Native plugin recording every event.
struct EventRecorder {
    info: PluginInfo,
    events: Recorded,
    contexts: Mutex<Vec<PluginContext>>,
}

impl EventRecorder {
    fn new() -> (Arc<Self>, Recorded) {
        let events: Recorded = Arc::new(Mutex::new(Vec::new()));
        (
            Arc::new(Self {
                info: PluginInfo::inline("hook-coverage-recorder"),
                events: Arc::clone(&events),
                contexts: Mutex::new(Vec::new()),
            }),
            events,
        )
    }

    fn last_context(&self) -> PluginContext {
        self.contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last()
            .cloned()
            .expect("the session bound a context")
    }
}

impl AgentPlugin for EventRecorder {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn events(&self) -> EventInterest {
        EventInterest::All
    }

    fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
        Box::pin(async move {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((event.name.to_string(), event.payload.clone()));
            PluginEventOutcome::None
        })
    }

    fn on_context(&self, ctx: &PluginContext) {
        self.contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(ctx.clone());
    }
}

fn fake_model() -> Model {
    Model {
        id: "hook-coverage-model".to_owned(),
        name: "Hook coverage model".to_owned(),
        api: "openai-completions".to_owned(),
        provider: "hook-fake".to_owned(),
        base_url: "http://fake.invalid/v1".to_owned(),
        reasoning: false,
        thinking_level_map: None,
        input: vec!["text".to_owned()],
        cost: ModelCost {
            rates: ModelCostRates {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            tiers: Vec::new(),
        },
        context_window: 4096,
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

fn extension_config(cwd: &Path, has_ui: bool) -> ExtensionConfig {
    ExtensionConfig {
        cwd: cwd.to_path_buf(),
        mode: if has_ui { "interactive" } else { "headless" }.to_owned(),
        has_ui,
        model: Some("hook-coverage-model".to_owned()),
        session_id: Some("hook-coverage".to_owned()),
        system_prompt: String::new(),
        is_idle: true,
        limits: Some(Default::default()),
        allow_process_exit: false,
        agent_dir: None,
    }
}

fn session_config(cwd: &Path, handle: &ExtensionHandle) -> AgentSessionConfig {
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(FakeProvider));
    AgentSessionConfig {
        performance: Default::default(),
        provider_registry: Arc::new(registry),
        model: fake_model(),
        api_key: None,
        thinking: ThinkingLevel::Off,
        tools: ToolRegistry::new(),
        session: None,
        compaction: None,
        max_turns: 2,
        system_prompt: Some("hook coverage".to_owned()),
        cwd: Some(cwd.to_path_buf()),
        event_stream: None,
        extensions: Some(handle.clone()),
        tool_selection: None,
        phone_child: None,
    }
}

struct FakeProvider;

impl pir::ai::provider::Provider for FakeProvider {
    fn id(&self) -> &str {
        "hook-fake"
    }

    fn name(&self) -> &str {
        "Hook coverage fake"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![fake_model()]
    }

    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        _options: pir::ai::types::StreamOptions,
    ) -> AssistantMessageEventStream {
        AssistantMessageEventStream::new()
    }

    fn api_key_auth(&self) -> Vec<pir::ai::auth::ApiKeyAuth> {
        Vec::new()
    }
}

fn event_count(events: &Recorded, name: &str) -> usize {
    events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|(event, _)| event == name)
        .count()
}

async fn wait_for_count(events: &Recorded, name: &str, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let count = event_count(events, name);
        if count >= expected || Instant::now() >= deadline {
            assert_eq!(count, expected, "`{name}` never reached {expected}");
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn payloads(events: &Recorded, name: &str) -> Vec<Value> {
    events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|(event, _)| event == name)
        .map(|(_, payload)| payload.clone())
        .collect()
}

struct NativeDialogFixture {
    _temp: TempDir,
    session: Arc<AgentSession>,
    handle: ExtensionHandle,
    recorder: Arc<EventRecorder>,
    events: Recorded,
}

impl NativeDialogFixture {
    fn new(label: &str) -> Self {
        let temp = TempDir::new(label);
        let handle = ExtensionHandle::start_plan_only(extension_config(temp.0.as_path(), true));
        let (recorder, events) = EventRecorder::new();
        let session = AgentSession::new_arc_with_plugins(
            session_config(&temp.0, &handle),
            vec![Arc::clone(&recorder) as Arc<dyn AgentPlugin>],
        );
        Self {
            _temp: temp,
            session,
            handle,
            recorder,
            events,
        }
    }

    fn ui(&self) -> Arc<dyn UiService> {
        self.recorder
            .last_context()
            .ui_arc()
            .expect("ui service is bound")
    }

    fn requests(&self) -> Vec<(u64, String, Value)> {
        self.handle
            .take_notifications(|notification| {
                matches!(notification, Notification::DialogRequest { .. })
            })
            .into_iter()
            .filter_map(|notification| match notification {
                Notification::DialogRequest {
                    id, kind, options, ..
                } => Some((id, kind, options)),
                _ => None,
            })
            .collect()
    }

    fn respond(&self, id: u64, value: Value) -> bool {
        self.session
            .plugin_host()
            .expect("session plugin host")
            .native_dialogs()
            .respond(id, value)
    }
}

// ---------------------------------------------------------------------------
// Native dialogs: ui_prompt_start / ui_prompt_end
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn native_dialog_ok_emits_start_then_end_once() {
    let fixture = NativeDialogFixture::new("dialog-ok");
    let ui = fixture.ui();

    let pending = ui.select(
        "Pick one",
        &[SelectOption::new("First", "a")],
        DialogOptions::default(),
    );
    let requests = fixture.requests();
    assert_eq!(requests.len(), 1, "one request per call");
    assert_eq!(requests[0].1, "select");
    assert!(fixture.respond(requests[0].0, json!("a")));
    assert_eq!(
        pending.await.expect("the select resolves"),
        Some("a".to_owned())
    );

    assert_eq!(
        payloads(&fixture.events, "ui_prompt_start"),
        vec![json!({
            "type": "ui_prompt_start",
            "reason": "ui_prompt",
            "kind": "select",
            "title": "Pick one",
        })]
    );
    assert_eq!(
        payloads(&fixture.events, "ui_prompt_end"),
        vec![json!({
            "type": "ui_prompt_end",
            "reason": "ui_prompt",
            "kind": "select",
            "title": "Pick one",
        })]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn native_dialog_cancel_emits_end_once() {
    let fixture = NativeDialogFixture::new("dialog-cancel");
    let ui = fixture.ui();

    let pending = ui.confirm("Proceed?", "sure?", DialogOptions::default());
    let requests = fixture.requests();
    assert_eq!(requests.len(), 1);
    assert!(fixture.respond(requests[0].0, Value::Null));
    assert_eq!(
        pending.await.expect("the confirm resolves"),
        None,
        "cancel maps to None"
    );
    assert_eq!(event_count(&fixture.events, "ui_prompt_start"), 1);
    assert_eq!(event_count(&fixture.events, "ui_prompt_end"), 1);
    assert_eq!(
        payloads(&fixture.events, "ui_prompt_end")[0]["kind"],
        json!("confirm")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn native_dialog_timeout_emits_end_once() {
    let fixture = NativeDialogFixture::new("dialog-timeout");
    let ui = fixture.ui();

    let error = ui
        .input(
            "Your name",
            None,
            DialogOptions::with_timeout(Duration::from_millis(40)),
        )
        .await
        .expect_err("an unanswered dialog times out");
    assert!(error.to_string().contains("timed out"), "{error}");
    assert_eq!(event_count(&fixture.events, "ui_prompt_start"), 1);
    assert_eq!(event_count(&fixture.events, "ui_prompt_end"), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn dropped_native_dialog_emits_end_once() {
    let fixture = NativeDialogFixture::new("dialog-drop");
    let ui = fixture.ui();

    let mut pending = Box::pin(ui.editor("Compose", None, DialogOptions::default()));
    // Drive the first poll: the start event is emitted before the wait parks.
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    assert!(matches!(pending.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(
        event_count(&fixture.events, "ui_prompt_start"),
        1,
        "start fires on the first poll"
    );
    drop(pending);

    wait_for_count(&fixture.events, "ui_prompt_end", 1).await;
    assert_eq!(event_count(&fixture.events, "ui_prompt_end"), 1);
    assert_eq!(
        payloads(&fixture.events, "ui_prompt_end")[0]["kind"],
        json!("editor")
    );
}

/// A JS-face dialog keeps its prelude pair on the JS face: the native
/// recorder must not observe a second copy, and the native dialog path must
/// not invoke the JS handlers either.
/// M27: a nested dialog that finishes last must still close the outer
/// prompt's event pair when the outer dialog was cancelled first.
///
/// Upstream `withUIPrompt` keeps the start/end decision on the shared depth
/// counter: the OUTERMOST dialog emits the start, and whichever dialog closes
/// depth 0 emits the end. The native guard used to gate the end on the
/// CLOSING dialog's own `start_emitted` flag, so if the outer dialog was
/// cancelled while a nested one was still open, the nested dialog saw
/// `start_emitted == false` and the `ui_prompt_end` was never dispatched —
/// listeners stayed in the "a UI prompt is open" state forever.
#[tokio::test(flavor = "current_thread")]
async fn nested_dialog_cancelled_outer_still_emits_the_end_once() {
    let fixture = NativeDialogFixture::new("dialog-nested-cancel-outer");
    let ui = fixture.ui();

    // Outer dialog: drive it to its wait so its `ui_prompt_start` fires.
    let mut outer = Box::pin(ui.select(
        "Outer",
        &[SelectOption::new("First", "a")],
        DialogOptions::default(),
    ));
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    assert!(matches!(outer.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(event_count(&fixture.events, "ui_prompt_start"), 1);

    // Nested dialog: same scope, no second start (depth 2).
    let mut inner = Box::pin(ui.confirm("Inner", "sure?", DialogOptions::default()));
    assert!(matches!(inner.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(
        event_count(&fixture.events, "ui_prompt_start"),
        1,
        "only the outermost prompt starts the pair"
    );

    // Cancel the OUTER dialog first.
    drop(outer);

    // Finish the nested dialog: this closes depth 0 and must emit the end.
    let requests = fixture.requests();
    let confirm_id = requests
        .iter()
        .find(|(_, kind, _)| kind == "confirm")
        .map(|(id, _, _)| *id)
        .expect("the nested confirm request");
    assert!(fixture.respond(confirm_id, Value::Null));
    assert_eq!(
        inner.await.expect("the nested confirm resolves"),
        None,
        "cancel maps to None"
    );

    wait_for_count(&fixture.events, "ui_prompt_end", 1).await;
    assert_eq!(
        event_count(&fixture.events, "ui_prompt_end"),
        1,
        "exactly one end closes the outer scope"
    );
    assert_eq!(
        payloads(&fixture.events, "ui_prompt_end")[0]["kind"],
        json!("select"),
        "the end carries the OUTER prompt's identity, not the nested one's"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn js_dialogs_are_not_double_emitted() {
    let temp = TempDir::new("js-dialog");
    let extension_path = temp.0.join("dialogs.ts");
    std::fs::write(
        &extension_path,
        r#"
        export default function (pi) {
            globalThis.__promptEvents = [];
            pi.on("ui_prompt_start", (event) => {
                globalThis.__promptEvents.push(event.type);
            });
            pi.on("ui_prompt_end", (event) => {
                globalThis.__promptEvents.push(event.type);
            });
            pi.registerTool({
                name: "js_ask",
                description: "one JS dialog",
                parameters: { type: "object" },
                async execute(_id, _params, _signal, _onUpdate, ctx) {
                    const answer = await ctx.ui.select("JS pick", ["a"]);
                    return { content: [{ type: "text", text: String(answer) }] };
                },
            });
        }
        "#,
    )
    .expect("write extension");
    let Ok(handle) = ExtensionHandle::start(extension_config(&temp.0, true)) else {
        return; // build without the extensions feature
    };
    let loaded = handle
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("load");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let (recorder, events) = EventRecorder::new();
    let session = AgentSession::new_arc_with_plugins(
        session_config(&temp.0, &handle),
        vec![Arc::clone(&recorder) as Arc<dyn AgentPlugin>],
    );

    // A native dialog: native events fire, JS handlers stay untouched.
    let ui = recorder
        .last_context()
        .ui_arc()
        .expect("ui service is bound");
    let pending = ui.select(
        "Native pick",
        &[SelectOption::text("a")],
        DialogOptions::default(),
    );
    let request = handle
        .take_notifications(|notification| {
            matches!(notification, Notification::DialogRequest { .. })
        })
        .into_iter()
        .find_map(|notification| match notification {
            Notification::DialogRequest { id, .. } => Some(id),
            _ => None,
        })
        .expect("native dialog request");
    assert!(session
        .plugin_host()
        .expect("host")
        .native_dialogs()
        .respond(request, json!("a")));
    pending.await.expect("native dialog resolves");
    assert_eq!(event_count(&events, "ui_prompt_start"), 1);
    let js_after_native: Value = handle
        .eval_json("JSON.stringify(globalThis.__promptEvents)")
        .await
        .expect("eval JS prompt events");
    assert_eq!(
        js_after_native,
        json!([]),
        "native dialogs must not dispatch ui_prompt_* to the JS handlers"
    );

    // A JS dialog: the prelude pair reaches the JS handler, and the native
    // recorder still observes nothing for it.
    let worker = tokio::spawn({
        let handle = handle.clone();
        async move { handle.call_tool("js_ask", "d-js", &json!({})).await }
    });
    let mut js_request = None;
    for _ in 0..400 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if let Some(Notification::DialogRequest { id, .. }) = handle
            .take_notifications(|notification| {
                matches!(notification, Notification::DialogRequest { .. })
            })
            .into_iter()
            .last()
        {
            js_request = Some(id);
            break;
        }
    }
    let id = js_request.expect("JS dialog request");
    handle.respond_dialog(&id.to_string(), json!("a"));
    worker
        .await
        .expect("worker joins")
        .expect("JS tool call completes");
    assert_eq!(
        event_count(&events, "ui_prompt_start"),
        1,
        "the JS dialog added no native ui_prompt_start"
    );
    assert_eq!(
        event_count(&events, "ui_prompt_end"),
        1,
        "the JS dialog added no native ui_prompt_end"
    );
    let js_events: Value = handle
        .eval_json("JSON.stringify(globalThis.__promptEvents)")
        .await
        .expect("eval JS prompt events");
    assert_eq!(
        js_events,
        json!(["ui_prompt_start", "ui_prompt_end"]),
        "the JS face emits its own pair exactly once"
    );
}

// ---------------------------------------------------------------------------
// session_shutdown
// ---------------------------------------------------------------------------

/// A recorder that also traces `on_shutdown`, so ordering can be asserted.
struct ShutdownRecorder {
    info: PluginInfo,
    trace: Arc<Mutex<Vec<String>>>,
}

impl AgentPlugin for ShutdownRecorder {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn events(&self) -> EventInterest {
        EventInterest::List(vec!["session_shutdown".to_owned()])
    }

    fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
        Box::pin(async move {
            let reason = event
                .payload
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            self.trace
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!("event:{reason}"));
            PluginEventOutcome::None
        })
    }

    fn on_shutdown(&self) -> PluginFuture<'_, anyhow::Result<()>> {
        Box::pin(async {
            self.trace
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("on_shutdown".to_owned());
            Ok(())
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn session_shutdown_precedes_on_shutdown_and_is_idempotent() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::new(ShutdownRecorder {
        info: PluginInfo::inline("shutdown-recorder"),
        trace: Arc::clone(&trace),
    });
    let host = PluginHost::build(None, vec![recorder as Arc<dyn AgentPlugin>]);

    host.shutdown().await;
    assert_eq!(
        *trace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec!["event:quit".to_owned(), "on_shutdown".to_owned()],
        "upstream session_shutdown fires before on_shutdown"
    );

    // A second teardown (session teardown racing a child run) is a no-op.
    host.shutdown().await;
    assert_eq!(trace.lock().unwrap().len(), 2, "shutdown is exactly-once");
}

#[tokio::test(flavor = "current_thread")]
async fn host_shutdown_dispatches_session_shutdown_to_the_js_face_once_and_stops_the_actor() {
    let temp = TempDir::new("shutdown-js");
    let marker = temp.0.join("shutdown.txt");
    let extension_path = temp.0.join("shutdown.ts");
    let marker_js = serde_json::to_string(&marker.to_string_lossy().to_string())
        .expect("marker path as a JS string");
    std::fs::write(
        &extension_path,
        format!(
            r#"
        import fs from "node:fs";
        export default function (pi) {{
            pi.on("session_shutdown", (event) => {{
                fs.appendFileSync({marker_js}, event.reason + "\n");
            }});
        }}
        "#
        ),
    )
    .expect("write extension");
    let Ok(runtime) = ExtensionHandle::start(extension_config(&temp.0, false)) else {
        return;
    };
    let loaded = runtime
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("load");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let trace = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::new(ShutdownRecorder {
        info: PluginInfo::inline("shutdown-native"),
        trace: Arc::clone(&trace),
    });
    let host = PluginHost::build(
        Some(runtime.clone()),
        vec![recorder as Arc<dyn AgentPlugin>],
    );

    host.shutdown().await;
    assert_eq!(
        *trace.lock().unwrap(),
        vec!["event:quit".to_owned(), "on_shutdown".to_owned()],
        "the native face sees quit exactly once"
    );
    assert_eq!(
        std::fs::read_to_string(&marker).expect("JS session_shutdown handler ran"),
        "quit\n",
        "the JS face receives session_shutdown {{reason: \"quit\"}} exactly once"
    );

    // A second teardown (session teardown racing a child run) is a no-op.
    host.shutdown().await;
    assert_eq!(
        std::fs::read_to_string(&marker).expect("marker survives the second teardown"),
        "quit\n",
        "a second host shutdown must not re-dispatch the JS event"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while runtime.is_ready() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !runtime.is_ready(),
        "host shutdown must stop the pir-ext-actor thread"
    );
    let mut payload = json!({});
    assert!(
        runtime.emit("input", &mut payload).await.is_err(),
        "the actor mailbox must be closed after shutdown"
    );
}

// ---------------------------------------------------------------------------
// Synchronous callback panic isolation (on_context / on_session_context /
// statuses)
// ---------------------------------------------------------------------------
//
// These three callbacks are synchronous extension code running on the caller's
// thread (session construction/rebind, the per-prompt snapshot push, the TUI
// status poll). A panic in one plugin must be caught at the host boundary:
// unwinding would take down the session loop or the TUI, and the remaining
// plugins' context/status results would be lost.

/// A native plugin whose synchronous callbacks all panic.
struct PanickingSyncCallbacks {
    info: PluginInfo,
}

impl AgentPlugin for PanickingSyncCallbacks {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn on_context(&self, _ctx: &PluginContext) {
        panic!("synchronous on_context boom")
    }

    fn on_session_context(&self, _snapshot: &SessionContextSnapshot) {
        panic!("synchronous on_session_context boom")
    }

    fn statuses(&self) -> Vec<(String, String)> {
        panic!("synchronous statuses boom")
    }
}

/// A well-behaved plugin AFTER the panicking one: it records that each sync
/// callback still reached it and publishes one status entry.
struct SyncCallbackRecorder {
    info: PluginInfo,
    contexts: AtomicUsize,
    session_contexts: AtomicUsize,
    status_polls: AtomicUsize,
}

impl AgentPlugin for SyncCallbackRecorder {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn on_context(&self, _ctx: &PluginContext) {
        self.contexts.fetch_add(1, Ordering::SeqCst);
    }

    fn on_session_context(&self, _snapshot: &SessionContextSnapshot) {
        self.session_contexts.fetch_add(1, Ordering::SeqCst);
    }

    fn statuses(&self) -> Vec<(String, String)> {
        self.status_polls.fetch_add(1, Ordering::SeqCst);
        vec![("sync-recorder".to_owned(), "ok".to_owned())]
    }
}

#[test]
fn panicking_sync_callbacks_do_not_block_later_plugin_results() {
    let recorder = Arc::new(SyncCallbackRecorder {
        info: PluginInfo::inline("hook-coverage-sync-recorder"),
        contexts: AtomicUsize::new(0),
        session_contexts: AtomicUsize::new(0),
        status_polls: AtomicUsize::new(0),
    });
    let host = PluginHost::build(
        None,
        vec![
            Arc::new(PanickingSyncCallbacks {
                info: PluginInfo::inline("hook-coverage-sync-panic"),
            }) as Arc<dyn AgentPlugin>,
            Arc::clone(&recorder) as Arc<dyn AgentPlugin>,
        ],
    );

    // 1. on_context: the bind completes, and the later plugin still gets its
    //    identity-scoped context.
    host.bind_context(pir::plugins::plugin::services::PluginServices::new().build());
    assert_eq!(
        recorder.contexts.load(Ordering::SeqCst),
        1,
        "a panicking on_context must not keep the next plugin from binding"
    );
    assert!(
        host.context().is_some(),
        "the context is stored before the (isolated) notification pass"
    );

    // 2. on_session_context: the snapshot is retained and reaches the later
    //    plugin.
    host.update_session_context(SessionContextSnapshot {
        session_id: Some("sync-panic-session".to_owned()),
        ..SessionContextSnapshot::default()
    });
    assert_eq!(
        recorder.session_contexts.load(Ordering::SeqCst),
        1,
        "a panicking on_session_context must not stop the later plugin"
    );
    assert_eq!(
        host.session_context_snapshot()
            .and_then(|snapshot| snapshot.session_id.clone())
            .as_deref(),
        Some("sync-panic-session"),
        "the snapshot is retained despite the panic"
    );

    // 3. statuses: the poll continues and returns the later plugin's entry.
    let statuses = host.statuses();
    assert_eq!(
        recorder.status_polls.load(Ordering::SeqCst),
        1,
        "a panicking statuses implementation must not stop the poll"
    );
    assert!(
        statuses
            .iter()
            .any(|(key, text)| key == "sync-recorder" && text == "ok"),
        "the later plugin's status survives the earlier panic: {statuses:?}"
    );
}

// ---------------------------------------------------------------------------
// context / context_with_system (loop direct)
// ---------------------------------------------------------------------------

fn single_response_stream() -> EventStreamFn {
    let empty = AssistantMessage {
        api: "test".into(),
        provider: "test".into(),
        model: "hook-coverage-model".into(),
        content: Vec::new(),
        stop_reason: StopReason::Pending,
        ..AssistantMessage::default()
    };
    let done = Arc::new(AssistantMessage {
        api: "test".into(),
        provider: "test".into(),
        model: "hook-coverage-model".into(),
        content: vec![pir::ai::types::ContentBlock::Text(
            pir::ai::types::TextContent {
                text: "ok".into(),
                text_signature: None,
            },
        )],
        stop_reason: StopReason::Stop,
        ..AssistantMessage::default()
    });
    let events = vec![
        AssistantMessageEvent::Start {
            partial: Arc::new(empty.clone()),
        },
        AssistantMessageEventStream::done_event(TerminalReason::Stop, (*done).clone()),
    ];
    Box::new(move |_request| {
        let events = events.clone();
        Box::pin(async move {
            let stream = AssistantMessageEventStream::new();
            let sink = stream.clone();
            tokio::spawn(async move {
                for event in events {
                    sink.push(event);
                }
            });
            stream
        })
    })
}

fn context_loop_deps(cwd: &Path, handle: ExtensionHandle, host: Arc<PluginHost>) -> LoopDeps {
    LoopDeps {
        tools: Arc::new(ToolRegistry::new()),
        scheduler: ToolScheduler::new(ToolSchedulerConfig::default()),
        extensions: Some(handle),
        plugin_events: Some(host),
        max_turns: 2,
        cwd: cwd.to_path_buf(),
        ..LoopDeps::default()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn context_events_reach_native_plugins_in_a_builtin_only_plan() {
    let temp = TempDir::new("context-builtin");
    let handle = ExtensionHandle::start_plan_only(extension_config(&temp.0, false));
    let (recorder, events) = EventRecorder::new();
    let host = Arc::new(PluginHost::build(
        Some(handle.clone()),
        vec![recorder as Arc<dyn AgentPlugin>],
    ));

    let deps = context_loop_deps(&temp.0, handle, host);
    let options = LoopOptions {
        event_stream: Some(single_response_stream()),
        ..LoopOptions::default()
    };
    run_with_options(deps, Context::default(), None, options).await;

    assert_eq!(
        event_count(&events, "context"),
        1,
        "one provider request => one context event"
    );
    assert_eq!(event_count(&events, "context_with_system"), 1);
    let payload = &payloads(&events, "context")[0];
    assert_eq!(payload["type"], json!("context"));
    assert!(payload["messages"].is_array(), "{payload}");
}

#[tokio::test(flavor = "current_thread")]
async fn context_events_reach_both_faces_once_with_a_js_runtime() {
    let temp = TempDir::new("context-js");
    let extension_path = temp.0.join("context.ts");
    std::fs::write(
        &extension_path,
        r#"
        export default function (pi) {
            globalThis.__counts = { context: 0, context_with_system: 0 };
            pi.on("context", () => { globalThis.__counts.context += 1; });
            pi.on("context_with_system", () => { globalThis.__counts.context_with_system += 1; });
        }
        "#,
    )
    .expect("write extension");
    let Ok(runtime) = ExtensionHandle::start(extension_config(&temp.0, false)) else {
        return;
    };
    let loaded = runtime
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("load");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let (recorder, events) = EventRecorder::new();
    let host = Arc::new(PluginHost::build(
        Some(runtime.clone()),
        vec![recorder as Arc<dyn AgentPlugin>],
    ));
    let deps = context_loop_deps(&temp.0, runtime.clone(), host);
    run_with_options(
        deps,
        Context::default(),
        None,
        LoopOptions {
            event_stream: Some(single_response_stream()),
            ..LoopOptions::default()
        },
    )
    .await;

    assert_eq!(event_count(&events, "context"), 1);
    assert_eq!(event_count(&events, "context_with_system"), 1);
    let js: Value = runtime
        .eval_json("JSON.stringify(globalThis.__counts)")
        .await
        .expect("eval JS counts");
    assert_eq!(
        js,
        json!({ "context": 1, "context_with_system": 1 }),
        "each face observes the event exactly once"
    );
}

// ---------------------------------------------------------------------------
// Print host: agent_settled / provider_stream_event
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn print_agent_settled_reaches_native_plugins() {
    let (recorder, events) = EventRecorder::new();
    let host = Arc::new(PluginHost::build(
        None,
        vec![recorder as Arc<dyn AgentPlugin>],
    ));
    dispatch_print_agent_settled(Some(&host), None, true).await;
    assert_eq!(event_count(&events, "agent_settled"), 1);
    assert_eq!(
        payloads(&events, "agent_settled")[0]["aborted"],
        json!(true)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn print_agent_settled_reaches_both_faces_once() {
    let temp = TempDir::new("print-settled");
    let extension_path = temp.0.join("settled.ts");
    std::fs::write(
        &extension_path,
        r#"
        export default function (pi) {
            globalThis.__settled = [];
            pi.on("agent_settled", (event) => {
                globalThis.__settled.push(event.aborted);
            });
        }
        "#,
    )
    .expect("write extension");
    let Ok(runtime) = ExtensionHandle::start(extension_config(&temp.0, false)) else {
        return;
    };
    let loaded = runtime
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("load");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let (recorder, events) = EventRecorder::new();
    let host = Arc::new(PluginHost::build(
        Some(runtime.clone()),
        vec![recorder as Arc<dyn AgentPlugin>],
    ));
    dispatch_print_agent_settled(Some(&host), Some(&runtime), false).await;

    assert_eq!(event_count(&events, "agent_settled"), 1);
    let js: Value = runtime
        .eval_json("JSON.stringify(globalThis.__settled)")
        .await
        .expect("eval JS settled");
    assert_eq!(
        js,
        json!([false]),
        "the JS handler observes agent_settled exactly once"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn print_provider_stream_event_reaches_both_faces_once() {
    let temp = TempDir::new("print-stream");
    let extension_path = temp.0.join("stream.ts");
    std::fs::write(
        &extension_path,
        r#"
        export default function (pi) {
            globalThis.__streamEvents = 0;
            pi.on("provider_stream_event", () => {
                globalThis.__streamEvents = (globalThis.__streamEvents ?? 0) + 1;
            });
        }
        "#,
    )
    .expect("write extension");
    let Ok(runtime) = ExtensionHandle::start(extension_config(&temp.0, false)) else {
        return;
    };
    let loaded = runtime
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("load");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let (recorder, events) = EventRecorder::new();
    let host = Arc::new(PluginHost::build(
        Some(runtime.clone()),
        vec![recorder as Arc<dyn AgentPlugin>],
    ));
    let hooks = print_transport_hooks_with_model(Some(&host), Some(&runtime), Some(&fake_model()));
    let hook = hooks
        .on_provider_stream_event
        .expect("print installs the provider stream hook");
    hook(&json!({ "delta": "one" }));

    wait_for_count(&events, "provider_stream_event", 1).await;
    assert_eq!(
        payloads(&events, "provider_stream_event")[0]["type"],
        json!("provider_stream_event")
    );
    // The hook is fire-and-forget through the runtime's backlog; give the JS
    // adapter the same bounded window as the native side.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let js: Value = runtime
            .eval_json("JSON.stringify(globalThis.__streamEvents)")
            .await
            .expect("eval JS stream count");
        if js == json!(1) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "JS provider_stream_event never arrived: {js}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------
// TUI capability: tools-expanded shares the JS/TUI cell
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn native_tools_expanded_reads_and_writes_the_shared_cell() {
    let fixture = NativeDialogFixture::new("tools-expanded");
    let ui = fixture.ui();

    assert!(!ui.tools_expanded(), "default is collapsed");
    ui.set_tools_expanded(true);
    assert!(
        fixture.handle.tools_expanded(),
        "native write reaches the shared cell"
    );
    // A TUI-side toggle (what Ctrl+O writes) is visible to the native read.
    fixture.handle.set_tools_expanded(false);
    assert!(!ui.tools_expanded());
}

// ---------------------------------------------------------------------------
// mcp_servers_change: native + JS delivery from the MCP registry rebuild
// ---------------------------------------------------------------------------

/// The tests below pass their agent directory explicitly (`McpPlugin::with_cwd`,
/// `AgentSession::new_arc_with_plugins_and_host_in`), so nothing here pins
/// `PIR_AGENT_DIR` and nothing has to be serialized against a sibling suite.

/// One registry change (add, remove, reload rebuild) coalesces into one
/// upstream-shaped event; the JS face keeps its historic direct-handle copy
/// and the native plugin receives exactly one `emit_native` copy. Unrelated
/// dispatches emit nothing.
#[cfg(feature = "mcp")]
#[tokio::test(flavor = "current_thread")]
async fn mcp_servers_change_reaches_the_native_face_once_per_registry_change() {
    use pir::plugins::builtin::McpPlugin;

    let temp = TempDir::new("mcp-native-change");
    let extension_path = temp.0.join("mcp_ext.ts");
    std::fs::write(
        &extension_path,
        r#"
        export default function (pi) {
            globalThis.__mcpChangeCount = 0;
            pi.on("mcp_servers_change", () => {
                globalThis.__mcpChangeCount = (globalThis.__mcpChangeCount ?? 0) + 1;
            });
            pi.registerMcpServer("native-face", {
                command: "definitely-not-a-real-command-13579",
                enabled: false,
            });
        }
        "#,
    )
    .expect("write extension");
    let Ok(handle) = ExtensionHandle::start(extension_config(&temp.0, false)) else {
        return; // build without the extensions feature
    };
    let loaded = handle
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("load");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let (recorder, events) = EventRecorder::new();
    let host = PluginHost::build(
        Some(handle.clone()),
        vec![
            Arc::new(McpPlugin::with_cwd(&temp.0, &temp.0)) as Arc<dyn AgentPlugin>,
            recorder as Arc<dyn AgentPlugin>,
        ],
    );

    // The registration is queued at host build; the first dispatch's refresh
    // tail flushes it to both faces exactly once.
    let mut payload = json!({ "type": "session_start", "reason": "startup" });
    host.emit("session_start", &mut payload)
        .await
        .expect("emit session_start");
    assert_eq!(
        event_count(&events, "mcp_servers_change"),
        1,
        "one native copy for the build-time registration"
    );
    let first = payloads(&events, "mcp_servers_change")[0].clone();
    assert_eq!(first["type"], json!("mcp_servers_change"));
    let servers = first["servers"].as_array().expect("servers array");
    assert_eq!(servers.len(), 1, "extension-registered only: {servers:?}");
    assert_eq!(servers[0]["name"], json!("native-face"));
    assert_eq!(
        servers[0]["config"]["command"],
        json!("definitely-not-a-real-command-13579")
    );
    let js: Value = handle
        .eval_json("JSON.stringify(globalThis.__mcpChangeCount)")
        .await
        .expect("eval JS change count");
    assert_eq!(js, json!(1), "the JS face keeps its single copy");

    // No per-dispatch re-emission: an event that changes nothing delivers
    // nothing.
    let mut payload = json!({ "type": "turn_start" });
    host.emit("turn_start", &mut payload)
        .await
        .expect("emit turn_start");
    assert_eq!(
        event_count(&events, "mcp_servers_change"),
        1,
        "an unrelated dispatch must not re-emit the change"
    );

    // Removing the extension-registered server (a later JS definition write
    // that the next rebuild observes) delivers again.
    let remove_path = temp.0.join("mcp_remove.ts");
    std::fs::write(
        &remove_path,
        r#"
        export default function (pi) {
            pi.unregisterMcpServer("native-face");
        }
        "#,
    )
    .expect("write remove fixture");
    let loaded = handle
        .load(std::slice::from_ref(&remove_path))
        .await
        .expect("load remove");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    let mut payload = json!({ "type": "turn_start" });
    host.emit("turn_start", &mut payload)
        .await
        .expect("emit turn_start");
    assert_eq!(
        event_count(&events, "mcp_servers_change"),
        2,
        "the removal rebuild delivers one native copy"
    );
    let second = payloads(&events, "mcp_servers_change")[1].clone();
    assert!(
        second["servers"].as_array().expect("servers").is_empty(),
        "the removed server is gone from the payload: {second}"
    );
    let js: Value = handle
        .eval_json("JSON.stringify(globalThis.__mcpChangeCount)")
        .await
        .expect("eval JS change count");
    assert_eq!(js, json!(2), "the JS face sees the removal once");

    // `PluginHost::reload` rebuilds and flushes too, with no dispatch in
    // between.
    let reload_path = temp.0.join("mcp_reload.ts");
    std::fs::write(
        &reload_path,
        r#"
        export default function (pi) {
            pi.registerMcpServer("reload-face", {
                command: "definitely-not-a-real-command-24680",
                enabled: false,
            });
        }
        "#,
    )
    .expect("write reload fixture");
    let loaded = handle
        .load(std::slice::from_ref(&reload_path))
        .await
        .expect("load reload");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    host.reload().await.expect("reload");
    assert_eq!(
        event_count(&events, "mcp_servers_change"),
        3,
        "the reload rebuild delivers one native copy"
    );
    let third = payloads(&events, "mcp_servers_change")[2].clone();
    assert!(
        third["servers"]
            .as_array()
            .expect("servers")
            .iter()
            .any(|server| server["name"] == json!("reload-face")),
        "the reload-registered server is in the payload: {third}"
    );
    host.shutdown().await;
}

// ---------------------------------------------------------------------------
// session_before_tree: cancellable pre-navigation, both faces
// ---------------------------------------------------------------------------

/// A native plugin that cancels every `session_before_tree` and records the
/// payloads it observed.
struct BeforeTreeCancel {
    info: PluginInfo,
    events: Recorded,
}

impl AgentPlugin for BeforeTreeCancel {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn events(&self) -> EventInterest {
        EventInterest::List(vec!["session_before_tree".to_owned()])
    }

    fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
        Box::pin(async move {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((event.name.to_string(), event.payload.clone()));
            if event.name.as_ref() == "session_before_tree" {
                PluginEventOutcome::SessionBefore { cancel: true }
            } else {
                PluginEventOutcome::None
            }
        })
    }
}

/// Counts summarizer requests so a cancelled navigation can prove the model
/// was never called.
struct CountingProvider {
    calls: Arc<AtomicUsize>,
}

impl pir::ai::provider::Provider for CountingProvider {
    fn id(&self) -> &str {
        "hook-fake"
    }

    fn name(&self) -> &str {
        "Hook coverage counting fake"
    }

    fn get_models(&self) -> Vec<Model> {
        vec![fake_model()]
    }

    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        _options: pir::ai::types::StreamOptions,
    ) -> AssistantMessageEventStream {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let stream = AssistantMessageEventStream::new();
        stream.push(AssistantMessageEventStream::done_event(
            TerminalReason::Stop,
            AssistantMessage {
                api: "test".into(),
                provider: "hook-fake".into(),
                model: "hook-coverage-model".into(),
                content: vec![ContentBlock::Text(TextContent {
                    text: "extension summary".into(),
                    text_signature: None,
                })],
                stop_reason: StopReason::Stop,
                ..AssistantMessage::default()
            },
        ));
        stream
    }

    fn api_key_auth(&self) -> Vec<pir::ai::auth::ApiKeyAuth> {
        Vec::new()
    }
}

fn user_message(text: &str) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: vec![ContentBlock::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })],
        tools_added: None,
        tools_removed: None,
        timestamp: 1,
        sections: None,
    })
}

fn assistant_message(text: &str) -> AssistantMessage {
    AssistantMessage {
        api: "test".into(),
        provider: "hook-fake".into(),
        model: "hook-coverage-model".into(),
        content: vec![ContentBlock::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })],
        stop_reason: StopReason::Stop,
        ..AssistantMessage::default()
    }
}

/// `u1 -> a1` trunk with a `u1 -> u2 -> u3` branch; the leaf is `u3`.
fn branched_session() -> (SessionManager, Vec<String>) {
    let mut session = SessionManager::in_memory(".", None).expect("in-memory session");
    let u1 = session
        .append_message(user_message("first"))
        .expect("append u1");
    let a1 = session
        .append_message(Message::Assistant(assistant_message("answer")))
        .expect("append a1");
    session.branch(&u1).expect("branch");
    let u2 = session
        .append_message(user_message("second"))
        .expect("append u2");
    let u3 = session
        .append_message(user_message("third"))
        .expect("append u3");
    (session, vec![u1, a1, u2, u3])
}

fn tree_agent_config(
    cwd: &Path,
    handle: ExtensionHandle,
    storage: SessionManager,
    calls: Arc<AtomicUsize>,
) -> AgentSessionConfig {
    let mut config = session_config(cwd, &handle);
    config.session = Some(storage);
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(CountingProvider { calls }));
    config.provider_registry = Arc::new(registry);
    config
}

#[tokio::test(flavor = "current_thread")]
async fn session_before_tree_native_cancel_keeps_the_leaf_and_skips_summary() {
    let temp = TempDir::new("tree-native-cancel");
    let (storage, ids) = branched_session();
    let [u1, a1, _u2, u3] = [
        ids[0].clone(),
        ids[1].clone(),
        ids[2].clone(),
        ids[3].clone(),
    ];
    let handle = ExtensionHandle::start_plan_only(extension_config(&temp.0, false));
    let events: Recorded = Arc::new(Mutex::new(Vec::new()));
    let cancel = Arc::new(BeforeTreeCancel {
        info: PluginInfo::inline("tree-cancel"),
        events: Arc::clone(&events),
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let session = AgentSession::new_arc_with_plugins(
        tree_agent_config(&temp.0, handle, storage, Arc::clone(&calls)),
        vec![cancel],
    );

    let outcome = session
        .navigate_tree(&a1, true, None, false, 16_384)
        .await
        .expect("session storage");
    let navigation = outcome.expect("navigation");
    assert!(navigation.cancelled, "the native handler cancelled");
    assert!(!navigation.aborted);
    assert_eq!(navigation.summary_entry_id, None);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "a cancelled navigation never calls the summarizer"
    );
    let storage = session.session_manager().expect("session storage");
    assert_eq!(
        storage.lock().await.leaf_id(),
        Some(u3.as_str()),
        "the leaf did not move"
    );

    let records = payloads(&events, "session_before_tree");
    assert_eq!(records.len(), 1, "exactly one native copy");
    let preparation = &records[0]["preparation"];
    assert_eq!(preparation["targetId"], json!(a1));
    assert_eq!(preparation["oldLeafId"], json!(u3));
    assert_eq!(preparation["commonAncestorId"], json!(u1));
    assert_eq!(preparation["userWantsSummary"], json!(true));
    assert_eq!(
        preparation["entriesToSummarize"].as_array().map(Vec::len),
        Some(2),
        "the abandoned u2 -> u3 branch: {preparation}"
    );
    assert_eq!(records[0]["signal"]["aborted"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn session_before_tree_js_cancel_keeps_the_leaf_and_is_delivered_once() {
    let temp = TempDir::new("tree-js-cancel");
    let extension_path = temp.0.join("tree_cancel.ts");
    std::fs::write(
        &extension_path,
        r#"
        export default function (pi) {
            globalThis.__treeEvents = 0;
            globalThis.__treeTarget = null;
            pi.on("session_before_tree", (event) => {
                globalThis.__treeEvents += 1;
                globalThis.__treeTarget = event.preparation.targetId;
                return { cancel: true };
            });
        }
        "#,
    )
    .expect("write extension");
    let Ok(handle) = ExtensionHandle::start(extension_config(&temp.0, false)) else {
        return;
    };
    let loaded = handle
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("load");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let (storage, ids) = branched_session();
    let [_u1, a1, _u2, u3] = [
        ids[0].clone(),
        ids[1].clone(),
        ids[2].clone(),
        ids[3].clone(),
    ];
    let (recorder, events) = EventRecorder::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let session = AgentSession::new_arc_with_plugins(
        tree_agent_config(&temp.0, handle.clone(), storage, Arc::clone(&calls)),
        vec![recorder],
    );

    let navigation = session
        .navigate_tree(&a1, true, None, false, 16_384)
        .await
        .expect("session storage")
        .expect("navigation");
    assert!(navigation.cancelled, "the JS handler cancelled");
    assert_eq!(navigation.summary_entry_id, None);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no summarizer request");
    let storage = session.session_manager().expect("session storage");
    assert_eq!(
        storage.lock().await.leaf_id(),
        Some(u3.as_str()),
        "the leaf did not move"
    );

    // The JS adapter sits before inline plugins in this test's plan, so its
    // `cancel: true` short-circuits the ordered list (upstream runner
    // semantics: the first cancel ends the emit). The non-cancel test below
    // pins the "one copy per face" invariant.
    let js: Value = handle
        .eval_json("JSON.stringify(globalThis.__treeEvents)")
        .await
        .expect("eval JS tree count");
    assert_eq!(js, json!(1), "the JS face sees the event exactly once");
    let js_target: Value = handle
        .eval_json("JSON.stringify(globalThis.__treeTarget)")
        .await
        .expect("eval JS tree target");
    assert_eq!(js_target, json!(a1), "the JS face got the preparation");
    assert_eq!(
        event_count(&events, "session_tree"),
        0,
        "a cancelled navigation emits no session_tree"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn session_before_tree_non_cancel_handler_leaves_navigation_unchanged() {
    let temp = TempDir::new("tree-js-pass");
    let extension_path = temp.0.join("tree_pass.ts");
    std::fs::write(
        &extension_path,
        r#"
        export default function (pi) {
            globalThis.__treeEvents = 0;
            pi.on("session_before_tree", () => {
                globalThis.__treeEvents += 1;
            });
        }
        "#,
    )
    .expect("write extension");
    let Ok(handle) = ExtensionHandle::start(extension_config(&temp.0, false)) else {
        return;
    };
    let loaded = handle
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("load");
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let (storage, ids) = branched_session();
    let a1 = ids[1].clone();
    let (recorder, events) = EventRecorder::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let session = AgentSession::new_arc_with_plugins(
        tree_agent_config(&temp.0, handle.clone(), storage, Arc::clone(&calls)),
        vec![recorder],
    );

    let navigation = session
        .navigate_tree(&a1, false, None, false, 16_384)
        .await
        .expect("session storage")
        .expect("navigation");
    assert!(!navigation.cancelled, "a non-cancel handler passes");
    assert!(!navigation.aborted);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no summary requested");
    let storage = session.session_manager().expect("session storage");
    assert_eq!(
        storage.lock().await.leaf_id(),
        Some(a1.as_str()),
        "the leaf moved to the target"
    );

    assert_eq!(
        event_count(&events, "session_before_tree"),
        1,
        "one native copy"
    );
    let js: Value = handle
        .eval_json("JSON.stringify(globalThis.__treeEvents)")
        .await
        .expect("eval JS tree count");
    assert_eq!(js, json!(1), "one JS copy");
}

// ---------------------------------------------------------------------------
// terminal_input (raw terminal input, TUI producer)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Registry / lifecycle invariants
// ---------------------------------------------------------------------------

/// The known-event registry is the single source for both faces: every wired
/// event must be registrable through `pi.on`/`EventInterest::List`, the
/// synthetic names with native emit sites must be declarable natively, and the
/// four registry lists must not overlap.
#[test]
fn known_event_registry_is_the_union_of_the_face_lists_without_duplicates() {
    use pir::plugins::coverage::{
        is_known_event, known_event_names, NATIVE_ONLY_EVENTS, TEST_ONLY_EVENTS,
    };
    use pir::plugins::EventInterest;

    let all: Vec<&str> = WIRED_NATIVE_EVENTS
        .iter()
        .chain(NATIVE_ONLY_EVENTS.iter())
        .chain(SYNTHETIC_EVENTS.iter())
        .chain(TEST_ONLY_EVENTS.iter())
        .copied()
        .collect();
    let mut unique = all.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        unique.len(),
        all.len(),
        "an event name is listed in more than one face registry: {all:?}"
    );
    let known: Vec<&str> = known_event_names().collect();
    assert_eq!(
        known, all,
        "known_event_names() must expose exactly the four registry lists"
    );

    for event in WIRED_NATIVE_EVENTS.iter().chain(SYNTHETIC_EVENTS.iter()) {
        assert!(
            is_known_event(event),
            "`{event}` is emitted but not accepted by pi.on/EventInterest"
        );
        let interest = EventInterest::List(vec![(*event).to_owned()]);
        assert!(
            pir::plugins::coverage::invalid_native_event_names(&interest).is_empty(),
            "`{event}` has a native emit site but is rejected by the native \
             declaration validator"
        );
    }
}

/// Every name the registry advertises is accepted by the real `pi.on`
/// (load-time validation + the `terminal_input` special case). This is the
/// registration half of `wired event -> registration -> emit -> test`.
#[tokio::test(flavor = "current_thread")]
async fn every_known_event_name_is_accepted_by_pi_on() {
    let temp = TempDir::new("known-events-pi-on");
    let names: Vec<&str> = pir::plugins::coverage::known_event_names().collect();
    let array = serde_json::to_string(&names).expect("event names as JSON");
    let extension_path = temp.0.join("all-known-events.ts");
    std::fs::write(
        &extension_path,
        format!(
            r#"
        export default function (pi) {{
            for (const name of {array}) {{
                pi.on(name, () => {{}});
            }}
        }}
        "#
        ),
    )
    .expect("write extension");
    let runtime = ExtensionHandle::start(extension_config(&temp.0, false))
        .expect("the QuickJS runtime must start; a skipped start would make this test vacuous");
    let loaded = runtime
        .load(std::slice::from_ref(&extension_path))
        .await
        .expect("load all-known-events");
    assert!(
        loaded.errors.is_empty(),
        "every registry name must pass pi.on's fail-closed check: {:?}",
        loaded.errors
    );
    let counts: Value = runtime
        .eval_json("__pir_handlerCountsJson()")
        .await
        .expect("handler counts");
    // Every advertised name must have registered exactly one handler: a name
    // rejected by `pi.on` (or silently routed nowhere) fails on its own row
    // instead of being hidden behind the `terminal_input` special case.
    for name in &names {
        assert_eq!(
            counts[*name],
            json!(1),
            "pi.on(\"{name}\") must register exactly one handler: {counts}"
        );
    }
}

/// `on_init` is exactly-once per host (explicit call, a second explicit call,
/// and the implicit before-first-emit call all collapse) and `on_shutdown` is
/// exactly-once under racing teardown. Panic isolation for both hooks is
/// covered by `plugins_unified::native_lifecycle_panics_are_isolated_*`.
#[tokio::test(flavor = "current_thread")]
async fn init_and_shutdown_hooks_run_exactly_once() {
    struct LifecycleCounter {
        info: PluginInfo,
        init: Arc<AtomicUsize>,
        shutdown: Arc<AtomicUsize>,
        reload: Arc<AtomicUsize>,
    }

    impl AgentPlugin for LifecycleCounter {
        fn info(&self) -> &PluginInfo {
            &self.info
        }

        fn on_init(&self) -> PluginFuture<'_, anyhow::Result<()>> {
            self.init.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }

        fn on_reload(&self) -> PluginFuture<'_, anyhow::Result<()>> {
            self.reload.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }

        fn on_shutdown(&self) -> PluginFuture<'_, anyhow::Result<()>> {
            self.shutdown.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    let init = Arc::new(AtomicUsize::new(0));
    let shutdown = Arc::new(AtomicUsize::new(0));
    let reload = Arc::new(AtomicUsize::new(0));
    let host = PluginHost::build(
        None,
        vec![Arc::new(LifecycleCounter {
            info: PluginInfo::inline("hook-coverage-lifecycle"),
            init: Arc::clone(&init),
            shutdown: Arc::clone(&shutdown),
            reload: Arc::clone(&reload),
        }) as Arc<dyn AgentPlugin>],
    );

    assert!(host.run_init_hooks().await.is_empty());
    assert!(host.run_init_hooks().await.is_empty());
    let mut payload = json!({ "type": "session_start", "reason": "startup" });
    host.emit("session_start", &mut payload)
        .await
        .expect("emit after init hooks");
    assert_eq!(
        init.load(Ordering::SeqCst),
        1,
        "on_init must run exactly once across explicit and implicit entry points"
    );

    host.reload().await.expect("reload");
    assert_eq!(
        reload.load(Ordering::SeqCst),
        1,
        "on_reload must run exactly once per reload call"
    );

    host.shutdown().await;
    host.shutdown().await;
    assert_eq!(
        shutdown.load(Ordering::SeqCst),
        1,
        "on_shutdown must run exactly once under racing/duplicate teardown"
    );

    // The read-only (`session_tree`) and raw-terminal-input entries are also
    // dispatches: a bound host must run `on_init` before their first event,
    // not defer it to the first `emit`/`emit_native`.
    for (label, event) in [
        ("read-only", "session_tree"),
        ("terminal", "terminal_input"),
    ] {
        let init = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicUsize::new(0));
        let reload = Arc::new(AtomicUsize::new(0));
        let name = format!("hook-coverage-{label}");
        let host = PluginHost::build(
            None,
            vec![Arc::new(LifecycleCounter {
                info: PluginInfo::inline(&name),
                init: Arc::clone(&init),
                shutdown: Arc::clone(&shutdown),
                reload: Arc::clone(&reload),
            }) as Arc<dyn AgentPlugin>],
        );
        // The implicit-init gate runs only for a BOUND host (the contract the
        // comment above states: a host whose service context is attached). An
        // unbound pre-bind dispatch belongs to startup assembly and leaves
        // `on_init` to the first bound entry point.
        host.bind_context(pir::plugins::plugin::services::PluginServices::new().build());
        if event == "session_tree" {
            host.emit_read_only_json("session_tree", "{}".to_owned(), None)
                .await;
        } else {
            host.dispatch_terminal_input("x").await;
        }
        assert_eq!(
            init.load(Ordering::SeqCst),
            1,
            "on_init must precede the first {label} dispatch"
        );
        host.shutdown().await;
    }
}

/// G2 regression: the native `project_trust` fan-out is spawned by the session
/// constructors only AFTER `bind_context`, so `emit_native`'s bound-context
/// init gate runs `on_init` before the event. On the old build-time spawn a
/// multi-thread runtime could start the task on another worker before the
/// bind, dispatching `project_trust` first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_project_trust_observes_on_init_first_on_a_multi_thread_runtime() {
    struct InitOrderRecorder {
        info: PluginInfo,
        trace: Arc<Mutex<Vec<&'static str>>>,
    }

    impl AgentPlugin for InitOrderRecorder {
        fn info(&self) -> &PluginInfo {
            &self.info
        }

        fn events(&self) -> EventInterest {
            EventInterest::List(vec!["project_trust".to_owned()])
        }

        fn on_init(&self) -> PluginFuture<'_, anyhow::Result<()>> {
            self.trace
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("on_init");
            Box::pin(async { Ok(()) })
        }

        fn on_event<'a>(&'a self, event: PluginEvent<'a>) -> PluginFuture<'a, PluginEventOutcome> {
            let name = event.name.to_string();
            let trace = Arc::clone(&self.trace);
            Box::pin(async move {
                if name == "project_trust" {
                    trace
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push("project_trust");
                }
                PluginEventOutcome::None
            })
        }
    }

    let temp = TempDir::new("project-trust-init-order");
    let handle = ExtensionHandle::start_plan_only(extension_config(&temp.0, false));
    let trace = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::new(InitOrderRecorder {
        info: PluginInfo::inline("hook-coverage-project-trust-order"),
        trace: Arc::clone(&trace),
    });
    // Explicit agent dir: the session (and its trust resolution) is bound to the
    // fixture as an argument, so no process pin — and no lock — is needed.
    let _session = AgentSession::new_arc_with_plugins_and_host_in(
        session_config(&temp.0, &handle),
        vec![recorder as Arc<dyn AgentPlugin>],
        None,
        Some(temp.0.clone()),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let delivered = trace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&"project_trust");
        if delivered {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the native project_trust fan-out never reached the plugin"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        *trace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec!["on_init", "project_trust"],
        "on_init must complete before project_trust on a multi-thread runtime"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn terminal_input_reaches_the_native_fan_out_exactly_once() {
    let temp = TempDir::new("terminal-input");
    // Plan-only handle: the JS adapter is present in the ordered list but has
    // no runtime; the native recorder is still reached exactly once.
    let handle = ExtensionHandle::start_plan_only(extension_config(&temp.0, true));
    let (recorder, events) = EventRecorder::new();
    let host = PluginHost::build(Some(handle), vec![recorder as Arc<dyn AgentPlugin>]);
    assert!(
        host.has_terminal_input_handlers(),
        "the recorder's EventInterest::All registers terminal-input interest"
    );

    let action = host.dispatch_terminal_input("!").await;
    assert_eq!(
        action,
        TerminalInputAction::Pass,
        "a pass handler changes nothing"
    );

    let rows = events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let terminal: Vec<_> = rows
        .iter()
        .filter(|(event, _)| event == "terminal_input")
        .collect();
    assert_eq!(terminal.len(), 1, "one native copy per physical input");
    assert_eq!(
        terminal[0].1,
        json!({ "data": "!" }),
        "the native payload is the canonical raw chunk"
    );
}

// ---------------------------------------------------------------------------
// M9: concurrent FIRST init-hook passes run exactly once
// ---------------------------------------------------------------------------

/// M9: `run_init_hooks` was a check-then-act race on the `init_hooks_run`
/// atomic: two callers arriving on the first dispatch both observed `false`
/// and each ran every plugin's `on_init`, so a side-effecting hook (listener
/// registration, a file write) executed twice. The pass is serialized now; the
/// loser observes the completed flag and returns empty.
///
/// The hook is async and waits on a channel whose sender the test drops only
/// after both callers are inside `run_init_hooks`, so pre-fix both pass the
/// guard before either finishes. The assertion is on the observable side
/// effect count, not on timing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_first_init_hook_passes_run_exactly_once() {
    use tokio::sync::Notify;

    struct SlowInit {
        info: PluginInfo,
        runs: Arc<AtomicUsize>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    impl AgentPlugin for SlowInit {
        fn info(&self) -> &PluginInfo {
            &self.info
        }

        fn on_init(&self) -> PluginFuture<'_, anyhow::Result<()>> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            let entered = Arc::clone(&self.entered);
            let release = Arc::clone(&self.release);
            Box::pin(async move {
                // Announce that a pass is RUNNING, then hold until released.
                entered.notify_one();
                release.notified().await;
                Ok(())
            })
        }
    }

    let runs = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let host = Arc::new(PluginHost::build(
        None,
        vec![Arc::new(SlowInit {
            info: PluginInfo::inline("m9-slow-init"),
            runs: Arc::clone(&runs),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        }) as Arc<dyn AgentPlugin>],
    ));

    let first = tokio::spawn({
        let host = Arc::clone(&host);
        async move { host.run_init_hooks().await }
    });
    // Let the first pass reach the hook before starting the second caller.
    entered.notified().await;
    let second = tokio::spawn({
        let host = Arc::clone(&host);
        async move { host.run_init_hooks().await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    // Release the first pass; a serialized second caller then observes the
    // completed flag instead of starting its own.
    release.notify_waiters();
    let (a, b) = (first.await.expect("first"), second.await.expect("second"));

    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "on_init must run once across concurrent first callers (a={a:?}, b={b:?})"
    );
}
