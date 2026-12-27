use super::*;

// ---------------------------------------------------------------------------
// Source parsing (upstream `parseSource` + `parseGitUrl`; utils/git.ts)
// ---------------------------------------------------------------------------

/// A parsed package source (upstream `ParsedSource`). Exposed for the
/// source-parsing parity tests; production callers reach it through
/// [`run_package_command`].
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedSource {
    /// `npm:<spec>` — a registry package installed into the scope npm root.
    Npm(NpmSource),
    /// A git URL with a normalized `host/path` identity, the clone URL
    /// (without any ref suffix), and the pinned ref when one was given.
    Git {
        host: String,
        path: String,
        url: String,
        git_ref: Option<String>,
    },
    /// A filesystem path (relative paths resolve against the scope base dir).
    Local { path: String },
}

/// One `npm:` source (upstream `NpmSource`, package-manager.ts:142-149).
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NpmSource {
    /// The trimmed spec behind `npm:` (verbatim input, version included).
    pub(super) spec: String,
    /// Package name without the version (upstream `parseNpmSpec`).
    pub(super) name: String,
    /// The raw version/range part, when the spec carries one.
    pub(super) version: Option<String>,
    /// Exact-version pin (`isExactNpmVersion`): pinned sources are fixed and
    /// `update` never touches them (package-manager.ts:1132-1137).
    pub(super) pinned: bool,
}

/// Parse a package source (upstream `parseSource`, package-manager.ts:1493):
/// `npm:` first, then a git URL, else a local path (the original string is
/// kept verbatim). Exposed for the parity tests.
#[doc(hidden)]
pub fn parse_source(source: &str) -> ParsedSource {
    if let Some(spec) = source.strip_prefix("npm:") {
        let spec = spec.trim().to_owned();
        let (name, version) = parse_npm_spec(&spec);
        return ParsedSource::Npm(NpmSource {
            pinned: is_exact_npm_version(version.as_deref()),
            spec,
            name,
            version,
        });
    }
    if let Some((host, path, url, git_ref)) = parse_git_source(source) {
        return ParsedSource::Git {
            host,
            path,
            url,
            git_ref,
        };
    }
    ParsedSource::Local {
        path: source.to_owned(),
    }
}

/// Parse the git-source forms of upstream `parseGitUrl` (utils/git.ts:172):
/// bare protocol URLs (`https://`, `http://`, `ssh://`, `git://`,
/// case-insensitive), and the `git:`-prefixed shorthand forms
/// (`git:host/path`, `git:git@host:path`, `git:<protocol-url>`). A `#ref`
/// fragment or `@ref` path suffix pins the checkout. Returns
/// `(host, path, clone_url, ref)`; `None` means "not a git source", so the
/// caller treats the input as a local path (upstream `parseSource`). Bare
/// `git@host:path` and bare `host/path` are local paths, matching upstream's
/// protocol gate (its `parseGitUrl` tests pin the rejection).
///
/// Divergences from upstream's quirks, on purpose: the `git:` strip there
/// also swallows the `git://` scheme (the bare form then parses into a
/// mangled `https:////…` clone URL for hosted providers), and a `#ref`
/// stays embedded in the clone URL for unrecognized hosts; pir treats
/// `git://` as a first-class protocol and strips `#ref`/`@ref` from the
/// clone URL for every form.
pub(super) fn parse_git_source(source: &str) -> Option<(String, String, String, Option<String>)> {
    let trimmed = source.trim();
    let (repo, had_prefix) = match trimmed.strip_prefix("git:") {
        Some(rest) if !trimmed.starts_with("git://") => (rest.trim(), true),
        _ => (trimmed, false),
    };
    // Without the `git:` prefix only explicit protocol URLs qualify
    // (upstream `^(https?|ssh|git)://`, case-insensitive).
    let scheme_len = repo.find("://").filter(|scheme_end| {
        matches!(
            repo[..*scheme_end].to_ascii_lowercase().as_str(),
            "http" | "https" | "ssh" | "git"
        )
    });
    let scp_style = had_prefix && repo.starts_with("git@") && !repo.contains("://");
    let (host, path_with_ref, authority) = if scp_style {
        // `git:git@host:path` — scp-style (requires the `git:` prefix).
        let after = repo.strip_prefix("git@")?;
        let (host, path) = after.split_once(':')?;
        (host.to_owned(), path.to_owned(), String::new())
    } else if let Some(scheme_end) = scheme_len {
        let after = &repo[scheme_end + 3..];
        let (authority, path) = after.split_once('/')?;
        // Userinfo (`git@`) and a port are dropped from the host identity
        // but kept in the URL (upstream WHATWG `URL.hostname` semantics).
        let authority = authority.rsplit('@').next().unwrap_or(authority);
        let host = authority.split(':').next().unwrap_or(authority);
        (
            host.to_owned(),
            path.trim_start_matches('/').to_owned(),
            authority.to_owned(),
        )
    } else if had_prefix {
        // `git:host/path` shorthand; the host must look like a host (a dot or
        // `localhost`, upstream `parseGenericGitUrl`).
        let (host, path) = repo.split_once('/')?;
        if !host.contains('.') && host != "localhost" {
            return None;
        }
        (host.to_owned(), path.to_owned(), String::new())
    } else {
        return None;
    };
    // `#ref` fragment first, then an `@ref` path suffix (upstream
    // hosted-git-info committish + `splitRef`); both leave the path and the
    // clone URL.
    let (path, hash_ref) = match path_with_ref.split_once('#') {
        Some((path, reference)) if !reference.is_empty() => (path, Some(reference.to_owned())),
        _ => (path_with_ref.as_str(), None),
    };
    let (path, at_ref) = match path.split_once('@') {
        Some((path, reference)) if !path.is_empty() && !reference.is_empty() => {
            (path, Some(reference.to_owned()))
        }
        _ => (path, None),
    };
    let path = {
        let path = path.trim_end_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        path.trim_end_matches('/')
    };
    // Upstream `buildGitSource` (utils/git.ts:98): reject an absolute path,
    // an empty host/path, a one-segment path, and unsafe parts (NUL, `\`, a
    // leading `/`, a `..` segment, a malformed percent escape).
    if path.starts_with('/') || host.is_empty() || path.is_empty() {
        return None;
    }
    if path.split('/').count() < 2 {
        return None;
    }
    if has_unsafe_git_install_part(host.as_str(), false) || has_unsafe_git_install_part(path, true)
    {
        return None;
    }
    let url = if let Some(scheme_end) = scheme_len {
        format!("{}://{authority}/{path}", &repo[..scheme_end])
    } else if scp_style {
        format!("git@{host}:{path}")
    } else {
        format!("https://{host}/{path}")
    };
    Some((host, path.to_owned(), url, hash_ref.or(at_ref)))
}

/// Percent-decode one component for the safety gate (upstream
/// `decodeForValidation` via `decodeURIComponent`): `None` on a malformed
/// escape or an invalid UTF-8 byte sequence.
pub(super) fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = (*bytes.get(index + 1)? as char).to_digit(16)?;
            let low = (*bytes.get(index + 2)? as char).to_digit(16)?;
            decoded.push((high * 16 + low) as u8);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// Upstream `hasUnsafeGitInstallPart` (utils/git.ts:87): reject NUL, `\`, a
/// leading `/`, a `/` inside a host part, and any `..` segment — in the raw
/// value and in its percent-decoded form (a malformed escape is itself
/// unsafe, like upstream's `null` decode result).
pub(super) fn has_unsafe_git_install_part(value: &str, allow_slash: bool) -> bool {
    let Some(decoded) = percent_decode(value) else {
        return true;
    };
    for candidate in [value, decoded.as_str()] {
        if candidate.contains('\0') || candidate.contains('\\') || candidate.starts_with('/') {
            return true;
        }
        if !allow_slash && candidate.contains('/') {
            return true;
        }
        if candidate.split('/').any(|segment| segment == "..") {
            return true;
        }
    }
    false
}

/// Split an npm spec into its name and optional version (upstream
/// `parseNpmSpec` regex `^(@?[^@]+(?:\/[^@]+)?)(?:@(.+))?$`,
/// package-manager.ts:1765-1773): the first `@` after a leading scope `@`
/// separates the two; a spec without a non-empty version part stays a name.
pub(super) fn parse_npm_spec(spec: &str) -> (String, Option<String>) {
    let start = usize::from(spec.starts_with('@'));
    let Some(offset) = spec[start..].find('@') else {
        return (spec.to_owned(), None);
    };
    let index = start + offset;
    let version = &spec[index + 1..];
    // The name group needs one non-`@` character beyond a leading `@`, and
    // the version group needs at least one character.
    if version.is_empty() || index == start {
        return (spec.to_owned(), None);
    }
    (spec[..index].to_owned(), Some(version.to_owned()))
}

/// Whether a version string is an exact semver version (upstream
/// `isExactNpmVersion` via `semver.valid`, package-manager.ts:60-62). A
/// single leading `v`/`=` and surrounding whitespace are accepted, mirroring
/// the npm `semver` package.
pub(super) fn is_exact_npm_version(version: Option<&str>) -> bool {
    let Some(version) = version else {
        return false;
    };
    let trimmed = version.trim();
    let trimmed = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('='))
        .unwrap_or(trimmed);
    parse_npm_version(trimmed).is_some()
}

/// Whether the installed copy satisfies the configured version
/// (upstream `installedNpmMatchesConfiguredVersion`,
/// package-manager.ts:1533-1539): no version part, a dist-tag, or a range the
/// translator does not understand always matches; otherwise the installed
/// `package.json` version must satisfy the range.
pub(super) fn installed_npm_matches_configured_version(
    npm: &NpmSource,
    install_path: &Path,
) -> bool {
    let Some(version) = npm.version.as_deref() else {
        return true;
    };
    let Some(ranges) = npm_version_ranges(version) else {
        return true;
    };
    let Some(installed) = installed_npm_version(install_path) else {
        return false;
    };
    let Ok(installed) = Version::parse(installed.trim().trim_start_matches('v')) else {
        return false;
    };
    ranges.iter().any(|range| range.matches(&installed))
}

/// The upstream match key for a SETTINGS entry: npm by name, git by
/// `host/path`, local by the path resolved against the entry's scope base
/// (upstream `getSourceMatchKey*`). A stored local source is relative to the
/// base dir (see [`normalized_source_string`]), so it must resolve there —
/// not against the process cwd.
pub(super) fn source_identity(source: &str, base_dir: &Path) -> String {
    source_identity_with(source, |path| local_path_from_base(path, base_dir))
}

/// The match key for a user-supplied CLI source: a relative local input
/// resolves against the invocation cwd (upstream `resolvePath`), unlike a
/// settings entry.
pub(super) fn input_source_identity(source: &str, cwd: &Path) -> String {
    source_identity_with(source, |path| resolve_cli_local_path(path, cwd))
}

pub(super) fn source_identity_with(source: &str, local: impl FnOnce(&str) -> PathBuf) -> String {
    match parse_source(source) {
        ParsedSource::Npm(npm) => format!("npm:{}", npm.name),
        ParsedSource::Git { host, path, .. } => format!("git:{host}/{path}"),
        // Matching only: package identity folds Windows path casing so
        // `remove c:\pkg` matches a configured `C:\pkg` (#11588).
        ParsedSource::Local { path } => format!(
            "local:{}",
            crate::config::trust::path_comparison_key(&local(&path)).display()
        ),
    }
}

/// Whether a stored settings entry names the same source as a user-supplied
/// CLI argument. Local entries are stored relative to their scope base, while
/// a CLI argument resolves against the cwd; accept either resolution for the
/// entry so `remove`/`update` match both the stored form and the historical
/// pir form that stored cwd-relative paths.
pub(super) fn sources_match(entry_source: &str, input: &str, base_dir: &Path, cwd: &Path) -> bool {
    let input_id = input_source_identity(input, cwd);
    source_identity(entry_source, base_dir) == input_id
        || input_source_identity(entry_source, cwd) == input_id
}

/// The string recorded in settings for a source (upstream
/// `normalizePackageSourceForSettings`: git/npm stay verbatim, local paths
/// are stored relative to the scope base dir). The input is a CLI argument, so
/// a relative path resolves against the invocation cwd before being made
/// relative to the base.
pub(super) fn normalized_source_string(source: &str, base_dir: &Path, cwd: &Path) -> String {
    match parse_source(source) {
        ParsedSource::Local { path } => {
            let resolved = resolve_cli_local_path(&path, cwd);
            match resolved.strip_prefix(base_dir) {
                Ok(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().into_owned(),
                Ok(_) => ".".to_owned(),
                Err(_) => resolved.to_string_lossy().into_owned(),
            }
        }
        _ => source.to_owned(),
    }
}

/// Expand a leading `~` in a local package source.
pub(super) fn expand_local_source_tilde(path: &str) -> PathBuf {
    if path == "~" {
        crate::session_manager::home_dir().unwrap_or_else(|| PathBuf::from(path))
    } else if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        match crate::session_manager::home_dir() {
            Some(home) => home.join(rest),
            None => PathBuf::from(path),
        }
    } else {
        PathBuf::from(path)
    }
}

/// Resolve a local SETTINGS entry against its scope base dir (upstream
/// `resolvePathFromBase`): `~` expansion, absolute paths unchanged, and a
/// relative path joined to the scope base.
pub(super) fn local_path_from_base(path: &str, base_dir: &Path) -> PathBuf {
    let expanded = expand_local_source_tilde(path);
    if expanded.is_absolute() {
        expanded
    } else {
        base_dir.join(expanded)
    }
}

/// Resolve a local CLI argument against the invocation cwd (upstream
/// `resolvePath` for install sources).
pub(super) fn resolve_cli_local_path(path: &str, cwd: &Path) -> PathBuf {
    let expanded = expand_local_source_tilde(path);
    if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    }
}
