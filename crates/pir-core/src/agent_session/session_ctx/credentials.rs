use super::*;

/// Whether `provider` itself declares a credential that is live in this
/// process (`Provider::api_key_auth`'s env vars and bearer vars).
///
/// [`crate::ai::providers::has_configured_auth_in`] answers from three places:
/// a `models.json` key, the provider's entry in the BUILT-IN
/// `env_api_keys::all` table, or `auth.json`. A provider the host does not
/// know — an extension-registered one, or any provider whose env vars are not
/// in the built-in table — is invisible to all three, so `pi.setModel()` on it
/// returned `false` and the change never happened. Registering
/// `ApiKeyAuth::new("Key", vec!["MY_VAR"])` and exporting `MY_VAR` IS a
/// configured credential, so the registry's own declaration has to count.
///
/// `federation`/OAuth flows are not consulted: they may perform I/O or a
/// network exchange, and this predicate runs on the session-context push.
pub(in crate::agent_session) fn provider_declares_a_live_credential(
    provider: &dyn crate::ai::provider::Provider,
) -> bool {
    provider.api_key_auth().iter().any(|auth| {
        auth.env_vars
            .iter()
            .chain(auth.bearer_env_vars.iter())
            .any(|name| {
                std::env::var(name)
                    .map(|value| !value.trim().is_empty())
                    .unwrap_or(false)
            })
    })
}

/// Identity of every file [`crate::ai::providers::load_pi_environment`] reads
/// for the session's credential state. The stamps use the SESSION's agent dir
/// (the same directory [`AgentSession::authenticated_providers`] loads from),
/// so an embedder or test that owns its agent dir never fingerprints another
/// agent's `settings.json` / `models.json` / `auth.json`; the project settings
/// scope is included because a malformed project settings file turns the whole
/// load into an empty authenticated list.
pub(in crate::agent_session) fn credential_environment_fingerprint(
    agent_dir: &Path,
    cwd: &Path,
    project_trusted: bool,
) -> CredentialEnvironmentFingerprint {
    // Every env var `has_configured_auth` consults ... (computed once: the
    // table is static, and this ran on every prompt and post-run push).
    static BASE_ENV_NAMES: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        crate::ai::auth::env_api_keys::all()
            .into_iter()
            .flat_map(|(_, names)| names.iter().map(|name| (*name).to_owned()))
            .collect()
    });
    let mut env_names: BTreeSet<String> = BASE_ENV_NAMES.iter().cloned().collect();
    let files: Vec<CredentialFileStamp> = [
        agent_dir.join("settings.json"),
        agent_dir.join("models.json"),
        agent_dir.join("auth.json"),
        cwd.join(".pi").join("settings.json"),
    ]
    .into_iter()
    .map(|path| {
        // `auth.json` holds opaque stored credentials, never `$ENV`
        // templates; scanning it would only yield bogus names from tokens.
        let scan_env = path.file_name().and_then(|name| name.to_str()) != Some("auth.json");
        let (stamp, references) = credential_file_stamp(path, scan_env);
        // ... plus every `$ENV` / `${ENV}` template reference in the files
        // themselves (models.json apiKey/headers, project settings values).
        if scan_env {
            env_names.extend(references);
        }
        stamp
    })
    .collect();
    let env = env_names
        .into_iter()
        .map(|name| {
            let value = std::env::var_os(&name).map(|value| hash_os_str(&value));
            (name, value)
        })
        .collect();
    CredentialEnvironmentFingerprint {
        agent_dir: agent_dir.to_path_buf(),
        cwd: cwd.to_path_buf(),
        project_trusted,
        files,
        env,
    }
}

/// `(mtime, size, content hash)` of one credential file; all `None` when it
/// does not exist. The content hash catches an equal-length rewrite that
/// lands inside the filesystem timestamp granularity (P3-新-2). The returned
/// strings are the `$ENV` / `${ENV}` names referenced by the file, for the
/// environment half of the fingerprint.
///
/// The content hash is recomputed on EVERY push on purpose: a `(mtime, size)`
/// fast path was tried and reverted, because a same-length rewrite that
/// restores the previous timestamp is invisible to that pair, and P3-新-2
/// exists precisely to keep credential rewrites detectable. The file set is
/// four small JSON documents, so the read is cheap next to the prompt it
/// precedes.
pub(in crate::agent_session) fn credential_file_stamp(
    path: PathBuf,
    scan_env: bool,
) -> (CredentialFileStamp, Vec<String>) {
    match std::fs::metadata(&path) {
        Ok(metadata) => {
            let content = std::fs::read(&path).ok();
            let content_hash = content.as_deref().map(hash_bytes);
            let mut references = Vec::new();
            if scan_env {
                if let Some(bytes) = &content {
                    if let Ok(text) = std::str::from_utf8(bytes) {
                        collect_env_references(text, &mut references);
                    }
                }
            }
            (
                CredentialFileStamp {
                    path,
                    modified: metadata.modified().ok(),
                    len: Some(metadata.len()),
                    content_hash,
                },
                references,
            )
        }
        Err(_) => (
            CredentialFileStamp {
                path,
                modified: None,
                len: None,
                content_hash: None,
            },
            Vec::new(),
        ),
    }
}

/// `DefaultHasher` over arbitrary bytes. Only compared in-process (the
/// fingerprint never leaves the session cache), so hash stability across
/// compiler versions does not matter.
pub(in crate::agent_session) fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

pub(in crate::agent_session) fn hash_os_str(value: &std::ffi::OsStr) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Collect `$NAME` / `${NAME}` template identifiers from a credential file.
/// Conservative: only ASCII identifiers starting with a letter or `_`, and a
/// braced reference must be closed. Values are never stored; the caller keeps
/// a hash of each referenced variable's current value.
pub(in crate::agent_session) fn collect_env_references(text: &str, out: &mut Vec<String>) {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'$' {
            index += 1;
            continue;
        }
        let braced = bytes.get(index + 1) == Some(&b'{');
        let start = index + if braced { 2 } else { 1 };
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        let valid_start = bytes
            .get(start)
            .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_');
        if valid_start && end > start && (!braced || bytes.get(end) == Some(&b'}')) {
            if let Ok(name) = std::str::from_utf8(&bytes[start..end]) {
                out.push(name.to_owned());
            }
        }
        index = end.max(index + 1);
    }
}

/// One `{id, config}` `pi.registerProvider` definition: id → config JSON
/// hash. Last definition wins, matching `sync_plugin_providers`' sequential
/// upsert.
pub(in crate::agent_session) fn plugin_provider_definitions(
    plugins: Option<&crate::plugins::PluginHost>,
) -> BTreeMap<String, u64> {
    let Some(plugins) = plugins else {
        return BTreeMap::new();
    };
    let mut definitions = BTreeMap::new();
    for def in plugins.registry().provider_defs() {
        let Some(id) = def.get("id").and_then(JsonValue::as_str) else {
            continue;
        };
        let config = def.get("config").cloned().unwrap_or(JsonValue::Null);
        definitions.insert(id.to_owned(), hash_json(&config));
    }
    definitions
}

pub(in crate::agent_session) fn hash_json(value: &JsonValue) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(value)
        .unwrap_or_default()
        .hash(&mut hasher);
    hasher.finish()
}

/// Wrap the `ctx.modelRegistry.complete` host closure so its returned message
/// never carries the internal retry-class diagnostic.
///
/// The host op answers `{ok: true, message: AssistantMessage}` with the message
/// serialized AS-IS to the extension. A completion runs outside an agent turn,
/// so the loop's take (which strips the carrier on the turn's terminal message)
/// never sees it; without this wrapper a failed completion — and any marker a
/// foreign provider planted — would reach extension code. Stripping here keeps
/// the payload clean while leaving `error_message` and every other field
/// byte-identical.
pub(in crate::agent_session) fn without_retry_class_carrier(
    complete: Arc<CompleteFn>,
) -> Arc<CompleteFn> {
    Arc::new(Box::new(move |context| {
        let complete = Arc::clone(&complete);
        Box::pin(async move {
            let mut message = complete(context).await?;
            pir_ai_types::error::strip_turn_retry_class(&mut message);
            Ok(message)
        })
    }))
}

/// Split a rendered structured prompt into its untagged preamble and the
/// first tagged section (`preamble` is the only untagged section; the builder
/// joins sections with a blank line). A prompt without a tagged section
/// answers `(prompt, "")`.
pub(in crate::agent_session) fn split_prompt_head(prompt: &str) -> (&str, &str) {
    match prompt.find("\n\n<") {
        Some(index) => (&prompt[..index], &prompt[index + 2..]),
        None => (prompt, ""),
    }
}

/// The content of one XML-wrapped section (`<tag>\ncontent\n</tag>`) in a
/// rendered structured prompt.
pub(in crate::agent_session) fn extract_tagged_section(prompt: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>\n");
    let start = prompt.find(&open)? + open.len();
    let rest = &prompt[start..];
    let close = format!("\n</{tag}>");
    let end = rest.find(&close)?;
    Some(rest[..end].to_owned())
}
