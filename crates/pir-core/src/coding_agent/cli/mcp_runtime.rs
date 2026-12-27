#[allow(unused_imports)] // feature-slim builds may name none of the parent items
use super::*;

/// One server's check outcome (`pir mcp check`).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCheckEntry {
    pub name: String,
    /// `stdio` or `http`.
    pub transport: String,
    /// Where the server is configured / registered.
    pub source: String,
    /// `ok` or `failed`.
    pub status: String,
    /// Tool names when the connection succeeded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    /// Whether the server offers resources (upstream `list --json`'s
    /// `resources: true`). They are not listed: listing every one can take
    /// long, so the report only says a server offers them (upstream #10526).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Bounded overall deadline for one server's test-connect (`pir mcp check`).
#[cfg(all(feature = "mcp", feature = "cli"))]
const MCP_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Run a `pir mcp` subcommand: `add`/`remove` edit `mcp.json`; `check` test-
/// connects; `list` reports the upstream per-server surface; `login`/`logout`
/// run and clear the OAuth sign-in. A failed `list` becomes an `Err` here;
/// the binary path uses [`run_mcp_command_code`] for its exact exit status.
#[cfg(feature = "cli")]
pub async fn run_mcp_command(command: McpCommand) -> crate::Result<()> {
    run_mcp_command_with_trust(command, None).await
}

/// [`run_mcp_command`] with the CLI's explicit `--approve`/`--no-approve`
/// override (upstream `projectTrustOverride`). The explicit override wins over
/// the ambient trust store / `PIR_TRUST_PROJECT` order, exactly like the mode
/// hosts' startup gate.
#[cfg(feature = "cli")]
pub async fn run_mcp_command_with_trust(
    command: McpCommand,
    trust_override: Option<bool>,
) -> crate::Result<()> {
    let code = run_mcp_command_code_with_trust(command, trust_override).await?;
    if code != 0 {
        return Err(anyhow::anyhow!("MCP command reported failures"));
    }
    Ok(())
}

/// Render the `pir mcp` subcommand help (the bare-`pir mcp` default, matching
/// upstream: `runMcpCommand` logs its HELP and returns 0 when no subcommand is
/// given — extensions/mcp/cli.ts:189-192). The explicit `pir mcp check` keeps
/// pir's test-connect-all surface.
#[cfg(feature = "cli")]
pub fn render_mcp_help() -> String {
    let mut command = <Cli as clap::CommandFactory>::command();
    // Build the whole tree once: `render_help` on a subcommand otherwise
    // renders from an unbuilt definition (and without bin names, so the usage
    // line would read `mcp …` instead of `pir mcp …`).
    command.build();
    match command.find_subcommand_mut("mcp") {
        Some(mcp) => mcp.clone().render_help().to_string(),
        // The `mcp` subcommand is unconditionally defined; this arm only keeps
        // the helper total instead of panicking on a refactor.
        None => command.render_help().to_string(),
    }
}

/// Run a `pir mcp` subcommand and return its process exit code (upstream
/// `runMcpCommand`'s number return). Only `list` reports failure (exit 1)
/// after printing; `check` keeps its historical always-success status.
#[cfg(feature = "cli")]
pub async fn run_mcp_command_code(command: McpCommand) -> crate::Result<i32> {
    run_mcp_command_code_with_trust(command, None).await
}

/// [`run_mcp_command_code`] with the CLI's explicit trust override. Every
/// config-reading arm (`check`/`list`/`login`/`logout`, and `add`/`remove`'s
/// project-scope diagnostics) uses the SAME resolved boolean, so a
/// `--no-approve` invocation cannot read the project `mcp.json` through the
/// ambient `PIR_TRUST_PROJECT=1` / trust-store fallback.
#[cfg(feature = "cli")]
pub async fn run_mcp_command_code_with_trust(
    command: McpCommand,
    trust_override: Option<bool>,
) -> crate::Result<i32> {
    run_mcp_command_code_in(
        command,
        trust_override,
        &crate::coding_agent::context::agent_dir(),
    )
    .await
}

/// [`run_mcp_command_code_with_trust`] against an EXPLICIT global agent dir.
///
/// The agent dir roots `mcp.json` discovery, the manager's log/OAuth store and
/// the project's trust decision, so a caller that owns its directory (an
/// embedder, or a test that runs several MCP scenarios side by side) states it
/// here instead of pointing the process-wide environment at it. The cwd is
/// still the process cwd: `pir mcp` is a command-line surface for the project
/// the operator is standing in.
#[cfg(feature = "cli")]
pub async fn run_mcp_command_code_in(
    command: McpCommand,
    trust_override: Option<bool>,
    agent_dir: &Path,
) -> crate::Result<i32> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let project_trusted =
        trust_override.unwrap_or_else(|| crate::config::trust::resolve_cwd_trust(&cwd, agent_dir));
    match command {
        McpCommand::Add {
            name,
            url,
            command,
            env,
            cwd,
            header,
            bearer_token_env_var,
            oauth_client_id,
            oauth_client_secret,
            oauth_callback_port,
            oauth_client_name,
            exposure,
            description,
            local,
        } => {
            run_mcp_add(
                McpAddOptions {
                    name,
                    url,
                    command,
                    env,
                    cwd,
                    header,
                    bearer_token_env_var,
                    oauth_client_id,
                    oauth_client_secret,
                    oauth_callback_port,
                    oauth_client_name,
                    exposure,
                    description,
                    local,
                },
                project_trusted,
                agent_dir,
            )?;
            Ok(0)
        }
        McpCommand::Remove { name, local } => {
            run_mcp_remove(&name, local, project_trusted, agent_dir)?;
            Ok(0)
        }
        // The arms below need the `mcp` module (a live client, OAuth), so
        // without the `mcp` feature they are not built; the catch-all reports
        // that honestly instead of dropping the subcommand silently.
        #[cfg(feature = "mcp")]
        McpCommand::Check { server, json } => Ok(if run_mcp_check(
            server.as_deref(),
            json,
            project_trusted,
            agent_dir,
        )
        .await?
        {
            0
        } else {
            1
        }),
        #[cfg(feature = "mcp")]
        McpCommand::List { json } => Ok(if run_mcp_list(json, project_trusted, agent_dir).await? {
            0
        } else {
            1
        }),
        #[cfg(feature = "mcp")]
        McpCommand::Login {
            server,
            local,
            timeout_seconds,
        } => {
            run_mcp_login(&server, local, timeout_seconds, project_trusted, agent_dir).await?;
            Ok(0)
        }
        #[cfg(feature = "mcp")]
        McpCommand::Logout { server, local } => {
            run_mcp_logout(&server, local, project_trusted, agent_dir).await?;
            Ok(0)
        }
        #[cfg(not(feature = "mcp"))]
        _ => Err(anyhow::anyhow!(
            "`pir mcp check`, `pir mcp list`, `pir mcp login` and `pir mcp logout` are unavailable: this build was built without the `mcp` feature"
        )),
    }
}

/// The parsed `pir mcp add` options (upstream `add`, extensions/mcp/cli.ts:277).
#[cfg(feature = "cli")]
struct McpAddOptions {
    name: String,
    url: Option<String>,
    command: Vec<String>,
    env: Vec<String>,
    cwd: Option<String>,
    header: Vec<String>,
    bearer_token_env_var: Option<String>,
    oauth_client_id: Option<String>,
    oauth_client_secret: Option<String>,
    oauth_callback_port: Option<u16>,
    oauth_client_name: Option<String>,
    exposure: Option<String>,
    description: Option<String>,
    local: bool,
}

/// The `pir mcp add` usage line (upstream `add`'s usage error,
/// extensions/mcp/cli.ts:280-281).
#[cfg(feature = "cli")]
const MCP_ADD_USAGE: &str =
    "Usage: pir mcp add <server> [options] (--url <url> | -- <command> [args...])";

/// Parse `KEY=VALUE` pairs of a repeatable option (upstream `parsePairs`,
/// extensions/mcp/cli.ts:254-268): the separator must exist and the key must
/// be non-empty.
#[cfg(feature = "cli")]
fn parse_key_value_pairs(
    option: &str,
    pairs: &[String],
) -> crate::Result<BTreeMap<String, String>> {
    let mut record = BTreeMap::new();
    for pair in pairs {
        let Some(separator) = pair.find('=') else {
            return Err(anyhow::anyhow!(
                "--{option} expects KEY=VALUE, got \"{pair}\"."
            ));
        };
        if separator == 0 {
            return Err(anyhow::anyhow!(
                "--{option} expects KEY=VALUE, got \"{pair}\"."
            ));
        }
        record.insert(
            pair[..separator].to_string(),
            pair[separator + 1..].to_string(),
        );
    }
    Ok(record)
}

/// Resolve the `--exposure` value (upstream `isExposure` +
/// `MCP_EXPOSURE_ALIASES`: `codemode-deferred` is accepted as an alias of
/// `codemode`).
#[cfg(feature = "cli")]
fn parse_mcp_exposure(name: &str, value: &str) -> crate::Result<&'static str> {
    match value.trim() {
        "codemode" | "codemode-deferred" => Ok("codemode"),
        "deferred" => Ok("deferred"),
        "direct" => Ok("direct"),
        "hidden" => Ok("hidden"),
        _ => Err(anyhow::anyhow!(
            "server \"{name}\": exposure must be one of \"codemode\", \"deferred\", \"direct\", \"hidden\""
        )),
    }
}

/// Build the `mcp.json` server entry from the `pir mcp add` options (upstream
/// `add`'s config assembly, extensions/mcp/cli.ts:311-361) and validate it
/// with the same loader rules `pir mcp` reads back (`config::mcp`).
#[cfg(feature = "cli")]
fn build_mcp_add_config(options: &McpAddOptions) -> crate::Result<serde_json::Value> {
    let name = options.name.trim();
    if name.is_empty() {
        return Err(anyhow::anyhow!("{MCP_ADD_USAGE}"));
    }
    // Same server-name contract the loader enforces (`validate_server`): an
    // entry `mcp add` writes must be loadable, not silently dropped on the
    // next start with a validation error.
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(anyhow::anyhow!(
            "server \"{name}\": name must match [A-Za-z0-9_-]+"
        ));
    }
    // Exactly one of `--url` and a `--` command (upstream add: `(url ===
    // undefined) === (command.length === 0)` is a usage error).
    if options.url.is_none() == options.command.is_empty() {
        return Err(anyhow::anyhow!("{MCP_ADD_USAGE}"));
    }
    let exposure = options
        .exposure
        .as_deref()
        .map(|value| parse_mcp_exposure(name, value))
        .transpose()?;
    // Upstream rejects options that belong to the other transport
    // (extensions/mcp/cli.ts:296-304).
    let url_given = options.url.is_some();
    let misplaced = if url_given {
        ["env", "cwd"].into_iter().find(|option| match *option {
            "env" => !options.env.is_empty(),
            _ => options.cwd.is_some(),
        })
    } else {
        [
            "header",
            "bearer-token-env-var",
            "oauth-client-id",
            "oauth-client-secret",
            "oauth-callback-port",
            "oauth-client-name",
        ]
        .into_iter()
        .find(|option| match *option {
            "header" => !options.header.is_empty(),
            "bearer-token-env-var" => options.bearer_token_env_var.is_some(),
            "oauth-client-id" => options.oauth_client_id.is_some(),
            "oauth-client-secret" => options.oauth_client_secret.is_some(),
            "oauth-callback-port" => options.oauth_callback_port.is_some(),
            _ => options.oauth_client_name.is_some(),
        })
    };
    if let Some(option) = misplaced {
        return Err(anyhow::anyhow!(
            "--{option} only applies to {}.",
            if url_given {
                "stdio servers"
            } else {
                "HTTP servers (--url)"
            }
        ));
    }

    let mut config = serde_json::Map::new();
    if let Some(url) = options
        .url
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        // Upstream `validateMcpServerConfig`: the url must parse as http(s).
        let parsed = reqwest::Url::parse(url)
            .map_err(|_| anyhow::anyhow!("server \"{name}\": url must be an http or https URL"))?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(anyhow::anyhow!(
                "server \"{name}\": url must be an http or https URL"
            ));
        }
        let mut headers = parse_key_value_pairs("header", &options.header)?;
        if let Some(bearer) = options
            .bearer_token_env_var
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            headers.insert("Authorization".to_string(), format!("Bearer ${{{bearer}}}"));
        }
        let mut oauth = serde_json::Map::new();
        if let Some(client_id) = options
            .oauth_client_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            oauth.insert("clientId".to_string(), serde_json::json!(client_id));
        }
        if let Some(client_secret) = options
            .oauth_client_secret
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            oauth.insert("clientSecret".to_string(), serde_json::json!(client_secret));
        }
        if let Some(port) = options.oauth_callback_port {
            // Upstream: callbackPort must be a port number (1-65535).
            if port == 0 {
                return Err(anyhow::anyhow!(
                    "server \"{name}\": oauth.callbackPort must be a port number"
                ));
            }
            oauth.insert("callbackPort".to_string(), serde_json::json!(port));
        }
        if let Some(client_name) = options
            .oauth_client_name
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            oauth.insert("clientName".to_string(), serde_json::json!(client_name));
        }
        config.insert("url".to_string(), serde_json::json!(url));
        if !headers.is_empty() {
            config.insert("headers".to_string(), serde_json::json!(headers));
        }
        if !oauth.is_empty() {
            config.insert("oauth".to_string(), serde_json::Value::Object(oauth));
        }
    } else {
        // stdio: the first `--` argument is the executable, the rest are args.
        let mut command = options.command.iter().map(String::as_str);
        let Some(executable) = command.next() else {
            return Err(anyhow::anyhow!("{MCP_ADD_USAGE}"));
        };
        config.insert("command".to_string(), serde_json::json!(executable));
        let args: Vec<&str> = command.collect();
        if !args.is_empty() {
            config.insert("args".to_string(), serde_json::json!(args));
        }
        let env = parse_key_value_pairs("env", &options.env)?;
        if !env.is_empty() {
            config.insert("env".to_string(), serde_json::json!(env));
        }
        if let Some(cwd) = options
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            config.insert("cwd".to_string(), serde_json::json!(cwd));
        }
    }
    if let Some(exposure) = exposure {
        config.insert("exposure".to_string(), serde_json::json!(exposure));
    }
    if let Some(description) = options
        .description
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        config.insert("description".to_string(), serde_json::json!(description));
    }
    let value = serde_json::Value::Object(config);
    // Validate against the shape the MCP loader reads back (rejects unknown
    // fields and per-transport requirements).
    let parsed: crate::config::mcp::McpServerConfig = serde_json::from_value(value.clone())
        .map_err(|error| anyhow::anyhow!("server \"{name}\": {error}"))?;
    if let Some(problem) = crate::config::mcp::validate_server(name, &parsed) {
        return Err(anyhow::anyhow!("{problem}"));
    }
    Ok(value)
}

/// The `mcpServers` member of a parsed `mcp.json` root, in the upstream
/// wrapper shape (extensions/mcp/config.ts `editMcpServers`, :228-242).
/// pir's writers emit this shape so upstream pi can read pir's files.
///
/// A legacy pir flat map (a root object without `mcpServers`) is migrated
/// in place: its top-level entries move under `mcpServers`, so pir's older
/// files keep working and upgrade to the interop shape on the next edit.
/// Any other top-level content is kept verbatim.
fn mcp_servers_member<'a>(
    root: &'a mut serde_json::Value,
    path: &std::path::Path,
) -> crate::Result<&'a mut serde_json::Map<String, serde_json::Value>> {
    let Some(map) = root.as_object_mut() else {
        return Err(anyhow::anyhow!(
            "{}: expected an object with an \"mcpServers\" object",
            path.display()
        ));
    };
    if let Some(existing) = map.get("mcpServers") {
        if !existing.is_object() {
            return Err(anyhow::anyhow!(
                "{}: expected an object with an \"mcpServers\" object",
                path.display()
            ));
        }
    } else {
        // Legacy flat map (or an empty file): migrate the top-level entries
        // under the `mcpServers` key. An entry literally named `mcpServers`
        // cannot exist in the legacy shape (the loader treats that key as the
        // wrapper marker), so this is lossless.
        let legacy = std::mem::take(map);
        map.insert("mcpServers".to_string(), serde_json::Value::Object(legacy));
    }
    match map
        .get_mut("mcpServers")
        .and_then(serde_json::Value::as_object_mut)
    {
        Some(servers) => Ok(servers),
        // Unreachable in practice: the key was either validated as an object
        // or inserted above, but no panics.
        None => Err(anyhow::anyhow!(
            "{}: expected an object with an \"mcpServers\" object",
            path.display()
        )),
    }
}

/// Insert or replace one server entry in an `mcp.json` (upstream
/// `addMcpServerConfig`, extensions/mcp/config.ts:194-210): the file is
/// created when missing, other content is kept, and the return value reports
/// whether an entry was replaced. The file is written in the upstream
/// `{ "mcpServers": { … } }` wrapper shape (a legacy pir flat map is
/// migrated). Public for tests/.
#[doc(hidden)]
pub fn mcp_config_upsert(
    path: &std::path::Path,
    name: &str,
    config: &serde_json::Value,
) -> crate::Result<bool> {
    // Read-modify-write under the shared settings-file lock: two concurrent
    // `pir mcp add` invocations (or an add racing a remove) must not drop each
    // other's entries. The atomic temp-file replace below keeps lock-free
    // readers from observing a torn file. Create the parent first so the lock
    // file itself can be created for a first-ever write.
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::config::settings::with_settings_file_lock(path, || {
        let mut root: serde_json::Value = match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(text.trim_start_matches('\u{feff}'))
                .map_err(|error| anyhow::anyhow!("{}: {}", path.display(), error))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                serde_json::Value::Object(serde_json::Map::new())
            }
            // An existing file that cannot be read (permissions, invalid UTF-8,
            // a directory) must not be silently replaced with only this entry:
            // that would destroy every server the user configured.
            Err(error) => return Err(anyhow::anyhow!("cannot read {}: {error}", path.display())),
        };
        let servers = mcp_servers_member(&mut root, path)?;
        let replaced = servers.contains_key(name);
        servers.insert(name.to_string(), config.clone());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Upstream `editMcpServers` writes with the file's own indentation,
        // defaulting to two spaces (serde_json's pretty printer). `mcp.json`
        // can carry bearer tokens/headers, so a newly created file is
        // private (`0o600` on Unix) like `auth.json`; an existing file keeps
        // its mode.
        crate::config::settings::write_private_text_atomic(
            path,
            &format!("{}\n", serde_json::to_string_pretty(&root)?),
        )?;
        Ok(replaced)
    })
}

/// Remove one server entry from an `mcp.json` (upstream
/// `removeMcpServerConfig`, extensions/mcp/config.ts:212-222): `false` when
/// the file does not define the name. Reads the upstream `mcpServers`
/// wrapper shape and migrates a legacy pir flat map like
/// [`mcp_config_upsert`]. Public for tests/.
#[doc(hidden)]
pub fn mcp_config_remove(path: &std::path::Path, name: &str) -> crate::Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    crate::config::settings::with_settings_file_lock(path, || {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            // The file disappeared between the existence probe and the
            // locked read: there is nothing left to remove.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let mut root: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .map_err(|error| anyhow::anyhow!("{}: {}", path.display(), error))?;
        let servers = mcp_servers_member(&mut root, path)?;
        if servers.remove(name).is_none() {
            return Ok(false);
        }
        crate::config::settings::write_private_text_atomic(
            path,
            &format!("{}\n", serde_json::to_string_pretty(&root)?),
        )?;
        Ok(true)
    })
}

/// `pir mcp add <server> [options] (--url <url> | -- <command> [args...])`
/// (upstream `add`, extensions/mcp/cli.ts:277-391).
#[cfg(feature = "cli")]
#[allow(clippy::too_many_lines)]
fn run_mcp_add(
    options: McpAddOptions,
    project_trusted: bool,
    agent_dir: &Path,
) -> crate::Result<()> {
    let name = options.name.trim().to_string();
    let config = build_mcp_add_config(&options)?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let path = if options.local {
        crate::config::mcp::project_mcp_path(&cwd)
    } else {
        crate::config::mcp::global_mcp_path(agent_dir)
    };
    let scope = if options.local { "project" } else { "global" };
    let replaced = mcp_config_upsert(&path, &name, &config)
        .map_err(|error| anyhow::anyhow!("Could not update {}: {error}", path.display()))?;
    println!(
        "{} {scope} MCP server \"{name}\" in {}.",
        if replaced { "Replaced" } else { "Added" },
        path.display()
    );
    if options.local && !project_trusted {
        println!(
            "The project is not trusted, so {} is ignored until you start pir in the project and trust it.",
            path.display()
        );
    }
    // HTTP servers without an Authorization header may use OAuth (upstream
    // `mayNeedSignIn`).
    let has_authorization_header = config
        .get("headers")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|headers| {
            headers
                .keys()
                .any(|header| header.eq_ignore_ascii_case("authorization"))
        });
    let may_need_sign_in = config.get("url").is_some() && !has_authorization_header;
    println!(
        "Check it with: pir mcp list{}",
        if may_need_sign_in {
            format!(". If it requires sign-in: pir mcp login {name}")
        } else {
            String::new()
        }
    );
    Ok(())
}

/// `pir mcp remove <server> [-l]` (upstream `remove`,
/// extensions/mcp/cli.ts:396-435).
#[cfg(feature = "cli")]
fn run_mcp_remove(
    name: &str,
    local: bool,
    _project_trusted: bool,
    agent_dir: &Path,
) -> crate::Result<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow::anyhow!("Usage: pir mcp remove <server> [-l]"));
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let path = if local {
        crate::config::mcp::project_mcp_path(&cwd)
    } else {
        crate::config::mcp::global_mcp_path(agent_dir)
    };
    let scope = if local { "project" } else { "global" };
    let removed = mcp_config_remove(&path, name)
        .map_err(|error| anyhow::anyhow!("Could not update {}: {error}", path.display()))?;
    if removed {
        println!(
            "Removed {scope} MCP server \"{name}\" from {}.",
            path.display()
        );
        return Ok(());
    }
    // Upstream points at the config file that DOES define the server when the
    // requested scope does not (extensions/mcp/cli.ts:423-433).
    // The hint is a READ-ONLY lookup of the other scope; it must see the
    // project file even when the project is untrusted (execution is still
    // gated elsewhere). Otherwise a remove in the wrong scope cannot name the
    // defining file at all.
    let other = crate::config::mcp::load_mcp_configs(agent_dir, &cwd, true)
        .into_iter()
        .find(|loaded| loaded.path != path && loaded.servers.contains_key(name));
    let hint = other
        .map(|loaded| {
            let other_scope = if loaded.path == crate::config::mcp::project_mcp_path(&cwd) {
                "project"
            } else {
                "global"
            };
            format!(
                " It is defined in {}{}.",
                loaded.path.display(),
                if other_scope == "project" {
                    "; use --local"
                } else {
                    "; omit --local"
                }
            )
        })
        .unwrap_or_default();
    Err(anyhow::anyhow!(
        "No {scope} MCP server named \"{name}\" in {}.{hint}",
        path.display()
    ))
}

/// The interactive sign-in prompt (upstream `waitForRedirectUrl`,
/// `extensions/mcp/cli.ts:584`): reads the pasted redirect URL in a
/// terminal; without one, only the browser callback or the timeout finishes
/// the sign-in.
#[cfg(all(feature = "mcp", feature = "cli"))]
struct McpCliSignInPrompt {
    interactive: bool,
}

#[cfg(all(feature = "mcp", feature = "cli"))]
impl McpCliSignInPrompt {
    fn new() -> Self {
        use std::io::IsTerminal;
        Self {
            interactive: std::io::stdin().is_terminal(),
        }
    }
}

#[cfg(all(feature = "mcp", feature = "cli"))]
impl crate::mcp::oauth::McpSignInPrompt for McpCliSignInPrompt {
    fn show_authorization_url(&self, url: &str) {
        println!("{url}");
        crate::ai::auth::oauth::open_browser(url);
    }

    fn prompt_for_redirect_url(&self) -> crate::mcp::oauth::PromptFuture<'_> {
        if !self.interactive {
            // Without a terminal there is nothing to paste into; the browser
            // callback or the sign-in timeout finishes the flow.
            return Box::pin(std::future::pending());
        }
        Box::pin(async {
            tokio::task::spawn_blocking(|| {
                use std::io::BufRead;
                eprint!(
                    "If the browser cannot reach this machine, paste the URL it was redirected to: "
                );
                let mut line = String::new();
                match std::io::stdin().lock().read_line(&mut line) {
                    Ok(0) => None,
                    Ok(_) => Some(line.trim().to_string()),
                    Err(_) => None,
                }
            })
            .await
            .ok()
            .flatten()
        })
    }
}

/// Levenshtein distance, to suggest a configured server name for a mistyped
/// one (upstream `editDistance`, `extensions/mcp/cli.ts:276-286`).
#[cfg(all(feature = "mcp", feature = "cli"))]
fn mcp_edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, a_char) in a.chars().enumerate() {
        let mut current = vec![i + 1];
        for (j, b_char) in b.iter().enumerate() {
            current.push(
                (previous[j + 1] + 1)
                    .min(current[j] + 1)
                    .min(previous[j] + usize::from(a_char != *b_char)),
            );
        }
        previous = current;
    }
    previous[b.len()]
}

/// The "No MCP server named" error shared by login/logout, suggesting a
/// configured name within edit distance 2 (upstream `extensions/mcp/cli.ts:237-243`).
#[cfg(all(feature = "mcp", feature = "cli"))]
fn mcp_missing_server_error(server: &str, configured: &[String], note: &str) -> anyhow::Error {
    let suggestion = configured
        .iter()
        .find(|candidate| mcp_edit_distance(candidate, server) <= 2)
        .map(|candidate| format!(" Did you mean \"{candidate}\"?"))
        .unwrap_or_default();
    anyhow::anyhow!(
        "No MCP server named \"{server}\".{suggestion}{note} Configured: {}.",
        if configured.is_empty() {
            "none".to_owned()
        } else {
            configured.join(", ")
        }
    )
}

/// A user-facing label for where a server was defined (upstream
/// `entry.source`, which is the config file path or extension source).
#[cfg(all(feature = "mcp", feature = "cli"))]
fn mcp_source_label(source: &crate::mcp::registry::McpServerSource) -> String {
    use crate::mcp::registry::McpServerSource;
    match source {
        McpServerSource::GlobalConfig(path) | McpServerSource::ProjectConfig(path) => {
            path.display().to_string()
        }
        McpServerSource::Extension(name) => format!("extension \"{name}\""),
    }
}

/// `pir mcp login <server> [-l] [--timeout <seconds>]` (upstream `login`,
/// `extensions/mcp/cli.ts:221-265`): connect first (a stored refresh token
/// may already suffice), run the OAuth flow when the server demands a
/// sign-in, then reconnect and report the tool count.
#[cfg(all(feature = "mcp", feature = "cli"))]
async fn run_mcp_login(
    server: &str,
    local: bool,
    timeout_seconds: u64,
    project_trusted: bool,
    agent_dir: &Path,
) -> crate::Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let manager = crate::mcp::manager::McpManager::new(agent_dir, &cwd);
    let config_errors = manager.load_config_files(agent_dir, project_trusted);
    let Some(entry) = manager.registry().get(server) else {
        let configured: Vec<String> = manager
            .registry()
            .list()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        let note = if config_errors.is_empty() {
            String::new()
        } else {
            format!(" ({})", config_errors.join("; "))
        };
        return Err(mcp_missing_server_error(server, &configured, &note));
    };
    // `-l` signs in only a server defined in the project config (upstream
    // cli.ts:244-247).
    if local
        && !matches!(
            entry.source,
            crate::mcp::registry::McpServerSource::ProjectConfig(_)
        )
    {
        return Err(anyhow::anyhow!(
            "MCP server \"{server}\" is defined in {}, not in the project; omit --local.",
            mcp_source_label(&entry.source)
        ));
    }
    if let Some(provider) = crate::mcp::oauth::auth_provider(&entry.config) {
        return Err(anyhow::anyhow!(
            "MCP server \"{server}\" uses the credentials of provider \"{provider}\". Run /login {provider} in pir."
        ));
    }
    let Some(url) = crate::mcp::oauth::oauth_server_url(&entry.config) else {
        return Err(anyhow::anyhow!(
            "MCP server \"{server}\" does not use OAuth. Only HTTP servers without an Authorization header do."
        ));
    };
    let url = url.to_owned();

    // Connecting first answers whether a sign-in is needed (upstream cli.ts:532).
    match manager.check_server(server, MCP_CHECK_TIMEOUT).await {
        Ok(tools) => {
            println!(
                "Already signed in to MCP server \"{server}\" ({} tools).",
                tools.len()
            );
            manager.shutdown().await;
            return Ok(());
        }
        Err(crate::mcp::McpError::LoginRequired { .. }) => {}
        Err(error) if crate::mcp::oauth::is_authorization_required(&error) => {}
        Err(error) => {
            manager.shutdown().await;
            return Err(anyhow::anyhow!(
                "MCP server \"{server}\" failed to connect: {error}"
            ));
        }
    }

    let crate::config::mcp::McpServerConfig::Http(http) = &entry.config else {
        return Err(anyhow::anyhow!(
            "MCP server \"{server}\" does not use OAuth. Only HTTP servers without an Authorization header do."
        ));
    };
    let settings = crate::mcp::oauth::McpOAuthSettings::from_config(http, server)
        .map_err(|error| anyhow::anyhow!("MCP server \"{server}\": {error}"))?;
    let store = manager.oauth_store().for_server(server, &url);
    let prompt = McpCliSignInPrompt::new();
    println!("Sign in to MCP server \"{server}\" in your browser:");
    let result = crate::mcp::oauth::sign_in(
        &store,
        &settings,
        &url,
        None,
        &prompt,
        std::time::Duration::from_secs(timeout_seconds),
    )
    .await;
    match result {
        Ok(()) => {}
        Err(crate::mcp::oauth::McpOAuthError::Cancelled) => {
            manager.shutdown().await;
            return Err(anyhow::anyhow!(
                "Sign-in to MCP server \"{server}\" was cancelled or not completed within {timeout_seconds} seconds."
            ));
        }
        Err(error) => {
            manager.shutdown().await;
            return Err(anyhow::anyhow!(
                "Sign-in to MCP server \"{server}\" failed: {error}"
            ));
        }
    }

    match manager.check_server(server, MCP_CHECK_TIMEOUT).await {
        Ok(tools) => {
            println!(
                "Signed in to MCP server \"{server}\" ({} tools).",
                tools.len()
            );
        }
        Err(error) => {
            manager.shutdown().await;
            return Err(anyhow::anyhow!("Signed in, but {error}"));
        }
    }
    manager.shutdown().await;
    Ok(())
}

/// `pir mcp logout <server> [-l]` (upstream `logout`): delete the stored
/// OAuth credentials of the server.
#[cfg(all(feature = "mcp", feature = "cli"))]
async fn run_mcp_logout(
    server: &str,
    local: bool,
    project_trusted: bool,
    agent_dir: &Path,
) -> crate::Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let manager = crate::mcp::manager::McpManager::new(agent_dir, &cwd);
    let config_errors = manager.load_config_files(agent_dir, project_trusted);
    let Some(entry) = manager.registry().get(server) else {
        let configured: Vec<String> = manager
            .registry()
            .list()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        let note = if config_errors.is_empty() {
            String::new()
        } else {
            format!(" ({})", config_errors.join("; "))
        };
        return Err(mcp_missing_server_error(server, &configured, &note));
    };
    if local
        && !matches!(
            entry.source,
            crate::mcp::registry::McpServerSource::ProjectConfig(_)
        )
    {
        return Err(anyhow::anyhow!(
            "MCP server \"{server}\" is defined in {}, not in the project; omit --local.",
            mcp_source_label(&entry.source)
        ));
    }
    if let Some(provider) = crate::mcp::oauth::auth_provider(&entry.config) {
        return Err(anyhow::anyhow!(
            "MCP server \"{server}\" uses the credentials of provider \"{provider}\". Run /logout {provider} in pir."
        ));
    }
    let Some(url) = crate::mcp::oauth::oauth_server_url(&entry.config) else {
        return Err(anyhow::anyhow!(
            "MCP server \"{server}\" does not use OAuth. Only HTTP servers without an Authorization header do."
        ));
    };
    let removed = manager
        .oauth_store()
        .for_server(server, url)
        .remove()
        .await
        .map_err(|error| anyhow::anyhow!("Could not update the MCP OAuth credentials: {error}"))?;
    if removed {
        println!("Signed out of MCP server \"{server}\".");
    } else {
        println!("No stored credentials for MCP server \"{server}\".");
    }
    Ok(())
}

/// `pir mcp check [server] [--json]`.
///
/// Answers whether every checked server connected: `Ok(true)` when they all
/// did, `Ok(false)` when any is `failed` — the same contract `pir mcp list`
/// already had (`run_mcp_list`), so `pir mcp check && use-the-servers` cannot
/// run on a store whose only server just failed. A disabled server is not a
/// failure (it is not expected to connect).
#[cfg(all(feature = "mcp", feature = "cli"))]
async fn run_mcp_check(
    only: Option<&str>,
    json: bool,
    project_trusted: bool,
    agent_dir: &Path,
) -> crate::Result<bool> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let manager = crate::mcp::manager::McpManager::new(agent_dir, &cwd);
    manager.load_config_files(agent_dir, project_trusted);

    let mut names: Vec<String> = manager
        .registry()
        .list()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    names.sort();
    if let Some(only) = only {
        names.retain(|name| name == only);
        if names.is_empty() {
            return Err(anyhow::anyhow!("MCP server \"{only}\" is not configured"));
        }
    }
    if names.is_empty() {
        if json {
            println!("[]");
        } else {
            // Upstream `pi mcp` (extensions/mcp/cli.ts): the agent-dir path is
            // RESOLVED, so a redirected PIR_AGENT_DIR is named correctly, and
            // the project scope keeps upstream's relative spelling.
            println!(
                "No MCP servers configured. Add them to {} or .pi/mcp.json.",
                crate::config::mcp::global_mcp_path(agent_dir).display()
            );
        }
        return Ok(true);
    }

    let mut entries: Vec<McpCheckEntry> = Vec::new();
    for name in names {
        let Some(entry) = manager.registry().get(&name) else {
            continue;
        };
        let transport = match &entry.config {
            crate::config::mcp::McpServerConfig::Stdio(_) => "stdio",
            crate::config::mcp::McpServerConfig::Http(_) => "http",
        };
        let source = match &entry.source {
            crate::mcp::registry::McpServerSource::GlobalConfig(path)
            | crate::mcp::registry::McpServerSource::ProjectConfig(path) => {
                path.display().to_string()
            }
            crate::mcp::registry::McpServerSource::Extension(path) => path.clone(),
        };
        if !entry.config.is_enabled() {
            entries.push(McpCheckEntry {
                name,
                transport: transport.to_owned(),
                source,
                status: "disabled".to_owned(),
                tools: Vec::new(),
                resources: None,
                error: None,
            });
            continue;
        }
        match manager.check_server_report(&name, MCP_CHECK_TIMEOUT).await {
            Ok((tools, has_resources)) => entries.push(McpCheckEntry {
                name,
                transport: transport.to_owned(),
                source,
                status: "ok".to_owned(),
                tools,
                // Upstream reports the flag as `true` only for servers that
                // offer resources; servers without them omit the field.
                resources: has_resources.then_some(true),
                error: None,
            }),
            Err(error) => entries.push(McpCheckEntry {
                name,
                transport: transport.to_owned(),
                source,
                status: "failed".to_owned(),
                tools: Vec::new(),
                resources: None,
                error: Some(error.to_string()),
            }),
        }
    }
    // Shut down any connections the check opened.
    manager.shutdown().await;

    // A `failed` server is the verdict the exit code carries (a `disabled` one
    // is not: it was never expected to connect).
    let all_connected = !entries.iter().any(|entry| entry.status == "failed");
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".to_owned())
        );
        return Ok(all_connected);
    }
    for entry in &entries {
        match entry.status.as_str() {
            "ok" => {
                println!(
                    "{} ({}): ok, {} tools",
                    entry.name,
                    entry.transport,
                    entry.tools.len()
                );
                for tool in &entry.tools {
                    println!("  - {tool}");
                }
                // Upstream logs "  offers resources" instead of the counts it
                // used to fetch while connecting (upstream #10526).
                if entry.resources == Some(true) {
                    println!("  offers resources");
                }
            }
            "disabled" => {
                println!("{} ({}): disabled", entry.name, entry.transport);
            }
            _ => {
                println!(
                    "{} ({}): failed: {}",
                    entry.name,
                    entry.transport,
                    entry.error.clone().unwrap_or_default()
                );
            }
        }
    }
    Ok(all_connected)
}

/// One server row of `pir mcp list` (upstream `ServerReport`,
/// extensions/mcp/cli.ts:91-107).
#[cfg(all(feature = "mcp", feature = "cli"))]
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct McpListEntry {
    name: String,
    /// `global`, `project`, or `extension`.
    scope: String,
    /// The config file (or extension path) that defines the entry.
    source: String,
    /// The project `mcp.json` overriding a global entry (upstream `override`).
    #[serde(rename = "override", skip_serializing_if = "Option::is_none")]
    override_path: Option<String>,
    enabled: bool,
    exposure: String,
    /// `command args` for stdio, the URL for HTTP.
    transport: String,
    /// The pi provider whose token the server receives, from `auth.provider`
    /// (upstream `ServerReport.authProvider`, #11791).
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_provider: Option<String>,
    /// `disabled`, `connected`, `needs-auth`, `disconnected`, `closed`, or
    /// `failed` (upstream `ServerState`).
    state: String,
    tools: Vec<String>,
    /// Tools whose exposure differs from the server's (upstream
    /// `toolExposure`).
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_exposure: Option<BTreeMap<String, String>>,
    /// Present only when the server offers resources.
    #[serde(skip_serializing_if = "Option::is_none")]
    resources: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// The `pir mcp list --json` document (upstream `{servers, errors, note?}`,
/// extensions/mcp/cli.ts:477-485).
#[cfg(all(feature = "mcp", feature = "cli"))]
#[derive(serde::Serialize)]
struct McpListOutput {
    servers: Vec<McpListEntry>,
    errors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

/// `pir mcp list [--json]` (upstream `list`, extensions/mcp/cli.ts:434-514):
/// per server report the scope, exposure, transport, connection state, tools,
/// tool-level exposure overrides, resources, and error. Returns whether the
/// listing succeeded (false = exit 1): a config-file error or any enabled
/// server that is not connected fails the command.
#[cfg(all(feature = "mcp", feature = "cli"))]
async fn run_mcp_list(json: bool, project_trusted: bool, agent_dir: &Path) -> crate::Result<bool> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let manager = crate::mcp::manager::McpManager::new(agent_dir, &cwd);
    let config_errors = manager.load_config_files(agent_dir, project_trusted);
    let project_config = crate::config::mcp::project_mcp_path(&cwd);
    let untrusted_note = (!project_trusted && project_config.exists()).then(|| {
        format!(
            "{} is ignored because the project is not trusted. Start pir in the project to trust it.",
            project_config.display()
        )
    });

    let mut entries = manager.registry().list();
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    // Names the trusted project file overrides (upstream `entry.override`):
    // the loader merges them into the project-sourced entry, so the report
    // names the file for the registry entries that came FROM it as overrides.
    let project_overrides: BTreeSet<String> = if project_trusted {
        crate::config::mcp::project_override_names(&project_config)
    } else {
        BTreeSet::new()
    };
    let mut reports: Vec<McpListEntry> = Vec::with_capacity(entries.len());
    let mut failed = !config_errors.is_empty();
    for entry in entries {
        let enabled = entry.config.is_enabled();
        // Upstream `list` reports the configured exposure, defaulting to
        // codemode (extensions/mcp/cli.ts:450).
        let base_exposure = entry
            .config
            .base()
            .exposure
            .unwrap_or(crate::config::mcp::McpExposure::Codemode);
        let (scope, source) = match &entry.source {
            crate::mcp::registry::McpServerSource::GlobalConfig(path) => {
                ("global", path.display().to_string())
            }
            crate::mcp::registry::McpServerSource::ProjectConfig(path) => {
                ("project", path.display().to_string())
            }
            crate::mcp::registry::McpServerSource::Extension(path) => ("extension", path.clone()),
        };
        let transport = match &entry.config {
            crate::config::mcp::McpServerConfig::Stdio(config) => {
                let mut command = config.command.clone();
                if let Some(args) = &config.args {
                    for arg in args {
                        command.push(' ');
                        command.push_str(arg);
                    }
                }
                command
            }
            crate::config::mcp::McpServerConfig::Http(config) => config.url.clone(),
        };
        let mut state = "disabled".to_owned();
        let mut tools: Vec<String> = Vec::new();
        let mut resources = None;
        let mut error = None;
        if enabled {
            match manager
                .check_server_report(&entry.name, MCP_CHECK_TIMEOUT)
                .await
            {
                Ok((names, has_resources)) => {
                    state = "connected".to_owned();
                    tools = names;
                    resources = has_resources.then_some(true);
                }
                Err(check_error) => {
                    failed = true;
                    let states = manager.connection_states().await;
                    let connection_state = states.get(&entry.name);
                    state = match connection_state {
                        Some(crate::mcp::manager::ConnectionState::NeedsAuth { .. }) => {
                            "needs-auth".to_owned()
                        }
                        Some(crate::mcp::manager::ConnectionState::Disconnected { .. }) => {
                            "disconnected".to_owned()
                        }
                        Some(crate::mcp::manager::ConnectionState::Closed) => "closed".to_owned(),
                        _ => "failed".to_owned(),
                    };
                    // The state carries the connect/sign-in failure; fall
                    // back to the check's own error text.
                    error = connection_state
                        .and_then(crate::mcp::manager::ConnectionState::error)
                        .map(str::to_owned)
                        .or_else(|| Some(check_error.to_string()));
                }
            }
        }
        let tool_exposure = if tools.is_empty() {
            None
        } else {
            let overrides: BTreeMap<String, String> = tools
                .iter()
                .filter_map(|tool| {
                    let exposure = crate::mcp::registry::get_mcp_tool_exposure(&entry.config, tool);
                    (exposure != base_exposure).then(|| {
                        (
                            tool.clone(),
                            crate::mcp::manager::exposure_label(exposure).to_owned(),
                        )
                    })
                })
                .collect();
            (!overrides.is_empty()).then_some(overrides)
        };
        reports.push(McpListEntry {
            name: entry.name.clone(),
            scope: scope.to_owned(),
            source,
            // Only a project-sourced entry whose project file body is an
            // override can be one: a full project definition and a text
            // extension registration never report an override (upstream
            // `readConfigFile` sets `override` only on the merged base entry).
            override_path: (matches!(
                &entry.source,
                crate::mcp::registry::McpServerSource::ProjectConfig(_)
            ) && project_overrides.contains(&entry.name))
            .then(|| project_config.display().to_string()),
            enabled,
            exposure: crate::mcp::manager::exposure_label(base_exposure).to_owned(),
            transport,
            auth_provider: crate::mcp::oauth::auth_provider(&entry.config).map(str::to_owned),
            state,
            tools,
            tool_exposure,
            resources,
            error,
        });
    }
    manager.shutdown().await;

    if json {
        let output = McpListOutput {
            servers: reports,
            errors: config_errors,
            note: untrusted_note,
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&output)
                .unwrap_or_else(|_| "{\"servers\":[],\"errors\":[]}".to_owned())
        );
        return Ok(!failed);
    }
    if reports.is_empty() && config_errors.is_empty() {
        println!(
            "No MCP servers configured. Add them to {} or .pi/mcp.json.",
            crate::config::mcp::global_mcp_path(agent_dir).display()
        );
    }
    for report in &reports {
        let state = if report.state == "connected" {
            format!(
                "connected, {} tool{}",
                report.tools.len(),
                if report.tools.len() == 1 { "" } else { "s" }
            )
        } else if report.state == "needs-auth" {
            "needs sign-in".to_owned()
        } else {
            report.state.clone()
        };
        println!(
            "{}: {} ({}, {})",
            report.name, state, report.exposure, report.scope
        );
        println!("  {}", report.transport);
        if let Some(override_path) = &report.override_path {
            println!("  project override: {override_path}");
        }
        if report.state == "needs-auth" {
            match &report.auth_provider {
                Some(provider) => println!("  sign in with: /login {provider} in pir"),
                None => println!("  sign in with: pir mcp login {}", report.name),
            }
        }
        if !report.tools.is_empty() {
            let tools = report
                .tools
                .iter()
                .map(
                    |tool| match report.tool_exposure.as_ref().and_then(|map| map.get(tool)) {
                        Some(exposure) => format!("{tool} [{exposure}]"),
                        None => tool.clone(),
                    },
                )
                .collect::<Vec<_>>()
                .join(", ");
            println!("  tools: {tools}");
        }
        if report.resources == Some(true) {
            println!("  offers resources");
        }
        if let Some(error) = &report.error {
            for line in error.lines() {
                println!("  {line}");
            }
        }
    }
    for config_error in &config_errors {
        println!("config error: {config_error}");
    }
    if let Some(note) = &untrusted_note {
        println!("{note}");
    }
    Ok(!failed)
}
