//! Safe session-file deletion shared by the TUI picker and the phone remote.
//!
//! The trash-first/unlink-fallback and the "validate before deleting" rule
//! (a random `.jsonl` must never be trashed) used to live in `pir-tui`'s
//! session picker. The phone's saved-session delete needs the same behavior,
//! so it lives in the engine and the TUI re-exports it rather than keeping a
//! second copy.

use std::path::{Path, PathBuf};

/// Delete a session file, trying the `trash` CLI first and falling back to a
/// permanent unlink (upstream `deleteSessionFile`).
///
/// The fallback is **irreversible** — no recycle bin, no undo — so it must
/// only ever be reached from a path the user explicitly confirmed. It is: the
/// sessions overlay intercepts every key while `confirm_delete` is set and only
/// Enter reaches `apply_delete` → [`delete_session`] (terminal.rs
/// `handle_sessions_overlay_key`, upstream session-selector.ts:543-557); the
/// phone asks for an explicit second confirmation before calling this. Do not
/// call this from an unconfirmed path.
pub fn delete_session_file(path: &PathBuf) -> Result<&'static str, String> {
    // Upstream prefixes `--` when the path starts with `-` so a leading-dash
    // filename is not parsed as a flag by the trash CLI.
    let needs_separator = path.as_os_str().to_string_lossy().starts_with('-');
    let mut trash_args: Vec<&std::ffi::OsStr> = Vec::new();
    if needs_separator {
        trash_args.push(std::ffi::OsStr::new("--"));
    }
    trash_args.push(path.as_os_str());
    let trash = std::process::Command::new("trash")
        .args(&trash_args)
        // Rust's default stdin is inherit (Node's spawn default is a pipe):
        // pin it null so the picker's terminal stdin never reaches the child.
        .stdin(std::process::Stdio::null())
        .output();
    let trashed = match trash {
        Ok(output) => output.status.success(),
        Err(_) => false,
    };
    if trashed || !path.exists() {
        return Ok("trash");
    }
    // Irreversible: the `trash` CLI is unavailable or refused, so this is a
    // permanent unlink. See the doc comment for the confirmation contract.
    std::fs::remove_file(path).map_err(|error| error.to_string())?;
    Ok("unlink")
}

/// How a safe session delete removed the file (upstream `deleteSessionFile`'s
/// `method`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDeleteMethod {
    /// Moved to the OS trash.
    Trash,
    /// Permanently unlinked.
    Unlink,
}

impl SessionDeleteMethod {
    /// The upstream status line (`session-selector.ts:857`).
    pub fn status_message(self) -> &'static str {
        match self {
            SessionDeleteMethod::Trash => "Session moved to trash",
            SessionDeleteMethod::Unlink => "Session deleted",
        }
    }

    /// The stable wire value the phone reports to the PWA.
    pub fn wire_name(self) -> &'static str {
        match self {
            SessionDeleteMethod::Trash => "trash",
            SessionDeleteMethod::Unlink => "unlink",
        }
    }
}

/// Safely delete a session file: the target must exist, be a regular file, and
/// parse through [`crate::session_manager::SessionManager`] as a pi session
/// before anything is moved to the trash / unlinked.
///
/// The session-manager read proves the path is a session file (a random
/// `.jsonl` is refused, never trashed); the actual removal then uses the
/// upstream trash-first / unlink fallback. Failures carry the upstream
/// `Failed to delete:` detail.
pub fn delete_session(path: &Path) -> Result<SessionDeleteMethod, String> {
    if !path.exists() {
        return Err(format!("session file not found: {}", path.display()));
    }
    if !path.is_file() {
        return Err(format!("not a session file: {}", path.display()));
    }
    // Validate through the session reader BEFORE deleting: `open` checks the
    // JSONL header/version, so a non-session file is refused untouched.
    crate::coding_agent::session_resolve::open_session_tail_first(path)
        .map_err(|error| format!("not a pi session file: {}: {error}", path.display()))?;
    let path_buf = path.to_path_buf();
    match delete_session_file(&path_buf)? {
        "trash" => Ok(SessionDeleteMethod::Trash),
        _ => Ok(SessionDeleteMethod::Unlink),
    }
}
