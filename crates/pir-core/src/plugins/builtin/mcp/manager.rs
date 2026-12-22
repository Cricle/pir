use super::*;

/// The per-server Tools view (upstream `showTools`, index.ts:877-899): the
/// connected server's tools with their effective exposure. A tool whose
/// `toolExposure` differs from the server's base exposure is marked with it;
/// the base exposure stays in the server menu's `Exposure: …` row.
pub(crate) async fn show_server_tools(
    ui: &dyn crate::plugins::services::UiService,
    server: &CommandServer,
) -> Result<(), String> {
    use crate::plugins::services::{DialogOptions, NotifyLevel, SelectOption};
    if server.status.tools.is_empty() {
        // Upstream's menu `empty` text.
        ui.notify(NotifyLevel::Info, "The server offers no tools.");
        return Ok(());
    }
    let base = server.status.exposure;
    let mut options: Vec<SelectOption> = server
        .status
        .tools
        .iter()
        .map(|tool| {
            let exposure = server.status.exposure_for_tool(tool);
            let label = if exposure == base {
                tool.clone()
            } else {
                format!("{tool} [{}]", crate::mcp::manager::exposure_label(exposure))
            };
            SelectOption::new(label, tool.clone())
        })
        .collect();
    options.push(SelectOption::new("Back", "back"));
    ui.select(
        &format!("Tools of {}", server.name()),
        &options,
        DialogOptions::default(),
    )
    .await
    .map_err(|_| "MCP manager is unavailable.".to_owned())?;
    Ok(())
}
