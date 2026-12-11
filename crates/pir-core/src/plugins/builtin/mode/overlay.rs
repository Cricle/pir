//! The interactive foreman panel: the full-screen view behind `ctrl+shift+m`
//! and `/foreman panel`.
//!
//! The text shapes live in `pir-builtin-mode`'s `panel.rs`; this module is the
//! engine-side half — it owns the overlay component, its keys, and the latest
//! snapshot it renders. Opening it goes through `UiService::custom`, so it
//! rides the exact same admission/focus/key-routing/settlement invariants as
//! `/todos` and `/subagents`: one visible overlay, a bounded FIFO queue, Esc
//! closes, and a session switch dismisses it.
//!
//! Why a panel at all when the footer already prints `MODE:`/`PHASE:`: those
//! are one generic status row shared with every extension. Foreman is a
//! *different operating regime* — worktree isolation, a reviewer gate, an
//! approval queue that can block a run — and the user needs to see that
//! regime's whole state in one place, not infer it from three abbreviations.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::Value as JsonValue;

use super::panel::{self, ForemanSnapshot};
use crate::plugins::services::{
    DialogOptions, FactoryRenderContext, OverlayComponent, OverlayComponentFactory, OverlayDone,
};

/// How long the panel may stay open before the host retires it. A settings
/// panel has no work of its own to finish, so the long `/todos` budget is
/// right; Esc is the normal exit.
const PANEL_TIMEOUT_SECS: u64 = 60 * 60;

/// The snapshot source the panel re-reads on every repaint. Returning the
/// engine's state type is fine here: this module compiles only with the
/// `subagent` feature (the `mode` builtin rides it).
pub(super) type SnapshotSource = Arc<dyn Fn() -> ForemanSnapshot + Send + Sync>;

/// The open panel's component.
pub(super) struct ForemanPanel {
    /// Live state, re-read each frame so the phase and the approval queue
    /// never lag behind the footer.
    source: SnapshotSource,
    /// Called when the panel closes (`Esc`, the timeout, a session switch).
    done: OverlayDone,
    /// Set once the completion callback ran, so two close paths (a key and
    /// the host's dispose) cannot both resolve it.
    closed: AtomicBool,
}

impl ForemanPanel {
    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        (self.done)(JsonValue::Null);
    }

    /// The rows for one frame.
    ///
    /// The public path is [`OverlayComponent::render`]; this exists so a test
    /// can assert the panel tracked a state change without going through a
    /// terminal.
    pub(super) fn rows(&self, width: usize) -> Vec<String> {
        let snapshot = (self.source)();
        panel::panel_lines(&snapshot, width)
    }
}

impl OverlayComponent for ForemanPanel {
    fn render(&self, context: &FactoryRenderContext<'_>) -> Vec<String> {
        self.rows(context.width.max(24))
    }

    fn handle_input(&self, data: &str) {
        // Esc / q close, matching the `/todos` overlay's exit keys. Everything
        // else is ignored: the panel is read-only (decisions happen through
        // `/approvals`, which owns the approval dialog).
        match data {
            "\u{1b}" | "q" | "Q" => self.close(),
            _ => {}
        }
    }

    /// The phase and the approval queue move while the panel is open, so the
    /// host must repaint on its own cadence instead of caching one frame.
    fn live_refresh(&self) -> bool {
        true
    }
}

/// Builds one [`ForemanPanel`] per `custom` call.
pub(super) struct ForemanPanelFactory {
    pub(super) source: SnapshotSource,
}

impl OverlayComponentFactory for ForemanPanelFactory {
    fn create(&self, done: OverlayDone) -> Option<Arc<dyn OverlayComponent>> {
        Some(Arc::new(ForemanPanel {
            source: Arc::clone(&self.source),
            done,
            closed: AtomicBool::new(false),
        }))
    }
}

/// The dialog options every foreman panel opens with.
pub(super) fn panel_options() -> DialogOptions {
    DialogOptions::with_timeout(std::time::Duration::from_secs(PANEL_TIMEOUT_SECS))
}

/// Build one panel around a supplied snapshot source, for the integration
/// tests.
///
/// This is the seam the `todo` and `subagent` overlays already expose
/// (`todo_overlay_component_for_tests` / `overlay_component_for_tests`): the
/// component is engine-internal, and the test that pins "Esc closes exactly
/// once" must drive it directly rather than reach a terminal. A source
/// returning [`pir_builtin_mode::panel::ForemanSnapshot`] keeps every engine
/// type out of the caller.
#[doc(hidden)]
pub fn foreman_panel_for_tests(
    snapshot: std::sync::Arc<std::sync::RwLock<pir_builtin_mode::panel::ForemanSnapshot>>,
    done: OverlayDone,
) -> Arc<dyn OverlayComponent> {
    Arc::new(ForemanPanel {
        source: Arc::new(move || {
            snapshot
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }),
        done,
        closed: AtomicBool::new(false),
    })
}
