use super::*;

// ---------------------------------------------------------------------------
// Provider-scoped request credentials
// ---------------------------------------------------------------------------

/// Capacity bound of [`MODELS_JSON_KEY_CACHE`]: the most recent agent
/// directories whose `models.json` provider keys were resolved (least recently
/// used evicted first), so a process hosting agents in many directories cannot
/// grow the cache without limit.
pub(in crate::agent_session) const MODELS_JSON_KEY_CACHE_CAPACITY: usize = 4;

/// One cached `models.json` provider-key map: the agent directory it was
/// resolved for, that file's stamp when it was read, and the resolved keys.
pub(in crate::agent_session) struct ModelsJsonKeyCache {
    pub(in crate::agent_session) agent_dir: PathBuf,
    /// Length+mtime of `<agent_dir>/models.json` at read time (`None` = the
    /// file did not exist).
    pub(in crate::agent_session) stamp: Option<crate::config::settings::FileStamp>,
    pub(in crate::agent_session) keys: std::collections::BTreeMap<String, String>,
}

pub(in crate::agent_session) fn models_json_key_cache() -> &'static Mutex<Vec<ModelsJsonKeyCache>> {
    static CACHE: std::sync::OnceLock<Mutex<Vec<ModelsJsonKeyCache>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

/// The configured `models.json` API key of every provider, resolved against
/// `agent_dir`.
///
/// Same composition the shared loader applies when it selects a model
/// (`load_pi_config_from`) and the SDK applies for its own agent directory:
/// [`crate::ai::providers::parse_pi_config`] for the JSONC file plus
/// [`crate::ai::providers::config_value::resolve_config_value_in`] for each
/// provider's `apiKey` template (`$ENV` / `${ENV}` / literal / cached
/// `!command`). The session resolves against ITS OWN agent directory (D1), not
/// the live process environment.
///
/// **Cost.** A hit is one `metadata` call (the file stamp) plus a map clone. A
/// miss re-reads and re-parses once; `resolve_config_value_in` keys its own
/// `!command` results on the same directory, so a command value is never
/// re-run on a hot path.
///
/// **Bound.** [`MODELS_JSON_KEY_CACHE_CAPACITY`] entries, least recently used
/// evicted first. An ABSENT file caches an empty map under its `None` stamp, so
/// the common "this agent dir has no models.json" case costs one `metadata`
/// call per directory; a file that appears later changes the stamp and is read
/// on the next request.
pub(in crate::agent_session) fn models_json_api_keys(
    agent_dir: &Path,
) -> std::collections::BTreeMap<String, String> {
    let path = agent_dir.join("models.json");
    let stamp = crate::config::settings::file_stamp(&path);
    {
        let mut cache = models_json_key_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(position) = cache
            .iter()
            .position(|entry| entry.agent_dir.as_path() == agent_dir && entry.stamp == stamp)
        {
            // Move to the back: most recently used.
            let entry = cache.remove(position);
            let keys = entry.keys.clone();
            cache.push(entry);
            return keys;
        }
    }
    let mut keys = std::collections::BTreeMap::new();
    if let Ok(contents) = std::fs::read_to_string(&path) {
        if let Ok(config) = crate::ai::providers::parse_pi_config(&contents) {
            for (provider_id, provider_config) in &config.providers {
                let key = provider_config.api_key.as_deref().and_then(|template| {
                    crate::ai::providers::config_value::resolve_config_value_in(
                        agent_dir, template, None,
                    )
                });
                if let Some(key) = key.filter(|key| !key.trim().is_empty()) {
                    keys.insert(provider_id.clone(), key);
                }
            }
        }
    }
    {
        let mut cache = models_json_key_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.retain(|entry| entry.agent_dir.as_path() != agent_dir);
        while cache.len() >= MODELS_JSON_KEY_CACHE_CAPACITY {
            cache.remove(0);
        }
        cache.push(ModelsJsonKeyCache {
            agent_dir: agent_dir.to_path_buf(),
            stamp,
            keys: keys.clone(),
        });
    }
    keys
}

impl AgentSession {
    /// Mirror of [`Self::request_api_key_for`] as a yes/no question:
    /// "could this session actually send a request to `provider_id`?"
    ///
    /// Mirrors the sources [`Self::request_api_key_for`] resolves for a
    /// request, so the "available models" list and the request path agree:
    ///
    /// 1. the explicit key the session was built with, but only for the
    ///    provider it was resolved for ([`AgentSessionConfig::api_key`]);
    /// 2. a key an extension registered for this provider
    ///    (`pi.registerProvider({apiKey})`);
    /// 3. the provider's `models.json` `apiKey`
    ///    ([`Self::request_api_key_for`] resolves it through the same
    ///    stamp-cached map; the cached read is what keeps this a cheap,
    ///    synchronous check);
    /// 4. a stored `auth.json` credential (api-key or OAuth) or a set
    ///    api-key/bearer environment variable, decided by
    ///    [`ProviderRegistry::check_auth_sync`] against this registry's own
    ///    auth context (so a test's map context is honoured, not the process
    ///    environment).
    ///
    /// Upstream's `ModelRuntime.getAvailableSnapshot()` filters to
    /// `configuredProviders`; without it every built-in catalog row is
    /// reported as available even when its provider cannot be used.
    ///
    /// A provider with NO declared credential source is treated as configured:
    /// keyless local endpoints (a `models.json` provider with a bare
    /// `baseUrl`) are deliberately usable, and upstream's "every provider has
    /// auth semantics" rule means an empty `api_key_auth` here is a build with
    /// no env-var knowledge, not a permanent lockout.
    pub(in crate::agent_session) fn provider_is_configured(&self, provider_id: &str) -> bool {
        if let Some(api_key) = &self.api_key {
            if api_key.provider == provider_id {
                return true;
            }
        }
        if self
            .extension_api_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(provider_id)
        {
            return true;
        }
        if models_json_api_keys(&self.agent_dir).contains_key(provider_id) {
            return true;
        }
        // The provider's own declared source plus any stored `auth.json`
        // credential. `check_auth_sync` is an exact mirror of `check_auth`,
        // so its `Some(false)` also covers a provider that declares NO
        // credential source at all; those are the keyless local endpoints
        // (a `models.json` provider with a bare `baseUrl`) that upstream
        // deliberately keeps usable, so an empty declaration means
        // "configured". An unknown provider (a virtual model whose physical id
        // has no box) stays visible too: dropping the row would hide a model
        // the session can still route.
        match self.registry.check_auth_sync(provider_id) {
            None => true,
            Some(true) => true,
            Some(false) => self
                .registry
                .provider_api_key_auth_is_empty(provider_id)
                .unwrap_or(true),
        }
    }

    /// The API key to send with a request that runs under `model`.
    ///
    /// Provider-scoped by construction, in precedence order:
    ///
    /// 1. the explicit key the session was built with
    ///    (`AgentSessionConfig::api_key`) — but only while it belongs to this
    ///    provider, so `/model` across providers can never send it to another
    ///    endpoint;
    /// 2. a key an extension registered for this provider
    ///    (`pi.registerProvider({apiKey})`, `extension_api_keys`: the
    ///    map's key IS the provider scope);
    /// 3. the provider's own `models.json` `apiKey`, resolved from this
    ///    session's agent directory (`models_json_api_keys`, stamp-cached).
    ///
    /// `None` means "this session holds no credential for the provider": the
    /// request then carries no key, so the provider's own resolution (ambient
    /// env vars, model headers, the registry's stored credential) applies and
    /// an unconfigured provider reports its "not configured / login required"
    /// outcome instead of receiving another provider's key and answering 401.
    ///
    /// A virtual selection routes every request to a physical model, so the
    /// credential resolved is the PHYSICAL provider's — the one that actually
    /// receives the request.
    pub(in crate::agent_session) fn request_api_key_for(&self, model: &Model) -> Option<String> {
        let routed_provider = crate::ai::virtual_::is_virtual_model(model)
            .then(|| {
                self.registry
                    .virtual_model_registry()
                    .get(&model.provider, &model.id)
                    .map(|registration| registration.physical.provider)
            })
            .flatten();
        let provider = routed_provider
            .as_deref()
            .unwrap_or(model.provider.as_str());
        if let Some(api_key) = &self.api_key {
            if api_key.provider == provider {
                return Some(api_key.key.clone());
            }
        }
        if let Some(key) = self
            .extension_api_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(provider)
        {
            if !key.trim().is_empty() {
                return Some(key.clone());
            }
        }
        models_json_api_keys(&self.agent_dir).get(provider).cloned()
    }

    /// The session's EXPLICIT provider-scoped credential (the key it was
    /// built with), as the child-run environment
    /// ([`crate::agent::tool_execution::ToolSessionEnv::credential`]) carries
    /// it.
    ///
    /// Environment/models.json credentials are deliberately NOT included: a
    /// child built with the propagated
    /// [`crate::agent::tool_execution::ToolSessionEnv::agent_dir`] resolves
    /// those itself through the same chain this session uses.
    pub fn explicit_tool_credential(&self) -> Option<crate::agent::tool_execution::ToolCredential> {
        self.api_key.as_ref().map(|key| {
            crate::agent::tool_execution::ToolCredential::new(key.provider.clone(), key.key.clone())
        })
    }
}
