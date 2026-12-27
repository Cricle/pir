use super::*;

// ---------------------------------------------------------------------------
// Value parsing (upstream types.ts:95-209)
// ---------------------------------------------------------------------------

/// `null` and `""` count as absent: servers send them for fields they have no
/// value for (upstream `absent`, types.ts:111).
pub(in crate::mcp) fn absent(value: Option<&JsonValue>) -> bool {
    match value {
        None | Some(JsonValue::Null) => true,
        Some(JsonValue::String(text)) => text.is_empty(),
        _ => false,
    }
}

pub(in crate::mcp) fn json_object<'a>(
    value: &'a JsonValue,
    name: &str,
) -> OAuthResult<&'a serde_json::Map<String, JsonValue>> {
    value
        .as_object()
        .ok_or_else(|| fatal(format!("Invalid {name}")))
}

pub(in crate::mcp) fn required_string(
    value: Option<&JsonValue>,
    name: &str,
) -> OAuthResult<String> {
    match value {
        Some(JsonValue::String(text)) if !text.is_empty() => Ok(text.clone()),
        _ => Err(fatal(format!("Invalid {name}"))),
    }
}

pub(in crate::mcp) fn optional_string(
    value: Option<&JsonValue>,
    name: &str,
) -> OAuthResult<Option<String>> {
    if absent(value) {
        return Ok(None);
    }
    required_string(value, name).map(Some)
}

pub(in crate::mcp) fn optional_strings(
    value: Option<&JsonValue>,
    name: &str,
) -> OAuthResult<Option<Vec<String>>> {
    let Some(value) = value else { return Ok(None) };
    if value.is_null() {
        return Ok(None);
    }
    let Some(items) = value.as_array() else {
        return Err(fatal(format!("Invalid {name}")));
    };
    let mut strings = Vec::with_capacity(items.len());
    for item in items {
        strings.push(required_string(Some(item), name)?);
    }
    Ok(Some(strings))
}

/// Accepts only `http:` and `https:` URLs (upstream `safeUrl`,
/// `oauth/types.ts:126-134`).
///
/// Servers supply these URLs and the authorization endpoint is opened with the
/// platform URL handler, so a `file:` or custom-protocol URL would launch local
/// programs.
pub(in crate::mcp) fn safe_url(value: Option<&JsonValue>, name: &str) -> OAuthResult<String> {
    let text = required_string(value, name)?;
    let url = reqwest::Url::parse(&text).map_err(|_| fatal(format!("Invalid {name}")))?;
    match url.scheme() {
        "http" | "https" => Ok(text),
        _ => Err(fatal(format!("Invalid {name}"))),
    }
}

pub(in crate::mcp) fn optional_url(
    value: Option<&JsonValue>,
    name: &str,
) -> OAuthResult<Option<String>> {
    if absent(value) {
        return Ok(None);
    }
    safe_url(value, name).map(Some)
}

/// Parse protected resource metadata (upstream `parseProtectedResourceMetadata`).
pub(in crate::mcp) fn parse_protected_resource_metadata(
    value: &JsonValue,
) -> OAuthResult<OAuthProtectedResourceMetadata> {
    let input = json_object(value, "OAuth protected resource metadata")?;
    let resource = safe_url(
        input.get("resource"),
        "OAuth protected resource metadata resource",
    )?;
    let authorization_servers =
        optional_strings(input.get("authorization_servers"), "authorization_servers")?
            .map(|urls| {
                urls.into_iter()
                    .map(|url| safe_url(Some(&JsonValue::String(url)), "authorization server URL"))
                    .collect::<OAuthResult<Vec<String>>>()
            })
            .transpose()?;
    let scopes_supported = optional_strings(input.get("scopes_supported"), "scopes_supported")?;
    let mut extra: BTreeMap<String, JsonValue> = BTreeMap::new();
    for (key, item) in input {
        if !matches!(
            key.as_str(),
            "resource" | "authorization_servers" | "scopes_supported"
        ) {
            extra.insert(key.clone(), item.clone());
        }
    }
    Ok(OAuthProtectedResourceMetadata {
        resource,
        authorization_servers,
        scopes_supported,
        extra,
    })
}

/// Parse authorization server metadata (upstream
/// `parseAuthorizationServerMetadata`).
pub(in crate::mcp) fn parse_authorization_server_metadata(
    value: &JsonValue,
) -> OAuthResult<AuthorizationServerMetadata> {
    let input = json_object(value, "authorization server metadata")?;
    let response_types_supported = optional_strings(
        input.get("response_types_supported"),
        "response_types_supported",
    )?
    .ok_or_else(|| fatal("Invalid response_types_supported"))?;
    let metadata = AuthorizationServerMetadata {
        issuer: safe_url(input.get("issuer"), "authorization server issuer")?,
        authorization_endpoint: safe_url(
            input.get("authorization_endpoint"),
            "authorization endpoint",
        )?,
        token_endpoint: safe_url(input.get("token_endpoint"), "token endpoint")?,
        registration_endpoint: optional_url(
            input.get("registration_endpoint"),
            "registration endpoint",
        )?,
        scopes_supported: optional_strings(input.get("scopes_supported"), "scopes_supported")?,
        response_types_supported,
        grant_types_supported: optional_strings(
            input.get("grant_types_supported"),
            "grant_types_supported",
        )?,
        token_endpoint_auth_methods_supported: optional_strings(
            input.get("token_endpoint_auth_methods_supported"),
            "token_endpoint_auth_methods_supported",
        )?,
        code_challenge_methods_supported: optional_strings(
            input.get("code_challenge_methods_supported"),
            "code_challenge_methods_supported",
        )?,
        client_id_metadata_document_supported: input
            .get("client_id_metadata_document_supported")
            .and_then(JsonValue::as_bool),
        authorization_response_iss_parameter_supported: input
            .get("authorization_response_iss_parameter_supported")
            .and_then(JsonValue::as_bool),
        extra: BTreeMap::new(),
    };
    let mut metadata = metadata;
    for (key, item) in input {
        if !AUTHORIZATION_SERVER_METADATA_KEYS.contains(&key.as_str()) {
            metadata.extra.insert(key.clone(), item.clone());
        }
    }
    Ok(metadata)
}

pub(in crate::mcp) const AUTHORIZATION_SERVER_METADATA_KEYS: &[&str] = &[
    "issuer",
    "authorization_endpoint",
    "token_endpoint",
    "registration_endpoint",
    "scopes_supported",
    "response_types_supported",
    "grant_types_supported",
    "token_endpoint_auth_methods_supported",
    "code_challenge_methods_supported",
    "client_id_metadata_document_supported",
    "authorization_response_iss_parameter_supported",
];

/// Parse a token endpoint response (upstream `parseOAuthTokens`): unknown
/// fields are dropped, `null`/`""` count as absent, and `expires_in` coerces
/// numbers and numeric strings.
pub(in crate::mcp) fn parse_oauth_tokens(value: &JsonValue) -> OAuthResult<OAuthTokens> {
    let input = json_object(value, "OAuth token response")?;
    let expires = match input.get("expires_in") {
        Some(item) if !absent(Some(item)) => {
            let number = item.as_f64().or_else(|| {
                item.as_str()
                    .and_then(|text| text.trim().parse::<f64>().ok())
            });
            match number {
                Some(number) if number.is_finite() => Some(number as i64),
                _ => return Err(fatal("Invalid expires_in")),
            }
        }
        _ => None,
    };
    Ok(OAuthTokens {
        access_token: required_string(input.get("access_token"), "access_token")?,
        token_type: required_string(input.get("token_type"), "token_type")?,
        expires_in: expires,
        scope: optional_string(input.get("scope"), "scope")?,
        refresh_token: optional_string(input.get("refresh_token"), "refresh_token")?,
        id_token: optional_string(input.get("id_token"), "id_token")?,
    })
}

/// Parse a dynamic client registration response (upstream
/// `parseClientInformation`).
pub(in crate::mcp) fn parse_client_information(
    value: &JsonValue,
) -> OAuthResult<OAuthClientInformation> {
    let input = json_object(value, "OAuth client registration response")?;
    let redirect_uris =
        optional_strings(input.get("redirect_uris"), "redirect_uris")?.unwrap_or_default();
    let mut extra: BTreeMap<String, JsonValue> = BTreeMap::new();
    for (key, item) in input {
        if !matches!(
            key.as_str(),
            "client_id" | "client_secret" | "client_id_issued_at" | "client_secret_expires_at"
        ) {
            extra.insert(key.clone(), item.clone());
        }
    }
    extra.insert(
        "redirect_uris".to_string(),
        JsonValue::Array(redirect_uris.into_iter().map(JsonValue::String).collect()),
    );
    Ok(OAuthClientInformation {
        client_id: required_string(input.get("client_id"), "client_id")?,
        client_secret: optional_string(input.get("client_secret"), "client_secret")?,
        client_id_issued_at: input.get("client_id_issued_at").and_then(JsonValue::as_i64),
        client_secret_expires_at: input
            .get("client_secret_expires_at")
            .and_then(JsonValue::as_i64),
        extra,
    })
}

// ---------------------------------------------------------------------------
// WWW-Authenticate (upstream discovery.ts:33-56)
// ---------------------------------------------------------------------------

pub(in crate::mcp) fn header_field_regex() -> Option<&'static regex::Regex> {
    static FIELD: OnceLock<Option<regex::Regex>> = OnceLock::new();
    FIELD
        .get_or_init(|| {
            regex::Regex::new(r#"(?i)(?:^|[,\s])([A-Za-z_][A-Za-z0-9_-]*)=(?:"([^"]*)"|([^\s,]+))"#)
                .ok()
        })
        .as_ref()
}

/// One `name=value` parameter of a `WWW-Authenticate` header; an empty quoted
/// value carries no information and counts as absent.
pub(in crate::mcp) fn www_authenticate_field(header: &str, name: &str) -> Option<String> {
    let regex = header_field_regex()?;
    for captures in regex.captures_iter(header) {
        let Some(key) = captures.get(1) else { continue };
        if !key.as_str().eq_ignore_ascii_case(name) {
            continue;
        }
        let quoted = captures
            .get(2)
            .map(|value| value.as_str())
            .filter(|value| !value.is_empty());
        if let Some(quoted) = quoted {
            return Some(quoted.to_string());
        }
        if let Some(bare) = captures.get(3) {
            return Some(bare.as_str().to_string());
        }
    }
    None
}

/// Parse a `WWW-Authenticate: Bearer|DPoP` header (upstream
/// `parseWwwAuthenticate`; other schemes yield an empty challenge).
pub fn parse_www_authenticate(header: Option<&str>) -> OAuthChallenge {
    let Some(header) = header else {
        return OAuthChallenge::default();
    };
    let scheme = header
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    if scheme != "bearer" && scheme != "dpop" {
        return OAuthChallenge::default();
    }
    let resource_metadata = www_authenticate_field(header, "resource_metadata")
        .filter(|value| reqwest::Url::parse(value).is_ok());
    OAuthChallenge {
        resource_metadata_url: resource_metadata,
        scope: www_authenticate_field(header, "scope"),
        error: www_authenticate_field(header, "error"),
        error_description: www_authenticate_field(header, "error_description"),
    }
}

/// Scopes for a step-up authorization: the challenged scopes plus the ones
/// granted so far (upstream `stepUpScope`, flow.ts:314).
pub fn step_up_scope(granted: Option<&str>, challenged: Option<&str>) -> Option<String> {
    let challenged = challenged?;
    let mut scopes: Vec<&str> = Vec::new();
    for scope in [granted, Some(challenged)].into_iter().flatten() {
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
