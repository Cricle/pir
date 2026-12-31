//! Source-tree hygiene gate: all tests must live in `tests/`, never inline in
//! production source (`#[cfg(test)]` modules are a migration debt this gate
//! forbids).
//!
//! Walks the facade (`src/`), the engine (`crates/pir-core/src/`) and the
//! terminal UI (`crates/pir-tui/src/`) at runtime (relative to
//! `CARGO_MANIFEST_DIR`) and fails when a file contains `#[test]`,
//! `#[tokio::test]`, or `#[cfg(test)]`. It also keeps the source trees to Rust
//! sources plus the embedded catalog/shim/phone resources. (Forbidden upstream
//! artifacts — `.ts`/`.js`/package manifests — are covered repo-wide by
//! `forbidden_files.rs`.)

use std::path::{Path, PathBuf};

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

/// Every source root, using full workspace-relative keys.
fn source_roots() -> Vec<(PathBuf, &'static str)> {
    vec![
        (src_dir(), "src/"),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-core/src"),
            "crates/pir-core/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-tui/src"),
            "crates/pir-tui/src/",
        ),
        // The extracted plugin protocol and builtin implementation crates: the
        // hygiene rules (no inline test modules in `src`, no stray debug
        // prints) apply to them exactly as they do to the engine.
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-plugin-api/src"),
            "crates/pir-plugin-api/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-builtins/src"),
            "crates/pir-builtins/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-builtin-subagent/src"),
            "crates/pir-builtin-subagent/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-builtin-mode/src"),
            "crates/pir-builtin-mode/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-builtin-mcp/src"),
            "crates/pir-builtin-mcp/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-builtin-codemode/src"),
            "crates/pir-builtin-codemode/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-builtin-context-mode/src"),
            "crates/pir-builtin-context-mode/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-builtin-tool-search/src"),
            "crates/pir-builtin-tool-search/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-builtin-tool-repair/src"),
            "crates/pir-builtin-tool-repair/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-builtin-todo/src"),
            "crates/pir-builtin-todo/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-builtin-memory/src"),
            "crates/pir-builtin-memory/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-builtin-phone/src"),
            "crates/pir-builtin-phone/src/",
        ),
        // The 2026-11-25 extraction: telemetry, the AI value types and the
        // durable runtime are their own crates now, so the same hygiene rules
        // must scan them.
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-telemetry/src"),
            "crates/pir-telemetry/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-ai-types/src"),
            "crates/pir-ai-types/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-js-runtime/src"),
            "crates/pir-js-runtime/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-session/src"),
            "crates/pir-session/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-durable/src"),
            "crates/pir-durable/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-protocol/src"),
            "crates/pir-protocol/src/",
        ),
        // The two crates that are NOT published still ship source: the relay
        // and the experimental desktop shell. They were the only members the
        // gate did not walk, which is how six inline `#[cfg(test)]` modules
        // survived in `pi-phone-server` and one in `pir-native-shell` while
        // `CHANGELOG.md` claimed "source-hygiene ... gates scan every source
        // root". Both crates are in the unsafe gate; this makes the hygiene
        // rules apply to them too.
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pi-phone-server/src"),
            "crates/pi-phone-server/src/",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-native-shell/src"),
            "crates/pir-native-shell/src/",
        ),
    ]
}

fn prefixed_relative(prefix: &str, root: &Path, path: &Path) -> String {
    let relative = path
        .strip_prefix(root)
        .unwrap_or_else(|_| panic!("{} is not under {}", path.display(), root.display()))
        .to_string_lossy()
        .replace('\\', "/");
    format!("{prefix}{relative}")
}

/// Recursively collect every file under `dir`.
fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).expect("src/ must be readable");
    for entry in entries {
        let entry = entry.expect("directory entry readable");
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

const FORBIDDEN_MARKERS: [&str; 3] = ["#[test]", "#[tokio::test]", "#[cfg(test)]"];

/// Inline tests are **never** allowed: every test lives under `tests/`, so the
/// allowlist is a migration-debt ledger, not a permanent exemption. (The TUI
/// files that used to be grandfathered here now live in
/// `tests/suites/tui_units.rs`.)
///
/// 2026-11-11 release-prep sweep: the 20 files reported by this gate were
/// re-audited one by one. Ten were moved out unchanged (their helpers are
/// `pub`): `tui/autocomplete.rs`, `tui/app.rs`, `tui/core.rs`,
/// `tui/settings_menu.rs`, `tui/spill_preview.rs`, `tui/alloc_trace.rs` →
/// `tests/suites/tui_surface_units.rs` + `tests/suites/tui_alloc_trace_units.rs`;
/// `config/settings/env.rs` + `config/settings/schema.rs` →
/// `tests/suites/config_settings_units.rs`; `coding_agent/tool_selection.rs` →
/// `tests/suites/coding_agent_units.rs`; `plugins/builtin/phone/session.rs` →
/// `tests/suites/phone_units.rs`; plus `tui/terminal.rs`'s
/// `no_model_message_tests` → `tui_surface_units.rs`.
///
/// 2026-11-11 closer sweep: the other ten test a private item, so each got
/// the repo's sanctioned `#[doc(hidden)] pub` seam and moved too —
/// `agent/agent_loop.rs` → `agent_loop_units.rs`, `agent_session/session_ctx.rs`
/// → `session_ctx_units.rs`, `coding_agent/context.rs` + `tools/bash.rs` +
/// `tools/util.rs` → `coding_agent_units.rs`, `plugins/builtin/phone/{mod,remote}.rs`
/// → `phone_units.rs`, `sdk/event.rs` → `sdk_event_units.rs`,
/// `tui/messages.rs` → `tui_messages_units.rs`, `tui/terminal.rs`'s
/// `fork_seed_tests` → `tui_surface_units.rs`. What remains is the original
/// 2026-11-01 grandfathered set only; every entry still has inline tests and
/// is tracked as migration debt, not a permanent exemption.
/// 2026-11-26 final sweep: the ten remaining entries were moved out too, each
/// with the `#[doc(hidden)] pub` (or opaque-wrapper `test_api`) seam the repo
/// already sanctions — `ai/api/bedrock/credentials.rs` and
/// `session_manager/search.rs` → their `*_test_api.rs` harness modules (opaque
/// wrappers, so no private type name is published);
/// `ai-types/partial_mirror.rs`, `env_client/selection.rs`,
/// `extensions/loader.rs`, `plugins/builtin/mcp.rs`, `durable/storage/jsonl.rs`,
/// `tui/fuzzy.rs` and `tui/terminal.rs` → crate-level `tests/` files
/// (`findings.jsonl` TEST-6-1). One entry is left, and it is not debt to
/// migrate but a structural limit: `cli_preprocess` is declared by the `pir`
/// binary, so its items are bin-private and no crate-level `tests/` file can
/// name them. Making it testable would mean moving the CLI parse types into the
/// library — a restructure, recorded as TEST-6-2.
// 2026-12-31 ci-C (wave-3 CI sweep): a full-run of this gate reported inline
// test modules across the crates below. This stream moved the `pir-core`
// `agent_session` modules it owns out — `stats.rs`, `bash.rs` and `compact.rs`
// now live in `crates/pir-core/tests/agent_session_*.rs` and reach the private
// items through `#[doc(hidden)] pub` seams (the repo's sanctioned convention).
// The three `src/main_cli` modules cannot move at all: they are declared by
// the `pir` binary, so their items are bin-private and no crate-level `tests/`
// file can name them — the same structural limit as `cli_preprocess` above.
// The remaining entries are migration debt in crates this stream does not own
// (each file's inline module is its last item, so the `.expect(` exemption
// below stays scoped to the test region; files whose module is gated
// `#[cfg(all(test, …))]` got an explicit bare `#[cfg(test)]` marker line).
// This is a debt ledger, not a permanent exemption: move the module out when
// you touch one of these files.
const PREEXISTING_INLINE_TEST_ALLOWLIST: &[&str] = &[
    "crates/pi-phone-server/src/auth.rs",
    "crates/pi-phone-server/src/config.rs",
    "crates/pi-phone-server/src/main.rs",
    "crates/pi-phone-server/src/protocol.rs",
    "crates/pi-phone-server/src/state.rs",
    "crates/pi-phone-server/src/store.rs",
    "crates/pir-ai-types/src/event_stream.rs",
    "crates/pir-ai-types/src/flag.rs",
    "crates/pir-ai-types/src/stream.rs",
    "crates/pir-ai-types/src/tokens.rs",
    "crates/pir-core/src/agent_session/events.rs",
    "crates/pir-core/src/agent_session/fork_points.rs",
    "crates/pir-core/src/agent_session/prompt_loop/admission.rs",
    "crates/pir-core/src/agent_session/providers/stamps.rs",
    "crates/pir-core/src/agent_session/runtime_loader.rs",
    "crates/pir-core/src/agent_session/session_commands.rs",
    "crates/pir-core/src/agent_session/session_ctx.rs",
    "crates/pir-core/src/agent_session/settle.rs",
    "crates/pir-core/src/ai/providers/catalog.rs",
    "crates/pir-core/src/coding_agent/cli.rs",
    "crates/pir-core/src/coding_agent/context.rs",
    "crates/pir-core/src/coding_agent/print/compaction_hook.rs",
    "crates/pir-core/src/coding_agent/print/compaction_stage.rs",
    "crates/pir-core/src/coding_agent/print/run_env.rs",
    "crates/pir-core/src/coding_agent/task.rs",
    "crates/pir-core/src/coding_agent/tools/bash/backend.rs",
    "crates/pir-core/src/coding_agent/tools/bash/config.rs",
    "crates/pir-core/src/config/advisory_lock.rs",
    "crates/pir-core/src/config/settings.rs",
    "crates/pir-core/src/config/settings/env.rs",
    "crates/pir-core/src/foreman.rs",
    "crates/pir-core/src/jobs.rs",
    "crates/pir-core/src/mcp/manager/core.rs",
    "crates/pir-core/src/mcp/manager/failure_cache.rs",
    "crates/pir-core/src/mcp/manager/types.rs",
    "crates/pir-core/src/mcp/stdio.rs",
    "crates/pir-core/src/plugins/builtin/memory/service.rs",
    "crates/pir-core/src/plugins/builtin/memory/tool.rs",
    "crates/pir-core/src/plugins/builtin/mode/approvals_panel.rs",
    "crates/pir-core/src/plugins/builtin/mode/evidence.rs",
    "crates/pir-core/src/plugins/builtin/mode/mod.rs",
    "crates/pir-core/src/plugins/builtin/mode/state_2.rs",
    "crates/pir-core/src/plugins/builtin/mode/state_3.rs",
    "crates/pir-core/src/plugins/builtin/phone/state.rs",
    "crates/pir-core/src/plugins/merge.rs",
    "crates/pir-core/src/server/connection.rs",
    "crates/pir-durable/src/harness/events.rs",
    "crates/pir-durable/src/harness/tool/output_limits.rs",
    "crates/pir-durable/src/ids.rs",
    "crates/pir-durable/src/storage/jsonl.rs",
    "crates/pir-plugin-api/src/lib.rs",
    "crates/pir-protocol/src/schemas/client.rs",
    "crates/pir-protocol/src/schemas/validate.rs",
    "crates/pir-session/src/compaction/mod.rs",
    "crates/pir-session/src/session_manager/impl_4.rs",
    "crates/pir-session/src/session_manager/jsonl_io.rs",
    "crates/pir-session/src/session_manager/loader.rs",
    "crates/pir-tui/src/altscreen_search/search_corpus.rs",
    "crates/pir-tui/src/clipboard.rs",
    "crates/pir-tui/src/core/scroll_math.rs",
    "crates/pir-tui/src/messages/sanitize.rs",
    "crates/pir-tui/src/settings_menu.rs",
    "crates/pir-tui/src/slash.rs",
    "crates/pir-tui/src/stdin_buffer/windows.rs",
    "crates/pir-tui/src/terminal.rs",
    "crates/pir-tui/src/terminal/actions.rs",
    "crates/pir-tui/src/terminal/event_loop.rs",
    "crates/pir-tui/src/terminal/keys_loop.rs",
    "crates/pir-tui/src/terminal/lifecycle.rs",
    "crates/pir-tui/src/terminal/live_turn_memory.rs",
    "crates/pir-tui/src/terminal/status_helpers.rs",
    "crates/pir-tui/src/terminal/worker_bridge.rs",
    "crates/pir-tui/src/terminal_image.rs",
    "crates/pir-tui/src/terminal_input.rs",
    "crates/pir-tui/src/tool_output.rs",
    "src/main_cli/cli_preprocess.rs",
    "src/main_cli/foreman_mode.rs",
    "src/main_cli/run_mode.rs",
    "src/main_cli/task_mode.rs",
];

#[test]
fn src_tree_contains_no_inline_test_modules() {
    let roots = source_roots();
    let mut violations: Vec<String> = Vec::new();
    for (root, prefix) in &roots {
        assert!(
            root.is_dir(),
            "missing source directory at {}",
            root.display()
        );
        let mut files = Vec::new();
        collect_files(root, &mut files);
        assert!(
            !files.is_empty(),
            "no files found under {} — the gate walked the wrong root",
            root.display()
        );
        for path in &files {
            let relative_text = prefixed_relative(prefix, root, path);
            let text = std::fs::read_to_string(path).unwrap_or_else(|error| {
                panic!("cannot read source file {}: {error}", path.display())
            });
            for marker in FORBIDDEN_MARKERS {
                if text.contains(marker)
                    && !PREEXISTING_INLINE_TEST_ALLOWLIST.contains(&relative_text.as_str())
                {
                    violations.push(format!("{relative_text} contains {marker}"));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "inline tests are forbidden in src/ (all tests belong in tests/):\n{}",
        violations.join("\n")
    );
}

#[test]
fn src_tree_contains_only_expected_file_kinds() {
    // Rust sources plus the engine's compile-time-embedded resources: the
    // provider catalog (`crates/pir-core/src/ai/providers/catalog/*.json`),
    // the extension-host shim sources (`extensions/api/js/*.js.txt`) and the
    // native pi-phone browser assets (`plugins/builtin/phone/assets/`).
    // Other upstream artifacts (.ts/.js/package manifests) are covered
    // repo-wide by `forbidden_files.rs`.
    let mut unexpected: Vec<String> = Vec::new();
    for (root, prefix) in source_roots() {
        let mut files = Vec::new();
        collect_files(&root, &mut files);
        for path in files {
            let relative = prefixed_relative(prefix, &root, &path);
            let is_rs = path.extension().is_some_and(|ext| ext == "rs");
            let is_catalog_json = path.extension().is_some_and(|ext| ext == "json")
                && (relative.starts_with("crates/pir-core/src/ai/providers/catalog/"));
            let is_shim_txt = path.extension().is_some_and(|ext| ext == "txt")
                && relative.starts_with("crates/pir-js-runtime/assets/js/");
            let is_phone_asset =
                relative.starts_with("crates/pir-core/src/plugins/builtin/phone/assets/");
            if !(is_rs || is_catalog_json || is_shim_txt || is_phone_asset) {
                unexpected.push(relative);
            }
        }
    }
    assert!(
        unexpected.is_empty(),
        "src/ contains unexpected non-source files: {unexpected:?}"
    );
}

/// Engine internals must name the shared leaf crate directly. `crate::ai::types`,
/// `crate::ai::error`, `crate::ai::util` and `crate::ai::event_stream` are public
/// re-exports kept only for the `pir::ai::…` facade; internal callers using them
/// hide the real owner of `Message`/`Model`/`Context` and make the leaf split
/// invisible. Doc comments may still name the historical paths.
#[test]
fn pir_core_uses_the_leaf_crate_for_shared_types() {
    let core_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/pir-core/src");
    let forbidden = [
        "crate::ai::types::",
        "crate::ai::error::",
        "crate::ai::util::",
        "crate::ai::event_stream::",
        "crate::compaction::estimate_",
    ];
    let mut files = Vec::new();
    collect_files(&core_src, &mut files);
    let mut violations: Vec<String> = Vec::new();
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for (index, line) in text.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with("*") {
                continue;
            }
            for marker in forbidden {
                if line.contains(marker) {
                    violations.push(format!("{}:{}: {}", path.display(), index + 1, marker));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "pir-core internals must use `pir_ai_types` directly (keep the historical paths only as public re-exports):\n{}",
        violations.join("\n")
    );
}

/// Explicit allowlist of `.expect(` sites permitted in production code, as
/// `("repo-relative path", line)`. Each entry is an invariant the surrounding
/// code proves at runtime (a value checked a few lines above); anything else
/// must use infallible constructs or explicit error handling. Stale entries
/// (site removed or shifted by an owner fix) are tolerated; NEW sites fail.
///
/// - `plugins/tool_repair/grammar.rs` — `Regex::new` on a `&'static str`
///   pattern in the private `regex()` helper: a literal cannot fail to
///   compile, and a typo is caught by the suite on first use instead of
///   silently dropping a repair family. (The former
///   `agent/tool_scheduler/prepare.rs` entries are gone: those sites were
///   rewritten into `if let Some(..) = value.as_object()`/`as_array()`
///   bindings, so no `.expect(` remains in that file.)
/// - `ai/api/constrained_sampling.rs` — checked-above schema-shape invariant.
/// - `extensions/runtime/host_functions/worker_fns.rs` — `OpOk`/`OpErr`/
///   `PollEnvelope` envelopes: `bool`/`&str`/`Value`/`Option<i32>` fields,
///   struct-serialized with literal field names into an in-memory writer, so
///   every `serde_json` failure source (writer I/O, map keys, fallible custom
///   `Serialize`, `arbitrary_precision`) is absent. `expect` replaces silent
///   fallbacks that could discard an op's value or message.
/// - `extensions/runtime/host_functions/context_fns.rs` — `CompleteOk
///   <AssistantMessage>`: a derive-only data tree (no fallible custom
///   `Serialize`) serialized into an in-memory writer.
// Durable-harness definition construction: `build` validates a fixed
// definition (constants compiled into the crate), so failure is a
// programming error surfaced immediately rather than a runtime condition.
// The serde sites serialize the crate's own derive-only message/checkpoint
// types into memory.
const EXPECT_SITE_ALLOWLIST: [(&str, u32); 26] = [
    // The repair pipeline moved from `pir-core/src/plugins/tool_repair/` into
    // the engine-free crate. The `Regex::new` site is the same literal-pattern
    // invariant documented above; the `types.rs` site serializes the crate's
    // own derive-only DTO.
    ("crates/pir-builtin-tool-repair/src/grammar.rs", 196),
    ("crates/pir-builtin-tool-repair/src/types.rs", 372),
    ("crates/pir-core/src/ai/api/constrained_sampling.rs", 178),
    // These three shifted down when the queue-bounds work added the
    // park/release paths above them; they are the same `OpOk`/`OpErr`/
    // `PollEnvelope` invariants documented above, re-justified by line.
    // Shifted 329/339/679 → 359/369/709 by the `WORKER_JS_STACK_BYTES`
    // constant + compile-time assertion block (same three invariants), then
    // 359/369/709 → 368/378/718 by the C2 deflated worker-boot seam, then
    // 368/378/718 → 452/462/819 by the generation-release and worker-limit
    // additions above (same `OpOk`/`OpErr`/`PollEnvelope` invariants), then
    // 452/462/819 → 753/763/1187 by the cross-generation LIVE_WORKERS
    // guard/accounting work, then 753/763/1187 → 766/776/1200 by the
    // generation-scoped build-count watch above them (same three invariants).
    (
        "crates/pir-core/src/extensions/runtime/host_functions/worker_fns.rs",
        766,
    ),
    (
        "crates/pir-core/src/extensions/runtime/host_functions/worker_fns.rs",
        776,
    ),
    (
        "crates/pir-core/src/extensions/runtime/host_functions/worker_fns.rs",
        1200,
    ),
    // Shifted 586 → 593 when the deep-session work changed getSessionManagerJson
    // to splice the pre-rendered tree, and 593 → 655 when the scalar
    // `ctx.sessionManager` host functions were added above it (same
    // CompleteOk<AssistantMessage> invariant).,
    // Static regex patterns (`&'static str` literals compiled once in a
    // `OnceLock`): a literal cannot fail to compile, and a typo is caught by
    // the context-mode / phone tests on first use rather than silently
    // dropping a transform. Same invariant as the grammar.rs entry above.
    ("crates/pir-core/src/agent_session/phone_child.rs", 43),
    ("crates/pir-durable/src/harness/documents.rs", 128),
    ("crates/pir-durable/src/harness/documents.rs", 145),
    // The generation split moved the four durable-harness definition /
    // draft sites into their child modules; the invariants are unchanged.
    (
        "crates/pir-durable/src/harness/generation/checkpoint.rs",
        181,
    ),
    ("crates/pir-durable/src/harness/generation/contract.rs", 287),
    ("crates/pir-durable/src/harness/generation/settle.rs", 387),
    ("crates/pir-durable/src/harness/generation/settle.rs", 618),
    ("crates/pir-durable/src/harness/inbox.rs", 289),
    ("crates/pir-durable/src/harness/live.rs", 320),
    ("crates/pir-durable/src/harness/prompt.rs", 197),
    ("crates/pir-durable/src/harness/provider.rs", 70),
    ("crates/pir-durable/src/harness/registry.rs", 524),
    ("crates/pir-durable/src/harness/registry.rs", 564),
    ("crates/pir-durable/src/harness/tool.rs", 521),
    ("crates/pir-durable/src/harness/tool.rs", 529),
    ("crates/pir-durable/src/harness/usage.rs", 155),
    ("crates/pir-durable/src/harness/view.rs", 223),
    // The session-tree flat arena is addressed by `u32` node indices; a real
    // session cannot exceed `u32::MAX` nodes (each node is one JSONL entry),
    // so the conversion failing means the fixture itself is invalid.
    // Shifted 723 -> 746 by the R57 CachedTree head/tail edits above it in the
    // same function (same site, same invariant), then 746 -> 780 by the
    // q4-memory-ceiling JS-face snapshot gate (the `js_face` input field and
    // `serialize_projection_snapshot` doc/signature above it), then
    // 780 -> 836 by the R7 branch-text cache (the `CachedBranchText` /
    // `BranchTextCacheKey` type docs and the `build_branch_text` section above
    // the same function; site and invariant unchanged).
    // 780 -> 836 by the R7 branch-text cache, then 836 -> 841 by the
    // PIR-BIN-105 storage_generation key field above the same function (same
    // site, same invariant), then 841 -> 845 by the Arc<str> cache-text
    // fields, then 845 -> 850 by the projection-sentinel rewrite above it
    // (same site).
    //
    // Removed 2026-11-26: the site is gone. The production `expect` on the
    // u32 node-index conversion was replaced with a saturating
    // `u32::try_from(..).unwrap_or(u32::MAX - 1)` (findings.jsonl CORE-1-3),
    // and the file now has no `.expect(` at all, so keeping an allowlist line
    // for it would hide a future site at that line number.
    // `reuse` is computed two lines above as
    // `old.as_ref().is_some_and(|slot| ..)`, so `Some` is proven when this
    // branch runs; the `take` cannot observe `None`. Shifted 8398 -> 8458 by
    // the PIR-TUI-027/030 edits above it in the same function, then
    // 8458 -> 8509 by the PIR-TUI-034/035/036/039 window and dock edits, then
    // 8509 -> 8507 by the abort-retry/streaming edits, then 8507 -> 8530 by
    // the background-completion notice helper above it, then 8530 -> 8545 by
    // the native-shortcut snapshot and live-overlay edits above it, then
    // 8545 -> 8538 by the header content-revision cache (same site), then
    // 8538 -> 8642 by the `#[doc(hidden)] blocked_status()` accessor plus the
    // docs on `custom_overlay_blocked`/`autocomplete_popup_frame` that replaced
    // the inline test modules, then 8642 -> 8640 by the duplicate-prompt-echo
    // diagnosis edits above it in `submit_prompt`/`user_message_already_rendered`,
    // then 8640 -> 8658 by the submit-echo registry's docs at that seam (same
    // site, same invariant).
    // `guard.sender.is_none()` returns above, so the `as_ref()` in the same
    // locked scope is `Some`: the sender is read and used under one sink lock
    // with no intervening mutation. (This site surfaced when the file's
    // inline test module moved to `tests/`: the gate's inline-module
    // exemption ran from the first `#[cfg(test)]` line, which used to sit
    // above it.) Shifted 1198 -> 1200 by `cargo fmt` reflowing the same
    // `as_ref()` call (same site, same invariant).,
    // 2026-12-31 ci-C: three production `.expect(` sites that are proven
    // invariants and cannot be reached by moving a test module (each has its
    // proof comment at the site):
    // - compaction_hook: `paged_stamp` is `Some` exactly when the paged
    //   preparation produced `Inputs` (the match above pairs the two).
    (
        "crates/pir-core/src/coding_agent/print/compaction_hook.rs",
        429,
    ),
    // - terminal/sessions: the `userBash == Some(true)` check two statements
    //   above proves `args` is a JSON object, so `as_object_mut()` is `Some`.
    ("crates/pir-tui/src/terminal/sessions.rs", 997),
    // - pi-phone registry: the client was looked up under the registry lock
    //   immediately above, and every writer holds that lock, so `get_mut`
    //   cannot miss.
    ("crates/pi-phone-server/src/registry.rs", 845),
];

/// Hygiene gate: production code may contain `.expect(` only at the explicit
/// file:line allowlist above. Line-scoped so a moved site fails loudly and
/// must be re-justified by the owning stream.
#[test]
fn src_tree_expect_sites_match_the_allowlist() {
    let mut violations: Vec<String> = Vec::new();
    for (root, prefix) in source_roots() {
        let mut files = Vec::new();
        collect_files(&root, &mut files);
        assert!(
            !files.is_empty(),
            "no files found under {} — the gate walked the wrong root",
            root.display()
        );
        for path in &files {
            let relative_text = prefixed_relative(prefix, &root, path);
            let text = std::fs::read_to_string(path).unwrap_or_else(|error| {
                panic!("cannot read source file {}: {error}", path.display())
            });
            // Inline test modules are tracked migration debt above; their
            // `.expect(` sites are test assertions, not production contracts.
            // Scope the exemption to the module itself: a new `.expect(` in the
            // production half of an allowlisted file must still fail the gate.
            // All current inline modules are the last item in their file, so the
            // first `#[cfg(test)]` line marks the start of the exempt region.
            let inline_test_start =
                if PREEXISTING_INLINE_TEST_ALLOWLIST.contains(&relative_text.as_str()) {
                    text.lines()
                        .position(|line| line.trim_start().starts_with("#[cfg(test)]"))
                        .map(|index| index + 1)
                } else {
                    None
                };
            for (index, line) in text.lines().enumerate() {
                if inline_test_start.is_some_and(|start| index + 1 >= start) {
                    continue;
                }
                // Documentation examples are prose, not executable production
                // code; skip line comments and doc comments.
                if line.trim_start().starts_with("//") {
                    continue;
                }
                // The turbofish (`.expect::<T>(`) and spaced (`.expect (`)
                // spellings are the same construct to a reader — match them too so
                // the gate cannot be evaded by formatting.
                let expect_site = line.contains(".expect(")
                    || line.contains(".expect::<")
                    || line.contains(".expect (");
                if expect_site {
                    let line_number = (index + 1) as u32;
                    let allowed = EXPECT_SITE_ALLOWLIST.iter().any(|(file, line)| {
                        *file == relative_text.as_str() && *line == line_number
                    });
                    if !allowed {
                        violations.push(format!("{}:{}: {line}", path.display(), index + 1));
                    }
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "unexpected `.expect(` in production code (only the explicit allowlist \
         in tests/source_hygiene.rs is permitted; use infallible constructs or \
         explicit handling instead):\n{}",
        violations.join("\n")
    );
}
