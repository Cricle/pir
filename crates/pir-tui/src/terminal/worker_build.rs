use super::*;

/// The interactive session's STARTING thinking level — the level every
/// request of a fresh session asks the provider for.
///
/// `settings.defaultThinkingLevel` verbatim — including `off`, which upstream
/// treats as a real value (`thinkingLevel: defaultThinkingLevel ??
/// DEFAULT_THINKING_LEVEL`, model-resolver.ts:571/584-585). The default when
/// the setting is absent is the shared
/// [`DEFAULT_THINKING_LEVEL`](pir_core::ai::providers::resolution::DEFAULT_THINKING_LEVEL)
/// (medium).
///
/// This used to be a hard-coded `ThinkingLevel::Medium` in
/// [`build_agent_session`], which silently discarded the user's setting on the
/// interactive path: a session configured for `max`/`high` asked the provider
/// for `reasoning_effort: "medium"` on every request (measured: the request
/// body carried `reasoning_effort: "medium"` with `defaultThinkingLevel` set
/// to `high` or `max`), while the footer displayed the settings value. On
/// models whose `thinkingLevelMap` does not define `medium` that is an effort
/// the endpoint has no semantics for, which is one way a thinking-capable
/// model ends up streaming no reasoning at all.
pub fn initial_interactive_thinking(
    default_thinking_level: Option<pir_core::ai::types::ThinkingLevel>,
) -> pir_core::ai::types::ThinkingLevel {
    // Upstream treats `off` as a real starting value
    // (`defaultThinkingLevel ?? DEFAULT_THINKING_LEVEL`,
    // model-resolver.ts:571/584-585): an explicitly configured `off` starts
    // the session with thinking disabled instead of being rewritten to
    // `medium`.
    default_thinking_level.unwrap_or(pir_core::ai::providers::resolution::DEFAULT_THINKING_LEVEL)
}

/// The STARTING thinking level an interactive session installs — the ONE
/// value both the footer ([`FooterState::thinking_level`]) and
/// [`build_agent_session`]'s `AgentSessionConfig.thinking` are built from.
///
/// `resolved` is the CLI/suffix/settings chain's answer
/// ([`pir_core::coding_agent::overrides::resolve_model`], which the TUI resolves
/// before the worker starts); `None` falls back to the settings-derived
/// starting level ([`initial_interactive_thinking`]). The result is then
/// clamped to the model's supported ladder through the SAME clamp the session
/// construction and the print host use
/// ([`pir_core::agent_session::clamp_starting_thinking_level_for_model`],
/// PIR-BIN-074), so the footer paints exactly the effort the first request
/// carries — for `--thinking`, a `--model m:level` suffix, a settings default,
/// or no setting at all.
///
/// Two copies of this level used to exist: the worker got the resolved
/// `selection.thinking` while the footer was seeded from
/// `settings.default_thinking_level` alone (PIR-TUI-032), so `--thinking high`
/// painted `thinking off` for the whole first turn. Routing both through this
/// helper (and the shared clamp) is what keeps them from drifting again.
#[doc(hidden)]
pub fn startup_thinking_level(
    model: &pir_core::ai::types::Model,
    resolved: Option<pir_core::ai::types::ThinkingLevel>,
    default_thinking_level: Option<pir_core::ai::types::ThinkingLevel>,
) -> pir_core::ai::types::ThinkingLevel {
    pir_core::agent_session::clamp_starting_thinking_level_for_model(
        model,
        resolved.unwrap_or_else(|| initial_interactive_thinking(default_thinking_level)),
    )
}

/// Build the ONE `AgentSession` the interactive worker drives: session
/// storage per the resolved plan, core + shared-extension tools, compaction,
/// and the context-file system prompt (the facade injects AGENTS.md /
/// CLAUDE.md unless `--no-context-files` is set).
///
/// Takes the worker's `PiConfiguredModel` BY VALUE: the worker owns the copy
/// handed over at spawn (`WorkerParts.configured`) and uses it for nothing
/// else, so the registry and model move into the session instead of being
/// cloned a second time. The UI thread keeps its own snapshot (`App
/// .configured`) for footer/catalog views — the two copies are deliberate
/// (D8), but there is no reason for a third.
pub(crate) fn build_agent_session(
    configured: PiConfiguredModel,
    extensions: Option<&ExtensionHandle>,
    plan: &pir_core::coding_agent::session_resolve::SessionPlan,
    session_dir: &str,
    resources: &pir_core::coding_agent::resources::DiscoveredResources,
    tool_selection: Option<pir_core::coding_agent::ToolSelection>,
    overrides: &WorkerOverrides,
) -> pir_core::Result<std::sync::Arc<pir_core::agent_session::AgentSession>> {
    use pir_core::coding_agent::session_resolve::{open_session_manager, SessionPlan};
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    // `Pick` never reaches the worker (main.rs resolves the picker before the
    // TUI starts); treat it defensively as a fresh session.
    let plan = if plan == &SessionPlan::Pick {
        SessionPlan::New { id: None }
    } else {
        plan.clone()
    };
    let session = match (&plan, overrides.session_cwd_override.as_deref()) {
        // A resumed session whose stored cwd vanished, continued in the
        // current cwd (upstream `SessionManager.open(path, undefined,
        // cwdOverride)`). This recovery path is intentionally a full open: the
        // manager must carry the override cwd, and a paged open synthesizes its
        // cwd from the process directory. Only this rare recovery pays for it.
        (SessionPlan::Open(path), Some(cwd_override)) => Some(
            crate::session_cwd::open_session_in_current_cwd(path, cwd_override)?,
        ),
        _ => open_session_manager(
            &plan,
            &cwd.to_string_lossy(),
            std::path::Path::new(session_dir),
        )?,
    };
    // `--name`: the display name of the session this run attaches (upstream
    // `setSessionName` before the first prompt).
    let mut session = session;
    if let (Some(session), Some(name)) = (session.as_mut(), overrides.session_name.as_deref()) {
        session.set_session_name(Some(name))?;
    }
    let mut tools = pir_core::agent::tool_execution::ToolRegistry::new();
    pir_core::coding_agent::tools::register_core_tools(&mut tools);
    // Move the worker's registry into the session's shared handle (the UI's
    // `App.configured` snapshot stays a separate copy by design, D8). The
    // scoped-model pairs below resolve against this handle before it moves
    // into the session config.
    let provider_registry = Arc::new(configured.registry);
    // Remote catalog overlays (upstream model-runtime `withRemoteCatalog`):
    // background ETag revalidation, delayed first hop, PI_OFFLINE-gated.
    pir_core::ai::providers::install_remote_catalog_overlays(&provider_registry);
    // `--thinking` wins; otherwise the settings-derived level (upstream
    // `buildSessionOptions` -> `findInitialModel`). ONE helper derives it, and
    // it is CLAMPED to the model's ladder there (PIR-BIN-074), so this
    // `config.thinking` is already the level the first request will carry.
    let thinking = startup_thinking_level(
        &configured.model,
        overrides.thinking,
        configured.settings.default_thinking_level,
    );
    // The `--models` scope drives Ctrl+P cycling and `/model` matching
    // (upstream `session.setScopedModels`). Resolved before the config takes
    // the registry handle; `set_scoped_models` applies after construction.
    let scoped_models = (!overrides.scoped_refs.is_empty()).then(|| {
        overrides
            .scoped_refs
            .iter()
            .filter_map(|reference| {
                let (provider, id) = reference.split_once('/')?;
                let model = provider_registry
                    .get_models()
                    .into_iter()
                    .find(|model| model.provider == provider && model.id == id)?;
                Some(pir_core::ai::providers::ScopedModel {
                    model,
                    thinking_level: None,
                })
            })
            .collect::<Vec<_>>()
    });
    let compaction_config = pir_core::agent_session::settings_compaction_config(
        &configured.settings,
        &pir_core::agent_session::threshold_model_for(&provider_registry, &configured.model),
    );
    // The TUI is the interactive host: `subagent` runs detached when the
    // model leaves `background` out, so the main turn keeps going while the
    // user watches the child in its own view (ctrl+shift+s).
    let agent_session = pir_core::agent_session::AgentSession::
        new_arc_with_plugins_and_host_in_and_prompt_discovery_and_subagent_background(
        pir_core::agent_session::AgentSessionConfig {
            provider_registry,
            // The worker's configured snapshot moves in: no second Model /
            // api-key clone for the session's own copy.
            model: configured.model,
            api_key: configured.api_key,
            thinking,
            tools,
            session,
            // PIR-BIN-028: resolve the settings `compaction` block like every
            // other host (upstream `getCompactionSettings`); the hard-coded
            // default made the TUI ignore `settings.compaction`.
            compaction: compaction_config,
            // The interactive default, not a hard-coded 100: upstream's loop
            // has no turn cap, so the run must not stop after 100 model
            // requests (one turn = one request).
            max_turns: pir_core::config::defaults::INTERACTIVE_AGENT_MAX_TURNS,
            performance: configured
                .settings
                .performance
                .clone()
                .unwrap_or_default()
                .with_env_profile(),
            // `None` lets the facade build the structured system prompt with
            // the discovered context files (env-gated by --no-context-files).
            system_prompt: None,
            cwd: Some(cwd.clone()),
            event_stream: None,
            // The same runtime handle the UI thread uses for commands and
            // shortcuts: one extension runtime for the whole interactive run.
            extensions: extensions.cloned(),
            tool_selection,
            phone_child: None,
        },
        Vec::new(),
        None,
        None,
        true,
        true,
    );
    // PIR-BIN-175: keep the host settings so a live /model switch re-resolves
    // the per-model compaction override.
    agent_session.set_compaction_settings(configured.settings.clone());
    if let Some(scoped_models) = scoped_models {
        agent_session.set_scoped_models(scoped_models);
    }
    agent_session
        .set_prompt_resources(resources.skills.clone(), resources.prompt_templates.clone());
    // `--system-prompt` / `--append-system-prompt`: applied to the structured
    // prompt after the resources are installed, so the rebuilt render already
    // carries the skills section. SYSTEM.md / APPEND_SYSTEM.md discovery joins
    // the same override with print's exact precedence (print.rs:3315-3337):
    // `--system-prompt` wins, then the `PIR_SYSTEM_PROMPT_FILE` env file, then
    // a discovered SYSTEM.md; discovered APPEND_SYSTEM.md entries precede the
    // CLI entries. Project-level files are trust-gated like the resource
    // discovery above.
    let agent_dir = pir_core::coding_agent::context::agent_dir();
    let resolved_prompt = pir_core::coding_agent::overrides::resolve_prompt_overrides(
        &cwd,
        &agent_dir,
        pir_core::config::trust::resolve_cwd_trust(&cwd, &agent_dir),
        overrides.system_prompt.clone(),
        overrides.append_system_prompt.clone(),
    )?;
    agent_session.apply_prompt_overrides(resolved_prompt.preamble, resolved_prompt.append);
    agent_session.set_event_interest(pir_core::agent::agent_loop::AgentEventInterest::UI);
    Ok(agent_session)
}

/// Resolve the shipped CHANGELOG.md: next to the binary first (the
/// upstream "shipped with the package" semantics), then the agent dir, then
/// the CWD.
pub(crate) fn changelog_content() -> Option<String> {
    let candidates = vec![
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("CHANGELOG.md"))),
        Some(pir_core::coding_agent::context::agent_dir().join("CHANGELOG.md")),
        Some(std::path::PathBuf::from("CHANGELOG.md")),
    ];
    candidates
        .into_iter()
        .flatten()
        .find_map(|path| std::fs::read_to_string(path).ok())
}

/// Fallback display label for an unlabeled session-tree node: the tail of
/// the entry id (upstream shows the first user-message text; pir only
/// persists labels).
fn short_entry_label(entry_id: &str) -> String {
    let tail: String = entry_id
        .chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("entry {tail}")
}

/// Best-effort cwd string for session-file creation.
pub(crate) fn current_cwd_text() -> String {
    std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .to_string_lossy()
        .into_owned()
}

/// OSC 9;4 terminal progress-bar emit (upstream `terminal.setProgress`,
/// gated by `terminal.showTerminalProgress`): state 3 (indeterminate) while
/// work is in flight, state 0 removes the bar.
///
/// Routed through the terminal's OWN output queue, never `stdout()` directly.
/// The UI thread must not touch process stdout: the writer thread can hold the
/// global stdout lock across a blocked console write, so a direct
/// `write_all`/`flush` here froze input and painting (and raced frame
/// ordering, since the sequence could interleave with a frame being written).
pub(crate) fn write_osc_progress(core: &TuiCore, active: bool) {
    let payload: &str = if active {
        "\x1b]9;4;3;0\x1b\\"
    } else {
        "\x1b]9;4;0;0\x1b\\"
    };
    core.terminal().write_owned(payload.to_owned());
}

/// Surface a session-command outcome as a Status (ok) or Error notice.
pub(crate) fn report_session_outcome(events: &WorkerEventSender, outcome: Result<String, String>) {
    let _ = events.send(match outcome {
        Ok(text) => WorkerEvent::Status(text),
        Err(text) => WorkerEvent::Error(text),
    });
}

/// The Radius bearer token `/share` uploads with (upstream
/// `modelRuntime.getAuth("radius", { minOAuthValidityMs: 5 * 60_000 })` →
/// `getAuthCredential`): the stored OAuth access token — refreshed first when
/// it expires within five minutes, like upstream — or the stored API key.
/// `None` means "Radius authentication is not configured". Upstream also
/// requires the provider to be registered in the session's model runtime
/// (`getProvider("radius")`); pir's built-in catalog always carries `radius`,
/// so the stored credential is the binding condition at this seam.
///
/// With a live session the credential is resolved through
/// `AgentSession::get_auth_for_provider` → `get_auth_for_session`, so a child
/// that overwrote the shared `radius` entry cannot run the parent's OAuth
/// refresh against its own extension runtime. Without one the pre-SNAP10
/// static storage path below is unchanged.
pub(crate) async fn radius_share_token(
    session: Option<&pir_core::agent_session::AgentSession>,
) -> Option<String> {
    use pir_core::ai::auth::{oauth_expires_soon, FileAuthStorage, StoredCredential};
    /// Upstream's `minOAuthValidityMs` for the share path.
    const MIN_OAUTH_VALIDITY_MS: i64 = 5 * 60_000;

    if let Some(session) = session {
        // `get_auth_for_session` uses the same five-minute minimum validity
        // and refreshes under the credential-store lock; the resolved
        // `ModelAuth` carries the OAuth access token as `api_key`.
        let auth = session
            .get_auth_for_provider("radius")
            .await
            .ok()
            .flatten()?;
        return auth.auth.api_key;
    }

    let storage = std::sync::Arc::new(FileAuthStorage::default_storage());
    match storage.read_stored("radius").ok().flatten()? {
        // `api_key.key` is already `None` for a keyless stored credential,
        // which counts as "not configured" here (the credential is unusable).
        StoredCredential::ApiKey(api_key) => api_key.key,
        StoredCredential::OAuth(credential) => {
            if !oauth_expires_soon(&credential, MIN_OAUTH_VALIDITY_MS) {
                return Some(credential.access);
            }
            // Expiring (or already expired): refresh under the credential-store
            // lock before uploading, exactly like a provider request would.
            let flow = pir_core::ai::auth::oauth_flow_for("radius", None)?;
            let refreshed = pir_core::ai::auth::refresh_stored_oauth_credential(
                std::sync::Arc::clone(&storage),
                "radius",
                flow,
                |credential| oauth_expires_soon(credential, MIN_OAUTH_VALIDITY_MS),
            )
            .await
            .ok()
            .flatten()?;
            Some(refreshed.access)
        }
    }
}

/// POST the session JSONL to the Radius artifacts endpoint (upstream
/// `tryShareViaRadius`, session-share.ts:124-140): `visibility=organization`,
/// title `Pi session`, `Content-Type: application/x-ndjson`, Bearer auth. The
/// client carries hard connect + total timeouts so the worker can never hang
/// on the network. Returns the artifact's canonical URL. There is no gist
/// fallback here: upstream reports the failure and stops (for `auto` this
/// function has already been reached only because Radius was authenticated).
pub(crate) async fn share_via_radius(
    request: &crate::slash::RadiusArtifactRequest,
) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("Failed to upload Radius artifact: http client: {error}"))?;
    let response = client
        .post(&request.url)
        .bearer_auth(&request.token)
        .header(reqwest::header::CONTENT_TYPE, "application/x-ndjson")
        .header(reqwest::header::USER_AGENT, "pir")
        .body(request.body.clone())
        .send()
        .await
        .map_err(|error| format!("Failed to upload Radius artifact: {error}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let artifact = crate::slash::radius_artifact_url_from_response(&text);
    match artifact {
        Some(url) if status.is_success() => Ok(url),
        // Upstream: `json?.error || response.statusText || response.status`.
        _ => {
            let detail = crate::slash::radius_artifact_error_from_response(&text)
                .or_else(|| status.canonical_reason().map(str::to_owned))
                .unwrap_or_else(|| status.as_u16().to_string());
            Err(format!("Failed to upload Radius artifact: {detail}"))
        }
    }
}

/// POST the secret-gist request to the GitHub API (upstream `gh gist create
/// --public=false`): the client carries hard connect + total timeouts so the
/// worker can never hang on the network. Returns the share-viewer URL plus
/// the gist URL on success.
pub(crate) async fn share_via_gist(
    request: &crate::slash::GistRequest,
) -> Result<(String, String), String> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("http client: {error}"))?;
    let response = client
        .post(&request.url)
        .bearer_auth(&request.token)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::USER_AGENT, "pir")
        .body(request.body.clone())
        .send()
        .await
        .map_err(|error| format!("request failed: {error}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| format!("reading the response failed: {error}"))?;
    if !status.is_success() {
        return Err(format!(
            "HTTP {status}: {}",
            text.trim().chars().take(200).collect::<String>()
        ));
    }
    let gist_url = crate::slash::gist_url_from_response(&text)
        .ok_or_else(|| "the GitHub response carried no gist URL".to_owned())?;
    let gist_id = crate::slash::gist_id_from_url(&gist_url)
        .ok_or_else(|| "Failed to parse gist ID from gh output".to_owned())?;
    Ok((crate::slash::share_viewer_url(gist_id), gist_url))
}

/// Widen the live session when it was opened TAIL-FIRST (only a byte/entry
/// capped window resident, `SessionManager::open_paged`) before a command that
/// operates on the WHOLE session — or at a `/tree` ACTION seam (`NavigateTree`,
/// `NavigateTreeWithSummary`, `SetLabel`) when the listed row is a prefix
/// entry: those resolve their target through the resident index, so the load
/// happens on the user's choice, never for the listing. Tells the user why a
/// huge session takes a moment, and reports (and aborts the command on) a
/// failed widening instead of letting the command read a silently truncated
/// view. Returns `true` when the command may proceed (including the common
/// non-paged no-op).
pub(crate) async fn widen_for_whole_history(
    session: &std::sync::Arc<pir_core::agent_session::AgentSession>,
    events: &WorkerEventSender,
) -> bool {
    let paged = session
        .with_session_manager(|sm| sm.is_paged())
        .await
        .unwrap_or(false);
    if !paged {
        return true;
    }
    let _ = events.send(WorkerEvent::Status(
        "Session is paged (newest window resident): reading the full transcript from disk for this command — a large session can take a while".to_string(),
    ));
    match session
        .with_session_manager(pir_core::coding_agent::session_resolve::ensure_full_transcript)
        .await
    {
        Some(Ok(_)) => true,
        Some(Err(error)) => {
            let _ = events.send(WorkerEvent::Error(format!(
                "Cannot read the full session: {error}"
            )));
            false
        }
        None => false,
    }
}

/// The `/tree` rows for the live session, STREAMED: every listed entry in the
/// tree-selector's flattening order (DFS pre-order over the session tree's
/// roots, siblings oldest-first) without widening a paged session.
///
/// The WALK lives in the session manager: the shared flat DFS
/// [`pir_core::session_manager::SessionManager::for_each_tree_row`] covers the
/// whole session for both managers — a PAGED one streams its skipped prefix
/// (row metadata only) and stays paged, so the rows come out byte-identical to
/// a full load's. This function only maps each row to the picker's shape
/// ([`tree_entry_from_row`]); no transcript entry is retained here, and a
/// prefix row is not resident at all.
///
/// ACTING on a listed row may still load the file: `/tree` navigation and
/// label saves resolve their target through the resident `by_id` index, so the
/// worker widens on the user's action when the picked row is a prefix entry
/// (`widen_for_whole_history`).
pub fn tree_entries_streamed(
    manager: &pir_core::session_manager::SessionManager,
) -> pir_core::Result<Vec<TreeEntry>> {
    let mut entries: Vec<TreeEntry> = Vec::new();
    manager.for_each_tree_row(|row| {
        if let Some(entry) = tree_entry_from_row(row) {
            entries.push(entry);
        }
    })?;
    Ok(entries)
}

/// `app.model.cycleBackward` (upstream `session.cycleModel("backward")`).
///
/// `AgentSession::cycle_model` (agent_session/models.rs) only exposes the
/// forward walk, so the backward step is built from the same public
/// accessors: the session's scoped list (filtered to what the registry can
/// serve, like the forward path) or every available model, stepping back one
/// with wrap-around through the shared `cycle_index` (a current model outside
/// the set selects its first entry, #11832). `None` when the effective set is
/// empty or holds only the current model — the caller's "Only one model
/// available/in scope" status.
pub(crate) async fn cycle_model_backward(
    session: &pir_core::agent_session::AgentSession,
) -> Option<pir_core::agent_session::ModelCycle> {
    let current = session.model();
    let available = session.available_models();
    let scoped = session.scoped_models();
    let is_scoped = !scoped.is_empty();
    let candidates: Vec<pir_core::ai::types::Model> = if is_scoped {
        scoped
            .iter()
            .filter(|scoped| {
                available.iter().any(|model| {
                    model.provider == scoped.model.provider && model.id == scoped.model.id
                })
            })
            .map(|scoped| scoped.model.clone())
            .collect()
    } else {
        available
    };
    let current_index = candidates
        .iter()
        .position(|model| model.provider == current.provider && model.id == current.id);
    let next_index = pir_core::agent_session::cycle_index(candidates.len(), current_index, false)?;
    let next = candidates[next_index].clone();
    // The backward half of `cycleModel` reports the same `source: "cycle"` as
    // the forward walk (`AgentSession::cycle_model`).
    session
        .set_model_with_source(next.clone(), "cycle")
        .await
        .ok()?;
    Some(pir_core::agent_session::ModelCycle {
        model: next,
        thinking_level: session.thinking_level(),
        is_scoped,
    })
}

/// One `/tree` picker row built from a scan row's FACTS — the rule
/// [`tree_entries_for_command`] (the full-load oracle) applies to a live
/// entry, expressed over [`pir_core::session_manager::TreeRowMeta`] so it works
/// for a streamed PREFIX row, whose entry is not resident:
///
/// - `kind_hint` classifies the entry; every other kind is bookkeeping and
///   never listed (upstream hides it in `applyFilter`);
/// - a text message displays its flattened text (`preview`, the entry's text
///   blocks concatenated — exactly the oracle's `content_text`);
/// - a tool result displays `[tool_name]` (its result text is not what the
///   picker shows);
/// - compaction/branch-summary and custom-message rows carry no display text
///   and fall back to [`short_entry_label`] of the row id.
fn tree_entry_from_row(row: &pir_core::session_manager::TreeRowMeta) -> Option<TreeEntry> {
    let kind = match row.kind_hint {
        "user_message" => TreeEntryKind::User,
        "assistant_message" => TreeEntryKind::Assistant,
        "tool_result" => TreeEntryKind::Tool,
        "compaction" | "branch_summary" => TreeEntryKind::Compaction,
        "custom_message" => TreeEntryKind::Other,
        _ => return None,
    };
    let display = match kind {
        TreeEntryKind::Tool => format!("[{}]", row.tool_name.as_deref().unwrap_or_default()),
        TreeEntryKind::Compaction | TreeEntryKind::Other => short_entry_label(&row.id),
        TreeEntryKind::User | TreeEntryKind::Assistant => {
            if row.preview.is_empty() {
                short_entry_label(&row.id)
            } else {
                row.preview.clone()
            }
        }
        TreeEntryKind::Bookkeeping => return None,
    };
    Some(TreeEntry {
        id: row.id.clone(),
        display,
        label: row.label.clone(),
        label_timestamp: row.label_timestamp.clone(),
        kind,
        depth: row.depth,
        parent_id: row.parent_id.clone(),
    })
}

/// The `/tree` rows of a WIDENED session: EVERY listed entry, in the
/// tree-selector's flattening order. This is the full-materialization oracle
/// the paged-consumer tests compare [`tree_entries_streamed`] against; the
/// `/tree` command itself no longer calls it (it streams).
///
/// A PAGED session is widened to its full resident transcript first
/// (`ensure_full_transcript`), so the caller must know a full load is
/// acceptable. The widening is a no-op for every session that fits the page
/// caps.
///
/// The walk is ITERATIVE and moves each node's children onto the worklist as
/// it descends: a linear session's tree is a chain one `TreeNode` deep per
/// entry, and both a recursive walk over it and its recursive `Drop` overrun a
/// thread stack once the session is long (measured: a ~1400-entry fixture
/// crashed a 2 MiB thread). Because every child is taken out of its parent
/// before the parent is dropped, no nested chain is ever dropped either.
/// The rows carried by `TreeNode` itself (`label`/`labelTimestamp` resolved by
/// `tree()`) keep this from re-scanning the entries for labels.
pub fn tree_entries_for_command(
    manager: &mut pir_core::session_manager::SessionManager,
) -> pir_core::Result<Vec<TreeEntry>> {
    pir_core::coding_agent::session_resolve::ensure_full_transcript(manager)?;
    let content_text = |content: &[pir_core::ai::types::ContentBlock]| -> String {
        content
            .iter()
            .filter_map(|block| match block {
                pir_core::ai::types::ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<String>()
            .replace(['\n', '\t'], " ")
            .trim()
            .chars()
            .take(120)
            .collect()
    };
    // DFS pre-order worklist: `tree()` returns the roots; reversed pushes make
    // `pop` yield the oldest root first, and each node's already-ordered
    // children are pushed reversed for the same reason. The entry carries its
    // depth and resolved parent so the selector can indent/fold.
    let mut worklist: Vec<(pir_core::session_manager::TreeNode, usize, Option<String>)> = manager
        .tree()
        .into_iter()
        .map(|node| (node, 0, None))
        .collect();
    worklist.reverse();
    let mut entries: Vec<TreeEntry> = Vec::new();
    while let Some((mut node, depth, parent_id)) = worklist.pop() {
        let children = std::mem::take(&mut node.children);
        let node_id = node.id.clone();
        for child in children.into_iter().rev() {
            worklist.push((child, depth + 1, Some(node_id.clone())));
        }
        let (kind, display) = match &node.entry {
            pir_core::session_manager::FileEntry::Message(inner) => match &inner.message {
                pir_core::session_manager::types::StoredMessage::User(user) => {
                    if matches!(user.role, pir_core::ai::types::UserRole::User) {
                        (TreeEntryKind::User, content_text(&user.content))
                    } else {
                        (TreeEntryKind::Bookkeeping, String::new())
                    }
                }
                pir_core::session_manager::types::StoredMessage::Assistant(assistant) => {
                    (TreeEntryKind::Assistant, content_text(&assistant.content))
                }
                pir_core::session_manager::types::StoredMessage::ToolResult(result) => {
                    (TreeEntryKind::Tool, format!("[{}]", result.tool_name))
                }
                pir_core::session_manager::types::StoredMessage::BashExecution(bash) => {
                    (TreeEntryKind::User, format!("! {}", bash.command))
                }
                pir_core::session_manager::types::StoredMessage::System(_)
                | pir_core::session_manager::types::StoredMessage::Custom(_) => {
                    (TreeEntryKind::Bookkeeping, String::new())
                }
            },
            pir_core::session_manager::FileEntry::Compaction(_)
            | pir_core::session_manager::FileEntry::BranchSummary(_) => {
                (TreeEntryKind::Compaction, String::new())
            }
            pir_core::session_manager::FileEntry::CustomMessage(_) => {
                (TreeEntryKind::Other, String::new())
            }
            // Thinking/model/usage/context-edit/label/session-info entries:
            // bookkeeping (usage is dropped below, label entries never reach
            // the tree as rows).
            _ => (TreeEntryKind::Bookkeeping, String::new()),
        };
        if kind == TreeEntryKind::Bookkeeping {
            continue;
        }
        let display = if display.is_empty() {
            short_entry_label(&node.id)
        } else {
            display
        };
        entries.push(TreeEntry {
            id: node.id,
            display,
            label: node.label,
            label_timestamp: node.label_timestamp,
            kind,
            depth,
            parent_id,
        });
    }
    Ok(entries)
}

/// The `/fork` listing (upstream `getUserMessagesForForking`): the user text
/// messages on the live branch, each as `(entry id, text)` in branch order
/// (oldest first).
///
/// Streams the skipped prefix of a PAGED session instead of widening it: the
/// branch walk needs only two small facts per prefix entry — its parent id and,
/// for user messages, their text — so a 100 MB session lists its fork points
/// without the transcript ever becoming resident. The returned `usize` is the
/// number of prefix entries the walk read from disk (0 when nothing was
/// skipped), the counter proving the prefix was streamed rather than materialized.
/// Selecting a fork point reopens the file fully
/// (`SessionManager::open` + `create_branched_session`), so the listing is the
/// only consumer of the branch on this path.
pub fn fork_user_messages_streamed(
    manager: &pir_core::session_manager::SessionManager,
) -> pir_core::Result<(Vec<(String, String)>, usize)> {
    use pir_core::ai::types::{ContentBlock, UserRole};
    use pir_core::session_manager::types::{FileEntry, StoredMessage};

    fn stored_user_text(message: &StoredMessage) -> Option<String> {
        let StoredMessage::User(user) = message else {
            return None;
        };
        if !matches!(user.role, UserRole::User) {
            return None;
        }
        let text = user
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<String>();
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    }

    // The resident part of the branch (root first). When the session is paged,
    // the walk stopped at the window's first entry: its parent id is the link
    // into the skipped prefix.
    let resident_branch = manager.branch_entries(None)?;
    let boundary_parent = resident_branch
        .first()
        .and_then(|entry| entry.parent_id())
        .map(str::to_owned);

    // ONE streaming pass over the prefix: keep only id → parent and the user
    // texts (no entry is retained).
    let mut parent_by_id: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let mut user_text_by_id: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let prefix_entries = manager.for_each_prefix_entry(|entry| {
        let Some(id) = entry.id() else {
            return;
        };
        parent_by_id.insert(id.to_owned(), entry.parent_id().map(str::to_owned));
        if let FileEntry::Message(inner) = &entry {
            if let Some(text) = stored_user_text(&inner.message) {
                user_text_by_id.insert(id.to_owned(), text);
            }
        }
    })?;

    // Walk the branch further back through the prefix (leaf → root), guarding
    // against a cyclic parent chain exactly like the resident walk would hang.
    let mut prefix_ids: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut current = boundary_parent;
    while let Some(id) = current {
        if !seen.insert(id.clone()) {
            break;
        }
        let Some(parent) = parent_by_id.get(&id) else {
            break;
        };
        prefix_ids.push(id.clone());
        current = parent.clone();
    }
    prefix_ids.reverse();

    let mut messages: Vec<(String, String)> = Vec::with_capacity(prefix_ids.len());
    for id in &prefix_ids {
        if let Some(text) = user_text_by_id.get(id) {
            messages.push((id.clone(), text.clone()));
        }
    }
    for entry in &resident_branch {
        if let FileEntry::Message(inner) = entry {
            if let Some(text) = stored_user_text(&inner.message) {
                messages.push((inner.id.clone(), text));
            }
        }
    }
    Ok((messages, prefix_entries))
}

/// Replay a loaded session's stored transcript into the TUI once at attach
/// time (upstream `renderInitialMessages` → `renderSessionEntries` →
/// `renderSessionItems`, interactive-mode.ts:4208-4262/3991-4089): user
/// texts, assistant messages, and tool blocks whose arguments come from the
/// stored tool calls; a tool result fills its matching block, and an
/// aborted/error assistant pre-fills its blocks with the error text
/// (interactive-mode.ts:4030-4058). Entries are pushed verbatim — replayed
/// turns never go through the live markdown/usage paths.
/// Surface a just-replayed session's paged state to the UI: the honest
/// "opened paged" notice when only a tail window is resident, plus the
/// load-more cursor (`WorkerEvent::OlderCursor`) the scroll-up path uses.
///
/// Called after EVERY attach/replay — startup, the in-TUI `/resume` and
/// `/import` — so a huge session never presents a truncated transcript
/// silently and every paged session gets load-more. A session that fits the
/// page caps is not paged: no notice, and a `None` cursor keeps the view
/// exactly as it was.
pub(crate) async fn announce_paged_session(
    session: &pir_core::agent_session::AgentSession,
    events: &WorkerEventSender,
) {
    if let Some(storage) = session.session_manager() {
        let paged_window = {
            let manager = storage.lock().await;
            manager.paged_window().map(|window| {
                // The notice counts TRANSCRIPT entries, but a paged manager's
                // resident list is `[prepended file header] + tail page`
                // (`open_paged` keeps `header()`/`id()`/`cwd()` correct), so
                // drop that header from the count.
                (
                    manager.resident_entries().len().saturating_sub(1),
                    window.page_start,
                )
            })
        };
        if let Some((resident, skipped_bytes)) = paged_window {
            let _ = events.send(WorkerEvent::Status(format!(
                "Session opened paged: the newest {resident} entries are loaded; {} of older history stays on disk (scroll up to load it)",
                pir_core::coding_agent::truncate::format_size(
                    usize::try_from(skipped_bytes).unwrap_or(usize::MAX)
                )
            )));
        }
    }
    let _ = events.send(WorkerEvent::OlderCursor(
        session.older_transcript_cursor().await,
    ));
}

/// What [`announce_paged_session`] reports, as plain data (the
/// [`WorkerEventBridgeProbe`] convention: the `WorkerEvent` enum is private to
/// the terminal module, so integration tests read the frames through a probe).
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PagedSessionAnnouncement {
    /// The "Session opened paged: …" status text, present only while a tail
    /// window is resident (a non-paged session stays silent).
    pub notice: Option<String>,
    /// Every `OlderCursor` frame the announce emitted, in order; the UI keeps
    /// the last (an empty vector means the announce sent none).
    pub cursors: Vec<Option<u64>>,
}

/// Drive the PRODUCTION [`announce_paged_session`] against a private event
/// channel and return what it emitted.
///
/// Exists for the `/tree` navigation contract: the UI resets its load-more
/// state on every session switch (`OlderPages::mark_session_reset`), so a
/// navigation replay that forgets this announce leaves a still-paged session
/// with no load-more and no "opened paged" hint. Test seam only.
#[doc(hidden)]
pub async fn announce_paged_session_probe(
    session: &pir_core::agent_session::AgentSession,
) -> PagedSessionAnnouncement {
    let (tx, rx) = std::sync::mpsc::sync_channel(8);
    let events = WorkerEventSender::new(tx);
    announce_paged_session(session, &events).await;
    drop(events);
    let mut announcement = PagedSessionAnnouncement::default();
    while let Ok(event) = rx.try_recv() {
        match event {
            WorkerEvent::Status(text) => announcement.notice = Some(text),
            WorkerEvent::OlderCursor(cursor) => announcement.cursors.push(cursor),
            _ => {}
        }
    }
    announcement
}

/// What [`attach_replay_probe`] observed from the production attach path, as
/// plain data (the [`WorkerEventBridgeProbe`] convention: the `WorkerEvent`
/// enum is private to the terminal module).
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttachReplayOutcome {
    /// The tab title the attach announced (`None` when the session has no
    /// file and therefore no tab, e.g. `--no-session`).
    pub title: Option<String>,
    /// Whether the manager is STILL paged after the replay — the attach must
    /// not widen a tail-first session.
    pub still_paged: bool,
    /// How many replayed transcript entries the attach pushed.
    pub replayed_entries: usize,
}

/// Drive the PRODUCTION attach ([`replay_transcript_entries`] +
/// [`announce_session_attached`]) against a private event channel and report
/// what the UI would see.
///
/// Exists for the tab-title contract (audit P2): a paged attach must title the
/// tab from the session's FIRST user message — the one in the skipped prefix —
/// not from the resident window's first user message, and must leave the
/// manager paged. Test seam only.
#[doc(hidden)]
pub async fn attach_replay_probe(
    session: &pir_core::agent_session::AgentSession,
    path: Option<String>,
) -> AttachReplayOutcome {
    // A long replay pushes one frame per rendered entry, and `send` BLOCKS
    // once the queue is full, so the queue is drained on its own thread. A
    // send may also spill into the sender's ordered overflow lane (the queue
    // bound is 16 and a replay is much longer), so the thread drains that lane
    // after the channel closes — otherwise the `SessionAttached` event (and
    // its title) can be stranded in the lane and never observed.
    let (tx, rx) = std::sync::mpsc::sync_channel(16);
    let events = WorkerEventSender::new(tx);
    let lane = events.overflow_handle();
    let drain = std::thread::spawn(move || {
        let mut drained = Vec::new();
        while let Ok(event) = rx.recv() {
            drained.push(event);
        }
        // The lane holds the events that arrived while the channel was full;
        // the UI drains channel-then-lane, so appending preserves that order.
        if let Ok(mut lane) = lane.lock() {
            drained.extend(lane.drain(..));
        }
        drained
    });
    let first_user = replay_transcript_entries(session, &events).await;
    announce_session_attached(session, &events, path, first_user.as_deref()).await;
    // Dropping the sender ends the drain loop.
    drop(events);
    let mut outcome = AttachReplayOutcome::default();
    for event in drain.join().unwrap_or_default() {
        match event {
            WorkerEvent::SessionAttached { title, .. } => outcome.title = Some(title),
            WorkerEvent::TranscriptEntry(_) => outcome.replayed_entries += 1,
            _ => {}
        }
    }
    outcome.still_paged = session
        .with_session_manager(|manager| manager.is_paged())
        .await
        .unwrap_or(false);
    outcome
}

pub(crate) async fn replay_transcript_entries(
    session: &pir_core::agent_session::AgentSession,
    events: &WorkerEventSender,
) -> Option<String> {
    // The stored branch projection is exactly what the model context is
    // seeded from (`AgentSession::transcript_resident` → the resident branch
    // window). Do NOT call `transcript()` here: it widens a paged manager,
    // turning a bounded tail attach into a full in-memory load and hiding the
    // "opened paged" notice / load-more cursor computed after this replay.
    let messages = session.transcript_resident().await;
    // First screen first: stream the resident replay BEFORE the title scan.
    // A paged session's `first_user_text` streams the skipped prefix from disk
    // (bounded, but not free), and running it before the never touched
    // messages delayed every replayed entry — i.e. the first painted frame.
    // The title is consumed by `announce_session_attached`, which runs after
    // this call returns, so returning it after the replay changes nothing the
    // UI observes (the title still comes from the session's FIRST user
    // message, never from `messages`; audit P2).
    for entry in transcript_entries_from_messages(messages) {
        let _ = events.send(WorkerEvent::TranscriptEntry(entry));
    }
    // A persisted `/name` outranks the first user message in the tab
    // precedence (`session_tab_title`: name > first user > file stem), so a
    // named session never needs the title scan: skip it entirely instead of
    // streaming a paged session's skipped prefix (and its file IO) for a
    // value the title ignores.
    let named = session
        .with_session_manager(|storage| storage.session_name())
        .await
        .flatten()
        .is_some();
    if named {
        return None;
    }
    session.first_user_text().await
}

/// Announce the session now live in the worker as `WorkerEvent::SessionAttached`
/// (the UI's tab list / draft restore / footer marker follow it). The title
/// follows the tab precedence: `/name` > first user message preview > file
/// stem. A session with no file (`--no-session`) has no tab and sends nothing.
pub(crate) async fn announce_session_attached(
    session: &pir_core::agent_session::AgentSession,
    events: &WorkerEventSender,
    path: Option<String>,
    first_user_message: Option<&str>,
) {
    let Some(path) = path else {
        return;
    };
    let name = session
        .with_session_manager(|storage| storage.session_name())
        .await
        .flatten();
    let title = crate::app::session_tab_title(name.as_deref(), first_user_message, &path);
    let _ = events.send(WorkerEvent::SessionAttached { path, title });
    // An attached session with a persisted `/name` re-announces it AFTER the
    // attach (the UI applies it to the now-active tab): the footer and
    // terminal title describe the session on screen, not the outgoing one.
    if let Some(name) = name {
        let _ = events.send(WorkerEvent::SessionInfoChanged { name: Some(name) });
    }
}

/// One load-more page read straight from the session FILE: the newest
/// `max_bytes` / `max_entries` of `[0, cursor)`, projected exactly like
/// [`AgentSession::older_transcript_messages`] does.
///
/// This is the fallback for the window between "the manager was opened paged"
/// (the cursor exists) and "the manager was widened by a run or a whole-session
/// command" (its own paged cursor is gone). The session file is append-only, so
/// `cursor` — a byte offset recorded while the file was paged — still delimits
/// the unloaded prefix. `cursor == 0` (or an empty/unmappable file) is the
/// file-start terminal state.
pub(crate) fn read_older_page_from_disk(
    path: &std::path::Path,
    cursor: u64,
    max_bytes: usize,
    max_entries: usize,
) -> pir_core::Result<Option<(Vec<pir_core::ai::types::Message>, u64)>> {
    if cursor == 0 {
        return Ok(None);
    }
    let Some(page) = pir_core::session_manager::SessionTailPage::open_window(
        path,
        Some(cursor),
        max_bytes,
        max_entries,
    )?
    else {
        return Ok(None);
    };
    if page.entries().is_empty() {
        return Ok(None);
    }
    let messages: Vec<pir_core::ai::types::Message> = page
        .entries()
        .iter()
        .flat_map(|entry| {
            pir_core::session_manager::projection::session_entry_to_context_messages(entry)
        })
        .collect();
    Ok(Some((messages, page.page_start())))
}

/// Convert a projected message run into transcript entries (upstream
/// `renderSessionItems`): user texts, assistant messages with their tool
/// blocks, and tool results filling the matching call block. Shared by the
/// attach replay ([`replay_transcript_entries`]) and the paged load-more
/// chunk (`WorkerCommand::LoadOlder`), so an entry streamed from the older
/// pages is built by exactly the rules a full-load replay uses.
pub fn transcript_entries_from_messages(
    messages: Vec<pir_core::ai::types::Message>,
) -> Vec<ChatEntry> {
    use pir_core::ai::types::{ContentBlock, Message, StopReason};
    let mut replayed: Vec<ChatEntry> = Vec::new();
    // call id → replayed tool block awaiting its result (upstream
    // `renderedPendingTools`, interactive-mode.ts:3995).
    let mut pending_tools: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for message in messages {
        match message {
            Message::User(user) => {
                // Upstream `getUserMessageText`: text blocks joined with ""
                // (interactive-mode.ts:3795-3801). The joined text carries the
                // `<file name="…"></file>` attachment markers, so display
                // folding runs here too — a resumed bubble must not show the
                // raw temp path the live bubble folded away.
                if let Some(text) =
                    collect_user_display_text(user.content.iter().filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    }))
                {
                    replayed.push(ChatEntry::User(
                        crate::attachment_display::fold_attachment_paths_for_display(&text),
                    ));
                }
                // Image blocks are attachments the user sent; the text arm
                // above cannot render them, so their previews follow as trusted
                // raw rows (the `/image` shape). Without this a resumed session
                // shows nothing where the user's screenshots were.
                let images: Vec<_> = user
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Image(image) => Some(image.clone()),
                        _ => None,
                    })
                    .collect();
                if !images.is_empty() {
                    replayed.push(ChatEntry::Raw {
                        call_id: None,
                        lines: crate::messages::tool_image_lines(&images, 60),
                        render: None,
                    });
                }
            }
            // Upstream renders nothing for system messages on bind
            // (interactive-mode.ts:3930 `case "system": break`).
            Message::System(_) | Message::Developer(_) => {}
            Message::Assistant(assistant) => {
                let terminated = matches!(
                    assistant.stop_reason,
                    StopReason::Aborted | StopReason::Error
                );
                let error_text = if assistant.stop_reason == StopReason::Aborted {
                    "Operation aborted".to_string()
                } else {
                    assistant
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "Error".to_string())
                };
                let tool_calls: Vec<(String, String, serde_json::Value)> =
                    tool_calls_of(&assistant)
                        .into_iter()
                        .map(|call| (call.id.clone(), call.name.clone(), tool_args_json(call)))
                        .collect();
                replayed.push(ChatEntry::Assistant(std::sync::Arc::new(assistant)));
                for (call_id, tool_name, args) in tool_calls {
                    let index = replayed.len();
                    let output: std::sync::Arc<str> = if terminated {
                        std::sync::Arc::from(error_text.as_str())
                    } else {
                        std::sync::Arc::from("")
                    };
                    replayed.push(ChatEntry::ToolExecution {
                        call_id: Some(call_id.clone()),
                        tool_name,
                        args: std::sync::Arc::new(args),
                        output,
                        is_error: terminated,
                        // The transcript stores no blocked flag: a replayed
                        // call renders as a plain failure.
                        blocked: false,
                        duration_ms: None,
                        pending: !terminated,
                        details: None,
                        // The original start time is not stored; a pending
                        // replayed block shows no live `Elapsed`.
                        started_at: None,
                        preview: None,
                        images: std::sync::Arc::new(Vec::new()),
                    });
                    // Aborted/error blocks are complete; only a call still
                    // awaiting its result stays matched (upstream
                    // interactive-mode.ts:4046-4058).
                    if !terminated {
                        pending_tools.insert(call_id, index);
                    }
                }
            }
            Message::ToolResult(result) => {
                // The text the result renders: shared by the paired and the
                // orphan arm below.
                let result_output = || {
                    result
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text(text) => Some(text.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                if let Some(index) = pending_tools.remove(&result.tool_call_id) {
                    let output = result_output();
                    if let Some(ChatEntry::ToolExecution {
                        output: slot,
                        is_error: slot_error,
                        duration_ms: slot_duration,
                        pending: slot_pending,
                        details: slot_details,
                        images: slot_images,
                        ..
                    }) = replayed.get_mut(index)
                    {
                        *slot = std::sync::Arc::from(output);
                        *slot_error = result.is_error;
                        *slot_duration = result.duration_ms;
                        *slot_pending = false;
                        // The stored result's details drive the truncation
                        // warnings and the edit diff of replayed blocks.
                        *slot_details = result.details.clone().map(std::sync::Arc::new);
                        // Image blocks replay through the same Kitty/iTerm2
                        // path as live results.
                        *slot_images =
                            std::sync::Arc::new(tool_images_from_blocks(&result.content));
                    }
                } else {
                    // The call is not in this message run: a paged page
                    // boundary cut the assistant tool call from its result
                    // (the tail page starts with the result; an older
                    // load-more chunk ends with the call). Dropping the
                    // result lost it from the transcript for good, so render
                    // it as a SETTLED card keyed by its call id. Its display
                    // identity is complete: the result record carries the
                    // tool name, and the arguments arrive when the page with
                    // the call is prepended (`prepend_older_entries` merges
                    // the two cards by call id).
                    replayed.push(ChatEntry::ToolExecution {
                        call_id: Some(result.tool_call_id.clone()),
                        tool_name: result.tool_name.clone(),
                        args: std::sync::Arc::new(
                            serde_json::Value::Object(serde_json::Map::new()),
                        ),
                        output: std::sync::Arc::from(result_output()),
                        is_error: result.is_error,
                        blocked: false,
                        duration_ms: result.duration_ms,
                        pending: false,
                        details: result.details.clone().map(std::sync::Arc::new),
                        started_at: None,
                        preview: None,
                        images: std::sync::Arc::new(tool_images_from_blocks(&result.content)),
                    });
                }
            }
        }
    }
    replayed
}

/// F13 (pure; regression-tested): decide the next worker-loop action from
/// the prompt queue and the command-channel probe. A disconnected channel
/// wins outright over queued prompts.
pub fn worker_queue_step(
    queue: &mut std::collections::VecDeque<String>,
    probe: WorkerQueueProbe,
) -> WorkerQueueStep {
    if probe == WorkerQueueProbe::Disconnected {
        queue.clear();
        return WorkerQueueStep::ExitDiscardQueue;
    }
    if probe == WorkerQueueProbe::Arrived {
        return WorkerQueueStep::RunArrived;
    }
    match queue.pop_front() {
        Some(text) => WorkerQueueStep::RunQueued(text),
        None => WorkerQueueStep::Wait,
    }
}

// ---------------------------------------------------------------------------
// Idle poll cadence (pure decision core, regression-tested in
// tests/suites/tui_exit_surfaces.rs)
// ---------------------------------------------------------------------------
