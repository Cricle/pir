use super::*;

pub(super) const OPENROUTER_HOST: &str = "openrouter.ai";
pub(super) const NVIDIA_NIM_HOST: &str = "integrate.api.nvidia.com";
pub(super) const CLOUDFLARE_API_HOST: &str = "api.cloudflare.com";
pub(super) const CLOUDFLARE_AI_GATEWAY_HOST: &str = "gateway.ai.cloudflare.com";
pub(super) const OPENCODE_HOST: &str = "opencode.ai";

/// Hostname equality against the request base URL (upstream `matchesHost`);
/// unparseable URLs never match.
pub(super) fn matches_host(base_url: &str, expected_host: &str) -> bool {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(|host| host == expected_host))
        .unwrap_or(false)
}

pub(super) fn is_openrouter_model(model: &Model) -> bool {
    model.provider == "openrouter" || matches_host(&model.base_url, OPENROUTER_HOST)
}

pub(super) fn is_nvidia_nim_model(model: &Model) -> bool {
    model.provider == "nvidia" || matches_host(&model.base_url, NVIDIA_NIM_HOST)
}

pub(super) fn is_cloudflare_model(model: &Model) -> bool {
    model.provider == "cloudflare-workers-ai"
        || model.provider == "cloudflare-ai-gateway"
        || matches_host(&model.base_url, CLOUDFLARE_API_HOST)
        || matches_host(&model.base_url, CLOUDFLARE_AI_GATEWAY_HOST)
}

pub(super) fn is_opencode_model(model: &Model) -> bool {
    model.provider == "opencode"
        || model.provider == "opencode-go"
        || matches_host(&model.base_url, OPENCODE_HOST)
}

/// One cached install-telemetry gate value: the config source it came from
/// plus the stamp of that source's `settings.json` at the time of the read.
pub(super) struct InstallTelemetryGate {
    /// The resolved agent dir the value was computed for.
    pub(super) agent_dir: std::path::PathBuf,
    /// Length+mtime of `<agent_dir>/settings.json` when the value was read
    /// (`None` = the file did not exist).
    pub(super) settings_stamp: Option<crate::config::settings::FileStamp>,
    pub(super) enabled: bool,
}

/// Settings-derived install-telemetry gate cache (env audit D6).
///
/// **Lifetime / invalidation.** An entry is served only while BOTH match:
/// the resolved agent dir (`PIR_AGENT_DIR` / `PIR_CODING_AGENT_DIR` /
/// `PI_CODING_AGENT_DIR`, else `~/.pi/agent`) and the length+mtime stamp of
/// that dir's `settings.json`. Switching the agent dir therefore re-reads that
/// dir's settings instead of replaying the first dir's value, and a settings
/// edit (including one made outside the process) is picked up on the next
/// call. Only the global scope is consulted here (the load below passes
/// `project_trusted = false`), so the project `.pi` scope cannot change the
/// value and is not part of the stamp.
///
/// The `PI_TELEMETRY` env override is a memory read and wins on every call
/// without touching this cache.
///
/// **Cost.** A hit is one `metadata` call on one small file — a stamp
/// comparison, not the global+project read-and-parse this cache replaced
/// (previously done once per dispatch). A miss re-reads and re-parses.
///
/// **Bound.** Exactly one entry (the last resolved config source); switching
/// agent dirs replaces it rather than accumulating.
pub(super) static INSTALL_TELEMETRY_CACHE: std::sync::Mutex<Option<InstallTelemetryGate>> =
    std::sync::Mutex::new(None);

/// Number of cached install-telemetry gate values (0 or 1; diagnostic/test
/// seam for the bounded-cache invariant).
pub fn install_telemetry_cache_len() -> usize {
    usize::from(
        INSTALL_TELEMETRY_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some(),
    )
}

/// The install-telemetry gate for attribution headers (upstream
/// `isInstallTelemetryEnabled(settingsManager)`): the `PI_TELEMETRY` env
/// override wins over the `enableInstallTelemetry` setting.
///
/// Ambient boundary: resolves the process agent dir once, then delegates to
/// [`install_telemetry_enabled_in`]. A host that owns its config source (a
/// session built for a specific agent dir) calls that variant directly.
///
/// Upstream evaluates this once at assembly time (sdk.ts wires the resolved
/// flag into the transport). pir keeps the value across requests for the same
/// config source but not across config changes: the cached value is keyed on
/// the resolved agent dir and validated against that dir's `settings.json`
/// stamp (see [`INSTALL_TELEMETRY_CACHE`]), so a changed agent dir or an
/// edited settings file is reflected on the next call.
/// Public for tests/.
pub fn install_telemetry_enabled() -> bool {
    install_telemetry_enabled_in(&crate::coding_agent::context::agent_dir())
}

/// [`install_telemetry_enabled`] against an EXPLICIT agent dir: the setting is
/// read from `<agent_dir>/settings.json` (global scope only), and the cached
/// entry is keyed on that dir plus the file's stamp.
///
/// The `PI_TELEMETRY` override still wins (it is process state, not per-dir
/// settings). The cwd only feeds the never-loaded project scope of the
/// `SettingsManager`, so it stays ambient. Public for tests/.
pub fn install_telemetry_enabled_in(agent_dir: &std::path::Path) -> bool {
    if let Some(over) = crate::config::env::telemetry_override() {
        return over;
    }
    let settings_path = agent_dir.join("settings.json");
    let settings_stamp = crate::config::settings::file_stamp(&settings_path);
    {
        let guard = INSTALL_TELEMETRY_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = guard.as_ref() {
            if cached.agent_dir.as_path() == agent_dir && cached.settings_stamp == settings_stamp {
                return cached.enabled;
            }
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let manager =
        crate::config::settings::SettingsManager::load(agent_dir, &cwd.join(".pi"), &cwd, false);
    let enabled = manager.install_telemetry_enabled();
    // Benign race: concurrent callers compute the same value from the same
    // source, so a last-writer-wins store is indistinguishable from a single
    // write.
    let mut guard = INSTALL_TELEMETRY_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = Some(InstallTelemetryGate {
        agent_dir: agent_dir.to_path_buf(),
        settings_stamp,
        enabled,
    });
    enabled
}

/// The default attribution headers for a provider (upstream
/// `getDefaultAttributionHeaders`), gated on install telemetry being enabled.
/// Public for tests/.
pub fn default_attribution_headers(
    model: &Model,
    telemetry_enabled: bool,
) -> Option<ProviderHeaders> {
    if !telemetry_enabled {
        return None;
    }
    if is_openrouter_model(model) {
        return Some(BTreeMap::from([
            ("HTTP-Referer".to_string(), "https://pi.dev".to_string()),
            ("X-OpenRouter-Title".to_string(), "pi".to_string()),
            (
                "X-OpenRouter-Categories".to_string(),
                "cli-agent".to_string(),
            ),
        ]));
    }
    if is_nvidia_nim_model(model) {
        return Some(BTreeMap::from([(
            "X-BILLING-INVOKE-ORIGIN".to_string(),
            "Pi".to_string(),
        )]));
    }
    if is_cloudflare_model(model) {
        return Some(BTreeMap::from([(
            "User-Agent".to_string(),
            "pi-coding-agent".to_string(),
        )]));
    }
    None
}

/// The opencode session headers (upstream `getSessionHeaders`): sent only for
/// opencode providers with a session id. Public for tests/.
pub fn session_headers(model: &Model, session_id: Option<&str>) -> Option<ProviderHeaders> {
    let session_id = session_id?;
    if !is_opencode_model(model) {
        return None;
    }
    Some(BTreeMap::from([
        ("x-opencode-session".to_string(), session_id.to_string()),
        ("x-opencode-client".to_string(), "pi".to_string()),
    ]))
}

/// Merge the provider attribution headers under the request headers (upstream
/// `mergeProviderAttributionHeaders`): session headers first, attribution
/// defaults over them, then `request_headers` win per header name. Returns
/// `None` when nothing would be sent. Public for tests/.
pub fn merge_provider_attribution_headers(
    model: &Model,
    telemetry_enabled: bool,
    session_id: Option<&str>,
    request_headers: Option<&ProviderHeaders>,
) -> Option<ProviderHeaders> {
    let mut merged = ProviderHeaders::new();
    if let Some(session) = session_headers(model, session_id) {
        merged.extend(session);
    }
    if let Some(attribution) = default_attribution_headers(model, telemetry_enabled) {
        merged.extend(attribution);
    }
    if let Some(request) = request_headers {
        for (name, value) in request {
            merged.insert(name.clone(), value.clone());
        }
    }
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}
