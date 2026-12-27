use super::*;

// ---------------------------------------------------------------------------
// Discovery (upstream packages/mcp/src/oauth/discovery.ts)
// ---------------------------------------------------------------------------

/// Path suffix for `/.well-known/<kind><path>`; empty for the root path
/// (upstream `pathSuffix`).
pub(in crate::mcp) fn path_suffix(pathname: &str) -> &str {
    pathname.strip_suffix('/').unwrap_or(pathname)
}

/// 4xx and 502 mean "not here", so discovery tries the next candidate URL
/// (upstream `isDiscoveryMiss`).
pub(in crate::mcp) fn is_discovery_miss(status: u16) -> bool {
    (400..500).contains(&status) || status == 502
}

pub(in crate::mcp) async fn fetch_metadata(url: &str) -> OAuthResult<(u16, String)> {
    let response = crate::ai::auth::http::get_json(
        url,
        None,
        &[(
            "MCP-Protocol-Version",
            crate::mcp::protocol::LATEST_PROTOCOL_VERSION,
        )],
    )
    .await
    .map_err(|error| fatal(error.to_string()))?;
    Ok((response.status, response.body))
}

/// Discover the protected resource metadata (upstream
/// `discoverProtectedResourceMetadata`, discovery.ts:70).
pub(in crate::mcp) async fn discover_protected_resource_metadata(
    server_url: &reqwest::Url,
    resource_metadata_url: Option<&str>,
) -> OAuthResult<OAuthProtectedResourceMetadata> {
    let origin = server_url.origin().ascii_serialization();
    let (status, body) = match resource_metadata_url {
        Some(explicit) => {
            let url = secure_discovered_endpoint(explicit, "resource metadata URL")?;
            fetch_metadata(url.as_str()).await?
        }
        None => {
            let path = path_suffix(server_url.path());
            let url = format!("{origin}/.well-known/oauth-protected-resource{path}");
            let (status, body) = fetch_metadata(&url).await?;
            // A miss on a server-specific path may just mean the resource
            // only serves the root well-known document.
            if server_url.path() != "/" && is_discovery_miss(status) {
                fetch_metadata(&format!("{origin}/.well-known/oauth-protected-resource")).await?
            } else {
                (status, body)
            }
        }
    };
    if !(200..300).contains(&status) {
        return Err(fatal(format!(
            "HTTP {status} loading OAuth protected resource metadata"
        )));
    }
    parse_protected_resource_metadata(&serde_json::from_str(&body).map_err(|error| {
        fatal(format!(
            "Invalid OAuth protected resource metadata: {error}"
        ))
    })?)
}

/// Candidate metadata URLs for an authorization server (upstream
/// `buildAuthorizationServerDiscoveryUrls`).
pub(in crate::mcp) fn build_authorization_server_discovery_urls(
    authorization_server_url: &reqwest::Url,
) -> Vec<String> {
    let issuer = authorization_server_url;
    let origin = issuer.origin().ascii_serialization();
    let path = path_suffix(issuer.path());
    let mut urls = vec![
        format!("{origin}/.well-known/oauth-authorization-server{path}"),
        format!("{origin}/.well-known/openid-configuration{path}"),
    ];
    if !path.is_empty() {
        urls.push(format!("{origin}{path}/.well-known/openid-configuration"));
    }
    urls
}

/// Discover authorization server metadata; `Ok(None)` when every candidate is
/// a miss (upstream `discoverAuthorizationServerMetadata`).
pub(in crate::mcp) async fn discover_authorization_server_metadata(
    authorization_server_url: &reqwest::Url,
    skip_issuer_validation: bool,
) -> OAuthResult<Option<AuthorizationServerMetadata>> {
    for url in build_authorization_server_discovery_urls(authorization_server_url) {
        let (status, body) = fetch_metadata(&url).await?;
        if !(200..300).contains(&status) {
            if is_discovery_miss(status) {
                continue;
            }
            return Err(fatal(format!(
                "HTTP {status} loading authorization server metadata from {url}"
            )));
        }
        let metadata =
            parse_authorization_server_metadata(&serde_json::from_str(&body).map_err(
                |error| fatal(format!("Invalid authorization server metadata: {error}")),
            )?)?;
        validate_discovered_metadata(&metadata)?;
        if !skip_issuer_validation {
            let expected = authorization_server_url.to_string();
            let trim = |value: &str| value.strip_suffix('/').unwrap_or(value).to_string();
            if trim(&metadata.issuer) != trim(&expected) {
                return Err(fatal(format!(
                    "OAuth issuer mismatch: expected {:?}, received {:?}",
                    expected, metadata.issuer
                )));
            }
        }
        return Ok(Some(metadata));
    }
    Ok(None)
}

/// The result of protected-resource + authorization-server discovery
/// (upstream `OAuthServerInfo`).
#[derive(Debug, Clone)]
pub(in crate::mcp) struct OAuthServerInfo {
    pub(in crate::mcp) authorization_server_url: reqwest::Url,
    pub(in crate::mcp) authorization_server_metadata: Option<AuthorizationServerMetadata>,
    pub(in crate::mcp) resource_metadata: Option<OAuthProtectedResourceMetadata>,
}

/// Discover the authorization server for `server_url` (upstream
/// `discoverOAuthServerInfo`). A protected-resource-metadata failure is
/// tolerated: the server URL's origin is used as the authorization server.
pub(in crate::mcp) async fn discover_oauth_server_info(
    server_url: &reqwest::Url,
    resource_metadata_url: Option<&str>,
    authorization_server_metadata_url: Option<&str>,
) -> OAuthResult<OAuthServerInfo> {
    let resource_metadata = discover_protected_resource_metadata(server_url, resource_metadata_url)
        .await
        .ok();
    if let Some(metadata_url) = authorization_server_metadata_url {
        let (status, body) = fetch_metadata(metadata_url).await?;
        if !(200..300).contains(&status) {
            return Err(fatal(format!(
                "HTTP {status} loading authorization server metadata from {metadata_url}"
            )));
        }
        let metadata =
            parse_authorization_server_metadata(&serde_json::from_str(&body).map_err(
                |error| fatal(format!("Invalid authorization server metadata: {error}")),
            )?)?;
        validate_discovered_metadata(&metadata)?;
        let authorization_server_url = reqwest::Url::parse(&metadata.issuer)
            .map_err(|error| fatal(format!("Invalid authorization server issuer: {error}")))?;
        return Ok(OAuthServerInfo {
            authorization_server_url,
            authorization_server_metadata: Some(metadata),
            resource_metadata,
        });
    }
    let authorization_server_url = match resource_metadata
        .as_ref()
        .and_then(|metadata| metadata.authorization_servers.as_ref())
        .and_then(|servers| servers.first())
    {
        Some(first) => secure_discovered_endpoint(first, "authorization server URL")?,
        None => server_url
            .join("/")
            .map_err(|error| fatal(format!("Invalid MCP server URL: {error}")))?,
    };
    let metadata = discover_authorization_server_metadata(&authorization_server_url, false).await?;
    Ok(OAuthServerInfo {
        authorization_server_url,
        authorization_server_metadata: metadata,
        resource_metadata,
    })
}

/// The `resource` the protected resource metadata advertises for `server_url`
/// (upstream `selectResource`): same origin, configured path is a prefix.
pub(in crate::mcp) fn select_resource(
    server_url: &reqwest::Url,
    metadata: Option<&OAuthProtectedResourceMetadata>,
) -> OAuthResult<Option<String>> {
    let Some(metadata) = metadata else {
        return Ok(None);
    };
    let mut requested = server_url.clone();
    requested.set_fragment(None);
    let configured = reqwest::Url::parse(&metadata.resource)
        .map_err(|error| fatal(format!("Invalid protected resource URL: {error}")))?;
    if requested.origin() != configured.origin() {
        return Err(fatal(format!(
            "Protected resource {} does not match MCP server {requested}",
            metadata.resource
        )));
    }
    let requested_path = format!("{}/", path_suffix(requested.path()));
    let configured_path = format!("{}/", path_suffix(configured.path()));
    if !requested_path.starts_with(&configured_path) {
        return Err(fatal(format!(
            "Protected resource {} does not match MCP server {requested}",
            metadata.resource
        )));
    }
    Ok(Some(metadata.resource.clone()))
}
