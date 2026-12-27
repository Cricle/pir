use super::*;

// ---------------------------------------------------------------------------
// Flow (upstream packages/mcp/src/oauth/flow.ts)
// ---------------------------------------------------------------------------

pub(in crate::mcp) fn normalized_host(url: &reqwest::Url) -> Option<String> {
    Some(
        url.host_str()?
            .trim_matches(|ch| ch == '[' || ch == ']')
            .trim_end_matches('.')
            .to_ascii_lowercase(),
    )
}

pub(in crate::mcp) fn host_is_loopback(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    let Ok(ip) = host.parse::<std::net::IpAddr>() else {
        return false;
    };
    match ip {
        std::net::IpAddr::V4(value) => value.is_loopback(),
        std::net::IpAddr::V6(value) => {
            value.is_loopback()
                || value
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| mapped.is_loopback())
        }
    }
}

pub(in crate::mcp) fn host_is_local_or_private(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    let Ok(ip) = host.parse::<std::net::IpAddr>() else {
        return false;
    };
    match ip {
        std::net::IpAddr::V4(value) => {
            value.is_loopback()
                || value.is_private()
                || value.is_link_local()
                || value.is_unspecified()
                || value.is_multicast()
        }
        std::net::IpAddr::V6(value) => {
            value.is_loopback()
                || value.is_unicast_link_local()
                || value.is_unspecified()
                || value.is_multicast()
                || (value.segments()[0] & 0xfe00) == 0xfc00
                || value.to_ipv4_mapped().is_some_and(|mapped| {
                    mapped.is_loopback()
                        || mapped.is_private()
                        || mapped.is_link_local()
                        || mapped.is_unspecified()
                        || mapped.is_multicast()
                })
        }
    }
}

/// Refuse to send OAuth credentials to a non-HTTPS endpoint (upstream
/// `secureEndpoint`; loopback is exempt, RFC 8252).
pub(in crate::mcp) fn secure_endpoint(value: &str) -> OAuthResult<reqwest::Url> {
    let url = reqwest::Url::parse(value)
        .map_err(|error| fatal(format!("Invalid OAuth endpoint {value}: {error}")))?;
    let loopback_host = url.host_str().is_some_and(|_| {
        normalized_host(&url).is_some_and(|normalized| host_is_loopback(&normalized))
    });
    if url.scheme() != "https" && !loopback_host {
        return Err(McpOAuthError::InsecureEndpoint(url.to_string()));
    }
    Ok(url)
}

#[doc(hidden)]
pub fn secure_discovered_endpoint(value: &str, label: &str) -> OAuthResult<reqwest::Url> {
    let url = reqwest::Url::parse(value)
        .map_err(|error| fatal(format!("Invalid {label} {value}: {error}")))?;
    if url.scheme() != "https" {
        return Err(McpOAuthError::InsecureEndpoint(url.to_string()));
    }
    let Some(host) = normalized_host(&url) else {
        return Err(fatal(format!("{label} has no host")));
    };
    if host_is_local_or_private(&host) {
        return Err(fatal(format!("Refusing local {label} {url}")));
    }
    Ok(url)
}

pub(in crate::mcp) fn validate_discovered_metadata(
    metadata: &AuthorizationServerMetadata,
) -> OAuthResult<()> {
    secure_discovered_endpoint(&metadata.issuer, "authorization server issuer")?;
    secure_discovered_endpoint(&metadata.authorization_endpoint, "authorization endpoint")?;
    secure_discovered_endpoint(&metadata.token_endpoint, "token endpoint")?;
    if let Some(endpoint) = metadata.registration_endpoint.as_deref() {
        secure_discovered_endpoint(endpoint, "registration endpoint")?;
    }
    Ok(())
}

/// `native` for loopback or custom-scheme redirect URIs, else `web` (MCP
/// SEP-837; upstream `applicationType`).
pub(in crate::mcp) fn application_type(redirect_uris: &[String]) -> &'static str {
    let native = redirect_uris.iter().any(|uri| {
        let Ok(url) = reqwest::Url::parse(uri) else {
            return false;
        };
        let loopback = normalized_host(&url).is_some_and(|host| host_is_loopback(&host));
        (url.scheme() != "http" && url.scheme() != "https") || loopback
    });
    if native {
        "native"
    } else {
        "web"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::mcp) enum ClientAuthMethod {
    ClientSecretBasic,
    ClientSecretPost,
    None,
}

/// Pick the token endpoint client auth method (upstream
/// `selectClientAuthMethod`).
pub(in crate::mcp) fn select_client_auth_method(
    information: &OAuthClientInformation,
    supported: &[String],
) -> ClientAuthMethod {
    let supported_has = |method: &str| supported.iter().any(|item| item == method);
    if let Some(hinted) = information.token_endpoint_auth_method() {
        let known = matches!(
            hinted,
            "client_secret_basic" | "client_secret_post" | "none"
        );
        if known && (supported.is_empty() || supported_has(hinted)) {
            return match hinted {
                "client_secret_basic" => ClientAuthMethod::ClientSecretBasic,
                "client_secret_post" => ClientAuthMethod::ClientSecretPost,
                _ => ClientAuthMethod::None,
            };
        }
    }
    if supported.is_empty() {
        return if information.client_secret.is_some() {
            ClientAuthMethod::ClientSecretBasic
        } else {
            ClientAuthMethod::None
        };
    }
    if information.client_secret.is_some() && supported_has("client_secret_basic") {
        return ClientAuthMethod::ClientSecretBasic;
    }
    if information.client_secret.is_some() && supported_has("client_secret_post") {
        return ClientAuthMethod::ClientSecretPost;
    }
    if supported_has("none") {
        return ClientAuthMethod::None;
    }
    if information.client_secret.is_some() {
        ClientAuthMethod::ClientSecretPost
    } else {
        ClientAuthMethod::None
    }
}

/// The client auth applied to a token request (upstream
/// `applyClientAuthentication`).
pub(in crate::mcp) fn apply_client_authentication(
    method: ClientAuthMethod,
    information: &OAuthClientInformation,
    headers: &mut Vec<(String, String)>,
    params: &mut Vec<(String, String)>,
) -> OAuthResult<()> {
    match method {
        ClientAuthMethod::ClientSecretBasic => {
            let Some(secret) = information.client_secret.as_deref() else {
                return Err(fatal("client_secret_basic requires a client secret"));
            };
            use base64::Engine as _;
            let credentials = base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{secret}", information.client_id));
            headers.push(("Authorization".to_string(), format!("Basic {credentials}")));
        }
        ClientAuthMethod::ClientSecretPost => {
            params.push(("client_id".to_string(), information.client_id.clone()));
            if let Some(secret) = information.client_secret.as_deref() {
                params.push(("client_secret".to_string(), secret.to_string()));
            }
        }
        ClientAuthMethod::None => {
            params.push(("client_id".to_string(), information.client_id.clone()));
        }
    }
    Ok(())
}

/// An authorization request plus its PKCE verifier (upstream
/// `startAuthorization`).
pub(in crate::mcp) struct AuthorizationStart {
    pub(in crate::mcp) authorization_url: reqwest::Url,
    pub(in crate::mcp) code_verifier: String,
}

/// Build the authorization URL with PKCE S256 (upstream `pkce` +
/// `startAuthorization`; the PKCE pair comes from pir's provider flows).
pub(in crate::mcp) fn start_authorization(
    authorization_server_url: &reqwest::Url,
    metadata: Option<&AuthorizationServerMetadata>,
    client_information: &OAuthClientInformation,
    redirect_url: &str,
    scope: Option<&str>,
    state: Option<&str>,
    resource: Option<&str>,
) -> OAuthResult<AuthorizationStart> {
    if let Some(metadata) = metadata {
        if !metadata
            .response_types_supported
            .iter()
            .any(|item| item == "code")
        {
            return Err(fatal(
                "Authorization server does not support authorization codes",
            ));
        }
        if let Some(methods) = &metadata.code_challenge_methods_supported {
            if !methods.iter().any(|item| item == "S256") {
                return Err(fatal("Authorization server does not support PKCE S256"));
            }
        }
    }
    let mut url = match metadata.map(|metadata| metadata.authorization_endpoint.as_str()) {
        Some(endpoint) => reqwest::Url::parse(endpoint)
            .map_err(|error| fatal(format!("Invalid authorization endpoint: {error}")))?,
        None => authorization_server_url
            .join("/authorize")
            .map_err(|error| fatal(format!("Invalid authorization server URL: {error}")))?,
    };
    let pkce = generate_pkce();
    let mut pairs: Vec<(String, String)> = vec![
        ("response_type".to_string(), "code".to_string()),
        (
            "client_id".to_string(),
            client_information.client_id.clone(),
        ),
        ("code_challenge".to_string(), pkce.challenge),
        ("code_challenge_method".to_string(), "S256".to_string()),
        ("redirect_uri".to_string(), redirect_url.to_string()),
    ];
    if let Some(state) = state {
        pairs.push(("state".to_string(), state.to_string()));
    }
    if let Some(scope) = scope.filter(|scope| !scope.is_empty()) {
        pairs.push(("scope".to_string(), scope.to_string()));
        if scope
            .split_whitespace()
            .any(|item| item == "offline_access")
        {
            pairs.push(("prompt".to_string(), "consent".to_string()));
        }
    }
    if let Some(resource) = resource {
        pairs.push(("resource".to_string(), resource.to_string()));
    }
    set_query_params(&mut url, &pairs);
    Ok(AuthorizationStart {
        authorization_url: url,
        code_verifier: pkce.verifier,
    })
}

/// `searchParams.set` semantics: replace an existing parameter, keep the
/// others.
pub(in crate::mcp) fn set_query_params(url: &mut reqwest::Url, pairs: &[(String, String)]) {
    let existing: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut().clear();
    for (key, value) in existing {
        if !pairs.iter().any(|(name, _)| name == &key) {
            url.query_pairs_mut().append_pair(&key, &value);
        }
    }
    for (key, value) in pairs {
        url.query_pairs_mut().append_pair(key, value);
    }
}

/// Register a client dynamically (upstream `registerClient`).
pub(in crate::mcp) async fn register_client(
    authorization_server_url: &reqwest::Url,
    metadata: Option<&AuthorizationServerMetadata>,
    client_metadata: &JsonValue,
    scope: Option<&str>,
) -> OAuthResult<OAuthClientInformation> {
    let endpoint = metadata.and_then(|metadata| metadata.registration_endpoint.clone());
    if metadata.is_some() && endpoint.is_none() {
        return Err(fatal(
            "Authorization server does not support dynamic client registration",
        ));
    }
    let url = match endpoint {
        Some(endpoint) => {
            secure_discovered_endpoint(&endpoint, "registration endpoint")?.to_string()
        }
        None => authorization_server_url
            .join("/register")
            .map_err(|error| fatal(format!("Invalid authorization server URL: {error}")))?
            .to_string(),
    };
    let mut body = client_metadata.clone();
    if let Some(object) = body.as_object_mut() {
        if !object.contains_key("application_type") {
            let redirect_uris: Vec<String> = object
                .get("redirect_uris")
                .and_then(JsonValue::as_array)
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            object.insert(
                "application_type".to_string(),
                JsonValue::String(application_type(&redirect_uris).to_string()),
            );
        }
        if let Some(scope) = scope.filter(|scope| !scope.is_empty()) {
            object.insert("scope".to_string(), JsonValue::String(scope.to_string()));
        }
    }
    let response = crate::ai::auth::http::post_json_with_headers(&url, &body, &[])
        .await
        .map_err(|error| fatal(error.to_string()))?;
    if !(200..300).contains(&response.status) {
        return Err(fatal(format!(
            "OAuth dynamic client registration failed with status {}: {}",
            response.status, response.body
        )));
    }
    let value: JsonValue = serde_json::from_str(&response.body).map_err(|error| {
        fatal(format!(
            "Invalid OAuth client registration response: {error}"
        ))
    })?;
    parse_client_information(&value)
}

/// A token endpoint request's options (upstream `TokenRequestOptions`).
pub(in crate::mcp) struct TokenRequestOptions<'a> {
    pub(in crate::mcp) metadata: Option<&'a AuthorizationServerMetadata>,
    pub(in crate::mcp) client_information: &'a OAuthClientInformation,
    pub(in crate::mcp) resource: Option<&'a str>,
}

/// POST the token endpoint (upstream `tokenRequest`): OAuth errors are read
/// from the body before the status, and `client_secret_basic` / `post` /
/// `none` client authentication is applied.
pub(in crate::mcp) async fn token_request(
    authorization_server_url: &reqwest::Url,
    options: &TokenRequestOptions<'_>,
    mut params: Vec<(String, String)>,
) -> OAuthResult<OAuthTokens> {
    let endpoint = match options
        .metadata
        .map(|metadata| metadata.token_endpoint.as_str())
    {
        Some(endpoint) => endpoint.to_string(),
        None => authorization_server_url
            .join("/token")
            .map_err(|error| fatal(format!("Invalid authorization server URL: {error}")))?
            .to_string(),
    };
    let url = secure_endpoint(&endpoint)?;
    if let Some(resource) = options.resource {
        params.push(("resource".to_string(), resource.to_string()));
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    let method = select_client_auth_method(
        options.client_information,
        options
            .metadata
            .and_then(|metadata| metadata.token_endpoint_auth_methods_supported.as_deref())
            .unwrap_or(&[]),
    );
    apply_client_authentication(
        method,
        options.client_information,
        &mut headers,
        &mut params,
    )?;
    let fields: Vec<(&str, &str)> = params
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let header_refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let response =
        crate::ai::auth::http::post_form_with_headers(url.as_str(), &fields, &header_refs)
            .await
            .map_err(|error| fatal(error.to_string()))?;
    let value: Option<JsonValue> = serde_json::from_str(&response.body).ok();
    if let Some(JsonValue::Object(object)) = &value {
        if let Some(code) = object.get("error").and_then(JsonValue::as_str) {
            let message = object
                .get("error_description")
                .and_then(JsonValue::as_str)
                .unwrap_or(code)
                .to_string();
            return Err(McpOAuthError::OAuth {
                code: code.to_string(),
                message,
            });
        }
    }
    if !(200..300).contains(&response.status) {
        return Err(McpOAuthError::OAuth {
            code: "server_error".to_string(),
            message: format!("HTTP {}: {}", response.status, response.body),
        });
    }
    parse_oauth_tokens(value.as_ref().unwrap_or(&JsonValue::Null))
}

/// Exchange an authorization code (upstream `exchangeAuthorizationCode`).
pub(in crate::mcp) async fn exchange_authorization_code(
    authorization_server_url: &reqwest::Url,
    options: &TokenRequestOptions<'_>,
    code: &str,
    code_verifier: &str,
    redirect_url: &str,
) -> OAuthResult<OAuthTokens> {
    token_request(
        authorization_server_url,
        options,
        vec![
            ("grant_type".to_string(), "authorization_code".to_string()),
            ("code".to_string(), code.to_string()),
            ("code_verifier".to_string(), code_verifier.to_string()),
            ("redirect_uri".to_string(), redirect_url.to_string()),
        ],
    )
    .await
}

/// Refresh the tokens; a refresh answer without `refresh_token` keeps the old
/// one (upstream `refreshAuthorization`).
pub(in crate::mcp) async fn refresh_authorization(
    authorization_server_url: &reqwest::Url,
    options: &TokenRequestOptions<'_>,
    refresh_token: &str,
) -> OAuthResult<OAuthTokens> {
    let mut tokens = token_request(
        authorization_server_url,
        options,
        vec![
            ("grant_type".to_string(), "refresh_token".to_string()),
            ("refresh_token".to_string(), refresh_token.to_string()),
        ],
    )
    .await?;
    if tokens.refresh_token.is_none() {
        tokens.refresh_token = Some(refresh_token.to_string());
    }
    Ok(tokens)
}

/// Record the requested scope when the server's answer carries none
/// (upstream `withScope`).
pub(in crate::mcp) fn with_scope(mut tokens: OAuthTokens, scope: Option<&str>) -> OAuthTokens {
    if tokens.scope.is_none() {
        if let Some(scope) = scope.filter(|scope| !scope.is_empty()) {
            tokens.scope = Some(scope.to_string());
        }
    }
    tokens
}

/// A Client ID Metadata Document to identify as instead of registering
/// (upstream `OAuthClientMetadataDocument`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::mcp) struct ClientMetadataDocument {
    pub(in crate::mcp) url: String,
    pub(in crate::mcp) redirect_url: String,
}

/// 12 characters identifying an MCP server URL in callback paths (upstream
/// `callbackId`, oauth.ts:239).
pub(in crate::mcp) fn callback_id(server_url: &str) -> String {
    let mut normalized = server_url.to_string();
    if let Ok(mut url) = reqwest::Url::parse(server_url) {
        url.set_fragment(None);
        normalized = url.to_string();
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(normalized.as_bytes());
    crate::ai::auth::pkce::base64url_encode(&digest[..9])
}

/// What the flow may do to this server's stored credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::mcp) enum CredentialKind {
    All,
    Tokens,
    /// A refresh-only failure with a still-current stored client: drop the
    /// client, tokens, and discovery, but keep a pending sign-in's verifier
    /// and state (upstream `authorizeMcp` invalidates `client`, `tokens`, and
    /// `discovery`, never the sign-in state).
    RefreshClient,
}

/// The flow's view of one server's credentials (upstream `McpOAuthProvider`):
/// a configured client wins over stored state, and everything is keyed by the
/// exact server URL.
pub(in crate::mcp) struct FlowProvider<'a> {
    pub(in crate::mcp) server_url: String,
    pub(in crate::mcp) redirect_url: String,
    pub(in crate::mcp) client_metadata: JsonValue,
    /// `Some` when the configuration selects Client ID Metadata Documents.
    pub(in crate::mcp) client_metadata_document: Option<McpClientRegistration>,
    pub(in crate::mcp) configured_client: Option<OAuthClientInformation>,
    pub(in crate::mcp) store: &'a McpOAuthServerStore,
}

impl FlowProvider<'_> {
    pub(in crate::mcp) async fn state(&self) -> OAuthResult<String> {
        if let Some(existing) = self
            .store
            .load()
            .await?
            .and_then(|state| state.oauth_state)
            .filter(|state| !state.is_empty())
        {
            return Ok(existing);
        }
        let state = random_state();
        let generated = state.clone();
        self.store
            .update(|stored| stored.oauth_state = Some(generated))
            .await?;
        Ok(state)
    }

    pub(in crate::mcp) async fn client_information(
        &self,
    ) -> OAuthResult<Option<OAuthClientInformation>> {
        if self.configured_client.is_some() {
            return Ok(self.configured_client.clone());
        }
        Ok(self
            .store
            .load()
            .await?
            .and_then(|state| state.client_information))
    }

    pub(in crate::mcp) async fn save_client_information(
        &self,
        information: &OAuthClientInformation,
    ) -> OAuthResult<()> {
        if self.configured_client.is_some() {
            return Ok(());
        }
        let information = information.clone();
        self.store
            .update(|state| state.client_information = Some(information))
            .await
    }

    pub(in crate::mcp) async fn tokens(&self) -> OAuthResult<Option<OAuthTokens>> {
        Ok(self.store.load().await?.and_then(|state| state.tokens))
    }

    pub(in crate::mcp) async fn save_tokens(&self, tokens: OAuthTokens) -> OAuthResult<()> {
        let expires_at = tokens
            .expires_in
            .map(|expires| now_ms().saturating_add(expires.saturating_mul(1000)));
        self.store
            .update(|state| {
                state.tokens = Some(tokens);
                state.tokens_expire_at = expires_at;
            })
            .await
    }

    pub(in crate::mcp) async fn save_code_verifier(&self, verifier: &str) -> OAuthResult<()> {
        let verifier = verifier.to_string();
        self.store
            .update(|state| state.code_verifier = Some(verifier))
            .await
    }

    pub(in crate::mcp) async fn code_verifier(&self) -> OAuthResult<String> {
        self.store
            .load()
            .await?
            .and_then(|state| state.code_verifier)
            .filter(|verifier| !verifier.is_empty())
            .ok_or_else(|| fatal("No OAuth PKCE code verifier is stored"))
    }

    pub(in crate::mcp) async fn invalidate_credentials(
        &self,
        kind: CredentialKind,
    ) -> OAuthResult<()> {
        self.store
            .update(|state| match kind {
                CredentialKind::All => {
                    state.client_information = None;
                    state.tokens = None;
                    state.tokens_expire_at = None;
                    state.code_verifier = None;
                    state.discovery = None;
                    state.oauth_state = None;
                }
                CredentialKind::Tokens => {
                    state.tokens = None;
                    state.tokens_expire_at = None;
                }
                CredentialKind::RefreshClient => {
                    state.client_information = None;
                    state.tokens = None;
                    state.tokens_expire_at = None;
                    state.discovery = None;
                }
            })
            .await
    }

    pub(in crate::mcp) async fn save_discovery_state(
        &self,
        discovery: OAuthDiscoveryState,
    ) -> OAuthResult<()> {
        self.store
            .update(|state| state.discovery = Some(discovery))
            .await
    }

    /// The Client ID Metadata Document to identify as (upstream
    /// `clientMetadataDocument`, oauth.ts:251).
    pub(in crate::mcp) fn client_metadata_document(
        &self,
        metadata: Option<&AuthorizationServerMetadata>,
    ) -> OAuthResult<Option<ClientMetadataDocument>> {
        if self.client_metadata_document != Some(McpClientRegistration::Cimd) {
            return Ok(None);
        }
        let metadata = metadata.ok_or_else(|| {
            fatal("The authorization server metadata is required for Client ID Metadata Documents")
        })?;
        if metadata.client_id_metadata_document_supported != Some(true)
            || !metadata
                .token_endpoint_auth_methods_supported
                .as_ref()
                .is_some_and(|methods| methods.iter().any(|method| method == "none"))
        {
            return Err(fatal(
                "The authorization server does not support Client ID Metadata Documents for public clients; remove oauth.clientRegistration \"cimd\"",
            ));
        }
        if metadata.authorization_response_iss_parameter_supported == Some(true) {
            return Ok(Some(ClientMetadataDocument {
                url: format!("{CLIENT_METADATA_BASE_URL}/client.json"),
                redirect_url: self.redirect_url.clone(),
            }));
        }
        let id = callback_id(&self.server_url);
        let mut redirect = reqwest::Url::parse(&self.redirect_url)
            .map_err(|error| fatal(format!("Invalid redirect URI: {error}")))?;
        redirect.set_path(&format!("{DEFAULT_CALLBACK_PATH}/{id}"));
        Ok(Some(ClientMetadataDocument {
            url: format!("{CLIENT_METADATA_BASE_URL}/{id}/client.json"),
            redirect_url: redirect.to_string(),
        }))
    }
}

pub(in crate::mcp) fn now_ms() -> i64 {
    pir_ai_types::util::now_ms() as i64
}

/// 32 random bytes hex-encoded (upstream `provider.state()`).
pub(in crate::mcp) fn random_state() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Options of one `run_flow` pass (upstream `OAuthFlowOptions`).
#[derive(Default)]
pub(in crate::mcp) struct FlowOptions<'a> {
    pub(in crate::mcp) authorization_code: Option<&'a str>,
    pub(in crate::mcp) iss: Option<&'a str>,
    pub(in crate::mcp) scope: Option<String>,
    pub(in crate::mcp) resource_metadata_url: Option<&'a str>,
    pub(in crate::mcp) authorization_server_metadata_url: Option<&'a str>,
    pub(in crate::mcp) skip_refresh: bool,
    /// Only refresh the stored tokens: return [`FlowResult::Redirect`]
    /// instead of registering a client or preparing an authorization
    /// request, so a pending sign-in's verifier and state stay usable
    /// (upstream `refreshOnly`).
    pub(in crate::mcp) refresh_only: bool,
}

/// What one flow pass used, for deciding what to invalidate after it failed
/// (upstream `FlowUse`).
#[derive(Default)]
pub(in crate::mcp) struct FlowUse {
    /// `client_id` of the stored client the flow used; `None` when none was
    /// stored.
    pub(in crate::mcp) stored_client_id: Option<String>,
}

/// The outcome of one flow pass (upstream `OAuthFlowResult`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::mcp) enum FlowResult {
    Authorized,
    Redirect,
}

/// The RFC 9207 `iss` check on an authorization response, as the upstream
/// flow performs it (`flow.ts:385-388`):
///
/// - an `iss` parameter is always checked; when no authorization server
///   metadata was discovered there is no issuer to compare with, so any
///   presented `iss` is a mismatch (`expected` reports `none`);
/// - a missing `iss` is only a mismatch when the server promised the
///   parameter (`authorization_response_iss_parameter_supported`).
///
/// Returns the upstream error text, or `None` when the code may be exchanged.
pub fn authorization_issuer_mismatch(
    metadata: Option<&AuthorizationServerMetadata>,
    iss: Option<&str>,
) -> Option<String> {
    let must_check = iss.is_some()
        || metadata.and_then(|metadata| metadata.authorization_response_iss_parameter_supported)
            == Some(true);
    if !must_check || iss == metadata.map(|metadata| metadata.issuer.as_str()) {
        return None;
    }
    let format = |issuer: Option<&str>| {
        issuer
            .map(|issuer| format!("{issuer:?}"))
            .unwrap_or_else(|| "none".to_string())
    };
    Some(format!(
        "OAuth issuer mismatch: expected {}, received {}",
        format(metadata.map(|metadata| metadata.issuer.as_str())),
        format(iss)
    ))
}

/// One authorization pass (upstream `runFlow`): discovery, client
/// registration or reuse, then either a code exchange, a refresh, or the
/// authorization redirect handed to `on_redirect`.
pub(in crate::mcp) async fn run_flow(
    provider: &FlowProvider<'_>,
    server_url: &reqwest::Url,
    options: &FlowOptions<'_>,
    use_: &mut FlowUse,
    on_redirect: &mut (dyn FnMut(String) + Send),
) -> OAuthResult<FlowResult> {
    let metadata_url = options
        .authorization_server_metadata_url
        .map(secure_endpoint)
        .transpose()?;
    // With a configured metadata URL, discovery is not cached (upstream
    // flow.ts:322).
    let cached = if metadata_url.is_some() {
        None
    } else {
        provider
            .store
            .load()
            .await?
            .and_then(|state| state.discovery)
    };
    let discovered = match cached.filter(|cached| !cached.authorization_server_url.is_empty()) {
        Some(cached) => {
            let authorization_server_url = secure_discovered_endpoint(
                &cached.authorization_server_url,
                "authorization server URL",
            )?;
            let metadata = match cached.authorization_server_metadata {
                Some(metadata) => {
                    validate_discovered_metadata(&metadata)?;
                    Some(metadata)
                }
                None => {
                    discover_authorization_server_metadata(&authorization_server_url, false).await?
                }
            };
            OAuthServerInfo {
                authorization_server_url,
                authorization_server_metadata: metadata,
                resource_metadata: cached.resource_metadata,
            }
        }
        None => {
            discover_oauth_server_info(
                server_url,
                options.resource_metadata_url,
                metadata_url.as_ref().map(reqwest::Url::as_str),
            )
            .await?
        }
    };
    if metadata_url.is_none() {
        provider
            .save_discovery_state(OAuthDiscoveryState {
                authorization_server_url: discovered.authorization_server_url.to_string(),
                authorization_server_metadata: discovered.authorization_server_metadata.clone(),
                resource_metadata: discovered.resource_metadata.clone(),
                resource_metadata_url: options.resource_metadata_url.map(str::to_owned),
            })
            .await?;
    }
    let metadata = discovered.authorization_server_metadata.as_ref();
    let resource = select_resource(server_url, discovered.resource_metadata.as_ref())?;
    // `||`, not `??`: an empty scope falls through to the next source
    // (upstream flow.ts:352).
    let scope = options
        .scope
        .clone()
        .filter(|scope| !scope.is_empty())
        .or_else(|| {
            discovered
                .resource_metadata
                .as_ref()
                .and_then(|metadata| metadata.scopes_supported.as_ref())
                .filter(|scopes| !scopes.is_empty())
                .map(|scopes| scopes.join(" "))
        })
        .or_else(|| {
            provider
                .client_metadata
                .get("scope")
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        });
    let stored_client = provider.client_information().await?;
    use_.stored_client_id = stored_client
        .as_ref()
        .map(|information| information.client_id.clone());
    let client_document = if stored_client.is_none() {
        provider.client_metadata_document(metadata)?
    } else {
        None
    };
    if let Some(document) = &client_document {
        let url = reqwest::Url::parse(&document.url)
            .map_err(|error| fatal(format!("Invalid OAuth client metadata URL: {error}")))?;
        if url.scheme() != "https" || url.path() == "/" {
            return Err(fatal("Invalid OAuth client metadata URL"));
        }
    }
    let mut client = stored_client.or_else(|| {
        client_document
            .as_ref()
            .map(|document| OAuthClientInformation {
                client_id: document.url.clone(),
                ..OAuthClientInformation::default()
            })
    });
    if client.is_none() {
        // A refresh must not register a client: that would replace the one a
        // sign-in in progress is waiting for (upstream flow.ts:395-396).
        if options.refresh_only {
            return Ok(FlowResult::Redirect);
        }
        if options.authorization_code.is_some() {
            return Err(fatal(
                "OAuth client information is missing during code exchange",
            ));
        }
        let registered = register_client(
            &discovered.authorization_server_url,
            metadata,
            &provider.client_metadata,
            scope.as_deref(),
        )
        .await?;
        provider.save_client_information(&registered).await?;
        client = Some(registered);
    }
    let Some(client) = client else {
        return Err(fatal("OAuth client information is missing"));
    };
    // The document's redirect URI may differ from the provider's (upstream
    // flow.ts:374).
    let redirect_url = client_document
        .as_ref()
        .map(|document| document.redirect_url.clone())
        .unwrap_or_else(|| provider.redirect_url.clone());
    let token_options = TokenRequestOptions {
        metadata,
        client_information: &client,
        resource: resource.as_deref(),
    };
    if let Some(code) = options.authorization_code {
        // RFC 9207: never send a code from another authorization server to
        // this one. Without metadata there is no issuer to compare with, so
        // any `iss` is rejected instead of skipping the check (upstream
        // flow.ts:385-388).
        if let Some(mismatch) = authorization_issuer_mismatch(metadata, options.iss) {
            return Err(fatal(mismatch));
        }
        let tokens = exchange_authorization_code(
            &discovered.authorization_server_url,
            &token_options,
            code,
            &provider.code_verifier().await?,
            &redirect_url,
        )
        .await?;
        provider
            .save_tokens(with_scope(tokens, scope.as_deref()))
            .await?;
        return Ok(FlowResult::Authorized);
    }
    let existing = if options.skip_refresh {
        None
    } else {
        provider.tokens().await?
    };
    if let Some(existing) = existing.filter(|tokens| tokens.refresh_token.is_some()) {
        let refresh_token = existing.refresh_token.clone().unwrap_or_default();
        match refresh_authorization(
            &discovered.authorization_server_url,
            &token_options,
            &refresh_token,
        )
        .await
        {
            Ok(tokens) => {
                // A refresh without `scope` keeps the granted scope (RFC 6749
                // §6; upstream flow.ts:407).
                let tokens = with_scope(tokens, existing.scope.as_deref());
                provider.save_tokens(tokens).await?;
                return Ok(FlowResult::Authorized);
            }
            Err(error) => match error {
                McpOAuthError::InsecureEndpoint(_) => return Err(error),
                McpOAuthError::OAuth { ref code, .. } if code != "server_error" => {
                    return Err(error)
                }
                // Everything else falls through to the browser flow
                // (upstream flow.ts:410-413).
                _ => {}
            },
        }
    }
    // A refresh that cannot use the stored tokens reports that a sign-in is
    // needed instead of preparing a new authorization request, which would
    // replace the pending verifier and state (upstream flow.ts:453).
    if options.refresh_only {
        return Ok(FlowResult::Redirect);
    }
    let state = provider.state().await?;
    let authorization = start_authorization(
        &discovered.authorization_server_url,
        metadata,
        &client,
        &redirect_url,
        scope.as_deref(),
        Some(&state),
        resource.as_deref(),
    )?;
    provider
        .save_code_verifier(&authorization.code_verifier)
        .await?;
    on_redirect(authorization.authorization_url.to_string());
    Ok(FlowResult::Redirect)
}

/// Run the flow, retrying once after clearing credentials the server rejected
/// (upstream `authorizeMcp`).
pub(in crate::mcp) async fn authorize_mcp(
    provider: &FlowProvider<'_>,
    server_url: &reqwest::Url,
    options: &FlowOptions<'_>,
    on_redirect: &mut (dyn FnMut(String) + Send),
) -> OAuthResult<FlowResult> {
    let mut use_ = FlowUse::default();
    match run_flow(provider, server_url, options, &mut use_, on_redirect).await {
        Ok(result) => Ok(result),
        Err(McpOAuthError::OAuth { ref code, .. })
            if code == "invalid_client" || code == "unauthorized_client" =>
        {
            // A refresh keeps a pending sign-in's state and verifier. A
            // client stored meanwhile (by a sign-in that completed) is not
            // the one the server rejected, so it stays
            // (upstream flow.ts:474-483).
            if options.refresh_only {
                let current = provider.client_information().await?;
                let current_id = current
                    .as_ref()
                    .map(|information| information.client_id.as_str());
                if current_id == use_.stored_client_id.as_deref() {
                    provider
                        .invalidate_credentials(CredentialKind::RefreshClient)
                        .await?;
                }
            } else {
                provider.invalidate_credentials(CredentialKind::All).await?;
            }
            let mut retry_use = FlowUse::default();
            run_flow(provider, server_url, options, &mut retry_use, on_redirect).await
        }
        Err(McpOAuthError::OAuth { ref code, .. }) if code == "invalid_grant" => {
            provider
                .invalidate_credentials(CredentialKind::Tokens)
                .await?;
            let mut retry_use = FlowUse::default();
            run_flow(provider, server_url, options, &mut retry_use, on_redirect).await
        }
        Err(error) => Err(error),
    }
}
