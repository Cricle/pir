//! Package-management subcommands (upstream `src/package-manager-cli.ts`
//! subset): `pir install/remove/uninstall/update/list/config`.
//!
//! pir mirrors upstream `core/package-manager.ts` (`DefaultPackageManager`)
//! for the managed-source surface:
//!
//! - a *source* is a git URL (bare protocol URLs `https://…`, `ssh://…`,
//!   `git://…`, or the `git:`-prefixed shorthand `git:host/path` /
//!   `git:git@host:path`, with an optional `#ref`/`@ref` suffix), an
//!   `npm:<name>[@version]` registry package, or a local path;
//! - `install` clones git sources into `<agent-dir>/git/<host>/<path>`
//!   (project scope: `<cwd>/.pi/git/...`), installs npm sources with the
//!   configured `npmCommand` (default `npm`) into `<agent-dir>/npm`
//!   (project scope: `<cwd>/.pi/npm`; upstream `getNpmInstallRoot`,
//!   package-manager.ts:2085-2094), and records the source in the settings
//!   `packages` array (the upstream settings key, with an identity-matching
//!   entry replaced in place when it stores a different source form);
//! - `remove` drops the settings entry and the installed copy (git clone or
//!   `npm uninstall` in the scope root);
//! - `update` re-clones/pulls git packages at every scope they are configured
//!   at (user + project, upstream `update` matching per-scope identities) and
//!   refreshes non-pinned npm packages whose latest registry version is
//!   newer; `update --extensions`/`--extension <source>`/`--all` refresh the
//!   selected packages, `update --models` force-refreshes the remote model
//!   catalogs (upstream `refreshModelCatalogs`), and a target that includes
//!   `self`/`pi` (bare `update`, `--self`, `--all`, with or without
//!   `--force`) fails with the honest "cannot self-update" error instead of
//!   reporting success;
//! - cloned git packages with a `package.json` get their production
//!   dependencies installed with the configured npm command (upstream
//!   `installGit` → `getGitDependencyInstallArgs`); a missing npm binary
//!   degrades to a warning so the package still installs;
//! - package commands resolve project trust like upstream
//!   `createCommandSettingsManager`: an untrusted project's `.pi` settings
//!   are neither read nor written, `install/remove --local` and
//!   `config --local` require `--approve`, and `update` uses the saved trust
//!   decision only;
//! - `list` prints the installed-package listing; `config` prints/edits the
//!   package-RESOURCE surface: a line-oriented selector on a TTY (upstream
//!   `selectConfig` → `ConfigSelectorComponent`, reduced to the resource
//!   toggle), the read-only listing off a TTY, and the scriptable
//!   `--json`/`--enable/--disable <kind:pattern>` surface. A toggle writes the
//!   same `+pattern`/`-pattern` filter entry upstream's selector writes.
//!
//! Exit-code/text parity with upstream `handlePackageCommand`: missing
//! sources, unmatched removes, untrusted local writes, and command failures
//! all surface as errors (the CLI host prints `Error: …` and exits 1).
//!
//! Divergences from upstream: the full-screen `ConfigSelectorComponent`
//! (grouped tree, project inherit/load/unload cycling, live reload) is
//! replaced by the line-oriented toggle + scriptable flags, because the
//! subcommand runs before any interactive session exists; package extension
//! entry points (`pi` manifest / index files; upstream
//! `collectPackageResources`) are consumed for `config`'s resource rows but
//! `list` still reports the installed package directory only; npm/pnpm
//! self-update is not ported, and every npm/git child (including version
//! lookups) runs under a bounded deadline (`PIR_PACKAGE_COMMAND_TIMEOUT_MS`,
//! default 5 minutes) with the child killed on expiry.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use semver::{Version, VersionReq};
use serde_json::{json, Value};

use crate::config::settings::{SettingsManager, SettingsScope};

// ---------------------------------------------------------------------------
// Command surface
// ---------------------------------------------------------------------------

/// One parsed package command (upstream `PackageCommandOptions` subset).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageCommand {
    /// `pir install <source> [-l|--local]`
    Install { source: String, local: bool },
    /// `pir remove|uninstall <source> [-l|--local]`
    Remove { source: String, local: bool },
    /// `pir update [source|self|pi] [--models|--extensions|--all]`
    Update {
        target: UpdateTarget,
        /// Upstream `--force`: re-install the pi package even when it is up
        /// to date. pir cannot self-update, so a self-including target still
        /// fails honestly.
        force: bool,
        /// Bare `pir update` prints the skipped-extensions note
        /// (upstream `showExtensionsSkippedNote`).
        show_extensions_skipped_note: bool,
    },
    /// `pir list`
    List,
    /// `pir config [-l|--local] [--json] [--enable <kind:pattern>]
    /// [--disable <kind:pattern>] [--source <package>]`
    ///
    /// Without flags the command is interactive on a TTY (select → write
    /// settings → confirmation) and the read-only listing otherwise. `--json`
    /// prints the machine-readable resource state; `--enable`/`--disable`
    /// write the same `+pattern`/`-pattern` package filters the interactive
    /// selection writes, so the whole surface is scriptable. The flags are
    /// parsed by the CLI (`Command::Config`) and forwarded here.
    Config {
        /// Show the project-scope configuration (<cwd>/.pi/settings.json)
        local: bool,
        /// Print the resource configuration as JSON (non-interactive)
        json: bool,
        /// Enable one package resource; selector `<kind>:<pattern>`
        enable: Option<String>,
        /// Disable one package resource (same selector shape as `enable`)
        disable: Option<String>,
        /// Restrict an `enable`/`disable` write to one package source
        source: Option<String>,
    },
}

/// One `pir update` target (upstream `UpdateTarget`,
/// package-manager-cli.ts:526-584). Built by
/// `crate::coding_agent::cli::Cli::update_request`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateTarget {
    /// `pir update` / `pir update self|pi`: upstream updates the pi package
    /// itself; pir reports that the Rust binary cannot self-update.
    SelfUpdate,
    /// `pir update <source>`: refresh the identity-matched configured
    /// packages at every scope they are installed at (upstream
    /// `updateTarget { type: "extensions", source }`).
    Package(String),
    /// `pir update --extensions`: refresh every configured package in both
    /// scopes (upstream `updateTarget { type: "extensions" }`).
    Extensions,
    /// `pir update --models`: force-refresh the remote model catalogs
    /// (upstream `updateTarget { type: "models" }`).
    Models,
    /// `pir update --all` (and `pir update self --extensions`): refresh all
    /// configured packages, then the pi package itself.
    All,
}

impl From<crate::coding_agent::cli::UpdateRequest> for UpdateTarget {
    fn from(request: crate::coding_agent::cli::UpdateRequest) -> Self {
        use crate::coding_agent::cli::UpdateRequest;
        match request {
            UpdateRequest::SelfUpdate => Self::SelfUpdate,
            UpdateRequest::Package(source) | UpdateRequest::Extension(source) => {
                Self::Package(source)
            }
            UpdateRequest::Extensions => Self::Extensions,
            UpdateRequest::Models => Self::Models,
            UpdateRequest::All => Self::All,
        }
    }
}

/// The project-trust decision for one package command (upstream
/// `createCommandSettingsManager`, package-manager-cli.ts:773-812):
///
/// - `update` uses the SAVED trust decision only (`useSavedProjectTrustOnly`),
///   so `--approve` cannot make update read an untrusted project's settings;
/// - every other command resolves the usual way (explicit `--approve` /
///   `--no-approve` override, trust-requiring resources, save selection,
///   `defaultProjectTrust`); headless resolution never prompts.
fn package_project_trusted(
    command: &PackageCommand,
    agent_dir: &Path,
    cwd: &Path,
    trust_override: Option<bool>,
) -> bool {
    let store = crate::config::trust::ProjectTrustStore::new(agent_dir);
    if matches!(command, PackageCommand::Update { .. }) {
        return store.get(cwd).is_some_and(|entry| entry.decision);
    }
    let default_project_trust =
        SettingsManager::load(agent_dir, &cwd.join(".pi"), cwd, false).default_project_trust();
    matches!(
        crate::config::trust::resolve_project_trusted(
            cwd,
            &store,
            trust_override,
            default_project_trust,
            false,
        ),
        crate::config::trust::ProjectTrustResolution::Resolved(true)
    )
}

/// Run one package command; returns `Err` for every upstream exit-1 path
/// (missing source, unmatched remove, clone/npm failure, unmatched update,
/// untrusted project config write).
pub fn run_package_command(command: &PackageCommand) -> crate::Result<()> {
    run_package_command_with_trust(command, None)
}

/// [`run_package_command`] with the CLI's `--approve`/`--no-approve` override
/// (upstream `projectTrustOverride`).
pub fn run_package_command_with_trust(
    command: &PackageCommand,
    trust_override: Option<bool>,
) -> crate::Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let agent_dir = crate::coding_agent::context::agent_dir();
    let project_trusted = package_project_trusted(command, &agent_dir, &cwd, trust_override);
    // Untrusted projects' `.pi` settings are neither read nor written
    // (upstream `SettingsManager` guard): the manager owns both the load and
    // the write refusal.
    let mut settings = SettingsManager::load(&agent_dir, &cwd.join(".pi"), &cwd, project_trusted);

    match command {
        PackageCommand::Install { source, local } => {
            if *local && !project_trusted {
                return Err(anyhow::anyhow!(
                    "Project is not trusted. Use --approve to modify local package config."
                ));
            }
            install(&mut settings, source, *local, &agent_dir, &cwd)
        }
        PackageCommand::Remove { source, local } => {
            if *local && !project_trusted {
                return Err(anyhow::anyhow!(
                    "Project is not trusted. Use --approve to modify local package config."
                ));
            }
            remove(&mut settings, source, *local, &agent_dir, &cwd)
        }
        PackageCommand::Update {
            target,
            force,
            show_extensions_skipped_note,
        } => update(
            &settings,
            target,
            *force,
            *show_extensions_skipped_note,
            &agent_dir,
            &cwd,
        ),
        PackageCommand::List => list(&settings, &agent_dir, &cwd),
        PackageCommand::Config {
            local,
            json,
            enable,
            disable,
            source,
        } => {
            if *local && !project_trusted {
                return Err(anyhow::anyhow!(
                    "Project is not trusted. Use --approve to modify local resource config."
                ));
            }
            if let Some(selector) = enable {
                let message = set_config_resource_enabled(
                    &mut settings,
                    ConfigResourceToggle {
                        agent_dir: &agent_dir,
                        cwd: &cwd,
                        project_trusted,
                        local: *local,
                        selector,
                        source: source.as_deref(),
                        enabled: true,
                    },
                )?;
                // `--json` owns stdout: the confirmation is a diagnostic, so
                // a scripted consumer receives one parseable document.
                if *json {
                    eprintln!("{message}");
                } else {
                    println!("{message}");
                }
                if *json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&config_json(
                            &settings,
                            &agent_dir,
                            &cwd,
                            project_trusted,
                            *local
                        ))?
                    );
                }
                return Ok(());
            }
            if let Some(selector) = disable {
                let message = set_config_resource_enabled(
                    &mut settings,
                    ConfigResourceToggle {
                        agent_dir: &agent_dir,
                        cwd: &cwd,
                        project_trusted,
                        local: *local,
                        selector,
                        source: source.as_deref(),
                        enabled: false,
                    },
                )?;
                // See the `--enable` arm: no plain-text prefix in JSON mode.
                if *json {
                    eprintln!("{message}");
                } else {
                    println!("{message}");
                }
                if *json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&config_json(
                            &settings,
                            &agent_dir,
                            &cwd,
                            project_trusted,
                            *local
                        ))?
                    );
                }
                return Ok(());
            }
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&config_json(
                        &settings,
                        &agent_dir,
                        &cwd,
                        project_trusted,
                        *local
                    ))?
                );
                return Ok(());
            }
            // Upstream `selectConfig` opens the full-screen selector on a TTY.
            // pir's subcommand path runs before any TUI session exists, so the
            // equivalent line-oriented selection runs here; a non-TTY keeps
            // the read-only listing (CI/scripts have `--json`/`--enable`).
            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                let stdin = std::io::stdin();
                let stdout = std::io::stdout();
                let mut reader = stdin.lock();
                let mut writer = stdout.lock();
                return run_config_interactive_with(
                    &mut settings,
                    &agent_dir,
                    &cwd,
                    project_trusted,
                    *local,
                    &mut reader,
                    &mut writer,
                );
            }
            print_config(&settings, *local, &agent_dir, &cwd)
        }
    }
}

// ---------------------------------------------------------------------------
// Scope plumbing
// ---------------------------------------------------------------------------

fn scope_base_dir(local: bool, agent_dir: &Path, cwd: &Path) -> PathBuf {
    if local {
        cwd.join(".pi")
    } else {
        agent_dir.to_path_buf()
    }
}

fn git_install_root(local: bool, agent_dir: &Path, cwd: &Path) -> PathBuf {
    scope_base_dir(local, agent_dir, cwd).join("git")
}

/// Refuse install targets that escape the scope's install root (upstream
/// `resolveManagedPath`, package-manager.ts:2186-2193). Both parts are split
/// on `/` and `\` (a Windows `..\` must not slip through a `/`-only split)
/// and must be plain relative names: `..` segments, leading separators, and
/// drive-letter prefixes (`C:`) are rejected. The parser already filters
/// these shapes; this re-check covers hand-edited settings entries. Exposed
/// for the parity tests.
#[doc(hidden)]
pub fn scoped_git_target(root: &Path, host: &str, path: &str) -> crate::Result<PathBuf> {
    let target = root.join(host).join(path);
    let is_unsafe_part = |part: &str| {
        let bytes = part.as_bytes();
        let drive_prefixed =
            bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1) == Some(&b':');
        drive_prefixed
            || part.starts_with(['/', '\\'])
            || part.split(['/', '\\']).any(|segment| segment == "..")
    };
    if is_unsafe_part(host) || is_unsafe_part(path) {
        return Err(anyhow::anyhow!(
            "Refusing to use path outside package install root: {}",
            target.display()
        ));
    }
    Ok(target)
}

/// The `packages` array of one scope as raw JSON (`[]` when absent).
fn scope_packages(settings: &SettingsManager, scope: SettingsScope) -> Vec<Value> {
    let raw = match scope {
        SettingsScope::Global => &settings.global_raw,
        SettingsScope::Project => &settings.project_raw,
    };
    raw.get("packages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// The source string of one raw settings entry (string or `{source}` object).
fn package_entry_source(entry: &Value) -> String {
    match entry {
        Value::String(text) => text.clone(),
        Value::Object(map) => map
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    }
}

/// Whether a settings entry matches the input source (upstream
/// `packageSourcesMatch`: identity comparison against the entry's own scope).
fn entry_matches(
    entry: &Value,
    input: &str,
    scope: SettingsScope,
    agent_dir: &Path,
    cwd: &Path,
) -> bool {
    let entry_source = package_entry_source(entry);
    let base = match scope {
        SettingsScope::Project => cwd.join(".pi"),
        SettingsScope::Global => agent_dir.to_path_buf(),
    };
    sources_match(&entry_source, input, &base, cwd)
}

fn scope_base_dir_for(scope: SettingsScope, agent_dir: &Path, cwd: &Path) -> PathBuf {
    match scope {
        SettingsScope::Project => cwd.join(".pi"),
        SettingsScope::Global => agent_dir.to_path_buf(),
    }
}

/// Persist the packages array of one scope; surfaced load/write errors become
/// command errors (upstream exit 1).
fn persist_packages(
    settings: &mut SettingsManager,
    scope: SettingsScope,
    packages: Vec<Value>,
) -> crate::Result<()> {
    settings.persist_field(scope, "packages", Value::Array(packages));
    let errors = settings.drain_errors();
    if let Some(error) = errors.into_iter().next() {
        return Err(anyhow::anyhow!(
            "settings {}: {}",
            error.scope_name(),
            error.message
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Install / remove / update
// ---------------------------------------------------------------------------

fn install(
    settings: &mut SettingsManager,
    source: &str,
    local: bool,
    agent_dir: &Path,
    cwd: &Path,
) -> crate::Result<()> {
    if source.trim().is_empty() {
        return Err(anyhow::anyhow!("Missing install source."));
    }
    let scope = if local {
        SettingsScope::Project
    } else {
        SettingsScope::Global
    };
    let base = scope_base_dir(local, agent_dir, cwd);
    // Serialize with other pir processes installing/removing in this scope.
    // Explicit commands wait up to the full command deadline (the user asked
    // for a synchronous install); a session-level cache is not enough
    // because the competing writer may be another process.
    let _install_lock = acquire_package_install_lock(&base, package_command_timeout())?;
    match parse_source(source) {
        ParsedSource::Npm(npm) => install_npm(&npm, local, settings, agent_dir, cwd)?,
        ParsedSource::Git {
            host,
            path,
            url,
            git_ref,
        } => {
            let install_root = git_install_root(local, agent_dir, cwd);
            let target = scoped_git_target(&install_root, &host, &path)?;
            // Upstream `installGit` prepares the git root (and its
            // `.gitignore`) before cloning; project scope installs under
            // `<cwd>/.pi/git`.
            ensure_git_ignore(&install_root)?;
            git_checkout(&url, &target, git_ref.as_deref(), settings, false)?;
        }
        ParsedSource::Local { path } => {
            let resolved = resolve_cli_local_path(&path, cwd);
            if !resolved.exists() {
                return Err(anyhow::anyhow!(
                    "Path does not exist: {}",
                    resolved.display()
                ));
            }
        }
    }
    // Record the source (upstream `installAndPersist` → `addSourceToSettings`,
    // package-manager.ts:832-861): an identity-matching entry whose stored
    // source differs is replaced in place (`npm:foo@1` → `npm:foo@2`), else
    // the normalized source is appended.
    let mut packages = scope_packages(settings, scope);
    let normalized = normalized_source_string(source, &base, cwd);
    let match_index = packages.iter().position(|entry| {
        let entry_source = package_entry_source(entry);
        !entry_source.is_empty() && sources_match(&entry_source, source, &base, cwd)
    });
    match match_index {
        Some(index) => {
            if package_entry_source(&packages[index]) != normalized {
                packages[index] = match packages[index].clone() {
                    Value::Object(mut map) => {
                        map.insert("source".to_owned(), json!(normalized));
                        Value::Object(map)
                    }
                    _ => json!(normalized),
                };
            }
        }
        None => packages.push(json!(normalized)),
    }
    persist_packages(settings, scope, packages)?;
    println!("Installed {}", redact_url_credentials(source));
    warm_installed_source(source, local, agent_dir, cwd);
    Ok(())
}

/// Compile a freshly installed package's extension graph to QuickJS bytecode.
///
/// Install is the one moment the package's entry points are known and the
/// cost belongs to the install, not to the next session: without this the
/// first `pir` start pays SWC + engine compile for every module, and only the
/// second start reads bytecode. The pass never executes plugin code
/// (`Module::declare` compiles only) and never fails an install — its own
/// budget and `PIR_EXT_WARM=0` are documented in
/// [`crate::extensions::warm`].
#[cfg(feature = "extensions")]
fn warm_installed_source(source: &str, local: bool, agent_dir: &Path, cwd: &Path) {
    let Some(package_root) = installed_package_root_of(source, local, agent_dir, cwd) else {
        return;
    };
    let resources = collect_package_resources(&package_root);
    if resources.extensions.is_empty() {
        return;
    }
    if let Some(line) = crate::extensions::warm::warm_and_report(&resources.extensions) {
        println!("{line}");
    }
}

/// No-op without the `extensions` feature: there is no bytecode cache to feed.
#[cfg(not(feature = "extensions"))]
fn warm_installed_source(_source: &str, _local: bool, _agent_dir: &Path, _cwd: &Path) {}

/// The installed package root for a just-installed source.
///
/// Mirrors the install targets above rather than going through
/// `installed_path_of`'s settings probe: the package was installed by this
/// command at a path derived from `source` alone, so the legacy-global fallback
/// and the settings re-read are not part of this answer.
#[cfg(feature = "extensions")]
fn installed_package_root_of(
    source: &str,
    local: bool,
    agent_dir: &Path,
    cwd: &Path,
) -> Option<PathBuf> {
    let base = scope_base_dir(local, agent_dir, cwd);
    match parse_source(source) {
        ParsedSource::Npm(npm) => {
            if !npm_install_name_is_safe(&npm.name) {
                return None;
            }
            Some(base.join("npm").join("node_modules").join(&npm.name))
        }
        ParsedSource::Git { host, path, .. } => Some(base.join("git").join(host).join(path)),
        ParsedSource::Local { path } => {
            let from_base = local_path_from_base(&path, &base);
            if from_base.exists() {
                return Some(from_base);
            }
            Some(resolve_cli_local_path(&path, cwd))
        }
    }
    .filter(|path| path.is_dir())
}

fn remove(
    settings: &mut SettingsManager,
    source: &str,
    local: bool,
    agent_dir: &Path,
    cwd: &Path,
) -> crate::Result<()> {
    if source.trim().is_empty() {
        return Err(anyhow::anyhow!("Missing remove source."));
    }
    let scope = if local {
        SettingsScope::Project
    } else {
        SettingsScope::Global
    };
    // Serialize with installs/removals in this scope (npm uninstall and the
    // clone deletion must not race another process's install of the same
    // package).
    let base = scope_base_dir(local, agent_dir, cwd);
    let _install_lock = acquire_package_install_lock(&base, package_command_timeout())?;
    // Validate the settings entry BEFORE touching the installed copy: a
    // source that matches nothing in this scope must fail without
    // uninstalling a package that may belong to the other scope (or to
    // another project's shared global root).
    let packages = scope_packages(settings, scope);
    let kept: Vec<Value> = packages
        .iter()
        .filter(|entry| !entry_matches(entry, source, scope, agent_dir, cwd))
        .cloned()
        .collect();
    if kept.len() == packages.len() {
        // Upstream `removeAndPersist` → "No matching package found for …".
        return Err(anyhow::anyhow!("No matching package found for {source}"));
    }
    // Upstream `removeAndPersist` (package-manager.ts:1085-1088) removes the
    // installed copy before the settings entry; the npm arm uninstalls from
    // the scope root (a missing root is a no-op).
    if let ParsedSource::Npm(npm) = parse_source(source) {
        uninstall_npm(&npm, local, settings, agent_dir, cwd)?;
    }
    // Delete the cloned files for git sources (upstream `removeGit`).
    if let ParsedSource::Git { host, path, .. } = parse_source(source) {
        if let Ok(target) =
            scoped_git_target(&git_install_root(local, agent_dir, cwd), &host, &path)
        {
            if target.exists() {
                let _ = std::fs::remove_dir_all(&target);
            }
        }
    }
    persist_packages(settings, scope, kept)?;
    println!("Removed {}", redact_url_credentials(source));
    Ok(())
}

fn update(
    settings: &SettingsManager,
    target: &UpdateTarget,
    force: bool,
    show_extensions_skipped_note: bool,
    agent_dir: &Path,
    cwd: &Path,
) -> crate::Result<()> {
    match target {
        UpdateTarget::Models => update_model_catalogs(agent_dir),
        UpdateTarget::SelfUpdate => {
            // Upstream bare `update` / `update self` reports the skipped
            // extension refresh (showExtensionsSkippedNote) before the
            // self-update attempt.
            if show_extensions_skipped_note {
                println!(
                    "Extensions are skipped. Run pir update --extensions to update extensions."
                );
            }
            self_update_unavailable(force)
        }
        UpdateTarget::Extensions => {
            let updated = update_all_sources(settings, agent_dir, cwd)?;
            print_update_summary(&updated, None);
            Ok(())
        }
        UpdateTarget::All => {
            let updated = update_all_sources(settings, agent_dir, cwd)?;
            print_update_summary(&updated, None);
            // Upstream updates the pi package itself after the extensions;
            // the Rust binary has no self-update path, so this remains a real
            // failure instead of a silent success.
            self_update_unavailable(force)
        }
        UpdateTarget::Package(source) => {
            let matched = matched_configured_sources(settings, source, agent_dir, cwd);
            if matched.is_empty() {
                // Upstream `update(source)` throws when no configured package
                // matches (`buildNoMatchingPackageMessage`).
                let mut entries = scope_packages(settings, SettingsScope::Global);
                entries.extend(scope_packages(settings, SettingsScope::Project));
                return Err(anyhow::anyhow!(
                    "{}",
                    no_matching_package_message(source, &entries)
                ));
            }
            let mut updated: Vec<UpdatedPackage> = Vec::new();
            for (configured, local) in matched {
                if let Some(package) =
                    update_configured_source(settings, &configured, local, agent_dir, cwd)?
                {
                    updated.push(package);
                }
            }
            // Upstream `update(source)` reports the SAME summary as the
            // bare/--extensions run, qualified by the source
            // ("<source> is already up to date" / "Updated N packages").
            print_update_summary(&updated, Some(source));
            Ok(())
        }
    }
}

/// The honest self-update failure (upstream `printSelfUpdateUnavailable`,
/// package-manager-cli.ts:634-648): a Rust binary installed by cargo, a
/// distro package, or a source checkout has no self-update path. `--force`
/// does not change that, so both paths fail non-zero with the instruction
/// instead of the old silent success.
fn self_update_unavailable(_force: bool) -> crate::Result<()> {
    let executable = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_owned());
    Err(anyhow::anyhow!(
        "pir cannot self-update this installation.\n\
         Update pir using the package manager, wrapper, or source checkout that provides this installation.\n\n\
         Location of pir executable: {executable}"
    ))
}

/// Refresh every configured package in both scopes (upstream
/// `update(undefined)` matching all entries, package-manager.ts:1090-1115).
fn update_all_sources(
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
) -> crate::Result<Vec<UpdatedPackage>> {
    let mut updated = Vec::new();
    for (local, scope) in [
        (false, SettingsScope::Global),
        (true, SettingsScope::Project),
    ] {
        for entry in scope_packages(settings, scope) {
            let entry_source = package_entry_source(&entry);
            if entry_source.is_empty() {
                continue;
            }
            if let Some(package) =
                update_configured_source(settings, &entry_source, local, agent_dir, cwd)?
            {
                updated.push(package);
            }
        }
    }
    Ok(updated)
}

/// One package an update run actually moved (upstream `UpdatedPackage`: the
/// `updatedPackages` list the CLI summarises, package-manager-cli.ts:1148-1168).
impl UpdatedPackage {
    /// `#[doc(hidden)] pub`: a fixture constructor for
    /// `tests/suites/cli_package_install.rs` (the repo keeps tests out of
    /// `src/`), so the summary formatter is asserted without a registry.
    #[doc(hidden)]
    pub fn for_tests(message: &str) -> Self {
        let message = message.to_owned();
        let source = message
            .split_once(" @")
            .or_else(|| message.split_once(" ->"))
            .map(|(head, _)| head.to_owned())
            .unwrap_or_else(|| message.clone());
        Self {
            source: redact_url_credentials(&source),
            message: redact_url_credentials(&message),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatedPackage {
    /// The configured source, credentials redacted for display.
    source: String,
    /// The message line: `"<source> already up to date"` is NOT collected —
    /// only real moves are (upstream pushes only changed entries).
    message: String,
}

/// Report an update run exactly as upstream `package-manager-cli.ts:1148-1168`
/// does: offline says so, a run that changed nothing but warned says so, a run
/// that checked and found nothing new says "already up to date", and a run
/// that changed something lists every change. Claiming "up to date" before the
/// check even ran (the old generic `Updated packages` line) read as success
/// when nothing had been verified.
///
/// `#[doc(hidden)] pub`: the four states are asserted directly by
/// `tests/suites/package_manager_units.rs` (the repo keeps tests out of `src/`).
#[doc(hidden)]
pub fn print_update_summary(updated: &[UpdatedPackage], source: Option<&str>) {
    for line in update_summary_lines(updated, source) {
        println!("{line}");
    }
}

/// [`print_update_summary`]'s lines, without the printing: the pure shape the
/// test asserts.
#[doc(hidden)]
pub fn update_summary_lines(updated: &[UpdatedPackage], source: Option<&str>) -> Vec<String> {
    let qualifier = source.map(redact_url_credentials);
    if crate::config::env::is_offline() {
        return vec!["Skipped package updates (offline mode)".to_owned()];
    }
    if updated.is_empty() {
        return vec![match qualifier {
            Some(source) => format!("{source} is already up to date"),
            None => "Packages are already up to date".to_owned(),
        }];
    }
    let count = updated.len();
    let mut lines = vec![format!(
        "Updated {count} package{}:",
        if count == 1 { "" } else { "s" }
    )];
    lines.extend(
        updated
            .iter()
            .map(|package| format!("  {}", package.message)),
    );
    lines
}

/// The configured entries whose source identity matches `source`, in both
/// scopes (upstream `update(source)`'s identity matching,
/// package-manager.ts:1090-1110).
fn matched_configured_sources(
    settings: &SettingsManager,
    source: &str,
    agent_dir: &Path,
    cwd: &Path,
) -> Vec<(String, bool)> {
    let mut matched: Vec<(String, bool)> = Vec::new();
    for (local, scope) in [
        (false, SettingsScope::Global),
        (true, SettingsScope::Project),
    ] {
        let base = scope_base_dir_for(scope, agent_dir, cwd);
        for entry in scope_packages(settings, scope) {
            let entry_source = package_entry_source(&entry);
            if !entry_source.is_empty() && sources_match(&entry_source, source, &base, cwd) {
                matched.push((entry_source, local));
            }
        }
    }
    matched
}

/// Refresh one configured package at its scope (upstream
/// `updateConfiguredSources`, package-manager.ts:1119-1204): unpinned npm
/// packages reinstall when a newer registry version exists, git checkouts
/// re-pull (pinned refs reconcile an existing clone), local paths have
/// nothing to refresh. Offline mode skips the network work (upstream
/// `isOfflineModeEnabled`).
fn update_configured_source(
    settings: &SettingsManager,
    entry_source: &str,
    local: bool,
    agent_dir: &Path,
    cwd: &Path,
) -> crate::Result<Option<UpdatedPackage>> {
    if crate::config::env::is_offline() {
        return Ok(None);
    }
    // One package at a time across processes; `update_all_sources` loops over
    // several entries and each acquires the scope lock for its own refresh.
    let base_dir = scope_base_dir(local, agent_dir, cwd);
    let _install_lock = acquire_package_install_lock(&base_dir, package_command_timeout())?;
    match parse_source(entry_source) {
        ParsedSource::Npm(npm) => {
            ensure_safe_npm_name(&npm.name)?;
            // Pinned npm versions are fixed (upstream package-manager.ts:1132-1137).
            if npm.pinned {
                return Ok(None);
            }
            let check = should_update_npm(&npm, local, settings, agent_dir, cwd);
            if !check.should_update {
                return Ok(None);
            }
            // `updateNpmBatch`: `<name>@latest` for unpinned unversioned
            // sources, the configured spec otherwise.
            let spec = if npm.version.is_some() {
                npm.spec.clone()
            } else {
                format!("{}@latest", npm.name)
            };
            let install_root = npm_install_root(local, agent_dir, cwd);
            ensure_npm_project(&install_root)?;
            let (command, args) = npm_command_parts(settings)?;
            let package_manager = package_manager_name(&command, &args)?;
            let install_args =
                npm_install_args(&package_manager, std::slice::from_ref(&spec), &install_root);
            run_command(&command, &npm_argv(args, install_args), None)?;
            // npm can resolve stale registry metadata after a publish and
            // install the old version without an error; warn when the
            // announced update did not change the installed version
            // (upstream `reportUnchangedNpmUpdates`, package-manager.ts:1264-1289,
            // #11571).
            if let (Some(before), Some(target)) = (&check.installed_version, &check.target_version)
            {
                let after = managed_npm_install_path(&npm.name, local, agent_dir, cwd)
                    .and_then(|path| installed_npm_version(&path));
                if after.as_deref() == Some(before.as_str()) {
                    println!(
                        "{entry_source} is still {before} (registry reports {target}); npm registry metadata may be stale, try again in a few minutes"
                    );
                }
            }
            warm_installed_source(entry_source, local, agent_dir, cwd);
            let display = redact_url_credentials(entry_source);
            let message = match (&check.installed_version, &check.target_version) {
                (Some(from), Some(to)) => format!("{display} {from} -> {to}"),
                (None, Some(to)) => format!("{display} -> {to}"),
                _ => display.clone(),
            };
            Ok(Some(UpdatedPackage {
                source: display,
                message,
            }))
        }
        ParsedSource::Git {
            host,
            path,
            url,
            git_ref,
        } => {
            // Re-pull the checkout at its own scope (upstream `updateGit`
            // per entry scope); `git_checkout` re-syncs an existing checkout
            // and clones when it is missing.
            let install_root = git_install_root(local, agent_dir, cwd);
            let checkout = scoped_git_target(&install_root, &host, &path)?;
            ensure_git_ignore(&install_root)?;
            // Upstream records `from`/`to` HEADs and only counts a git entry as
            // updated when they differ (package-manager.ts:1178-1196), so a
            // re-pull that changed nothing never claims an update.
            let from = git_head(&checkout);
            git_checkout(&url, &checkout, git_ref.as_deref(), settings, false)?;
            warm_installed_source(entry_source, local, agent_dir, cwd);
            let to = git_head(&checkout);
            let display = redact_url_credentials(entry_source);
            match (from, to) {
                (Some(from), Some(to)) if from != to => Ok(Some(UpdatedPackage {
                    source: display.clone(),
                    message: format!("{display} {from} -> {to}"),
                })),
                _ => Ok(None),
            }
        }
        // Local-path sources are not update candidates (upstream
        // `updateConfiguredSources` collects npm and git entries only).
        ParsedSource::Local { .. } => Ok(None),
    }
}

/// Overall deadline for the `update --models` catalog refresh (upstream
/// `refreshModelCatalogs`, package-manager-cli.ts:605-631).
const MODEL_CATALOG_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// The bare upstream-style message of a strict-refresh error: the typed
/// [`AiError`] variant prefixes are stripped so the aggregate reads
/// `provider: Model catalog request failed for …` exactly like upstream
/// `error.message` (package-manager-cli.ts:625-627).
fn strict_refresh_error_text(error: &pir_ai_types::error::AiError) -> String {
    match error {
        pir_ai_types::error::AiError::NonRetryable(message)
        | pir_ai_types::error::AiError::Http(message) => message.clone(),
        _ => error.to_string(),
    }
}

/// Whether one provider has a resolvable credential: a stored `auth.json`
/// entry (upstream `readCredential`) or a set env API key (upstream
/// `envApiKeyAuth.resolve`). Upstream gates the network refresh of every
/// provider on `resolveRefreshCredential` returning a credential and skips
/// the provider silently otherwise (packages/ai/src/models.ts:581-583).
fn provider_credential_configured(agent_dir: &Path, provider_id: &str) -> bool {
    let storage = crate::ai::auth::FileAuthStorage::new(agent_dir.join("auth.json"));
    if storage
        .read_stored(provider_id)
        .map(|credential| credential.is_some())
        .unwrap_or(false)
    {
        return true;
    }
    crate::ai::auth::env_api_keys::all()
        .iter()
        .any(|(id, env_vars)| {
            *id == provider_id
                && env_vars.iter().any(|env_var| {
                    std::env::var(env_var)
                        .ok()
                        .is_some_and(|value| !value.trim().is_empty())
                })
        })
}

/// `pir update --models` (upstream `refreshModelCatalogs`,
/// package-manager-cli.ts:605-631): force-refresh every built-in catalog
/// provider's remote overlay (the same per-provider request the installed
/// [`crate::ai::providers::RemoteCatalogOverlay`]s run on their 4h cadence)
/// under a 15s overall deadline, using the strict refresh mode
/// ([`crate::ai::providers::RemoteCatalogOverlay::refresh_once_strict`]):
/// non-OK statuses (except 404/501, which skip) and transport errors
/// aggregate per provider into the upstream error text
/// `Could not refresh model catalogs: {provider}: {error}; …`.
///
/// Providers without a resolvable credential are skipped silently (upstream
/// `resolveRefreshCredential` gate, models.ts:581-583).
///
/// Each overlay is built with the provider's built-in personalizer
/// ([`crate::ai::providers::RemoteCatalogOverlay::new_with_provider_personalizer`],
/// upstream `withPersonalizedCatalog`), so the strict refresh applies the
/// same OpenRouter key-based personalization as the session-runtime install
/// path.
///
/// pir difference: the catalog base URL is overridable with
/// `PI_CATALOG_BASE_URL` (a pir feature; upstream hardcodes `https://pi.dev`
/// here as everywhere else). Public for tests/.
#[doc(hidden)]
pub fn update_model_catalogs(agent_dir: &Path) -> crate::Result<()> {
    update_model_catalogs_in(
        agent_dir,
        std::env::var("PI_CATALOG_BASE_URL").ok().as_deref(),
    )
}

/// [`update_model_catalogs`] with the catalog base URL supplied by the caller
/// instead of read from `PI_CATALOG_BASE_URL`. `None` means "use the default
/// endpoint"; an embedder or a test that owns its inputs states the override as
/// an argument, so two concurrent refreshes in one process cannot redirect each
/// other's catalog requests.
#[doc(hidden)]
pub fn update_model_catalogs_in(agent_dir: &Path, catalog_base: Option<&str>) -> crate::Result<()> {
    use crate::ai::provider::ProviderRegistry;
    use crate::ai::providers::{RemoteCatalogOverlay, RemoteCatalogOverlayConfig};
    use std::sync::Arc;

    // Offline mode wins over an explicit refresh: the flag is documented to
    // disable network operations process-wide.
    if crate::config::env::is_offline() {
        println!("Offline mode: skipped model catalog refresh");
        return Ok(());
    }
    let base = catalog_base
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| crate::ai::providers::REMOTE_CATALOG_DEFAULT_BASE_URL.to_string());
    let agent_dir = agent_dir.to_path_buf();
    let outcome = block_on_model_refresh(async move {
        // Upstream refreshes every provider concurrently (`Promise.all`,
        // packages/ai/src/models.ts:552-585); the overall 15s deadline then
        // bounds the slowest provider rather than the sum.
        let refresh = async {
            let registry = Arc::new(ProviderRegistry::default());
            let mut handles = Vec::new();
            for (provider_id, _) in crate::ai::providers::catalog::CATALOG_FILES {
                // Upstream credential gate (models.ts:581-583): a provider
                // whose credential cannot be resolved is skipped silently.
                if !provider_credential_configured(&agent_dir, provider_id) {
                    continue;
                }
                let config = RemoteCatalogOverlayConfig {
                    provider_id: (*provider_id).to_string(),
                    catalog_url: format!(
                        "{base}/api/models/providers/{provider_id}?types=chat,image,classifier"
                    ),
                    agent_dir: agent_dir.clone(),
                    interval: None,
                };
                let Ok(overlay) = RemoteCatalogOverlay::new_with_provider_personalizer(
                    config,
                    Arc::clone(&registry),
                ) else {
                    continue;
                };
                let provider_id = (*provider_id).to_string();
                handles.push(tokio::spawn(async move {
                    let result = Arc::new(overlay).refresh_once_strict().await;
                    (provider_id, result)
                }));
            }
            let mut errors: Vec<(String, String)> = Vec::new();
            for handle in handles {
                match handle.await {
                    Ok((_provider_id, Ok(_updated))) => {}
                    Ok((provider_id, Err(error))) => {
                        errors.push((provider_id, strict_refresh_error_text(&error)))
                    }
                    Err(error) => errors.push(("refresh".to_string(), error.to_string())),
                }
            }
            errors
        };
        match tokio::time::timeout(MODEL_CATALOG_REFRESH_TIMEOUT, refresh).await {
            Ok(errors) => Err(errors),
            Err(_elapsed) => Ok(()),
        }
    })?;
    match outcome {
        // The overall deadline elapsed (upstream "Model catalog refresh
        // timed out.").
        Ok(()) => Err(anyhow::anyhow!("Model catalog refresh timed out.")),
        Err(errors) if !errors.is_empty() => {
            let details = errors
                .iter()
                .map(|(provider, error)| format!("{provider}: {error}"))
                .collect::<Vec<_>>()
                .join("; ");
            Err(anyhow::anyhow!(
                "Could not refresh model catalogs: {details}"
            ))
        }
        Err(_) => {
            println!("Model catalogs refreshed");
            Ok(())
        }
    }
}

/// Drive the model-catalog refresh future to completion from a sync command
/// path that may already be inside the process runtime.
///
/// `pir update --models` is dispatched from the async `run()` body, so a
/// plain nested `Runtime::block_on` would panic ("Cannot start a runtime from
/// within a runtime"). When a runtime is current, the future runs on a
/// dedicated thread with its own runtime (never blocking the host executor's
/// scheduler); outside any runtime a small runtime is built in place.
fn block_on_model_refresh<F>(future: F) -> crate::Result<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        return std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map(|runtime| runtime.block_on(future))
        })
        .join()
        .map_err(|_| anyhow::anyhow!("model catalog refresh worker panicked"))?
        .map_err(|error| anyhow::anyhow!("Model catalog refresh could not start: {error}"));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| anyhow::anyhow!("Model catalog refresh could not start: {error}"))?;
    Ok(runtime.block_on(future))
}

/// Clone (or re-sync) a git source into `target`. A pinned `reference` is
/// checked out after the clone, then the package's npm dependencies are
/// installed when it has a `package.json` (upstream `installGit`,
/// package-manager.ts:1900-1944); an existing checkout is re-synced and
/// missing dependencies are repaired. A failed fresh install removes the
/// partial clone (upstream's catch block).
/// The checkout's current HEAD commit (`git rev-parse HEAD`), or `None` for a
/// missing checkout / unreadable repository (upstream `getGitHead`,
/// package-manager.ts:1179-1190). Used to report an update only when the HEAD
/// actually moved.
fn git_head(checkout: &Path) -> Option<String> {
    if !checkout.join(".git").exists() {
        return None;
    }
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(checkout)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let head = String::from_utf8(output.stdout).ok()?;
    let head = head.trim();
    (!head.is_empty()).then(|| head.to_owned())
}

fn git_checkout(
    url: &str,
    target: &Path,
    reference: Option<&str>,
    settings: &SettingsManager,
    quiet: bool,
) -> crate::Result<()> {
    if target.exists() {
        if target.join(".git").exists() {
            sync_git_checkout(target, reference)?;
            return repair_missing_git_dependencies(target, settings, quiet);
        }
        // Never delete a pre-existing directory that is not a checkout: it may
        // be a user tree or a clone another process is still producing.
        return Err(anyhow::anyhow!(
            "Cannot install {}: {} already exists and is not a git checkout",
            redact_url_credentials(url),
            target.display()
        ));
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Clone into a private staging directory and move it into place only after
    // the checkout and its dependency install succeeded. A crash or failure
    // therefore never leaves a half-populated managed checkout, and a
    // concurrent process that installs the same source first keeps its tree
    // instead of having it deleted by our cleanup.
    let Some(parent) = target.parent() else {
        return Err(anyhow::anyhow!(
            "Cannot install {}: {} has no parent directory",
            redact_url_credentials(url),
            target.display()
        ));
    };
    let target_name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "checkout".to_owned());
    static STAGE_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let staging = parent.join(format!(
        ".{target_name}.pir-clone-{}-{}",
        std::process::id(),
        STAGE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let staged = (|| -> crate::Result<()> {
        run_git(&["clone", url, &staging.display().to_string()])?;
        if let Some(reference) = reference {
            run_git(&["-C", &staging.display().to_string(), "checkout", reference])?;
        }
        install_git_dependencies_impl(&staging, settings, quiet)
    })();
    if let Err(error) = staged {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    match std::fs::rename(&staging, target) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            // Another process may have completed the same checkout while we
            // were staging ours (its directory appeared first): keep it.
            if target.join(".git").exists() {
                return Ok(());
            }
            Err(anyhow::anyhow!(
                "Cannot install {}: cannot move it into {}: {error}",
                redact_url_credentials(url),
                target.display()
            ))
        }
    }
}

/// Bring an existing checkout to its configured state (upstream
/// `ensureGitRef`): a pinned ref is fetched and hard-reset to its commit; an
/// unpinned checkout fast-forwards its current branch.
fn sync_git_checkout(target: &Path, reference: Option<&str>) -> crate::Result<()> {
    let dir = target.display().to_string();
    match reference {
        Some(reference) => {
            run_git(&["-C", &dir, "fetch", "origin", reference])?;
            run_git(&[
                "-C",
                &dir,
                "reset",
                "--hard",
                &format!("{reference}^{{commit}}"),
            ])
        }
        None => run_git(&["-C", &dir, "pull", "--ff-only"]),
    }
}

/// The dependency-install argv for a cloned git package (upstream
/// `getGitDependencyInstallArgs`, package-manager.ts:1915-1937): production
/// dependencies only, without installing or solving host-provided pi peers,
/// and without npm's audit/fund advice (upstream #11469). Exposed for the
/// parity tests.
#[doc(hidden)]
pub fn git_dependency_install_args(package_manager: &str) -> Vec<String> {
    let args: &[&str] = match package_manager {
        "bun" => &["install", "--omit=dev", "--omit=peer"],
        "pnpm" => &[
            "install",
            "--prod",
            "--config.auto-install-peers=false",
            "--config.strict-peer-dependencies=false",
            "--config.strict-dep-builds=false",
        ],
        "npm" => &[
            "install",
            "--omit=dev",
            "--legacy-peer-deps",
            "--no-audit",
            "--no-fund",
        ],
        _ => &["install"],
    };
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

/// Install a cloned git package's dependencies with the configured npm
/// command (upstream `installGit`'s `package.json` arm,
/// package-manager.ts:1942-1944). A missing npm binary degrades to a warning:
/// the extension is still installed, matching the task's "no npm in the
/// environment" fallback. Exposed for the parity tests.
#[doc(hidden)]
pub fn install_git_dependencies(target: &Path, settings: &SettingsManager) -> crate::Result<()> {
    install_git_dependencies_impl(target, settings, false)
}

/// [`install_git_dependencies`] with the startup resolver's output mode:
/// `quiet` captures the child instead of inheriting its stdout, so an
/// RPC/JSON host's protocol stream stays clean.
fn install_git_dependencies_impl(
    target: &Path,
    settings: &SettingsManager,
    quiet: bool,
) -> crate::Result<()> {
    if !target.join("package.json").is_file() {
        return Ok(());
    }
    let (command, args) = npm_command_parts(settings)?;
    let package_manager = package_manager_name(&command, &args)?;
    let argv = npm_argv(args, git_dependency_install_args(&package_manager));
    let installed = if quiet {
        run_command_capture_allow_missing(&command, &argv, Some(target))?.is_some()
    } else {
        run_command_allow_missing(&command, &argv, Some(target))?
    };
    if !installed {
        eprintln!(
            "Warning: cannot install dependencies for {}: `{command}` was not found on PATH. The package may fail to load.",
            target.display()
        );
    }
    Ok(())
}

/// Whether a cloned git package declares dependencies that are not present
/// under `node_modules` (upstream `hasMissingGitDependencies`,
/// package-manager.ts:1984-2012). Exposed for the parity tests.
#[doc(hidden)]
pub fn git_package_has_missing_dependencies(target: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(target.join("package.json")) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return false;
    };
    let Some(dependencies) = manifest.get("dependencies").and_then(Value::as_object) else {
        return false;
    };
    let node_modules = target.join("node_modules");
    dependencies.keys().any(|name| {
        // Upstream's `resolve(...).startsWith(nodeModules + sep)` guard: a
        // dependency name may not escape the package directory.
        if name.is_empty()
            || name.starts_with(['/', '\\'])
            || name.split(['/', '\\']).any(|segment| segment == "..")
        {
            return false;
        }
        !node_modules.join(name).exists()
    })
}

/// Reinstall dependencies a synced checkout is missing (upstream
/// `repairMissingGitDependencies`, package-manager.ts:1993-1995). Called after
/// an update re-sync, so a dependency added by a new revision is installed.
fn repair_missing_git_dependencies(
    target: &Path,
    settings: &SettingsManager,
    quiet: bool,
) -> crate::Result<()> {
    if git_package_has_missing_dependencies(target) {
        install_git_dependencies_impl(target, settings, quiet)?;
    }
    Ok(())
}

/// Redact URL userinfo (`scheme://user:secret@host`) from child-tool output.
/// Git echoes the clone URL in some failures (`repository 'https://user:token@host/x' not found`),
/// and a git source may embed a credential; the message is also cached and
/// replayed as a startup warning, so it must not carry the secret.
/// `#[doc(hidden)]` so the parity tests can pin the rule.
#[doc(hidden)]
pub fn redact_url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("://") {
        let (prefix, after_scheme) = rest.split_at(index + 3);
        out.push_str(prefix);
        let authority_end = after_scheme
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '/' | '\'' | '"' | ')' | '>' | '<'))
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("***");
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
        rest = &after_scheme[authority_end..];
    }
    out.push_str(rest);
    out
}

fn run_git(args: &[&str]) -> crate::Result<()> {
    let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let output = run_command_bounded("git", &owned, None, package_command_timeout(), true, false)
        .map_err(|error| {
        // `git clone/fetch/pull` are network operations: the same bound the
        // npm paths use keeps a dead remote from wedging startup.
        if error.kind() == std::io::ErrorKind::TimedOut {
            anyhow::anyhow!("git {} {error}", args.first().unwrap_or(&""))
        } else {
            anyhow::anyhow!("cannot run git: {error}")
        }
    })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(anyhow::anyhow!(
        "git {} failed: {}",
        args.first().unwrap_or(&""),
        redact_url_credentials(stderr.trim())
    ))
}

// ---------------------------------------------------------------------------
// list / config
// ---------------------------------------------------------------------------

/// One configured package row (upstream `ConfiguredPackage`).
struct ConfiguredPackage {
    source: String,
    scope: &'static str,
    filtered: bool,
    installed_path: Option<PathBuf>,
}

fn configured_packages(
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
) -> Vec<ConfiguredPackage> {
    let mut rows: Vec<ConfiguredPackage> = Vec::new();
    for (scope_name, scope, local) in [
        ("user", SettingsScope::Global, false),
        ("project", SettingsScope::Project, true),
    ] {
        for entry in scope_packages(settings, scope) {
            let source = package_entry_source(&entry);
            if source.is_empty() {
                continue;
            }
            let base = scope_base_dir_for(scope, agent_dir, cwd);
            // Read-only listing: never ask npm/pnpm/bun for the legacy global
            // root (that is a package-manager invocation, and `pir list` must
            // stay usable with no npm on PATH).
            let installed_path = installed_path_of(&source, &base, local, cwd, settings, false);
            rows.push(ConfiguredPackage {
                source,
                scope: scope_name,
                filtered: entry.is_object(),
                installed_path,
            });
        }
    }
    rows
}

/// The on-disk install path of a configured source, when present (upstream
/// `getInstalledPath`: npm under the scope npm root — with the legacy global
/// npm root as the user-scope fallback — git under the scope git root, local
/// resolved paths).
fn installed_path_of(
    source: &str,
    base_dir: &Path,
    local: bool,
    cwd: &Path,
    settings: &SettingsManager,
    probe_legacy_npm: bool,
) -> Option<PathBuf> {
    match parse_source(source) {
        ParsedSource::Npm(npm) => {
            if !npm_install_name_is_safe(&npm.name) {
                return None;
            }
            let managed = base_dir.join("npm").join("node_modules").join(&npm.name);
            if managed.exists() || local {
                return managed.exists().then_some(managed);
            }
            if !probe_legacy_npm {
                return None;
            }
            // Upstream `getNpmInstallPath` (package-manager.ts:2145-2152)
            // falls back to the legacy global npm root for user scope.
            let legacy = legacy_global_npm_install_path(settings, &npm.name)?;
            legacy.exists().then_some(legacy)
        }
        ParsedSource::Git { host, path, .. } => {
            let target = base_dir.join("git").join(host).join(path);
            // A configured git source is a checkout: a directory without a
            // `.git` entry is a partial/crashed install (or a foreign tree)
            // and must not be read as the package.
            target.join(".git").exists().then_some(target)
        }
        ParsedSource::Local { path } => {
            // Settings entries resolve against their scope base. Fall back to
            // the cwd form for entries written by older pir versions, which
            // stored local sources relative to the invocation cwd.
            let from_base = local_path_from_base(&path, base_dir);
            if from_base.exists() {
                return Some(from_base);
            }
            let from_cwd = resolve_cli_local_path(&path, cwd);
            from_cwd.exists().then_some(from_cwd)
        }
    }
}

/// One configured package the startup resolver could not install (upstream
/// `PackageInstallFailure`, package-manager.ts:93-98). The package's
/// resources are skipped and startup continues; [`Self::warning`] is the
/// user-visible diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageInstallFailure {
    /// The configured source string (the settings entry spelling).
    pub source: String,
    /// `user` or `project` — the scope that names the package.
    pub scope: &'static str,
    /// The install error's message.
    pub message: String,
}

impl PackageInstallFailure {
    /// The one-line startup warning (upstream `formatPackageInstallWarning`,
    /// resource-loader.ts:104-116): says how to drop the broken entry from
    /// settings.
    pub fn warning(&self) -> String {
        // The configured source may embed `https://user:token@host`; the
        // warning is cached and replayed, so redact both the source spelling
        // and any URL the install error echoed back.
        let source = redact_url_credentials(&self.source);
        let message = redact_url_credentials(&self.message);
        let hint = format!(
            "Run \"pir remove {}{}\" to remove it from settings.json.",
            source,
            if self.scope == "project" {
                " --local"
            } else {
                ""
            }
        );
        format!(
            "Extension package \"{}\": failed to install ({}). {hint}",
            source, message
        )
    }
}

mod version;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use version::*;

mod sources;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use sources::*;
mod npm;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use npm::*;
mod startup_cache;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use startup_cache::*;
mod config_selector;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use config_selector::*;
mod consumption;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use consumption::*;
