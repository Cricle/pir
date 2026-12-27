use super::*;

// ---------------------------------------------------------------------------
// Connection helpers (upstream extensions/mcp/oauth.ts:300-374)
// ---------------------------------------------------------------------------

/// The server URL when the server authenticates with OAuth (upstream
/// `usesOAuth`, runtime.ts:83): HTTP servers without an `Authorization`
/// header and without an explicit `auth`.
pub fn oauth_server_url(config: &McpServerConfig) -> Option<&str> {
    let McpServerConfig::Http(http) = config else {
        return None;
    };
    if http.auth.is_some() {
        return None;
    }
    let has_authorization = http
        .headers
        .iter()
        .flatten()
        .any(|(name, _)| name.eq_ignore_ascii_case("authorization"));
    if has_authorization {
        return None;
    }
    Some(http.url.as_str())
}

/// Whether a failure means the server wants OAuth sign-in (upstream
/// `needsAuthorization`/`needsSignIn`): a 401, or a 403 whose challenge asks
/// for more scope (`insufficient_scope`).
pub fn is_authorization_required(error: &McpError) -> bool {
    match error {
        McpError::Http { status: 401, .. } => true,
        McpError::Http {
            status: 403, body, ..
        } => body.to_lowercase().contains("insufficient scope"),
        McpError::Transport(message) => {
            let lowered = message.to_lowercase();
            lowered.contains("authorization required") || lowered.contains("insufficient scope")
        }
        _ => false,
    }
}

/// Whether a failure is a bearer-token challenge (a 401, either as a typed
/// status or rmcp's `AuthRequired` transport error). A 403
/// `insufficient_scope` is an OAuth step-up case, not a stale token, so it is
/// not included: `auth: { provider }` servers must not start an OAuth flow.
pub fn is_unauthorized(error: &McpError) -> bool {
    match error {
        McpError::Http { status: 401, .. } => true,
        McpError::Transport(message) => message.to_lowercase().contains("authorization required"),
        _ => false,
    }
}

/// The message shown when a server needs a sign-in (upstream
/// `signInRequiredMessage`, runtime.ts:77-80).
///
/// Upstream reads the remedy off the server entry's config: a server whose
/// config delegates its token to a pi provider (`auth: { provider }`) is
/// signed in through `/login <provider>`, every other server through the
/// in-session `/mcp` command. Both are slash commands because the readers are
/// the model and the in-session user; the CLI's own hint (`pir mcp add`'s
/// `If it requires sign-in: pir mcp login <name>`) is the only place that keeps
/// naming the CLI, since `/mcp` does not exist outside a session.
///
/// A caller that holds the entry's config should use this function; the
/// name-only [`sign_in_required_message`] is the `/mcp` arm.
pub fn sign_in_required_message_for(config: &McpServerConfig, server: &str) -> String {
    match auth_provider(config) {
        Some(provider) => sign_in_required_message_provider(server, provider),
        None => sign_in_required_message(server),
    }
}

/// [`sign_in_required_message_for`] for the `auth: { provider }` arm: the
/// remedy is the provider's own login command (upstream runtime.ts:78-79).
pub fn sign_in_required_message_provider(server: &str, provider: &str) -> String {
    format!("MCP server \"{server}\" requires sign-in. Run /login {provider} to sign in.")
}

/// The pi provider a server's config names for its token (`auth.provider`),
/// or `None` when it has none (upstream `"url" in entry.config ?
/// entry.config.auth?.provider : undefined`, runtime.ts:78).
pub fn auth_provider(config: &McpServerConfig) -> Option<&str> {
    match config {
        McpServerConfig::Http(http) => http.auth.as_ref().map(|auth| auth.provider.as_str()),
        McpServerConfig::Stdio(_) => None,
    }
}

/// Whether a 401 on this server asks the user to sign in, rather than being a
/// plain authorization failure: an OAuth server (whose token the transport
/// refreshes) or one that delegates to a pi provider token (upstream
/// `needsSignIn`'s `authProvider !== undefined`).
pub fn has_sign_in_remedy(config: &McpServerConfig) -> bool {
    oauth_server_url(config).is_some() || auth_provider(config).is_some()
}

/// [`sign_in_required_message_for`] for a call site that has only the server
/// name. Every such site is the OAuth path — [`oauth_server_url`] returns
/// `None` when the config sets `auth` — so the `/mcp` wording is the right one
/// there.
pub fn sign_in_required_message(server: &str) -> String {
    format!("MCP server \"{server}\" requires sign-in. Run /mcp to sign in.")
}

/// The flow provider for one server and its settings.
pub(in crate::mcp) fn flow_provider<'a>(
    store: &'a McpOAuthServerStore,
    settings: &McpOAuthSettings,
    server_url: &str,
    redirect_url: &str,
) -> OAuthResult<FlowProvider<'a>> {
    let client_metadata = serde_json::json!({
        "redirect_uris": [redirect_url],
        "token_endpoint_auth_method": if settings.client_secret.is_some() { "client_secret_post" } else { "none" },
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "client_name": settings.client_name.clone().unwrap_or_else(|| "pir".to_string()),
    });
    // A pre-registered client id skips registration (an empty one counts as
    // absent, like upstream's truthiness check).
    let configured_client = settings
        .client_id
        .as_deref()
        .filter(|client_id| !client_id.is_empty())
        .map(|client_id| OAuthClientInformation {
            client_id: client_id.to_string(),
            client_secret: settings.client_secret.clone(),
            ..OAuthClientInformation::default()
        });
    Ok(FlowProvider {
        server_url: server_url.to_string(),
        redirect_url: redirect_url.to_string(),
        client_metadata,
        client_metadata_document: settings.client_registration,
        configured_client,
        store,
    })
}

/// Resolve the access token to send with a connection (upstream
/// `createMcpAuthProvider().token`, oauth.ts:353): the stored token,
/// refreshed when it is about to expire and a refresh token exists. Failures
/// fall through to the old token — a 401 then decides what happens.
pub async fn resolve_access_token(
    store: &McpOAuthServerStore,
    settings: &McpOAuthSettings,
    server_url: &str,
) -> Option<String> {
    let state = store.load().await.ok().flatten()?;
    let tokens = state.tokens.as_ref()?;
    let expired = state
        .tokens_expire_at
        .map(|expires_at| expires_at - REFRESH_SKEW_MS <= now_ms())
        .unwrap_or(false);
    if !expired || tokens.refresh_token.is_none() {
        return Some(tokens.access_token.clone());
    }
    match refresh_access_token(store, settings, server_url, Some(&tokens.access_token)).await {
        Ok(token) => Some(token),
        Err(_) => Some(tokens.access_token.clone()),
    }
}

/// Refresh the stored tokens (upstream `createMcpAuthProvider().refresh`):
/// single-flight per server via the refresh lock, skipped when another
/// refresh or sign-in already replaced `stale_token`, and a fresh sign-in is
/// reported as [`McpOAuthError::AuthorizationRequired`].
pub async fn refresh_access_token(
    store: &McpOAuthServerStore,
    settings: &McpOAuthSettings,
    server_url: &str,
    stale_token: Option<&str>,
) -> OAuthResult<String> {
    let server_url = reqwest::Url::parse(server_url)
        .map_err(|error| fatal(format!("invalid MCP server URL \"{server_url}\": {error}")))?;
    let stale_token = stale_token.map(str::to_owned);
    store
        .with_refresh_lock(async {
            let state = store.load().await?;
            if let Some(current) = state.as_ref().and_then(|state| state.tokens.as_ref()) {
                // Tokens that changed meanwhile (another process refreshed
                // them, or the user signed in) are used without refreshing.
                if stale_token.is_some()
                    && Some(current.access_token.as_str()) != stale_token.as_deref()
                {
                    return Ok(current.access_token.clone());
                }
            }
            if state
                .as_ref()
                .and_then(|state| state.tokens.as_ref())
                .and_then(|tokens| tokens.refresh_token.as_ref())
                .is_none()
            {
                return Err(McpOAuthError::AuthorizationRequired);
            }
            let callback = settings.callback_settings()?;
            let redirect_url = refresh_redirect_url(store, &callback).await;
            let provider = flow_provider(store, settings, server_url.as_str(), &redirect_url)?;
            let options = FlowOptions {
                refresh_only: true,
                ..FlowOptions::default()
            };
            match authorize_mcp(&provider, &server_url, &options, &mut |_| {}).await? {
                FlowResult::Authorized => store
                    .load()
                    .await?
                    .and_then(|state| state.tokens)
                    .map(|tokens| tokens.access_token)
                    .filter(|token| !token.is_empty())
                    .ok_or_else(|| fatal("OAuth refresh stored no access token")),
                FlowResult::Redirect => Err(McpOAuthError::AuthorizationRequired),
            }
        })
        .await
}

/// The redirect URI a refresh uses when none is stored (upstream oauth.ts:330):
/// the configured URI, else the first registered one, else the default.
pub(in crate::mcp) async fn refresh_redirect_url(
    store: &McpOAuthServerStore,
    callback: &CallbackSettings,
) -> String {
    if let Some(fixed) = &callback.fixed_redirect_url {
        return fixed.clone();
    }
    let registered = store
        .load()
        .await
        .ok()
        .flatten()
        .and_then(|state| state.client_information)
        .and_then(|information| information.redirect_uris().into_iter().next());
    registered.unwrap_or_else(|| FALLBACK_REDIRECT_URL.to_string())
}

// ---------------------------------------------------------------------------
// Sign-in (upstream `signInMcpServer`, oauth.ts:473)
// ---------------------------------------------------------------------------

/// A validated authorization response.
#[derive(Debug, Clone)]
pub(in crate::mcp) struct AuthorizationResponse {
    pub(in crate::mcp) code: String,
    pub(in crate::mcp) iss: Option<String>,
}

/// A pasted redirect URL as an authorization response (upstream
/// `responseFromRedirectUrl`, oauth.ts:396).
pub(in crate::mcp) fn response_from_redirect_url(
    input: &str,
    state: &str,
    redirect_url: &reqwest::Url,
) -> OAuthResult<AuthorizationResponse> {
    let url = reqwest::Url::parse(input.trim())
        .map_err(|_| fatal("Expected the full redirect URL from the browser address bar"))?;
    // A server-specific redirect URI tells authorization servers apart, so it
    // must match exactly.
    if url.origin() != redirect_url.origin() || url.path() != redirect_url.path() {
        return Err(fatal(
            "The redirect URL does not match this sign-in's redirect URI",
        ));
    }
    let parameters: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let parameter = |name: &str| {
        parameters
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    if let Some(error) = parameter("error") {
        return Err(fatal(
            parameter("error_description").unwrap_or(error).to_string(),
        ));
    }
    if parameter("state") != Some(state) {
        return Err(fatal("The redirect URL belongs to a different sign-in"));
    }
    let Some(code) = parameter("code").filter(|code| !code.is_empty()) else {
        return Err(fatal(
            "The redirect URL does not contain an authorization code",
        ));
    };
    Ok(AuthorizationResponse {
        code: code.to_string(),
        iss: parameter("iss").map(str::to_owned),
    })
}

/// Listen on `port`, or on a free port when it is taken and not required
/// (upstream `listenForCallback`, oauth.ts:444).
pub(in crate::mcp) async fn listen_for_callback(
    settings: &CallbackSettings,
    path: &str,
    state: &str,
    port: Option<u16>,
    required: bool,
) -> OAuthResult<OAuthCallbackServer> {
    let start = |port: u16| {
        OAuthCallbackServer::start(
            "MCP server",
            &settings.host,
            port,
            path,
            Some(&settings.redirect_host),
            Some(state),
        )
    };
    match start(port.unwrap_or(0)).await {
        Ok(server) => Ok(server),
        Err(error) => {
            if required || port.is_none() {
                return Err(fatal(format!(
                    "could not start the OAuth callback server: {error}"
                )));
            }
            start(0).await.map_err(|error| {
                fatal(format!(
                    "could not start the OAuth callback server: {error}"
                ))
            })
        }
    }
}

/// Wait for the browser callback or a pasted redirect URL, whichever comes
/// first, bounded by the sign-in deadline (upstream
/// `waitForAuthorizationResponse`, oauth.ts:419).
pub(in crate::mcp) async fn wait_for_authorization_response(
    callback: &OAuthCallbackServer,
    state: &str,
    redirect_url: &reqwest::Url,
    prompt: &dyn McpSignInPrompt,
    deadline: Instant,
) -> OAuthResult<AuthorizationResponse> {
    let wait = async {
        tokio::select! {
            waited = callback.wait(None) => match waited {
                Ok(CallbackWait::Completed(pairs)) => {
                    let code = query_param(&pairs, "code")
                        .filter(|code| !code.is_empty())
                        .ok_or_else(|| fatal("OAuth callback did not include an authorization code"))?;
                    Ok(AuthorizationResponse {
                        code: code.to_string(),
                        iss: query_param(&pairs, "iss").map(str::to_owned),
                    })
                }
                Ok(CallbackWait::Cancelled) => Err(McpOAuthError::Cancelled),
                Err(error) => Err(fatal(error.to_string())),
            },
            pasted = prompt.prompt_for_redirect_url() => match pasted {
                Some(input) if !input.trim().is_empty() => {
                    // Manual URL entry wins over the loopback listener. Stop
                    // accepting callbacks before exchanging the pasted code so
                    // a late browser request cannot race this flow.
                    callback.cancel();
                    response_from_redirect_url(&input, state, redirect_url)
                }
                _ => Err(McpOAuthError::Cancelled),
            }
        }
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    match tokio::time::timeout(remaining, wait).await {
        Ok(result) => result,
        Err(_) => Err(McpOAuthError::Cancelled),
    }
}

/// Sign in to an MCP server (upstream `signInMcpServer`, oauth.ts:473): reuse
/// the stored refresh token when possible, otherwise run the browser
/// authorization code flow against a loopback callback. Tokens are saved to
/// `store`.
pub async fn sign_in(
    store: &McpOAuthServerStore,
    settings: &McpOAuthSettings,
    server_url: &str,
    challenge: Option<&OAuthChallenge>,
    prompt: &dyn McpSignInPrompt,
    timeout: Duration,
) -> OAuthResult<()> {
    let server_url = reqwest::Url::parse(server_url)
        .map_err(|error| fatal(format!("invalid MCP server URL \"{server_url}\": {error}")))?;
    // Serialize the interactive flow per MCP server. The callback state and
    // the stored client/token snapshot are both server-wide, so concurrent
    // sign-ins would otherwise overwrite each other's state or save an older
    // snapshot over a newer refresh result.
    let _sign_in_lock = acquire_lock(
        &sign_in_lock_path(store),
        timeout,
        timeout.saturating_add(Duration::from_secs(60)),
    )
    .await?;
    let deadline = Instant::now() + timeout;
    let step_up =
        challenge.and_then(|challenge| challenge.error.as_deref()) == Some("insufficient_scope");
    let callback = settings.callback_settings()?;
    let cimd = settings.client_registration == Some(McpClientRegistration::Cimd);
    // A sign-in first tries the stored refresh token with the stored client,
    // even when the callback redirect URI changed: a refresh keeps the grant
    // without dropping the client or opening the browser (upstream
    // `startMcpSignIn` -> `refreshBeforeSignIn`). A step-up needs the browser
    // flow, and `cimd` replaces a registered client, so both skip this.
    if !step_up {
        let snapshot = store.load().await?;
        let has_refresh_token = snapshot
            .as_ref()
            .and_then(|state| state.tokens.as_ref())
            .and_then(|tokens| tokens.refresh_token.as_ref())
            .is_some();
        let cimd_replaces_registered = cimd
            && snapshot
                .as_ref()
                .is_some_and(|state| state.client_information.is_some())
            && settings.client_id.as_deref().is_none_or(str::is_empty);
        if has_refresh_token && !cimd_replaces_registered {
            match refresh_access_token(store, settings, server_url.as_str(), None).await {
                Ok(_) => return Ok(()),
                // No usable grant, or another process is refreshing: sign in.
                Err(McpOAuthError::AuthorizationRequired | McpOAuthError::RefreshLockBusy) => {}
                Err(error) => return Err(error),
            }
        }
    }
    // The refresh attempt may have invalidated credentials; the browser step
    // must see the current state (upstream reloads in `startBrowserStep`).
    let stored = store.load().await?;
    // Reuse the port of the registered redirect URI so the registered client
    // stays valid (upstream oauth.ts:487).
    let registered_redirect = stored
        .as_ref()
        .and_then(|state| state.client_information.as_ref())
        .and_then(|information| information.redirect_uris().into_iter().next());
    let preferred_port = callback.port.or_else(|| {
        registered_redirect
            .as_deref()
            .and_then(|url| reqwest::Url::parse(url).ok())
            .and_then(|url| url.port())
    });
    // A server-specific Client ID Metadata Document needs a server-specific
    // callback path on the loopback server (upstream `extraPaths`, oauth.ts:494);
    // with `iss` support the shared document and the default path are used.
    let path = if cimd {
        let iss_supported = discover_oauth_server_info(
            &server_url,
            challenge.and_then(|challenge| challenge.resource_metadata_url.as_deref()),
            None,
        )
        .await
        .ok()
        .and_then(|info| info.authorization_server_metadata)
        .and_then(|metadata| metadata.authorization_response_iss_parameter_supported)
        .unwrap_or(false);
        if iss_supported {
            callback.path.clone()
        } else {
            format!(
                "{DEFAULT_CALLBACK_PATH}/{}",
                callback_id(server_url.as_str())
            )
        }
    } else {
        callback.path.clone()
    };
    // Every sign-in gets a fresh `state` parameter (upstream oauth.ts:503),
    // enforced by the loopback callback server.
    let state = random_state();
    let state_for_store = state.clone();
    store
        .update(|stored| stored.oauth_state = Some(state_for_store))
        .await?;
    let callback_server = listen_for_callback(
        &callback,
        &path,
        &state,
        preferred_port,
        callback.port.is_some(),
    )
    .await?;
    let redirect_url = callback
        .fixed_redirect_url
        .clone()
        .unwrap_or_else(|| callback_server.redirect_uri().to_string());
    let flow = async {
        if let Some(existing) = &stored {
            let mut next = existing.clone();
            // Keep the fresh `state` persisted above (every sign-in gets a
            // fresh one; upstream oauth.ts:503).
            next.oauth_state = Some(state.clone());
            // A registered client cannot use another redirect URI, and its
            // tokens belong to it. A Client ID Metadata Document is not
            // stored, so with one, a stored client was registered before and
            // is replaced (upstream oauth.ts:506-513).
            let keep_client = settings
                .client_id
                .as_deref()
                .is_some_and(|client_id| !client_id.is_empty())
                || if cimd {
                    existing.client_information.is_none()
                } else {
                    existing
                        .client_information
                        .as_ref()
                        .is_some_and(|information| {
                            information
                                .redirect_uris()
                                .iter()
                                .any(|url| url == &redirect_url)
                        })
                };
            if !keep_client {
                next.client_information = None;
                next.tokens = None;
                next.tokens_expire_at = None;
            }
            store.save(&next).await?;
        }
        let provider = flow_provider(store, settings, server_url.as_str(), &redirect_url)?;
        // A server asking for more scope gets it on top of the configured
        // scope and, since the challenge may list only the missing scopes, on
        // top of the scope granted so far (upstream oauth.ts:527-532).
        let challenged = if step_up {
            step_up_scope(
                stored
                    .as_ref()
                    .and_then(|state| state.tokens.as_ref())
                    .and_then(|tokens| tokens.scope.as_deref()),
                challenge.and_then(|challenge| challenge.scope.as_deref()),
            )
        } else {
            challenge.and_then(|challenge| challenge.scope.clone())
        };
        let flow_options = FlowOptions {
            scope: merge_scopes(settings.scope.as_deref(), challenged.as_deref()),
            resource_metadata_url: challenge
                .and_then(|challenge| challenge.resource_metadata_url.as_deref()),
            // The pre-refresh above already ran (or was skipped for a
            // step-up), so the browser step never refreshes again
            // (upstream `startBrowserStep` passes `skipRefresh: true`).
            skip_refresh: true,
            ..FlowOptions::default()
        };
        let mut authorization_url: Option<String> = None;
        let mut record_redirect = |url: String| authorization_url = Some(url);
        if authorize_mcp(&provider, &server_url, &flow_options, &mut record_redirect).await?
            == FlowResult::Authorized
        {
            return Ok(());
        }
        let Some(authorization_url) = authorization_url else {
            return Err(fatal("OAuth flow did not produce an authorization URL"));
        };
        // The flow picks the redirect URI, which may be specific to the MCP
        // server (upstream oauth.ts:541).
        let authorization_redirect_url = reqwest::Url::parse(&authorization_url)
            .ok()
            .and_then(|url| {
                url.query_pairs()
                    .find(|(key, _)| key == "redirect_uri")
                    .map(|(_, value)| value.into_owned())
            })
            .and_then(|value| reqwest::Url::parse(&value).ok())
            .unwrap_or_else(|| server_url.clone());
        prompt.show_authorization_url(&authorization_url);
        let response = wait_for_authorization_response(
            &callback_server,
            &state,
            &authorization_redirect_url,
            prompt,
            deadline,
        )
        .await?;
        let code_options = FlowOptions {
            authorization_code: Some(&response.code),
            iss: response.iss.as_deref(),
            ..flow_options
        };
        match authorize_mcp(&provider, &server_url, &code_options, &mut |_| {}).await? {
            FlowResult::Authorized => Ok(()),
            FlowResult::Redirect => Err(fatal("OAuth flow did not complete the sign-in")),
        }
    };
    // The deadline bounds the WHOLE sign-in, not just the browser wait
    // (upstream `signInMcpServer`'s `AbortSignal.timeout`): dropping the
    // flow future cancels an in-flight authorization-server request, so a
    // timed-out sign-in sends nothing afterwards.
    let result: OAuthResult<()> =
        match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), flow).await {
            Ok(result) => result,
            Err(_) => Err(McpOAuthError::Cancelled),
        };
    // Answer the browser page with the real sign-in outcome (upstream sends
    // the page only after the code exchange settles): success renders 200, a
    // failure renders 502 carrying the error.
    callback_server.confirm_page(result.as_ref().err().map(|error| error.to_string()));
    callback_server.close();
    result
}

/// Scopes of both lists, each once (upstream `mergeScopes`, oauth.ts:109).
pub(in crate::mcp) fn merge_scopes(first: Option<&str>, second: Option<&str>) -> Option<String> {
    let mut scopes: Vec<&str> = Vec::new();
    for scope in [first, second].into_iter().flatten() {
        for item in scope.split_whitespace().filter(|item| !item.is_empty()) {
            if !scopes.contains(&item) {
                scopes.push(item);
            }
        }
    }
    if scopes.is_empty() {
        None
    } else {
        Some(scopes.join(" "))
    }
}
