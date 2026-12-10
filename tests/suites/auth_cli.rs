//! `pir auth` CLI surface tests: clap parsing of the subcommands and flags,
//! mirroring the upstream `auth-command.ts` grammar (`--provider`, `--json`,
//! `--credentials`, `--no-refresh`).

use clap::Parser;
use pir::coding_agent::cli::{AuthCommand, Cli, Command};

fn parse(args: &[&str]) -> Command {
    Cli::try_parse_from(std::iter::once("pir").chain(args.iter().copied()))
        .unwrap_or_else(|error| panic!("parse failed for {args:?}: {error}"))
        .command
        .expect("subcommand expected")
}

#[test]
fn bare_auth_defaults_to_status() {
    match parse(&["auth"]) {
        Command::Auth { command } => {
            assert!(matches!(command, None | Some(AuthCommand::Status)));
        }
        other => panic!("expected auth command, got {other:?}"),
    }
}

#[test]
fn auth_status_subcommand_parses() {
    assert!(matches!(
        parse(&["auth", "status"]),
        Command::Auth {
            command: Some(AuthCommand::Status)
        }
    ));
}

#[test]
fn auth_login_takes_provider_and_agent_name() {
    match parse(&["auth", "login", "anthropic"]) {
        Command::Auth {
            command:
                Some(AuthCommand::Login {
                    provider,
                    agent_name,
                    api_key,
                    no_browser,
                }),
        } => {
            assert_eq!(provider, "anthropic");
            assert_eq!(agent_name, None);
            assert!(!api_key, "the default is the account sign-in");
            assert!(!no_browser, "the default opens the browser");
        }
        other => panic!("unexpected: {other:?}"),
    }
    match parse(&["auth", "login", "openai", "--agent-name", "Pi"]) {
        Command::Auth {
            command:
                Some(AuthCommand::Login {
                    provider,
                    agent_name,
                    ..
                }),
        } => {
            assert_eq!(provider, "openai");
            assert_eq!(agent_name.as_deref(), Some("Pi"));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn auth_login_parses_api_key_and_no_browser() {
    // Upstream `cli/auth-command.ts:41` help: `pi auth login <provider>
    // [--api-key] [--no-browser]`.
    match parse(&["auth", "login", "openai", "--api-key"]) {
        Command::Auth {
            command:
                Some(AuthCommand::Login {
                    api_key,
                    no_browser,
                    ..
                }),
        } => {
            assert!(api_key);
            assert!(!no_browser);
        }
        other => panic!("unexpected: {other:?}"),
    }
    match parse(&["auth", "login", "anthropic", "--no-browser"]) {
        Command::Auth {
            command:
                Some(AuthCommand::Login {
                    api_key,
                    no_browser,
                    ..
                }),
        } => {
            assert!(!api_key);
            assert!(no_browser);
        }
        other => panic!("unexpected: {other:?}"),
    }
    // The combination parses (its validation is a runtime error, upstream
    // `parseLoginRequest`: "--no-browser only applies to account sign-in;
    // omit it with --api-key.").
    match parse(&["auth", "login", "openai", "--api-key", "--no-browser"]) {
        Command::Auth {
            command:
                Some(AuthCommand::Login {
                    api_key,
                    no_browser,
                    ..
                }),
        } => {
            assert!(api_key);
            assert!(no_browser);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn auth_login_flags_validate_the_upstream_combination() {
    let account = pir::ai::auth::cli::LoginRequest {
        provider: "anthropic",
        agent_name: None,
        api_key: false,
        no_browser: true,
    };
    assert!(
        account.validate().is_ok(),
        "--no-browser is an account sign-in"
    );

    let both = pir::ai::auth::cli::LoginRequest {
        provider: "openai",
        agent_name: None,
        api_key: true,
        no_browser: true,
    };
    let error = both
        .validate()
        .expect_err("the combination must be refused");
    assert!(
        error
            .to_string()
            .contains("--no-browser only applies to account sign-in"),
        "got: {error}"
    );
}

fn option(id: &str, label: &str) -> pir::ai::auth::SelectOption {
    pir::ai::auth::SelectOption {
        id: id.to_string(),
        label: label.to_string(),
        description: None,
    }
}

#[test]
fn account_sign_in_takes_the_browser_method_and_records_the_rest_as_skipped() {
    // Upstream `selectMethod` (`cli/auth-login.ts:155-158`): the browser
    // method is listed first, so the browser policy takes it and the others
    // become the "To use … instead" hint.
    let options = vec![
        option("browser", "Browser login (default)"),
        option("device-code", "Device code login (headless)"),
    ];
    let step = pir::ai::auth::cli::login_select_step(
        pir::ai::auth::cli::LoginMethodChoice::Browser,
        "Select login method:",
        &options,
    );
    match step {
        pir::ai::auth::cli::LoginSelectStep::Take { id, skipped } => {
            assert_eq!(id, "browser");
            assert_eq!(skipped, vec!["Device code login (headless)".to_string()]);
        }
        other => panic!("the browser policy takes the first method: {other:?}"),
    }
    // A provider with no method choice: the only method is taken and there is
    // nothing to hint.
    let only = vec![option("browser", "Browser login")];
    match pir::ai::auth::cli::login_select_step(
        pir::ai::auth::cli::LoginMethodChoice::Browser,
        "Select login method:",
        &only,
    ) {
        pir::ai::auth::cli::LoginSelectStep::Take { id, skipped } => {
            assert_eq!(id, "browser");
            assert!(skipped.is_empty(), "nothing else to offer");
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn no_browser_skips_the_browser_method() {
    // Upstream `selectMethod` (`cli/auth-login.ts:163-176`): with another
    // method available, `--no-browser` takes it and records the browser one as
    // skipped; the browser URL is printed but never opened.
    let options = vec![
        option("browser", "Browser login (default)"),
        option("device-code", "Device code login (headless)"),
    ];
    match pir::ai::auth::cli::login_select_step(
        pir::ai::auth::cli::LoginMethodChoice::Other,
        "Select login method:",
        &options,
    ) {
        pir::ai::auth::cli::LoginSelectStep::Take { id, skipped } => {
            assert_eq!(id, "device-code");
            assert_eq!(skipped, vec!["Browser login (default)".to_string()]);
        }
        other => panic!("--no-browser takes the next method: {other:?}"),
    }
    // Browser-only provider: still the browser method (the URL just is not
    // opened), and no skipped hint (upstream `if (!onlyOther) return first.id`).
    let only = vec![option("browser", "Browser login")];
    match pir::ai::auth::cli::login_select_step(
        pir::ai::auth::cli::LoginMethodChoice::Other,
        "Select login method:",
        &only,
    ) {
        pir::ai::auth::cli::LoginSelectStep::Take { id, skipped } => {
            assert_eq!(id, "browser");
            assert!(skipped.is_empty());
        }
        other => panic!("unexpected: {other:?}"),
    }
    // Two or more non-browser methods: the browser one is out, the rest is
    // asked (upstream `selectInTerminal(prompt.message, others, …)`).
    let many = vec![
        option("browser", "Browser login"),
        option("device-code", "Device code login"),
        option("paste", "Paste a code"),
    ];
    match pir::ai::auth::cli::login_select_step(
        pir::ai::auth::cli::LoginMethodChoice::Other,
        "Select login method:",
        &many,
    ) {
        pir::ai::auth::cli::LoginSelectStep::Ask { options, .. } => {
            assert_eq!(options.len(), 2);
            assert_eq!(options[0].id, "device-code");
            assert_eq!(options[1].id, "paste");
        }
        other => panic!("two methods are asked: {other:?}"),
    }
}

#[test]
fn api_key_sign_in_asks_every_selection() {
    // Upstream `selectMethod` (`cli/auth-login.ts:151`): `methodChoice` is
    // `"ask"` for an API-key sign-in, so the full list is shown.
    let options = vec![
        option("browser", "Browser login (default)"),
        option("device-code", "Device code login (headless)"),
    ];
    match pir::ai::auth::cli::login_select_step(
        pir::ai::auth::cli::LoginMethodChoice::Ask,
        "Select login method:",
        &options,
    ) {
        pir::ai::auth::cli::LoginSelectStep::Ask { options: asked, .. } => {
            assert_eq!(asked.len(), 2, "nothing is preselected");
        }
        other => panic!("--api-key asks every selection: {other:?}"),
    }
}

#[test]
fn skipped_method_hint_matches_the_upstream_wording() {
    // `cli/auth-login.ts:175-182`: one skipped method names it and the rerun
    // command; several list them.
    assert_eq!(
        pir::ai::auth::cli::skipped_methods_hint(&[], "anthropic"),
        None
    );
    assert_eq!(
        pir::ai::auth::cli::skipped_methods_hint(
            &["Device code login (headless)".to_string()],
            "openai-codex"
        )
        .as_deref(),
        Some(
            "To use \"Device code login (headless)\" instead, run \"pir auth login openai-codex --no-browser\""
        )
    );
    let several = pir::ai::auth::cli::skipped_methods_hint(
        &["Browser login".to_string(), "Paste a code".to_string()],
        "anthropic",
    )
    .expect("several methods produce a hint");
    assert!(
        several
            == "Other sign-in methods: \"Browser login\", \"Paste a code\". Run \"pir auth login anthropic --no-browser\" to choose one.",
        "got: {several}"
    );
}

struct TempAgentDir(std::path::PathBuf);

impl TempAgentDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-radius-mcp-{tag}-{}-{}",
            std::process::id(),
            pir::ai::util::now_ms()
        ));
        std::fs::create_dir_all(&path).expect("temp agent dir");
        TempAgentDir(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempAgentDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn radius_login_plans_the_mcp_server_with_upstream_names() {
    // Upstream `planRadiusMcpServer` (`core/radius-mcp.ts:18-45`): the server
    // is added as `radius`, and a name whose `mcp__` namespace is taken moves
    // to `radius-mcp`, then `radius-mcp-2`…
    let temp = TempAgentDir::new("names");
    let plan = pir::ai::auth::cli::plan_radius_mcp_server_for_tests(temp.path())
        .expect("plan")
        .expect("an empty config needs the server");
    assert_eq!(plan, "radius");

    pir::coding_agent::cli::mcp_config_upsert(
        &pir::config::mcp::global_mcp_path(temp.path()),
        "radius",
        &serde_json::json!({ "command": "unrelated-stdio-server" }),
    )
    .expect("seed a colliding namespace");
    let plan = pir::ai::auth::cli::plan_radius_mcp_server_for_tests(temp.path())
        .expect("plan")
        .expect("the namespace collision changes the name");
    assert_eq!(
        plan, "radius-mcp",
        "the second attempt avoids the namespace"
    );

    pir::coding_agent::cli::mcp_config_upsert(
        &pir::config::mcp::global_mcp_path(temp.path()),
        "radius-mcp",
        &serde_json::json!({ "command": "another-stdio-server" }),
    )
    .expect("seed the second namespace");
    let plan = pir::ai::auth::cli::plan_radius_mcp_server_for_tests(temp.path())
        .expect("plan")
        .expect("still missing a Radius server");
    assert_eq!(plan, "radius-mcp-2");
}

#[test]
fn radius_mcp_plan_is_none_when_a_server_already_uses_the_login() {
    // Upstream: `existing.auth?.provider === providerId` → undefined. A server
    // pointing at the Radius MCP endpoint with this login needs no change.
    let temp = TempAgentDir::new("already");
    pir::coding_agent::cli::mcp_config_upsert(
        &pir::config::mcp::global_mcp_path(temp.path()),
        "radius-gateway",
        &serde_json::json!({
            "url": "https://radius.pi.dev/mcp/",
            "auth": { "provider": "radius" }
        }),
    )
    .expect("seed an already-configured Radius server");
    assert_eq!(
        pir::ai::auth::cli::plan_radius_mcp_server_for_tests(temp.path()).expect("plan"),
        None,
        "a server already using this login is left alone"
    );

    // The same endpoint with a DIFFERENT login is updated in place, keeping its
    // name (upstream keeps `existing.name`).
    let temp = TempAgentDir::new("other-login");
    pir::coding_agent::cli::mcp_config_upsert(
        &pir::config::mcp::global_mcp_path(temp.path()),
        "radius-gateway",
        &serde_json::json!({
            "url": "https://radius.pi.dev/mcp",
            "auth": { "provider": "anthropic" }
        }),
    )
    .expect("seed a Radius server with another login");
    assert_eq!(
        pir::ai::auth::cli::plan_radius_mcp_server_for_tests(temp.path())
            .expect("plan")
            .as_deref(),
        Some("radius-gateway")
    );
}

#[test]
fn auth_logout_takes_provider() {
    match parse(&["auth", "logout", "openrouter"]) {
        Command::Auth {
            command: Some(AuthCommand::Logout { provider }),
        } => assert_eq!(provider, "openrouter"),
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn auth_check_mirrors_upstream_flags() {
    match parse(&["auth", "check", "--provider", "anthropic", "--json"]) {
        Command::Auth {
            command:
                Some(AuthCommand::Check {
                    provider,
                    model,
                    json,
                    credentials,
                    no_refresh,
                }),
        } => {
            assert_eq!(provider.as_deref(), Some("anthropic"));
            assert_eq!(model, None);
            assert!(json);
            assert!(!credentials);
            assert!(!no_refresh);
        }
        other => panic!("unexpected: {other:?}"),
    }
    match parse(&[
        "auth",
        "check",
        "--provider",
        "openai",
        "--credentials",
        "--no-refresh",
    ]) {
        Command::Auth {
            command:
                Some(AuthCommand::Check {
                    credentials,
                    no_refresh,
                    ..
                }),
        } => {
            assert!(credentials);
            assert!(no_refresh);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn auth_print_api_key_mirrors_upstream_flag() {
    match parse(&["auth", "print-api-key", "--provider", "github-copilot"]) {
        Command::Auth {
            command: Some(AuthCommand::PrintApiKey { provider, model }),
        } => {
            assert_eq!(provider.as_deref(), Some("github-copilot"));
            assert_eq!(model, None);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn auth_check_requires_provider_or_model() {
    // Upstream `auth check` accepts `--provider` OR `--model`
    // (cli/auth-command.ts:108-112); clap no longer requires `--provider`,
    // the runtime resolver enforces the pair.
    let parsed = Cli::try_parse_from(["pir", "auth", "check"])
        .expect("auth check without flags parses; the runtime rejects it");
    assert!(matches!(
        parsed.command,
        Some(Command::Auth {
            command: Some(AuthCommand::Check { .. })
        })
    ));
    let error = pir::ai::auth::cli::resolve_provider_from_flags(
        None,
        None,
        "Auth checks require --provider <provider> or --model <model>",
    )
    .expect_err("auth check without provider or model must fail");
    assert!(
        error
            .to_string()
            .contains("Auth checks require --provider <provider> or --model <model>"),
        "{error}"
    );
}

#[test]
fn auth_unknown_flag_is_rejected() {
    let error = Cli::try_parse_from(["pir", "auth", "check", "--provider", "x", "--bogus"]).err();
    assert!(error.is_some(), "unknown flags must be rejected");
}

/// `print-bearer-token`'s model pattern resolves its provider: a canonical
/// `provider/model` reference needs no environment lookup (upstream
/// `resolveCredentialForPrint`, cli/credential-print.ts).
#[test]
fn print_bearer_token_resolves_provider_from_model_pattern() {
    assert_eq!(
        pir::ai::auth::cli::provider_for_model_pattern("anthropic/claude-opus")
            .expect("canonical reference"),
        "anthropic"
    );
    // Bare ids and unknown references need the model environment; without a
    // single '/' a bare id is not a canonical provider reference, so it goes
    // through the environment lookup and fails with the upstream-style text
    // when no such model exists anywhere.
    let error = pir::ai::auth::cli::provider_for_model_pattern("no-such-model-xyz").unwrap_err();
    assert!(error.to_string().contains("not found"), "{error}");
}

// ---------------------------------------------------------------------------
// Upstream credential-print.ts error surface (round-2 parity wave)
// ---------------------------------------------------------------------------

/// A scratch agent dir plus a current-thread runtime for a sync test.
///
/// The credential CLI takes the agent dir as an argument
/// ([`pir::ai::auth::cli::print_api_key_in`],
/// [`pir::ai::auth::cli::resolve_printable_credential_in`],
/// [`pir::ai::auth::cli::resolve_provider_from_flags_in`]), so these tests
/// write and read their own directory and neither pin `PIR_AGENT_DIR` nor take
/// the binary-wide lock.
fn env_guard(label: &str) -> (tokio::runtime::Runtime, ScratchAgentDir) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    (runtime, ScratchAgentDir::new(label))
}

/// A scratch agent dir, removed on drop.
struct ScratchAgentDir(std::path::PathBuf);

impl ScratchAgentDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-auth-cli-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create scratch agent dir");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for ScratchAgentDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An explicit `--provider` naming no known provider errors with the
/// upstream text (credential-print.ts:57-59).
#[test]
fn unknown_provider_errors_with_upstream_text() {
    let agent_dir = ScratchAgentDir::new("auth-cli-unknown-provider");
    let error = pir::ai::auth::cli::resolve_provider_from_flags_in(
        agent_dir.path(),
        Some("definitely-not-a-provider-xyz"),
        None,
        "unused requirement",
    )
    .expect_err("an unknown provider must fail");
    assert!(
        error.to_string().contains(
            "Unknown provider \"definitely-not-a-provider-xyz\". Use --list-models to see available providers.",
        ),
        "upstream credential-print.ts:57-59 text, got: {error}"
    );

    // A known catalog provider still resolves.
    assert_eq!(
        pir::ai::auth::cli::resolve_provider_from_flags_in(
            agent_dir.path(),
            Some("anthropic"),
            None,
            "unused",
        )
        .expect("a known provider resolves"),
        "anthropic"
    );
}

/// `print-api-key` on an OAuth-configured provider errors with the upstream
/// text instead of printing the OAuth-derived key
/// (credential-print.ts:92-94, 110-112).
#[test]
fn print_api_key_rejects_oauth_configured_providers() {
    let (runtime, agent_dir) = env_guard("auth-cli-oauth-print");

    // Store an OAuth credential for a known provider.
    pir::ai::auth::FileAuthStorage::in_agent_dir(agent_dir.path())
        .store(
            "anthropic",
            pir::ai::auth::StoredCredential::OAuth(pir::ai::auth::OAuthCredential::new(
                "access-token",
                "refresh-token",
                i64::MAX,
            )),
        )
        .expect("store oauth credential");

    let error = runtime
        .block_on(pir::ai::auth::cli::print_api_key_in(
            agent_dir.path(),
            Some("anthropic"),
            None,
        ))
        .expect_err("print-api-key must refuse an OAuth-configured provider");
    assert!(
        error
            .to_string()
            .contains("Provider \"anthropic\" is configured with OAuth, not an API key",),
        "upstream credential-print.ts:110-112 text, got: {error}"
    );
}

/// A model pattern that resolves under several configured credentials errors
/// with the upstream ambiguity text (credential-print.ts:84-85).
#[test]
fn model_pattern_matching_multiple_configured_providers_errors() {
    let (_runtime, agent_dir) = env_guard("auth-cli-multi-match");
    let agent_dir = agent_dir.path().to_path_buf();

    // Two custom providers, each defining the same unique model id (the id is
    // unique enough that no built-in catalog model fuzzy-matches it).
    std::fs::write(
        agent_dir.join("models.json"),
        r#"{
            "providers": {
                "zz-prov-b": {
                    "name": "Probe B",
                    "baseUrl": "http://127.0.0.1:9/v1",
                    "api": "openai-chat",
                    "models": [{ "id": "zz-shared-model-xyz", "name": "Shared Model" }]
                },
                "zz-prov-a": {
                    "name": "Probe A",
                    "baseUrl": "http://127.0.0.1:9/v1",
                    "api": "openai-chat",
                    "models": [{ "id": "zz-shared-model-xyz", "name": "Shared Model" }]
                }
            }
        }"#,
    )
    .expect("write models.json");
    let storage = pir::ai::auth::FileAuthStorage::in_agent_dir(&agent_dir);
    for provider in ["zz-prov-a", "zz-prov-b"] {
        storage
            .store(
                provider,
                pir::ai::auth::StoredCredential::ApiKey(pir::ai::types::ApiKeyCredential::new(
                    Some("key".to_string()),
                )),
            )
            .expect("store api-key credential");
    }

    let error = pir::ai::auth::cli::resolve_provider_from_flags_in(
        &agent_dir,
        None,
        Some("zz-shared-model-xyz"),
        "unused requirement",
    )
    .expect_err("two configured providers match");
    assert!(
        error.to_string().contains(
            "Multiple configured providers matched (zz-prov-a, zz-prov-b). Specify --provider.",
        ),
        "upstream credential-print.ts:84-85 text, got: {error}"
    );

    // With only one configured credential the same pattern resolves.
    storage.delete("zz-prov-b").expect("delete one credential");
    assert_eq!(
        pir::ai::auth::cli::resolve_provider_from_flags_in(
            &agent_dir,
            None,
            Some("zz-shared-model-xyz"),
            "unused requirement"
        )
        .expect("one configured provider resolves"),
        "zz-prov-a"
    );

    // A canonical `provider/model` reference still resolves without any
    // configured credential (pir's existing canonical shortcut).
    storage.delete("zz-prov-a").expect("delete last credential");
    assert_eq!(
        pir::ai::auth::cli::resolve_provider_from_flags_in(
            &agent_dir,
            None,
            Some("zz-prov-a/zz-shared-model-xyz"),
            "unused requirement"
        )
        .expect("canonical reference resolves"),
        "zz-prov-a"
    );
}

/// PIR-BIN-033: a models.json provider `apiKey` is the credential the request
/// path sends, so `auth check`/`print-api-key` and the `--model` configured-
/// provider scan must see it (upstream resolves auth through the model
/// runtime).
#[test]
fn models_json_api_key_is_a_printable_credential() {
    let (runtime, agent_dir) = env_guard("auth-models-json-key");
    let agent_dir = agent_dir.path().to_path_buf();
    std::fs::write(
        agent_dir.join("models.json"),
        r#"{
            "providers": {
                "zz-gw": {
                    "name": "Gateway",
                    "baseUrl": "http://127.0.0.1:9/v1",
                    "api": "openai-chat",
                    "apiKey": "sk-gw-key",
                    "models": [{ "id": "zz-gw-model", "name": "GW Model" }]
                }
            }
        }"#,
    )
    .expect("write models.json");

    let resolved = runtime
        .block_on(pir::ai::auth::cli::resolve_printable_credential_in(
            &agent_dir, "zz-gw", true,
        ))
        .expect("credential resolution")
        .expect("models.json apiKey must resolve");
    assert_eq!(resolved.0, "sk-gw-key");
    assert_eq!(resolved.1, "api_key");
    assert_eq!(
        pir::ai::auth::cli::resolve_provider_from_flags_in(
            &agent_dir,
            None,
            Some("zz-gw-model"),
            "unused requirement"
        )
        .expect("the models.json provider is a configured credential"),
        "zz-gw"
    );
}

/// Upstream #11787: the auth lock resolves the path, so every alias of
/// auth.json (`.`/`..` spellings, symlinked agent dirs) shares one lock.
#[test]
fn auth_storage_lock_path_is_canonical_across_path_aliases() {
    use pir::ai::auth::storage::FileAuthStorage;

    let root = std::env::temp_dir().join(format!(
        "pir-auth-lock-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let dir = root.join("agent");
    std::fs::create_dir_all(dir.join("nested")).expect("create agent dir");
    std::fs::write(dir.join("auth.json"), "{}").expect("seed auth.json");

    let plain = FileAuthStorage::new(dir.join("auth.json"));
    let dot = FileAuthStorage::new(dir.join(".").join("auth.json"));
    let parent = FileAuthStorage::new(dir.join("nested").join("..").join("auth.json"));
    let lock = plain.lock_file_path();
    assert_eq!(dot.lock_file_path(), lock);
    assert_eq!(parent.lock_file_path(), lock);
    assert_eq!(
        lock,
        std::path::PathBuf::from(format!(
            "{}.lock",
            std::fs::canonicalize(dir.join("auth.json"))
                .expect("canonical auth path")
                .display()
        ))
    );

    #[cfg(unix)]
    {
        let alias = root.join("alias.json");
        std::os::unix::fs::symlink(dir.join("auth.json"), &alias).expect("create symlink");
        assert_eq!(FileAuthStorage::new(alias).lock_file_path(), lock);
    }

    let _ = std::fs::remove_dir_all(&root);
}
