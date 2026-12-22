//! Agent-directory and session-path resolution.
//!
//! These are pure path calculations plus the documented ambient-environment
//! reads (agent dir, home, cwd). They live in this crate rather than in the
//! engine because three separate layers need the same answers and none of them
//! may depend on the others:
//!
//! - the standalone JS runtime resolves its npm root and bytecode cache here;
//! - the session manager lays out `<agent-dir>/sessions/<encoded-cwd>`;
//! - the coding agent, the config migrations and the TUI compare session
//!   directories.
//!
//! Every layer keeps its historical wrapper and delegates, so the precedence
//! rules below have exactly one implementation:
//!
//! - `crate::ai::providers::agent_dir` (engine)
//! - `crate::coding_agent::context::agent_dir` (engine)
//! - `crate::session_manager::agent_dir` (engine)
//! - `pir_js_runtime::paths::agent_dir` (standalone runtime)

use std::path::{Path, PathBuf};

/// Agent dir: the first non-empty of `$PIR_AGENT_DIR` (pir),
/// `$PIR_CODING_AGENT_DIR` (pir alias), `$PI_CODING_AGENT_DIR` (pi
/// compatibility), else `~/.pi/agent`.
pub fn agent_dir() -> PathBuf {
    resolve_agent_dir_at(
        [
            std::env::var_os("PIR_AGENT_DIR"),
            std::env::var_os("PIR_CODING_AGENT_DIR"),
            std::env::var_os("PI_CODING_AGENT_DIR"),
        ],
        std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")),
    )
}

/// The resolution [`agent_dir`] performs, against explicitly supplied variable
/// values: the three agent-dir spellings in precedence order plus the home
/// directory used for the `~/.pi/agent` fallback.
///
/// The one implementation the process form and a caller passing its own values
/// share, so the precedence (and the empty-value rule) cannot drift — a harness
/// proving the ordering needs no process environment writes.
pub fn resolve_agent_dir_at(
    candidates: [Option<std::ffi::OsString>; 3],
    home: Option<std::ffi::OsString>,
) -> PathBuf {
    for dir in candidates.into_iter().flatten() {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    let home = home
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new("~").to_path_buf());
    home.join(".pi").join("agent")
}

/// The home directory, with the precedence every caller shares:
///
/// 1. `USERPROFILE` on Windows, else `HOME` (so a test harness that exports
///    only `HOME` still resolves), with empty values skipped;
/// 2. on Windows only, `HOMEDRIVE` + `HOMEPATH` as the last resort.
///
/// Five copies of this logic existed across the engine and TUI with different
/// orderings (one preferred `HOME` on Windows, another ignored an empty
/// `USERPROFILE` but accepted an empty `HOME`). `~` expansion, resource
/// discovery and the autocomplete path now all call this one function.
pub fn home_dir() -> Option<PathBuf> {
    let non_empty = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let primary = if cfg!(windows) {
        non_empty("USERPROFILE").or_else(|| non_empty("HOME"))
    } else {
        non_empty("HOME").or_else(|| non_empty("USERPROFILE"))
    };
    if let Some(home) = primary {
        return Some(PathBuf::from(home));
    }
    if cfg!(windows) {
        let drive = non_empty("HOMEDRIVE")?;
        let path = non_empty("HOMEPATH")?;
        let mut home = PathBuf::from(drive);
        home.push(path);
        return Some(home);
    }
    None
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
/// EXPLICIT `home` and `cwd` — the pure core of [`resolve_path_str`]
/// (upstream `resolvePath`: tilde expansion + `path.resolve`; symlinks are
/// not followed so the encoding is stable without touching the filesystem).
/// `home = None` leaves a leading `~` verbatim instead of reading
/// `$HOME`/`$USERPROFILE` (the `expand_tilde_in_pattern` precedent), and
/// `cwd` is the base for relative paths instead of the process cwd. UNC paths
/// (`\\server\share\...`) keep their `\\server\share` prefix, mirroring
/// Node's win32 `path.resolve`.
pub fn resolve_path_str_with(path: &str, home: Option<&Path>, cwd: &Path) -> String {
    let expanded = {
        let trimmed = path.trim();
        if trimmed == "~" {
            home.map(|home| home.to_string_lossy().into_owned())
                .unwrap_or_else(|| trimmed.to_owned())
        } else if let Some(rest) = trimmed
            .strip_prefix("~/")
            .or_else(|| trimmed.strip_prefix("~\\"))
        {
            match home {
                Some(home) => home.join(rest).to_string_lossy().into_owned(),
                None => trimmed.to_owned(),
            }
        } else {
            trimmed.to_owned()
        }
    };
    let absolute = if Path::new(&expanded).is_absolute() {
        expanded
    } else {
        cwd.join(&expanded).to_string_lossy().into_owned()
    };
    // Lexically normalize separators and `.`/`..` components. UNC prefixes
    // (`\\server\share`) are preserved as the root, like Node's win32
    // `path.resolve`; drive and POSIX roots keep the pre-existing handling.
    let is_separator = |byte: u8| byte == b'/' || byte == b'\\';
    let bytes = absolute.as_bytes();
    if bytes.len() >= 2 && is_separator(bytes[0]) && is_separator(bytes[1]) {
        let mut parts = absolute[2..]
            .split(['/', '\\'])
            .filter(|part| !part.is_empty());
        let server = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        let mut tail: Vec<String> = Vec::new();
        for part in parts {
            match part {
                "." => {}
                ".." => {
                    tail.pop();
                }
                other => tail.push(other.to_owned()),
            }
        }
        if share.is_empty() {
            return format!(r"\\{server}");
        }
        if tail.is_empty() {
            return format!(r"\\{server}\{share}");
        }
        return format!(r"\\{server}\{share}\{}", tail.join("\\"));
    }
    let mut components: Vec<String> = Vec::new();
    let mut prefix = String::new();
    for (index, part) in absolute.split(['/', '\\']).enumerate() {
        if index == 0 && part.len() == 2 && part.as_bytes()[1] == b':' {
            prefix = format!("{part}\\");
            continue;
        }
        if index == 0 && part.is_empty() {
            prefix = String::from("/");
            continue;
        }
        match part {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            other => components.push(other.to_owned()),
        }
    }
    if prefix.is_empty() && cfg!(windows) && absolute.len() >= 2 && absolute.as_bytes()[1] == b':' {
        prefix = format!("{}\\", &absolute[..2]);
    }
    if prefix == "/" {
        format!("/{}", components.join("/"))
    } else {
        format!("{prefix}{}", components.join("\\"))
    }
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
