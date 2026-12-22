use super::*;

/// The live [`ForemanSnapshot`](panel::ForemanSnapshot) the band and panel
/// render, read from the plugin the host bound.
///
/// A test seam: integration tests must assert the PRODUCTION path
/// (`subagents_progress` → `parse_worker_lines` → `usage_line_from`), not a
/// hand-built snapshot, or a field-name mismatch in the parser passes the
/// test. Returns `None` for a plugin that is not the mode builtin.
#[doc(hidden)]
pub fn foreman_snapshot_for_tests(plugin: &dyn AgentPlugin) -> Option<panel::ForemanSnapshot> {
    plugin
        .as_any()?
        .downcast_ref::<ModePlugin>()
        .map(|plugin| plugin.state.foreman_snapshot())
}
