use super::*;

/// Factory for [`super::BUILTIN_EXTENSION_FACTORIES`].
pub fn new_mode_plugin() -> Arc<dyn AgentPlugin> {
    Arc::new(ModePlugin::new())
}
