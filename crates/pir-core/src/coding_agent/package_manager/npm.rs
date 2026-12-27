use super::*;

// ---------------------------------------------------------------------------
// npm sources (upstream `NpmSource` handling)
// ---------------------------------------------------------------------------

/// The managed npm install root for one scope (upstream `getNpmInstallRoot`,
/// `package-manager.ts:2085-2094`): `<agent-dir>/npm` or `<cwd>/.pi/npm`.
pub(super) fn npm_install_root(local: bool, agent_dir: &Path, cwd: &Path) -> PathBuf {
    scope_base_dir(local, agent_dir, cwd).join("npm")
}

/// Whether an npm package name can be joined under
/// `<root>/node_modules` without escaping it. Scoped names (`@scope/name`)
/// are allowed; empty names, absolute paths, backslashes (a Windows
/// separator), drive prefixes, and `.`/`..` segments are not. `npm:` is a
/// user/settings-supplied string and must not be trusted as a filesystem
/// component.
pub(super) fn npm_install_name_is_safe(name: &str) -> bool {
    if name.is_empty()
        || name.contains('\0')
        || name.contains('\\')
        || name.starts_with(['/', '\\'])
    {
        return false;
    }
    let mut segments = name.split('/');
    let Some(first) = segments.next() else {
        return false;
    };
    if first.is_empty() || first == "." || first == ".." || first.as_bytes().get(1) == Some(&b':') {
        return false;
    }
    match segments.next() {
        None => true,
        Some(second) => {
            !second.is_empty()
                && second != "."
                && second != ".."
                // At most `@scope/name`: a third segment is not an npm name.
                && segments.next().is_none()
        }
    }
}

/// Reject an npm name that cannot be used as a managed filesystem component.
pub(super) fn ensure_safe_npm_name(name: &str) -> crate::Result<()> {
    if npm_install_name_is_safe(name) {
        Ok(())
    } else {
        Err(anyhow::anyhow!("Invalid npm package name \"{name}\""))
    }
}

/// The managed install path of one npm package (upstream
/// `getManagedNpmInstallPath`, `package-manager.ts:2126-2135`). `None` when
/// the configured name would escape the managed root.
pub(super) fn managed_npm_install_path(
    name: &str,
    local: bool,
    agent_dir: &Path,
    cwd: &Path,
) -> Option<PathBuf> {
    if !npm_install_name_is_safe(name) {
        return None;
    }
    Some(
        npm_install_root(local, agent_dir, cwd)
            .join("node_modules")
            .join(name),
    )
}

/// Prepare the npm install root like upstream `ensureNpmProject`
/// (`package-manager.ts:2062-2073`): create the directory, its
/// `*\n!.gitignore\n` ignore file, and a private `pi-extensions`
/// package.json stub. Upstream additionally stamps cloud-sync ignore xattrs
/// (`markPathIgnoredByCloudSync`, utils/paths.ts:125-140) — not ported.
pub(super) fn ensure_npm_project(install_root: &Path) -> crate::Result<()> {
    std::fs::create_dir_all(install_root)?;
    let ignore_path = install_root.join(".gitignore");
    if !ignore_path.exists() {
        std::fs::write(&ignore_path, "*\n!.gitignore\n")?;
    }
    let package_json_path = install_root.join("package.json");
    if !package_json_path.exists() {
        std::fs::write(
            &package_json_path,
            "{\n  \"name\": \"pi-extensions\",\n  \"private\": true\n}",
        )?;
    }
    Ok(())
}

/// Prepare a git install root like upstream `ensureGitIgnore`
/// (package-manager.ts:2101-2109): create it and hide the managed clones
/// behind a `*\n!.gitignore\n` ignore file (project scope:
/// `<cwd>/.pi/git`).
pub(super) fn ensure_git_ignore(install_root: &Path) -> crate::Result<()> {
    std::fs::create_dir_all(install_root)?;
    let ignore_path = install_root.join(".gitignore");
    if !ignore_path.exists() {
        std::fs::write(&ignore_path, "*\n!.gitignore\n")?;
    }
    Ok(())
}

/// The npm command from settings (upstream `getNpmCommand`,
/// `package-manager.ts:1781-1791`): the `npmCommand` argv list, default
/// `npm`; an empty first entry is the upstream config error.
pub(super) fn npm_command_parts(
    settings: &SettingsManager,
) -> crate::Result<(String, Vec<String>)> {
    let configured = settings.settings.npm_command.as_deref().unwrap_or(&[]);
    let Some((command, args)) = configured.split_first() else {
        return Ok(("npm".to_owned(), Vec::new()));
    };
    if command.is_empty() {
        return Err(anyhow::anyhow!(
            "Invalid npmCommand: first array entry must be a non-empty command"
        ));
    }
    Ok((command.clone(), args.to_vec()))
}

/// Detect the package manager behind the configured npm command (upstream
/// `getPackageManagerName`, `package-manager.ts:1793-1814`): the command
/// basename with `.cmd`/`.exe` stripped, else the command wrapped after a
/// `--` argument, else a supported manager named among the args.
pub(super) fn package_manager_name(command: &str, args: &[String]) -> crate::Result<String> {
    let normalize = |entry: &str| -> String {
        let base = Path::new(entry)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| entry.to_owned());
        let lower = base.to_ascii_lowercase();
        if lower.ends_with(".cmd") || lower.ends_with(".exe") {
            base[..base.len() - 4].to_owned()
        } else {
            base
        }
    };
    const SUPPORTED: [&str; 3] = ["npm", "pnpm", "bun"];
    let direct = normalize(command);
    if let Some(index) = args.iter().rposition(|arg| arg == "--") {
        return Ok(args
            .get(index + 1)
            .map_or(direct, |wrapped| normalize(wrapped)));
    }
    if SUPPORTED.contains(&direct.as_str()) {
        return Ok(direct);
    }
    let mut wrapped: Vec<String> = Vec::new();
    for arg in args {
        let name = normalize(arg);
        if SUPPORTED.contains(&name.as_str()) && !wrapped.contains(&name) {
            wrapped.push(name);
        }
    }
    if wrapped.len() > 1 {
        return Err(anyhow::anyhow!(
            "Ambiguous npmCommand package managers: {}",
            wrapped.join(", ")
        ));
    }
    Ok(wrapped.into_iter().next().unwrap_or(direct))
}

/// The child argv for one npm invocation: the configured `npmCommand` prefix
/// (`argv[1..]`, e.g. a wrapper such as `["cmd", "/c", script]`) followed by
/// the npm-family subcommand args — upstream's
/// `runCommand(npmCommand[0], [...npmCommand.slice(1), ...args])`
/// (`package-manager.ts:1781-1791`). Every npm spawn (install, uninstall,
/// `view`, legacy global lookups, git dependency installs) goes through this
/// one assembly so the configured prefix is never dropped.
pub(super) fn npm_argv(prefix: Vec<String>, args: Vec<String>) -> Vec<String> {
    let mut argv = prefix;
    argv.extend(args);
    argv
}

/// The root handed to npm as `--prefix`/`--cwd`.
///
/// An agent directory reached through a symlink (a dotfiles-managed `~/.pi`)
/// must be resolved to its real path: npm writes package-lock entries relative
/// to the prefix it is given, so a symlinked prefix nests them one level per
/// install and the lock file keeps growing (upstream #11358).
#[doc(hidden)]
pub fn real_install_root(root: &Path) -> PathBuf {
    if root.exists() {
        crate::config::trust::normalize_cwd(root)
    } else {
        root.to_path_buf()
    }
}

/// The npm-family install argv for a managed install (upstream
/// `getNpmInstallArgs`, `package-manager.ts:1939-1963`): peer dependency
/// resolution is disabled so the package manager never installs or solves
/// host-provided pi peers, and npm's audit/fund advice is skipped because
/// following it would reinstall those peers without `--legacy-peer-deps`
/// (upstream #11469).
pub(super) fn npm_install_args(
    package_manager: &str,
    specs: &[String],
    install_root: &Path,
) -> Vec<String> {
    // npm writes broken nested package-lock.json paths when --prefix goes
    // through a symlink (upstream resolves the root first).
    let root = real_install_root(install_root).display().to_string();
    let mut args = vec!["install".to_owned()];
    args.extend(specs.iter().cloned());
    match package_manager {
        "bun" => args.extend(["--cwd".to_owned(), root, "--omit=peer".to_owned()]),
        "pnpm" => args.extend([
            "--prefix".to_owned(),
            root,
            "--config.auto-install-peers=false".to_owned(),
            "--config.strict-peer-dependencies=false".to_owned(),
            "--config.strict-dep-builds=false".to_owned(),
        ]),
        _ => args.extend([
            "--prefix".to_owned(),
            root,
            "--legacy-peer-deps".to_owned(),
            "--no-audit".to_owned(),
            "--no-fund".to_owned(),
        ]),
    }
    args
}

/// Default deadline for one package-manager / git child process. A hung
/// registry lookup or remote clone must not block startup (or an interactive
/// `pir install`) forever on a low-resource device; override with
/// `PIR_PACKAGE_COMMAND_TIMEOUT_MS` when a slow network legitimately needs
/// longer.
pub(super) const DEFAULT_PACKAGE_COMMAND_TIMEOUT_MS: u64 = 300_000;

pub(super) fn package_command_timeout() -> Duration {
    std::env::var("PIR_PACKAGE_COMMAND_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_millis(DEFAULT_PACKAGE_COMMAND_TIMEOUT_MS))
}

/// Run one child process with a hard deadline, killing it when the deadline
/// expires. Output is optionally captured with reader threads so a chatty
/// child can never fill a pipe buffer and deadlock the wait loop.
pub(super) fn run_command_bounded(
    command: &str,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
    capture: bool,
    inherit_stdin: bool,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;

    fn spawn_reader(mut pipe: impl Read + Send + 'static) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut data = Vec::new();
            let _ = pipe.read_to_end(&mut data);
            let _ = sender.send(data);
        });
        receiver
    }

    fn collect(receiver: Option<std::sync::mpsc::Receiver<Vec<u8>>>) -> Vec<u8> {
        // The process already exited, so EOF normally arrives immediately; the
        // timeout only protects against a stray grandchild holding the pipe.
        receiver
            .and_then(|receiver| receiver.recv_timeout(Duration::from_secs(5)).ok())
            .unwrap_or_default()
    }

    let mut process = StdCommand::new(command);
    process.args(args);
    if let Some(cwd) = cwd {
        process.current_dir(cwd);
    }
    if !inherit_stdin {
        process.stdin(Stdio::null());
    }
    if capture {
        process.stdout(Stdio::piped());
        process.stderr(Stdio::piped());
    }
    let mut child = process.spawn()?;
    let stdout = if capture {
        child.stdout.take().map(spawn_reader)
    } else {
        None
    };
    let stderr = if capture {
        child.stderr.take().map(spawn_reader)
    } else {
        None
    };
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
        if Instant::now() >= deadline {
            // Kill AND reap: a zombie child on Unix would otherwise keep the
            // parent's process slot until the host exits.
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "timed out after {}ms; the child process was killed",
                    timeout.as_millis()
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    Ok(std::process::Output {
        status,
        stdout: collect(stdout),
        stderr: collect(stderr),
    })
}

/// Map a bounded-run failure to the user-facing error: timeouts name the
/// command and the killed child, launch failures keep the old wording.
pub(super) fn command_run_error(command: &str, error: std::io::Error) -> anyhow::Error {
    if error.kind() == std::io::ErrorKind::TimedOut {
        anyhow::anyhow!("{command}: {error}")
    } else {
        anyhow::anyhow!("cannot run {command}: {error}")
    }
}

/// Run a command with inherited stdio (upstream `runCommand`,
/// `package-manager.ts:2732-2744`): npm output streams to the terminal.
///
/// stdin stays inherited on purpose: upstream's `isStdoutTakenOver()` branch
/// is the only one that rewires the stdio slots, and in pir this path is
/// reached solely from CLI subcommands, where stdin is the user's terminal
/// and npm/pnpm interactive prompts must be able to read it. The child is
/// bounded by [`package_command_timeout`] so a stuck install cannot hang the
/// command forever.
pub(super) fn run_command(command: &str, args: &[String], cwd: Option<&Path>) -> crate::Result<()> {
    let output = run_command_bounded(command, args, cwd, package_command_timeout(), false, true)
        .map_err(|error| command_run_error(command, error))?;
    if output.status.success() {
        return Ok(());
    }
    let code = output
        .status
        .code()
        .map_or_else(|| "unknown".to_owned(), |code| code.to_string());
    Err(anyhow::anyhow!(
        "{command} {} failed with code {code}",
        args.join(" ")
    ))
}

/// [`run_command`] that reports a missing executable as `Ok(false)` instead of
/// an error, for optional dependency installation (a git package without npm
/// in the environment still installs, with a warning).
pub(super) fn run_command_allow_missing(
    command: &str,
    args: &[String],
    cwd: Option<&Path>,
) -> crate::Result<bool> {
    let output =
        match run_command_bounded(command, args, cwd, package_command_timeout(), false, true) {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(command_run_error(command, error)),
        };
    if output.status.success() {
        return Ok(true);
    }
    let code = output
        .status
        .code()
        .map_or_else(|| "unknown".to_owned(), |code| code.to_string());
    Err(anyhow::anyhow!(
        "{command} {} failed with code {code}",
        args.join(" ")
    ))
}

/// [`run_command_capture`] that reports a missing executable as `Ok(None)`
/// (the startup install path; a git package without npm still installs with
/// a warning, matching [`run_command_allow_missing`]). Capturing keeps npm's
/// output off the host's stdout, which RPC/JSON sessions own.
pub(super) fn run_command_capture_allow_missing(
    command: &str,
    args: &[String],
    cwd: Option<&Path>,
) -> crate::Result<Option<String>> {
    let output =
        match run_command_bounded(command, args, cwd, package_command_timeout(), true, false) {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(command_run_error(command, error)),
        };
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() {
        return Ok(Some(stdout.trim().to_owned()));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let exit_status = output.status.code().map_or_else(
        || "signal unknown".to_owned(),
        |code| format!("code {code}"),
    );
    let detail = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    Err(anyhow::anyhow!(
        "{command} {} failed with {exit_status}: {detail}",
        args.join(" ")
    ))
}

/// Run a command capturing its output (upstream `runCommandCapture`,
/// `package-manager.ts:2646-2706`). Bounded by [`package_command_timeout`]
/// (the upstream `NETWORK_TIMEOUT_MS` kill timer): a hung registry lookup is
/// killed and reported instead of blocking the caller forever.
pub(super) fn run_command_capture(
    command: &str,
    args: &[String],
    cwd: Option<&Path>,
) -> crate::Result<String> {
    let output = run_command_bounded(command, args, cwd, package_command_timeout(), true, false)
        .map_err(|error| command_run_error(command, error))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() {
        return Ok(stdout.trim().to_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let exit_status = output.status.code().map_or_else(
        || "signal unknown".to_owned(),
        |code| format!("code {code}"),
    );
    let detail = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    Err(anyhow::anyhow!(
        "{command} {} failed with {exit_status}: {detail}",
        args.join(" ")
    ))
}

/// Install one npm source (upstream `installNpm`,
/// `package-manager.ts:1868-1872`).
pub(super) fn install_npm(
    npm: &NpmSource,
    local: bool,
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
) -> crate::Result<()> {
    ensure_safe_npm_name(&npm.name)?;
    let install_root = npm_install_root(local, agent_dir, cwd);
    ensure_npm_project(&install_root)?;
    let (command, args) = npm_command_parts(settings)?;
    let package_manager = package_manager_name(&command, &args)?;
    let install_args = npm_install_args(
        &package_manager,
        std::slice::from_ref(&npm.spec),
        &install_root,
    );
    run_command(&command, &npm_argv(args, install_args), None)
}

/// [`install_npm`] for the startup resolver: the child's stdout/stderr are
/// captured (and folded into the error) instead of inherited, so an RPC/JSON
/// host's stdout stays parseable while a missing package installs.
pub(super) fn install_npm_captured(
    npm: &NpmSource,
    local: bool,
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
) -> crate::Result<()> {
    ensure_safe_npm_name(&npm.name)?;
    let install_root = npm_install_root(local, agent_dir, cwd);
    ensure_npm_project(&install_root)?;
    let (command, args) = npm_command_parts(settings)?;
    let package_manager = package_manager_name(&command, &args)?;
    let install_args = npm_install_args(
        &package_manager,
        std::slice::from_ref(&npm.spec),
        &install_root,
    );
    run_command_capture(&command, &npm_argv(args, install_args), None).map(|_| ())
}

/// Uninstall one npm source from the scope root (upstream `uninstallNpm`,
/// `package-manager.ts:1971-1990`); a missing install root is a no-op.
pub(super) fn uninstall_npm(
    npm: &NpmSource,
    local: bool,
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
) -> crate::Result<()> {
    ensure_safe_npm_name(&npm.name)?;
    let install_root = npm_install_root(local, agent_dir, cwd);
    if !install_root.exists() {
        return Ok(());
    }
    // Same symlinked-prefix rule as the install path (upstream #11358).
    let install_root = real_install_root(&install_root);
    let (command, args) = npm_command_parts(settings)?;
    let package_manager = package_manager_name(&command, &args)?;
    let root = install_root.display().to_string();
    let mut uninstall_args = vec!["uninstall".to_owned(), npm.name.clone()];
    if package_manager == "bun" {
        uninstall_args.extend(["--cwd".to_owned(), root]);
    } else {
        uninstall_args.extend(["--prefix".to_owned(), root]);
        if package_manager != "pnpm" {
            uninstall_args.extend([
                "--legacy-peer-deps".to_owned(),
                "--no-audit".to_owned(),
                "--no-fund".to_owned(),
            ]);
        }
    }
    run_command(&command, &npm_argv(args, uninstall_args), None)
}

/// The version field of an installed package.json (upstream
/// `getInstalledNpmVersion`, `package-manager.ts:1533-1543`).
pub(super) fn installed_npm_version(install_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(install_path.join("package.json")).ok()?;
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    value
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The latest version of a package spec (upstream `getLatestNpmVersion`,
/// `package-manager.ts:1545-1564`): `npm view <spec> version --json`. An
/// array response (range specs) yields the highest version; npm has already
/// applied the range, so picking the maximum mirrors `maxSatisfying`.
pub(super) fn get_latest_npm_version(
    settings: &SettingsManager,
    package_spec: &str,
    cwd: &Path,
) -> crate::Result<String> {
    let (command, args) = npm_command_parts(settings)?;
    let view_args = vec![
        "view".to_owned(),
        package_spec.to_owned(),
        "version".to_owned(),
        "--json".to_owned(),
    ];
    let raw = run_command_capture(&command, &npm_argv(args, view_args), Some(cwd))?;
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(anyhow::anyhow!("Empty response from npm view"));
    }
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|_| anyhow::anyhow!("Unexpected response from npm view"))?;
    if let Some(version) = parsed.as_str() {
        return Ok(version.to_owned());
    }
    if let Some(items) = parsed.as_array() {
        let mut best: Option<String> = None;
        for candidate in items
            .iter()
            .filter_map(Value::as_str)
            .filter(|version| !version.is_empty())
        {
            let replace = match &best {
                None => true,
                Some(current) => {
                    compare_npm_versions(candidate, current) == Some(Ordering::Greater)
                }
            };
            if replace {
                best = Some(candidate.to_owned());
            }
        }
        if let Some(best) = best {
            return Ok(best);
        }
    }
    Err(anyhow::anyhow!("Unexpected response from npm view"))
}

/// The result of the update check for one npm source (upstream
/// `shouldUpdateNpmSource`, package-manager.ts:1240-1260): the decision plus
/// the installed and registry versions, so the update path can report a
/// no-op install (#11571).
pub(super) struct NpmUpdateCheck {
    pub(super) should_update: bool,
    pub(super) installed_version: Option<String>,
    pub(super) target_version: Option<String>,
}

impl NpmUpdateCheck {
    fn update_anyway(installed_version: Option<String>) -> Self {
        Self {
            should_update: true,
            installed_version,
            target_version: None,
        }
    }
}

/// Whether an npm source has a newer version to install. A missing install
/// always updates; lookup failures preserve upstream's update-anyway behavior.
pub(super) fn should_update_npm(
    npm: &NpmSource,
    local: bool,
    settings: &SettingsManager,
    agent_dir: &Path,
    cwd: &Path,
) -> NpmUpdateCheck {
    let Some(install_path) = managed_npm_install_path(&npm.name, local, agent_dir, cwd) else {
        // An unsafe name cannot be inspected or installed; let the caller's
        // install path report it.
        return NpmUpdateCheck::update_anyway(None);
    };
    let Some(installed) = installed_npm_version(&install_path) else {
        return NpmUpdateCheck::update_anyway(None);
    };
    let package_spec = if npm.version.is_some() {
        &npm.spec
    } else {
        &npm.name
    };
    match get_latest_npm_version(settings, package_spec, cwd) {
        Ok(latest) => NpmUpdateCheck {
            should_update: compare_npm_versions(&latest, &installed) == Some(Ordering::Greater),
            installed_version: Some(installed),
            target_version: Some(latest),
        },
        Err(_) => NpmUpdateCheck::update_anyway(Some(installed)),
    }
}

/// The legacy global npm install path used before the managed `<dir>/npm`
/// root existed (upstream `getNpmInstallPath` fallback +
/// `getGlobalNpmRoot`/`getPnpmGlobalPackagePath`, package-manager.ts:2096-2152).
/// Any lookup failure yields `None` (upstream wraps this in try/catch).
pub(super) fn legacy_global_npm_install_path(
    settings: &SettingsManager,
    name: &str,
) -> Option<PathBuf> {
    let (command, args) = npm_command_parts(settings).ok()?;
    let package_manager = package_manager_name(&command, &args).ok()?;
    if package_manager == "pnpm" {
        let list_args = vec![
            "list".to_owned(),
            "-g".to_owned(),
            "--depth".to_owned(),
            "0".to_owned(),
            "--json".to_owned(),
        ];
        if let Ok(raw) = run_command_capture(&command, &npm_argv(args.clone(), list_args), None) {
            if let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(&raw) {
                for entry in entries {
                    let path = entry
                        .get("dependencies")
                        .and_then(|dependencies| dependencies.get(name))
                        .and_then(|dependency| dependency.get("path"))
                        .and_then(Value::as_str);
                    if let Some(path) = path {
                        return Some(PathBuf::from(path));
                    }
                }
            }
        }
    }
    let root = if package_manager == "bun" {
        let bin_args = vec!["pm".to_owned(), "bin".to_owned(), "-g".to_owned()];
        let bin = run_command_capture(&command, &npm_argv(args, bin_args), None).ok()?;
        Path::new(bin.trim())
            .parent()?
            .join("install")
            .join("global")
            .join("node_modules")
    } else {
        let root_args = vec!["root".to_owned(), "-g".to_owned()];
        PathBuf::from(
            run_command_capture(&command, &npm_argv(args, root_args), None)
                .ok()?
                .trim(),
        )
    };
    Some(root.join(name))
}

/// The upstream update no-match error (`buildNoMatchingPackageMessage`,
/// package-manager.ts:1430-1461) with its shorthand suggestion: a CLI
/// argument that matches a configured npm name/spec (or git shorthand) is
/// suggested back with the `npm:`/`git:` prefix.
pub(super) fn no_matching_package_message(source: &str, entries: &[Value]) -> String {
    let trimmed = source.trim();
    let mut suggestion: Option<String> = None;
    for entry in entries {
        let entry_source = package_entry_source(entry);
        if entry_source.is_empty() {
            continue;
        }
        match parse_source(&entry_source) {
            ParsedSource::Npm(npm) => {
                if trimmed == npm.name || trimmed == npm.spec {
                    suggestion = Some(entry_source);
                    break;
                }
            }
            ParsedSource::Git {
                host,
                path,
                git_ref,
                ..
            } => {
                let shorthand = format!("{host}/{path}");
                let shorthand_with_ref = git_ref
                    .as_deref()
                    .map(|reference| format!("{shorthand}@{reference}"));
                if trimmed == shorthand || shorthand_with_ref.is_some_and(|value| trimmed == value)
                {
                    suggestion = Some(entry_source);
                    break;
                }
            }
            ParsedSource::Local { .. } => {}
        }
    }
    match suggestion {
        Some(suggestion) => {
            format!(
                "No matching package found for {}. Did you mean {}?",
                redact_url_credentials(source),
                redact_url_credentials(&suggestion)
            )
        }
        None => format!(
            "No matching package found for {}",
            redact_url_credentials(source)
        ),
    }
}
