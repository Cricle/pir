use super::*;

pub type ShareMetadata = (
    Option<String>,
    Vec<(String, String, Option<serde_json::Value>)>,
);

/// The resources one `resources_discover` dispatch contributed, identified by
/// name AND source path. Tracking both is what makes a reload able to REPLACE
/// its own previous contribution: a same-named resource served from a
/// different path (a host-installed base skill) is not ours to drop, while the
/// exact entry we added is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtensionResourceContribution {
    /// `(skill name, skill path)` actually added by the last dispatch.
    pub skills: Vec<(String, PathBuf)>,
    /// `(template name, template file path)` actually added by the last
    /// dispatch.
    pub prompt_templates: Vec<(String, PathBuf)>,
}

impl ExtensionResourceContribution {
    /// Whether nothing was contributed.
    pub(in crate::agent_session) fn is_empty(&self) -> bool {
        self.skills.is_empty() && self.prompt_templates.is_empty()
    }

    /// Remove this contribution's entries from `skills`/`prompt_templates`
    /// (name + path must both match, so a same-named entry from another
    /// source survives).
    pub(in crate::agent_session) fn retract(
        &self,
        skills: &mut Vec<crate::skills::SkillInfo>,
        prompt_templates: &mut Vec<crate::coding_agent::prompt_templates::PromptTemplate>,
    ) {
        skills.retain(|skill| {
            !self
                .skills
                .iter()
                .any(|(name, path)| skill.name == *name && skill.path == *path)
        });
        prompt_templates.retain(|template| {
            !self
                .prompt_templates
                .iter()
                .any(|(name, path)| template.name == *name && template.file_path == *path)
        });
    }
}

/// Fingerprint of everything the pushed `ctx.sessionManager` snapshot is built
/// from. The snapshot push runs twice per prompt (before the run and after it
/// settles); the pre-run push is normally the previous post-run push's state
/// plus nothing, so the whole session-derived payload — context entries,
/// branch, tree, labels, projection, session listing — can be skipped when
/// this value matches the last push.
///
/// Only CHEAP session reads feed it: the resident entry count and the last
/// non-header entry id (`SessionManager::resident_entries`, borrowed — no
/// clone), the manager's id/file identity, the leaf id, the cwd, the session
/// directory's mtime (the `sessions` listing), plus the scalar snapshot cells.
/// Every session mutation the snapshot reflects either appends an entry
/// (messages, labels, name changes, thinking/model changes, compactions,
/// context edits, custom entries: entry count + last id move), moves the leaf
/// (`branch`/`reset_leaf`), or rewrites the storage identity
/// (`replace_session_storage` / `create_branched_session`: manager id + file
/// move).
#[derive(PartialEq)]
pub(in crate::agent_session) struct SnapshotFingerprint {
    pub(in crate::agent_session) model: JsonValue,
    pub(in crate::agent_session) session_id: Option<String>,
    pub(in crate::agent_session) session_path: Option<PathBuf>,
    pub(in crate::agent_session) session_cwd: String,
    pub(in crate::agent_session) entry_count: usize,
    pub(in crate::agent_session) last_entry_id: Option<String>,
    pub(in crate::agent_session) leaf_id: Option<String>,
    pub(in crate::agent_session) context_tokens: u64,
    pub(in crate::agent_session) pending_messages: usize,
    pub(in crate::agent_session) project_trusted: bool,
    pub(in crate::agent_session) sessions_dir: Option<PathBuf>,
    pub(in crate::agent_session) sessions_modified: Option<SystemTime>,
}

/// The serialized `sessions` list plus the directory state it was built from,
/// so a rebuild caused by new entries (the usual post-run push) can reuse it
/// instead of re-reading every session file in the directory.
#[derive(Clone)]
pub(in crate::agent_session) struct CachedSessions {
    pub(in crate::agent_session) dir: Option<PathBuf>,
    pub(in crate::agent_session) modified: Option<SystemTime>,
    pub(in crate::agent_session) value: JsonValue,
}

impl CachedSessions {
    pub(in crate::agent_session) fn matches(
        &self,
        dir: Option<&Path>,
        modified: Option<SystemTime>,
    ) -> bool {
        self.dir.as_deref() == dir && self.modified == modified
    }
}

/// Identity of the session forest the cached tree text was rendered from.
///
/// `session_id` / `session_path` cover switches, forks into a new file, and
/// `create_branched_session` (all rewrite the storage identity); `entry_count`
/// covers every append (messages, compaction, context edits, custom entries,
/// and label changes — `set_label` appends a label entry); `leaf_id` covers
/// `branch` / `reset_leaf` / fork-at-entry. A key match therefore means the
/// same append-only entry list in the same tree shape, so the text is never
/// stale.
#[derive(Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct TreeCacheKey {
    #[doc(hidden)]
    pub session_id: String,
    #[doc(hidden)]
    pub session_path: Option<PathBuf>,
    #[doc(hidden)]
    pub entry_count: usize,
    #[doc(hidden)]
    pub leaf_id: Option<String>,
}

/// One tree node's serialized text, SPLIT at its `children` array and stored
/// in a FLAT arena: the rendered bytes are `head` + children (`,`-joined,
/// child order in `first_child`/`next_sibling` slots) + `tail`, so an
/// append-only session can splice new nodes into the cached structure and
/// re-render without re-serializing any existing entry (PIR-SDK-027).
///
/// The flat arena keeps the splice O(new nodes): a parent lookup is one map
/// read and an attach is one slot write, instead of a per-append index-path
/// DFS whose path vectors made the whole push O(transcript^2) in practice.
#[derive(Clone)]
#[doc(hidden)]
pub struct CachedTreeNode {
    /// `{"entry":<entry>,"children":[`
    #[doc(hidden)]
    pub head: String,
    /// `],"label":<label>[,"labelTimestamp":<ts>],"id":<id>}`
    #[doc(hidden)]
    pub tail: String,
    /// First child's arena index, or [`tree_cache::NONE`].
    #[doc(hidden)]
    pub first_child: u32,
    /// Last child's arena index, or [`tree_cache::NONE`] — kept so the next
    /// append is O(1) (`push` to the tail instead of walking the siblings).
    #[doc(hidden)]
    pub last_child: u32,
    /// Next sibling's arena index, or [`tree_cache::NONE`].
    #[doc(hidden)]
    pub next_sibling: u32,
}

/// The pre-rendered forest text plus the SPLIT structure it was rendered
/// from. The split keeps per-node `head`/`tail` fragments in a flat arena, so
/// appends splice new node text into the structure and re-render by one
/// concatenation pass — no `tree()` deep clone and no re-serialization of
/// existing entries. A key match still serves `text` directly (a string
/// clone). `Clone` backs the rare shared-`Arc` incremental append (one
/// structural copy replaces the full re-render it would otherwise pay).
#[derive(Clone)]
#[doc(hidden)]
pub struct CachedTree {
    #[doc(hidden)]
    pub key: TreeCacheKey,
    /// `Arc<str>` so the snapshot and the next push share the rendered text
    /// instead of cloning it (the tree text is a transcript-sized string).
    #[doc(hidden)]
    pub text: Arc<str>,
    #[doc(hidden)]
    pub arena: Vec<CachedTreeNode>,
    /// Forest root arena indexes in render order.
    #[doc(hidden)]
    pub roots: Vec<u32>,
    /// `entry id -> arena index` for every node the structure covers.
    #[doc(hidden)]
    pub by_id: HashMap<String, u32>,
    /// The id of the last non-header entry `text` covers — the sentinel the
    /// incremental append walk stops at.
    #[doc(hidden)]
    pub last_node_id: String,
    /// How many non-header entries the structure covers.
    #[doc(hidden)]
    pub node_count: usize,
    /// `false` when the full render DROPPED entries (a parent cycle —
    /// `tree()` keeps only root-reachable nodes). The split structure then no
    /// longer mirrors the entry list, so appends must full-render.
    #[doc(hidden)]
    pub incremental_ok: bool,
}

pub(super) mod tree_cache {
    /// Arena slot meaning "no node" (the linked-list terminator).
    pub(in crate::agent_session) const NONE: u32 = u32::MAX;
}

/// The cached per-entry projection fragments (PIR-SDK-027 round 2) plus the
/// append-sentinel state the incremental extension validates against — the
/// projection twin of [`CachedTree`]'s `last_node_id` sentinel.
///
/// Invariant: `fragments.fragments.len() == entry_count` and the retained
/// entry at index `len - 1` has id `last_entry_id` — the fragment vec is
/// index-aligned with the projection's `entries`, which index-aligns with the
/// manager's retained context list, which appends. A key match therefore
/// proves the cached fragments are EXACTLY the first `entry_count` views of
/// the live projection.
#[derive(Clone)]
pub(in crate::agent_session) struct CachedProjectionFragments {
    pub(in crate::agent_session) key: TreeCacheKey,
    pub(in crate::agent_session) fragments: Arc<crate::session_manager::ProjectionEntryFragments>,
    pub(in crate::agent_session) last_entry_id: String,
}

/// Identity of the rendered branch text (R7) — the same storage identity +
/// resident entry count + leaf shape [`TreeCacheKey`] uses: `session_id` /
/// `session_path` cover storage switches and forks into a new file,
/// `entry_count` every append, `leaf_id` a leaf move (`branch` /
/// `reset_leaf`). The extension itself is decided by the covered path ids
/// (below), not by a key match: a key match only proves the same session
/// storage, and the splice needs the stronger "the cached path is a prefix of
/// the live path" — which the ids prove directly.
#[derive(Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct BranchTextCacheKey {
    #[doc(hidden)]
    pub session_id: String,
    #[doc(hidden)]
    pub session_path: Option<PathBuf>,
    #[doc(hidden)]
    pub entry_count: usize,
    #[doc(hidden)]
    pub leaf_id: Option<String>,
    /// The manager's storage generation (PIR-BIN-105): a same-path reload of
    /// an externally EDITED file keeps every id but changes bytes, which the
    /// id-prefix splice check cannot see. Bumped by every list rebuild.
    #[doc(hidden)]
    pub storage_generation: u64,
}

/// The cached branch text (R7) plus the leaf-path entry ids it covers.
///
/// `text` is the full `[...]` JSON array (root → leaf) exactly as the
/// pre-R7 inline loop rendered it; `path_ids` — the covered path's entry ids
/// in the same order — prove that the cached path is a PREFIX of the live
/// path, which is exactly what the splice needs: every append parents off the
/// current leaf and advances it (`append_entry` sets `leaf_id` for every
/// entry type, label entries included), so an append-only session grows the
/// path only at its END. Entries are immutable `Arc<FileEntry>` handles once
/// appended, so an equal id at an equal position means equal serialized
/// bytes within one storage identity.
#[derive(Clone)]
#[doc(hidden)]
pub struct CachedBranchText {
    #[doc(hidden)]
    pub key: BranchTextCacheKey,
    /// The rendered `[...]` array (including the closing `]`). `Arc<str>` so
    /// the snapshot shares it with the cache instead of cloning it.
    #[doc(hidden)]
    pub text: Arc<str>,
    /// Entry ids of the path `text` covers, root → leaf.
    #[doc(hidden)]
    pub path_ids: Vec<String>,
}

/// Cheap identity of the registry catalog serialized into
/// `ctx.modelRegistry`. A value match proves a rebuild from the live registry
/// would produce the same wire snapshot.
/// The per-provider `identity` is the live provider `Arc`'s address: catalog
/// and dynamic providers are immutable values, and a runtime registration /
/// remote-overlay update replaces the whole `Arc`, so a refcount-free pointer
/// comparison detects it. Providers that mutate their model list in place
/// declare it with [`crate::ai::provider::Provider::supports_refresh`]; their
/// current model identities are included explicitly.
#[derive(Clone, PartialEq, Eq)]
pub(in crate::agent_session) struct ModelCatalogFingerprint {
    pub(in crate::agent_session) providers: Vec<ProviderCatalogFingerprint>,
    pub(in crate::agent_session) virtual_models: Vec<VirtualModelFingerprint>,
    pub(in crate::agent_session) credentials: CredentialEnvironmentFingerprint,
}

/// The fields of a virtual-model registration that change its serialized
/// catalog row (identity, display name, routing target, reasoning flag and
/// limit overrides). A re-registration under the same id with any of these
/// different must rebuild the catalog.
#[derive(Clone, PartialEq, Eq)]
pub(in crate::agent_session) struct VirtualModelFingerprint {
    pub(in crate::agent_session) provider: String,
    pub(in crate::agent_session) id: String,
    pub(in crate::agent_session) physical_provider: String,
    pub(in crate::agent_session) physical_id: String,
    pub(in crate::agent_session) name: Option<String>,
    pub(in crate::agent_session) reasoning: Option<bool>,
    pub(in crate::agent_session) context_window: Option<u64>,
    pub(in crate::agent_session) max_tokens: Option<u64>,
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::agent_session) struct ProviderCatalogFingerprint {
    pub(in crate::agent_session) id: String,
    /// The display name is part of the serialized providers wire
    /// (`runtime_loader::ModelCatalog::from_models`); an in-place name change
    /// must rebuild the catalog even when the model list is unchanged.
    pub(in crate::agent_session) name: String,
    /// Live `Arc` address for immutable catalog providers / non-plugin
    /// dynamic providers (a runtime registration replaces the whole `Arc`).
    /// For a `pi.registerProvider`-owned dynamic provider this is `0`: its
    /// `sync_plugin_providers` entry is rebuilt every prompt, so the address
    /// is not a stable identity (P2-新-1). [`Self::plugin_config`] plus
    /// [`Self::models_content`] identify it instead.
    pub(in crate::agent_session) identity: usize,
    /// Fingerprint of the plugin definition's config JSON for a dynamic
    /// provider owned by `pi.registerProvider`. `None` for every other
    /// provider (static catalog / remote-overlay / host-registered dynamic).
    pub(in crate::agent_session) plugin_config: Option<u64>,
    /// Content hashes of an in-place-refreshable provider's current models
    /// (currently only the single-model radius gateway), AND of every
    /// plugin-owned dynamic provider (whose `Arc` is rebuilt on each sync).
    /// `Debug` output is a deterministic, complete field dump of the plain
    /// data `Model`; hashes keep credentials that `authHeader` writes into
    /// model headers out of the cached fingerprint.
    pub(in crate::agent_session) models_content: Option<Vec<u64>>,
}

/// The credential-bearing files [`crate::ai::providers::load_pi_environment`]
/// derives `authenticated_providers` from (`models.json` templates,
/// `settings.json` scope, `auth.json` stored credentials), identified by
/// `(path, mtime, size, content hash)`, plus the process environment values
/// they resolve (`has_configured_auth` provider env vars and every `$ENV` /
/// `${ENV}` template reference found in those files).
///
/// The content hash makes an equal-length rewrite inside one filesystem
/// timestamp tick observable (P3-新-2); the env snapshot makes an in-process
/// credential environment change observable (P3-新-1). Files stay small
/// (`models.json` is capped at 8 MiB), so hashing is far cheaper than the
/// catalog rebuild it guards.
#[derive(Clone, PartialEq, Eq)]
pub(in crate::agent_session) struct CredentialEnvironmentFingerprint {
    pub(in crate::agent_session) agent_dir: PathBuf,
    pub(in crate::agent_session) cwd: PathBuf,
    pub(in crate::agent_session) project_trusted: bool,
    pub(in crate::agent_session) files: Vec<CredentialFileStamp>,
    /// `(env name, value hash)` for every auth-relevant variable, sorted by
    /// name. `None` means unset; the hash never stores the secret itself.
    pub(in crate::agent_session) env: Vec<(String, Option<u64>)>,
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::agent_session) struct CredentialFileStamp {
    pub(in crate::agent_session) path: PathBuf,
    pub(in crate::agent_session) modified: Option<SystemTime>,
    pub(in crate::agent_session) len: Option<u64>,
    /// `DefaultHasher` over the full file bytes. `None` when the file does
    /// not exist or could not be read (a read failure does not pin the cache:
    /// the load also fails and [`AgentSession::build_model_catalog`] refuses
    /// to store its fingerprint).
    pub(in crate::agent_session) content_hash: Option<u64>,
}

/// The catalog fingerprint the runtime's current `ctx.modelRegistry` was
/// built from (the serialized catalog itself is not retained: the session
/// push rebuilds only on a mismatch, and the rebuild moves the values into
/// the runtime).
#[derive(Clone, PartialEq, Eq)]
pub(in crate::agent_session) struct ModelCatalogCache {
    pub(in crate::agent_session) fingerprint: ModelCatalogFingerprint,
}

/// Cheap identity of the non-extension tool surface pushed into the runtime:
/// the session's fixed core [`ToolRegistry`](crate::agent::tool_execution::ToolRegistry)
/// and the unified plugin host's registry generation (which moves on every
/// JS/MCP/builtin registration rebuild). Builtin commands ride the same
/// generation, so one key covers both pushes.
#[derive(Clone, PartialEq, Eq)]
pub(in crate::agent_session) struct ToolSurfaceCacheKey {
    pub(in crate::agent_session) plugin_registry_generation: Option<u64>,
    pub(in crate::agent_session) tools_identity: usize,
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::agent_session) struct ToolSurfaceCache {
    pub(in crate::agent_session) key: ToolSurfaceCacheKey,
}

/// Session-side counter for the per-prompt catalog push (the path the
/// snapshot cache exists to skip). The other two probes are measured at their
/// common sink instead of inside `build_model_catalog`, so a regression that
/// re-adds a rebuild outside it is still visible:
/// - catalog pushes / model rows: [`crate::extensions::ExtensionHandle::update_model_registry`]
///   (every rebuild path that reaches the runtime must pass through it);
/// - credential loads: [`AgentSession::authenticated_providers`] (the only
///   session path that calls `load_pi_environment` for the catalog).
#[derive(Default)]
pub(in crate::agent_session) struct ModelCatalogPushStats {
    pub(in crate::agent_session) credential_environment_loads: AtomicU64,
}

/// The last session-context push's fingerprint (plus the ephemeral history
/// snapshot it was taken from). `None` until the first push.
pub(in crate::agent_session) struct SessionContextCache {
    pub(in crate::agent_session) fingerprint: SnapshotFingerprint,
    /// The ephemeral-history snapshot the fingerprint describes. Keeping the
    /// `Arc` alive lets the check use `Arc::ptr_eq` — exact, with no chance of
    /// a freed allocation's address being reused by a new history slot.
    pub(in crate::agent_session) history: Option<HistorySnapshot>,
    pub(in crate::agent_session) sessions: CachedSessions,
    /// The last rendered forest text, reused while [`TreeCacheKey`] matches.
    pub(in crate::agent_session) tree: Option<Arc<CachedTree>>,
    /// The last rendered branch text (R7), extended by the appended entries'
    /// serialized text on the next push.
    pub(in crate::agent_session) branch: Option<CachedBranchText>,
    /// The last cached per-entry projection fragments, reused while the same
    /// key matches and extended by the appended entries' views otherwise.
    pub(in crate::agent_session) fragments: Option<CachedProjectionFragments>,
    /// The catalog fingerprint the runtime's `ctx.modelRegistry` reflects.
    pub(in crate::agent_session) catalog: Option<ModelCatalogCache>,
    /// The tool-surface key the runtime's core tools / builtin commands
    /// reflect.
    pub(in crate::agent_session) tool_surface: Option<ToolSurfaceCache>,
    /// Counters shared across every push of this session (observability for
    /// the cache tests; no production behavior depends on them).
    pub(in crate::agent_session) stats: Arc<ModelCatalogPushStats>,
}

impl SessionContextCache {
    pub(in crate::agent_session) fn matches(
        &self,
        fingerprint: &SnapshotFingerprint,
        history: &Option<HistorySnapshot>,
    ) -> bool {
        if &self.fingerprint != fingerprint {
            return false;
        }
        match (&self.history, history) {
            (None, None) => true,
            (Some(cached), Some(current)) => Arc::ptr_eq(cached, current),
            _ => false,
        }
    }
}

/// Dispatch the `resources_discover` event and resolve the paths its handlers
/// contributed (shared by AgentSession's resource install and the print
/// host's one-shot discovery). Returns `None` when no handler is registered,
/// the dispatch failed, or the merged result carried no paths.
pub async fn dispatch_resources_discover_event(
    plugins: &PluginHost,
    cwd: &Path,
    reason: &str,
) -> Option<crate::extensions::resources::ExtensionResourcePaths> {
    use crate::extensions::resources::ExtensionResourcePaths;

    if !plugins.has_handlers("resources_discover") {
        return None;
    }
    let mut payload = serde_json::json!({
        "type": "resources_discover",
        "reason": reason,
        "cwd": cwd.display().to_string(),
    });
    let outcome = match plugins.emit("resources_discover", &mut payload).await {
        Ok(outcome) => outcome,
        Err(error) => {
            crate::ext_diag!("[ext] resources_discover dispatch failed: {error}");
            return None;
        }
    };
    for error in &outcome.errors {
        crate::ext_diag!(
            "[ext] resources_discover handler error ({}): {}",
            error.event,
            error.error
        );
    }
    let paths = ExtensionResourcePaths::from_event_result(&outcome.result, cwd);
    (!paths.is_empty()).then_some(paths)
}

/// Named inputs for [`AgentSession::build_session_context_snapshot`].
pub(in crate::agent_session) struct SessionSnapshotInputs<'a> {
    pub(in crate::agent_session) model: JsonValue,
    pub(in crate::agent_session) context_window: u64,
    pub(in crate::agent_session) trusted_project: bool,
    pub(in crate::agent_session) context_tokens: Option<u64>,
    pub(in crate::agent_session) sessions_dir: Option<PathBuf>,
    pub(in crate::agent_session) sessions_modified: Option<SystemTime>,
    pub(in crate::agent_session) cached_sessions: Option<CachedSessions>,
    pub(in crate::agent_session) cached_tree: Option<Arc<CachedTree>>,
    /// The previous push's branch text (R7), spliced with the appended path
    /// entries instead of re-serializing the whole leaf path.
    pub(in crate::agent_session) cached_branch: Option<CachedBranchText>,
    /// The previous push's per-entry projection fragments (PIR-SDK-027 round
    /// 2), extended by the appended views instead of re-serializing every
    /// retained message.
    pub(in crate::agent_session) cached_fragments: Option<CachedProjectionFragments>,
    /// The prompt-start projection this run already built. Reused instead of
    /// calling `build_session_projection` a second time for the snapshot.
    pub(in crate::agent_session) prebuilt_projection:
        Option<&'a crate::session_manager::SessionProjection>,
    /// Whether the receiving host has a JS face. The JS `ctx.sessionManager`
    /// collection getters (`getSessionManagerJson` → branch/tree/labels/
    /// projection) are the ONLY readers of [`SessionContextSnapshot::branch_json`],
    /// [`SessionContextSnapshot::tree_json`], its `labels` map and
    /// [`SessionContextSnapshot::projection_json`] — the native
    /// `SessionService` contract reaches `entries`, ids, path, cwd, header and
    /// the live scalars only (`AgentPlugin::on_session_context` is documented
    /// as "advisory and may be PARTIAL" for exactly this reason). A
    /// native-only host therefore skips rendering and retaining those
    /// views: each is a transcript-sized copy (branch text, the full tree
    /// text + its split arena, the projection/aggregate texts), and on a
    /// multi-MB session they dominated the post-prompt resident set.
    pub(in crate::agent_session) js_face: bool,
}

/// Serialize one projection into the snapshot's `entries` aggregate, its
/// `{entries, messages}` projection object, and the fragment cache entry the
/// NEXT push extends.
///
/// MEMORY SHAPE (PIR-SDK-027 + round 2): `entries` is the ONE
/// `Arc<JsonValue>` (shared with the plugin host's `session_entries_snapshot`
/// cell — the native contract the todo plugin reads); the projection is
/// PRE-RENDERED TEXT assembled by splicing per-entry views, and those views
/// are CACHED as owned `JsonValue` fragments when `cached` is
/// `Some((fragments, appended_from))`: the appended entries' slices are
/// serialized exactly once, every retained entry rides its cached fragment
/// VALUE (no re-serialization), the aggregate `Arc<JsonValue>` + text come
/// from the cache (an append rebuilds them from the fragment set — new
/// values only; the old entries are never cloned or re-serialized). The old
/// round-1 shape paid a full aggregate `to_value` (~200k allocs / ~16.8 MB)
/// plus the per-entry splices (~24k / ~8.1 MB) on EVERY push; every
/// "rebuild per push" variant measured worse (see
/// `ProjectionEntryFragments`), so the cached set is the steady state.
///
/// With `cached = None` the fragments + aggregate + text are built for the
/// FULL projection (structure change / first push): one fragment pass, one
/// aggregate build, one aggregate serialization — the OLD per-push cost,
/// now paid once per structure change.
///
/// The splice reproduces `serde_json::to_string`'s exact bytes: the
/// projection map is `{entries: [...views], messages: <aggregate>}`. Any
/// fragment `to_value` failure degrades BOTH the aggregate and the text to
/// the old `Null` fallback (one serialization contract, no mixed output).
///
/// `js_face: false` (a host with no JS runtime — the builtin-only TUI/SDK
/// shape) skips the `{entries, messages}` object text AND the aggregate text
/// entirely: both are read only by the JS `ctx.sessionManager`
/// (`getSessionManagerJson` / `buildSessionProjection`), and on a multi-MB
/// session they were a transcript-sized resident copy each. The returned
/// `entries` aggregate is byte-identical either way; the returned text is
/// empty and the fragment set carries no text, so a later JS-face push
/// re-renders it from the cached fragments (the same fallback the splice
/// already applies to a set without a cached text).
#[doc(hidden)]
pub fn serialize_projection_snapshot(
    projection: &crate::session_manager::SessionProjection,
    cached: Option<(Arc<crate::session_manager::ProjectionEntryFragments>, usize)>,
    js_face: bool,
) -> (
    Arc<JsonValue>,
    Arc<str>,
    crate::session_manager::ProjectionEntryFragments,
) {
    let fallback = (
        Arc::new(JsonValue::Null),
        Arc::<str>::from("null"),
        crate::session_manager::ProjectionEntryFragments {
            fragments: Vec::new(),
            aggregate: None,
            aggregate_text: None,
            projection_json: None,
        },
    );
    let fragments = match cached {
        // The extend needs the projection to be the cached views PLUS an
        // append (a branch/trim SHRINKS or reshuffles the retained list —
        // splicing would land the cached views at wrong positions).
        Some((cached_fragments, appended_from))
            if cached_fragments.fragments.len() == appended_from
                && projection.entries.len() >= appended_from =>
        {
            // The caller's `Arc` is THIS call's own handle: `try_unwrap`
            // succeeds whenever the cache was the only other holder (the
            // steady prompt case — the previous snapshot holds the published
            // aggregate/text, not the fragment set). A concurrent reader of
            // the SET itself pays the one structural clone (still strictly
            // cheaper than re-serializing every retained message; measured
            // in the R56 logs). NOTE: do NOT `Arc::clone` before
            // `try_unwrap` — that forces the clone path on every push.
            match Arc::try_unwrap(cached_fragments) {
                Ok(owned) => {
                    FRAGMENT_EXTENDS.with(|calls| calls.set(calls.get().saturating_add(1)));
                    crate::session_manager::projection::extend_projection_entry_fragments(
                        owned,
                        projection,
                        appended_from,
                        js_face,
                    )
                }
                Err(shared) => {
                    FRAGMENT_EXTENDS.with(|calls| calls.set(calls.get().saturating_add(1)));
                    FRAGMENT_EXTENDS_CLONED.with(|calls| calls.set(calls.get().saturating_add(1)));
                    crate::session_manager::projection::extend_projection_entry_fragments(
                        (*shared).clone(),
                        projection,
                        appended_from,
                        js_face,
                    )
                }
            }
        }
        _ => {
            FRAGMENT_FULL_BUILDS.with(|calls| calls.set(calls.get().saturating_add(1)));
            crate::session_manager::projection::build_projection_entry_fragments(
                projection, js_face,
            )
        }
    };
    if fragments.fragments.len() != projection.entries.len() {
        // Defensive: the index contract is broken (never in practice — both
        // sides derive from the same projection). Degrade to the old fallback.
        return fallback;
    }
    // The aggregate: the cached `Arc<JsonValue>` when the set carries one
    // (rebuilt from the cached items + the appended fragments by the extend;
    // the per-message clone is the one term the native `Arc<JsonValue>`
    // contract forces). A set without an aggregate falls back to the
    // per-push `to_value`.
    let message_values: Arc<JsonValue> = match &fragments.aggregate {
        Some(aggregate) => Arc::clone(aggregate),
        None => Arc::new(match serde_json::to_value(&projection.messages) {
            Ok(value) => value,
            Err(_) => return fallback,
        }),
    };
    // Native-only hosts have no reader for the projection text (JS
    // `getSessionManagerJson` only): return it empty and keep the cached
    // text slots cleared, without rendering the transcript-sized object.
    if !js_face {
        return (message_values, Arc::<str>::from(""), fragments);
    }
    // The FULL projection object text: cached and spliced by the extend
    // (one string copy + the appended views). Re-rendering it per push
    // (`{"entry":<entry>,"messages":<slice>}` per view) was ~144k allocs /
    // ~16 MB per push on the 8k probe (the R55 residual hotspot).
    let out: Arc<str> = match &fragments.projection_json {
        // `Arc<str>`: the snapshot and the next push share this allocation.
        Some(text) => Arc::clone(text),
        None => {
            let entries_text = fragments.aggregate_text.clone().unwrap_or_default();
            let mut rendered = String::with_capacity(entries_text.len() * 2 + 32);
            rendered.push_str("{\"entries\":[");
            let mut first_entry = true;
            for (index, entry) in projection.entries.iter().enumerate() {
                if first_entry {
                    first_entry = false;
                } else {
                    rendered.push(',');
                }
                rendered.push_str("{\"entry\":");
                rendered.push_str(&json_text_or_null(entry.source_entry.as_ref()));
                rendered.push_str(",\"messages\":");
                match fragments.fragment(index).map(serde_json::to_string) {
                    Some(Ok(text)) => rendered.push_str(&text),
                    _ => {
                        let slice = entry.messages_in(&projection.messages);
                        match serde_json::to_string(slice) {
                            Ok(text) => rendered.push_str(&text),
                            Err(_) => return fallback,
                        }
                    }
                }
                rendered.push('}');
            }
            rendered.push_str("],\"messages\":");
            rendered.push_str(&entries_text);
            rendered.push('}');
            Arc::from(rendered)
        }
    };
    (message_values, out, fragments)
}

/// `serde_json` text of one value, `null` when it cannot be encoded (the
/// fallback the previous `to_value`-based fields applied).
pub(in crate::agent_session) fn json_text_or_null<T: serde::Serialize + ?Sized>(
    value: &T,
) -> String {
    match serde_json::to_string(value) {
        Ok(text) => text,
        Err(_) => String::from("null"),
    }
}

/// Whether `projection` was built from the session's current leaf. Empty
/// projections match an empty leaf; a concurrent append invalidates the match.
pub(in crate::agent_session) fn projection_leaf_matches(
    session: &crate::session_manager::SessionManager,
    projection: &crate::session_manager::SessionProjection,
) -> bool {
    let live_leaf = session.leaf_id().map(str::to_owned);
    let projected_leaf = projection
        .entries
        .last()
        .and_then(|entry| entry.source_entry.id())
        .map(str::to_owned);
    live_leaf == projected_leaf
}

/// The id of the last entry the CURRENT PROJECTION retains — the append
/// sentinel the fragment cache validates its continuity against (the
/// projection twin of [`CachedTree::last_node_id`]). Empty when the projection
/// is empty.
///
/// This is deliberately NOT the last resident FILE entry: a `branch` moves the
/// leaf without touching `file_entries`, so the resident tail keeps naming a
/// now-off-path sibling while the projection ends earlier (AGENT-1). The
/// fragment vec is index-aligned with the PROJECTION's entries, so its sentinel
/// has to come from the same list.
pub(in crate::agent_session) fn projection_last_entry_id(
    projection: &crate::session_manager::SessionProjection,
) -> String {
    projection
        .entries
        .last()
        .map(|entry| entry.source_entry.entry_id().to_owned())
        .unwrap_or_default()
}
