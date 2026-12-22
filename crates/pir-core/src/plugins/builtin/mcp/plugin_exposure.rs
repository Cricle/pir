use super::*;

/// A copy of `config` with its `enabled` flag forced (the `/mcp` toggle; the
/// shape is the upstream `McpServerConfigBase.enabled` field).
pub(crate) fn config_with_enabled(config: &McpServerConfig, enabled: bool) -> McpServerConfig {
    let mut next = config.clone();
    match &mut next {
        McpServerConfig::Stdio(stdio) => stdio.base.enabled = Some(enabled),
        McpServerConfig::Http(http) => http.base.enabled = Some(enabled),
    }
    next
}
