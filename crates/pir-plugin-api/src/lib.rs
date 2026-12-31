//! Stable, engine-free plugin protocol shared by builtin implementation
//! crates and the pir host: the builtin name table, the `builtin:<name>` path
//! helpers and the single session-context snapshot definition. This crate
//! intentionally depends on no workspace crate.

#![deny(unsafe_code)]

use std::sync::Arc;

use serde_json::Value as JsonValue;

/// Stable bare names of every builtin known to this workspace.
///
/// These are the only literals the catalog rows, the protocol shells and the
/// engine factory table should use. Keeping them here lets a rename fail at
/// compile time instead of producing a plugin that answers to a slightly
/// different `builtin:<name>` path at runtime.
pub mod builtin_names {
    pub const SUBAGENT: &str = "subagent";
    pub const MODE: &str = "mode";
    pub const FOREMAN: &str = "foreman";
    pub const PLAN: &str = "plan";
    pub const MCP: &str = "mcp";
    pub const CODEMODE: &str = "codemode";
    pub const CONTEXT_MODE: &str = "context-mode";
    pub const TOOL_SEARCH: &str = "tool-search";
    pub const TOOL_REPAIR: &str = "tool-repair";
    pub const TODO: &str = "todo";
    pub const MEMORY: &str = "memory";
    pub const PHONE: &str = "phone";
}

/// Every user-selectable tool name owned by the `context-mode` builtin.
///
/// Lives here (rather than in the optional `pir-builtin-context-mode` crate)
/// so a trimmed host can still diagnose `--tools ctx_*` names as "compiled
/// without context-mode" instead of silently treating them as unknown.
pub const CTX_TOOL_NAMES: [&str; 11] = [
    "ctx_execute",
    "ctx_execute_file",
    "ctx_batch_execute",
    "ctx_batch",
    "ctx_index",
    "ctx_search",
    "ctx_resume",
    "ctx_fetch_and_index",
    "ctx_stats",
    "ctx_purge",
    "ctx_doctor",
];

/// Prefix that marks a plugin path as a compiled-in builtin (`builtin:<name>`).
pub const BUILTIN_PATH_PREFIX: &str = "builtin:";

/// The builtin name inside a `builtin:<name>` path, or `None` when `path` is
/// not a builtin path.
///
/// ```
/// use pir_plugin_api::builtin_name;
///
/// assert_eq!(builtin_name("builtin:todo"), Some("todo"));
/// assert_eq!(builtin_name("builtin:"), None);        // empty name
/// assert_eq!(builtin_name("npm:@scope/pkg"), None);  // not a builtin
/// ```
pub fn builtin_name(path: &str) -> Option<&str> {
    path.strip_prefix(BUILTIN_PATH_PREFIX)
        .filter(|name| !name.is_empty())
}

/// Whether `path` names a compiled-in builtin.
///
/// ```
/// use pir_plugin_api::is_builtin_path;
///
/// assert!(is_builtin_path("builtin:memory"));
/// assert!(!is_builtin_path("builtin:"));
/// ```
pub fn is_builtin_path(path: &str) -> bool {
    builtin_name(path).is_some()
}

/// Host-pushed snapshot of live session state backing the extension `ctx`
/// facade (`ctx.model`, `ctx.sessionManager`, `ctx.getContextUsage`, ...).
/// The session host refreshes it before each prompt; the extension runtime
/// only reads it.
///
/// This is the ONE definition: the host pushes the exact value the native
/// consumers read, so a protocol-level builtin can no longer observe the
/// four-field lossy copy that used to live here. The type deliberately
/// carries no serde derive, the snapshot is pushed in-process and never
/// serialized, and its `Arc`-backed fields would require serde's `rc`
/// feature, which this dependency-frozen leaf crate does not enable.
#[derive(Debug, Clone, Default)]
pub struct SessionContextSnapshot {
    /// Serialized current `Model` object (or `Null`).
    pub model: JsonValue,
    /// Serialized session entries (`Vec<Message>` JSON, `Null` when none).
    ///
    /// `Arc` so the host's `ctx.sessionManager.getEntries()` slot can share
    /// the exact allocation the snapshot carries; a rebuild used to clone the
    /// whole transcript JSON once more per push.
    pub entries: Arc<JsonValue>,
    /// Serialized session list (`[{id, path, cwd, modifiedMs}]`, `Null`).
    pub sessions: JsonValue,
    pub session_id: Option<String>,
    pub session_path: Option<String>,
    /// Session directory (`ctx.sessionManager.getSessionDir()`), when the
    /// host has a storage location; upstream `ReadonlySessionManager` exposes
    /// it alongside `getSessionFile()`.
    pub session_dir: Option<String>,
    /// Estimated context tokens (last usage), when known.
    pub context_tokens: Option<u64>,
    /// Current model context window, when known.
    pub context_window: Option<u64>,
    /// Whether steering/follow-up messages are queued.
    pub has_pending_messages: bool,
    /// Whether project-local trust is active.
    pub project_trusted: bool,
    /// Working directory (`ctx.sessionManager.getCwd()`).
    pub cwd: Option<String>,
    /// Serialized session header (`getHeader()`); `Null` when none.
    pub header: JsonValue,
    /// Serialized branch (leaf-path) entries (`getBranch()`), as PRE-RENDERED
    /// JSON TEXT — exactly the bytes `serde_json` writes for the equivalent
    /// `Value` (an array or `null` when no session is attached).
    ///
    /// Text, not a `Value`: the branch is the whole leaf path, so holding it
    /// as a `Value` re-materialized a transcript-sized tree on every
    /// snapshot push (PIR-SDK-027). Consumers splice the text (`getSessionManagerJson`)
    /// instead of re-encoding it. `Arc<str>` so the push shares the cached
    /// render instead of cloning it.
    pub branch_json: Arc<str>,
    /// The full entry tree (`getTree()` / `getEntry()` / `getLeafEntry()`) as
    /// PRE-RENDERED JSON TEXT — the array `tree()` nests, written by the
    /// engine's `TreeNode::forest_to_json_iterative` — or empty when no session
    /// is attached.
    ///
    /// Text, not a `Value`: the tree nests one level per entry, and a deeply
    /// nested `Value` recurses per level in `serde_json`'s serializer AND in
    /// its drop glue, which overran a 2 MiB thread while pushing a
    /// 2000-entry session's snapshot. `getSessionManagerJson` splices this
    /// text into the reply, so the wire shape is unchanged
    /// (`"tree": <the same array>`). `Arc<str>` so the push shares the
    /// cached render instead of cloning it.
    pub tree_json: Arc<str>,
    /// Leaf entry id (`getLeafId()`).
    pub leaf_id: Option<String>,
    /// Serialized `{entryId: label}` map (`getLabel()`).
    pub labels: JsonValue,
    /// Serialized session projection (`buildSessionProjection()`):
    /// `{entries, messages}`, as PRE-RENDERED JSON TEXT — exactly the bytes
    /// `serde_json` writes for the equivalent `Value`, or `null` when there
    /// is no projection (no attached session).
    ///
    /// Text, not a `Value`: the projection's `messages` array duplicated the
    /// whole transcript a second (and with the per-entry views a third) time
    /// as a `Value` tree on every snapshot push (PIR-SDK-027). The text
    /// form keeps one `Arc<JsonValue>` (`entries`, shared with native
    /// readers) plus this string, and the per-entry views are serialized
    /// borrowed from the projection's message slices instead of cloned.
    /// `Arc<str>` so the push shares the cached render instead of cloning it.
    pub projection_json: Arc<str>,
    /// Whether a session FILE backs the pushing host's live session
    /// (upstream `SessionManager.isPersisted()`, session-manager.ts:1136-1138
    /// `return this.persist`): `Some(true)` for a file-backed session,
    /// `Some(false)` for a host running without persisted storage (the print
    /// host's storage-less `--no-session` slot, and a never-persisted
    /// in-memory replacement — upstream `inMemory`, session-manager.ts:1804-1806).
    /// `None` means the host did not report it.
    ///
    /// The `commandAction` host fn reads it to give the extension the outcome
    /// upstream resolves INSIDE the `ctx.*` call (an entry fork on a
    /// non-file-backed session refuses at record time instead of
    /// false-succeeding through the print host's deferred application,
    /// PIR-BIN-107); a host that reported nothing keeps the record-and-apply
    /// behavior, since absence of information is not evidence of a
    /// storage-less run.
    pub session_persisted: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    /// A snapshot with every field populated: the rich shape a session host
    /// pushes, not the four facts the old protocol copy kept.
    fn rich_snapshot() -> SessionContextSnapshot {
        SessionContextSnapshot {
            model: json!({"id": "glm-4.6", "name": "GLM"}),
            entries: Arc::new(json!([{"role": "user", "content": "hi"}])),
            sessions: json!([{"id": "s1", "path": "/w/s1.jsonl", "cwd": "/w", "modifiedMs": 1}]),
            session_id: Some("s1".to_owned()),
            session_path: Some("/w/s1.jsonl".to_owned()),
            session_dir: Some("/w".to_owned()),
            context_tokens: Some(1234),
            context_window: Some(200_000),
            has_pending_messages: true,
            project_trusted: true,
            cwd: Some("/w".to_owned()),
            header: json!({"id": "s1", "version": 1}),
            branch_json: Arc::from(r#"[{"role":"user","content":"hi"}]"#),
            tree_json: Arc::from(r#"[{"entry":{"role":"user"},"children":[]}]"#),
            leaf_id: Some("e1".to_owned()),
            labels: json!({"e1": "checkpoint"}),
            projection_json: Arc::from(r#"{"entries":[],"messages":[]}"#),
            session_persisted: Some(true),
        }
    }

    /// Every JSON payload the snapshot carries survives a parse/re-encode
    /// cycle unchanged, and a clone shares the same `Arc` allocations (the
    /// sharing is why those fields are `Arc`-backed at all).
    #[test]
    fn payloads_round_trip_and_clones_share_allocations() {
        let snapshot = rich_snapshot();

        let payloads: [&Value; 4] = [
            &snapshot.model,
            &snapshot.sessions,
            &snapshot.header,
            &snapshot.labels,
        ];
        for value in payloads {
            let parsed: Value =
                serde_json::from_str(&serde_json::to_string(value).expect("payload serializes"))
                    .expect("payload parses");
            assert_eq!(&parsed, value);
            assert_eq!(
                serde_json::from_str::<Value>(&serde_json::to_string(&parsed).unwrap()).unwrap(),
                parsed
            );
        }
        let entries: &Value = &snapshot.entries;
        let parsed: Value =
            serde_json::from_str(&serde_json::to_string(entries).expect("entries serialize"))
                .expect("entries parse");
        assert_eq!(&parsed, entries);

        for text in [
            &snapshot.branch_json,
            &snapshot.tree_json,
            &snapshot.projection_json,
        ] {
            let parsed: Value = serde_json::from_str(text).expect("pre-rendered text parses");
            assert_eq!(
                serde_json::from_str::<Value>(&serde_json::to_string(&parsed).unwrap()).unwrap(),
                parsed
            );
        }

        let clone = snapshot.clone();
        assert!(Arc::ptr_eq(&snapshot.entries, &clone.entries));
        assert!(Arc::ptr_eq(&snapshot.branch_json, &clone.branch_json));
        assert!(Arc::ptr_eq(&snapshot.tree_json, &clone.tree_json));
        assert!(Arc::ptr_eq(
            &snapshot.projection_json,
            &clone.projection_json
        ));
    }

    /// The old protocol copy carried exactly four of these facts. Projecting
    /// them out of the single definition stays lossless for that consumer,
    /// while everything else the host pushes is expressible now.
    #[test]
    fn the_lossy_view_projects_the_four_protocol_facts() {
        let snapshot = rich_snapshot();

        let lossy = (
            snapshot.model.clone(),
            snapshot.session_id.clone(),
            snapshot.cwd.clone(),
            snapshot.project_trusted,
        );
        assert_eq!(
            lossy,
            (
                json!({"id": "glm-4.6", "name": "GLM"}),
                Some("s1".to_owned()),
                Some("/w".to_owned()),
                true,
            )
        );

        // The facts the four-field view could not express, all populated.
        assert_eq!(snapshot.entries.as_array().map(Vec::len), Some(1));
        assert!(snapshot.session_path.is_some());
        assert!(snapshot.session_dir.is_some());
        assert!(snapshot.context_tokens.is_some());
        assert!(snapshot.context_window.is_some());
        assert!(snapshot.has_pending_messages);
        assert_ne!(snapshot.header, Value::Null);
        assert!(!snapshot.branch_json.is_empty());
        assert!(!snapshot.tree_json.is_empty());
        assert!(snapshot.leaf_id.is_some());
        assert_ne!(snapshot.labels, Value::Null);
        assert!(!snapshot.projection_json.is_empty());
        assert_eq!(snapshot.session_persisted, Some(true));
    }
}
