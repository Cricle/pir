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

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

/// What a panel key decided.
///
/// The panel does not decide anything itself: the mode state owns the queue
/// and the decision's side effects (journal, worker allowance, follow-up
/// message), so the panel reports the intent and the host applies it — the
/// same split the plan panel's bus keys use.
pub(super) struct PanelDecision<'a> {
    pub(super) id: &'a str,
    pub(super) approved: bool,
    /// `Some` when the key was `r` (request changes): the host opens the
    /// editor for the feedback and denies with it. `None` for `a`/`d`.
    pub(super) request_changes: bool,
}

pub(super) type DecisionSink = Arc<dyn Fn(PanelDecision<'_>) + Send + Sync>;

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
    /// The pending record the panel is pointing at, as an index into the
    /// snapshot's `pending` list. A live index (not an id) because the queue
    /// shrinks as approvals settle: the render maps it into the current list
    /// every frame and clamps it, so a decided record can never leave the
    /// marker pointing past the end.
    selected: AtomicUsize,
    /// Where a decision goes. `None` for a read-only panel (the test seam and
    /// any host that opened the panel without a message service).
    decide: Option<DecisionSink>,
}

impl ForemanPanel {
    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        (self.done)(JsonValue::Null);
    }

    /// The index the marker sits on, clamped to the current queue.
    fn selection(&self, snapshot: &ForemanSnapshot) -> usize {
        let len = snapshot.pending.len();
        if len == 0 {
            return 0;
        }
        self.selected.load(Ordering::Relaxed).min(len - 1)
    }

    /// Move the marker by `delta`, clamped to `[0, len-1]` (no wrap-around: a
    /// short queue reads as one list, not a ring).
    fn move_selection(&self, snapshot: &ForemanSnapshot, delta: isize) {
        let len = snapshot.pending.len();
        if len == 0 {
            return;
        }
        let current = self.selection(snapshot) as isize;
        let next = (current + delta).clamp(0, len as isize - 1) as usize;
        self.selected.store(next, Ordering::Relaxed);
    }

    /// The record the marker points at, when the panel may decide it.
    fn selected_record<'a>(
        &self,
        snapshot: &'a ForemanSnapshot,
    ) -> Option<&'a pir_builtin_mode::ApprovalRecord> {
        self.decide.as_ref()?;
        snapshot.pending.get(self.selection(snapshot))
    }

    /// `a`/`d`/`r` on the marked record: report the intent and close.
    ///
    /// A decision closes the panel: the queue is the panel's one action, and
    /// leaving it open on a queue that just changed forces a second Esc for
    /// no reason. `r` (deny with feedback) applies to both kinds: a denied
    /// plan is revised, a denied worker delegation is refused with the same
    /// feedback so the foreman can pick a different approach instead of
    /// retrying the one the user rejected.
    fn decide_selected(&self, approved: bool, request_changes: bool) {
        let snapshot = (self.source)();
        let Some(record) = self.selected_record(&snapshot) else {
            return;
        };
        let Some(sink) = self.decide.as_ref() else {
            return;
        };
        sink(PanelDecision {
            id: &record.id,
            approved,
            request_changes,
        });
        self.close();
    }

    /// The rows for one frame.
    ///
    /// The public path is [`OverlayComponent::render`]; this exists so a test
    /// can assert the panel tracked a state change without going through a
    /// terminal.
    pub(super) fn rows(&self, width: usize) -> Vec<String> {
        let snapshot = (self.source)();
        let selected = self.decide.as_ref().map(|_| self.selection(&snapshot));
        if selected.is_none() {
            return panel::panel_lines(&snapshot, width);
        }
        panel::panel_lines_with_selection(&snapshot, width, selected)
    }
}

impl OverlayComponent for ForemanPanel {
    fn render(&self, context: &FactoryRenderContext<'_>) -> Vec<String> {
        self.rows(context.width.max(24))
    }

    fn handle_input(&self, data: &str) {
        // Esc / q close, matching the `/todos` overlay's exit keys.
        match data {
            "\u{1b}" | "q" | "Q" => self.close(),
            "\u{1b}[A" | "k" | "K" => {
                let snapshot = (self.source)();
                self.move_selection(&snapshot, -1);
            }
            "\u{1b}[B" | "j" | "J" => {
                let snapshot = (self.source)();
                self.move_selection(&snapshot, 1);
            }
            "a" | "A" | "\r" | "\n" => self.decide_selected(true, false),
            "d" | "D" => self.decide_selected(false, false),
            "r" | "R" => self.decide_selected(false, true),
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
    /// Where `a`/`d`/`r` send the decision. `None` keeps the panel read-only
    /// (a host with no message service could not deliver the follow-up the
    /// decision produces, so offering the keys would only drop them).
    pub(super) decide: Option<DecisionSink>,
}

impl OverlayComponentFactory for ForemanPanelFactory {
    fn create(&self, done: OverlayDone) -> Option<Arc<dyn OverlayComponent>> {
        Some(Arc::new(ForemanPanel {
            source: Arc::clone(&self.source),
            done,
            closed: AtomicBool::new(false),
            selected: AtomicUsize::new(0),
            decide: self.decide.clone(),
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
    // The test seam is read-only: a test that wants decisions uses
    // [`foreman_panel_decider_for_tests`].
    Arc::new(ForemanPanel {
        source: Arc::new(move || {
            snapshot
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }),
        done,
        closed: AtomicBool::new(false),
        selected: AtomicUsize::new(0),
        decide: None,
    })
}

/// [`foreman_panel_for_tests`] with a decision sink, so the `a`/`d`/`r` keys
/// can be pinned without a terminal.
///
/// The sink receives what the panel decided: `(id, approved, requestChanges)`.
#[doc(hidden)]
pub fn foreman_panel_decider_for_tests(
    snapshot: std::sync::Arc<std::sync::RwLock<pir_builtin_mode::panel::ForemanSnapshot>>,
    decided: std::sync::Arc<std::sync::Mutex<Vec<(String, bool, bool)>>>,
    done: OverlayDone,
) -> Arc<dyn OverlayComponent> {
    let sink: DecisionSink = Arc::new(move |decision: PanelDecision<'_>| {
        decided
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((
                decision.id.to_owned(),
                decision.approved,
                decision.request_changes,
            ));
    });
    Arc::new(ForemanPanel {
        source: Arc::new(move || {
            snapshot
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }),
        done,
        closed: AtomicBool::new(false),
        selected: AtomicUsize::new(0),
        decide: Some(sink),
    })
}
