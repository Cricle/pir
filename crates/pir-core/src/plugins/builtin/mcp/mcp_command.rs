use super::*;

// ---------------------------------------------------------------------------
// `/mcp` (upstream `serversMenu`, index.ts:640-700)
// ---------------------------------------------------------------------------

/// A copy of `config` with its base `exposure` forced (the manager's exposure
/// action; the shape is the upstream `McpServerConfigBase.exposure` field).
pub(super) fn config_with_exposure(
    config: &McpServerConfig,
    exposure: McpExposure,
) -> McpServerConfig {
    let mut next = config.clone();
    match &mut next {
        McpServerConfig::Stdio(stdio) => stdio.base.exposure = Some(exposure),
        McpServerConfig::Http(http) => http.base.exposure = Some(exposure),
    }
    next
}

/// The source shown per server (`global` / `project` / `extension`).
pub(super) fn source_label(source: &McpServerSource) -> &'static str {
    match source {
        McpServerSource::GlobalConfig(_) => "global",
        McpServerSource::ProjectConfig(_) => "project",
        McpServerSource::Extension(_) => "extension",
    }
}

/// The `/mcp` report: every registered server with its connection state,
/// configured exposure, discovered tool count, and source (`serversMenu`,
/// index.ts:670-683).
///
/// The rows come from [`McpManager::status_snapshot`] — the same snapshot a
/// manager UI reads — so the command, the plugin's [`McpPlugin::status`]
/// accessor and a TUI panel cannot drift. The upstream-shaped plain text is
/// [`McpStatusSnapshot::format_status`]; this list form adds the source and
/// the always-visible tool count the `/mcp` menu shows.
///
/// Public under `#[doc(hidden)]` so `tests/mcp_servers_report.rs` can render
/// the same rows the `/mcp` command shows; not part of the supported surface.
#[doc(hidden)]
pub fn servers_report(status: &McpStatusSnapshot) -> String {
    if status.servers.is_empty() {
        return status.format_status();
    }
    let mut lines = vec!["MCP servers:".to_owned()];
    for server in &status.servers {
        let count = server.tool_count();
        // A connected server's count is authoritative (zero means it really
        // exposes none), and a dropped connection keeps showing its last
        // discovered list. A server that never published a list must not say
        // "0 tools": that reads as "this server has no tools" when discovery
        // merely has not finished (or failed); its state word already says
        // which on the same row.
        let tools = if server.state.is_connected() || count > 0 {
            format!("{count} {}", if count == 1 { "tool" } else { "tools" })
        } else {
            "tools not discovered yet".to_owned()
        };
        // Bare state word on the row; the error goes on its own indented
        // lines (so a multi-line transport message is not folded into the
        // label and then repeated by the error block).
        lines.push(format!(
            "  {} ({} · {} · {tools} · {})",
            server.name,
            server.state_word(),
            crate::mcp::manager::exposure_label(server.exposure),
            source_label(&server.source),
        ));
        if let Some(error) = server.error().filter(|_| !server.state.is_connected()) {
            for line in error.lines() {
                lines.push(format!("    {line}"));
            }
        }
    }
    for error in &status.config_errors {
        lines.push(format!("config error: {error}"));
    }
    for line in &status.overridden {
        lines.push(format!("overridden: {line}"));
    }
    lines.join("\n")
}

/// The plugin's status surface: the manager snapshot with this plugin's
/// per-file `builtinTools` applicability and the extension registrations an
/// `mcp.json` entry shadows.
///
/// Cheap and non-blocking (no connect, no `tools/list`): a server that was
/// never used reports `Idle` (rendered `configured`). This is what a manager
/// UI (the `/mcp` command, a TUI panel, an RPC consumer) should read instead
/// of re-deriving state from the registry and `mcp.json`.
impl McpPlugin {
    pub async fn status(&self) -> McpStatusSnapshot {
        let mut snapshot = self
            .manager
            .status_snapshot(|server| self.state.builtin_tools_for(server))
            .await;
        self.state.enrich(&mut snapshot);
        snapshot
    }

    /// The upstream-shaped plain text of [`Self::status`] (upstream
    /// `formatStatus`): a non-TUI caller (the `/mcp` command, an RPC client)
    /// prints this without touching the TUI.
    pub async fn format_status(&self) -> String {
        self.status().await.format_status()
    }

    /// Surface the outcome of the bounded session-start discovery
    /// ([`crate::mcp::manager::McpManager::discover_all_bounded`]).
    ///
    /// Two distinct notices, both bounded (server name + one-line reason, see
    /// [`crate::mcp::manager::bounded_reason`]; never a config dump):
    ///
    /// - **failed**: one warning per failed server, written as an `[ext]`
    ///   diagnostic at the existing warn verbosity. It reaches `pir.log` in
    ///   the TUI and stderr in the headless modes, so a server that could not
    ///   connect is visible instead of surfacing only as a later
    ///   `Tool not found in registry`. The manager log already holds the full
    ///   error; the connection state carries it for `/mcp`.
    /// - **pending**: one upstream-shaped info notice
    ///   (`MCP servers are still connecting; ...`, index.ts:1172) naming
    ///   every server the budget skipped. Their tools appear once the
    ///   background continuation connects them.
    ///
    /// Returns the diagnostic lines (observability/tests). A UI-bound host
    /// also receives the pending notice through [`crate::plugins::services::UiService`]
    /// like upstream; the failed lines are diagnostics, not chat messages, so
    /// they never enter the conversation.
    pub fn report_startup_problems(
        &self,
        report: &crate::mcp::manager::StartupDiscoveryReport,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        for problem in &report.failed {
            let line = format!(
                "[ext] MCP server \"{}\" failed to start: {}",
                problem.server, problem.message
            );
            crate::ext_diag!("{line}");
            lines.push(line);
        }
        if !report.pending.is_empty() {
            let notice = format!(
                "MCP servers are still connecting ({}); their tools become available once connected.",
                report.pending.join(", ")
            );
            crate::ext_diag_info!("[ext] {notice}");
            if let Some(ui) = self.state.context().and_then(|ctx| ctx.ui_arc()) {
                ui.notify(crate::plugins::services::NotifyLevel::Info, &notice);
            }
            lines.push(format!("[ext] {notice}"));
        }
        lines
    }

    /// Upstream `reportProblems` (index.ts:646-659): one warning after the
    /// startup discovery listing every enabled server that needs the user
    /// (failed or sign-in-required), ending in `Run /mcp to fix.`.
    ///
    /// Delivered through the bound [`PluginContext`]'s UI service, i.e. the
    /// same notification queue the TUI drains; a host without a UI service
    /// (print mode) reports nothing here and the command's status text
    /// carries the same information when the user asks for it.
    pub async fn report_problems(&self) -> Vec<String> {
        let Some(context) = self.state.context() else {
            return Vec::new();
        };
        let Some(ui) = context.ui() else {
            return Vec::new();
        };
        let snapshot = self.status().await;
        let mut lines: Vec<String> = snapshot
            .config_errors
            .iter()
            .map(|error| format!("config: {error}"))
            .collect();
        for server in &snapshot.servers {
            // Upstream reports only `needs-auth` and `failed` here; a disabled
            // server is the user's own choice, not a problem.
            let needs_user = matches!(
                server.state,
                crate::mcp::manager::ConnectionState::NeedsAuth { .. }
                    | crate::mcp::manager::ConnectionState::Failed { .. }
            );
            if needs_user {
                lines.push(format!("{}: {}", server.name, server.state_label()));
            }
        }
        if lines.is_empty() {
            return Vec::new();
        }
        let message = format!(
            "MCP servers need attention:\n{}\nRun /mcp to fix.",
            lines
                .iter()
                .map(|line| format!("  {line}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        ui.notify(crate::plugins::services::NotifyLevel::Warning, &message);
        lines
    }

    /// The plugin's argument-completion candidates for the `/mcp` command
    /// (upstream `getArgumentCompletions`, index.ts:1259-1283): actions first,
    /// then the servers eligible for the typed action. Test/diagnostic seam —
    /// the TUI reaches the same function through
    /// [`McpArgumentCompletions`].
    #[doc(hidden)]
    pub async fn command_argument_completions(
        &self,
        prefix: &str,
    ) -> Vec<crate::plugins::services::AutocompleteItem> {
        let servers = command_servers(&self.manager, &self.state).await;
        argument_completions(prefix, &servers)
    }
}

/// Re-register one server from the `mcp.json` files (used by `/mcp enable`
/// after `/mcp remove` cleared the session override). Also records the
/// server's `builtinTools` applicability for the restored entry (a legacy
/// flat file keeps upstream's `codemode`).
///
/// The files come from [`McpManager::load_config_documents`], rooted at
/// `agent_dir` — the plugin's ONE resolved directory (the same one the
/// manager's log and OAuth credential store were derived from). Reading a live
/// `PIR_AGENT_DIR` here would re-open the split-brain for the `/mcp enable`
/// path; a live value that differs is diagnosed instead of followed, exactly
/// like the config pass.
///
/// `env_scoped_agent_dir` is the plugin's own provenance flag (see
/// [`McpPlugin::env_scoped_agent_dir`]): an explicit directory cannot diverge.
pub(super) fn restore_config_server(
    manager: &McpManager,
    state: &McpSessionState,
    agent_dir: &std::path::Path,
    env_scoped_agent_dir: bool,
    name: &str,
) -> bool {
    let cwd = manager.cwd();
    // Same root the documents come from (see `register`'s trust anchor): a
    // rootless manager falls back to the request, a rooted one keeps its
    // current directory. The pinned run decision (see `register`) stays the
    // single source for the project scope here too.
    let root = manager.resolve_config_root(agent_dir);
    let trusted = crate::config::trust::resolve_cwd_trust(cwd, &root);
    let global_path = crate::config::mcp::global_mcp_path(&root);
    let mut found: Option<McpServerEntry> = None;
    let mut applies = false;
    let (loaded, mut diagnostics) = manager.load_config_documents(agent_dir, trusted);
    // A live env move is reported here too (the config pass's line would not
    // run again before this restore): the plugin never follows it, and the
    // line names the directory the restored entry actually came from.
    if let Some(line) = divergent_live_dir_line(&root, env_scoped_agent_dir) {
        manager.log().write_event("(config)", &line);
        diagnostics.push(line);
    }
    // No config pass runs after this point, so the loader's diagnostics are
    // also retained as `configErrors` instead of being dropped. De-duplicated
    // because a session can restore several servers under the same divergence.
    if !diagnostics.is_empty() {
        let mut errors = manager.config_errors();
        for line in diagnostics {
            if !errors.contains(&line) {
                errors.push(line);
            }
        }
        manager.set_config_errors(errors);
    }
    for file in loaded {
        let Some(config) = file.servers.get(name) else {
            continue;
        };
        let source = if file.path == global_path {
            McpServerSource::GlobalConfig(file.path.clone())
        } else {
            McpServerSource::ProjectConfig(file.path.clone())
        };
        applies = file.wrapper_shape && state.builtin_tools();
        found = Some(McpServerEntry {
            name: name.to_owned(),
            config: config.clone(),
            source,
        });
    }
    match found {
        Some(entry) => {
            state
                .server_builtin_tools
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(name.to_owned(), applies);
            manager.registry().register(entry);
            true
        }
        None => false,
    }
}

/// The upstream `/mcp` usage string (index.ts:277).
pub(super) const MCP_USAGE: &str =
    "Usage: /mcp, /mcp login [server], /mcp logout [server], /mcp reconnect [server]";

/// Sign-in deadline (`pir mcp login --timeout`'s default, cli.ts:73).
pub(super) const MCP_SIGN_IN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// The connect deadline before a sign-in decides whether one is needed
/// (`pir mcp login`'s check, `MCP_CHECK_TIMEOUT` in `coding_agent::cli`).
pub(super) const MCP_LOGIN_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

impl McpAction {
    pub(crate) fn parse(token: &str) -> Option<Self> {
        match token {
            "login" => Some(Self::Login),
            "logout" => Some(Self::Logout),
            "reconnect" => Some(Self::Reconnect),
            "enable" => Some(Self::Enable),
            "disable" => Some(Self::Disable),
            "remove" => Some(Self::Remove),
            "list" => Some(Self::List),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Logout => "logout",
            Self::Reconnect => "reconnect",
            Self::Enable => "enable",
            Self::Disable => "disable",
            Self::Remove => "remove",
            Self::List => "list",
            Self::Tools => "tools",
            Self::Exposure => "exposure",
            Self::EnableProject => "enable-project",
            Self::DisableProject => "disable-project",
        }
    }
}

/// One parsed `/mcp` line (upstream
/// `const [action, name, ...extra] = args.trim().split(/\s+/).filter(Boolean)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum McpInvocation {
    /// No argument: the manager (TUI) or the plain status (print/RPC).
    Status,
    /// An action with its optional server name.
    Action(McpAction, Option<String>),
    /// More than two fields (or an unknown action): show the usage string.
    Usage,
}

impl McpInvocation {
    /// Parse `args` exactly like upstream: at most two whitespace-separated
    /// fields, the first one a known action.
    pub(crate) fn parse(args: &str) -> Self {
        let tokens: Vec<&str> = args.split_whitespace().collect();
        match tokens.as_slice() {
            [] => Self::Status,
            [action] => match McpAction::parse(action) {
                Some(action) => Self::Action(action, None),
                None => Self::Usage,
            },
            [action, server] => match McpAction::parse(action) {
                Some(action) => Self::Action(action, Some((*server).to_owned())),
                None => Self::Usage,
            },
            _ => Self::Usage,
        }
    }
}

/// One configured server as the `/mcp` command and its completions see it:
/// the plugin's own status row (upstream `McpServer` minus the live connection
/// object) plus the two things a live connection answers — whether one exists
/// (upstream `connection !== undefined`, the `/mcp reconnect` eligibility
/// rule) and whether the server authenticates with OAuth (upstream `usesOAuth`,
/// runtime.ts:83).
///
/// The row comes from [`McpManager::status_snapshot`] through
/// [`McpStatusSnapshot::servers`], so the command, the manager menu and the
/// completions show exactly what [`McpPlugin::status`] reports — one state
/// formatter ([`crate::mcp::manager::McpServerStatus::state_label`]), not two.
#[derive(Debug, Clone)]
pub(super) struct CommandServer {
    pub(super) status: crate::mcp::manager::McpServerStatus,
    /// A connection object exists: the `/mcp reconnect` eligibility rule.
    pub(super) has_connection: bool,
}

impl CommandServer {
    pub(crate) fn name(&self) -> &str {
        &self.status.name
    }

    /// Upstream `usesOAuth(server)`: an OAuth-capable server that is enabled (a
    /// disabled server has no connection upstream, so its connection-based
    /// predicate excludes it too).
    pub(crate) fn uses_oauth(&self) -> bool {
        self.status.enabled && crate::mcp::oauth::oauth_server_url(&self.status.config).is_some()
    }

    /// Upstream `describeState` (index.ts:143-162) through the shared status
    /// row. A connected server shows its tool count there, which is upstream's
    /// `connected · N tools` shape.
    pub(crate) fn state_label(&self) -> String {
        self.status.state_label()
    }
}

/// Upstream `attentionRank` (index.ts:164-179): the states that need the user
/// sort first in the manager list.
pub(super) fn attention_rank(state: &crate::mcp::manager::ConnectionState, enabled: bool) -> u8 {
    use crate::mcp::manager::ConnectionState;
    if !enabled {
        return 5;
    }
    match state {
        ConnectionState::NeedsAuth { .. } => 0,
        ConnectionState::Failed { .. } => 1,
        ConnectionState::Disconnected { .. } => 2,
        ConnectionState::Connected => 4,
        _ => 3,
    }
}

/// `/mcp`'s argument completions (upstream `getArgumentCompletions`,
/// index.ts:1259-1283).
///
/// The prefix is the text after `/mcp` (the TUI passes exactly that): the
/// first field completes the action, the second the server name filtered by
/// that action's eligibility. A third field offers nothing (upstream returns
/// `null`), as does an unknown action.
pub(super) fn argument_completions(
    prefix: &str,
    servers: &[CommandServer],
) -> Vec<crate::plugins::services::AutocompleteItem> {
    use crate::plugins::services::AutocompleteItem;
    let fields = split_completion_fields(prefix);
    if fields.len() > 2 {
        return Vec::new();
    }
    let action = fields.first().copied().unwrap_or("");
    let Some(server_prefix) = fields.get(1).copied() else {
        return ["login", "logout", "reconnect"]
            .into_iter()
            .filter(|item| item.starts_with(action))
            .map(|item| AutocompleteItem::new(format!("{item} "), item))
            .collect();
    };
    let Some(action) = McpAction::parse(action) else {
        return Vec::new();
    };
    if !matches!(
        action,
        McpAction::Login | McpAction::Logout | McpAction::Reconnect
    ) {
        return Vec::new();
    }
    servers
        .iter()
        .filter(|server| match action {
            McpAction::Reconnect => server.has_connection,
            _ => server.uses_oauth(),
        })
        .filter(|server| server.name().starts_with(server_prefix))
        .map(|server| {
            AutocompleteItem::new(
                format!("{} {}", action.as_str(), server.name()),
                server.name().to_owned(),
            )
            .with_description(server.state_label())
        })
        .collect()
}

/// Split a completion prefix on whitespace like upstream
/// `prefix.trimStart().split(/\s+/)`: leading whitespace is ignored and a
/// trailing empty field is preserved (`"login "` is `["login", ""]`, which is
/// what makes `/mcp login <tab>` list the OAuth servers).
pub(super) fn split_completion_fields(prefix: &str) -> Vec<&str> {
    let trimmed = prefix.trim_start();
    if trimmed.is_empty() {
        return vec![""];
    }
    let mut fields = Vec::new();
    let mut start = None;
    for (index, ch) in trimmed.char_indices() {
        if ch.is_whitespace() {
            if let Some(begin) = start.take() {
                fields.push(&trimmed[begin..index]);
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    match start {
        Some(begin) => fields.push(&trimmed[begin..]),
        None => fields.push(""),
    }
    fields
}

/// Completion provider registered on the session's
/// [`crate::plugins::services::CompletionService`] (upstream attaches
/// `getArgumentCompletions` to the registered command; the native registry is
/// per command name, so this is the equivalent seam).
pub(super) struct McpArgumentCompletions {
    pub(super) manager: Arc<McpManager>,
    pub(super) state: Arc<McpSessionState>,
}

impl crate::plugins::services::ArgumentCompletions for McpArgumentCompletions {
    fn complete(
        &self,
        prefix: &str,
    ) -> crate::plugins::services::ServiceFuture<
        'static,
        Vec<crate::plugins::services::AutocompleteItem>,
    > {
        let manager = Arc::clone(&self.manager);
        let state = Arc::clone(&self.state);
        let prefix = prefix.to_owned();
        Box::pin(async move {
            let servers = command_servers(&manager, &state).await;
            argument_completions(&prefix, &servers)
        })
    }
}

/// The plain status text (upstream `formatStatus`, index.ts:1017-1042) with
/// this plugin's per-file `builtinTools` resolution and `overridden` lines.
pub(super) async fn status_text(manager: &McpManager, state: &McpSessionState) -> String {
    let mut snapshot = manager
        .status_snapshot(|server| state.builtin_tools_for(server))
        .await;
    state.enrich(&mut snapshot);
    servers_report(&snapshot)
}

/// Pick the server for an action (upstream `pickServer`, index.ts:1287-1314).
///
/// `eligible` is the set the omitted-name form picks from; `named_eligible` is
/// the explicit-name rule (reconnect stays lenient there because pir connects
/// lazily, so a configured-but-unused server is still reconnectable). A single
/// candidate wins, then a single preferred candidate, then the UI's picker.
pub(super) async fn pick_server(
    servers: &[CommandServer],
    requested: Option<&str>,
    eligible: impl Fn(&CommandServer) -> bool,
    named_eligible: impl Fn(&CommandServer) -> bool,
    preferred: impl Fn(&CommandServer) -> bool,
    none: &str,
    ui: Option<&dyn crate::plugins::services::UiService>,
) -> Result<Option<String>, String> {
    if let Some(name) = requested {
        let Some(server) = servers.iter().find(|server| server.name() == name) else {
            return Err(format!("No MCP server named \"{name}\"."));
        };
        if !named_eligible(server) {
            return Err(none.to_owned());
        }
        return Ok(Some(server.name().to_owned()));
    }
    let candidates: Vec<&CommandServer> =
        servers.iter().filter(|server| eligible(server)).collect();
    if candidates.is_empty() {
        return Err(none.to_owned());
    }
    if candidates.len() == 1 {
        return Ok(Some(candidates[0].name().to_owned()));
    }
    let preferred_candidates: Vec<&&CommandServer> = candidates
        .iter()
        .filter(|server| preferred(server))
        .collect();
    if preferred_candidates.len() == 1 {
        return Ok(Some(preferred_candidates[0].name().to_owned()));
    }
    let Some(ui) = ui else {
        let names = candidates
            .iter()
            .map(|server| server.name())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "Several MCP servers match: {names}. Name one explicitly: /mcp <action> <server>."
        ));
    };
    let options: Vec<crate::plugins::services::SelectOption> = candidates
        .iter()
        .map(|server| {
            crate::plugins::services::SelectOption::new(
                format!("{} — {}", server.name(), server.state_label()),
                server.name().to_owned(),
            )
        })
        .collect();
    match ui
        .select(
            "MCP server",
            &options,
            crate::plugins::services::DialogOptions::default(),
        )
        .await
    {
        Ok(choice) => Ok(choice),
        // A dialog that could not be shown (no UI sink, a timeout) leaves the
        // omitted-name form with no answer to act on; the caller reports it.
        Err(error) => Err(format!("MCP server selection is unavailable: {error}")),
    }
}

/// The prompt `/mcp login` runs the OAuth flow with (upstream `signInWithUi` /
/// `ctx.ui.input`): the authorization URL through the UI notification queue
/// and the browser, the pasted redirect URL through an input dialog.
pub(super) struct UiSignInPrompt<'a> {
    pub(super) ui: &'a dyn crate::plugins::services::UiService,
    pub(super) server: String,
}

impl crate::mcp::oauth::McpSignInPrompt for UiSignInPrompt<'_> {
    fn show_authorization_url(&self, url: &str) {
        self.ui.notify(
            crate::plugins::services::NotifyLevel::Info,
            &format!(
                "Sign in to MCP server \"{}\" in your browser:\n{url}",
                self.server
            ),
        );
        crate::ai::auth::oauth::open_browser(url);
    }

    fn prompt_for_redirect_url(&self) -> crate::mcp::oauth::PromptFuture<'_> {
        let title = format!(
            "Waiting for sign-in to \"{}\". If the browser cannot reach this machine, paste the URL it was redirected to.",
            self.server
        );
        Box::pin(async move {
            self.ui
                .input(
                    &title,
                    Some("http://127.0.0.1:.../callback?code=..."),
                    crate::plugins::services::DialogOptions::default(),
                )
                .await
                .unwrap_or_default()
        })
    }
}

/// Sign in to one server, then reconnect (upstream `loginCommand`,
/// index.ts:1319-1349).
pub(super) async fn sign_in_server(
    manager: &McpManager,
    state: &McpSessionState,
    name: &str,
) -> Result<String, String> {
    let Some(entry) = manager.registry().get(name) else {
        return Err(format!("No MCP server named \"{name}\"."));
    };
    let Some(url) = crate::mcp::oauth::oauth_server_url(&entry.config).map(str::to_owned) else {
        return Err(format!(
            "MCP server \"{name}\" does not use OAuth. Only HTTP servers without an Authorization header do."
        ));
    };
    let ui = state.context().and_then(|context| context.ui_arc());
    let Some(ui) = ui else {
        return Err(format!(
            "Signing in to MCP server \"{name}\" requires interactive mode."
        ));
    };
    // Connecting first answers whether a sign-in is needed (upstream
    // loginCommand / cli.ts:532).
    match manager.check_server(name, MCP_LOGIN_CHECK_TIMEOUT).await {
        Ok(tools) => {
            return Ok(format!(
                "Already signed in to MCP server \"{name}\" ({} tools).",
                tools.len()
            ))
        }
        Err(crate::mcp::error::McpError::LoginRequired { .. }) => {}
        Err(error) if crate::mcp::oauth::is_authorization_required(&error) => {}
        Err(error) => return Err(format!("MCP server \"{name}\" failed to connect: {error}")),
    }
    let crate::config::mcp::McpServerConfig::Http(http) = &entry.config else {
        return Err(format!(
            "MCP server \"{name}\" does not use OAuth. Only HTTP servers without an Authorization header do."
        ));
    };
    let settings = crate::mcp::oauth::McpOAuthSettings::from_config(http, name)
        .map_err(|error| format!("MCP server \"{name}\": {error}"))?;
    let store = manager.oauth_store().for_server(name, &url);
    let prompt = UiSignInPrompt {
        ui: ui.as_ref(),
        server: name.to_owned(),
    };
    match crate::mcp::oauth::sign_in(&store, &settings, &url, None, &prompt, MCP_SIGN_IN_TIMEOUT)
        .await
    {
        Ok(()) => {}
        Err(crate::mcp::oauth::McpOAuthError::Cancelled) => {
            return Err("Sign-in cancelled.".to_owned())
        }
        Err(error) => return Err(format!("Sign-in failed: {error}")),
    }
    manager.disconnect(name).await;
    match manager.discover_server_and_publish(name).await {
        Ok(tools) => {
            state.recompute(manager);
            Ok(format!(
                "Signed in to MCP server \"{name}\" ({} tools).",
                tools.len()
            ))
        }
        Err(error) => Ok(format!("Signed in, but {error}")),
    }
}

/// Delete one server's stored OAuth credentials (upstream `signOut`,
/// index.ts:704-712). The next connection attempt re-runs the challenge.
pub(super) async fn sign_out_server(manager: &McpManager, name: &str) -> Result<String, String> {
    let Some(entry) = manager.registry().get(name) else {
        return Err(format!("No MCP server named \"{name}\"."));
    };
    let Some(url) = crate::mcp::oauth::oauth_server_url(&entry.config) else {
        return Err(format!(
            "MCP server \"{name}\" does not use OAuth. Only HTTP servers without an Authorization header do."
        ));
    };
    let removed = manager
        .oauth_store()
        .for_server(name, url)
        .remove()
        .await
        .map_err(|error| format!("Could not update the MCP OAuth credentials: {error}"))?;
    manager.disconnect(name).await;
    Ok(if removed {
        format!("Signed out of MCP server \"{name}\".")
    } else {
        format!("No stored credentials for MCP server \"{name}\".")
    })
}

/// Reconnect one server: drop the live connection and re-discover it
/// (upstream `reconnect`, index.ts:714-733).
pub(super) async fn reconnect_server(
    manager: &McpManager,
    state: &McpSessionState,
    name: &str,
) -> Result<String, String> {
    let Some(entry) = manager.registry().get(name) else {
        return Err(format!("No MCP server named \"{name}\"."));
    };
    if !entry.config.is_enabled() {
        return Err(format!("MCP server \"{name}\" is disabled."));
    }
    manager.disconnect(name).await;
    match manager.discover_server_and_publish(name).await {
        Ok(tools) => {
            state.recompute(manager);
            Ok(format!(
                "Reconnected to MCP server \"{name}\" ({} tools).",
                tools.len()
            ))
        }
        Err(error) => Err(format!(
            "MCP server \"{name}\" failed to reconnect: {error}"
        )),
    }
}

/// Write one enable/exposure patch into the server's defining `mcp.json`
/// (upstream `updateMcpServerConfig`, config.ts:169-193) through the same
/// writer `pir mcp add/remove` use ([`crate::coding_agent::cli::mcp_config_upsert`]).
///
/// Defaults are kept minimal like upstream: enabling removes the `enabled` key
/// (the default is on), and setting the exposure the entry already resolves to
/// removes the `exposure` key — but only on a FULL entry. An override entry
/// (one without `command`/`url`/`type`) keeps those values explicit, exactly
/// like upstream's `keepDefaults` (config.ts:184-192) and
/// [`persist_project_enabled_patch`]: the override REPLACES the global
/// server's values, so dropping `enabled: true` there would silently un-pin
/// the project against a later global `enabled: false`. `Ok(None)` means the
/// entry is extension-registered, so the change is session-only. The entry's
/// other fields are preserved verbatim.
pub(super) fn persist_server_patch(
    entry: &McpServerEntry,
    enabled: Option<bool>,
    exposure: Option<(McpExposure, bool)>,
) -> Result<Option<std::path::PathBuf>, String> {
    let path = match &entry.source {
        McpServerSource::GlobalConfig(path) | McpServerSource::ProjectConfig(path) => path.clone(),
        McpServerSource::Extension(_) => return Ok(None),
    };
    // A source path that does not exist cannot define the entry (a test or a
    // host registered the entry in memory): the change stays session-only.
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Could not update {}: {error}", path.display())),
    };
    let root: JsonValue = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| format!("Could not update {}: {error}", path.display()))?;
    // The upstream wrapper shape; a legacy flat file is migrated by the writer
    // below, so read the entry from either shape.
    let servers = root
        .get("mcpServers")
        .and_then(JsonValue::as_object)
        .or_else(|| root.as_object());
    let Some(object) = servers
        .and_then(|servers| servers.get(&entry.name))
        .and_then(JsonValue::as_object)
        .cloned()
    else {
        // The file does not define the name (the entry came from an extension
        // or an in-memory registration): keep the change session-only rather
        // than inventing an entry the file never had.
        return Ok(None);
    };
    let mut object = object;
    // Upstream `keepDefaults` (config.ts:184): the entry AS WRITTEN IN THIS
    // FILE — not the merged config — decides whether a default value may be
    // dropped. An override entry keeps explicit values.
    let keep_defaults = !object.contains_key("command")
        && !object.contains_key("url")
        && !object.contains_key("type");
    if let Some(enabled) = enabled {
        if enabled && !keep_defaults {
            object.remove("enabled");
        } else {
            object.insert("enabled".to_owned(), JsonValue::Bool(enabled));
        }
    }
    if let Some((exposure, keep_default)) = exposure {
        if keep_default && !keep_defaults {
            object.remove("exposure");
        } else {
            object.insert(
                "exposure".to_owned(),
                serde_json::to_value(exposure).map_err(|error| error.to_string())?,
            );
        }
    }
    crate::coding_agent::cli::mcp_config_upsert(&path, &entry.name, &JsonValue::Object(object))
        .map_err(|error| format!("Could not update {}: {error}", path.display()))?;
    Ok(Some(path))
}

/// Apply an enable/disable change (upstream `setEnabled`, index.ts:735-767):
/// persist it for a config-file server (extension registrations are
/// session-only), update the live entry, drop the connection when disabling,
/// and recompute the discovery activation.
pub(super) async fn set_server_enabled(
    manager: &McpManager,
    state: &McpSessionState,
    agent_dir: &std::path::Path,
    env_scoped_agent_dir: bool,
    name: &str,
    enabled: bool,
) -> Result<String, String> {
    let Some(entry) = manager.registry().get(name) else {
        if enabled {
            state.clear_override(name);
            if restore_config_server(manager, state, agent_dir, env_scoped_agent_dir, name) {
                // The restored entry has no discovery snapshot (`/mcp remove`
                // forgot it), so re-discover before the command's refresh
                // rebuild registers the bridges. A failed discovery keeps the
                // enable successful; the next use connects lazily.
                manager.mark_tools_dirty();
                let _ = manager.discover_server_and_publish(name).await;
                state.recompute(manager);
                return Ok(format!("Enabled MCP server \"{name}\" for this session."));
            }
        }
        return Err(format!("No MCP server named \"{name}\"."));
    };
    let location = match persist_server_patch(&entry, Some(enabled), None)? {
        Some(path) => {
            // The file is now the truth; a session override would mask later
            // edits to it.
            state.clear_override(name);
            format!(" (saved to {})", path.display())
        }
        None => {
            state.update_override(name, |patch| patch.enabled = Some(enabled));
            " for this session".to_owned()
        }
    };
    manager.registry().register(McpServerEntry {
        config: config_with_enabled(&entry.config, enabled),
        ..entry
    });
    if !enabled {
        manager.disconnect(name).await;
    }
    // The rebuild input changed without a new tool list (a disable keeps the
    // snapshot so the bridges re-register `hidden`, an enable restores their
    // configured exposure), so the dirty flag is explicit. Enabling also
    // re-discovers: the connection was dropped on disable (or the snapshot
    // was forgotten by `/mcp remove`), and the rebuild that follows this
    // command publishes the fresh bridges.
    manager.mark_tools_dirty();
    if enabled {
        let _ = manager.discover_server_and_publish(name).await;
    }
    state.recompute(manager);
    Ok(format!(
        "{} MCP server \"{name}\"{location}.",
        if enabled { "Enabled" } else { "Disabled" }
    ))
}

/// Write one `enabled` value into the trusted project's `mcp.json` as an
/// override of a global server (upstream `saveConfig(..., inProject)` ->
/// `updateMcpServerConfig(path, name, patch, {override: true})`,
/// index.ts:660-672 + config.ts:166-200).
///
/// A missing file is created with the one override entry (upstream
/// `editMcpServers`); an entry the file already has keeps its other fields
/// (the writer replaces the whole entry, so it is read and patched here).
/// Like upstream's `keepDefaults`, `enabled: true` is removed from a full
/// entry (one with `command`/`url`/`type`) but kept on an override, where
/// `true` is a value rather than the default.
pub(super) fn persist_project_enabled_patch(
    path: &std::path::Path,
    name: &str,
    enabled: bool,
) -> Result<(), String> {
    let mut object = match std::fs::read_to_string(path) {
        Ok(text) => {
            let root: JsonValue = serde_json::from_str(text.trim_start_matches('\u{feff}'))
                .map_err(|error| format!("Could not update {}: {error}", path.display()))?;
            let servers = root
                .get("mcpServers")
                .and_then(JsonValue::as_object)
                .or_else(|| root.as_object());
            servers
                .and_then(|servers| servers.get(name))
                .and_then(JsonValue::as_object)
                .cloned()
                .unwrap_or_default()
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(error) => return Err(format!("Could not update {}: {error}", path.display())),
    };
    let is_override = !object.contains_key("command")
        && !object.contains_key("url")
        && !object.contains_key("type");
    if enabled && !is_override {
        object.remove("enabled");
    } else {
        object.insert("enabled".to_owned(), JsonValue::Bool(enabled));
    }
    crate::coding_agent::cli::mcp_config_upsert(path, name, &JsonValue::Object(object))
        .map_err(|error| format!("Could not update {}: {error}", path.display()))?;
    Ok(())
}

/// Enable or disable one GLOBAL server for the trusted project alone by
/// writing an override into `<cwd>/.pi/mcp.json` (upstream `setEnabled(...,
/// inProject = true)`, index.ts:735-767 + `saveConfig`, index.ts:660-672).
///
/// The live entry moves to the project source, exactly as the next config
/// pass will re-register it after reading the override; the session-only
/// override is cleared so the file is the truth. Disabling drops the
/// connection (and keeps the discovered snapshot so the bridges re-register
/// `hidden`); enabling re-discovers like the global toggle.
pub(super) async fn set_server_enabled_in_project(
    manager: &McpManager,
    state: &McpSessionState,
    name: &str,
    enabled: bool,
) -> Result<String, String> {
    let Some(project_config) = state.project_config() else {
        return Err(
            "The project is not trusted; there is no project mcp.json to update.".to_owned(),
        );
    };
    let Some(entry) = manager.registry().get(name) else {
        return Err(format!("No MCP server named \"{name}\"."));
    };
    if !matches!(&entry.source, McpServerSource::GlobalConfig(_)) {
        return Err(format!(
            "MCP server \"{name}\" is not defined by the global mcp.json."
        ));
    }
    persist_project_enabled_patch(&project_config, &entry.name, enabled)?;
    state.clear_override(name);
    manager.registry().register(McpServerEntry {
        config: config_with_enabled(&entry.config, enabled),
        source: McpServerSource::ProjectConfig(project_config),
        ..entry
    });
    if !enabled {
        manager.disconnect(name).await;
    }
    manager.mark_tools_dirty();
    if enabled {
        let _ = manager.discover_server_and_publish(name).await;
    }
    state.recompute(manager);
    // Upstream's item description for these actions is "saved to the project
    // mcp.json" (index.ts:832); the notice keeps that destination wording
    // while naming the server like every other `/mcp` message.
    Ok(format!(
        "{} MCP server \"{name}\" (saved to the project mcp.json).",
        if enabled { "Enabled" } else { "Disabled" }
    ))
}

/// Apply an exposure change (upstream `setExposure`, index.ts:769-786):
/// persist it for a config-file server, update the live entry and recompute
/// the discovery activation. The tools' declared exposure moves at the next
/// registry rebuild.
pub(super) fn set_server_exposure(
    manager: &McpManager,
    state: &McpSessionState,
    name: &str,
    exposure: McpExposure,
) -> Result<String, String> {
    let Some(entry) = manager.registry().get(name) else {
        return Err(format!("No MCP server named \"{name}\"."));
    };
    let builtin_tools = state.builtin_tools_for(name);
    let base = entry.config.base();
    // Writing the value the entry already resolves to removes the key
    // (upstream keeps default values out of the file).
    let keep_default =
        base.exposure.is_none() && base.effective_exposure(builtin_tools) == exposure;
    let location = match persist_server_patch(&entry, None, Some((exposure, keep_default)))? {
        Some(path) => {
            state.clear_override(name);
            format!(" (saved to {})", path.display())
        }
        None => {
            state.update_override(name, |patch| patch.exposure = Some(exposure));
            " for this session".to_owned()
        }
    };
    manager.registry().register(McpServerEntry {
        config: config_with_exposure(&entry.config, exposure),
        ..entry
    });
    // The exposure lives on the entry, not in the discovery snapshot: a
    // rebuild is what re-registers each bridge with the new reach, so mark
    // the manager dirty for the refresh that follows the command.
    manager.mark_tools_dirty();
    state.recompute(manager);
    Ok(format!(
        "Set the exposure of MCP server \"{name}\" to {}{location}.",
        crate::mcp::manager::exposure_label(exposure)
    ))
}

/// Remove one server for the rest of the session (pir's extension; upstream
/// has no remove action). The file entry is not touched, so `/mcp enable`
/// restores it.
pub(super) async fn remove_server(
    manager: &McpManager,
    state: &McpSessionState,
    name: &str,
) -> Result<String, String> {
    if manager.registry().get(name).is_none() {
        return Err(format!("No MCP server named \"{name}\"."));
    }
    state.update_override(name, |patch| patch.removed = true);
    manager.registry().unregister(name);
    manager.forget_discovered(name);
    manager.disconnect(name).await;
    // `forget_discovered` deliberately leaves the dirty flag alone (its config
    // sync callers run inside a rebuild). This caller is a command: the
    // refresh that follows it must drop the removed server's bridges now.
    manager.mark_tools_dirty();
    state.recompute(manager);
    Ok(format!("Removed MCP server \"{name}\" for this session."))
}

/// Run one parsed action (shared by the subcommands and the manager menu).
pub(super) async fn run_action(
    manager: &McpManager,
    state: &McpSessionState,
    agent_dir: &std::path::Path,
    env_scoped_agent_dir: bool,
    action: McpAction,
    server: Option<&str>,
) -> Result<String, String> {
    match action {
        McpAction::List => {
            if server.is_some() {
                return Err(MCP_USAGE.to_owned());
            }
            Ok(status_text(manager, state).await)
        }
        McpAction::Enable | McpAction::Disable | McpAction::Remove => {
            let Some(name) = server else {
                return Err(format!("Usage: /mcp {} <server>", action.as_str()));
            };
            match action {
                McpAction::Enable => {
                    set_server_enabled(manager, state, agent_dir, env_scoped_agent_dir, name, true)
                        .await
                }
                McpAction::Disable => {
                    set_server_enabled(manager, state, agent_dir, env_scoped_agent_dir, name, false)
                        .await
                }
                _ => remove_server(manager, state, name).await,
            }
        }
        McpAction::Login | McpAction::Logout | McpAction::Reconnect => {
            let servers = command_servers(manager, state).await;
            let ui = state.context().and_then(|context| context.ui_arc());
            let picked = match action {
                McpAction::Reconnect => {
                    pick_server(
                        &servers,
                        server,
                        |server| server.has_connection,
                        |server| server.status.enabled,
                        |server| {
                            matches!(
                                server.status.state,
                                crate::mcp::manager::ConnectionState::Failed { .. }
                                    | crate::mcp::manager::ConnectionState::Disconnected { .. }
                            )
                        },
                        "No enabled MCP server to reconnect.",
                        ui.as_deref(),
                    )
                    .await
                }
                _ => {
                    pick_server(
                        &servers,
                        server,
                        CommandServer::uses_oauth,
                        CommandServer::uses_oauth,
                        |server| {
                            matches!(
                                server.status.state,
                                crate::mcp::manager::ConnectionState::NeedsAuth { .. }
                            )
                        },
                        "No enabled MCP server uses OAuth. Only HTTP servers without an Authorization header do.",
                        ui.as_deref(),
                    )
                    .await
                }
            }?;
            let Some(name) = picked else {
                return Ok(String::new());
            };
            match action {
                McpAction::Login => sign_in_server(manager, state, &name).await,
                McpAction::Logout => sign_out_server(manager, &name).await,
                _ => reconnect_server(manager, state, &name).await,
            }
        }
        // Manager-only menu entries (the TUI handles them directly, upstream
        // `runAction`): a slash invocation can never reach them because
        // [`McpAction::parse`] does not accept their tokens.
        McpAction::Tools
        | McpAction::Exposure
        | McpAction::EnableProject
        | McpAction::DisableProject => Err(MCP_USAGE.to_owned()),
    }
}

/// The UI service when the bound session is the interactive TUI (upstream's
/// `ctx.mode === "tui"` manager path).
pub(super) fn manager_ui(
    state: &McpSessionState,
) -> Option<Arc<dyn crate::plugins::services::UiService>> {
    let context = state.context()?;
    let session = context.session()?;
    if session.mode() != crate::plugins::services::ExtensionMode::Interactive || !session.has_ui() {
        return None;
    }
    context.ui_arc()
}

/// The per-server action list (upstream `serverMenu`, index.ts:860-926).
pub(super) fn server_actions(server: &CommandServer, in_project: bool) -> Vec<McpAction> {
    use crate::mcp::manager::ConnectionState;
    // Upstream order (index.ts:834-857): enable [| enable-project]; or
    // signin, tools, reconnect, signout, exposure, disable [| disable-project].
    if !server.status.enabled {
        let mut actions = vec![McpAction::Enable];
        if in_project {
            actions.push(McpAction::EnableProject);
        }
        return actions;
    }
    let mut actions = Vec::new();
    if matches!(server.status.state, ConnectionState::NeedsAuth { .. }) {
        actions.push(McpAction::Login);
    }
    // Upstream shows the Tools view only for a connected server
    // (`state === "connected" && connection`, index.ts:842-844).
    if matches!(server.status.state, ConnectionState::Connected) {
        actions.push(McpAction::Tools);
    }
    if matches!(
        server.status.state,
        ConnectionState::NeedsAuth { .. }
            | ConnectionState::Failed { .. }
            | ConnectionState::Disconnected { .. }
            | ConnectionState::Connected
    ) {
        actions.push(McpAction::Reconnect);
    }
    if matches!(server.status.state, ConnectionState::Connected) && server.uses_oauth() {
        actions.push(McpAction::Logout);
    }
    actions.push(McpAction::Exposure);
    actions.push(McpAction::Disable);
    if in_project {
        actions.push(McpAction::DisableProject);
    }
    // pir's session-scoped extra, after upstream's items.
    actions.push(McpAction::Remove);
    actions
}

/// The interactive manager (upstream `manage`, index.ts:1000-1009): pick a
/// server, run an action, come back.
///
/// Every wait is a dialog request settled by the TUI's own loop (the manager
/// runs on the session worker, so the input thread keeps running). Returns the
/// last action's message.
pub(super) async fn run_manager(
    manager: &McpManager,
    state: &McpSessionState,
    agent_dir: &std::path::Path,
    env_scoped_agent_dir: bool,
    ui: &dyn crate::plugins::services::UiService,
) -> Result<Option<String>, String> {
    use crate::plugins::services::{DialogOptions, SelectOption};
    let unavailable = || "MCP manager is unavailable.".to_owned();
    let mut last: Option<String> = None;
    loop {
        let mut servers = command_servers(manager, state).await;
        if servers.is_empty() {
            return Ok(Some(status_text(manager, state).await));
        }
        servers.sort_by(|left, right| {
            attention_rank(&left.status.state, left.status.enabled)
                .cmp(&attention_rank(&right.status.state, right.status.enabled))
                .then_with(|| left.name().cmp(right.name()))
        });
        let options: Vec<SelectOption> = servers
            .iter()
            .map(|server| {
                SelectOption::new(
                    format!(
                        "{} — {} · {} · {}",
                        server.name(),
                        server.state_label(),
                        crate::mcp::manager::exposure_label(server.status.exposure),
                        source_label(&server.status.source)
                    ),
                    server.name().to_owned(),
                )
            })
            .collect();
        let Some(name) = ui
            .select("MCP servers", &options, DialogOptions::default())
            .await
            .map_err(|_| unavailable())?
        else {
            return Ok(last);
        };
        // Inner loop: stay on this server until the user goes back.
        loop {
            let Some(server) = command_servers(manager, state)
                .await
                .into_iter()
                .find(|server| server.name() == name)
            else {
                break;
            };
            // Upstream `inProject` (index.ts:832): a GLOBAL server without a
            // project override can be toggled for the trusted project alone.
            // In pir a project entry (a definition or an override) registers
            // the server with a project source, so `GlobalConfig` is exactly
            // "global and not overridden".
            let in_project = state.project_config().is_some()
                && matches!(
                    &server.status.source,
                    crate::mcp::registry::McpServerSource::GlobalConfig(_)
                );
            let mut options: Vec<SelectOption> = server_actions(&server, in_project)
                .into_iter()
                .map(|action| {
                    let label: String = match action {
                        McpAction::Login => "Sign in".to_owned(),
                        McpAction::Logout => "Sign out".to_owned(),
                        McpAction::Reconnect => "Reconnect".to_owned(),
                        McpAction::Enable => "Enable".to_owned(),
                        McpAction::Disable => "Disable".to_owned(),
                        McpAction::Remove => "Remove for this session".to_owned(),
                        McpAction::List => "Status".to_owned(),
                        McpAction::Tools => "Tools".to_owned(),
                        McpAction::Exposure => format!(
                            "Exposure: {}",
                            crate::mcp::manager::exposure_label(server.status.exposure)
                        ),
                        McpAction::EnableProject => "Enable in this project".to_owned(),
                        McpAction::DisableProject => "Disable in this project".to_owned(),
                    };
                    SelectOption::new(label, action.as_str())
                })
                .collect();
            options.push(SelectOption::new("Back", "back"));
            let Some(choice) = ui
                .select(
                    &format!("MCP server {name} — {}", server.state_label()),
                    &options,
                    DialogOptions::default(),
                )
                .await
                .map_err(|_| unavailable())?
            else {
                return Ok(last);
            };
            if choice == "back" {
                break;
            }
            if choice == "exposure" {
                let exposures = [
                    McpExposure::Codemode,
                    McpExposure::Deferred,
                    McpExposure::Direct,
                    McpExposure::Hidden,
                ];
                let exposure_options: Vec<SelectOption> = exposures
                    .iter()
                    .map(|exposure| {
                        let label = crate::mcp::manager::exposure_label(*exposure);
                        SelectOption::new(
                            format!(
                                "{}{}",
                                if *exposure == server.status.exposure {
                                    "✓ "
                                } else {
                                    "  "
                                },
                                label
                            ),
                            label,
                        )
                    })
                    .collect();
                let Some(picked) = ui
                    .select(
                        &format!("Exposure of {name}"),
                        &exposure_options,
                        DialogOptions::default(),
                    )
                    .await
                    .map_err(|_| unavailable())?
                else {
                    continue;
                };
                let Some(exposure) = exposures
                    .iter()
                    .copied()
                    .find(|exposure| crate::mcp::manager::exposure_label(*exposure) == picked)
                else {
                    continue;
                };
                if exposure != server.status.exposure {
                    let message = set_server_exposure(manager, state, &name, exposure)?;
                    ui.notify(crate::plugins::services::NotifyLevel::Info, &message);
                    last = Some(message);
                }
                continue;
            }
            if choice == "tools" {
                // Upstream `showTools` (index.ts:877-899): a read-only view of
                // the connected server's tools, each with its effective
                // exposure. It returns to this server's menu.
                match show_server_tools(ui, &server).await {
                    Ok(()) => {}
                    Err(message) => {
                        ui.notify(crate::plugins::services::NotifyLevel::Error, &message);
                        last = Some(message);
                    }
                }
                continue;
            }
            if choice == "enable-project" || choice == "disable-project" {
                let enabled = choice == "enable-project";
                match set_server_enabled_in_project(manager, state, &name, enabled).await {
                    Ok(message) => {
                        ui.notify(crate::plugins::services::NotifyLevel::Info, &message);
                        last = Some(message);
                    }
                    Err(message) => {
                        ui.notify(crate::plugins::services::NotifyLevel::Error, &message);
                        last = Some(message);
                    }
                }
                continue;
            }
            let Some(action) = McpAction::parse(&choice) else {
                continue;
            };
            match run_action(
                manager,
                state,
                agent_dir,
                env_scoped_agent_dir,
                action,
                Some(&name),
            )
            .await
            {
                Ok(message) if message.is_empty() => {}
                Ok(message) => {
                    ui.notify(crate::plugins::services::NotifyLevel::Info, &message);
                    last = Some(message);
                }
                Err(message) => {
                    ui.notify(crate::plugins::services::NotifyLevel::Error, &message);
                    last = Some(message);
                }
            }
        }
    }
}

/// The `/mcp` command handler.
///
/// No arguments: the interactive manager in the TUI, or the plain status text
/// in print/RPC mode (upstream `ctx.mode === "tui"` vs `formatStatus()`).
/// `login`/`logout`/`reconnect` mirror upstream's subcommands, including the
/// server-picking rules; `list`/`enable`/`disable`/`remove` are pir's
/// session-scoped extras. An unknown action or a third argument reports the
/// upstream usage string.
///
/// Every mutation ends with [`McpSessionState::recompute`], so a disabled or
/// removed server drops its auto-activated discovery tool immediately and an
/// enabled one restores it.
pub(super) async fn run_mcp_command(
    manager: &McpManager,
    state: &McpSessionState,
    agent_dir: &std::path::Path,
    env_scoped_agent_dir: bool,
    args: &str,
) -> crate::extensions::CommandOutcome {
    let outcome = |ok: bool, text: String| crate::extensions::CommandOutcome {
        ok,
        error: Some(text),
    };
    let result = match McpInvocation::parse(args) {
        // Upstream reports the usage via `ctx.ui.notify(MCP_USAGE, "warning")`;
        // the native command channel has one text field plus an ok flag, and a
        // warning is closer to the failure notice than to a success line.
        McpInvocation::Usage => Err(MCP_USAGE.to_owned()),
        McpInvocation::Status => match manager_ui(state) {
            Some(ui) => {
                match run_manager(manager, state, agent_dir, env_scoped_agent_dir, ui.as_ref())
                    .await
                {
                    Ok(Some(text)) => Ok(text),
                    // Closed without a message: print the status so the terminal
                    // keeps a record.
                    Ok(None) => Ok(status_text(manager, state).await),
                    Err(text) => Err(text),
                }
            }
            None => Ok(status_text(manager, state).await),
        },
        McpInvocation::Action(action, server) => {
            run_action(
                manager,
                state,
                agent_dir,
                env_scoped_agent_dir,
                action,
                server.as_deref(),
            )
            .await
        }
    };
    match result {
        // A cancelled picker has nothing to report (upstream's notify is never
        // reached either).
        Ok(text) if text.is_empty() => crate::extensions::CommandOutcome {
            ok: true,
            error: None,
        },
        Ok(text) => outcome(true, text),
        Err(text) => outcome(false, text),
    }
}
