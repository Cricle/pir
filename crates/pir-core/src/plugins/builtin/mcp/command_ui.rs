use super::*;

/// The servers `/mcp` acts on, built from ONE status snapshot (the same call
/// [`McpPlugin::status`] makes, so the command and the plugin's status surface
/// cannot drift). `states` is the manager's connection-state map; its keys are
/// exactly the live connection objects.
pub(crate) async fn command_servers(
    manager: &McpManager,
    state: &McpSessionState,
) -> Vec<CommandServer> {
    let mut snapshot = manager
        .status_snapshot(|server| state.builtin_tools_for(server))
        .await;
    state.enrich(&mut snapshot);
    let states = manager.connection_states().await;
    snapshot
        .servers
        .into_iter()
        .map(|status| CommandServer {
            has_connection: states.contains_key(&status.name),
            status,
        })
        .collect()
}
