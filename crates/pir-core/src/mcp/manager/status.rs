use super::*;

/// The transport kind of a server config (`"stdio"` / `"http"`), the label
/// `pir mcp check` prints.
pub(in crate::mcp) fn transport_label(config: &McpServerConfig) -> &'static str {
    match config {
        McpServerConfig::Stdio(_) => "stdio",
        McpServerConfig::Http(_) => "http",
    }
}

/// One server's status row (upstream `/mcp`'s per-server line,
/// index.ts:1021-1037): everything a manager UI shows without connecting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    /// The entry's CURRENT config (the same object the connection and the
    /// registration pass read), so per-tool exposure resolves here instead of
    /// a UI re-reading `mcp.json`.
    pub config: McpServerConfig,
    /// Whether the file-level `builtinTools` default applies to this entry
    /// (see [`crate::config::mcp::McpServerConfigBase::effective_exposure`]).
    pub builtin_tools: bool,
    /// The entry's effective BASE exposure under that default (upstream
    /// `exposureOf`, index.ts:136). Per-tool overrides are resolved by
    /// [`Self::exposure_for_tool`].
    pub exposure: McpExposure,
    /// Whether the entry is enabled (`enabled: false` keeps it configured but
    /// unconnected, upstream `isEnabled`).
    pub enabled: bool,
    /// The live connection state; `Idle` when no connection object exists
    /// (configured, never used yet).
    pub state: ConnectionState,
    /// The tools of the last successful discovery for this server. Empty
    /// until a discovery published a snapshot, and kept (upstream
    /// `connection.tools`) across a drop.
    pub tools: Vec<String>,
    /// `"stdio"` or `"http"`.
    pub transport: String,
    /// Which `mcp.json` / extension registered the server.
    pub source: McpServerSource,
}

impl McpServerStatus {
    /// The tools this server currently offers (the last discovery).
    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }

    /// The exposure of one of this server's tools: its `toolExposure`
    /// override first, then the base — exactly
    /// [`crate::config::mcp::McpServerConfig::effective_tool_exposure`] under
    /// this server's `builtinTools` applicability.
    pub fn exposure_for_tool(&self, tool: &str) -> McpExposure {
        self.config
            .effective_tool_exposure(tool, self.builtin_tools)
    }

    /// The error text shown next to the state (upstream `connection.error`).
    pub fn error(&self) -> Option<&str> {
        self.state.error()
    }

    /// The bare state word (upstream `formatStatus`'s `state` variable,
    /// index.ts:1028-1032): `disabled` wins over the connection state, and an
    /// unconnected server is `configured` (not started yet — upstream's
    /// "starting" is a connect already queued, which pir expresses as
    /// `Connecting`). The error is NOT folded in; [`Self::state_label`] adds
    /// it for the menu form.
    pub fn state_word(&self) -> String {
        if !self.enabled {
            return "disabled".to_owned();
        }
        match &self.state {
            ConnectionState::Idle => "configured".to_owned(),
            ConnectionState::Connecting => "connecting".to_owned(),
            ConnectionState::Connected => "connected".to_owned(),
            ConnectionState::Disconnected { .. } => {
                "disconnected, reconnects on next call".to_owned()
            }
            ConnectionState::Failed { .. } => "failed".to_owned(),
            ConnectionState::NeedsAuth { .. } => "needs sign-in".to_owned(),
            ConnectionState::Closed => "closed".to_owned(),
        }
    }

    /// The short state label of the one-line menu form (upstream
    /// `describeState(server, true)`, index.ts:143-162): [`Self::state_word`]
    /// with the first line of a connect failure appended. Only `failed`
    /// folds the error in — `needs-auth`, `disconnected` and `closed` are
    /// labels of their own upstream.
    pub fn state_label(&self) -> String {
        match &self.state {
            ConnectionState::Failed { error } if self.enabled => {
                format!("failed: {}", first_line_text(error))
            }
            _ => self.state_word(),
        }
    }
}

pub(in crate::mcp) fn first_line_text(text: &str) -> &str {
    text.lines().next().unwrap_or(text)
}

/// The full status surface: every configured server plus the config problems
/// and the extension registrations an `mcp.json` entry shadows (upstream
/// `/mcp`'s `servers` / `configErrors` / `overridden`, index.ts:1017-1042).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpStatusSnapshot {
    pub servers: Vec<McpServerStatus>,
    /// Formatted `"<path>: <problem>"` config problems (upstream
    /// `configErrors`).
    pub config_errors: Vec<String>,
    /// Extension registrations an `mcp.json` entry of the same name shadows
    /// (upstream `overridden`, index.ts:345-361). Filled by the plugin's
    /// registration pass, which is the only place that sees a registration
    /// lose to a config entry; empty for a bare manager.
    pub overridden: Vec<String>,
    /// The agent dir the global `mcp.json` comes from (for the empty-state
    /// message).
    pub agent_dir: PathBuf,
}

impl McpStatusSnapshot {
    /// The plain-text status a non-TUI caller can print (upstream
    /// `formatStatus`, index.ts:1017-1042 — same content shape):
    /// one `name: <state>, <n> tools (<exposure>)` line per server with the
    /// error text indented under it, then `config error: ...` and
    /// `overridden: ...` lines.
    pub fn format_status(&self) -> String {
        if self.servers.is_empty() && self.config_errors.is_empty() && self.overridden.is_empty() {
            return format!(
                "No MCP servers configured. Add them to {} or .pi/mcp.json.",
                crate::config::mcp::global_mcp_path(&self.agent_dir).display()
            );
        }
        let mut lines = Vec::new();
        for server in &self.servers {
            if let ConnectionState::NeedsAuth { .. } = server.state {
                lines.push(format!(
                    "{}: needs sign-in, run /mcp login {} ({})",
                    server.name,
                    server.name,
                    exposure_label(server.exposure)
                ));
                continue;
            }
            // Upstream prints the tool count only for a connected server: a
            // dropped connection's list is what it last offered, not what it
            // offers now (`formatStatus` line 1027).
            let tools = if server.state.is_connected() {
                format!(
                    ", {} {}",
                    server.tool_count(),
                    if server.tool_count() == 1 {
                        "tool"
                    } else {
                        "tools"
                    }
                )
            } else {
                String::new()
            };
            // The bare state word: upstream prints the error on its own
            // indented lines below the row (index.ts:1033-1036), never
            // folded into the state text.
            let error = match (&server.state, server.error()) {
                (ConnectionState::Connected, _) | (_, None) => String::new(),
                (_, Some(error)) => {
                    let indented = error.split('\n').collect::<Vec<_>>().join("\n    ");
                    format!("\n    {indented}")
                }
            };
            lines.push(format!(
                "{}: {}{} ({}){}",
                server.name,
                server.state_word(),
                tools,
                exposure_label(server.exposure),
                error
            ));
        }
        for error in &self.config_errors {
            lines.push(format!("config error: {error}"));
        }
        for line in &self.overridden {
            lines.push(format!("overridden: {line}"));
        }
        lines.join("\n")
    }
}

/// The short exposure label (`exposureOf`'s wire spelling).
pub fn exposure_label(exposure: McpExposure) -> &'static str {
    match exposure {
        McpExposure::Codemode => "codemode",
        McpExposure::Deferred => "deferred",
        McpExposure::Direct => "direct",
        McpExposure::Hidden => "hidden",
    }
}

/// Whether two freshly listed tool lists differ in anything the
/// re-registration pass reads: the per-index tool name (so a reordering or a
/// rename counts), description, title (the bridge's description fallback),
/// input schema, output schema, or exposure. Length differences are
/// differences. Used for the dirty-flag comparisons of
/// [`McpManager::discover_all`] and [`McpManager::publish_discovered_tools`].
pub(in crate::mcp) fn tool_definitions_differ(
    previous: &[DiscoveredTool],
    current: &[DiscoveredTool],
) -> bool {
    previous.len() != current.len()
        || previous.iter().zip(current).any(|(previous, current)| {
            previous.tool.name != current.tool.name
                || previous.tool.description != current.tool.description
                || previous.tool.title != current.tool.title
                || previous.tool.input_schema != current.tool.input_schema
                || previous.tool.output_schema != current.tool.output_schema
                || previous.exposure != current.exposure
        })
}
