use super::*;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// MCP OAuth failures.
#[derive(Debug, thiserror::Error)]
pub enum McpOAuthError {
    /// An OAuth protocol error response (`error` of a token or registration
    /// answer; upstream `OAuthError` in `packages/mcp/src/oauth/errors.ts`).
    #[error("OAuth error {code}: {message}")]
    OAuth {
        /// The OAuth error code (e.g. `invalid_grant`).
        code: String,
        /// Human-readable detail.
        message: String,
    },
    /// Anything else that failed (discovery, HTTP status, parse, storage).
    #[error("{0}")]
    Fatal(String),
    /// Refusing to send credentials to a non-HTTPS endpoint (upstream
    /// `OAuthInsecureEndpointError`).
    #[error("Refusing to send OAuth credentials to non-HTTPS endpoint {0}")]
    InsecureEndpoint(String),
    /// The stored grant cannot be used; the user must sign in (upstream
    /// `McpOAuthAuthorizationRequiredError`).
    #[error("MCP OAuth authorization requires user interaction")]
    AuthorizationRequired,
    /// Another process held the refresh lock for the whole wait (upstream
    /// `McpRefreshLockBusyError`). A sign-in falls back to the browser step;
    /// a connection refresh reports the failure as before.
    #[error("MCP OAuth refresh lock is busy")]
    RefreshLockBusy,
    /// The sign-in was aborted or not completed in time (upstream
    /// `McpSignInCancelledError`).
    #[error("sign-in cancelled")]
    Cancelled,
}

/// Result alias for the OAuth surface.
pub type OAuthResult<T> = Result<T, McpOAuthError>;

pub(in crate::mcp) fn fatal(message: impl Into<String>) -> McpOAuthError {
    McpOAuthError::Fatal(message.into())
}

// ---------------------------------------------------------------------------
// Wire types (upstream packages/mcp/src/oauth/types.ts)
// ---------------------------------------------------------------------------

/// The OAuth protected resource metadata document (RFC 9728; upstream
/// `OAuthProtectedResourceMetadata`, types.ts:9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OAuthProtectedResourceMetadata {
    #[serde(default)]
    pub resource: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_servers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes_supported: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, JsonValue>,
}

/// The authorization server metadata document (RFC 8414; upstream
/// `AuthorizationServerMetadata`, types.ts:16).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AuthorizationServerMetadata {
    #[serde(default)]
    pub issuer: String,
    #[serde(default)]
    pub authorization_endpoint: String,
    #[serde(default)]
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes_supported: Option<Vec<String>>,
    #[serde(default)]
    pub response_types_supported: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_types_supported: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint_auth_methods_supported: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_challenge_methods_supported: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id_metadata_document_supported: Option<bool>,
    /// Whether authorization responses carry an `iss` parameter (RFC 9207).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_response_iss_parameter_supported: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, JsonValue>,
}

/// The token endpoint response (upstream `OAuthTokens`, types.ts:32). Field
/// names stay snake_case: they are the protocol's wire shape.
#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OAuthTokens {
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub token_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
}

/// Redacting `Debug`: the three token fields are credentials.
impl std::fmt::Debug for OAuthTokens {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OAuthTokens")
            .field("access_token", &redacted_str(&self.access_token))
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field("scope", &self.scope)
            .field("refresh_token", &redacted(&self.refresh_token))
            .field("id_token", &redacted(&self.id_token))
            .finish()
    }
}

/// Dynamic client registration result (upstream `OAuthClientInformationFull`,
/// types.ts:65): the client identity plus all metadata fields the server
/// echoed, preserved verbatim.
#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OAuthClientInformation {
    #[serde(default)]
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id_issued_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_expires_at: Option<i64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, JsonValue>,
}

/// Redacting `Debug`: `client_secret` is a credential, and the flattened
/// `extra` map is server-echoed metadata that can carry more.
impl std::fmt::Debug for OAuthClientInformation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OAuthClientInformation")
            .field("client_id", &self.client_id)
            .field("client_secret", &redacted(&self.client_secret))
            .field("client_id_issued_at", &self.client_id_issued_at)
            .field("client_secret_expires_at", &self.client_secret_expires_at)
            .field("extra_keys", &self.extra.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl OAuthClientInformation {
    /// The hinted token endpoint auth method (upstream
    /// `selectClientAuthMethod`'s `"token_endpoint_auth_method" in information`).
    pub fn token_endpoint_auth_method(&self) -> Option<&str> {
        self.extra
            .get("token_endpoint_auth_method")
            .and_then(JsonValue::as_str)
    }

    /// The registered redirect URIs (`redirect_uris`, default empty).
    pub fn redirect_uris(&self) -> Vec<String> {
        self.extra
            .get("redirect_uris")
            .and_then(JsonValue::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// The cached discovery result (upstream `OAuthDiscoveryState`, types.ts:75).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct OAuthDiscoveryState {
    pub authorization_server_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization_server_metadata: Option<AuthorizationServerMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_metadata: Option<OAuthProtectedResourceMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_metadata_url: Option<String>,
}

/// Per-server OAuth state stored in `mcp-auth.json` (upstream `McpOAuthState`,
/// extensions/mcp/oauth.ts:58 `McpOAuthState` in provider.ts:10).
#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct McpOAuthState {
    pub server_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_information: Option<OAuthClientInformation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<OAuthTokens>,
    /// When the access token expires, epoch ms (upstream `tokensExpireAt`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_expire_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_verifier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovery: Option<OAuthDiscoveryState>,
}

/// Redacting `Debug`: the nested tokens/client information redact themselves,
/// and the PKCE verifier plus the OAuth state nonce are single-use secrets.
impl std::fmt::Debug for McpOAuthState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpOAuthState")
            .field("server_url", &self.server_url)
            .field("client_information", &self.client_information)
            .field("tokens", &self.tokens)
            .field("tokens_expire_at", &self.tokens_expire_at)
            .field("code_verifier", &redacted(&self.code_verifier))
            .field("oauth_state", &redacted(&self.oauth_state))
            .field("discovery", &self.discovery)
            .finish()
    }
}

/// A `WWW-Authenticate: Bearer` challenge (upstream `OAuthChallenge`,
/// types.ts:88).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OAuthChallenge {
    /// `resource_metadata` URL when it parses.
    pub resource_metadata_url: Option<String>,
    pub scope: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}
