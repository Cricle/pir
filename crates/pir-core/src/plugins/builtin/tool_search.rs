//! The `tool_search` builtin (upstream `extensions/tool-search/{index,tool}.ts`):
//! a BM25-ranked search over the NOT-yet-active searchable tools
//! (codemode/deferred exposure), loading the matches into the active set.
//!
//! Upstream ships it as a JS extension with `defaultActive: false` and the
//! `getAllTools/getActiveTools/setActiveTools` API slice; pir implements it
//! as a Rust builtin whose tool reads the live merged registry through
//! [`ToolSessionEnv::live_tools`] and performs the additive activation by
//! writing [`ToolSessionEnv::active_override`] — the session-side override
//! cell, NOT the JS runtime's own `setActiveTools` copy (the two stores and
//! the merge rule that keeps both are documented below).
//!
//! Activation takes effect when the session next rebuilds its tool loadout
//! (`agent_session::tools::build_tool_loadout`, once per settle iteration and
//! at the start of every prompt): `declared_tools` (`agent::tool_execution`)
//! declares every active non-hidden tool, so activated `codemode`/`deferred`
//! matches join the model's tool list exactly like a `setActiveTools`
//! activation. The run's request tool list (`context.tools`) is refreshed
//! from this same cell before every provider request
//! (`agent::agent_loop::refresh_context_tools_from_active_cell`), so an
//! activation landing during a tool batch is visible to the very next call
//! of the same run (matching upstream's `setActiveTools`-time rebuild). A
//! resume re-derives the session's active set from the transcript
//! (`agent_session::tools::restore_recorded_active_tools`, upstream
//! `_restoreToolsFromTranscript`) and print re-activates recorded
//! `codemode`/`deferred` declarations for `--continue`: matches loaded before
//! the resume come back because the declaration that loaded them is in the
//! transcript.
//!
//! The read-modify-write of the override cell uses a SHORT write guard: the
//! search itself (registry walk, document build and BM25 ranking) runs without
//! the lock, and the write-back re-reads the cell so a concurrent search's
//! matches are never overwritten. The additive-union computation living in the
//! tool (not the override store) is the remaining deviation from upstream
//! `searchAndLoad`/`Bm25Ranker` beyond the language port itself.
//!
//! ## The two active-set stores (and the merge rule)
//!
//! Two stores hold "the active set" and the loadout consults them in ONE
//! fixed precedence chain (`agent_session::tools::build_tool_loadout`): this
//! file's cell (`ToolSessionEnv::active_override`) wins over the JS runtime's
//! `setActiveTools` override (written by `setActiveToolsJson` into the
//! runtime state; read through `PluginHost::active_tools_override`), which
//! wins over the host-resolved selection. The JS override ALSO shapes the run
//! registry itself: `merge_plugin_tools` prunes every merged name outside it,
//! so a JS override makes the pruned run registry exactly its own name set.
//! The cell can shadow the JS store (it wins the chain forever), so the merge
//! rule keeps both sources instead of replacing one with the other:
//!
//! - the baseline active set is the store the loadout currently resolves:
//!   the cell when one exists (intersected with the live registry — a cell
//!   name no longer in the run registry cannot be active), else the JS
//!   override when the run registry carries its prune signature (a session
//!   core tool missing from the live registry; core tools always join the
//!   merged registry unless the JS override's prune removed them, and the
//!   host-resolved `tool_selection` is only the active override — it never
//!   prunes the run registry (the F12 rule) — so it cannot produce the
//!   signature), else the session's resolved active set (the full
//!   precedence chain: JS store, host selection, then the exposure defaults);
//! - the additive union `baseline ∪ matches` is written back to the cell —
//!   the same store the baseline was read from — so neither the cell's
//!   earlier matches nor the JS store's names are dropped by a load;
//! - when the JS override owns the run AND the cell had been shadowing it,
//!   the cell is reconciled to the JS set before searching: the JS
//!   activation stops being masked, and with the run registry pruned to the
//!   JS names there is nothing left to search anyway. A shadow-free cell
//!   (None) is left untouched — writing it would only create shadowing for
//!   the JS store's own future updates.
//!
//! The stores themselves are not readable from a tool execution, but the
//! session's RESOLUTION of them is: the plugin caches the [`PluginContext`]
//! bound to its host ([`AgentPlugin::on_context`], the same seam the `mcp`
//! builtin uses) and asks the session service for `active_tools()` — the
//! live `getActiveTools()` value (cell, else JS store, else the host-resolved
//! selection, else the exposure defaults). The baseline is therefore the
//! currently resolved active set, so a `--tools` selection stays active
//! across a load and the search tool never un-declares itself (the W19-CL15
//! defect: `baseline ∪ matches` used to start from the exposure defaults).
//!
//! Residual boundaries: (a) a host with no bound session service behind the
//! tool (print mode drives `agent_loop` without an `AgentSession`, and
//! builds `ToolSessionEnv` directly) has no resolution to read, so the
//! exposure defaults remain its only observable baseline; (b) writing the
//! union to the cell still shadows a later JS `setActiveTools` (the store
//! trade-off above; upstream writes its ONE store instead). Loaded
//! `codemode`/`deferred` matches are declared with the rest of the active set
//! by `declared_tools`; the only remaining delay is the one-request window
//! above.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::agent::tool_batch::ToolResult;
use crate::agent::tool_execution::BoxFuture;
use crate::agent::tool_execution::{
    AgentTool, ToolContext, ToolExposure, ToolNamespace, ToolReach,
};
use crate::plugins::plugin::{AgentPlugin, PluginContext, RegistrationContext};
use crate::plugins::source::PluginInfo;

// The registered tool name lives in the (ungated) `builtin` module: the MCP
// reach layer references it whether or not this builtin is compiled in.
use super::TOOL_SEARCH_TOOL_NAME;

/// How many matches load when the model passes no `limit`
/// (upstream `DEFAULT_TOOL_SEARCH_LIMIT`).
pub const DEFAULT_TOOL_SEARCH_LIMIT: usize = 8;

const TOOL_SEARCH_DESCRIPTION: &str = "# Tool discovery\n\nSearches over deferred tool metadata with BM25 and exposes matching tools for the next model call.\n\nSome of the tools, such as tools of MCP servers, may not have been provided to you upfront, and you should use this tool (`tool_search`) to search for the required tools. For MCP tool discovery, always use `tool_search`.";

// ---------------------------------------------------------------------------
// Text pipeline + ranking (upstream tool.ts:39-116)
// ---------------------------------------------------------------------------
//
// The tokenizer, the BM25 document/ranker and the schema-text walker are
// host-independent, so they live in the engine-free `pir-builtin-tool-search`
// crate; this module re-exports them under the historical
// `pir::plugins::builtin::tool_search::*` paths. The namespace/view adapter
// below maps the engine's `ToolNamespace` onto the crate's borrowed view.

pub use pir_builtin_tool_search::{
    tokenize, tool_search_document_text, Bm25Document, Bm25Ranker, ToolDocumentText,
};

/// Project one engine namespace onto the crate's borrowed view.
///
/// The crate's `ToolNamespace` reads only the three strings, so the adapter is
/// a plain field map; keeping it here (not in the crate) is what stops the
/// engine's tool types from leaking into the engine-free package.
fn namespace_view(
    namespace: Option<&ToolNamespace>,
) -> Option<pir_builtin_tool_search::ToolNamespace<'_>> {
    namespace.map(|namespace| pir_builtin_tool_search::ToolNamespace {
        name: namespace.name.as_str(),
        description: namespace.description.as_deref(),
        instructions: namespace.instructions.as_deref(),
    })
}

/// Build one searchable document from an engine tool's metadata.
fn document_for_tool(
    name: &str,
    description: &str,
    parameters: Option<&Value>,
    namespace: Option<&ToolNamespace>,
) -> Bm25Document {
    let view = namespace_view(namespace);
    Bm25Document::from_tool(name, description, parameters, view.as_ref())
}
// ---------------------------------------------------------------------------
// The tool
// ---------------------------------------------------------------------------

/// The `tool_search` tool: model-only exposure, never default-active.
struct ToolSearchTool {
    /// The plugin's bound context cell (see [`ToolSearchPlugin::context`]).
    context: Arc<std::sync::RwLock<Option<PluginContext>>>,
}

impl ToolSearchTool {
    /// The session's currently resolved active set (upstream
    /// `getActiveTools()`): the same precedence chain the loadout applies —
    /// override cell, JS store, host selection, exposure defaults. `None`
    /// when no session service is bound behind this tool (a host that drives
    /// `agent_loop` without an `AgentSession`); the caller then falls back to
    /// the exposure defaults.
    fn resolved_active(&self) -> Option<Arc<[Arc<str>]>> {
        let context = self
            .context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let session = context.as_ref().and_then(|context| context.session())?;
        Some(session.active_tools())
    }

    /// Tool names the session's default-tools selection explicitly excluded
    /// (`--exclude-tools`, or a `-name` entry of a `--tools` modifier list).
    ///
    /// An exclusion outranks every activation source (upstream resolves
    /// `_excludedTools` at registration, so the tool is not registered at
    /// all). `tool_search` would otherwise load such a name back into the
    /// active set through its additive union, un-deleting a tool the user
    /// removed. Empty without a bound session (nothing to honor).
    fn default_exclusions(&self) -> Arc<[Arc<str>]> {
        let context = self
            .context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(session) = context.as_ref().and_then(|context| context.session()) else {
            return Arc::from(Vec::new());
        };
        session.default_tool_exclusions()
    }
}

impl AgentTool for ToolSearchTool {
    fn name(&self) -> &'static str {
        TOOL_SEARCH_TOOL_NAME
    }
    fn description(&self) -> &'static str {
        TOOL_SEARCH_DESCRIPTION
    }
    fn parameters(&self) -> Option<Value> {
        // Upstream `toolSearchSchema` (`tool.ts:159-164`) verbatim: a plain
        // `number` for `limit` (the integer/positive check lives in
        // `execute`, not in the schema) and the same descriptions.
        Some(json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query for deferred tools."
                },
                "limit": {
                    "type": "number",
                    "description": format!(
                        "Maximum number of tools to return. Defaults to {DEFAULT_TOOL_SEARCH_LIMIT}."
                    )
                }
            },
            "required": ["query"]
        }))
    }
    fn prompt_snippet(&self) -> Option<String> {
        Some("Search for tools that are not loaded yet and load the matches".to_owned())
    }
    fn exposure(&self) -> ToolExposure {
        ToolExposure::ModelOnly
    }
    fn default_active(&self) -> bool {
        false
    }
    fn reaches_tools(&self, _input: &Value) -> Option<ToolReach> {
        // Upstream `reachesTools: () => "all"`: a query can match any tool that
        // is not declared yet, so owners that register tools late (MCP servers
        // still connecting) wait for every server before the search runs, and
        // the MCP side auto-activates this tool for `deferred` servers.
        Some(ToolReach::All)
    }
    fn run(&self, args: &Value, ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let raw_limit = args.get("limit").cloned();
        let env = ctx.session_env.clone();
        // The session projections are `Arc<[Arc<str>]>` snapshots (or empty
        // Arcs when no session is bound), so collecting them here is cheap.
        let exclusions = self.default_exclusions();
        let resolved_active = self.resolved_active();
        Box::pin(async move {
            let Some(env) = env else {
                return tool_error("tool_search requires a session environment");
            };
            if query.trim().is_empty() {
                return tool_error("query must not be empty");
            }
            // Upstream `execute` (`tool.ts:230-233`): `limit ?? 8`, then
            // `!Number.isInteger(max) || max <= 0` -> throw. A JSON number is
            // an integer here exactly when it is finite and has no fraction;
            // the saturated `as usize` cast matches JS's unbounded slice limit
            // for absurdly large values.
            let limit = match raw_limit {
                None | Some(Value::Null) => DEFAULT_TOOL_SEARCH_LIMIT,
                Some(value) => match value.as_f64() {
                    Some(number) if number.is_finite() && number.fract() == 0.0 && number > 0.0 => {
                        number as usize
                    }
                    _ => return tool_error("limit must be a positive integer"),
                },
            };
            let Some(live_tools) = &env.live_tools else {
                return tool_error("tool_search found no live tool registry");
            };
            // Snapshot the active-override cell under a SHORT read guard. The
            // registry walk, document build and BM25 ranking below run with no
            // lock held; the write-back re-reads the cell and unions into its
            // latest value, so parallel searches cannot lose each other's
            // matches.
            let initial_cell: Option<Vec<String>> = env.active_override.as_ref().and_then(|cell| {
                cell.read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            });
            // Names present in the run's merged registry. When a JS
            // `setActiveTools` override is in effect, `merge_plugin_tools`
            // pruned the registry to exactly that override's names, so every
            // live name IS the JS active set.
            let live_names: std::collections::BTreeSet<&str> =
                live_tools.names().into_iter().collect();
            // Prune signature of the JS override: a session core tool that
            // left the run registry. Core tools always join the merged
            // registry (the host selection is only the active override and
            // never prunes the registry — the F12 rule — and core tools are
            // never `hidden`), hence only `merge_plugin_tools`' override
            // prune can remove them.
            let js_override_pruned = env
                .base_tools
                .names()
                .into_iter()
                .any(|name| !live_names.contains(name));
            // The baseline active set: the store the loadout currently
            // resolves (see the module doc's merge rule).
            let (baseline, reconcile_to_js): (std::collections::BTreeSet<String>, bool) =
                match (&initial_cell, js_override_pruned) {
                    (Some(cell), false) => (
                        cell.iter()
                            .filter(|name| live_names.contains(name.as_str()))
                            .cloned()
                            .collect(),
                        false,
                    ),
                    // The JS override owns the run but the stale cell still
                    // shadows it: mirror the JS set into the cell (the JS
                    // activation must not keep being masked).
                    (Some(_), true) => (
                        live_names.iter().map(|name| (*name).to_owned()).collect(),
                        true,
                    ),
                    // The JS override owns the run and the cell is absent:
                    // leave the cell alone (writing it would shadow the JS
                    // store's future updates).
                    (None, true) => (
                        live_names.iter().map(|name| (*name).to_owned()).collect(),
                        false,
                    ),
                    (None, false) => {
                        // No cell, no JS prune: the baseline is the session's
                        // RESOLVED active set when one is bound (upstream
                        // `getActiveTools()`), otherwise the registry's
                        // exposure defaults. A print/headless host drives the
                        // loop without an `AgentSession`, so there is no
                        // session service to ask; fall back to the live
                        // registry instead of starting from an empty set
                        // (which would un-declare `--tools` selections).
                        let baseline = match resolved_active {
                            Some(names) => names
                                .iter()
                                .filter(|name| live_names.contains(name.as_ref()))
                                .map(|name| name.to_string())
                                .collect(),
                            None => live_tools
                                .active_names(None)
                                .into_iter()
                                .filter(|name| live_names.contains(name.as_str()))
                                .collect(),
                        };
                        (baseline, false)
                    }
                };
            // Candidates: searchable exposure (codemode | deferred), not
            // already active (upstream `searchAndLoad`'s filter).
            //
            // DETERMINISTIC ORDER: `live_tools` is a `HashMap`-backed
            // registry, so iteration order varies between runs. Upstream's
            // document order is registration order and its BM25 ties are
            // stable, so the loaded set/order would otherwise be
            // nondeterministic for equal scores. Sort by tool name — a total,
            // stable order with no dependence on hashing or insertion
            // history — before ranking.
            let mut candidates: Vec<&Arc<dyn crate::agent::tool_execution::AgentTool>> = live_tools
                .iter()
                .filter(|tool| {
                    !crate::coding_agent::tool_selection::tool_excluded_by(&exclusions, tool.name())
                        && matches!(
                            tool.exposure(),
                            ToolExposure::Codemode | ToolExposure::Deferred
                        )
                        && !baseline.contains(tool.name())
                })
                .collect();
            candidates.sort_by(|left, right| left.name().cmp(right.name()));
            let documents: Vec<Bm25Document> = candidates
                .into_iter()
                .map(|tool| {
                    document_for_tool(
                        tool.name(),
                        tool.description(),
                        tool.parameters().as_ref(),
                        tool.namespace().as_ref(),
                    )
                })
                .collect();
            if documents.is_empty() {
                return loaded_result(&[]);
            }
            let ranker = Bm25Ranker::new(documents);
            let matches: Vec<(String, String)> = ranker
                .rank(&query, limit)
                .into_iter()
                .map(|(id, _)| {
                    // The model-facing result carries the first line of the
                    // candidate's description (upstream `searchAndLoad`'s
                    // `{ name, description }` matches).
                    let description = live_tools
                        .get(&id)
                        .map(|tool| tool.description().to_owned())
                        .unwrap_or_default();
                    (id, description)
                })
                .collect();
            if matches.is_empty() {
                return loaded_result(&[]);
            }
            // Additive union into the active set (upstream
            // `setActiveTools([...active, ...matches])`). Take the write guard
            // only here and union into its CURRENT value, not the earlier
            // snapshot: a parallel search's matches are preserved. When the
            // JS override owns the run and the stale cell shadowed it, start
            // from the reconciled baseline; otherwise start from the cell's
            // current value (re-read under the same guard).
            if let Some(cell) = env.active_override.as_ref() {
                let mut guard = cell
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let names =
                    merge_active_names(guard.as_deref(), &baseline, &matches, reconcile_to_js);
                *guard = Some(names);
            }
            loaded_result(&matches)
        })
    }
}

/// Merge one search's matches into the active-set cell under its write guard.
///
/// `reconcile_to_js` means the JS override owns the run and the cell was a
/// stale shadow, so the baseline replaces the current value; every other case
/// starts from the cell's CURRENT value so a concurrent search's matches are
/// preserved. Matches are deduplicated in both paths.
fn merge_active_names(
    current: Option<&[String]>,
    baseline: &std::collections::BTreeSet<String>,
    matches: &[(String, String)],
    reconcile_to_js: bool,
) -> Vec<String> {
    let mut names = if reconcile_to_js {
        baseline.iter().cloned().collect::<Vec<_>>()
    } else {
        current
            .map(|current| current.to_vec())
            .unwrap_or_else(|| baseline.iter().cloned().collect())
    };
    for (name, _) in matches {
        if !names.iter().any(|entry| entry == name) {
            names.push(name.clone());
        }
    }
    names
}

fn tool_error(message: &str) -> ToolResult {
    ToolResult {
        content: message.to_owned(),
        images: Vec::new(),
        details: None,
        structured_content: None,
        is_error: true,
        terminate: false,
    }
}

fn loaded_result(loaded: &[(String, String)]) -> ToolResult {
    let text = if loaded.is_empty() {
        "No matching tools found.".to_owned()
    } else {
        // Upstream `createToolSearchToolDefinition`'s result text, including
        // the description's first line per match. The activated names join
        // the next request's `context.tools` through the active-cell refresh
        // in `agent::agent_loop` (and the next prompt's loadout rebuild).
        format!(
            "Loaded {} tool{}. They are available from your next call:\n{}",
            loaded.len(),
            if loaded.len() == 1 { "" } else { "s" },
            loaded
                .iter()
                .map(|(name, description)| {
                    let first_line = description.trim().split(['\r', '\n']).next().unwrap_or("");
                    format!("- {name}: {first_line}")
                })
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    ToolResult {
        content: text,
        images: Vec::new(),
        details: Some(json!({
            "loaded": loaded
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
        })),
        structured_content: None,
        is_error: false,
        terminate: false,
    }
}

// ---------------------------------------------------------------------------
// The plugin
// ---------------------------------------------------------------------------

/// The `tool-search` builtin plugin: registers [`ToolSearchTool`].
pub struct ToolSearchPlugin {
    info: PluginInfo,
    /// The live plugin context, once the host binds it (upstream
    /// `getActiveTools`). Shared with the registered tool: `register` runs
    /// BEFORE `on_context`, so the tool cannot capture a snapshot — it reads
    /// the cell at call time.
    context: Arc<std::sync::RwLock<Option<PluginContext>>>,
}

impl Default for ToolSearchPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolSearchPlugin {
    pub fn new() -> Self {
        // Replaceable: a user extension registering a `tool_search` tool
        // omits this builtin (upstream `replaceable` factory flag).
        let info = super::builtin_plugin_info(pir_builtin_tool_search::PLUGIN_NAME);
        Self {
            info,
            context: Arc::new(std::sync::RwLock::new(None)),
        }
    }
}

impl AgentPlugin for ToolSearchPlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        ctx.register_tool(Arc::new(ToolSearchTool {
            context: Arc::clone(&self.context),
        }));
        Ok(())
    }

    fn on_context(&self, ctx: &PluginContext) {
        *self
            .context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ctx.clone());
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn baseline(names: &[&str]) -> std::collections::BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn matches(names: &[&str]) -> Vec<(String, String)> {
        names
            .iter()
            .map(|name| ((*name).to_owned(), String::new()))
            .collect()
    }

    #[test]
    fn write_back_unions_into_the_current_cell_value() {
        let base = baseline(&["tool_search", "core_helper"]);
        // A parallel search already wrote `other_match` after our snapshot.
        let current = vec![
            "tool_search".to_owned(),
            "core_helper".to_owned(),
            "other_match".to_owned(),
        ];
        let merged =
            merge_active_names(Some(&current), &base, &matches(&["deferred_widget"]), false);
        assert_eq!(
            merged,
            vec![
                "tool_search",
                "core_helper",
                "other_match",
                "deferred_widget"
            ]
        );
    }

    #[test]
    fn write_back_deduplicates_repeated_matches() {
        let base = baseline(&["tool_search"]);
        let merged = merge_active_names(
            None,
            &base,
            &matches(&["deferred_widget", "deferred_widget"]),
            false,
        );
        assert_eq!(merged, vec!["tool_search", "deferred_widget"]);
    }

    #[test]
    fn reconcile_starts_from_baseline_but_keeps_new_matches() {
        let base = baseline(&["tool_search", "core_helper"]);
        // Stale cell shadows the JS store; reconcile must not keep it.
        let current = vec!["stale_shadow".to_owned()];
        let merged =
            merge_active_names(Some(&current), &base, &matches(&["deferred_widget"]), true);
        assert_eq!(
            merged,
            vec!["core_helper", "tool_search", "deferred_widget"]
        );
    }

    #[test]
    fn no_cell_keeps_the_explicit_print_loadout_baseline() {
        // A print/headless host seeds the resolved-active cell from the
        // explicit `--tools` loadout. When that cell is `None`, write-back
        // must start from the same baseline instead of an empty set, or a
        // successful search un-declares `tool_search` itself.
        let base = baseline(&["tool_search", "core_helper"]);
        let merged = merge_active_names(None, &base, &matches(&["deferred_widget"]), false);
        assert_eq!(
            merged,
            vec!["core_helper", "tool_search", "deferred_widget"]
        );
        assert!(merged.iter().any(|name| name == "tool_search"));
    }
}
