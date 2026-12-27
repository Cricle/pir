use super::*;

// ---------------------------------------------------------------------------
// Startup install-attempt cache
// ---------------------------------------------------------------------------

/// One configured source's startup install attempt, keyed for the
/// process-wide cache below.
///
/// `resolve_package_resources*` runs several times per launch (the untrusted
/// project plan, the strict extension gate, resource discovery), so without
/// this cache a broken npm/git package would be installed — and time out on
/// the network — once per resolve. The first attempt's result is replayed for
/// later resolves: a failure never retries, a success keeps reporting the
/// path it produced.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct SourceInstallKey {
    /// The configured source spelling (the settings entry text).
    pub(super) source: String,
    /// Project scope (`true`) vs user scope (`false`).
    pub(super) local: bool,
    /// The scope's install base (`<cwd>/.pi` or the agent dir). The same
    /// source string under a different scope/tree must attempt its own
    /// install.
    pub(super) base_dir: PathBuf,
}

/// The remembered result of one [`SourceInstallKey`] attempt.
#[derive(Debug, Clone)]
pub(super) enum SourceInstallOutcome {
    /// The install succeeded; this is the path re-read afterwards (`None`
    /// when the manager reported success without producing the package).
    Installed(Option<PathBuf>),
    /// The install failed with this message (the user-facing diagnostic is
    /// rebuilt from it on every resolve).
    Failed(String),
}

/// Single-flight state for one source's install attempt: one caller runs the
/// attempt, concurrent callers wait for its outcome instead of spawning a
/// second `npm install`.
#[derive(Debug, Default)]
pub(super) struct SourceInstallAttempt {
    pub(super) state: Mutex<SourceInstallAttemptState>,
    pub(super) ready: Condvar,
}

#[derive(Debug, Default)]
pub(super) struct SourceInstallAttemptState {
    /// A caller is running the attempt right now.
    pub(super) running: bool,
    /// The attempt's result, set once it finished.
    pub(super) outcome: Option<SourceInstallOutcome>,
}

pub(super) fn source_install_attempts(
) -> &'static Mutex<HashMap<SourceInstallKey, Arc<SourceInstallAttempt>>> {
    static ATTEMPTS: OnceLock<Mutex<HashMap<SourceInstallKey, Arc<SourceInstallAttempt>>>> =
        OnceLock::new();
    ATTEMPTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Lock a cache mutex, recovering the guard when a previous holder panicked
/// (a poisoned install cache must not turn into a startup failure).
pub(super) fn lock_ignoring_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long a startup resolve waits for another process that is already
/// installing packages in the same scope before giving up and skipping the
/// package for this launch. Explicit `pir install` waits up to the command
/// timeout instead (the user asked for the install synchronously).
pub(super) const PACKAGE_INSTALL_LOCK_STARTUP_WAIT: Duration = Duration::from_secs(10);

/// One cross-process package-install lock (`<scope>/.package-install.lock`).
/// The token is checked on release so a previous owner whose stale lock was
/// taken over cannot delete the new owner's file.
pub(super) struct PackageInstallLock {
    pub(super) path: PathBuf,
    pub(super) token: String,
}

impl Drop for PackageInstallLock {
    fn drop(&mut self) {
        if std::fs::read_to_string(&self.path)
            .ok()
            .is_some_and(|contents| contents == self.token)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Serialize npm/git installs in one scope across processes. Without this,
/// two pir processes starting against the same project can run concurrent
/// `npm install`/`git clone` operations into the same root, corrupting
/// `node_modules` or racing the settings write. A lock left by a crashed
/// owner is taken over once it is older than two command deadlines.
pub(super) fn acquire_package_install_lock(
    base_dir: &Path,
    wait: Duration,
) -> crate::Result<PackageInstallLock> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static LOCK_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    std::fs::create_dir_all(base_dir)
        .map_err(|error| anyhow::anyhow!("cannot create {}: {error}", base_dir.display()))?;
    let path = base_dir.join(".package-install.lock");
    let token = format!(
        "{}-{}",
        std::process::id(),
        LOCK_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    let stale_after = package_command_timeout().saturating_mul(2);
    let deadline = Instant::now() + wait;
    loop {
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(token.as_bytes()) {
                    let _ = std::fs::remove_file(&path);
                    return Err(anyhow::anyhow!(
                        "cannot write install lock {}: {error}",
                        path.display()
                    ));
                }
                return Ok(PackageInstallLock { path, token });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = std::fs::metadata(&path)
                    .and_then(|metadata| metadata.modified())
                    .map(|modified| modified.elapsed().unwrap_or_default() > stale_after)
                    .unwrap_or(false);
                if stale {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                if Instant::now() >= deadline {
                    return Err(anyhow::anyhow!(
                        "another pir process is installing packages in {}; try again after it finishes",
                        base_dir.display()
                    ));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "cannot create install lock {}: {error}",
                    path.display()
                ))
            }
        }
    }
}

/// Run `f` while holding the scope's cross-process install lock.
pub(super) fn with_package_install_lock<T>(
    base_dir: &Path,
    wait: Duration,
    f: impl FnOnce() -> T,
) -> crate::Result<T> {
    let _lock = acquire_package_install_lock(base_dir, wait)?;
    Ok(f())
}

/// Run `attempt` at most once per process for `key`, replaying the first
/// result on every later resolve of the same source/scope.
pub(super) fn source_install_once(
    key: SourceInstallKey,
    attempt: impl FnOnce() -> SourceInstallOutcome,
) -> SourceInstallOutcome {
    let slot = {
        let mut attempts = lock_ignoring_poison(source_install_attempts());
        Arc::clone(
            attempts
                .entry(key)
                .or_insert_with(|| Arc::new(SourceInstallAttempt::default())),
        )
    };
    {
        let mut state = lock_ignoring_poison(&slot.state);
        loop {
            if let Some(outcome) = &state.outcome {
                // A previous resolve already attempted this source: replay
                // its result (failed installs must not hit the network again).
                return outcome.clone();
            }
            if !state.running {
                break;
            }
            state = slot
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.running = true;
    }
    // If the attempt unwinds, record a failure and wake the waiters, so a
    // panicking leader cannot hang later resolves.
    let mut interrupted = InterruptedAttemptGuard {
        slot: &slot,
        armed: true,
    };
    let outcome = attempt();
    interrupted.armed = false;
    {
        let mut state = lock_ignoring_poison(&slot.state);
        state.outcome = Some(outcome.clone());
        state.running = false;
    }
    slot.ready.notify_all();
    outcome
}

/// [`source_install_once`]'s panic path: publishes a failure outcome so
/// waiters observing the poisoned/aborted attempt do not block forever.
pub(super) struct InterruptedAttemptGuard<'a> {
    pub(super) slot: &'a SourceInstallAttempt,
    pub(super) armed: bool,
}

impl Drop for InterruptedAttemptGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        {
            let mut state = lock_ignoring_poison(&self.slot.state);
            state.outcome = Some(SourceInstallOutcome::Failed(
                "package install aborted".to_owned(),
            ));
            state.running = false;
        }
        self.slot.ready.notify_all();
    }
}

/// Ensure one configured package is installed at its scope before its
/// resources are read (upstream `resolvePackageSources`'s `installMissing`,
/// package-manager.ts:1318-1366).
///
/// - npm: a missing install OR an installed version that does not satisfy the
///   configured version/range is reinstalled (`installedNpmMatchesConfiguredVersion`);
/// - git: only a missing checkout is cloned (upstream does not update existing
///   checkouts during startup);
/// - local paths never install; a missing path is skipped;
/// - offline mode (upstream `isOfflineModeEnabled`) never installs and skips
///   silently;
/// - an install error is recorded in `failures` and the package is skipped —
///   it must never abort startup;
/// - install attempts are memoized per process ([`source_install_once`]): the
///   same source is installed at most once per launch, and a failed attempt is
///   replayed (still reported as a diagnostic) on every later resolve instead
///   of hitting npm/git again.
/// - the attempt runs under the scope's cross-process install lock
///   ([`acquire_package_install_lock`]), so two pir processes starting
///   together cannot run concurrent `npm install`/`git clone` into one root.
///   A short startup wait bounds the block; if another process still holds
///   the lock, this launch skips the package with a diagnostic.
///
/// Returns the package root to read, or `None` when the package is skipped.
pub(super) fn ensure_source_installed(
    source: &str,
    local: bool,
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
    offline: bool,
    failures: &mut Vec<PackageInstallFailure>,
) -> Option<PathBuf> {
    let scope = if local {
        SettingsScope::Project
    } else {
        SettingsScope::Global
    };
    let base_dir = scope_base_dir_for(scope, agent_dir, cwd);
    let scope_name = if local { "project" } else { "user" };
    let installed = installed_path_of(source, &base_dir, local, cwd, settings, true);
    match parse_source(source) {
        ParsedSource::Local { .. } => installed,
        ParsedSource::Npm(npm) => {
            let needs_install = match &installed {
                None => true,
                Some(path) => !installed_npm_matches_configured_version(&npm, path),
            };
            if !needs_install {
                return installed;
            }
            if offline {
                return None;
            }
            let key = SourceInstallKey {
                source: source.to_owned(),
                local,
                base_dir: base_dir.clone(),
            };
            let outcome = match with_package_install_lock(
                &base_dir,
                PACKAGE_INSTALL_LOCK_STARTUP_WAIT,
                || {
                    source_install_once(key, || {
                        match install_npm_captured(&npm, local, settings, agent_dir, cwd) {
                            // Upstream re-reads `getNpmInstallPath` after a
                            // successful install; a manager that reports success
                            // without producing the package still contributes
                            // nothing.
                            Ok(()) => SourceInstallOutcome::Installed(installed_path_of(
                                source, &base_dir, local, cwd, settings, true,
                            )),
                            Err(error) => SourceInstallOutcome::Failed(error.to_string()),
                        }
                    })
                },
            ) {
                Ok(outcome) => outcome,
                Err(error) => {
                    // A competing process may have completed the install while
                    // we waited for the lock. Only trust a COMPLETE checkout:
                    // a partial `node_modules`/clone is worse than skipping the
                    // package for this launch.
                    if let Some(path) =
                        installed_path_of(source, &base_dir, local, cwd, settings, true)
                    {
                        if installed_npm_version(&path).is_some()
                            && installed_npm_matches_configured_version(&npm, &path)
                        {
                            return Some(path);
                        }
                    }
                    failures.push(PackageInstallFailure {
                        source: source.to_owned(),
                        scope: scope_name,
                        message: error.to_string(),
                    });
                    return None;
                }
            };
            match outcome {
                SourceInstallOutcome::Installed(path) => path,
                SourceInstallOutcome::Failed(message) => {
                    failures.push(PackageInstallFailure {
                        source: source.to_owned(),
                        scope: scope_name,
                        message,
                    });
                    None
                }
            }
        }
        ParsedSource::Git {
            host,
            path,
            url,
            git_ref,
        } => {
            if installed.is_some() {
                return installed;
            }
            if offline {
                return None;
            }
            let install_root = git_install_root(local, agent_dir, cwd);
            let key = SourceInstallKey {
                source: source.to_owned(),
                local,
                base_dir: base_dir.clone(),
            };
            let outcome = match with_package_install_lock(
                &base_dir,
                PACKAGE_INSTALL_LOCK_STARTUP_WAIT,
                || {
                    source_install_once(key, || {
                        match scoped_git_target(&install_root, &host, &path) {
                            Ok(target) => {
                                // Upstream `installGit` ensures the git root's
                                // `.gitignore` before the clone; the project scope
                                // therefore writes `<cwd>/.pi/git/.gitignore` and
                                // keeps its clones out of git.
                                let result = ensure_git_ignore(&install_root).and_then(|()| {
                                    git_checkout(&url, &target, git_ref.as_deref(), settings, true)
                                });
                                match result {
                                    Ok(()) => SourceInstallOutcome::Installed(installed_path_of(
                                        source, &base_dir, local, cwd, settings, true,
                                    )),
                                    Err(error) => SourceInstallOutcome::Failed(error.to_string()),
                                }
                            }
                            Err(error) => SourceInstallOutcome::Failed(error.to_string()),
                        }
                    })
                },
            ) {
                Ok(outcome) => outcome,
                Err(error) => {
                    if let Some(path) =
                        installed_path_of(source, &base_dir, local, cwd, settings, true)
                    {
                        // Only a checkout with its `.git` marker is complete;
                        // a staging copy or an interrupted clone is not.
                        if path.join(".git").exists() {
                            return Some(path);
                        }
                    }
                    failures.push(PackageInstallFailure {
                        source: source.to_owned(),
                        scope: scope_name,
                        message: error.to_string(),
                    });
                    return None;
                }
            };
            match outcome {
                SourceInstallOutcome::Installed(path) => path,
                SourceInstallOutcome::Failed(message) => {
                    failures.push(PackageInstallFailure {
                        source: source.to_owned(),
                        scope: scope_name,
                        message,
                    });
                    None
                }
            }
        }
    }
}

pub(super) fn list(settings: &SettingsManager, agent_dir: &Path, cwd: &Path) -> crate::Result<()> {
    let packages = configured_packages(settings, agent_dir, cwd);
    if packages.is_empty() {
        println!("No packages installed.");
        return Ok(());
    }
    let mut first_scope = true;
    for scope_name in ["user", "project"] {
        let rows: Vec<&ConfiguredPackage> = packages
            .iter()
            .filter(|package| package.scope == scope_name)
            .collect();
        if rows.is_empty() {
            continue;
        }
        if !first_scope {
            println!();
        }
        first_scope = false;
        println!(
            "{}",
            if scope_name == "user" {
                "User packages:"
            } else {
                "Project packages:"
            }
        );
        for package in rows {
            let display_source = redact_url_credentials(&package.source);
            let display = if package.filtered {
                format!("{display_source} (filtered)")
            } else {
                display_source
            };
            println!("  {display}");
            if let Some(path) = &package.installed_path {
                println!("    {}", path.display());
            }
        }
    }
    Ok(())
}

/// The interactive-equivalent resource listing (upstream `handleConfigCommand`
/// opens the config TUI; the headless pir surface prints the same
/// package/resource state read-only). `-l` scopes to the project settings.
pub(super) fn print_config(
    settings: &SettingsManager,
    local: bool,
    agent_dir: &Path,
    cwd: &Path,
) -> crate::Result<()> {
    let packages = configured_packages(settings, agent_dir, cwd);
    println!(
        "Resource configuration ({} settings):",
        if local { "project" } else { "global" }
    );
    println!("  cwd: {}", cwd.display());
    if packages.is_empty() {
        println!("  No packages installed.");
    } else {
        println!("  Packages:");
        for package in &packages {
            println!(
                "    [{}] {}{}",
                package.scope,
                redact_url_credentials(&package.source),
                if package.filtered { " (filtered)" } else { "" }
            );
            match &package.installed_path {
                Some(path) => println!("      installed: {}", path.display()),
                None => println!("      installed: no"),
            }
        }
        let resources = config_resource_rows(settings, agent_dir, cwd, true);
        if !resources.is_empty() {
            println!("  Package resources:");
            for resource in &resources {
                println!(
                    "    [{}] {} ({}: {}, {})",
                    if resource.enabled { "x" } else { " " },
                    resource.pattern,
                    resource.kind,
                    redact_url_credentials(&resource.source),
                    resource.scope
                );
            }
        }
    }
    let raw = if local {
        &settings.project_raw
    } else {
        &settings.global_raw
    };
    for resource in ["extensions", "skills", "prompts", "themes"] {
        let entries = raw
            .get(resource)
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(Value::as_str)
                    .map(redact_url_credentials)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let state = if entries.is_empty() {
            "(none)"
        } else {
            entries.as_str()
        };
        println!("  {resource}: {state}");
    }
    // Keep the former debug-dump's redaction guarantee (the production-safety
    // gate): the server auth token is only ever NAMED, never printed.
    if std::env::var_os("PIR_SERVER_AUTH_TOKEN").is_some_and(|value| !value.is_empty()) {
        println!("  server_auth_token: [redacted]");
    } else {
        println!("  server_auth_token: (not set)");
    }
    println!(
        "Interactive enable/disable: run `pir config` in a TTY; scripted: \
         --enable/--disable <kind:pattern> or --json."
    );
    Ok(())
}
