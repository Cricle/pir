use super::*;

// ---------------------------------------------------------------------------
// Package consumption (upstream `DefaultPackageManager.resolve()` +
// `collectPackageResources`, package-manager.ts:920-989 / 2214-2263): the
// read side of `pir install` — settings.packages entries resolve to installed
// package directories and their extensions/skills/prompts/themes paths.
// ---------------------------------------------------------------------------

/// The resource paths contributed by installed packages.
#[derive(Debug, Default, Clone)]
pub struct PackageResources {
    pub extensions: Vec<PathBuf>,
    pub skills: Vec<PathBuf>,
    pub prompts: Vec<PathBuf>,
    pub themes: Vec<PathBuf>,
}

/// One resource kind's collection rules (upstream `collectResourceFiles`).
pub(super) fn collect_convention_resources(
    package_root: &Path,
    kind: &str,
    out: &mut Vec<PathBuf>,
) {
    let dir = package_root.join(kind);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            !name.starts_with('.')
        })
        .collect();
    found.sort();
    for path in found {
        match kind {
            // Extensions: a directory loads via its own discovery (index
            // file / manifest), a file loads directly (upstream
            // `collectAutoExtensionEntries`).
            "extensions" => out.push(path),
            // Skills: the loader accepts directories (it resolves each
            // entry's SKILL.md).
            "skills" => out.push(path),
            // Prompts: recursive `*.md` (upstream `collectPromptFiles`).
            "prompts" => collect_recursive_suffix(&path, "md", out),
            // Themes: recursive `*.json` (upstream `collectThemeFiles`).
            "themes" => collect_recursive_suffix(&path, "json", out),
            _ => {}
        }
    }
}

/// Whether a path's extension matches `suffix` (case-insensitive, like the
/// manifest filter's `*.md` / `*.json` rules).
pub(super) fn file_has_suffix(path: &Path, suffix: &str) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case(suffix))
}

/// Collect `*.{suffix}` files under `path` recursively (upstream
/// `collectPromptFiles` / `collectThemeFiles`). `path` may itself be a
/// matching FILE: `collect_convention_resources` passes each entry of the
/// convention directory, so a prompt or theme stored directly in
/// `<package>/prompts/` / `<package>/themes/` must be collected too (a
/// `read_dir` on a file silently dropped it before).
pub(super) fn collect_recursive_suffix(path: &Path, suffix: &str, out: &mut Vec<PathBuf>) {
    if path.is_file() {
        if file_has_suffix(path, suffix) {
            out.push(path.to_path_buf());
        }
        return;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    let mut found: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    found.sort();
    for path in found {
        if path.is_dir() {
            collect_recursive_suffix(&path, suffix, out);
        } else if file_has_suffix(&path, suffix) {
            out.push(path);
        }
    }
}

/// A minimal dependency-free glob matcher for manifest/filter patterns
/// (upstream uses the minimatch grammar subset, package-manager.ts:661-687):
/// patterns are `/`-separated; a whole-segment `**` matches ZERO OR MORE
/// segments (so `**/*.md` matches `readme.md` as well as `docs/a/readme.md`),
/// `*` matches any run of non-separator characters WITHIN one segment, and
/// every other segment matches literally. Matching is segment-based — a `**`
/// tail is never compared as a literal suffix and segment boundaries are
/// respected (`*` never crosses `/`).
pub(super) fn glob_like_match(pattern: &str, text: &str) -> bool {
    let pattern_segments: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let text_segments: Vec<&str> = text.split('/').filter(|s| !s.is_empty()).collect();
    segment_glob_match(&pattern_segments, &text_segments)
}

/// Recursive segment matcher: `**` as one whole segment consumes zero or
/// more text segments; every other pattern segment consumes exactly one.
pub(super) fn segment_glob_match(pattern: &[&str], text: &[&str]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((&"**", rest)) => (0..=text.len()).any(|skip| segment_glob_match(rest, &text[skip..])),
        Some((&first, rest)) => match text.split_first() {
            Some((&head, tail_rest)) => {
                segment_match(first, head) && segment_glob_match(rest, tail_rest)
            }
            None => false,
        },
    }
}

/// Wildcard match within ONE segment: `*` matches any run of characters
/// (no `/` can appear — the caller split on it), multiple stars included.
pub(super) fn segment_match(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((head, rest)) => {
            let Some(after_head) = text.strip_prefix(head) else {
                return false;
            };
            (0..=after_head.len())
                .filter(|&skip| after_head.is_char_boundary(skip))
                .any(|skip| segment_match(rest, &after_head[skip..]))
        }
    }
}

/// One normalized per-resource filter pattern (upstream `applyPatterns`,
/// package-manager.ts:745-791).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FilterPatternKind {
    /// A plain glob: a match selects the path.
    Include,
    /// `!glob`: a match deselects the path (excludes beat earlier includes).
    Exclude,
    /// `+glob`: a match force-selects the path, overriding any non-force
    /// decision.
    ForceInclude,
    /// `-glob`: a match force-deselects the path, overriding everything.
    ForceExclude,
}

/// The process home directory (`$HOME`, then `$USERPROFILE` on Windows) — the
/// one ambient resolution behind the filter boundaries whose callers hold no
/// home ([`TopLevelResourceFilter::from_entries`],
/// [`resolve_package_resources`]). Everything deeper takes the resolved home
/// as an explicit argument, so a compiled pattern never captures an ambient
/// read.
pub(super) fn process_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Normalize one filter pattern: a leading `~` expanded against `home` (the
/// caller's already-resolved home directory; `None` = no home available —
/// upstream `normalizePath` inside `matchesAnyPattern` / `normalizeExactPattern`),
/// separators to `/`, a leading `./` stripped, and its force/exclude kind
/// decoded.
pub(super) fn compile_filter_pattern(
    pattern: &str,
    home: Option<&Path>,
) -> Option<(FilterPatternKind, String)> {
    let (kind, body) = match pattern.strip_prefix('!') {
        Some(body) => (FilterPatternKind::Exclude, body),
        None => match pattern.strip_prefix('+') {
            Some(body) => (FilterPatternKind::ForceInclude, body),
            None => match pattern.strip_prefix('-') {
                Some(body) => (FilterPatternKind::ForceExclude, body),
                None => (FilterPatternKind::Include, pattern),
            },
        },
    };
    let body = crate::config::settings::expand_tilde_in_pattern(body, home);
    let body = body.replace('\\', "/");
    let body = body.strip_prefix("./").unwrap_or(&body).to_owned();
    if body.is_empty() {
        return None;
    }
    Some((kind, body))
}

/// The selection decision for one path under [`compile_filter_pattern`] list:
/// plain includes/excludes apply in order with the LAST match winning
/// (so a later `!exclude` beats an earlier include), and any `+`/`-` force
/// match overrides the non-force decision (the last force match wins).
/// A path matches when the pattern matches its package-relative posix path,
/// its basename, or its absolute posix path — the absolute form is what
/// makes a `~`-expanded pattern match (upstream package-manager.ts:661-687
/// matches `rel`, `name` and `filePathPosix`).
pub(super) fn filter_selects(
    patterns: &[(FilterPatternKind, String)],
    relative: &str,
    basename: &str,
    absolute: &str,
) -> bool {
    selects_any(patterns, &[relative, basename, absolute])
}

/// [`filter_selects`]'s decision loop over an arbitrary candidate set: a
/// pattern matches when it matches ANY candidate (upstream `matchesAnyPattern`
/// tries the relative path, the basename and the absolute posix path, plus the
/// parent skill directory for `SKILL.md`).
pub(super) fn selects_any(patterns: &[(FilterPatternKind, String)], candidates: &[&str]) -> bool {
    let matches = |pattern: &str| {
        candidates
            .iter()
            .any(|candidate| glob_like_match(pattern, candidate))
    };
    // Without a plain include the starting set is every path (upstream
    // `applyPatterns`: `includes.length > 0` decides whether the include
    // filter narrows the set at all), so an excludes-only list keeps
    // everything it does not exclude.
    let mut selected = !patterns
        .iter()
        .any(|(kind, _)| matches!(kind, FilterPatternKind::Include));
    let mut forced: Option<bool> = None;
    for (kind, pattern) in patterns {
        if !matches(pattern) {
            continue;
        }
        match kind {
            FilterPatternKind::Include => selected = true,
            FilterPatternKind::Exclude => selected = false,
            FilterPatternKind::ForceInclude => forced = Some(true),
            FilterPatternKind::ForceExclude => forced = Some(false),
        }
    }
    forced.unwrap_or(selected)
}

/// The top-level settings filter layer (upstream `resolveLocalEntries` /
/// `isEnabledByOverrides` / `addAutoDiscoveredResources`,
/// package-manager.ts:724-791, 2396-2479): the `!`/`+`/`-` entries of a
/// top-level `skills` / `extensions` / `prompts` / `themes` array decide which
/// of that scope's discovered resource files survive.
///
/// Plain (non-prefixed) entries are sources, never filters — upstream
/// `splitPatterns` + `getOverridePatterns` — so a plain entry does not narrow
/// anything here; it only contributes files that this filter then judges.
/// Compilation is shared with the package filters ([`compile_filter_pattern`]),
/// including the `~` expansion and posix normalization the W1-D7 fix added.
#[derive(Debug, Clone, Default)]
pub struct TopLevelResourceFilter {
    pub(super) compiled: Vec<(FilterPatternKind, String)>,
}

impl TopLevelResourceFilter {
    /// Compile one settings array's override patterns (`!`/`+`/`-` entries);
    /// entries without a prefix are ignored (they are sources).
    ///
    /// Boundary constructor: resolves the ambient home directory exactly once
    /// here, for callers that hold no home (the CLI/config load and the theme
    /// registry), so a `~/…` pattern expands against the process
    /// `$HOME`/`$USERPROFILE`. Callers with a home in hand use
    /// [`Self::from_entries_with_home`] instead (hermetic: no ambient read).
    pub fn from_entries(entries: &[String]) -> Self {
        Self::from_entries_with_home(entries, process_home_dir().as_deref())
    }

    /// [`Self::from_entries`] with the home directory the `~/…` patterns
    /// expand against passed in explicitly (`None` = no home: `~` patterns
    /// stay literal).
    pub fn from_entries_with_home(entries: &[String], home: Option<&Path>) -> Self {
        Self {
            compiled: entries
                .iter()
                .filter(|entry| {
                    entry.starts_with('!') || entry.starts_with('+') || entry.starts_with('-')
                })
                .filter_map(|entry| compile_filter_pattern(entry, home))
                .collect(),
        }
    }

    /// `true` when no override pattern is in play (the caller can skip the
    /// per-file check entirely).
    pub fn is_empty(&self) -> bool {
        self.compiled.is_empty()
    }

    /// Whether a resource file discovered under `base_dir` is enabled:
    /// `!pattern` excludes a glob match, `+path` force-includes, `-path`
    /// force-excludes, and everything else stays enabled (upstream
    /// `isEnabledByOverrides` defaults to enabled).
    pub fn keeps(&self, path: &Path, base_dir: &Path) -> bool {
        if self.compiled.is_empty() {
            return true;
        }
        let candidates = resource_match_candidates(path, base_dir);
        let borrowed: Vec<&str> = candidates.iter().map(String::as_str).collect();
        selects_any(&self.compiled, &borrowed)
    }
}

/// The strings one resource path is matched against (upstream
/// `matchesAnyPattern` / `matchesAnyExactPattern`): the `base_dir`-relative
/// posix path, the file name, the absolute posix path, and — for a skill's
/// `SKILL.md` — its parent skill directory in all three forms, so `!my-skill`
/// disables the whole skill the way upstream does.
pub(super) fn resource_match_candidates(path: &Path, base_dir: &Path) -> Vec<String> {
    let to_posix = |path: &Path| path.to_string_lossy().replace('\\', "/");
    let relative = path.strip_prefix(base_dir).unwrap_or(path);
    let mut candidates = vec![to_posix(relative), to_posix(path)];
    if let Some(name) = path.file_name() {
        candidates.push(name.to_string_lossy().into_owned());
    }
    let is_skill_file = path
        .file_name()
        .is_some_and(|name| name.to_string_lossy() == "SKILL.md");
    if is_skill_file {
        if let Some(parent) = path.parent() {
            candidates.push(to_posix(parent.strip_prefix(base_dir).unwrap_or(parent)));
            candidates.push(to_posix(parent));
            if let Some(name) = parent.file_name() {
                candidates.push(name.to_string_lossy().into_owned());
            }
        }
    }
    candidates
}

/// Apply one settings entry's per-resource filter (the object form's
/// `extensions`/`skills`/`prompts`/`themes` glob arrays; upstream
/// `applyPackageFilter`, package-manager.ts:2287-2311). The string form
/// keeps everything collected. Patterns match the package-relative posix
/// path or the file's basename (upstream package-manager.ts:661-687), and
/// apply as includes-then-excludes-then-force (upstream `applyPatterns`):
/// a later `!exclude` beats an earlier include, `+`/`-` force patterns
/// override the non-force decision. `home` is the caller's already-resolved
/// home directory the `~`-prefixed patterns expand against (`None` = no home
/// available).
///
/// A filter array is read item by item: a non-string item is recorded in
/// `diagnostics` (P2-5 — the whole array used to become unreadable, which
/// failed open and kept every resource) while the string items still filter.
/// Only an absent kind key or an explicitly empty array means "no filter"; a
/// non-empty array without a single usable pattern selects nothing.
pub(super) fn apply_entry_filter(
    entry: &Value,
    source_label: &str,
    package_root: &Path,
    collected: PackageResources,
    home: Option<&Path>,
    diagnostics: &mut Vec<String>,
) -> PackageResources {
    let Some(map) = entry.as_object() else {
        return collected;
    };
    let mut kept = PackageResources::default();
    let mut keep = |kind: &'static str,
                    patterns: Option<&Vec<Value>>,
                    source_paths: Vec<PathBuf>,
                    out: &mut Vec<PathBuf>| {
        let Some(patterns) = patterns else {
            // The kind key is absent: no filter (upstream's default).
            out.extend(source_paths);
            return;
        };
        if patterns.is_empty() {
            // An explicitly empty array: no filter. This and the absent key
            // are the only "no filter" shapes — a populated array that
            // yields no usable pattern below filters everything out instead
            // of failing open.
            out.extend(source_paths);
            return;
        }
        let mut strings: Vec<String> = Vec::with_capacity(patterns.len());
        for (index, item) in patterns.iter().enumerate() {
            match item.as_str() {
                Some(pattern) => strings.push(pattern.to_owned()),
                None => diagnostics.push(format!(
                    "Extension package \"{source_label}\": ignoring non-string \"{kind}\" \
                     filter entry #{} ({item})",
                    index + 1
                )),
            }
        }
        let compiled: Vec<(FilterPatternKind, String)> = strings
            .iter()
            .filter_map(|pattern| compile_filter_pattern(pattern, home))
            .collect();
        if compiled.is_empty() {
            // The array had entries but no usable pattern (all non-strings,
            // or strings that normalize to nothing): filter everything out
            // rather than fail open.
            return;
        }
        for path in source_paths {
            let relative = path
                .strip_prefix(package_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let basename = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            // `~`-expanded filter patterns are absolute; compare against the
            // file's absolute posix path too (upstream `filePathPosix`).
            let absolute = path.to_string_lossy().replace('\\', "/");
            if filter_selects(&compiled, &relative, &basename, &absolute) {
                out.push(path);
            }
        }
    };
    keep(
        "extensions",
        map.get("extensions").and_then(Value::as_array),
        collected.extensions,
        &mut kept.extensions,
    );
    keep(
        "skills",
        map.get("skills").and_then(Value::as_array),
        collected.skills,
        &mut kept.skills,
    );
    keep(
        "prompts",
        map.get("prompts").and_then(Value::as_array),
        collected.prompts,
        &mut kept.prompts,
    );
    keep(
        "themes",
        map.get("themes").and_then(Value::as_array),
        collected.themes,
        &mut kept.themes,
    );
    kept
}

/// Everything one startup package resolution produced.
///
/// [`resolve_package_resources_with_home`] renders the warnings on stderr and
/// returns only [`PackageResources`]; hosts/tests that need the diagnostics
/// programmatically call
/// [`resolve_package_resources_with_home_and_diagnostics`].
#[doc(hidden)]
#[derive(Debug, Default, Clone)]
pub struct PackageResourceResolution {
    /// The resource paths the installed packages contribute.
    pub resources: PackageResources,
    /// The configured packages skipped because their install failed.
    pub failures: Vec<PackageInstallFailure>,
    /// Malformed filter-array diagnostics: a non-string item inside a
    /// package entry's `extensions`/`skills`/`prompts`/`themes` array. The
    /// string items of that same array still filter (P2-5).
    pub diagnostics: Vec<String>,
}

/// Resolve `settings.packages` into the resource paths its installed
/// packages contribute (upstream `resolve()` + `collectPackageResources`).
///
/// Project scope wins over global per source identity (upstream
/// `dedupePackages`). Like upstream's `resolve()`, a missing npm/git install
/// is installed before its resources are read, and an npm install whose
/// `package.json` version no longer satisfies the configured version/range is
/// reinstalled (`installedNpmMatchesConfiguredVersion`); offline mode and
/// install failures skip that package and startup continues. Failed installs
/// and malformed filter arrays (a non-string item inside a package entry's
/// `skills`/`prompts`/… array) are reported as `Warning: …` startup
/// diagnostics on stderr (upstream `formatPackageInstallWarning`); callers
/// needing them programmatically use
/// [`resolve_package_resources_with_home_and_diagnostics`]. A package
/// contributes resources through its `package.json` `"pi"` manifest when
/// present, else through the convention directories.
pub fn resolve_package_resources(
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
    project_trusted: bool,
) -> PackageResources {
    // Boundary: resolve the ambient home directory exactly once here, for the
    // package filter patterns (`~` in a `skills`/`prompts`/… array) compiled
    // below. Callers with a home in hand use
    // [`resolve_package_resources_with_home`] instead (hermetic: no ambient
    // read).
    resolve_package_resources_with_home(
        settings,
        agent_dir,
        cwd,
        project_trusted,
        process_home_dir().as_deref(),
    )
}

/// [`resolve_package_resources`] with the home directory the package filter
/// patterns expand against passed in explicitly (`None` = no home). Offline
/// mode (`PI_OFFLINE` / `--offline`) is read from the process environment at
/// this boundary; [`resolve_package_resources_with_home_and_diagnostics`]
/// takes it explicitly.
pub fn resolve_package_resources_with_home(
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
    project_trusted: bool,
    home: Option<&Path>,
) -> PackageResources {
    let resolution = resolve_package_resources_with_home_and_diagnostics(
        settings,
        agent_dir,
        cwd,
        project_trusted,
        home,
        crate::config::env::is_offline(),
    );
    // Startup diagnostics (upstream routes the same text through the extension
    // loader warnings): never abort startup for an uninstallable package or a
    // malformed filter entry.
    for failure in &resolution.failures {
        eprintln!("Warning: {}", failure.warning());
    }
    for diagnostic in &resolution.diagnostics {
        eprintln!("Warning: {diagnostic}");
    }
    resolution.resources
}

/// [`resolve_package_resources_with_home`] with the offline flag, the install
/// failures and the malformed-filter diagnostics returned explicitly
/// (hermetic: no ambient `PI_OFFLINE` read). The failures are the packages
/// that were skipped because their install failed; offline skips are not
/// failures (upstream's `installMissing` returns false without recording one).
#[doc(hidden)]
pub fn resolve_package_resources_with_home_and_diagnostics(
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
    project_trusted: bool,
    home: Option<&Path>,
    offline: bool,
) -> PackageResourceResolution {
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut collected = PackageResources::default();
    let mut failures: Vec<PackageInstallFailure> = Vec::new();
    let mut diagnostics: Vec<String> = Vec::new();
    // Project scope first (highest precedence), then user/global; entries
    // whose SOURCE IDENTITY (npm by name without version, git by host/path,
    // local by resolved path — upstream `dedupePackages`) was already seen
    // are skipped, so a differently-spelled duplicate entry (e.g.
    // `npm:foo` vs `npm:foo@1`) cannot install the same package twice and
    // the project-scope entry wins over the user-scope one.
    let scopes: [(SettingsScope, bool, bool); 2] = [
        (SettingsScope::Project, true, project_trusted),
        (SettingsScope::Global, false, true),
    ];
    for (scope, local, enabled) in scopes {
        if !enabled {
            continue;
        }
        let base_dir = scope_base_dir_for(scope, agent_dir, cwd);
        for entry in scope_packages(settings, scope) {
            let source = package_entry_source(&entry);
            let identity = source_identity(&source, &base_dir);
            if source.is_empty() || !seen.insert(identity) {
                continue;
            }
            let Some(package_root) = ensure_source_installed(
                &source,
                local,
                settings,
                agent_dir,
                cwd,
                offline,
                &mut failures,
            ) else {
                tracing::debug!(
                    target: "pir::packages",
                    source = %redact_url_credentials(&source),
                    offline,
                    "packages: entry not installed; skipping"
                );
                continue;
            };
            let contributed = apply_entry_filter(
                &entry,
                &source,
                &package_root,
                collect_package_resources_with_home(&package_root, home),
                home,
                &mut diagnostics,
            );
            collected.extensions.extend(contributed.extensions);
            collected.skills.extend(contributed.skills);
            collected.prompts.extend(contributed.prompts);
            collected.themes.extend(contributed.themes);
        }
    }
    PackageResourceResolution {
        resources: collected,
        failures,
        diagnostics,
    }
}

/// Collect one installed package's resources: the `package.json` `"pi"`
/// manifest when present (upstream `readPiManifest` / `addManifestEntries`),
/// else the convention directories (upstream `collectResourceFiles`).
///
/// Boundary wrapper: resolves the ambient home directory the manifest's
/// `~`-prefixed filter patterns expand against.
pub(super) fn collect_package_resources(package_root: &Path) -> PackageResources {
    collect_package_resources_with_home(package_root, process_home_dir().as_deref())
}

/// [`collect_package_resources`] with the home directory the manifest's
/// `~/…` filter patterns expand against passed in explicitly (`None` = no
/// home).
pub(super) fn collect_package_resources_with_home(
    package_root: &Path,
    home: Option<&Path>,
) -> PackageResources {
    let mut resources = PackageResources::default();
    let manifest = std::fs::read_to_string(package_root.join("package.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|manifest| manifest.get("pi").cloned());
    let Some(manifest) = manifest.filter(|manifest| manifest.is_object()) else {
        for kind in ["extensions", "skills", "prompts", "themes"] {
            let out = match kind {
                "extensions" => &mut resources.extensions,
                "skills" => &mut resources.skills,
                "prompts" => &mut resources.prompts,
                _ => &mut resources.themes,
            };
            collect_convention_resources(package_root, kind, out);
        }
        return resources;
    };
    for (kind, out) in [
        ("extensions", &mut resources.extensions),
        ("skills", &mut resources.skills),
        ("prompts", &mut resources.prompts),
        ("themes", &mut resources.themes),
    ] {
        let Some(entries) = manifest.get(kind).and_then(Value::as_array).map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        }) else {
            continue;
        };
        // Upstream `addManifestEntries` (package-manager.ts:2384-2414): plain
        // entries are SOURCES, `+`/`-`/`!` entries are overrides applied to
        // the files those sources collect. An overrides-only array therefore
        // contributes nothing (there is no plain source to filter).
        let patterns: Vec<String> = entries
            .iter()
            .filter(|entry| is_override_pattern(entry))
            .cloned()
            .collect();
        let mut files: Vec<PathBuf> = Vec::new();
        for entry in entries.iter().filter(|entry| !is_override_pattern(entry)) {
            collect_manifest_entry(package_root, kind, entry, &mut files);
        }
        // Keep the first occurrence order (plain-entry order, then the
        // sorted glob walk) while dropping duplicates from overlapping
        // entries, like upstream's path map.
        let mut unique = std::collections::BTreeSet::new();
        files.retain(|path| unique.insert(path.clone()));
        let filter = TopLevelResourceFilter::from_entries_with_home(&patterns, home);
        out.extend(
            files
                .into_iter()
                .filter(|path| filter.keeps(path, package_root)),
        );
    }
    resources
}

/// Whether a manifest/resources entry is a `+`/`-`/`!` override instead of a
/// source path (upstream `isOverridePattern`, package-manager.ts:300-302).
pub(super) fn is_override_pattern(entry: &str) -> bool {
    entry.starts_with('!') || entry.starts_with('+') || entry.starts_with('-')
}

/// Resolve one plain manifest entry to the resource paths it names
/// (upstream `collectFilesFromManifestEntries`'s per-entry resolve + glob).
pub(super) fn collect_manifest_entry(
    package_root: &Path,
    kind: &str,
    entry: &str,
    out: &mut Vec<PathBuf>,
) {
    let target = package_root.join(entry);
    if target.exists() {
        collect_manifest_target(&target, kind, out);
        return;
    }
    if entry.contains('*') {
        // Walk the package root and match the pattern relative to it
        // (`*` per segment, `**` across).
        let mut matches: Vec<PathBuf> = Vec::new();
        collect_glob(package_root, entry, &mut matches);
        for path in matches {
            collect_manifest_target(&path, kind, out);
        }
        return;
    }
    tracing::debug!(
        target: "pir::packages",
        manifest = %entry,
        "packages: manifest entry does not exist; skipping"
    );
}

/// Expand one resolved manifest target by resource kind (upstream
/// `collectFilesFromPaths` + `collectResourceFiles`): extensions stay a
/// file/directory the extension loader resolves itself, skills become the
/// skill directories (or a directly named file), prompts only `*.md` files,
/// themes only `*.json` files.
pub(super) fn collect_manifest_target(target: &Path, kind: &str, out: &mut Vec<PathBuf>) {
    if target.is_file() {
        let keep = match kind {
            "prompts" => file_has_suffix(target, "md"),
            "themes" => file_has_suffix(target, "json"),
            _ => true,
        };
        if keep {
            out.push(target.to_path_buf());
        }
        return;
    }
    if !target.is_dir() {
        return;
    }
    match kind {
        // A manifest may name a directory of extensions; the loader owns its
        // index/manifest discovery.
        "extensions" => out.push(target.to_path_buf()),
        "skills" => collect_manifest_skill_dirs(target, true, out),
        "prompts" => collect_recursive_suffix(target, "md", out),
        "themes" => collect_recursive_suffix(target, "json", out),
        _ => {}
    }
}

/// Collect the skill directories under one manifest target (upstream
/// `collectSkillEntries`): a directory with a `SKILL.md` is one skill and is
/// not descended into; otherwise direct `.md` files at the root count, and
/// non-hidden subdirectories are searched recursively.
pub(super) fn collect_manifest_skill_dirs(dir: &Path, is_root: bool, out: &mut Vec<PathBuf>) {
    if dir.join("SKILL.md").is_file() {
        out.push(dir.to_path_buf());
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut found: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    found.sort();
    for path in found {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        if path.is_dir() {
            collect_manifest_skill_dirs(&path, false, out);
        } else if is_root && file_has_suffix(&path, "md") {
            out.push(path);
        }
    }
}

/// Walk the package root and collect every path whose package-relative posix
/// form matches `pattern` (the corrected `glob_like_match` handles `**`
/// across segments and `*` within one, so a plain full-tree walk suffices —
/// no manual per-level pattern splitting).
pub(super) fn collect_glob(root: &Path, pattern: &str, out: &mut Vec<PathBuf>) {
    fn walk(dir: &Path, relative: &str, pattern: &str, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut found: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        found.sort();
        for path in found {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let child_relative = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            if glob_like_match(pattern, &child_relative) {
                out.push(path.clone());
            }
            if path.is_dir() {
                walk(&path, &child_relative, pattern, out);
            }
        }
    }
    walk(root, "", pattern, out);
}
