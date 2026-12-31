//! Regression tests for the prompt main-path integration fixes:
//!
//! - **P1-1**: the extension command-context action queue (`ctx.newSession` /
//!   `ctx.fork` / ...) is stamped with a per-host [`SessionOrigin`]; a consumer
//!   claims only its own actions (a print host can never drain another
//!   session's actions, and an `AgentSession` host ignores foreign ones).
//! - **P1-3**: the runtime's `ctx.scopedModels` snapshot serializes the LIVE
//!   session-only model scope (upstream `ScopedModel[]`) instead of a
//!   permanently empty list.
//! - **P2-1**: the overflow-recovery trigger and the per-message persistence
//!   predicate read the THRESHOLD model (`AgentSession::threshold_model_for`,
//!   the routed physical model under a virtual selection) — a raw virtual
//!   model's window 0 would fire the durable compact-retry on every prompt and
//!   skip every persistence.
//! - **P2-4**: the cache-warm replay context carries THIS run's (possibly
//!   `before_agent_start`-overridden) system prompt, not the base one —
//!   otherwise the warm request replays a different prefix and misses the
//!   provider cache.
//!
//! Fixtures follow the standalone pattern of `tests/p2_inbox_toctou.rs`: fake
//! in-memory `SessionManager` storage plus a static `Provider` behind the
//! registry — no network, no JS runtime.

use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use pir::agent::tool_execution::ToolRegistry;
use pir::agent_session::{
    record_session_command_action, serialize_scoped_models, take_session_command_actions,
    take_session_command_actions_for, AgentSession, AgentSessionConfig, SessionCommandAction,
    SessionOrigin,
};
use pir::ai::auth::ApiKeyAuth;
use pir::ai::event_stream::AssistantMessageEventStream;
use pir::ai::provider::{Provider, ProviderRegistry};
use pir::ai::providers::ScopedModel;
use pir::ai::types::{
    AssistantMessage, Context, Model, ModelCost, ModelCostRates, StopReason, StreamOptions,
    ThinkingLevel, Usage,
};
use pir::ai::util::is_context_overflow;
use pir::ai::virtual_::{PhysicalModelRef, VirtualModelRegistration};
use pir::compaction::CompactionConfig;
use pir::config::settings::{CompactionModelOverride, CompactionSettings, Settings as PiSettings};
use pir::session_manager::SessionManager;

/// The command-action queue is process-global: only one test may hold a
/// record+claim window at a time.
static QUEUE_WINDOW: StdMutex<()> = StdMutex::new(());

/// Per-test temp directory removed at the end of the test body.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "pir-prompt-path-fixes-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fake_model() -> Model {
    Model {
        id: "fake-model".into(),
        name: "Fake model".into(),
        api: "fake-api".into(),
        provider: "fake".into(),
        base_url: "http://localhost".into(),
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

/// An in-memory session scoped to `cwd` (no provider is ever called).
fn session_with_storage(cwd: &Path, model: Model) -> Arc<AgentSession> {
    let storage = SessionManager::in_memory(&cwd.to_string_lossy(), None).unwrap();
    Arc::new(AgentSession::new(AgentSessionConfig {
        performance: Default::default(),
        provider_registry: Arc::new(ProviderRegistry::default()),
        model,
        api_key: None,
        thinking: ThinkingLevel::Off,
        tools: ToolRegistry::new(),
        session: Some(storage),
        compaction: None,
        max_turns: 4,
        system_prompt: Some("base prompt".into()),
        cwd: Some(cwd.to_path_buf()),
        event_stream: None,
        extensions: None,
        tool_selection: None,
        phone_child: None,
    }))
}

/// A stop assistant message with the given input usage (silently overflowed
/// per the z.ai shape when the window is exceeded).
fn stop_assistant(input_tokens: u64) -> AssistantMessage {
    AssistantMessage {
        api: "fake".into(),
        provider: "fake".into(),
        model: "fake-model".into(),
        stop_reason: StopReason::Stop,
        usage: Usage {
            input: input_tokens,
            ..Usage::default()
        },
        ..AssistantMessage::default()
    }
}

// ---------------------------------------------------------------------------
// P1-1: command-context actions are origin-scoped
// ---------------------------------------------------------------------------

/// A print host must claim only the actions stamped `Print`; actions stamped
/// with another host's identity stay queued for their owner (before the fix
/// the queue was anonymous, so print drained and applied other hosts'
/// leftover actions while AgentSession hosts had zero consumers).
#[test]
fn print_host_never_claims_other_hosts_actions() {
    let _window = QUEUE_WINDOW
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Defensive cleanup: a panicked sibling must not poison this window.
    let _ = take_session_command_actions();

    let print_origin = SessionOrigin::Print;
    let other_origin = SessionOrigin::AgentSession {
        session_id: Some("sess-b".into()),
    };
    record_session_command_action(
        print_origin.clone(),
        SessionCommandAction::NewSession {
            parent_session: None,
            setup: None,
            with_session: None,
        },
    )
    .expect("record command action");
    record_session_command_action(
        other_origin,
        SessionCommandAction::Fork {
            entry_id: None,
            position: None,
            with_session: None,
        },
    )
    .expect("record command action");
    record_session_command_action(
        SessionOrigin::AgentSession {
            session_id: Some("sess-a".into()),
        },
        SessionCommandAction::Reload,
    )
    .expect("record command action");

    let claimed = take_session_command_actions_for(&print_origin);
    assert_eq!(
        claimed.len(),
        1,
        "print claims exactly its own action, got {claimed:?}"
    );
    assert!(matches!(
        claimed[0].action,
        SessionCommandAction::NewSession { .. }
    ));

    // The other hosts' actions are NOT in print's claim and NOT dropped:
    // each owner still finds its own.
    let a_claim = take_session_command_actions_for(&SessionOrigin::AgentSession {
        session_id: Some("sess-a".into()),
    });
    assert_eq!(a_claim.len(), 1);
    assert!(matches!(a_claim[0].action, SessionCommandAction::Reload));

    let remaining = take_session_command_actions();
    assert_eq!(
        remaining.len(),
        1,
        "sess-b's action must stay queued for its owner"
    );
    assert!(matches!(remaining[0], SessionCommandAction::Fork { .. }));
}

/// An `AgentSession` host claims (and applies) only the actions stamped with
/// its own session id; a foreign action stays queued untouched.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the queue lock must span the runtime awaits
async fn agent_session_applies_only_its_own_actions() {
    let _window = QUEUE_WINDOW
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = take_session_command_actions();

    let temp = TempDir::new("apply-filter");
    let agent = session_with_storage(&temp.0, fake_model());

    // A foreign session's action: not claimed, not dropped.
    record_session_command_action(
        SessionOrigin::AgentSession {
            session_id: Some("some-other-session".into()),
        },
        SessionCommandAction::Reload,
    )
    .expect("record command action");
    let outcomes = agent.apply_session_command_actions().await;
    assert!(
        outcomes.is_empty(),
        "an AgentSession host must not claim another session's actions, got {outcomes:?}"
    );
    assert_eq!(
        take_session_command_actions().len(),
        1,
        "the foreign action must stay queued for its owner"
    );

    // This session's own action IS claimed and applied. The session has no
    // extension/plugin surface, so `ctx.reload` is a successful no-op
    // (nothing to reload) — the Ok is the observable proof that the action
    // ran through the host's reload seam.
    record_session_command_action(
        SessionOrigin::AgentSession {
            session_id: agent.session_id(),
        },
        SessionCommandAction::Reload,
    )
    .expect("record command action");
    let outcomes = agent.apply_session_command_actions().await;
    assert_eq!(outcomes.len(), 1, "the host claims its own action");
    assert!(
        outcomes[0].1.is_ok(),
        "reload is applied through AgentSession::reload (a session with no \
         extension/plugin surface has nothing to reload), got {:?}",
        outcomes[0]
    );
    assert!(take_session_command_actions().is_empty(), "queue drained");
}

// ---------------------------------------------------------------------------
// P1-3: ctx.scopedModels serializes the live scope
// ---------------------------------------------------------------------------

#[test]
fn scoped_models_snapshot_serializes_the_live_scope() {
    // Empty scope → empty array (an unset scope removes the restriction).
    let empty = serialize_scoped_models(&[]);
    assert!(empty.as_array().unwrap().is_empty());

    let scoped = serialize_scoped_models(&[ScopedModel {
        model: fake_model(),
        thinking_level: Some(ThinkingLevel::Off),
    }]);
    let entries = scoped.as_array().expect("scoped snapshot is an array");
    assert_eq!(entries.len(), 1, "the set scope must be non-empty");
    assert_eq!(entries[0]["model"]["id"], "fake-model");
    assert_eq!(entries[0]["model"]["provider"], "fake");
    assert_eq!(entries[0]["thinkingLevel"], "off");

    // An unset thinking level is omitted (upstream `thinkingLevel?`), never
    // a misleading null that would shadow a real level.
    let bare = serialize_scoped_models(&[ScopedModel {
        model: fake_model(),
        thinking_level: None,
    }]);
    assert!(bare[0].get("thinkingLevel").is_none());
    assert_eq!(bare[0]["model"]["id"], "fake-model");
}

// ---------------------------------------------------------------------------
// P2-1: overflow trigger reads the THRESHOLD model
// ---------------------------------------------------------------------------

/// Static provider donating one physical model to the registry (never
/// streamed in these tests).
struct StaticProvider {
    id: &'static str,
    model: Model,
}

impl Provider for StaticProvider {
    fn id(&self) -> &str {
        self.id
    }

    fn name(&self) -> &str {
        self.id
    }

    fn get_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }

    fn stream(
        &self,
        _model: &Model,
        _context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageEventStream {
        let output = AssistantMessageEventStream::new();
        output.end(None);
        output
    }

    fn api_key_auth(&self) -> Vec<ApiKeyAuth> {
        Vec::new()
    }
}

/// Under a virtual selection the threshold model is the ROUTED physical model
/// (window 4096), not the raw virtual entry (window 0): a window-0 threshold
/// would classify every non-empty assistant message as an overflow and fire
/// the durable compact-retry / skip persistence on every prompt.
#[test]
fn threshold_model_resolves_routed_physical_window() {
    let mut registry = ProviderRegistry::default();
    registry.set_provider(Arc::new(StaticProvider {
        id: "fake",
        model: fake_model(),
    }));
    let registration = VirtualModelRegistration {
        id: "v-model".into(),
        provider: "fake".into(),
        name: None,
        physical: PhysicalModelRef {
            provider: "fake".into(),
            id: "fake-model".into(),
        },
        reasoning: None,
        system_prompt: None,
        model_override: None,
        source: "test".into(),
    };
    registry
        .register_virtual_model(registration.clone())
        .unwrap();

    let temp = TempDir::new("threshold");
    let storage = SessionManager::in_memory(&temp.0.to_string_lossy(), None).unwrap();
    let agent = Arc::new(AgentSession::new(AgentSessionConfig {
        performance: Default::default(),
        provider_registry: Arc::new(registry),
        // The raw virtual entry as the session's current model: the catalog
        // fallback without a resolved physical carries window 0.
        model: registration.catalog_model(None),
        api_key: None,
        thinking: ThinkingLevel::Off,
        tools: ToolRegistry::new(),
        session: Some(storage),
        compaction: None,
        max_turns: 4,
        system_prompt: None,
        cwd: Some(temp.0.clone()),
        event_stream: None,
        extensions: None,
        tool_selection: None,
        phone_child: None,
    }));

    let raw = agent.model();
    assert_eq!(
        raw.context_window, 0,
        "the raw virtual entry's window is 0 (the pathological input)"
    );
    let resolved = agent.threshold_model_for(&raw);
    assert_eq!(
        resolved.context_window, 4096,
        "the threshold model must carry the routed physical window"
    );
    assert_eq!(
        resolved.max_tokens, 256,
        "the threshold model must carry the routed physical output cap"
    );

    // A physical selection resolves to itself.
    let physical = fake_model();
    let unchanged = agent.threshold_model_for(&physical);
    assert_eq!(unchanged, physical);

    // The pathology: with the RAW model's window 0 every non-empty response
    // is misclassified as an overflow (the pre-fix trigger fired the durable
    // compact-retry and skipped persistence on every prompt); with the
    // threshold model's window the same response is a normal stop.
    let assistant = stop_assistant(100);
    assert!(
        is_context_overflow(&assistant, Some(0)),
        "window 0 misfires the overflow predicate (the bug's mechanism)"
    );
    assert!(
        !is_context_overflow(&assistant, Some(4096)),
        "the routed physical window classifies the same response correctly"
    );
}

// ---------------------------------------------------------------------------
// P2-4: the warm replay carries THIS run's system prompt
// ---------------------------------------------------------------------------

#[tokio::test]
async fn warm_context_snapshot_uses_the_run_system_prompt() {
    let temp = TempDir::new("warm-prefix");
    let agent = session_with_storage(&temp.0, fake_model());

    // `before_agent_start` overrode the system prompt for the settled run:
    // the warm replay must carry the OVERRIDDEN prompt — warming with the
    // base prompt would replay a different prefix and miss the cache.
    let snapshot = agent.warm_context_snapshot(Some("run prompt".into())).await;
    assert_eq!(
        snapshot.system_prompt.as_deref(),
        Some("run prompt"),
        "the warm prefix must be this run's system prompt, not the base one"
    );

    // Runs without an override warm with `None` exactly like they ran.
    let snapshot = agent.warm_context_snapshot(None).await;
    assert_eq!(snapshot.system_prompt, None);
}

// ---------------------------------------------------------------------------
// `--system-prompt` / `--append-system-prompt` resolution (upstream
// `resolvePromptInput`, resource-loader.ts:167-182)
// ---------------------------------------------------------------------------

#[test]
fn prompt_inputs_resolve_files_and_keep_literals() {
    let dir = std::env::temp_dir().join(format!("pir-print-prompt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("prompt.md");
    std::fs::write(&file, "\u{feff}You are a test.").unwrap();

    let file_arg = file.to_string_lossy().to_string();
    assert_eq!(
        pir::coding_agent::print::resolve_prompt_input(&file_arg),
        "You are a test."
    );
    assert_eq!(
        pir::coding_agent::print::resolve_text_or_file(&file_arg).unwrap(),
        "You are a test."
    );

    let literal = "plain text prompt";
    assert_eq!(
        pir::coding_agent::print::resolve_prompt_input(literal),
        literal
    );
    assert_eq!(
        pir::coding_agent::print::resolve_text_or_file(literal).unwrap(),
        literal
    );

    // An existing path that cannot be read (a directory): the file branch
    // is attempted, fails, and the literal value still stands.
    let dir_arg = dir.to_string_lossy().to_string();
    assert_eq!(
        pir::coding_agent::print::resolve_prompt_input(&dir_arg),
        dir_arg
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Serializes tests that mutate `PIR_SYSTEM_PROMPT_FILE` (process-wide).
static PROMPT_FILE_ENV_LOCK: StdMutex<()> = StdMutex::new(());

/// The one prompt-override resolver every host shares
/// (`coding_agent::overrides::resolve_prompt_overrides`): CLI override wins,
/// then `PIR_SYSTEM_PROMPT_FILE`, then a discovered `SYSTEM.md` (project copy
/// trust-gated); an explicit append list replaces the discovered
/// `APPEND_SYSTEM.md` (upstream resource-loader.ts:695-706).
#[test]
fn prompt_overrides_resolve_one_precedence_chain_for_every_host() {
    fn setup(name: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let root =
            std::env::temp_dir().join(format!("pir-prompt-chain-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cwd = root.join("proj");
        let agent_dir = root.join("agent");
        std::fs::create_dir_all(cwd.join(".pi")).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(cwd.join(".pi").join("SYSTEM.md"), "PROJECT SYSTEM").unwrap();
        std::fs::write(cwd.join(".pi").join("APPEND_SYSTEM.md"), "PROJECT APPEND").unwrap();
        std::fs::write(agent_dir.join("SYSTEM.md"), "GLOBAL SYSTEM").unwrap();
        std::fs::write(agent_dir.join("APPEND_SYSTEM.md"), "GLOBAL APPEND").unwrap();
        let env_file = root.join("env-system.md");
        std::fs::write(&env_file, "\u{feff}ENV SYSTEM").unwrap();
        (root, cwd, agent_dir)
    }

    let _guard = PROMPT_FILE_ENV_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let previous = std::env::var_os("PIR_SYSTEM_PROMPT_FILE");

    // 1. CLI `--system-prompt` wins; append discovery still fills an empty
    //    list.
    let (root, cwd, agent_dir) = setup("cli-wins");
    std::env::set_var("PIR_SYSTEM_PROMPT_FILE", root.join("env-system.md"));
    let resolved = pir::coding_agent::overrides::resolve_prompt_overrides(
        &cwd,
        &agent_dir,
        true,
        Some("CLI SYSTEM".to_owned()),
        Vec::new(),
    )
    .unwrap();
    assert_eq!(resolved.preamble.as_deref(), Some("CLI SYSTEM"));
    assert_eq!(resolved.append, vec!["PROJECT APPEND".to_owned()]);

    // 2. No CLI override: the env file wins over discovery (read verbatim,
    //    the same as the previous per-host `read_to_string` chain).
    let resolved = pir::coding_agent::overrides::resolve_prompt_overrides(
        &cwd,
        &agent_dir,
        true,
        None,
        Vec::new(),
    )
    .unwrap();
    assert_eq!(resolved.preamble.as_deref(), Some("\u{feff}ENV SYSTEM"));

    // 3. No env file: discovered SYSTEM.md; explicit append replaces discovery.
    std::env::remove_var("PIR_SYSTEM_PROMPT_FILE");
    let resolved = pir::coding_agent::overrides::resolve_prompt_overrides(
        &cwd,
        &agent_dir,
        true,
        None,
        vec!["CLI APPEND".to_owned()],
    )
    .unwrap();
    assert_eq!(resolved.preamble.as_deref(), Some("PROJECT SYSTEM"));
    assert_eq!(resolved.append, vec!["CLI APPEND".to_owned()]);

    // 4. Untrusted project: only the global agent-dir copy is discovered.
    let resolved = pir::coding_agent::overrides::resolve_prompt_overrides(
        &cwd,
        &agent_dir,
        false,
        None,
        Vec::new(),
    )
    .unwrap();
    assert_eq!(resolved.preamble.as_deref(), Some("GLOBAL SYSTEM"));
    assert_eq!(resolved.append, vec!["GLOBAL APPEND".to_owned()]);

    match previous {
        Some(value) => std::env::set_var("PIR_SYSTEM_PROMPT_FILE", value),
        None => std::env::remove_var("PIR_SYSTEM_PROMPT_FILE"),
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// One `${VAR}` / `$VAR` interpolation implementation for session provider
/// sync and the print host (`crate::util::interpolate_env_vars`).
#[test]
fn env_var_interpolation_expands_set_names_and_keeps_literals() {
    std::env::set_var("PIR_TEST_INTERP_KEY", "sk-abc");
    assert_eq!(
        pir::util::interpolate_env_vars("Bearer ${PIR_TEST_INTERP_KEY}"),
        "Bearer sk-abc"
    );
    assert_eq!(
        pir::util::interpolate_env_vars("$PIR_TEST_INTERP_KEY-suffix"),
        "sk-abc-suffix"
    );
    // Unset expands to empty; a bare `$` stays literal.
    assert_eq!(
        pir::util::interpolate_env_vars("${PIR_TEST_INTERP_UNSET}"),
        ""
    );
    assert_eq!(pir::util::interpolate_env_vars("a $ b"), "a $ b");
    assert_eq!(pir::util::interpolate_env_vars("plain"), "plain");
    std::env::remove_var("PIR_TEST_INTERP_KEY");
}

/// PIR-BIN-175: switching models must re-resolve the per-model compaction
/// override from the host settings, so the newly selected model's
/// `reserveTokens`/`keepRecentTokens` take effect (upstream
/// `getCompactionSettings(this.model)` at check time).
#[tokio::test]
async fn set_model_refreshes_per_model_compaction_override() {
    let dir = TempDir::new("compaction-model-override");
    let mut settings = PiSettings::default();
    let mut overrides = std::collections::BTreeMap::new();
    overrides.insert(
        "p/a".to_string(),
        CompactionModelOverride {
            reserve_tokens: Some(111),
            keep_recent_tokens: Some(222),
        },
    );
    overrides.insert(
        "p/b".to_string(),
        CompactionModelOverride {
            reserve_tokens: Some(333),
            keep_recent_tokens: Some(444),
        },
    );
    settings.compaction = Some(CompactionSettings {
        enabled: Some(true),
        model_overrides: Some(overrides),
        ..Default::default()
    });

    let mut model_a = fake_model();
    model_a.provider = "p".into();
    model_a.id = "a".into();
    let storage = SessionManager::in_memory(&dir.0.to_string_lossy(), None).unwrap();
    let session = AgentSession::new(AgentSessionConfig {
        performance: Default::default(),
        provider_registry: Arc::new(ProviderRegistry::default()),
        model: model_a.clone(),
        api_key: None,
        thinking: ThinkingLevel::Off,
        tools: ToolRegistry::new(),
        session: Some(storage),
        compaction: Some(CompactionConfig {
            enabled: true,
            reserve_tokens: 111,
            keep_recent_tokens: 222,
        }),
        max_turns: 4,
        system_prompt: None,
        cwd: Some(dir.0.clone()),
        event_stream: None,
        extensions: None,
        tool_selection: None,
        phone_child: None,
    });
    session.set_compaction_settings(settings);

    let config_a = session
        .compaction_config()
        .expect("compaction enabled on A");
    assert_eq!(config_a.reserve_tokens, 111);
    assert_eq!(config_a.keep_recent_tokens, 222);

    let mut model_b = model_a.clone();
    model_b.id = "b".into();
    session.set_model(model_b).await.expect("set model B");
    let config_b = session
        .compaction_config()
        .expect("compaction enabled on B");
    assert_eq!(
        config_b.reserve_tokens, 333,
        "B's override must apply after the model switch: {config_b:?}"
    );
    assert_eq!(config_b.keep_recent_tokens, 444);
}
