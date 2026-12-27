use super::*;

// ---------------------------------------------------------------------------
// Directory layout (upstream `config.ts` + `session-manager.ts`)
// ---------------------------------------------------------------------------

/// The agent config directory (upstream `getAgentDir`): delegates to the
/// single source of truth — `pir_ai_types::paths::agent_dir()`, honoring
/// `$PIR_AGENT_DIR` → `$PIR_CODING_AGENT_DIR` → `$PI_CODING_AGENT_DIR`, else
/// `~/.pi/agent`. Keeping this a thin alias preserves the module's public API
/// (discovery and the SDK resolve session dirs through it).
pub fn agent_dir() -> PathBuf {
    pir_ai_types::paths::agent_dir()
}

/// The home directory (`USERPROFILE` on Windows, `HOME` elsewhere).
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

/// `<agent-dir>/sessions` (upstream `getSessionsDir`).
pub fn sessions_dir() -> PathBuf {
    sessions_dir_in(&agent_dir())
}

/// `<agent-dir>/sessions` for an EXPLICIT agent directory (D1): a live session
/// scopes its session-root listings to the directory it was built with instead
/// of re-resolving the process environment on every read. `agent_dir` is the
/// caller's already-resolved value; this function never reads the environment.
pub fn sessions_dir_in(agent_dir: &Path) -> PathBuf {
    agent_dir.join("sessions")
}

/// Resolve a path to an absolute, lexically normalized string against an
/// EXPLICIT `home` and `cwd`.
///
/// Compatibility wrapper around [`pir_ai_types::paths::resolve_path_str_with`],
/// which owns the resolver used by the JS runtime and the session manager.
pub fn resolve_path_str_with(path: &str, home: Option<&Path>, cwd: &Path) -> String {
    resolve_path_str_with_inner(path, home, cwd)
}

/// [`resolve_path_str_with`] against the ambient process state: [`home_dir`]
/// and `std::env::current_dir()` (falling back to `.`). The ambient reads
/// live ONLY here (upstream `resolvePath` resolves against `process.cwd()`);
/// this is the documented boundary wrapper kept for external callers, while
/// [`resolve_path_str_with`] lets tests and callers with explicit values
/// resolve without touching the process environment.
pub fn resolve_path_str(path: &str) -> String {
    let home = home_dir();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_path_str_with(path, home.as_deref(), &cwd)
}

/// Compare two [`resolve_path_str`] results with the platform's path identity.
///
/// The inputs are already absolute and lexically normalized (separators and
/// `.`/`..`), so the only platform difference left is case: Windows filesystems
/// (NTFS, the shell) treat `C:\Proj` and `c:\proj` as the same directory, so
/// the comparison folds case there. POSIX paths stay byte-for-byte distinct —
/// a case-insensitive filesystem mounted on POSIX is not assumed.
///
/// This is the one path-identity rule the session cwd filters use
/// (`session_cwd_matches`, `filter_sessions_by_cwd`,
/// [`is_default_session_dir`], `session_resolve::cwd_matches`).
pub fn resolved_paths_equal(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a == b || a.to_lowercase() == b.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Whether `session_dir` is the DEFAULT per-cwd session directory for `cwd`
/// (`<agent-dir>/sessions/<encoded-cwd>`, upstream
/// `getDefaultSessionDirPath`).
///
/// Upstream's session discovery only applies the header-cwd filter to a
/// CUSTOM session dir (`filterCwd = sessionDir !== undefined && dir !==
/// getDefaultSessionDirPath(cwd)` in `SessionManager.list`, `continueRecent`
/// and `findById`): the default dir is already cwd-encoded, so every session
/// in it belongs to this cwd no matter how the header spells the path. That
/// makes the filter unnecessary there — and on Windows it is actively wrong,
/// because the same directory can be recorded as `C:\Proj` and later
/// addressed as `c:\proj`.
pub fn is_default_session_dir(session_dir: &Path, cwd: &str) -> bool {
    resolved_paths_equal(
        &resolve_path_str(&session_dir.to_string_lossy()),
        &resolve_path_str(&default_session_dir_path(cwd).to_string_lossy()),
    )
}

/// Classify a requested session directory against the cwd's default — the
/// `this.customSessionDir = customSessionDir && !pathsEqual(customSessionDir,
/// defaultSessionDir) ? normalizePath(customSessionDir) : undefined` step of
/// the upstream constructor (`session-manager.ts:1027-1031`, v1.8.0).
///
/// `None` means default storage: the requested directory is empty, or it
/// addresses the cwd's own default (possibly under a different spelling —
/// [`resolved_paths_equal`] handles case and separator differences).
pub(crate) fn custom_session_dir_of(cwd: &str, session_dir: &Path) -> Option<PathBuf> {
    if session_dir.as_os_str().is_empty() {
        return None;
    }
    if is_default_session_dir(session_dir, cwd) {
        return None;
    }
    Some(resolve_path_str(&session_dir.to_string_lossy()).into())
}

/// Encode a resolved cwd into a safe directory name (upstream
/// `getDefaultSessionDirPath`): strip exactly ONE leading separator, map the
/// remaining `/`, `\`, `:` to `-`, and wrap in `--...--`.
pub fn encode_cwd_dir_name(resolved_cwd: &str) -> String {
    let stripped = resolved_cwd
        .strip_prefix(['/', '\\'])
        .unwrap_or(resolved_cwd);
    let safe: String = stripped
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' => '-',
            other => other,
        })
        .collect();
    format!("--{safe}--")
}

/// The default session directory for a cwd (upstream
/// `getDefaultSessionDirPath`): `<agent-dir>/sessions/<encoded-cwd>`.
pub fn default_session_dir_path(cwd: &str) -> PathBuf {
    default_session_dir_path_in(&agent_dir(), cwd)
}

/// [`default_session_dir_path`] against an EXPLICIT agent directory: the same
/// layout under the caller's directory instead of the process-resolved one.
/// A caller that owns its agent dir (the TUI's per-scenario seam, an embedder)
/// compares paths without re-pointing the process environment.
pub fn default_session_dir_path_in(agent_dir: &Path, cwd: &str) -> PathBuf {
    sessions_dir_in(agent_dir).join(encode_cwd_dir_name(&resolve_path_str(cwd)))
}

/// Compute and create the default session directory for a cwd (upstream
/// `getDefaultSessionDir`).
pub fn default_session_dir(cwd: &str) -> PathBuf {
    let dir = default_session_dir_path(cwd);
    if !dir.exists() {
        let _ = std::fs::create_dir_all(&dir);
    }
    dir
}
