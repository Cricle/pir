use super::*;

//
// Upstream `pi` has no background tool-call concept at all (no
// `background` argument, no `BackgroundTool`/`waitForBackground` symbol in
// the whole package tree), so print mode has no upstream delivery to mirror;
// the closest upstream behavior is print-mode.ts's signal path, which kills
// its tracked detached shell children on SIGTERM/SIGHUP instead of waiting
// for them. The print host therefore reuses pir's OWN established semantics
// (`agent_session/background.rs`): the same registry/delivery/limit, the same
// `backgroundToolResult` transcript frame, the same `background_tool_end`
// event, the same placeholder + follow-up injection for a live run.
//
// The one print-only decision is the EXIT SEMANTICS (upstream leaves it
// undefined; HANDOFF.md §9 item 1 recorded it as a user decision):
// - after the last prompt, the host waits up to
//   [`DEFAULT_BACKGROUND_EXIT_WAIT`] for the calls that outlived it;
// - what is still running when the wait expires is ABORTED (never left
//   dangling), reported on stderr (both modes) and as the same-shaped
//   `background_tool_end` event (json mode), and makes text mode exit 1 —
//   a bounded wait can never hang the process, and losing the result is
//   never silent.

/// Bounded wait the print host grants the background tool calls still in
/// flight when the last prompt finished, before aborting them at exit.
///
/// Conservative reading of the undefined-upstream exit semantics: long enough
/// for the short/medium calls a `background: true` batch typically starts,
/// finite so a hung call can never hold a one-shot process forever (the
/// harness contract: a print run always terminates). A completion that lands
/// inside the wait is delivered in full (event + transcript + text/json
/// surfaces); a call the wait aborts is reported, never silently dropped.
pub const DEFAULT_BACKGROUND_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Extra grace after [`DEFAULT_BACKGROUND_EXIT_WAIT`] expired: the aborted
/// calls' cooperative cancellation (the shell tools' process-tree kill, the
/// extension runtime's abort flag) gets one more bounded window to run before
/// the process returns, so an abort is an actual abort and not just a dropped
/// task. Nothing is delivered in this window (the aborted deliveries are
/// already suppressed by the registry).
pub(super) const BACKGROUND_ABORT_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// The print host's background-call surface: ONE registry + ONE delivery
/// bundle for the whole invocation (shared across every prompt of this print
/// process), the run-state claim that gates the live follow-up injection, the
/// session-event list the delivery reports into, and the log of every
/// completion the host observed.
///
/// Built once per `run_print` and installed on each prompt run's deps
/// ([`Self::install`]) — the print twin of the session's construction-time
/// sink installation (`agent_session/build.rs`), over the print host's own
/// `SessionManager` handle and event surfaces.
pub struct PrintBackground {
    /// The in-flight-call registry (limit, per-call abort handles, delivery
    /// count). The same type the session installs.
    pub(super) registry: Arc<BackgroundRegistry>,
    /// The completion task's owned handles (persist / events / follow-up /
    /// run state / extension merge). Cloned into the sink.
    pub(super) delivery: BackgroundDelivery,
    /// The delivery-side follow-up channel; its poll is installed on
    /// `LoopDeps::follow_up` by [`Self::install`].
    pub(super) follow_up: BackgroundFollowUpChannel,
    /// The host's run claim ([`SESSION_RUNNING`] while a prompt run is in
    /// flight): only then does a completion inject into the live loop.
    pub(super) state: Arc<AtomicU8>,
    /// The host's session-event subscribers (the delivery reports here).
    pub(super) events: Arc<crate::agent_session::SessionEventHandlers>,
    /// Every completion the host observed, in settle order — the record the
    /// text surface renders and tests assert on.
    pub(super) reports: Arc<std::sync::Mutex<Vec<SessionEvent>>>,
}

impl crate::agent::tool_execution::BackgroundControl for PrintBackground {
    fn calls(&self) -> Vec<crate::agent::tool_execution::BackgroundCallInfo> {
        self.registry.control_info()
    }

    fn abort(&self, call_id: &str) -> bool {
        self.registry.abort(call_id)
    }

    fn abort_all(&self) -> usize {
        self.registry.abort_all()
    }
}

/// The print host's persistence leg of the background delivery: append the
/// framed `backgroundToolResult` custom entry to the shared session manager
/// (the same append the interactive session's `BackgroundDelivery` performs
/// over its manager handle, `agent_session/build.rs`). A `--no-session` run
/// (`None` inside the lock) keeps no transcript — the delivery's event is
/// then the only record.
pub(super) fn print_background_persist(session: SharedSession) -> BackgroundPersistFn {
    Arc::new(
        move |framed: String,
              details: JsonValue|
              -> crate::agent::tool_execution::BoxFuture<'static, ()> {
            let session = Arc::clone(&session);
            Box::pin(async move {
                let mut guard = session.lock().await;
                if let Some(session) = guard.as_mut() {
                    if let Err(error) = session.append_custom_message_entry(
                        BACKGROUND_TOOL_RESULT_TYPE,
                        JsonValue::String(framed),
                        false,
                        Some(details),
                    ) {
                        eprintln!("pir: failed to persist a background tool result: {error}");
                    }
                }
            })
        },
    )
}

/// What the print host's exit-time background settle did.
#[derive(Debug, Clone, Default)]
pub struct BackgroundExit {
    /// At least one call was still running when the bounded wait expired and
    /// had to be aborted (its result was lost; the caller reported it).
    pub timed_out: bool,
    /// The calls aborted at exit, in registry order (empty when the host
    /// drained inside the wait).
    pub aborted: Vec<BackgroundCallStatus>,
    /// Completion tasks that were still DELIVERING (persisting / injecting)
    /// when both the budget and the abort grace expired: the call itself
    /// settled (there is nothing left to abort and nothing was lost from the
    /// event stream), but a surface (the transcript entry, the follow-up
    /// injection) may be incomplete at exit. `0` for every normal exit.
    pub undelivered: usize,
}

impl BackgroundExit {
    /// The text-mode exit-code contribution of this disposition: `1` when the
    /// host had to give up on a call (a requested result is missing from the
    /// output — the conservative signal) or a completion was still mid-delivery
    /// at exit, else `0`. Json mode keeps its in-band convention (exit 0, the
    /// abort frames / stderr diagnostics carry the failure).
    pub fn exit_code(&self) -> i32 {
        if self.timed_out || self.undelivered > 0 {
            1
        } else {
            0
        }
    }
}

/// Provider tool definitions for a bare print declared set (no
/// `prepareLoadout` context): the shared session builder
/// ([`crate::agent::tool_execution::declared_tool_definitions`]), so every
/// declared schema carries the scheduler-owned `background` argument (the
/// provider-visible half of the feature) and the strict JSON-schema sampling
/// preference. `run_print` builds its request through
/// [`PrintToolLoadout::definitions`] — this builder plus the hook results —
/// because the bare [`crate::coding_agent::tools::tool_definitions`] declared
/// no `background` argument at all.
pub fn print_tool_definitions(registry: &ToolRegistry) -> Vec<pir_ai_types::Tool> {
    let declared: Vec<Arc<dyn crate::agent::tool_execution::AgentTool>> =
        registry.iter().cloned().collect();
    crate::agent::tool_execution::declared_tool_definitions(
        &declared,
        &std::collections::BTreeMap::new(),
        &std::collections::BTreeSet::new(),
    )
}

/// Re-activate the deferred/codemode tools a resumed transcript recorded in
/// its accumulated `toolsAdded` declarations (upstream
/// `_restoreToolsFromTranscript`).
///
/// Only names still registered with a non-direct exposure are restorable:
/// a deferred/codemode tool is callable only through `tool_search`/codemode,
/// so it can never have been declared on the wire without that activation;
/// `toolsRemoved` is already folded into `recorded`. Names already active are
/// kept once. Public for tests.
/// The transcript's accumulated tool declarations (`toolsAdded` minus
/// `toolsRemoved`), the input of [`restore_recorded_active_tools`]. Public
/// for tests; `None` when the transcript declares nothing (a fresh run).
pub fn recorded_active_tools(
    messages: &[pir_ai_types::Message],
) -> Option<std::collections::BTreeSet<String>> {
    crate::agent::agent_loop::declared_tool_names(messages)
}

pub fn restore_recorded_active_tools(
    registry: &ToolRegistry,
    recorded: impl IntoIterator<Item = String>,
    names: &mut Vec<String>,
) {
    for name in recorded {
        let restorable = registry.get(&name).is_some_and(|tool| {
            matches!(
                tool.exposure(),
                crate::agent::tool_execution::ToolExposure::Codemode
                    | crate::agent::tool_execution::ToolExposure::Deferred
            )
        });
        if restorable && !names.iter().any(|existing| existing == &name) {
            names.push(name);
        }
    }
}

/// Build the run's leading system declaration row for `print`.
///
/// Upstream's `_prepareRun` returns `[updateMessage, ...prompts]` when
/// `_preparePromptAndToolLoadout` diffs a section patch against the
/// transcript's replayed sections (`agent-session.ts:1858-1870, 2036-2083`),
/// and `runAgentLoop` keeps that message ahead of the prompts. Print carries
/// the prompt outside the transcript (`Context::system_prompt`) and drives the
/// loop directly, so the host appends this row itself before the starting user
/// message:
///
/// - a NEW transcript gets the full render (`sections` + `toolsAdded`), the
///   `model_change → thinking_level_change → system → user …` open;
/// - a RESUMED transcript gets only the diff against its replayed sections
///   (a `--append-system-prompt`/`--system-prompt`/MCP change included) and
///   the tool delta against its recorded declarations, exactly like the
///   AgentSession path (PIR-BIN-114);
/// - recording the run's tool set makes the loop's `declareToolChanges` a
///   no-op for the run, so no second declaration row appears after the user
///   message.
///
/// Returns `None` when nothing changed (and for a paged session, whose skipped
/// prefix is never re-parsed here). On success the appended entry's id and its
/// in-memory twin are returned: the host emits the entry's `entry_appended`
/// frame and announces it through the message lifecycle.
pub fn print_append_initial_system_declaration(
    session: &mut crate::session_manager::SessionManager,
    tools: &[pir_ai_types::Tool],
    sections: &crate::system_prompt::SystemPromptSections,
) -> crate::Result<Option<(String, pir_ai_types::Message)>> {
    if session.is_paged() {
        return Ok(None);
    }
    let transcript = session.build_session_messages();
    let DeclarationParts {
        tools_added,
        tools_removed,
        sections: sections_json,
    } = print_system_declaration_delta(&transcript, tools, sections);
    if tools_added.is_none() && tools_removed.is_none() && sections_json.is_none() {
        return Ok(None);
    }
    let timestamp = pir_ai_types::util::now_ms();
    let entry_id = session.append_system_declaration(
        "",
        sections_json.clone(),
        tools_added.clone(),
        tools_removed.clone(),
        timestamp,
    )?;
    Ok(Some((
        entry_id,
        print_system_declaration_message(
            tools_added.as_ref(),
            tools_removed.as_ref(),
            sections_json.as_ref(),
            timestamp,
        ),
    )))
}

/// The three declaration halves for one print run.
pub(super) struct DeclarationParts {
    pub(super) tools_added: Option<serde_json::Value>,
    pub(super) tools_removed: Option<serde_json::Value>,
    pub(super) sections: Option<serde_json::Value>,
}

/// The section patch this run adds on top of the transcript's replayed
/// sections, plus the tool delta against the transcript's recorded
/// declarations. Mirrors `AgentSession::initial_system_declaration_facts`
/// (PIR-BIN-114) for the print host; the first run sees the whole render
/// because the transcript replays to an empty section set.
///
/// One transcript pass (`build_session_messages`) produces all three parts:
/// the branch is already materialized for the request itself, and a second
/// full build here doubled that cost on every prompt.
pub(super) fn print_system_declaration_delta(
    transcript: &[pir_ai_types::Message],
    tools: &[pir_ai_types::Tool],
    sections: &crate::system_prompt::SystemPromptSections,
) -> DeclarationParts {
    let mut previous = crate::system_prompt::SystemPromptSections::default();
    let mut recorded: Vec<pir_ai_types::Tool> = Vec::new();
    for message in transcript {
        let pir_ai_types::Message::System(system) = message else {
            continue;
        };
        if let Some(patch) = &system.sections {
            crate::system_prompt::replay_sections_patch(&mut previous, patch);
        }
        for reference in system.tools_removed.iter().flatten() {
            recorded.retain(|tool| tool.name != reference.name);
        }
        for tool in system.tools_added.iter().flatten() {
            match recorded
                .iter_mut()
                .find(|existing| existing.name == tool.name)
            {
                Some(existing) => *existing = tool.clone(),
                None => recorded.push(tool.clone()),
            }
        }
    }
    let changes = crate::system_prompt::diff_sections(&previous, sections);
    let mut patch = std::collections::BTreeMap::new();
    for (section, text) in &changes.changed {
        patch.insert(section.tag(), Some(text.clone()));
    }
    for section in &changes.removed {
        patch.insert(section.tag(), None);
    }
    let sections_json = (!patch.is_empty()).then(|| {
        serde_json::Value::Object(
            patch
                .into_iter()
                .map(|(name, value)| {
                    (
                        name,
                        value.map_or(serde_json::Value::Null, serde_json::Value::String),
                    )
                })
                .collect(),
        )
    });
    let tools_added: Vec<pir_ai_types::Tool> = tools
        .iter()
        .filter(
            |tool| match recorded.iter().find(|existing| existing.name == tool.name) {
                None => true,
                Some(existing) => {
                    existing.description != tool.description
                        || existing.parameters != tool.parameters
                        || existing.constrained_sampling != tool.constrained_sampling
                }
            },
        )
        .cloned()
        .collect();
    let tools_json =
        (!tools_added.is_empty()).then(|| serde_json::to_value(&tools_added).unwrap_or_default());
    let removed: Vec<pir_ai_types::ToolReference> = recorded
        .into_iter()
        .filter(|tool| !tools.iter().any(|current| current.name == tool.name))
        .map(|tool| pir_ai_types::ToolReference { name: tool.name })
        .collect();
    let removed_json =
        (!removed.is_empty()).then(|| serde_json::to_value(&removed).unwrap_or_default());
    DeclarationParts {
        tools_added: tools_json,
        tools_removed: removed_json,
        sections: sections_json,
    }
}

/// In-memory twin of the initial system declaration (`createInitialSystemMessage`
/// merged with `declareToolChanges`): exactly what the stored row projects to,
/// and what a store-less print run (`--no-session`) announces as its leading
/// `message_start`/`message_end` pair.
pub(super) fn print_system_declaration_message(
    tools_added: Option<&serde_json::Value>,
    tools_removed: Option<&serde_json::Value>,
    sections_json: Option<&serde_json::Value>,
    timestamp: u64,
) -> pir_ai_types::Message {
    let sections_map = sections_json.and_then(|value| {
        value.as_object().map(|object| {
            object
                .iter()
                .map(|(name, value)| (name.clone(), value.as_str().map(str::to_owned)))
                .collect()
        })
    });
    pir_ai_types::Message::System(pir_ai_types::UserMessage {
        role: pir_ai_types::UserRole::System,
        content: vec![pir_ai_types::ContentBlock::Text(
            pir_ai_types::TextContent {
                text: String::new(),
                text_signature: None,
            },
        )],
        tools_added: tools_added.and_then(|value| serde_json::from_value(value.clone()).ok()),
        tools_removed: tools_removed.and_then(|value| serde_json::from_value(value.clone()).ok()),
        sections: sections_map,
        timestamp,
    })
}

/// The initial system declaration for a host with NO session storage:
/// upstream `_prepareRun` builds the leading system message as part of the
/// prompt itself (`_preparePromptAndToolLoadout` → `messages.unshift`), not as
/// a storage side effect, so `--no-session` still announces it before the
/// starting user message. The diff is taken against the invocation's
/// in-memory transcript, so only the first positional prompt emits the full
/// declaration; a later prompt emits nothing (or the `tool_search` delta the
/// loop records itself). `None` when nothing changed.
pub fn print_initial_system_declaration(
    transcript: &[pir_ai_types::Message],
    tools: &[pir_ai_types::Tool],
    sections: &crate::system_prompt::SystemPromptSections,
) -> Option<pir_ai_types::Message> {
    let DeclarationParts {
        tools_added,
        tools_removed,
        sections: sections_json,
    } = print_system_declaration_delta(transcript, tools, sections);
    if tools_added.is_none() && tools_removed.is_none() && sections_json.is_none() {
        return None;
    }
    Some(print_system_declaration_message(
        tools_added.as_ref(),
        tools_removed.as_ref(),
        sections_json.as_ref(),
        pir_ai_types::util::now_ms(),
    ))
}

/// Re-derive the declared provider definitions for an active set captured
/// AFTER [`print_tool_loadout`]'s first build — the `tool_search` activation
/// path (`ToolSessionEnv::active_override`).
///
/// The print host builds its loadout once and replays it for every prompt of
/// the invocation; a search writes the loaded names into that cell, so the
/// next prompt's declarations must follow the cell exactly like a session's
/// per-iteration `build_tool_loadout`. The executable registry and callable
/// set stay the first build's (print never narrowed the registry by the
/// selection, so a load only widens the DECLARED set — the same names the
/// loadout would have derived had the selection named them up front).
/// Public for tests/.
pub fn print_active_definitions(
    registry: &ToolRegistry,
    active: &[String],
    plugin_hidden: &[String],
) -> Vec<pir_ai_types::Tool> {
    // `declared_tools` returns the tools in `active` order, so the request
    // array here follows the same order the prompt's `<tools>` section does
    // (PIR-BIN-064; see `PrintToolLoadout::definitions`).
    let declared = crate::agent::tool_execution::declared_tools(registry, active);
    let (descriptions, mut hidden_declarations) = loadout_hook_changes(registry, active);
    // A stateful plugin's declaration filter (`mode`'s lane/mode narrowing)
    // composes with the per-tool `prepareLoadout` hides exactly like the
    // session host's `build_tool_loadout`: the tool stays active and callable,
    // only its declaration leaves the request. This set is resolved per
    // prompt because the `mode` builtin chooses the task lane in
    // `before_agent_start`, AFTER the invocation-level loadout was frozen
    // (PIR-BIN-117).
    hidden_declarations.extend(plugin_hidden.iter().cloned());
    crate::agent::tool_execution::declared_tool_definitions(
        &declared,
        &descriptions,
        &hidden_declarations,
    )
}

/// The print host's [`ToolSessionEnv`](crate::agent::tool_execution::ToolSessionEnv)
/// for one prompt run.
///
/// Print drives `agent_loop` without an `AgentSession`, so this env is the
/// only place the tools' session services (background control, the live
/// registry, the active-set cell) live. `resolved_active` is the run's
/// resolution of the tool selection — the same names
/// [`print_tool_loadout`] declares — and it is handed over as
/// [`ToolSessionEnv::active_override`]: `tool_search`'s baseline becomes the
/// run's active set (upstream `getActiveTools()`) instead of the exposure
/// defaults, so the search's additive union keeps every selected name,
/// `tool_search` itself included. The cell is shared by every prompt of the
/// invocation ([`run_print`] builds it once) and only written by
/// `tool_search` / the JS `setActiveTools` store, never re-seeded, so both
/// keep their precedence. No other tool reads the field (grep
/// `ToolSessionEnv.active_override`): the env change is invisible to every
/// other print behavior. Public for tests/.
pub fn print_tool_session_env(
    provider_registry: Arc<ProviderRegistry>,
    model: &pir_ai_types::Model,
    thinking: pir_ai_types::ThinkingLevel,
    registry: Arc<ToolRegistry>,
    resolved_active: Arc<std::sync::RwLock<Option<Vec<String>>>>,
    background: Option<Arc<dyn crate::agent::tool_execution::BackgroundControl>>,
) -> Arc<crate::agent::tool_execution::ToolSessionEnv> {
    print_tool_session_env_with_session(ToolSessionEnvInputs {
        provider_registry,
        model,
        thinking,
        registry,
        resolved_active,
        background,
        session_id: None,
        session_file: None,
        cwd: std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        // The settings-free helper has no manager to consult; the process
        // profile still applies so `PIR_PERF_PROFILE=efficient` reaches
        // subagent budgets.
        performance: crate::config::settings::PerformanceSettings::from_env(),
    })
}

/// The inputs of one print tool session environment.
///
/// [`print_tool_session_env`] forwards the run's tool-selection half with no
/// persisted-session identity; [`print_tool_session_env_with_session`] takes
/// the same bundle with the run's `PI_SESSION_ID` / `PI_SESSION_FILE` values.
pub struct ToolSessionEnvInputs<'a> {
    pub provider_registry: Arc<ProviderRegistry>,
    pub model: &'a pir_ai_types::Model,
    pub thinking: pir_ai_types::ThinkingLevel,
    pub registry: Arc<ToolRegistry>,
    pub resolved_active: Arc<std::sync::RwLock<Option<Vec<String>>>>,
    pub background: Option<Arc<dyn crate::agent::tool_execution::BackgroundControl>>,
    pub session_id: Option<String>,
    pub session_file: Option<std::path::PathBuf>,
    pub cwd: std::path::PathBuf,
    /// Effective performance settings for child-agent budgets.
    pub performance: crate::config::settings::PerformanceSettings,
}

/// [`print_tool_session_env`] with the run's persisted-session identity: the
/// print host exposes these through `PI_SESSION_ID` / `PI_SESSION_FILE` in
/// shell children exactly like an `AgentSession` run (upstream
/// `ctx.sessionManager.getSessionId()` / `getSessionFile()`). An ephemeral
/// `--no-session` run passes `None` for both.
pub fn print_tool_session_env_with_session(
    inputs: ToolSessionEnvInputs<'_>,
) -> Arc<crate::agent::tool_execution::ToolSessionEnv> {
    let ToolSessionEnvInputs {
        provider_registry,
        model,
        thinking,
        registry,
        resolved_active,
        background,
        session_id,
        session_file,
        cwd,
        performance,
    } = inputs;
    Arc::new(crate::agent::tool_execution::ToolSessionEnv {
        live_model: None,
        live_thinking: None,
        provider_registry,
        model: model.clone(),
        thinking,
        session_id,
        session_file,
        base_tools: Arc::clone(&registry),
        has_ui: false,
        project_trusted: crate::extensions::project_trust::resolve_project_trust(
            &cwd,
            &crate::coding_agent::context::agent_dir(),
        ),
        user_agents_dir: None,
        // Print has no explicit agent-directory identity: it reads the same
        // process-resolved directory its own settings/model resolution used,
        // so a child run resolves the identical inputs.
        agent_dir: Some(crate::coding_agent::context::agent_dir()),
        // Print's request key is resolved per prompt by its stream options,
        // not stored on a session; child runs resolve their own from the
        // authority above (models.json/auth/env), exactly like this host.
        credential: None,
        // The loop's `tool_updates` channel takes precedence over this one
        // (`ToolContext::update_channel`), so no duplicate source.
        on_update: None,
        live_tools: Some(registry),
        active_override: Some(resolved_active),
        background,
        // Print has no AgentSession to own a ledger: each prompt environment
        // resolves the mode once from the process environment. A single print
        // invocation is one prompt run, so reads and mutations it performs
        // share this ledger.
        read_ledger: Arc::new(
            crate::agent::read_ledger::ReadLedger::from_env_with_profile(performance.profile()),
        ),
        performance,
        // Print runs a bare prompt, not an AgentSession: there is no parent
        // session for a child's `send_to_parent` to reach.
        session: None,
    })
}

/// This prompt's request declarations ([`run_print`]'s `Context::tools`).
///
/// The loadout's first build (`first_build`) unless the env's active-set cell
/// has moved away from the selection it was seeded with: then the declared
/// set is re-derived from the cell, the print twin of a session's
/// per-iteration `build_tool_loadout` (the cell is the loadout chain's FIRST
/// precedence source, so it is followed verbatim rather than unioned).
/// `tool_search` only ever writes `[..., active, ...matches]`, and the seed is
/// the selection, so a search always ADDS declarations; a JS
/// `setActiveTools` narrowing is honoured the same way a session honours it.
/// `active` is the selection the loadout resolved (the cell's seed), so an
/// unchanged cell never re-derives. Public for tests/.
pub fn print_request_definitions(
    registry: &ToolRegistry,
    first_build: &[pir_ai_types::Tool],
    active: &[String],
    cell: Option<&[String]>,
    plugin_hidden: &[String],
) -> Vec<pir_ai_types::Tool> {
    let mut definitions = match cell {
        Some(names) if names != active => print_active_definitions(registry, names, plugin_hidden),
        _ => first_build.to_vec(),
    };
    // A stateful plugin's declaration filter resolved AFTER this invocation's
    // loadout was frozen (the `mode` builtin chooses the task lane in
    // `before_agent_start`, PIR-BIN-117): drop those names from the wire while
    // leaving the tools active and callable, exactly like a session's
    // per-iteration `build_tool_loadout` does.
    if !plugin_hidden.is_empty() {
        definitions.retain(|tool| !plugin_hidden.iter().any(|name| name == &tool.name));
    }
    definitions
}

/// Run the Rust `prepareLoadout` fan-out for `active` (upstream
/// `_applyToolLoadout`): the union of every declared tool's description
/// rewrites and hidden declarations.
///
/// Shared by [`print_tool_loadout`]'s one-time build and
/// [`print_active_definitions`]'s per-prompt rebuild, so the two agree
/// exactly. Only the Rust hooks run (see the build's comment); the in-tree
/// hook users are Rust.
///
/// This is a prompt RENDER, not a run loadout: `print_tool_loadout` runs it
/// once at startup to derive the declared/hidden surface, long before any
/// provider request. The bash hook warms the persistent shell pool from
/// `prepare_loadout`, so without the [`shell_pool::without_prewarm`] gate
/// `pir print` held a shell member (and its dedicated runtime) at startup
/// even when the invocation never called a tool. The gate keeps the lazy
/// get-or-start path for the first real `bash` call intact.
///
/// [`shell_pool::without_prewarm`]: crate::coding_agent::tools::shell_pool::without_prewarm
pub(super) fn loadout_hook_changes(
    registry: &ToolRegistry,
    active: &[String],
) -> (
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeSet<String>,
) {
    crate::coding_agent::tools::shell_pool::without_prewarm(|| {
        crate::agent::tool_execution::ToolLoadout::from_active(registry, active).rust_hook_changes()
    })
}

/// The declared names and the prompt's `hiddenTools` input for one active set,
/// re-derived exactly like [`print_tool_loadout`]'s one-time build (upstream
/// `_rebuildSystemPrompt`'s `selectedTools` + `hiddenTools`,
/// agent-session.ts:1705-1731).
///
/// The declared names keep the active order ([`crate::agent::tool_execution::
/// declared_tools`]); the hidden list is the loadout's: every registered name
/// the declared set leaves out, then the `prepareLoadout` hidden declarations
/// (already-active tools whose declarations requests omit). This is the same
/// pair `print_tool_loadout` builds, so a rebuild renders the same surface a
/// loadout resolved that way would have declared up front.
pub(super) fn print_prompt_state(
    registry: &ToolRegistry,
    active: &[String],
    plugin_hidden: &[String],
) -> (Vec<String>, Vec<String>) {
    let declared: Vec<String> = crate::agent::tool_execution::declared_tools(registry, active)
        .iter()
        .map(|tool| tool.name().to_owned())
        .collect();
    let declared_set: std::collections::BTreeSet<&str> =
        declared.iter().map(String::as_str).collect();
    let mut hidden: Vec<String> = registry
        .iter()
        .map(|tool| tool.name().to_string())
        .filter(|name| !declared_set.contains(name.as_str()))
        .collect();
    let (_, hidden_declarations) = loadout_hook_changes(registry, active);
    let not_already_hidden: Vec<String> = hidden_declarations
        .iter()
        .filter(|name| !hidden.iter().any(|hidden| hidden == *name))
        .cloned()
        .collect();
    hidden.extend(not_already_hidden);
    // Plugin-level declaration filters resolved for THIS prompt (the `mode`
    // builtin's lane/mode narrowing, PIR-BIN-117). They join the prompt's
    // `hiddenTools` input so the `<tools>`/`<rules>` sections describe exactly
    // what the request declares, exactly like a session's
    // `build_tool_loadout` → `sync_context_prompt` pair.
    for name in plugin_hidden {
        if !hidden.iter().any(|existing| existing == name) {
            hidden.push(name.clone());
        }
    }
    (declared, hidden)
}

/// What a [`PrintPromptCache`] last rendered, keyed by the declared surface.
pub(super) struct PrintedPrompt {
    /// The active set the prompt was rendered from (the loadout's selection or
    /// the run's active-set cell) — the cheap steady-state key.
    pub(super) active: Vec<String>,
    /// The declared names the render saw, in active order.
    pub(super) declared: Vec<String>,
    /// The prompt's `hiddenTools` input: every registered name the declared
    /// set leaves out, plus the `prepareLoadout` hidden declarations.
    pub(super) hidden: Vec<String>,
    /// The plugin-level declaration filter the render applied (`mode`'s
    /// lane/mode narrowing, resolved per prompt by the caller). Part of the
    /// cache key because the same active set under a different lane renders
    /// different `<tools>`/`<rules>` sections.
    pub(super) plugin_hidden: Vec<String>,
    /// The `mcp_servers` section the prompt was rendered with (`None` = no
    /// such section). Re-read per prompt; a change re-renders.
    pub(super) mcp_servers: Option<String>,
    /// The rendered system prompt.
    pub(super) prompt: String,
    /// The structured sections the prompt text was joined from (upstream
    /// `SystemMessage.sections`). Recorded on the session's first system
    /// message so the stored prompt matches pi's shape.
    pub(super) sections: crate::system_prompt::SystemPromptSections,
}

/// The discovery inputs one [`PrintPromptCache`] is built from.
///
/// They are captured once before the first prompt; [`PrintPromptCache::sync`]
/// re-renders only from these values, never from disk. The `mcp_servers`
/// section is the only input that may also be refreshed later through
/// [`PrintPromptCache::set_mcp_servers`].
pub struct PrintPromptCacheInputs {
    pub preamble_override: Option<String>,
    pub append: Vec<String>,
    pub project_files: Vec<(PathBuf, String)>,
    pub skills: Vec<crate::skills::SkillInfo>,
    pub cwd: PathBuf,
    pub package_dir: Option<PathBuf>,
    pub mcp_servers: Option<String>,
}

/// The print system prompt, re-rendered per prompt when the DECLARED set
/// moves — the session host's D6 behavior (`AgentSession::build_tool_loadout`
/// → `sync_context_prompt`) for the host that drives `agent_loop` itself.
///
/// Print resolves one loadout for the whole invocation, but `tool_search` (and
/// any other writer of `ToolSessionEnv`'s active-set cell: a JS
/// `setActiveTools`, MCP discovery activation) can widen the declared set
/// between prompts. The request declarations already follow the cell
/// ([`print_request_definitions`]); without this the prompt's `<tools>` /
/// `<rules>` / skills hint would keep describing the first prompt's surface,
/// so a loaded match would be declared in the request body but absent from the
/// system prompt. Rendering uses the SAME discovered inputs captured before
/// the first prompt — context files and skills are never re-read — and the
/// `--system-prompt` / `SYSTEM.md` override stays the first build's.
///
/// Steady state is one comparison: when the active set is the one the cached
/// prompt was rendered from, the prompt is returned byte-identically (no hook
/// fan-out, no render). A changed active set re-derives the declared set and
/// hidden declarations and re-renders only when that visible surface actually
/// differs (upstream `_rebuildSystemPrompt` on every active-set change,
/// agent-session.ts:1705-1731). Public for tests/.
pub struct PrintPromptCache {
    /// The fixed prompt override (`--system-prompt` / SYSTEM.md), if any.
    pub(super) preamble_override: Option<String>,
    /// `--append-system-prompt` addenda (+ APPEND_SYSTEM.md).
    pub(super) append: Vec<String>,
    /// Context files, read once before the first prompt.
    pub(super) project_files: Vec<(PathBuf, String)>,
    /// Discovered skills, read once before the first prompt.
    pub(super) skills: Vec<crate::skills::SkillInfo>,
    /// Working directory (the prompt's `cwd` section).
    pub(super) cwd: PathBuf,
    /// Package asset dir, resolved once per invocation.
    pub(super) package_dir: Option<PathBuf>,
    /// The `mcp_servers` section captured from the MCP manager's synchronous
    /// status snapshot (upstream re-renders it per `before_agent_start`,
    /// `extensions/mcp/index.ts:1176-1184`). `None` when MCP is off or has no
    /// enabled servers, so an MCP-less prompt keeps its previous bytes.
    pub(super) mcp_servers: Option<String>,
    /// Emit the advisory final self-check rule (`efficient` = false).
    pub(super) self_check: bool,
    /// The last render, if any.
    pub(super) rendered: Option<PrintedPrompt>,
}

/// The print host's tool surface for one invocation: the executable registry,
/// the active (declared) names, and the registered names the model is not told
/// about.
///
/// The registry stays the FULL registered set — the selection is the
/// ACTIVE-set override, never a registry filter, exactly as the session host
/// applies it ([`crate::agent_session::AgentSession::active_tool_snapshot`] /
/// `resolve_active_override`): every registered tool remains reachable through
/// `ctx.executeTool`, `tool_search` and nested calls, and only the declared
/// set narrows to the selected names.
///
/// This is the parity seam between the two hosts. Print used to hard-filter
/// the registry to the selection, which dropped a tool the selection never
/// named — with `--exclude-tools bash` alone the shared resolver's base is the
/// CORE registry, so every plugin tool the print host merges (`ctx_*`,
/// `todo`, ...) fell out of the registry and became un-callable,
/// while the same selection left it callable in a session.
///
/// `hidden` exposure is the one exception, unchanged: those tools are
/// registered but unreachable (upstream `hidden`), so they never join the
/// executable registry.
///
/// Public for tests/.
pub struct PrintToolLoadout {
    /// The executable registry: every registered tool with `hidden` exposure
    /// removed. The selection never removes a tool from it.
    pub registry: ToolRegistry,
    /// The active names (the override); declared after exposure filtering.
    pub active: Vec<String>,
    /// Names declared to the model, in active order (the declared set BEFORE
    /// the `prepareLoadout` hooks). A hook-hidden name
    /// ([`Self::hidden_declarations`]) stays in this list — it is active and
    /// callable — but [`Self::definitions`] omits its declaration and the
    /// prompt's tool list leaves it out via [`Self::hidden`].
    pub declared: Vec<String>,
    /// Names tools may call through `ctx.executeTool()` (upstream
    /// `_getCallableTools`): active `direct` tools plus every registered
    /// `codemode`/`deferred` tool. `model-only` tools are never callable.
    pub callable: std::collections::BTreeSet<String>,
    /// Registered names the declared set leaves out — the system prompt's
    /// `hiddenTools` input.
    pub hidden: Vec<String>,
    /// Active tools whose declaration a `prepareLoadout` hook hides from
    /// requests (upstream `hiddenDeclarations`): they stay active and callable
    /// and the prompt's tool list leaves them out, but the registry keeps
    /// them.
    pub hidden_declarations: std::collections::BTreeSet<String>,
    /// Model-facing description rewrites a `prepareLoadout` hook returned, by
    /// tool name (upstream `descriptions`).
    pub descriptions: std::collections::BTreeMap<String, String>,
}

/// Resolve the tool selection for a print run and apply it to `registry`
/// (see [`PrintToolLoadout`]). The settings `defaultTools` list arrives
/// already resolved by the caller, exactly as the CLI flags do.
///
/// Errors are the shared resolver's validation failures (`--tools` mixing
/// plain names and `+`/`-` modifiers, patterns in a modifier list).
pub fn print_tool_loadout(
    registry: ToolRegistry,
    settings_default_tools: Option<&[String]>,
    cli_tools: &[String],
    cli_exclude_tools: &[String],
    no_tools: bool,
    no_builtin_tools: bool,
) -> Result<PrintToolLoadout, String> {
    print_tool_loadout_with_profile(
        registry,
        settings_default_tools,
        cli_tools,
        cli_exclude_tools,
        no_tools,
        no_builtin_tools,
        crate::config::settings::PerformanceSettings::from_env().profile(),
    )
}

/// Apply the MCP discovery activation a `codemode`/`deferred` server asks for
/// to a print loadout built with the default tool selection.
///
/// The interactive host performs this through the plugin context bound by
/// `AgentSession` (`McpPlugin::on_context`). Print drives the loop without a
/// session, so no context is bound and `McpPlugin::recompute_discovery_activation`
/// has nothing to write; the same pure decision is applied here before the
/// loadout is frozen. An explicit `--tools` / `settings.defaultTools` choice
/// is authoritative (upstream `setActiveTools`), so callers skip this helper
/// for those.
pub(super) fn auto_activate_mcp_discovery(
    loadout: &mut PrintToolLoadout,
    plugins: Option<&PluginHost>,
) {
    #[cfg(feature = "mcp")]
    {
        let Some(mcp) = plugins.and_then(mcp_plugin_of) else {
            return;
        };
        let activate = mcp
            .discovery_activation(&loadout.registry, &loadout.active)
            .activate;
        if activate.is_empty() {
            return;
        }
        for name in activate {
            if !loadout.active.iter().any(|active| active == &name) {
                loadout.active.push(name);
            }
        }
        loadout.declared =
            crate::agent::tool_execution::declared_tools(&loadout.registry, &loadout.active)
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect();
        loadout.callable =
            crate::agent::tool_execution::callable_tools(&loadout.registry, &loadout.active)
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect();
        let hidden = {
            let declared_set: std::collections::BTreeSet<&str> =
                loadout.declared.iter().map(String::as_str).collect();
            loadout
                .registry
                .iter()
                .map(|tool| tool.name().to_string())
                .filter(|name| !declared_set.contains(name.as_str()))
                .collect()
        };
        loadout.hidden = hidden;
    }
    #[cfg(not(feature = "mcp"))]
    let _ = (loadout, plugins);
}

/// Apply a mode plugin's tool contract to a print loadout: the plugin-wide
/// hidden declarations plus the tools a stateful plugin requires to stay
/// active.
///
/// The session host applies both in `AgentSession::build_tool_loadout`
/// (`agent_session/tools.rs`): `required_active_tools()` is unioned back into
/// the default-tools selection, and `hidden_tool_declarations()` narrows what
/// the request declares. Print used to apply neither, which produced a hard
/// failure rather than a weaker declaration:
///
/// - `--perf-profile efficient` (or an explicit `--tools read,bash,edit,write`)
///   narrows the active set to the core four. A large prompt then still routed
///   into foreman, whose whole contract is "delegate through `subagent`" — but
///   `subagent` was outside the narrowed active set, so every delegation
///   answered `Tool subagent not found` while every direct tool answered
///   `Foreman mode: direct tool ... is blocked`, and the run settled
///   successfully having done nothing. (Print now refuses the foreman lane
///   outright; the union still matters for any mode plugin that requires a
///   tool, and for a host that does drive a gated lane.)
/// - A small/medium lane narrows the DECLARATION (`lane_declared_set`) in the
///   session host; print ignored that too and declared the full loadout.
///
/// An explicit selection still wins for the `required` union, exactly as in
/// the session host: `--tools` is the user's instruction and a profile is a
/// preset, so only `uses_default_tools()` sessions get the union. The hidden
/// declarations apply either way — they narrow what is *told*, never what is
/// callable.
pub(super) fn apply_mode_tool_contract(
    loadout: &mut PrintToolLoadout,
    plugins: Option<&PluginHost>,
    uses_default_tools: bool,
) {
    let Some(plugins) = plugins else {
        return;
    };
    let mut widened = false;
    if uses_default_tools {
        let required = plugins.required_active_tools();
        for name in required {
            if !loadout.active.iter().any(|active| active == &name) {
                loadout.active.push(name);
                widened = true;
            }
        }
    }
    if widened {
        loadout.declared =
            crate::agent::tool_execution::declared_tools(&loadout.registry, &loadout.active)
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect();
        loadout.callable =
            crate::agent::tool_execution::callable_tools(&loadout.registry, &loadout.active)
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect();
    }
    let plugin_hidden = plugins.hidden_tool_declarations();
    if plugin_hidden.is_empty() {
        return;
    }
    let declared: std::collections::BTreeSet<String> = loadout.declared.iter().cloned().collect();
    let mut hidden: Vec<String> = loadout
        .registry
        .iter()
        .map(|tool| tool.name().to_string())
        .filter(|name| !declared.contains(name))
        .collect();
    for name in plugin_hidden {
        if !hidden.iter().any(|existing| existing == &name) {
            hidden.push(name);
        }
    }
    loadout.hidden = hidden;
    // The same names must ALSO leave the request declarations. `hidden` is the
    // system prompt's `hiddenTools` input; `hidden_declarations` is what
    // `definitions()` filters out of the wire. Writing only the first left
    // `submit_plan` — a plan-mode-only tool — in every normal-mode print
    // request's `tools` array (measured: 881 B of a 20 268 B body) even though
    // the prompt's tool list already hid it. A name is hidden here for the
    // same reason in both places: the host says the model cannot use it.
    let plugin_hidden = plugins.hidden_tool_declarations();
    loadout.hidden_declarations.extend(plugin_hidden);
}

/// Test seam: the exact function `run_print` calls where the loadout is
/// frozen, without building a whole run. The regression tests in
/// `tests/print_mode_contract.rs` use it so they pin production behavior
/// rather than a copy of it.
#[doc(hidden)]
pub fn apply_mode_tool_contract_for_test(
    loadout: &mut PrintToolLoadout,
    plugins: Option<&PluginHost>,
    uses_default_tools: bool,
) {
    apply_mode_tool_contract(loadout, plugins, uses_default_tools);
}

/// Output mode for one print run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    /// Final assistant text only.
    Text,
    /// `--mode json`: header + JSON event lines on stdout.
    Json,
}

impl OutputMode {
    /// The extension-runtime `mode` label for this print host. Both the print
    /// host and the CLI's strict-validation/pre-trust bootstrap config use
    /// this single mapping: a `"print"`/`"json"` mismatch makes
    /// `take_validated_extension_runtime` reject the parked runtime, which
    /// re-evaluates every extension factory (and, before the rejection path
    /// suppressed it, emitted a startup-time `session_shutdown`).
    ///
    /// JSON is protocol-safe in the runtime's stdio routing
    /// (`ext_stdio.rs`); it is a distinct mode upstream too (`ctx.mode`).
    pub fn extension_mode(self) -> &'static str {
        match self {
            Self::Text => "print",
            Self::Json => "json",
        }
    }
}

/// Finish a print run's diagnostics: when the collector was enabled
/// (`PI_TIMING=1`), print the summary block to stderr and — in `--mode json` —
/// emit the final `{"type":"run_diagnostics", ...}` frame on stdout after
/// every event line. A no-op (and no output) otherwise.
pub(super) fn finish_run_diagnostics(
    collector: &crate::diagnostics::RunDiagnosticsCollector,
    mode: OutputMode,
) {
    let Some(summary) = collector.finish() else {
        return;
    };
    summary.print_to_stderr();
    if mode == OutputMode::Json {
        crate::coding_agent::json::print_run_diagnostics(&summary);
    }
}

/// The stderr warning for a final response cut off at the model's output token
/// limit (upstream print-mode.ts:161, verbatim).
pub const TRUNCATION_WARNING: &str =
    "Response was truncated: the model reached its output token limit.";

/// Text-mode terminal disposition of the final assistant message (upstream
/// print-mode.ts:155-166): a `length` stop reason still prints the partial
/// text, warns on stderr, and produces a nonzero exit code; every other
/// non-`error`/`aborted` reason exits 0.
pub fn truncation_notice(stop_reason: pir_ai_types::StopReason) -> Option<&'static str> {
    (stop_reason == pir_ai_types::StopReason::Length).then_some(TRUNCATION_WARNING)
}

/// Whether a resumed session's leaf ends at a failed assistant request
/// (`stopReason: error`, e.g. an HTTP 10054 connection reset). This is the
/// recovery signal for opt-in "resume and continue from the breakpoint":
/// the branch path is already persisted entry-by-entry, so the interrupted
/// turn's context survives even though that request produced no answer.
///
/// Only the LAST message entry on the projected branch counts: a mid-run
/// `error` followed by later user/toolResult entries is not a breakpoint.
pub fn session_tail_is_error(session: &crate::session_manager::SessionManager) -> bool {
    use crate::session_manager::{FileEntry, StoredMessage};
    session
        .projected_branch_path(None)
        .iter()
        .rev()
        .find_map(|entry| match entry {
            FileEntry::Message(m) => match &m.message {
                StoredMessage::Assistant(a) => {
                    Some(a.stop_reason == pir_ai_types::StopReason::Error)
                }
                // Skip non-assistant message entries while scanning back, but
                // do not let an assistant buried under a later user turn count.
                StoredMessage::User(_) | StoredMessage::Custom(_) => Some(false),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or(false)
}

/// The synthetic continuation prompt injected when `PIR_RESUME_ON_ERROR=1`
/// and a resumed session's leaf is a failed request. The approved plan (if
/// any) is already in the replayed transcript as a `PLAN APPROVED` user turn,
/// so the model sees it; this prompt only tells it to resume rather than
/// re-planning or re-asking.
pub const RESUME_ON_ERROR_PROMPT: &str = "The previous request ended in an error. Continue from where you left off: resume the approved plan using the work already done (files and progress are on disk), do not restart or re-plan, and verify the final result before reporting done.";

/// Fallback continuation text when an explicit resume has no prompt but the
/// leaf is not a failed request (e.g. a clean stop). Keeps a bare `--resume`
/// from issuing an empty-string turn.
pub const RESUME_CONTINUATION_PROMPT: &str = "Continue the previous task from where it left off using the work already done, without restarting, and verify the final result before reporting done.";

/// Env switch for opt-in breakpoint continuation on resume. Off by default so
/// ordinary `--resume` semantics are unchanged.
pub fn resume_on_error_enabled() -> bool {
    std::env::var("PIR_RESUME_ON_ERROR")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// What a print run produced: the text to write on stdout plus the process
/// exit code (upstream `runPrintMode` returns an exit code alongside the
/// output it already wrote).
#[derive(Debug, Clone)]
pub struct PrintOutcome {
    /// Final assistant text (text mode; empty in json mode), with the
    /// `backgroundToolResult` frames of every observed completion appended
    /// ([`text_with_background_reports`]).
    pub text: String,
    /// Whether text mode must write [`Self::text`] as one stdout line. Upstream
    /// prints only inside the loop over the final assistant's text blocks: a
    /// run that produced no text block writes NOTHING (not even a bare `\n`),
    /// while a genuine empty text block still emits its newline. Background
    /// report frames count as emitted text ([`text_with_background_reports`]).
    pub emit_stdout_line: bool,
    /// The process exit status of the run. Nonzero when:
    /// - the final result's stop reason is `error` — in BOTH modes
    ///   ([`TERMINAL_ERROR_EXIT_CODE`]; text mode instead returns `Err`, the
    ///   upstream `runPrintMode` shape, which also exits 1);
    /// - the final response was truncated at the model's output token limit
    ///   (text mode only);
    /// - a background call the run started had to be aborted at exit
    ///   (text mode only).
    pub exit_code: i32,
    /// `true` when the run's own verification gate ended UNVERIFIED — the
    /// declared `--check` was never satisfied. The text/JSON output is
    /// unchanged (the model's answer is still there); the CLI maps this to a
    /// nonzero exit so a caller cannot mistake "claimed done" for "verified
    /// done".
    ///
    /// On this host that is always the declared-check floor: `pir print`
    /// reports [`ExtensionMode::Print`](crate::plugins::services::ExtensionMode::Print),
    /// so the mode builtin refuses the foreman lane (its reviewer gate has
    /// nobody to answer it) and no reviewer budget can be spent here.
    ///
    /// Read from the mode plugin's live phase status cell before the plugin
    /// host shuts down, not from the journal: print only opens a journal when
    /// a mode is active at `session_start`, so a plain `--check` run never has
    /// one. A run with no mode plugin is never unverified — there is no gate
    /// to have failed.
    pub unverified: bool,
}

/// The exit status of a print run whose final result carries
/// `stopReason: "error"` in `--mode json`.
///
/// Upstream `runPrintMode` throws for invocation-level failures (a missing
/// credential is thrown by `session.prompt` before the request) and
/// `print-mode.ts` returns 1 from its `catch`; a CI job on a misconfigured
/// provider therefore fails. pir keeps the failure IN the event stream (the
/// terminal `turn_end`/`agent_end` frames carry `stopReason`/`errorMessage`,
/// which is more useful than upstream's stderr-only report), but the process
/// exit code must still report failure: a JSONL consumer that only checks
/// the exit code must not read a terminal error as success. Text mode keeps
/// its upstream `Err`-propagation path, which produces the same status.
pub const TERMINAL_ERROR_EXIT_CODE: i32 = 1;

/// Exit status of a print run whose verification gate ended UNVERIFIED.
///
/// Distinct from [`TERMINAL_ERROR_EXIT_CODE`]: the run itself completed and
/// produced an answer, but nothing proved the answer is correct. A caller can
/// tell "the request failed" (1) from "the request finished without proving
/// the work" (3) — the same split `scripts/perf/ab-ar/run_ab.mjs` uses for a
/// quality verdict.
pub const UNVERIFIED_EXIT_CODE: i32 = 3;

/// Options for [`run_print`].
pub struct PrintOptions {
    /// The prompt to execute.
    pub prompt: String,
    /// Additional prompts sent in order after `prompt`, each in its own turn
    /// (upstream `runPrintMode`'s `messages`: the positional arguments left
    /// after the initial message).
    pub additional_messages: Vec<String>,
    /// Output mode.
    pub mode: OutputMode,
    /// Resolved session plan (see [`crate::coding_agent::session_resolve`]).
    pub session: SessionPlan,
    /// `--no-context-files`: skip AGENTS.md/CLAUDE.md discovery.
    pub no_context_files: bool,
    /// `--provider` + `--model` (upstream CLI selection takes priority).
    pub cli_provider: Option<String>,
    /// `--model <pattern[:thinking]>`.
    pub cli_model: Option<String>,
    /// `--thinking` (overrides the model-pattern suffix and settings).
    pub cli_thinking: Option<pir_ai_types::ThinkingLevel>,
    /// `--api-key` (overrides every other credential source for the run).
    pub api_key_override: Option<String>,
    /// `--models` patterns: `None` when the flag was absent (the settings
    /// `enabledModels` scope applies), `Some([])` for an explicit empty
    /// `--models ""` (upstream `parsed.models ?? getEnabledModels()`).
    pub model_patterns: Option<Vec<String>>,
    /// `--name`: the session display name.
    pub session_name: Option<String>,
    /// `--system-prompt`: replaces the default preamble.
    pub system_prompt_override: Option<String>,
    /// `--append-system-prompt` entries (text or `@file` contents).
    pub append_system_prompt: Vec<String>,
    /// The settings `defaultTools` selection (already resolved).
    pub settings_default_tools: Option<Vec<String>>,
    /// `--tools` entries (allowlist or pure modifiers).
    pub cli_tools: Vec<String>,
    /// `--exclude-tools` entries.
    pub cli_exclude_tools: Vec<String>,
    /// `--no-tools`.
    pub no_tools: bool,
    /// `--no-builtin-tools`.
    pub no_builtin_tools: bool,
    /// Whether this run continues/resumes an existing session (skips the
    /// "first scoped model" step of the resolution order).
    pub is_continuing: bool,
    /// `--skill` / `--prompt-template` CLI paths and the `--no-skills` /
    /// `--no-prompt-templates` disable flags.
    pub resources: crate::coding_agent::resources::ResourcePathOptions,
    /// Images attached to the FIRST prompt (upstream `PrintModeOptions
    /// .initialImages`, forwarded into `session.prompt(initialMessage,
    /// { images })` as image content blocks; text + images share the one user
    /// message). Later prompts are text-only, like upstream.
    pub images: Vec<pir_ai_types::ImageContent>,
}

/// Run a single prompt in print mode through the configured provider.
///
/// `extension_paths` carries the `-e/--extension` entries plus the default
/// discovery paths resolved by the CLI (see
/// [`crate::extensions::loader::default_extension_paths`]); an empty list
/// skips the extension runtime entirely.
pub async fn run_print(
    options: PrintOptions,
    config: &crate::config::Config,
    extension_paths: &[PathBuf],
) -> crate::Result<PrintOutcome> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let environment = crate::ai::providers::load_pi_environment(Some(&cwd))?;
    // A malformed `models.json` degrades to the built-in catalog with pi's
    // warning on stderr (PIR-BIN-098); never silent, never a startup abort.
    if let Some(warning) = crate::ai::providers::take_models_json_load_warning() {
        eprintln!("{warning}");
    }
    run_print_with_environment(options, config, extension_paths, cwd, environment).await
}

/// A terminal assistant message carrying `message` as the error stop reason
/// (mirrors `crate::ai::provider::error_message` for the no-model case, where
/// no `Model` exists yet).
pub(super) fn terminal_error_message(message: &str) -> pir_ai_types::AssistantMessage {
    pir_ai_types::AssistantMessage {
        role: pir_ai_types::AssistantRole::Assistant,
        content: Vec::new(),
        api: String::new(),
        provider: String::new(),
        model: String::new(),
        response_model: None,
        response_id: None,
        diagnostics: Vec::new(),
        usage: Default::default(),
        stop_reason: pir_ai_types::StopReason::Error,
        deferred: None,
        error_message: Some(message.to_owned()),
        raw_stop_reason: None,
        end_turn: None,
        provider_thinking_level: None,
        thinking_level: None,
        duration_ms: None,
        timestamp: pir_ai_types::util::now_ms(),
    }
}

/// A no-prompt JSON print pass (upstream `print-mode.ts:122-127`): create or
/// open the planned session and emit its header line, then exit without a run.
/// Text mode keeps its explicit "no prompt given" diagnostic instead.
pub fn run_empty_json_print(
    plan: &SessionPlan,
    session_dir: &std::path::Path,
    cwd: &str,
) -> crate::Result<()> {
    match open_session_manager(plan, cwd, session_dir)? {
        Some(session) => match session.header() {
            Some(header) => crate::coding_agent::json::print_session_header(header),
            None => print_ephemeral_header(cwd),
        },
        None => print_ephemeral_header(cwd),
    }
    Ok(())
}

/// Print a synthesized session header for an ephemeral (`--no-session`) JSON
/// run (upstream print-mode.ts writes the in-memory session manager's header
/// first): the same `{type:"session",version,id,timestamp,cwd}` shape as a
/// persisted header.
pub(super) fn print_ephemeral_header(cwd: &str) {
    let header = crate::session_manager::SessionHeader::new(
        crate::session_manager::new_session_id(),
        cwd,
        crate::session_manager::iso_from_ms(pir_ai_types::util::now_ms()),
    );
    crate::coding_agent::json::print_session_header(&header);
}

/// Resolve one `--append-system-prompt` entry: an existing file path's
/// contents (BOM-stripped like [`resolve_prompt_input`], upstream
/// `resolvePromptInput` applies to every append source,
/// resource-loader.ts:663-669), otherwise the literal text. A read failure on
/// an existing path is a hard error here (upstream downgrades it to a
/// warning; pir keeps the stricter surface).
pub use crate::coding_agent::overrides::resolve_text_or_file;

/// Resolve the `--system-prompt` value with upstream `resolvePromptInput`
/// semantics (resource-loader.ts:167-182): a value naming an existing
/// filesystem path is read as a file and BOM-stripped; a read failure warns
/// (upstream `console.error(chalk.yellow(...))`) and the literal value still
/// stands; anything else is the literal text. Mirrors the text-or-file
/// resolution `--append-system-prompt` already applies.
pub use crate::coding_agent::overrides::resolve_prompt_input;
