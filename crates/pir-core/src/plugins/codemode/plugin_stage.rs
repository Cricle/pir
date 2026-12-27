use super::*;

/// The settings scope a [`CodemodePlugin`] was constructed with: the agent dir
/// whose `settings.json` holds the `codemode` block, the project directory
/// whose trust state gates the project scope, and the two process-environment
/// overrides a caller may pin instead of reading them.
///
/// Everything the ambient loaders read from the environment is here as a
/// value, so a plugin built from an explicit scope (and its `/reload`) touches
/// no process-level state.
#[derive(Debug, Clone)]
pub struct CodemodeScope {
    /// The agent dir (`<agent_dir>/settings.json`).
    pub agent_dir: std::path::PathBuf,
    /// The session's working directory.
    pub cwd: std::path::PathBuf,
    /// The `PIR_TRUST_PROJECT` operator override (`None` = not set to `1`).
    pub operator_override: Option<bool>,
    /// The `PIR_CODEMODE_MEMORY_MB` override, in its parsed form
    /// ([`sandbox_memory_env_override`] shape: outer `None` = unset/invalid).
    pub sandbox_memory_override: Option<Option<usize>>,
}

impl CodemodeScope {
    /// A scope for a caller that owns both directories and has no environment
    /// override to declare: no project-trust override, no heap-cap override.
    pub fn new(
        agent_dir: impl Into<std::path::PathBuf>,
        cwd: impl Into<std::path::PathBuf>,
    ) -> Self {
        Self {
            agent_dir: agent_dir.into(),
            cwd: cwd.into(),
            operator_override: None,
            sandbox_memory_override: None,
        }
    }
}

/// The `codemode` builtin plugin: registers the [`CodemodeTool`] on the
/// unified plugin registry (upstream `createCodemodeExtension()`).
pub struct CodemodePlugin {
    pub(super) info: PluginInfo,
    /// The settings snapshot shared with the registered tools. `register`
    /// reads it and hands a copy to [`CodemodeTool`], whose executions never
    /// touch disk; the reload hook replaces the value.
    pub(super) config: std::sync::RwLock<CodemodeConfig>,
    /// `with_config` pins the config: `/reload` keeps it instead of re-reading
    /// settings (the embedder owns the settings lifecycle). The extension
    /// route's process-wide cache is still refreshed.
    pub(super) pinned: bool,
    /// Explicit settings scope `(agent_dir, cwd)` for a host that owns its
    /// directories. `None` = the ambient scope (the process environment's agent
    /// dir and working directory), which is what the CLI factory uses.
    /// `/reload` re-reads through whichever scope was chosen at construction.
    pub(super) scope: Option<CodemodeScope>,
    /// Activation signal shared with every [`CodemodeTool`] this plugin
    /// registers: set when a loadout declares the tool (see the tool's field
    /// docs), so an inactive codemode refuses a direct call.
    pub(super) active: Arc<std::sync::atomic::AtomicBool>,
}

impl CodemodePlugin {
    pub(super) fn builtin_info() -> PluginInfo {
        crate::plugins::builtin::builtin_plugin_info(pir_builtin_codemode::CODEMODE_TOOL_NAME)
    }

    /// The builtin factory path. The factory has no session cwd (sessions are
    /// built after the plugin plan is assembled), so the settings are resolved
    /// ONCE from the PROCESS working directory here; the CLI assembles
    /// sessions from that cwd. `/reload` re-reads them.
    pub(super) fn new() -> Self {
        Self::from_scope(None)
    }

    /// [`CodemodePlugin::new`] against an EXPLICIT settings scope: the plugin
    /// reads `<agent_dir>/settings.json` and trusts `cwd` only as an argument,
    /// so an embedder (or a test) that owns both directories shares no state
    /// with any other agent. `/reload` re-reads the same scope.
    pub fn new_in(
        agent_dir: impl Into<std::path::PathBuf>,
        cwd: impl Into<std::path::PathBuf>,
    ) -> Self {
        Self::with_scope(CodemodeScope::new(agent_dir, cwd))
    }

    /// [`CodemodePlugin::new_in`] with every scope input spelled out.
    pub fn with_scope(scope: CodemodeScope) -> Self {
        Self::from_scope(Some(scope))
    }

    pub(super) fn from_scope(scope: Option<CodemodeScope>) -> Self {
        Self {
            info: Self::builtin_info(),
            config: std::sync::RwLock::new(Self::load_scope(&scope)),
            pinned: false,
            scope,
            active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Resolve the config for `scope` (ambient when `None`). The single read
    /// point shared by construction and `/reload`, so both stay identical.
    pub(super) fn load_scope(scope: &Option<CodemodeScope>) -> CodemodeConfig {
        match scope {
            Some(scope) => counted_load_codemode_config_scope(scope),
            None => counted_load_codemode_config(&process_cwd()),
        }
    }

    /// Build the plugin from already-resolved settings (upstream `readMode`):
    /// `codemode.mode` then controls the loadout presentation through
    /// [`CodemodeTool::prepare_loadout`]. No settings IO happens at
    /// construction, and `/reload` keeps this explicit config (only the
    /// extension route's process-wide cache is refreshed).
    pub fn with_config(config: CodemodeConfig) -> Self {
        Self {
            info: Self::builtin_info(),
            config: std::sync::RwLock::new(config),
            pinned: true,
            scope: None,
            active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub(super) fn current_config(&self) -> CodemodeConfig {
        *self
            .config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl AgentPlugin for CodemodePlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        ctx.register_tool(Arc::new(CodemodeTool::registered(
            self.current_config(),
            Arc::clone(&self.active),
        )));
        // The `models` namespace bridges: codemode-exposure tools (callable
        // from scripts, never declared to the model) resolving the sandbox's
        // models.generateImages()/models.classify() calls against the
        // embedded catalog (upstream createModelGlobals).
        for bridge in models_bridge::ModelBridgeTool::pair() {
            ctx.register_tool(Arc::new(bridge));
        }
        Ok(())
    }

    /// `/reload` parity: re-read the codemode settings so a changed
    /// `codemode.mode`/`inlineBudget`/`sandboxMemoryMb` applies without a
    /// restart. An explicit [`CodemodePlugin::with_config`] snapshot is kept;
    /// the extension sandbox route's process-wide cache is refreshed either
    /// way.
    fn on_reload(&self) -> crate::plugins::plugin::PluginFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            // The extension route's cache is keyed by agent dir, so publishing
            // here can only ever replace THIS agent's entry. An explicit scope
            // publishes under its own dir and its own overrides; the ambient
            // form under the process environment's.
            match &self.scope {
                Some(scope) => {
                    if self.pinned {
                        let _ = reload_cached_codemode_config_for(scope);
                    } else {
                        let config = Self::load_scope(&self.scope);
                        *self
                            .config
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
                        store_cached_codemode_config_in(&scope.agent_dir, config);
                    }
                }
                None => {
                    if self.pinned {
                        let _ = reload_cached_codemode_config();
                    } else {
                        let config = Self::load_scope(&self.scope);
                        *self
                            .config
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
                        store_cached_codemode_config(config);
                    }
                }
            }
            Ok(())
        })
    }
}

/// Factory for [`crate::plugins::builtin::BUILTIN_EXTENSION_FACTORIES`].
pub fn new_codemode_plugin() -> Arc<dyn AgentPlugin> {
    Arc::new(CodemodePlugin::new())
}

/// [`new_codemode_plugin`] around an EXPLICIT settings scope (see
/// [`CodemodePlugin::new_in`]): the builtin with all of its production
/// registration behavior, but reading `<agent_dir>/settings.json` instead of
/// the process environment's agent dir. Embedders and tests that own both
/// directories construct the builtin through here.
pub fn new_codemode_plugin_in(
    agent_dir: impl Into<std::path::PathBuf>,
    cwd: impl Into<std::path::PathBuf>,
) -> Arc<dyn AgentPlugin> {
    Arc::new(CodemodePlugin::new_in(agent_dir, cwd))
}

/// [`new_codemode_plugin`] around a fully explicit [`CodemodeScope`]: the
/// builtin with all of its production registration behavior, reading only the
/// directories and overrides the caller supplied.
pub fn new_codemode_plugin_with_scope(scope: CodemodeScope) -> Arc<dyn AgentPlugin> {
    Arc::new(CodemodePlugin::with_scope(scope))
}
