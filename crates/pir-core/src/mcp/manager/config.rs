use super::*;

pub(in crate::mcp) fn source_of(entry: &McpServerEntry) -> String {
    match &entry.source {
        crate::mcp::registry::McpServerSource::GlobalConfig(path)
        | crate::mcp::registry::McpServerSource::ProjectConfig(path) => path.display().to_string(),
        crate::mcp::registry::McpServerSource::Extension(path) => path.clone(),
    }
}

/// Expand `~` and `~/...` to the home directory (upstream `expandHome`).
pub(in crate::mcp) fn expand_home(value: &str) -> String {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    if home.is_empty() {
        return value.to_owned();
    }
    if value == "~" {
        return home;
    }
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return Path::new(&home).join(rest).to_string_lossy().into_owned();
    }
    value.to_owned()
}

/// Resolve a config value (`${VAR}` template or `!command`), erroring when a
/// referenced variable is missing (upstream `resolveConfigValueOrThrow`).
pub(in crate::mcp) fn resolve_value(
    value: &str,
    server: &str,
    field: &str,
) -> Result<String, McpError> {
    match crate::ai::providers::config_value::resolve_config_value(value, None) {
        Some(resolved) => Ok(resolved),
        None => Err(McpError::Config(format!(
            "MCP server \"{server}\" {field} \"{value}\" does not resolve (missing environment variable or failed command)"
        ))),
    }
}

/// Build the stdio spawn options: resolve env values, expand `~`, resolve the
/// working directory (upstream `createDefaultTransport` stdio branch).
pub(in crate::mcp) fn stdio_options(
    config: &McpStdioServerConfig,
    cwd: &Path,
    entry: &McpServerEntry,
) -> Result<crate::mcp::stdio::StdioSpawnOptions, McpError> {
    let mut env = BTreeMap::new();
    for (key, value) in config.env.iter().flatten() {
        env.insert(
            key.clone(),
            resolve_value(value, &entry.name, &format!("env \"{key}\""))?,
        );
    }
    let relative = config
        .cwd
        .as_deref()
        .map(expand_home)
        .unwrap_or_else(|| ".".to_owned());
    let resolved_cwd = if Path::new(&relative).is_absolute() {
        PathBuf::from(relative)
    } else {
        cwd.join(relative)
    };
    Ok(crate::mcp::stdio::StdioSpawnOptions {
        command: expand_home(&config.command),
        args: config
            .args
            .iter()
            .flatten()
            .map(|arg| expand_home(arg))
            .collect(),
        cwd: resolved_cwd,
        env,
        max_message_bytes: crate::mcp::transport::DEFAULT_MAX_MESSAGE_BYTES,
    })
}

/// Resolve the HTTP headers; values that do not resolve are an error
/// (upstream `resolveHeadersOrThrow`).
pub(in crate::mcp) fn resolve_headers(
    config: &McpHttpServerConfig,
    entry: &McpServerEntry,
) -> Result<Vec<(String, String)>, McpError> {
    let mut resolved = Vec::new();
    for (key, value) in config.headers.iter().flatten() {
        resolved.push((
            key.clone(),
            resolve_value(value, &entry.name, &format!("header \"{key}\""))?,
        ));
    }
    Ok(resolved)
}

/// The current token of pi provider `provider` as an explicit agent root
/// resolves it (upstream `modelRegistry.getApiKeyForProvider`), through the
/// same credential chain a model request uses:
///
/// 1. a stored OAuth credential in `<agent_dir>/auth.json`, refreshed through
///    the provider's flow when it expires soon;
/// 2. a stored api-key credential;
/// 3. the provider's `models.json` `apiKey` when nothing is stored;
/// 4. the provider's environment api keys.
///
/// Read on every call (never cached): a provider refresh or `/login` applies
/// to the next MCP connect/re-read. A manager built without an agent root
/// ([`McpManager::without_log`]) has no auth store and resolves only step 4.
pub async fn provider_token_in(agent_dir: &Path, provider: &str) -> Option<String> {
    crate::ai::auth::resolve::resolve_provider_token(agent_dir, provider)
        .await
        .ok()
        .flatten()
}
