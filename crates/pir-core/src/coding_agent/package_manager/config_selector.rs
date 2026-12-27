use super::*;

// ---------------------------------------------------------------------------
// Interactive / scriptable resource configuration (upstream
// `modes/interactive/components/config-selector.ts` + `cli/config-selector.ts`)
// ---------------------------------------------------------------------------

/// The resource kinds a package can contribute, in the config selector's
/// order (`RESOURCE_TYPES`, config-selector.ts:33).
pub const CONFIG_RESOURCE_KINDS: [&str; 4] = ["extensions", "skills", "prompts", "themes"];

/// One package-contributed resource as the `config` surfaces see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigResource {
    /// `user` or `project` (the settings scope that names the package).
    pub scope: &'static str,
    /// The configured package source (the settings entry's source string).
    pub source: String,
    /// `extensions` / `skills` / `prompts` / `themes`.
    pub kind: String,
    /// Package-relative posix path — the filter pattern written by a toggle
    /// (upstream `getPackageResourcePattern`).
    pub pattern: String,
    /// The resource file or directory on disk.
    pub path: PathBuf,
    /// Whether the package entry's filter currently keeps this resource.
    pub enabled: bool,
}

impl ConfigResource {
    /// The non-interactive selector `--enable`/`--disable` accept.
    pub fn selector(&self) -> String {
        format!("{}:{}", self.kind, self.pattern)
    }

    fn to_json(&self) -> Value {
        json!({
            "scope": self.scope,
            "source": redact_url_credentials(&self.source),
            "kind": self.kind,
            "pattern": self.pattern,
            "path": self.path.to_string_lossy(),
            "enabled": self.enabled,
            "selector": self.selector(),
        })
    }
}

/// One configured package as the `config` output lists it.
pub(super) fn config_packages(
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
) -> Vec<Value> {
    configured_packages(settings, agent_dir, cwd)
        .into_iter()
        .map(|package| {
            json!({
                "source": redact_url_credentials(&package.source),
                "scope": package.scope,
                "filtered": package.filtered,
                "installed": package.installed_path.is_some(),
                "path": package.installed_path.map(|path| path.to_string_lossy().into_owned()),
            })
        })
        .collect()
}

/// Enumerate every installed package's resources with their current
/// enable/disable state. One row per package (project scope first when
/// trusted, deduped by source identity — the same precedence
/// [`resolve_package_resources`] applies).
pub fn config_resource_rows(
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
    project_trusted: bool,
) -> Vec<ConfigResource> {
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut rows: Vec<ConfigResource> = Vec::new();
    for (scope, local, enabled) in [
        (SettingsScope::Project, true, project_trusted),
        (SettingsScope::Global, false, true),
    ] {
        if !enabled {
            continue;
        }
        let scope_name = if scope == SettingsScope::Project {
            "project"
        } else {
            "user"
        };
        let base_dir = scope_base_dir_for(scope, agent_dir, cwd);
        for entry in scope_packages(settings, scope) {
            let source = package_entry_source(&entry);
            let identity = source_identity(&source, &base_dir);
            if source.is_empty() || !seen.insert(identity) {
                continue;
            }
            let Some(package_root) =
                installed_path_of(&source, &base_dir, local, cwd, settings, false)
            else {
                continue;
            };
            let collected = collect_package_resources(&package_root);
            for (kind, paths) in [
                ("extensions", collected.extensions),
                ("skills", collected.skills),
                ("prompts", collected.prompts),
                ("themes", collected.themes),
            ] {
                let patterns: Vec<String> = entry
                    .get(kind)
                    .and_then(Value::as_array)
                    .map(|entries| {
                        entries
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let filter = TopLevelResourceFilter::from_entries(&patterns);
                for path in paths {
                    let pattern = path
                        .strip_prefix(&package_root)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    if pattern.is_empty() {
                        continue;
                    }
                    rows.push(ConfigResource {
                        scope: scope_name,
                        source: source.clone(),
                        kind: kind.to_string(),
                        pattern,
                        enabled: filter.keeps(&path, &package_root),
                        path,
                    });
                }
            }
        }
    }
    rows
}

/// The machine-readable configuration (`--json`): scope, packages, and every
/// package resource with its effective state and its `--enable`/`--disable`
/// selector.
pub fn config_json(
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
    project_trusted: bool,
    local: bool,
) -> Value {
    json!({
        "cwd": cwd.to_string_lossy(),
        "writeScope": if local { "project" } else { "global" },
        "projectTrusted": project_trusted,
        "packages": config_packages(settings, agent_dir, cwd),
        "resources": config_resource_rows(settings, agent_dir, cwd, project_trusted)
            .iter()
            .map(ConfigResource::to_json)
            .collect::<Vec<_>>(),
    })
}

/// Split a `--enable`/`--disable` selector `<kind>:<pattern>`; the pattern is
/// the remainder (posix path, may itself contain `:`).
pub(super) fn parse_config_selector(selector: &str) -> crate::Result<(&'static str, String)> {
    let Some((kind, pattern)) = selector.split_once(':') else {
        return Err(anyhow::anyhow!(
            "Invalid resource selector \"{selector}\": expected <kind>:<pattern>"
        ));
    };
    let kind = CONFIG_RESOURCE_KINDS
        .iter()
        .copied()
        .find(|candidate| *candidate == kind)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid resource kind \"{kind}\": expected one of {}",
                CONFIG_RESOURCE_KINDS.join(", ")
            )
        })?;
    let pattern = pattern.replace('\\', "/");
    if pattern.is_empty() {
        return Err(anyhow::anyhow!(
            "Invalid resource selector \"{selector}\": the pattern is empty"
        ));
    }
    Ok((kind, pattern))
}

/// Write one package resource's `+pattern`/`-pattern` filter entry
/// (upstream `togglePackageResource`, config-selector.ts:586-643): the entry
/// for that pattern is replaced, the other filters and unknown object fields
/// survive, and an object left without filters collapses back to the string
/// form.
pub(super) fn set_package_resource_filter(
    settings: &mut SettingsManager,
    scope: SettingsScope,
    source: &str,
    kind: &str,
    pattern: &str,
    enabled: bool,
) -> crate::Result<()> {
    let mut packages = scope_packages(settings, scope);
    let index = packages
        .iter()
        .position(|entry| package_entry_source(entry) == source)
        .ok_or_else(|| anyhow::anyhow!("Package \"{source}\" is not configured in this scope"))?;
    let mut object = match &packages[index] {
        Value::Object(map) => map.clone(),
        Value::String(source) => {
            let mut map = serde_json::Map::new();
            map.insert("source".to_string(), Value::String(source.clone()));
            map
        }
        _ => {
            return Err(anyhow::anyhow!(
                "Package \"{source}\" has an unsupported settings entry"
            ))
        }
    };
    let mut entries: Vec<String> = object
        .get(kind)
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    // Replace the entry for this resource: a later `+`/`-` wins over every
    // earlier pattern for the same path (upstream filters the target string
    // after stripping any `!`/`+`/`-` prefix).
    entries.retain(|entry| {
        entry
            .strip_prefix(['!', '+', '-'])
            .unwrap_or(entry)
            .replace('\\', "/")
            != pattern
    });
    entries.push(format!("{}{}", if enabled { '+' } else { '-' }, pattern));
    object.insert(
        kind.to_string(),
        Value::Array(entries.into_iter().map(Value::String).collect()),
    );
    let has_filters = CONFIG_RESOURCE_KINDS
        .iter()
        .any(|known| object.get(*known).is_some());
    packages[index] = if has_filters {
        Value::Object(object)
    } else {
        Value::String(source.to_string())
    };
    persist_packages(settings, scope, packages)?;
    // `persist_field` only writes the file; refresh the in-memory snapshot so
    // the interactive loop (which recomputes the resource rows every
    // iteration) and the JSON output see the toggle immediately.
    settings.reload();
    Ok(())
}

/// One resource enable/disable request on the non-interactive writable
/// surface (the `pir package config --enable/--disable` flags).
#[derive(Clone, Copy, Debug)]
pub struct ConfigResourceToggle<'a> {
    /// The agent (global settings) directory.
    pub agent_dir: &'a Path,
    /// The project directory.
    pub cwd: &'a Path,
    /// Whether the project directory is trusted; a project-scope write
    /// without trust is refused.
    pub project_trusted: bool,
    /// Whether the toggle targets the project (`--local`) or the global
    /// settings scope.
    pub local: bool,
    /// The `<kind>:<pattern>` selector naming the resource.
    pub selector: &'a str,
    /// The owning package that disambiguates a pattern shared by several
    /// installed packages (upstream `--source`).
    pub source: Option<&'a str>,
    /// The requested state.
    pub enabled: bool,
}

/// Enabled/disable one package resource by selector (the non-interactive
/// writable surface). Returns the confirmation line the command prints.
pub fn set_config_resource_enabled(
    settings: &mut SettingsManager,
    toggle: ConfigResourceToggle<'_>,
) -> crate::Result<String> {
    let ConfigResourceToggle {
        agent_dir,
        cwd,
        project_trusted,
        local,
        selector,
        source,
        enabled,
    } = toggle;
    if local && !project_trusted {
        return Err(anyhow::anyhow!(
            "Project is not trusted. Use --approve to modify local resource config."
        ));
    }
    let (kind, pattern) = parse_config_selector(selector)?;
    let scope = if local {
        SettingsScope::Project
    } else {
        SettingsScope::Global
    };
    let scope_name = if local { "project" } else { "user" };
    let rows = config_resource_rows(settings, agent_dir, cwd, project_trusted);
    let candidates: Vec<&ConfigResource> = rows
        .iter()
        .filter(|row| {
            row.scope == scope_name
                && row.kind == kind
                && row.pattern == pattern
                && source.is_none_or(|wanted| row.source == wanted)
        })
        .collect();
    let target = match candidates.as_slice() {
        [target] => *target,
        [] => {
            return Err(anyhow::anyhow!(
                "No {kind} resource \"{pattern}\" is contributed by an installed {} package",
                if local { "project" } else { "user" }
            ))
        }
        _ => {
            let sources: Vec<String> = candidates
                .iter()
                .map(|candidate| redact_url_credentials(&candidate.source))
                .collect();
            return Err(anyhow::anyhow!(
                "Resource \"{kind}:{pattern}\" is ambiguous (provided by {}); pass --source <package>",
                sources.join(", ")
            ));
        }
    };
    let source = target.source.clone();
    let row_enabled = target.enabled;
    set_package_resource_filter(settings, scope, &source, kind, &pattern, enabled)?;
    // A no-op toggle (the requested state already holds) is still a valid
    // scripted call; the message states the resulting state either way.
    let _ = row_enabled;
    Ok(format!(
        "{} {kind} resource \"{pattern}\" for {} ({} settings)",
        if enabled { "Enabled" } else { "Disabled" },
        redact_url_credentials(&source),
        if local { "project" } else { "global" }
    ))
}

/// The line-oriented `pir config` selection (upstream `selectConfig` +
/// `ConfigSelectorComponent` reduced to the resource toggle the headless
/// command can drive): list the package resources, read one number per
/// iteration, write the same `+`/`-` filter the non-interactive surface
/// writes, and confirm each change. Empty input/`q` finishes.
pub fn run_config_interactive_with<R: BufRead, W: Write>(
    settings: &mut SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
    project_trusted: bool,
    local: bool,
    reader: &mut R,
    writer: &mut W,
) -> crate::Result<()> {
    let write_scope = if local { "project" } else { "user" };
    writeln!(
        writer,
        "Resource configuration ({} settings):",
        if local { "project" } else { "global" }
    )?;
    writeln!(writer, "  cwd: {}", cwd.display())?;
    loop {
        let rows = config_resource_rows(settings, agent_dir, cwd, project_trusted);
        if rows.is_empty() {
            writeln!(writer, "  No package resources to configure.")?;
            return Ok(());
        }
        writeln!(writer, "  Package resources:")?;
        for (index, row) in rows.iter().enumerate() {
            let editable = row.scope == write_scope;
            writeln!(
                writer,
                "    {:>3}. [{}] {} ({}, {}){}",
                index + 1,
                if row.enabled { "x" } else { " " },
                row.pattern,
                redact_url_credentials(&row.source),
                row.scope,
                if editable {
                    ""
                } else {
                    " — other scope, not writable here"
                }
            )?;
        }
        write!(writer, "Toggle resource number (Enter to finish): ")?;
        writer.flush()?;
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("q") {
            return Ok(());
        }
        let Ok(picked) = trimmed.parse::<usize>() else {
            writeln!(writer, "Invalid selection \"{trimmed}\".")?;
            continue;
        };
        let Some(target) = rows.get(picked.wrapping_sub(1)) else {
            writeln!(writer, "Invalid selection \"{trimmed}\".")?;
            continue;
        };
        if target.scope != write_scope {
            writeln!(
                writer,
                "This resource belongs to the {} scope; {} does not write it.",
                target.scope,
                if local { "--local" } else { "the global scope" }
            )?;
            continue;
        }
        let message = set_config_resource_enabled(
            settings,
            ConfigResourceToggle {
                agent_dir,
                cwd,
                project_trusted,
                local,
                selector: &target.selector(),
                source: Some(&target.source),
                enabled: !target.enabled,
            },
        )?;
        writeln!(writer, "  {message}")?;
    }
}
