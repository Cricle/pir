//! The `pir auth` command implementations (upstream surface: `pi auth check`,
//! `pi auth print-api-key` from `cli/auth-command.ts`, plus the `/login`
//! `/logout` orchestration from `core/model-runtime.ts` exposed as
//! subcommands — pir has no interactive TUI login selector yet).

use std::collections::BTreeMap;
use std::io::BufRead;
use std::sync::Arc;

use super::interaction::{AuthEvent, AuthInteraction, AuthPrompt, LoginOptions};
use super::oauth::OAuthCredential;
use super::resolve::{login_and_store, oauth_flow_for, refresh_stored_oauth_credential};
use super::storage::{FileAuthStorage, StoredCredential};
use super::{resolve_stored_auth, stored_status, StoredAuthStatus};
use crate::ai::auth::{env_api_keys, ApiKeyAuth, EnvAuthContext};
use crate::ai::error::{AiError, AiResult};
use crate::ai::provider::{ModelsRefreshOptions, ProviderRegistry};
use crate::plugins::services::{native_provider_auth_hooks, ProviderAuthError};

/// Interactive stdin/stderr login interaction (upstream's interactive-mode
/// prompts; pir reads stdin lines).
struct CliInteraction {
    opener: fn(&str),
}

impl CliInteraction {
    pub fn new() -> Self {
        Self {
            opener: super::oauth::open_browser,
        }
    }

    fn read_line() -> AiResult<String> {
        let mut line = String::new();
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        let bytes = lock.read_line(&mut line).map_err(AiError::Io)?;
        if bytes == 0 {
            return Err(AiError::Authentication("Login cancelled".to_string()));
        }
        Ok(line.trim().to_string())
    }
}

impl Default for CliInteraction {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthInteraction for CliInteraction {
    fn prompt<'a>(
        &'a self,
        prompt: AuthPrompt,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AiResult<String>> + Send + 'a>> {
        Box::pin(async move {
            match prompt {
                AuthPrompt::Text { message, .. }
                | AuthPrompt::Secret { message, .. }
                | AuthPrompt::ManualCode { message, .. } => {
                    eprintln!("{message}");
                    Self::read_line()
                }
                AuthPrompt::Select { message, options } => {
                    eprintln!("{message}");
                    for (index, option) in options.iter().enumerate() {
                        eprintln!("  {}. {}", index + 1, option.label);
                    }
                    let input = Self::read_line()?;
                    let index: usize = input
                        .parse::<usize>()
                        .ok()
                        .and_then(|one_based| one_based.checked_sub(1))
                        .ok_or_else(|| {
                            AiError::Authentication(format!("invalid selection: {input}"))
                        })?;
                    options
                        .get(index)
                        .map(|option| option.id.clone())
                        .ok_or_else(|| {
                            AiError::Authentication(format!("selection out of range: {input}"))
                        })
                }
            }
        })
    }

    fn notify(&self, event: AuthEvent) {
        match event {
            AuthEvent::Info { message, links } => {
                eprintln!("{}", crate::text::replace_control_characters(&message));
                for link in links {
                    let url = crate::ai::auth::oauth::display_url_or_text(&link.url);
                    match link.label {
                        Some(label) => eprintln!(
                            "  {}: {url}",
                            crate::text::replace_control_characters(&label)
                        ),
                        None => eprintln!("  {url}"),
                    }
                }
            }
            AuthEvent::AuthUrl { url, instructions } => {
                // Only web URLs are opened and printed (upstream login dialog).
                let shown = crate::ai::auth::oauth::display_url_or_text(&url);
                eprintln!("{shown}");
                if let Some(instructions) = instructions {
                    eprintln!("{}", crate::text::replace_control_characters(&instructions));
                }
                (self.opener)(&url);
            }
            AuthEvent::DeviceCode {
                user_code,
                verification_uri,
                ..
            } => {
                eprintln!(
                    "Open {} and enter code: {}",
                    crate::ai::auth::oauth::display_url_or_text(&verification_uri),
                    crate::text::replace_control_characters(&user_code)
                );
            }
            AuthEvent::Progress { message } => {
                eprintln!("{message}");
            }
        }
    }
}

fn storage() -> FileAuthStorage {
    FileAuthStorage::default_storage()
}

/// `pir auth` with no subcommand.
///
/// On a machine with no credential at all this is a **chooser**: three ranked
/// ways to get one, each ending in a command the user can paste. The 54-line
/// per-provider dump is what `pir auth status` is for, and printing it to
/// somebody who has nothing configured answers a question they did not ask.
///
/// With anything configured the dump is the right answer, so this defers to
/// [`status`] — the chooser is for the empty state only.
pub fn overview() -> AiResult<()> {
    if !nothing_configured()? {
        return status();
    }
    println!("No provider is configured yet. Pick one:");
    println!();
    println!("  1. Sign in with a subscription (no API key)");
    println!("       pir auth login anthropic");
    println!();
    println!("  2. Use an API key from the environment");
    println!("       export OPENAI_API_KEY=...   # or ANTHROPIC_API_KEY, GEMINI_API_KEY, ...");
    println!("       pir -p \"hi\"");
    println!();
    println!("  3. See every provider and its variable");
    println!("       pir auth status");
    Ok(())
}

/// Whether no stored credential AND no provider env var exists.
///
/// Both halves are required: a stored OAuth credential with no env var is
/// configured, and so is an env var with no stored credential.
fn nothing_configured() -> AiResult<bool> {
    let stored = storage().list_stored()?;
    if !stored.is_empty() {
        return Ok(false);
    }
    Ok(env_api_keys::all().into_iter().all(|(_, env_vars)| {
        !env_vars
            .iter()
            .any(|var| std::env::var(var).is_ok_and(|value| !value.trim().is_empty()))
    }))
}

/// `pir auth status`: env-var and stored-credential status per provider
/// (secrets never printed).
pub fn status() -> AiResult<()> {
    let storage = storage();
    let stored = storage.list_stored()?;
    let mut stored_by_provider: BTreeMap<String, StoredAuthStatus> = BTreeMap::new();
    for (provider_id, credential_type) in stored {
        let _ = credential_type;
        stored_by_provider.insert(provider_id.clone(), stored_status(&storage, &provider_id)?);
    }

    println!("OAuth providers (pir auth login <provider>):");
    for provider in super::OAUTH_PROVIDERS {
        let state = match stored_by_provider.get(*provider) {
            Some(StoredAuthStatus::OAuth { expires }) => {
                format!("oauth (expires {expires})")
            }
            Some(StoredAuthStatus::ApiKey) => "api key".to_string(),
            _ => "not signed in".to_string(),
        };
        println!("  {provider}: {state}");
    }

    println!("\nAPI-key providers (env vars):");
    for (provider, env_vars) in env_api_keys::all() {
        let configured = env_vars.iter().any(|var| {
            std::env::var(var)
                .ok()
                .is_some_and(|value| !value.trim().is_empty())
        });
        let stored_state = match stored_by_provider.get(provider) {
            Some(StoredAuthStatus::ApiKey) => ", stored credential present",
            Some(StoredAuthStatus::OAuth { .. }) => ", stored oauth credential present",
            _ => "",
        };
        println!(
            "  {provider}: {} ({}{})",
            if configured { "set" } else { "unset" },
            env_vars.join(", "),
            stored_state
        );
    }
    Ok(())
}

/// One `pir auth login` request (upstream `LoginRequest`,
/// `cli/auth-login.ts:26-35`).
#[derive(Debug, Clone, Default)]
pub struct LoginRequest<'a> {
    pub provider: &'a str,
    /// Agent name used in the login flow (upstream `LoginOptions.agentName`).
    pub agent_name: Option<String>,
    /// `--api-key`: save an API key instead of signing in with an account.
    pub api_key: bool,
    /// `--no-browser`: do not open a browser; use another sign-in method,
    /// e.g. device code.
    pub no_browser: bool,
}

impl<'a> LoginRequest<'a> {
    /// Validate the flag combination (upstream `parseLoginRequest`,
    /// `cli/auth-login.ts:102-120`).
    pub fn validate(&self) -> AiResult<()> {
        if self.api_key && self.no_browser {
            return Err(AiError::Authentication(
                "--no-browser only applies to account sign-in; omit it with --api-key.".to_string(),
            ));
        }
        Ok(())
    }
}

/// The sign-in method policy a login runs under (upstream
/// `createLoginInteraction` → `methodChoice`, `cli/auth-login.ts:133-139`):
/// an account sign-in opens the browser sign-in and takes the first method;
/// with `--no-browser` it takes the next method instead; an API-key sign-in
/// asks every selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMethodChoice {
    /// `--api-key`: ask for every selection.
    Ask,
    /// Account sign-in: take the first (browser) method, and open the URL.
    Browser,
    /// `--no-browser`: never open a browser, skip the first method when there
    /// is another one.
    Other,
}

/// The interaction a login runs with: provider prompts and display events,
/// narrowed by the sign-in method policy (upstream `createLoginInteraction`).
struct LoginInteraction {
    provider: String,
    choice: LoginMethodChoice,
    /// The methods the policy skipped, which the auth-URL hint names
    /// (upstream `skippedMethods`).
    skipped_methods: std::sync::Mutex<Vec<String>>,
}

impl LoginInteraction {
    fn new(provider: &str, choice: LoginMethodChoice) -> Self {
        Self {
            provider: provider.to_string(),
            choice,
            skipped_methods: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn skipped_methods(&self) -> Vec<String> {
        self.skipped_methods
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl AuthInteraction for LoginInteraction {
    fn prompt<'a>(
        &'a self,
        prompt: AuthPrompt,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AiResult<String>> + Send + 'a>> {
        // Upstream `selectMethod`: the browser sign-in is listed first, so
        // `Browser` takes it and records the others as skipped; `Other`
        // records the first as skipped and — with exactly one method left —
        // takes it without asking. A provider whose only method is the
        // browser sign-in still gets it (the URL just is not opened), and
        // two or more methods left are asked from the narrowed list.
        let AuthPrompt::Select { message, options } = prompt else {
            return Box::pin(async move { CliInteraction::prompt_now(prompt).await });
        };
        let step = login_select_step(self.choice, &message, &options);
        {
            let mut skipped = self
                .skipped_methods
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let LoginSelectStep::Take {
                skipped: labels, ..
            } = &step
            {
                *skipped = labels.clone();
            }
        }
        match step {
            LoginSelectStep::Take { id, .. } => Box::pin(async move { Ok(id) }),
            LoginSelectStep::Ask { message, options } => {
                let narrowed = AuthPrompt::Select { message, options };
                Box::pin(async move { CliInteraction::prompt_now(narrowed).await })
            }
            LoginSelectStep::Empty => Box::pin(async {
                Err(AiError::Authentication(
                    "the sign-in flow offered no methods".to_string(),
                ))
            }),
        }
    }

    fn notify(&self, event: AuthEvent) {
        match event {
            // The browser sign-in URL: printed always, opened only when the
            // policy allows it (upstream `notify` → `request.browser`).
            AuthEvent::AuthUrl { url, instructions } => {
                let shown = crate::ai::auth::oauth::display_url_or_text(&url);
                eprintln!("{shown}");
                if let Some(instructions) = instructions {
                    eprintln!("{}", crate::text::replace_control_characters(&instructions));
                }
                if self.choice == LoginMethodChoice::Browser {
                    if let Some(target) = crate::ai::auth::oauth::web_url(&url) {
                        crate::ai::auth::oauth::open_browser(&target);
                    }
                }
                // Providers without a method choice have nothing else to
                // offer, so they get no hint (upstream `skippedMethods`).
                if let Some(hint) = skipped_methods_hint(&self.skipped_methods(), &self.provider) {
                    eprintln!("{hint}");
                }
            }
            // The device-code URL opens only when the policy allows a
            // browser (upstream `notify` → `request.browser`).
            AuthEvent::DeviceCode {
                user_code,
                verification_uri,
                open_browser_on_confirm,
                ..
            } => {
                eprintln!(
                    "Open {} and enter code: {}",
                    crate::ai::auth::oauth::display_url_or_text(&verification_uri),
                    crate::text::replace_control_characters(&user_code)
                );
                if self.choice == LoginMethodChoice::Browser
                    && open_browser_on_confirm != Some(false)
                {
                    if let Some(target) = crate::ai::auth::oauth::web_url(&verification_uri) {
                        crate::ai::auth::oauth::open_browser(&target);
                    }
                }
            }
            other => CliInteraction::new().notify(other),
        }
    }
}

/// One account sign-in's answer to a method-select prompt (upstream
/// `selectMethod`, `cli/auth-login.ts:150-176`), pure so the policy is
/// testable without a terminal.
#[derive(Debug, Clone)]
pub enum LoginSelectStep {
    /// Take this option id without asking; `skipped` names the methods the
    /// policy passed over (the auth-URL hint).
    Take { id: String, skipped: Vec<String> },
    /// Ask from this narrowed list.
    Ask {
        message: String,
        options: Vec<super::interaction::SelectOption>,
    },
    /// A select prompt with no options: nothing to choose from.
    Empty,
}

/// The `selectMethod` policy for one method-select prompt.
pub fn login_select_step(
    choice: LoginMethodChoice,
    message: &str,
    options: &[super::interaction::SelectOption],
) -> LoginSelectStep {
    // `--api-key` asks every selection (upstream `methodChoice === "ask"`).
    if choice == LoginMethodChoice::Ask {
        return LoginSelectStep::Ask {
            message: message.to_string(),
            options: options.to_vec(),
        };
    }
    let Some((first, rest)) = options.split_first() else {
        return LoginSelectStep::Empty;
    };
    if choice == LoginMethodChoice::Browser {
        return LoginSelectStep::Take {
            id: first.id.clone(),
            skipped: rest.iter().map(|option| option.label.clone()).collect(),
        };
    }
    // `--no-browser`: skip the browser method. A provider whose only method
    // is the browser sign-in still gets it (the URL just is not opened); with
    // exactly one other method, take it without asking; with more, ask from
    // the non-browser list.
    match rest {
        [] => LoginSelectStep::Take {
            id: first.id.clone(),
            skipped: Vec::new(),
        },
        [only_other] => LoginSelectStep::Take {
            id: only_other.id.clone(),
            skipped: vec![first.label.clone()],
        },
        _ => LoginSelectStep::Ask {
            message: message.to_string(),
            options: rest.to_vec(),
        },
    }
}

/// The auth-URL hint naming the methods an account sign-in skipped (upstream
/// `notify` → `skippedMethods`, `cli/auth-login.ts:175-182`).
pub fn skipped_methods_hint(skipped: &[String], provider: &str) -> Option<String> {
    let rerun = format!("\"pir auth login {provider} --no-browser\"");
    match skipped {
        [] => None,
        [only] => Some(format!("To use \"{only}\" instead, run {rerun}")),
        labels => Some(format!(
            "Other sign-in methods: {}. Run {rerun} to choose one.",
            labels
                .iter()
                .map(|label| format!("\"{label}\""))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

impl CliInteraction {
    /// The prompt body without the method narrowing.
    async fn prompt_now(prompt: AuthPrompt) -> AiResult<String> {
        match prompt {
            AuthPrompt::Text { message, .. }
            | AuthPrompt::Secret { message, .. }
            | AuthPrompt::ManualCode { message, .. } => {
                eprintln!("{message}");
                Self::read_line()
            }
            AuthPrompt::Select { message, options } => {
                eprintln!("{message}");
                for (index, option) in options.iter().enumerate() {
                    eprintln!("  {}. {}", index + 1, option.label);
                }
                let input = Self::read_line()?;
                let index: usize = input
                    .parse::<usize>()
                    .ok()
                    .and_then(|one_based| one_based.checked_sub(1))
                    .ok_or_else(|| {
                        AiError::Authentication(format!("invalid selection: {input}"))
                    })?;
                options
                    .get(index)
                    .map(|option| option.id.clone())
                    .ok_or_else(|| {
                        AiError::Authentication(format!("selection out of range: {input}"))
                    })
            }
        }
    }
}

/// `pir auth login <provider>` (upstream `runAuthLogin`, `cli/auth-login.ts`):
/// sign in with an account, or with `--api-key` save an API key instead, then
/// persist the credential to `~/.pi/agent/auth.json`.
pub async fn login(request: LoginRequest<'_>) -> AiResult<()> {
    request.validate()?;
    let provider = request.provider;
    if request.api_key {
        return login_with_api_key(provider).await;
    }
    let Some(flow) = oauth_flow_for(provider, None) else {
        return Err(AiError::Authentication(format!(
            "unknown OAuth provider \"{provider}\"; known: {}",
            super::OAUTH_PROVIDERS.join(", ")
        )));
    };
    let storage = storage();
    let options = LoginOptions {
        get_device_id: Some(Arc::new(|| {
            // Stable per-installation id persisted in the agent dir
            // (upstream getDeviceId contract).
            let path = crate::ai::providers::agent_dir().join("device-id");
            if let Ok(existing) = std::fs::read_to_string(&path) {
                let trimmed = existing.trim().to_string();
                if !trimmed.is_empty() {
                    return trimmed;
                }
            }
            let id = uuid::Uuid::new_v4().to_string();
            let _ = std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
            let _ = std::fs::write(&path, &id);
            id
        })),
        agent_name: request.agent_name,
    };
    let interaction = LoginInteraction::new(
        provider,
        if request.no_browser {
            LoginMethodChoice::Other
        } else {
            LoginMethodChoice::Browser
        },
    );
    let credential =
        login_and_store(&storage, provider, flow.as_ref(), &interaction, &options).await?;
    println!("Signed in to {} ({}).", flow.name(), provider);
    println!(
        "Credential stored in {} (access token redacted; expires {}).",
        storage.path().display(),
        credential.expires
    );
    finish_login(provider, &storage).await;
    Ok(())
}

/// The `--api-key` login (upstream `selectAuthType` → `"api_key"`): prompt
/// the provider's api-key login for the secret and store it. Providers that
/// expose no api-key login refuse, naming the account sign-in as the way in.
async fn login_with_api_key(provider: &str) -> AiResult<()> {
    let flow = oauth_flow_for(provider, None);
    let Some(api_key_auth) = api_key_auth_for(provider) else {
        let name = provider_display_name(provider);
        return Err(AiError::Authentication(match flow {
            Some(_) => format!("{name} has no API key login. Omit --api-key to sign in."),
            None => format!("{name} is configured outside pir (ambient credentials)."),
        }));
    };
    let interaction = LoginInteraction::new(provider, LoginMethodChoice::Ask);
    let key = interaction
        .prompt(AuthPrompt::Secret {
            message: format!("Enter {}", api_key_auth.name),
            placeholder: None,
        })
        .await?
        .trim()
        .to_string();
    if key.is_empty() {
        return Err(AiError::Authentication(
            "no API key was entered".to_string(),
        ));
    }
    let storage = storage();
    storage.store(
        provider,
        StoredCredential::ApiKey(crate::ai::types::ApiKeyCredential::new(Some(key))),
    )?;
    println!(
        "Saved API key for {} ({}). Credentials saved to {}",
        provider_display_name(provider),
        provider,
        storage.path().display()
    );
    finish_login(provider, &storage).await;
    Ok(())
}

/// After a successful login: refresh the provider's model catalog (upstream
/// `refreshProviderCatalog`, `cli/auth-login.ts:224-262`) and, for Radius,
/// point the global `mcp.json` at the login (upstream
/// `configureRadiusMcpServer`).
fn finish_login<'a>(
    provider: &'a str,
    storage: &'a FileAuthStorage,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        refresh_catalog_after_login(provider, storage).await;
        if provider == RADIUS_PROVIDER_ID {
            configure_radius_mcp_server();
        }
    })
}

/// Fetch the provider's model catalog now, since a dynamic catalog stays
/// empty until the first authenticated refresh (upstream
/// `refreshProviderCatalog`). Every failure is a note, never a login failure.
async fn refresh_catalog_after_login(provider: &str, storage: &FileAuthStorage) {
    let agent_dir = storage
        .path()
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(crate::ai::providers::agent_dir);
    let mut registry = ProviderRegistry::default()
        .with_auth_storage(Arc::new(FileAuthStorage::in_agent_dir(&agent_dir)))
        .with_models_store(Arc::new(
            crate::ai::providers::models_store::FileModelsStore::new(&agent_dir),
        ));
    if let Err(error) = crate::ai::providers::register_builtin_catalog(&mut registry) {
        println!(
            "The {provider} model catalog could not be prepared: {error}. pir retries on next start."
        );
        return;
    }
    let result = registry
        .refresh(ModelsRefreshOptions {
            allow_network: true,
            providers: Some(vec![provider.to_string()]),
            force: false,
            signal: None,
        })
        .await;
    if result.aborted {
        println!("Skipped the {provider} model catalog refresh; pir refreshes it on next start.");
    } else if let Some(error) = result.errors.get(provider) {
        println!("The {provider} model catalog could not be refreshed: {error}; pir retries on next start.");
    }
}

/// `RADIUS_PROVIDER_ID` (upstream `core/radius.ts`).
const RADIUS_PROVIDER_ID: &str = "radius";

/// Point the global `mcp.json`'s Radius server at the Radius login without
/// asking, since the login is what the server needs (upstream
/// `configureRadiusMcpServer` → `planRadiusMcpServer` +
/// `addMcpServerConfig`). Nothing changes when a global server already uses
/// this login.
fn configure_radius_mcp_server() {
    let agent_dir = crate::ai::providers::agent_dir();
    let plan = match plan_radius_mcp_server(&agent_dir) {
        Ok(Some(plan)) => plan,
        Ok(None) => return,
        Err(error) => {
            eprintln!(
                "Could not update {}: {error}",
                crate::config::mcp::global_mcp_path(&agent_dir).display()
            );
            return;
        }
    };
    let path = crate::config::mcp::global_mcp_path(&agent_dir);
    match crate::coding_agent::cli::mcp_config_upsert(
        &path,
        &plan.name,
        &serde_json::json!({ "url": crate::ai::auth::oauth::radius::RADIUS_MCP_URL, "auth": { "provider": RADIUS_PROVIDER_ID } }),
    ) {
        Ok(replaced) => println!(
            "{} MCP server \"{}\" in {} to use the Radius login.",
            if replaced { "Updated" } else { "Added" },
            plan.name,
            path.display()
        ),
        Err(error) => eprintln!("Could not update {}: {error}", path.display()),
    }
}

/// The change to the global `mcp.json` that the Radius login needs, or `None`
/// when a server already uses it (upstream `planRadiusMcpServer`,
/// `core/radius-mcp.ts:18-45`). Public for tests/.
struct RadiusMcpPlan {
    name: String,
}

/// [`plan_radius_mcp_server`] is public for tests/ through this seam.
#[doc(hidden)]
pub fn plan_radius_mcp_server_for_tests(agent_dir: &std::path::Path) -> AiResult<Option<String>> {
    Ok(plan_radius_mcp_server(agent_dir)?.map(|plan| plan.name))
}

fn plan_radius_mcp_server(agent_dir: &std::path::Path) -> AiResult<Option<RadiusMcpPlan>> {
    let global = crate::config::mcp::global_mcp_path(agent_dir);
    let servers = if global.exists() {
        let contents = std::fs::read_to_string(&global).map_err(AiError::Io)?;
        crate::config::mcp::parse_mcp_config(&contents).0
    } else {
        crate::config::mcp::McpServersConfig::new()
    };
    let normalize = |url: &str| url.trim_end_matches('/').to_string();
    let existing = servers.iter().find(|(_, config)| match config {
        crate::config::mcp::McpServerConfig::Http(http) => {
            normalize(&http.url) == normalize(crate::ai::auth::oauth::radius::RADIUS_MCP_URL)
        }
        crate::config::mcp::McpServerConfig::Stdio(_) => false,
    });
    if let Some((_, crate::config::mcp::McpServerConfig::Http(http))) = existing {
        if http
            .auth
            .as_ref()
            .is_some_and(|auth| auth.provider == RADIUS_PROVIDER_ID)
        {
            return Ok(None);
        }
    }
    let name = match existing {
        Some((name, _)) => name.clone(),
        None => {
            // Upstream `mcpNamespace` collision rule: `radius`, then
            // `radius-mcp`, then `radius-mcp-2`…
            let namespaces: std::collections::BTreeSet<String> = servers
                .keys()
                .map(|name| format!("mcp__{}", name.replace('-', "_")))
                .collect();
            let mut name = "radius".to_string();
            let mut suffix = 1usize;
            while namespaces.contains(&format!("mcp__{}", name.replace('-', "_"))) {
                name = if suffix == 1 {
                    "radius-mcp".to_string()
                } else {
                    format!("radius-mcp-{suffix}")
                };
                suffix += 1;
            }
            name
        }
    };
    Ok(Some(RadiusMcpPlan { name }))
}

/// The provider's display name, for login messages (catalog name, else the
/// id).
fn provider_display_name(provider: &str) -> String {
    crate::ai::providers::catalog::load_provider(provider)
        .ok()
        .flatten()
        .map(|entry| entry.display_name)
        .unwrap_or_else(|| provider.to_string())
}

/// The provider's api-key login (`Provider::api_key_auth` on the registry
/// entry the built-in catalog constructs), else `None`.
fn api_key_auth_for(provider: &str) -> Option<super::ApiKeyAuth> {
    let mut registry = ProviderRegistry::default();
    if crate::ai::providers::register_builtin_catalog(&mut registry).is_err() {
        return None;
    }
    let entry = registry.provider_box_for_test(provider)?;
    entry.api_key_auth().into_iter().next()
}

/// Core logout: run the provider's native logout hook (when registered), then
/// remove the stored credential. Returns whether a credential existed.
///
/// The native hook is authoritative (it wins over any builtin/JS logout
/// path); a `Failed`/`Cancelled` result returns a typed error BEFORE the store
/// delete, so the credential stays intact. `Unavailable` falls back to the
/// plain store delete. Public for tests/ and other hosts.
pub async fn logout_stored(storage: Arc<FileAuthStorage>, provider: &str) -> AiResult<bool> {
    let existed = storage.read_stored(provider)?.is_some();
    if let Some(hooks) = native_provider_auth_hooks(provider) {
        match hooks.logout().await {
            Ok(()) | Err(ProviderAuthError::Unavailable) => {}
            Err(error) => {
                return Err(AiError::Authentication(match error {
                    ProviderAuthError::Failed(error) => {
                        format!("native provider auth logout failed for {provider}: {error}")
                    }
                    ProviderAuthError::Cancelled => {
                        format!("provider logout was cancelled for {provider}")
                    }
                    ProviderAuthError::Unavailable => unreachable!(),
                }))
            }
        }
    }
    storage.delete_async(provider).await?;
    Ok(existed)
}

/// Run one async auth operation from a synchronous caller.
///
/// `logout` is invoked from the async CLI entry point; blocking on the
/// ambient tokio runtime would panic, so the future runs on a dedicated
/// current-thread runtime on its own thread and the result is joined back.
fn run_auth_future<F, T>(future: F) -> AiResult<T>
where
    F: std::future::Future<Output = AiResult<T>> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("pir-auth-logout".to_string())
        .spawn(move || {
            let result = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(future),
                Err(error) => Err(AiError::Authentication(format!(
                    "failed to start the auth runtime: {error}"
                ))),
            };
            let _ = tx.send(result);
        })
        .map_err(AiError::Io)?;
    rx.recv()
        .map_err(|_| AiError::Authentication("auth logout task failed".to_string()))?
}

/// `pir auth logout <provider>`: remove the stored credential, after running
/// the native logout hook when one is registered.
pub fn logout(provider: &str) -> AiResult<()> {
    let storage = Arc::new(storage());
    let provider_id = provider.to_owned();
    let existed = {
        let storage = Arc::clone(&storage);
        run_auth_future(async move { logout_stored(storage, &provider_id).await })?
    };
    if existed {
        println!("Removed stored credential for {provider}.");
    } else {
        println!("No stored credential for {provider} (already signed out).");
    }
    Ok(())
}

fn bearer_from_headers(headers: &BTreeMap<String, String>) -> Option<String> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .and_then(|(_, value)| {
            value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
                .map(str::to_string)
        })
}

/// Resolve the printable credential for a provider, mirroring upstream
/// `getAuthCredential`: the resolved api key, or the `Authorization: Bearer`
/// value from resolved headers. OAuth credentials are refreshed when they
/// expire soon (upstream `auth check`/`print-api-key` semantics; `no_refresh`
/// skips the refresh for `auth check`).
#[doc(hidden)]
pub async fn resolve_printable_credential(
    provider: &str,
    no_refresh: bool,
) -> AiResult<Option<(String, String)>> {
    resolve_printable_credential_in(&crate::ai::providers::agent_dir(), provider, no_refresh).await
}

/// [`resolve_printable_credential`] against an EXPLICIT agent directory (the
/// credential store and the OAuth refresh both follow that directory).
#[doc(hidden)]
pub async fn resolve_printable_credential_in(
    agent_dir: &std::path::Path,
    provider: &str,
    no_refresh: bool,
) -> AiResult<Option<(String, String)>> {
    let storage = Arc::new(FileAuthStorage::in_agent_dir(agent_dir));
    match storage.read_stored(provider)? {
        Some(StoredCredential::OAuth(credential)) => {
            let Some(flow) = oauth_flow_for(provider, None) else {
                return Err(AiError::Authentication(format!(
                    "no OAuth handler for stored credential of provider {provider}"
                )));
            };
            let credential = if no_refresh {
                credential
            } else {
                resolve_oauth_credential_for_print(
                    storage.clone(),
                    provider,
                    flow.clone(),
                    credential,
                )
                .await?
            };
            let auth = flow.to_auth(&credential)?;
            if let Some(api_key) = auth.api_key {
                return Ok(Some((api_key, "OAuth".to_string())));
            }
            if let Some(headers) = auth.headers {
                if let Some(bearer) = bearer_from_headers(&headers) {
                    return Ok(Some((bearer, "OAuth".to_string())));
                }
            }
            Ok(None)
        }
        Some(StoredCredential::ApiKey(credential)) => {
            let auth = ApiKeyAuth::new(provider.to_string(), Vec::new());
            let ctx = EnvAuthContext::new();
            Ok(auth
                .resolve(&ctx, Some(&credential))?
                .and_then(|result| result.auth.api_key)
                .map(|key| (key, "stored credential".to_string())))
        }
        None => {
            // models.json `apiKey` providers are the same credentials the
            // request path uses (docs/models.md); upstream's auth check
            // resolves through the model runtime, so a custom provider with a
            // literal key is ready (PIR-BIN-033). The layer is the SAME agent
            // dir this call was scoped to.
            if let Ok(environment) = crate::ai::providers::load_pi_environment_in(agent_dir, None) {
                if let Some(key) = environment
                    .api_keys
                    .get(provider)
                    .filter(|key| !key.trim().is_empty())
                {
                    return Ok(Some((key.clone(), "api_key".to_string())));
                }
            }
            // Ambient env resolution.
            for (provider_id, env_vars) in env_api_keys::all() {
                if provider_id != provider {
                    continue;
                }
                for env_var in env_vars {
                    if let Ok(value) = std::env::var(env_var) {
                        if !value.trim().is_empty() {
                            return Ok(Some((value, (*env_var).to_string())));
                        }
                    }
                }
            }
            Ok(None)
        }
    }
}

async fn resolve_oauth_credential_for_print(
    storage: Arc<FileAuthStorage>,
    provider: &str,
    flow: super::OAuthFlowBox,
    credential: OAuthCredential,
) -> AiResult<OAuthCredential> {
    if !super::resolve::oauth_expires_soon(&credential, 0) {
        return Ok(credential);
    }
    refresh_stored_oauth_credential(storage, provider, flow, |current| {
        super::resolve::oauth_expires_soon(current, 0)
    })
    .await?
    .ok_or_else(|| AiError::Authentication(format!("provider {provider} logged out")))
}

/// Resolve the provider from the `--provider`/`--model` pair (upstream
/// `validateAuthCommandArgs` + `resolveCredentialForPrint`,
/// cli/auth-command.ts / cli/credential-print.ts): an explicit provider
/// wins, a model pattern resolves through the model environment, and a
/// provider+model pair requires the model to resolve under that provider.
/// `requirement` is the upstream error text for the neither-given case
/// ("Auth checks require --provider <provider> or --model <model>" /
/// "Credential printing requires --provider <provider> or --model <model>").
/// An explicit `--provider` that names no known provider errors with the
/// upstream text (credential-print.ts:57-59), and a model pattern that
/// matches several configured credentials errors with the upstream
/// ambiguity text (credential-print.ts:84-85). Public for tests/.
pub fn resolve_provider_from_flags(
    provider: Option<&str>,
    model: Option<&str>,
    requirement: &str,
) -> AiResult<String> {
    resolve_provider_from_flags_in(
        &crate::ai::providers::agent_dir(),
        provider,
        model,
        requirement,
    )
}

/// [`resolve_provider_from_flags`] against an EXPLICIT agent directory: the
/// `models.json` layer and the stored-credential scan both follow that
/// directory instead of the process environment's.
pub fn resolve_provider_from_flags_in(
    agent_dir: &std::path::Path,
    provider: Option<&str>,
    model: Option<&str>,
    requirement: &str,
) -> AiResult<String> {
    let provider = provider.map(str::trim).filter(|value| !value.is_empty());
    let model = model.map(str::trim).filter(|value| !value.is_empty());
    // Upstream unknown-provider gate: the explicit provider must name a
    // provider the runtime knows (credential-print.ts:57-59).
    if let Some(provider) = provider {
        if !known_provider_in(agent_dir, provider) {
            return Err(AiError::Authentication(format!(
                "Unknown provider \"{provider}\". Use --list-models to see available providers."
            )));
        }
    }
    match (provider, model) {
        (Some(provider), Some(model)) => {
            let resolved = provider_for_model_pattern_in(agent_dir, model)?;
            if resolved == provider {
                Ok(provider.to_string())
            } else {
                Err(AiError::Authentication(
                    "Unable to resolve the requested provider/model".to_string(),
                ))
            }
        }
        (Some(provider), None) => Ok(provider.to_string()),
        (None, Some(model)) => {
            // Upstream ambiguity gate (credential-print.ts:74-88): only
            // providers with a configured credential are candidates, and
            // several matches require `--provider`.
            let configured = configured_credential_providers_in(agent_dir);
            let matched = providers_matching_model_in(agent_dir, model, &configured)?;
            match matched.as_slice() {
                // The one configured provider that resolves the pattern wins
                // (upstream takes the credential scan's single match).
                [single] => Ok(single.clone()),
                // No configured credential resolves the pattern: keep the
                // plain pattern resolution (canonical shortcut, upstream-style
                // "Model not found" for unknown patterns).
                [] => provider_for_model_pattern_in(agent_dir, model),
                // Upstream ambiguity gate (credential-print.ts:84-85).
                multiple => Err(AiError::Authentication(format!(
                    "Multiple configured providers matched ({}). Specify --provider.",
                    multiple.join(", ")
                ))),
            }
        }
        (None, None) => Err(AiError::Authentication(requirement.to_string())),
    }
}

/// Whether a provider id is known to the runtime (upstream
/// `modelRuntime.getProvider`): a built-in catalog provider, an OAuth
/// provider, an env-key provider, or a custom `models.json` provider.
fn known_provider(provider: &str) -> bool {
    known_provider_in(&crate::ai::providers::agent_dir(), provider)
}

/// [`known_provider`] against an EXPLICIT agent directory (its `models.json`
/// layer supplies the custom-provider set).
fn known_provider_in(agent_dir: &std::path::Path, provider: &str) -> bool {
    if crate::ai::providers::catalog::CATALOG_FILES
        .iter()
        .any(|(id, _)| *id == provider)
    {
        return true;
    }
    if super::OAUTH_PROVIDERS.contains(&provider) {
        return true;
    }
    if env_api_keys::all().iter().any(|(id, _)| *id == provider) {
        return true;
    }
    // Custom providers from `models.json` (fail open on load errors: the
    // credential resolution below reports the real problem).
    crate::ai::providers::load_pi_environment_in(agent_dir, None)
        .map(|environment| {
            environment
                .models
                .iter()
                .any(|model| model.provider == provider)
        })
        .unwrap_or(false)
}

/// The providers with a resolvable credential (upstream `credentialTypes`
/// from `listCredentials`): a stored `auth.json` entry or a set env API
/// key. Sorted for deterministic output.
/// [`configured_credential_providers_in`] for the AMBIENT agent directory.
fn configured_credential_providers_in(agent_dir: &std::path::Path) -> Vec<String> {
    let mut configured: std::collections::BTreeSet<String> =
        FileAuthStorage::in_agent_dir(agent_dir)
            .list_stored()
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|(provider_id, _)| provider_id)
                    .collect()
            })
            .unwrap_or_default();
    for (provider, env_vars) in env_api_keys::all() {
        if env_vars.iter().any(|env_var| {
            std::env::var(env_var)
                .ok()
                .is_some_and(|value| !value.trim().is_empty())
        }) {
            configured.insert(provider.to_string());
        }
    }
    // models.json `apiKey` providers are configured credentials too
    // (PIR-BIN-033): `--model` resolution and `auth check` must see them.
    if let Ok(environment) = crate::ai::providers::load_pi_environment_in(agent_dir, None) {
        configured.extend(
            environment
                .api_keys
                .into_iter()
                .filter(|(_provider, key)| !key.trim().is_empty())
                .map(|(provider, _key)| provider),
        );
    }
    configured.into_iter().collect()
}

/// The configured providers whose model list resolves `pattern` (upstream
/// credential-print.ts:74-88 scanning configured credentials through
/// `resolveModelReference` with an always-usable model pool). A fallback
/// custom model id (the "Using custom model id" warning) does not count as a
/// match.
/// The configured providers whose model list resolves `pattern` (upstream
/// credential-print.ts:74-88 scanning configured credentials through
/// `resolveModelReference` with an always-usable model pool). A fallback
/// custom model id (the "Using custom model id" warning) does not count as a
/// match. `agent_dir` supplies both the `models.json` layer and the
/// credential store, so a caller that owns its directory scans only its own.
fn providers_matching_model_in(
    agent_dir: &std::path::Path,
    pattern: &str,
    configured: &[String],
) -> AiResult<Vec<String>> {
    let environment = crate::ai::providers::load_pi_environment_in(agent_dir, None)?;
    let models = environment.models.clone();
    let usable = |_: &str| true;
    let mut matched = Vec::new();
    for provider in configured {
        // Credential printing resolves each configured provider's catalog and
        // does not let stored credentials break ties (`inline_api_key`).
        let resolved = crate::ai::providers::resolution::resolve_cli_model_with_auth(
            Some(provider),
            pattern,
            &models,
            &usable,
            true,
            None,
        );
        if let Ok((Some(_), _, warning)) = resolved {
            if !warning
                .as_deref()
                .is_some_and(|warning| warning.contains("Using custom model id"))
            {
                matched.push(provider.clone());
            }
        }
    }
    Ok(matched)
}

/// The upstream `AuthCheckResult.status` values (`cli/auth-check.ts:7`).
fn emit_check_result(
    provider: &str,
    status: &str,
    reason: Option<&str>,
    auth_type: Option<&str>,
    credential: Option<&str>,
    json: bool,
) {
    if json {
        let mut object = serde_json::Map::new();
        object.insert(
            "status".to_string(),
            serde_json::Value::String(status.to_string()),
        );
        object.insert(
            "provider".to_string(),
            serde_json::Value::String(provider.to_string()),
        );
        if let Some(reason) = reason {
            object.insert(
                "reason".to_string(),
                serde_json::Value::String(reason.to_string()),
            );
        }
        if let Some(auth_type) = auth_type {
            object.insert(
                "authType".to_string(),
                serde_json::Value::String(auth_type.to_string()),
            );
        }
        if let Some(credential) = credential {
            object.insert(
                "credentials".to_string(),
                serde_json::Value::String(credential.to_string()),
            );
        }
        println!("{}", serde_json::Value::Object(object));
        return;
    }
    // Upstream prints `credential ?? result.status` (main.ts:197-199).
    println!("{}", credential.unwrap_or(status));
}

/// `pir auth check [--provider <p>] [--model <m>] [--json] [--credentials]
/// [--no-refresh]` (upstream `auth check`, `cli/auth-check.ts` + main.ts
/// 155-203): resolve the provider and report the upstream `AuthCheckResult`
/// fields (`status`/`provider`/`reason`/`authType`), with optional credential
/// material when `--credentials` is passed. Returns the upstream process exit
/// code: 0 ready, 1 not_ready, 2 invalid.
pub async fn check(
    provider: Option<&str>,
    model: Option<&str>,
    json: bool,
    credentials: bool,
    no_refresh: bool,
) -> AiResult<i32> {
    let provider_arg = provider.map(str::trim).filter(|value| !value.is_empty());
    let model_arg = model.map(str::trim).filter(|value| !value.is_empty());
    if provider_arg.is_none() && model_arg.is_none() {
        return Err(AiError::Authentication(
            "Auth checks require --provider <provider> or --model <model>".to_string(),
        ));
    }
    // Upstream resolves a model pattern first (`checkProviderAuth`,
    // cli/auth-check.ts:29-37); a resolution failure becomes
    // `{status:"invalid", reason:"invalid_state"}` at exit 2.
    let provider = match (provider_arg, model_arg) {
        (Some(provider), Some(model)) => match provider_for_model_pattern(model) {
            Ok(resolved) if resolved == provider => provider.to_string(),
            _ => {
                emit_check_result(provider, "invalid", Some("invalid_state"), None, None, json);
                return Ok(2);
            }
        },
        (Some(provider), None) => provider.to_string(),
        (None, Some(model)) => match resolve_provider_from_flags(
            None,
            Some(model),
            "Auth checks require --provider <provider> or --model <model>",
        ) {
            Ok(provider) => provider,
            Err(_) => {
                emit_check_result(model, "invalid", Some("invalid_state"), None, None, json);
                return Ok(2);
            }
        },
        (None, None) => unreachable!("guarded above"),
    };
    // Upstream's `modelRuntime.getProvider(provider)` gate: an unknown
    // provider is not_ready/provider_not_found (exit 1), not an error.
    if !known_provider(&provider) {
        emit_check_result(
            &provider,
            "not_ready",
            Some("provider_not_found"),
            None,
            None,
            json,
        );
        return Ok(1);
    }
    match resolve_printable_credential(&provider, no_refresh).await {
        Ok(Some((credential, source))) => {
            // Only the stored-OAuth flow reports "oauth"; stored api-key
            // credentials and env vars are api-key auth.
            let auth_type = if source == "OAuth" {
                "oauth"
            } else {
                "api_key"
            };
            emit_check_result(
                &provider,
                "ready",
                None,
                Some(auth_type),
                credentials.then_some(credential.as_str()),
                json,
            );
            Ok(0)
        }
        Ok(None) => {
            emit_check_result(
                &provider,
                "not_ready",
                Some("credentials_not_configured"),
                None,
                None,
                json,
            );
            Ok(1)
        }
        // A broken credential/refresh path is upstream's catch-all
        // `invalid_state` (exit 2).
        Err(_) => {
            emit_check_result(
                &provider,
                "invalid",
                Some("invalid_state"),
                None,
                None,
                json,
            );
            Ok(2)
        }
    }
}

/// `pir auth print-api-key [--provider <p>] [--model <m>]` (upstream `auth
/// print-api-key`): the provider comes from `--provider`, or resolves from
/// the `--model` pattern. A provider configured with OAuth errors with the
/// upstream text (credential-print.ts:110-112) instead of printing the
/// OAuth-derived key.
pub async fn print_api_key(provider: Option<&str>, model: Option<&str>) -> AiResult<()> {
    print_api_key_in(&crate::ai::providers::agent_dir(), provider, model).await
}

/// [`print_api_key`] against an EXPLICIT agent directory: stored credentials
/// are read from `<agent_dir>/auth.json` instead of the process environment's
/// agent dir, so an embedder or a test never touches global credential state.
pub async fn print_api_key_in(
    agent_dir: &std::path::Path,
    provider: Option<&str>,
    model: Option<&str>,
) -> AiResult<()> {
    let provider = resolve_provider_from_flags(
        provider,
        model,
        "Credential printing requires --provider <provider> or --model <model>",
    )?;
    // Upstream skips OAuth-configured providers for the api-key kind
    // (credential-print.ts:92-94) and then reports the dedicated error
    // (credential-print.ts:110-112).
    if matches!(
        FileAuthStorage::in_agent_dir(agent_dir).read_stored(&provider)?,
        Some(StoredCredential::OAuth(_))
    ) {
        return Err(AiError::Authentication(format!(
            "Provider \"{provider}\" is configured with OAuth, not an API key"
        )));
    }
    match resolve_printable_credential_in(agent_dir, &provider, false).await? {
        Some((key, _source)) => {
            println!("{key}");
            Ok(())
        }
        None => Err(AiError::Authentication(format!(
            "no credential for provider {provider}; run `pir auth login {provider}` or set the \
             provider's API-key environment variable"
        ))),
    }
}

/// Default bearer-token minimum validity (upstream
/// `DEFAULT_BEARER_TOKEN_MIN_EXPIRY_MS` in `cli/credential-print.ts`:
/// 30 minutes).
const DEFAULT_BEARER_TOKEN_MIN_EXPIRY_SECS: u64 = 30 * 60;

/// Resolve the provider a model pattern belongs to (upstream
/// `resolveCliModel`): exact `provider/model` / bare-id match first, then a
/// fuzzy match over the configured model environment. Public for tests/.
pub fn provider_for_model_pattern(pattern: &str) -> AiResult<String> {
    provider_for_model_pattern_in(&crate::ai::providers::agent_dir(), pattern)
}

/// [`provider_for_model_pattern`] against an EXPLICIT agent directory (its
/// `models.json` layer is the model environment the fuzzy match runs over).
pub fn provider_for_model_pattern_in(
    agent_dir: &std::path::Path,
    pattern: &str,
) -> AiResult<String> {
    if let Some((provider, model_id)) = pattern.split_once('/') {
        // A canonical `provider/model` reference needs no environment lookup.
        if !provider.trim().is_empty()
            && !model_id.trim().is_empty()
            && pattern.matches('/').count() == 1
        {
            return Ok(provider.trim().to_string());
        }
    }
    let environment = crate::ai::providers::load_pi_environment_in(agent_dir, None)?;
    let models = environment.models.clone();
    let parsed = crate::ai::providers::resolution::parse_model_pattern(pattern, &models, false);
    if let Some(model) = parsed.model {
        return Ok(model.provider);
    }
    Err(AiError::Authentication(format!(
        "Model \"{pattern}\" not found. Use --list-models to see available models."
    )))
}

/// `pir auth print-bearer-token [--provider <p>] [--model <pattern>]
/// [--min-expiry <secs>]` (upstream `pi auth print-bearer-token`,
/// `cli/credential-print.ts`): print the OAuth bearer token for the given
/// provider, or for the provider backing the given model pattern. One of
/// `--provider`/`--model` is required (upstream
/// `validateAuthCommandArgs`). Tokens expiring within `min_expiry_secs`
/// (default 30 minutes) are refreshed first.
pub async fn print_bearer_token(
    provider: Option<&str>,
    model: Option<&str>,
    min_expiry_secs: Option<u64>,
) -> crate::Result<()> {
    let provider = resolve_provider_from_flags(
        provider,
        model,
        "Credential printing requires --provider <provider> or --model <model>",
    )?;
    let storage = std::sync::Arc::new(storage());
    let Some(credential) = storage.read_stored(&provider)? else {
        return Err(anyhow::anyhow!(
            "Provider \"{provider}\" is not configured with an OAuth bearer token"
        ));
    };
    let StoredCredential::OAuth(credential) = credential else {
        return Err(anyhow::anyhow!(
            "Provider \"{provider}\" is not configured with an OAuth bearer token"
        ));
    };
    let Some(flow) = oauth_flow_for(&provider, None) else {
        return Err(anyhow::anyhow!(
            "no OAuth handler for stored credential of provider {provider}"
        ));
    };
    // Refresh when the token expires within the minimum validity window
    // (upstream getAuth's `minOAuthValidityMs` path).
    let min_expiry_ms = min_expiry_secs
        .unwrap_or(DEFAULT_BEARER_TOKEN_MIN_EXPIRY_SECS)
        .saturating_mul(1000) as i64;
    let credential = if super::resolve::oauth_expires_soon(&credential, min_expiry_ms) {
        super::resolve::refresh_stored_oauth_credential(
            storage,
            &provider,
            flow.clone(),
            move |current| super::resolve::oauth_expires_soon(current, min_expiry_ms),
        )
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!("Provider \"{provider}\" is not configured with an OAuth bearer token")
        })?
    } else {
        credential
    };
    let auth = flow.to_auth(&credential)?;
    let bearer = auth
        .api_key
        .or_else(|| auth.headers.as_ref().and_then(bearer_from_headers))
        .ok_or_else(|| {
            anyhow::anyhow!("Provider \"{provider}\" is not configured with an OAuth bearer token")
        })?;
    println!("{bearer}");
    Ok(())
}

/// Shared resolution helper for tests and future callers: the registry-style
/// resolution over the file store (stored OAuth first, then stored api key,
/// then ambient env).
pub async fn resolve_provider(
    provider: &str,
    api_key_auth: Option<&ApiKeyAuth>,
) -> AiResult<Option<crate::ai::types::AuthResult>> {
    let storage = Arc::new(storage());
    let flow = oauth_flow_for(provider, None);
    resolve_stored_auth(&storage, provider, flow.as_ref(), &|credential: Option<
        &crate::ai::types::ApiKeyCredential,
    >| {
        match (api_key_auth, credential) {
            (Some(auth), _) => auth.resolve(&EnvAuthContext::new(), credential),
            (None, _) => Ok(None),
        }
    })
    .await
}
