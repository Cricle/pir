use super::*;

/// Codemode settings resolved from the merged settings snapshot (upstream
/// `getSettings().codemode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodemodeConfig {
    /// Upstream `codemode.mode`: `"only"` leaves out the declarations of
    /// active direct tools (upstream `prepareCodemodeLoadout`
    /// `hiddenDeclarations`), wired through [`CodemodeTool::prepare_loadout`]
    /// while codemode is active.
    pub mode: crate::config::settings::CodemodeMode,
    pub inline_budget: u32,
    /// QuickJS heap cap of one script execution, in bytes (`None` = no cap).
    /// From `codemode.sandboxMemoryMb` (default 128 MiB), overridable by
    /// `PIR_CODEMODE_MEMORY_MB`.
    pub sandbox_memory_bytes: Option<usize>,
}

impl Default for CodemodeConfig {
    fn default() -> Self {
        Self {
            mode: crate::config::settings::CodemodeMode::On,
            inline_budget: DEFAULT_INLINE_BUDGET,
            sandbox_memory_bytes: Some(default_sandbox_memory_bytes()),
        }
    }
}

/// Extract the codemode settings from a loaded settings snapshot (upstream
/// `readMode`/`readInlineBudget`). Pure — the settings-wiring seam (the
/// environment override is applied by [`load_codemode_config`]).
pub fn codemode_config_from(manager: &crate::config::settings::SettingsManager) -> CodemodeConfig {
    let codemode = manager.settings.codemode.clone().unwrap_or_default();
    CodemodeConfig {
        mode: codemode
            .mode
            .unwrap_or(crate::config::settings::CodemodeMode::On),
        inline_budget: codemode.inline_budget.unwrap_or(DEFAULT_INLINE_BUDGET),
        sandbox_memory_bytes: sandbox_memory_bytes_from_setting(codemode.sandbox_memory_mb),
    }
}

/// Read the `codemode` settings from disk (merged global + trusted project
/// scope), the same public [`crate::config::settings::SettingsManager`] the
/// hosts use. Disk IO is two bounded settings.json reads, matching how the
/// session facade pushes settings to the extension runtime.
///
/// Callers that execute more than once should read the config through the
/// plugin (`CodemodePlugin::new` resolves it once, `/reload` refreshes it) or
/// through [`cached_codemode_config`]; this raw loader is the uncached face.
pub fn load_codemode_config(cwd: &std::path::Path) -> CodemodeConfig {
    load_codemode_config_in(&crate::coding_agent::context::agent_dir(), cwd)
}

/// [`load_codemode_config`] with an EXPLICIT agent directory, for a host whose
/// settings scope is not the process environment's (an SDK agent built around
/// `.agent_dir(..)`).
///
/// Both faces share this one implementation, so the env override, the
/// diagnostic routing and the settings-scope shape can never diverge between
/// the CLI and an embedded agent. The `PIR_TRUST_PROJECT` override is still read
/// from the process environment here; the fully explicit form is
/// [`load_codemode_config_in_with`].
pub fn load_codemode_config_in(
    agent_dir: &std::path::Path,
    cwd: &std::path::Path,
) -> CodemodeConfig {
    load_codemode_config_in_with(
        agent_dir,
        cwd,
        crate::extensions::project_trust::env_override_decision(),
    )
}

/// [`load_codemode_config_in`] with the `PIR_TRUST_PROJECT` operator override
/// supplied by the caller. `None` means "no operator override", exactly the
/// value [`crate::extensions::project_trust::env_override_decision`] returns
/// when the variable is unset or spelled differently from the documented `1`.
pub fn load_codemode_config_in_with(
    agent_dir: &std::path::Path,
    cwd: &std::path::Path,
    operator_override: Option<bool>,
) -> CodemodeConfig {
    load_codemode_config_scoped(
        agent_dir,
        cwd,
        operator_override,
        sandbox_memory_env_override(),
    )
}

/// The FULLY explicit form: agent dir, project dir, the trust override and the
/// sandbox-memory override are all arguments, so this load reads no
/// process-level state at all. A host or test that owns its directories calls
/// this instead of any ambient form.
pub fn load_codemode_config_in_full(scope: &CodemodeScope) -> CodemodeConfig {
    load_codemode_config_scoped(
        &scope.agent_dir,
        &scope.cwd,
        scope.operator_override,
        scope.sandbox_memory_override,
    )
}

/// The one implementation every face funnels through: the settings scope, the
/// trust flag and the heap cap can never diverge between the CLI, an SDK agent
/// and an explicit test scope.
pub(in crate::plugins::codemode) fn load_codemode_config_scoped(
    agent_dir: &std::path::Path,
    cwd: &std::path::Path,
    operator_override: Option<bool>,
    sandbox_memory_override: Option<Option<usize>>,
) -> CodemodeConfig {
    let trusted = operator_override == Some(true);
    let mut manager =
        crate::config::settings::SettingsManager::load(agent_dir, &cwd.join(".pi"), cwd, trusted);
    // Log-only: the host's startup printer already reported each distinct
    // settings load failure once (`Warning: …`); this loader's copy must not
    // duplicate it on stderr (see `crate::logging`).
    for error in manager.drain_errors() {
        crate::ext_diag_debug!(
            "[codemode] settings {}: {}",
            error.scope_name(),
            error.message
        );
    }
    let mut config = codemode_config_from(&manager);
    if let Some(override_bytes) = sandbox_memory_override {
        config.sandbox_memory_bytes = override_bytes;
    }
    config
}

/// Number of settings loads the codemode caching paths performed
/// (plugin construction/reload plus the extension-route cache). Test seam:
/// proving a session's script executions do no settings IO is a count
/// comparison, not a timing assertion.
///
/// This is PROCESS-WIDE: another suite in the same binary that builds any
/// codemode plugin (every `AgentSession` registers the default builtin) moves
/// it. Assertions that must pin the count use [`watch_settings_loads`].
pub fn settings_load_count() -> u64 {
    SETTINGS_LOAD_COUNT.load(std::sync::atomic::Ordering::SeqCst)
}

pub(in crate::plugins::codemode) static SETTINGS_LOAD_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// A settings-load count scoped to ONE agent dir.
///
/// The attributable counterpart to [`settings_load_count`], for assertions that
/// a load did NOT happen. The settings scope is the agent dir
/// ([`load_codemode_config_in`] reads `<agent_dir>/settings.json`), so a test
/// that pins its own agent dir counts only its own loads and cannot be moved by
/// a sibling suite constructing a session elsewhere. Deregisters on drop.
#[doc(hidden)]
pub struct SettingsLoadWatch {
    pub(in crate::plugins::codemode) agent_dir: std::path::PathBuf,
    pub(in crate::plugins::codemode) count: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl SettingsLoadWatch {
    /// How many settings loads this watch's agent dir has seen since the watch
    /// was created.
    #[doc(hidden)]
    pub fn count(&self) -> u64 {
        self.count.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for SettingsLoadWatch {
    fn drop(&mut self) {
        if let Some(watches) = try_settings_load_watches() {
            let mut watches = watches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for key in settings_load_watch_keys(&self.agent_dir) {
                watches.remove(&key);
            }
        }
    }
}

/// Count settings loads for `agent_dir` — see [`SettingsLoadWatch`].
#[doc(hidden)]
pub fn watch_settings_loads(agent_dir: &std::path::Path) -> SettingsLoadWatch {
    let count = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    {
        let mut watches = settings_load_watches()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for key in settings_load_watch_keys(agent_dir) {
            watches.insert(key, std::sync::Arc::clone(&count));
        }
    }
    SettingsLoadWatch {
        agent_dir: agent_dir.to_path_buf(),
        count,
    }
}

/// The agent dir as given plus its canonical spelling: a caller may resolve the
/// directory before the settings read (canonicalization is not guaranteed to be
/// identity on Windows). Registering both keeps the match exact.
pub(in crate::plugins::codemode) fn settings_load_watch_keys(
    agent_dir: &std::path::Path,
) -> Vec<std::path::PathBuf> {
    let mut keys = vec![agent_dir.to_path_buf()];
    if let Ok(resolved) = std::fs::canonicalize(agent_dir) {
        if resolved != keys[0] {
            keys.push(resolved);
        }
    }
    keys
}

/// The watch registry, created on first use by [`watch_settings_loads`].
pub(in crate::plugins::codemode) fn settings_load_watches() -> &'static std::sync::Mutex<
    std::collections::HashMap<std::path::PathBuf, std::sync::Arc<std::sync::atomic::AtomicU64>>,
> {
    settings_load_watches_cell()
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// The registry WITHOUT creating it: `None` means no test asked for a watch, so
/// the production load path never allocates.
pub(in crate::plugins::codemode) fn try_settings_load_watches() -> Option<
    &'static std::sync::Mutex<
        std::collections::HashMap<std::path::PathBuf, std::sync::Arc<std::sync::atomic::AtomicU64>>,
    >,
> {
    settings_load_watches_cell().get()
}

pub(in crate::plugins::codemode) fn settings_load_watches_cell() -> &'static std::sync::OnceLock<
    std::sync::Mutex<
        std::collections::HashMap<std::path::PathBuf, std::sync::Arc<std::sync::atomic::AtomicU64>>,
    >,
> {
    static WATCHES: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<
                std::path::PathBuf,
                std::sync::Arc<std::sync::atomic::AtomicU64>,
            >,
        >,
    > = std::sync::OnceLock::new();
    &WATCHES
}

/// [`load_codemode_config`] with the test-visible load counter bumped. Every
/// caching path funnels through here so the count is exactly the number of
/// disk reads product code performed.
pub(in crate::plugins::codemode) fn counted_load_codemode_config(
    cwd: &std::path::Path,
) -> CodemodeConfig {
    counted_load_codemode_config_scope(&ambient_codemode_scope(cwd))
}

/// A scope whose agent dir is given but whose two overrides come from the
/// process environment (the shape the ambient loaders always had, with the
/// directory supplied instead of resolved).
pub(in crate::plugins::codemode) fn scope_at(
    agent_dir: &std::path::Path,
    cwd: &std::path::Path,
) -> CodemodeScope {
    CodemodeScope {
        agent_dir: agent_dir.to_path_buf(),
        cwd: cwd.to_path_buf(),
        operator_override: crate::extensions::project_trust::env_override_decision(),
        sandbox_memory_override: sandbox_memory_env_override(),
    }
}

/// The AMBIENT scope: the process environment's agent directory plus the two
/// environment overrides, i.e. exactly what the pre-explicit loaders read.
pub(in crate::plugins::codemode) fn ambient_codemode_scope(cwd: &std::path::Path) -> CodemodeScope {
    scope_at(&crate::coding_agent::context::agent_dir(), cwd)
}

/// [`counted_load_codemode_config`] against an EXPLICIT scope: the counter is
/// bumped for THAT agent dir and the load reads only the scope's values, so a
/// caller that owns its directories (an SDK agent, a test) neither reads nor
/// moves any process-level state, and a sibling suite's watch stays untouched.
pub(in crate::plugins::codemode) fn counted_load_codemode_config_scope(
    scope: &CodemodeScope,
) -> CodemodeConfig {
    SETTINGS_LOAD_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Some(watches) = try_settings_load_watches() {
        let watched = watches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&scope.agent_dir)
            .cloned();
        if let Some(count) = watched {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    load_codemode_config_in_full(scope)
}

/// The process working directory the builtin factory resolves settings
/// against (it has no session cwd at construction; the CLI's runtime assembly
/// runs in the session's cwd).
pub(in crate::plugins::codemode) fn process_cwd() -> std::path::PathBuf {
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

/// Config cache for the extension sandbox route ([`start_extension_run`]):
/// that route has no [`CodemodePlugin`] instance to carry a config, and it
/// must not re-read settings once per run.
///
/// Keyed by AGENT DIR: the one thing the extension route and a plugin
/// constructed around an explicit directory share is the settings scope, and a
/// single global slot would make every agent publish its config into every
/// other agent's route. An entry is inserted on first read for that directory
/// and replaced by its own `/reload`.
pub(in crate::plugins::codemode) fn extension_config_cache(
) -> &'static StdMutex<std::collections::HashMap<std::path::PathBuf, CodemodeConfig>> {
    static CONFIG: std::sync::OnceLock<
        StdMutex<std::collections::HashMap<std::path::PathBuf, CodemodeConfig>>,
    > = std::sync::OnceLock::new();
    CONFIG.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

/// The extension sandbox route's codemode config for the AMBIENT agent dir,
/// resolved from the process environment on first use and cached thereafter
/// (env override included). [`reload_cached_codemode_config`] replaces it,
/// which the codemode plugin's `/reload` hook does.
pub fn cached_codemode_config() -> CodemodeConfig {
    cached_codemode_config_in(&crate::coding_agent::context::agent_dir())
}

/// [`cached_codemode_config`] for an EXPLICIT agent directory: the extension
/// route of an embedder that owns its agent dir reads that directory's config,
/// never the process environment's.
///
/// The two operator overrides are still read from the environment here; the
/// fully explicit form is [`cached_codemode_config_for`].
pub fn cached_codemode_config_in(agent_dir: &std::path::Path) -> CodemodeConfig {
    cached_codemode_config_for(&scope_at(agent_dir, &process_cwd()))
}

/// [`cached_codemode_config_in`] with EVERY scope input supplied: the agent
/// dir, the project cwd and both operator overrides. Nothing process-level is
/// read, and the cache entry is this agent dir's own.
pub fn cached_codemode_config_for(scope: &CodemodeScope) -> CodemodeConfig {
    let mut cached = extension_config_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(config) = cached.get(&scope.agent_dir).copied() {
        return config;
    }
    let config = counted_load_codemode_config_scope(scope);
    cached.insert(scope.agent_dir.clone(), config);
    config
}

/// Replace the AMBIENT agent dir's extension-route config with a fresh settings
/// read (the `/reload` invalidation). Returns the new config.
pub fn reload_cached_codemode_config() -> CodemodeConfig {
    reload_cached_codemode_config_in(&crate::coding_agent::context::agent_dir())
}

/// [`reload_cached_codemode_config`] for an EXPLICIT agent directory (the two
/// operator overrides still come from the process environment).
pub fn reload_cached_codemode_config_in(agent_dir: &std::path::Path) -> CodemodeConfig {
    reload_cached_codemode_config_for(&scope_at(agent_dir, &process_cwd()))
}

/// [`reload_cached_codemode_config_in`] with every scope input supplied.
pub fn reload_cached_codemode_config_for(scope: &CodemodeScope) -> CodemodeConfig {
    let config = counted_load_codemode_config_scope(scope);
    store_cached_codemode_config_in(&scope.agent_dir, config);
    config
}

/// [`store_cached_codemode_config_in`]: publish an already-resolved config into
/// an agent dir's extension-route cache (the plugin's reload reuses its single
/// read instead of loading twice).
pub(in crate::plugins::codemode) fn store_cached_codemode_config_in(
    agent_dir: &std::path::Path,
    config: CodemodeConfig,
) {
    extension_config_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(agent_dir.to_path_buf(), config);
}

/// [`store_cached_codemode_config_in`] for the ambient agent directory.
pub(in crate::plugins::codemode) fn store_cached_codemode_config(config: CodemodeConfig) {
    store_cached_codemode_config_in(&crate::coding_agent::context::agent_dir(), config);
}
