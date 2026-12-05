//! The services the non-interactive print host binds for native plugins.
//!
//! Print already pushes a full [`SessionContextSnapshot`](crate::plugins::services::SessionContextSnapshot)
//! through `PluginHost::update_session_context`, but it never bound a
//! [`PluginContext`](crate::plugins::context::PluginContext). Native builtins
//! that keep durable per-session sidecars (the `mode` builtin's
//! `<session>.foreman.jsonl` journal and `.mode.json` sidecar) read the
//! session path from `ctx.session()`, so without a bound service `/mode plan`
//! changed in-memory state and then forgot it: `submit_plan` returned a
//! pending approval that no later process could read (`pir foreman approve`
//! opens the journal by session path).
//!
//! Two services are bound, each for a reason print needs that a TUI host gets
//! for free:
//!
//! - [`PrintSessionService`]: the durable identity above, plus
//!   `mode() == Print` so a plugin can tell this one-shot host from a session
//!   host that merely has no UI attached.
//! - [`PrintStatusService`]: the status cells. Without it the `mode` builtin's
//!   `refresh_status` returned at its first `?` and every print run looked
//!   verified, including one whose `--check` never passed.
//!
//! Everything else (UI, message pump, tool service) stays at the trait
//! default (absent / headless): print has no interactive surface to bind.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::plugins::services::{SessionService, StatusService, StatusSnapshot, ToolInfo};

/// Session identity available to native plugins in `pir print`.
#[derive(Debug)]
pub struct PrintSessionService {
    id: Option<Arc<str>>,
    path: Option<Arc<Path>>,
    cwd: Arc<Path>,
    /// The serialized session entries the last `SESSION_CONTEXT` push carried
    /// (`snapshot.entries`). The interactive host answers
    /// `SessionService::entries()` from the snapshot it retains; print pushes
    /// the same snapshot through `update_session_context` but binds a plain
    /// service, so it must keep the latest entries itself or every native
    /// reader sees `None`.
    ///
    /// The `mode` builtin is the reader that matters: its verification gate
    /// treats a `None` snapshot as "this host cannot tell me" and fails closed,
    /// so a storage-less `--check` run could never settle as verified even
    /// after the model ran the declared command (measured on a live
    /// `pir print --no-session`).
    entries: RwLock<Option<Arc<serde_json::Value>>>,
    /// Every registered tool the print run can dispatch, as the typed defs
    /// `SessionService::all_tools` reports.
    ///
    /// The trait default is an EMPTY slice, so a host that binds a service
    /// without overriding this answers "there are no tools" to every native
    /// reader. The `mode` builtin is again the reader that matters: its
    /// `hidden_tool_declarations` walks `all_tools()` to decide what to hide,
    /// and with an empty list it hid NOTHING — a normal-mode `pir print`
    /// request therefore declared `submit_plan` (a plan-mode-only tool) in
    /// every prompt (measured: 881 B of a 20 268 B request). `mcp` derives its
    /// whole exposure surface from the same list.
    tools: RwLock<Arc<[ToolInfo]>>,
}

impl PrintSessionService {
    pub fn new(id: Option<String>, path: Option<PathBuf>, cwd: PathBuf) -> Self {
        Self {
            id: id.map(Arc::from),
            path: path.map(|path| Arc::from(path.as_path())),
            cwd: Arc::from(cwd.as_path()),
            entries: RwLock::new(None),
            tools: RwLock::new(Arc::from(Vec::new())),
        }
    }

    /// Record the tool surface this run can dispatch, so native readers that
    /// enumerate tools see the same set the request declares.
    ///
    /// Called once the loadout is resolved (before the first prompt). An empty
    /// list is a legitimate value and stays distinguishable from "never set"
    /// only by the fact that print always sets it before a run.
    pub fn set_tools(&self, tools: Arc<[ToolInfo]>) {
        *self
            .tools
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = tools;
    }

    /// Record the entries of the snapshot this host just pushed. Called next
    /// to `PluginHost::update_session_context` so the native read agrees with
    /// the JS face.
    ///
    /// A `Null` snapshot is normalized to an empty array. `pir print
    /// --no-session` has no session manager, so `print_session_snapshot`
    /// reports `Null` (the JS face's "no entries" value), but for this host
    /// that means *provably no history*, not *unknown history*. The `mode`
    /// gate fails closed on an unenumerable transcript, so leaving `Null`
    /// here made every storage-less `--check` run settle UNVERIFIED even
    /// after the model ran the declared command verbatim.
    pub fn set_entries(&self, entries: Arc<serde_json::Value>) {
        let entries = if entries.is_null() {
            Arc::new(serde_json::Value::Array(Vec::new()))
        } else {
            entries
        };
        *self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(entries);
    }
}

impl SessionService for PrintSessionService {
    fn session_id(&self) -> Option<Arc<str>> {
        self.id.clone()
    }

    /// The last pushed entries. `None` only before the first snapshot push.
    fn entries(&self) -> Option<Arc<serde_json::Value>> {
        self.entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Every registered tool this run can dispatch.
    ///
    /// The trait default is empty, which reads as "no tools exist" to
    /// `hidden_tool_declarations` and to `mcp`'s exposure derivation. Print
    /// knows the whole registry, so it reports it.
    fn all_tools(&self) -> Arc<[ToolInfo]> {
        Arc::clone(
            &self
                .tools
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// `Print`, so a plugin can tell this one-shot host from a session host
    /// that merely has no UI attached. The `mode` builtin uses it to refuse a
    /// foreman lane here: `pir print` has no terminal, so nobody can answer
    /// its reviewer gate and a delegation has no one to report to.
    fn mode(&self) -> crate::plugins::services::ExtensionMode {
        crate::plugins::services::ExtensionMode::Print
    }

    fn session_path(&self) -> Option<Arc<Path>> {
        self.path.clone()
    }

    fn cwd(&self) -> Option<Arc<Path>> {
        Some(Arc::clone(&self.cwd))
    }
}

/// Status cells for the non-interactive print host.
///
/// The `mode` builtin publishes its phase here (`mode_phase`), and the print
/// host reads it after the run to decide whether the verification gate ever
/// succeeded. Without a bound `StatusService`, `refresh_status` returned at its
/// first `?` and every print run looked verified — including one whose
/// `--check` never passed.
///
/// No repaint: print has no UI, so a cell write is a map write and nothing
/// else. Ordered so a multi-cell snapshot is deterministic.
#[derive(Debug, Default)]
pub struct PrintStatusService {
    cells: RwLock<BTreeMap<String, String>>,
}

impl PrintStatusService {
    pub fn new() -> Self {
        Self::default()
    }
}

impl StatusService for PrintStatusService {
    fn set_status(&self, key: &str, text: Option<&str>) {
        let mut cells = self
            .cells
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match text {
            Some(text) => {
                cells.insert(key.to_owned(), text.to_owned());
            }
            None => {
                cells.remove(key);
            }
        }
    }

    fn statuses(&self) -> StatusSnapshot {
        let cells = self
            .cells
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cells
            .iter()
            .map(|(key, text)| {
                (
                    Arc::<str>::from(key.as_str()),
                    Arc::<str>::from(text.as_str()),
                )
            })
            .collect::<Vec<_>>()
            .into()
    }
}
