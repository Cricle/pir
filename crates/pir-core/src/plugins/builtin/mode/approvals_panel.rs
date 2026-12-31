//! `/approvals` as a key-driven panel.
//!
//! The selector menu (`run_approval_ui`'s fallback) came first and still
//! serves hosts whose `ctx.ui.custom` is unavailable, but every other
//! decision surface in this plugin — the mode panel and the plan panel —
//! decides with bare `a`/`d`/`r` keys. Opening the queue as a live panel gives
//! the three surfaces one key map:
//!
//! - `a` approve the marked request
//! - `d` deny it
//! - `r` deny with feedback (the editor opens after the panel closes)
//! - `w` approve & delegate (plans only: install the contract, switch to
//!   foreman, hand the tasks to workers)
//! - `ctrl+a` approve every pending request (confirmed first; the one bulk
//!   action, so it is not on a letter key)
//! - `Esc`/`q` close without deciding
//!
//! The panel itself decides nothing: it resolves one action as JSON through
//! `done`, and [`apply_panel_action`] applies it through the same
//! `decide_approval` + `apply_decision` path the selector uses. That keeps
//! the journal, the worker allowance and the follow-up message owned by one
//! place, exactly like [`super::overlay::ForemanPanel`].

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::{json, Value as JsonValue};

use super::foreman::apply_decision;
use super::*;
use crate::plugins::services::{
    FactoryRenderContext, OverlayComponent, OverlayComponentFactory, OverlayDone, UiService,
};

/// A decision panel has no work of its own to finish; the long `/todos`
/// budget is right and Esc is the normal exit.
const PANEL_TIMEOUT_SECS: u64 = 60 * 60;

/// The rows' data source, re-read every frame.
///
/// Approvals settle from other surfaces (the plan panel, a phone, a detached
/// `pir foreman approve`) while this panel is open; a cached list would keep
/// offering a record that is no longer decidable.
pub(super) type SnapshotSource = Arc<dyn Fn() -> ApprovalsSnapshot + Send + Sync>;

/// Everything the panel draws.
///
/// The sidecar is carried whole: only the selected plan's details are
/// rendered, but the selection moves between frames while the plan file does
/// not, so reading it once per snapshot is cheaper than once per key.
#[derive(Clone, Default)]
pub(super) struct ApprovalsSnapshot {
    /// The active mode's label (`plan`, `foreman`, `normal`).
    pub(super) mode: String,
    pub(super) pending: Vec<ApprovalRecord>,
    /// The current plan sidecar, when the session has one.
    pub(super) plan: Option<pir_builtin_mode::PlanFile>,
    /// The session cwd, tail-first (`…\leaf`), for worker approvals: they
    /// start work in the user's filesystem and the directory is the
    /// identifying part of the request.
    pub(super) cwd: Option<String>,
}

/// Gather the live state the panel renders.
fn approvals_snapshot(state: &Arc<ModeState>) -> ApprovalsSnapshot {
    // A request past its 24h window must not be offered as decidable; the
    // selector path expires before listing for the same reason.
    state.expire_stale_approvals();
    let plan = state
        .plan_file_path()
        .and_then(|path| state.read_plan_file_cached(&path).ok().flatten());
    let cwd = state
        .context()
        .and_then(|context| context.session_arc())
        .and_then(|session| session.cwd())
        .map(|cwd| {
            let text = cwd.to_string_lossy();
            let tail = text.rsplit(['/', '\\']).next().unwrap_or(&text);
            if tail.is_empty() {
                text.into_owned()
            } else {
                format!("…{}{}", std::path::MAIN_SEPARATOR, tail)
            }
        });
    ApprovalsSnapshot {
        mode: state.mode().label().to_owned(),
        pending: state.pending_approvals(),
        plan,
        cwd,
    }
}

/// The review text for one plan approval, from data already in memory.
///
/// Shared with the selector's read-only review entry (which reads the sidecar
/// first), so the two surfaces cannot describe one id differently. The
/// sidecar's structured fields are review-only: approval installs the
/// contract, not a patch.
pub(super) fn plan_review_text(
    record: &ApprovalRecord,
    sidecar: Option<&pir_builtin_mode::PlanFile>,
) -> String {
    let mut text = record.plan.clone().unwrap_or_default();
    // The sidecar belongs to the submission with this approval id; a record
    // from an older generation (a re-submission already replaced the file)
    // must not borrow another plan's details.
    let sidecar = sidecar.filter(|plan| plan.approval.as_deref() == Some(record.id.as_str()));
    if !record.tasks.is_empty() {
        text.push_str("\n\nSteps:");
        for task in &record.tasks {
            text.push_str(&format!("\n{}. {}", task.id, task.subject));
            let acceptance = sidecar
                .and_then(|plan| plan.tasks.iter().find(|line| line.id == task.id))
                .and_then(|line| line.acceptance.as_deref())
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .or_else(|| {
                    task.acceptance
                        .as_deref()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                });
            if let Some(acceptance) = acceptance {
                text.push_str(&format!(" — accept: {acceptance}"));
            }
        }
    }
    if let Some(verification) = record.verification.as_ref() {
        let commands = verification.display();
        if !commands.trim().is_empty() {
            text.push_str("\n\nAcceptance commands:\n");
            text.push_str(commands.trim());
        }
    }
    if let Some(plan) = sidecar {
        if let Some(approach) = plan
            .approach
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            text.push_str("\n\nApproach:\n");
            text.push_str(approach);
        }
        if !plan.files.is_empty() {
            text.push_str("\n\nFiles:");
            for file in &plan.files {
                text.push_str(&format!("\n- {}", file.path));
                if !file.change.trim().is_empty() {
                    text.push_str(&format!(" — {}", file.change.trim()));
                }
            }
        }
        if let Some(diff) = plan
            .diff
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            text.push_str("\n\nDiff (preview only):\n");
            text.push_str(diff);
        }
    }
    text
}

/// The open panel's component.
struct ApprovalsPanel {
    source: SnapshotSource,
    done: OverlayDone,
    /// Set once the completion callback ran, so two close paths (a key and
    /// the host's dispose) cannot both resolve it.
    closed: AtomicBool,
    /// Index into the snapshot's `pending` list. A live index, not an id:
    /// the queue shrinks as approvals settle, and the render clamps it so a
    /// decided record cannot leave the marker past the end.
    selected: AtomicUsize,
    /// First row of the scrollable body.
    offset: AtomicUsize,
    /// Set by `G`: the next render jumps to the last page.
    to_end: AtomicBool,
    /// Last visible body height handed in by the host; `PgUp/PgDn` step by it.
    viewport: AtomicUsize,
}

impl ApprovalsPanel {
    fn close(&self, value: JsonValue) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        (self.done)(value);
    }

    fn selection(&self, snapshot: &ApprovalsSnapshot) -> usize {
        let len = snapshot.pending.len();
        if len == 0 {
            return 0;
        }
        self.selected.load(Ordering::Relaxed).min(len - 1)
    }

    /// Move the marker by `delta`, clamped to `[0, len-1]` (no wrap-around).
    fn move_selection(&self, snapshot: &ApprovalsSnapshot, delta: isize) {
        let len = snapshot.pending.len();
        if len == 0 {
            return;
        }
        let current = self.selection(snapshot) as isize;
        let next = (current + delta).clamp(0, len as isize - 1) as usize;
        self.selected.store(next, Ordering::Relaxed);
    }

    /// `↑`/`↓` (and `j`/`k`): pick among several pending records, scroll one
    /// record's details.
    ///
    /// A queue needs a cursor; a single record needs its long plan to scroll.
    /// The two never compete because a one-record queue has nothing to pick.
    /// Moving the marker jumps back to the top: the next record's review
    /// starts at its own beginning, not the previous plan's scroll offset.
    fn move_or_scroll(&self, delta: isize) {
        let snapshot = (self.source)();
        if snapshot.pending.len() > 1 {
            self.move_selection(&snapshot, delta);
            self.to_end.store(false, Ordering::SeqCst);
            self.offset.store(0, Ordering::SeqCst);
        } else {
            self.scroll_by(delta);
        }
    }

    /// Resolve one action on the marked record.
    ///
    /// `w` is plan-only: a worker delegation has nothing to delegate, so the
    /// key is a no-op there instead of an approval with a different meaning.
    fn act(&self, action: &str) -> bool {
        let snapshot = (self.source)();
        if action == "approve_all" {
            if snapshot.pending.len() < 2 {
                return false;
            }
            self.close(json!({ "action": "approve_all" }));
            return true;
        }
        let Some(record) = snapshot.pending.get(self.selection(&snapshot)) else {
            return false;
        };
        if action == "delegate" && record.kind != ApprovalKind::Plan {
            return false;
        }
        self.close(json!({ "action": action, "id": record.id }));
        true
    }

    fn scroll_by(&self, delta: isize) {
        let current = self.offset.load(Ordering::SeqCst) as isize;
        self.offset.store(
            current.saturating_add(delta).max(0) as usize,
            Ordering::SeqCst,
        );
    }

    fn scroll_offset(&self, rows: usize, viewport: usize) -> usize {
        self.offset
            .load(Ordering::SeqCst)
            .min(rows.saturating_sub(viewport))
    }

    /// The rows for one frame (no height budget applied).
    fn rows(&self, width: usize) -> Vec<String> {
        let snapshot = (self.source)();
        let selected = self.selection(&snapshot);
        let count = snapshot.pending.len();
        let noun = if count == 1 { "approval" } else { "approvals" };
        let mut lines = vec![clip(
            &format!(
                "Approvals · {count} {noun} pending · mode {}",
                snapshot.mode
            ),
            width,
        )];
        if count == 0 {
            lines.push(String::new());
            lines.push(clip("Nothing is waiting for a decision.", width));
            lines.push(String::new());
            lines.push(clip("Esc closes", width));
            return lines;
        }
        lines.push(String::new());
        for (index, record) in snapshot.pending.iter().enumerate() {
            let marker = if index == selected { "→" } else { "◆" };
            let mut row = format!(
                "  {marker} {} {} · {}",
                record.kind.label(),
                record.id,
                record.summary
            );
            if record.kind == ApprovalKind::Plan && !record.tasks.is_empty() {
                row.push_str(&format!(" · {} steps", record.tasks.len()));
            }
            if record.kind == ApprovalKind::Worker {
                if let Some(cwd) = snapshot.cwd.as_deref() {
                    row.push_str(&format!(" · cwd={cwd}"));
                }
            }
            lines.push(clip(&row, width));
        }
        if let Some(record) = snapshot.pending.get(selected) {
            lines.push(String::new());
            lines.extend(detail_rows(record, &snapshot, width));
        }
        lines.push(String::new());
        lines.push(clip(&self.hint(&snapshot, selected), width));
        lines
    }

    fn hint(&self, snapshot: &ApprovalsSnapshot, selected: usize) -> String {
        let plan = snapshot
            .pending
            .get(selected)
            .is_some_and(|record| record.kind == ApprovalKind::Plan);
        let mut parts = vec!["↑/↓ select", "a approve", "d deny", "r deny with feedback"];
        if plan {
            parts.push("w approve & delegate");
        }
        if snapshot.pending.len() > 1 {
            parts.push("ctrl+a approve all");
        }
        parts.push("Esc closes");
        parts.join(" · ")
    }
}

/// One record's review section: the plan's prose and structured fields, or
/// the worker request's scope.
fn detail_rows(record: &ApprovalRecord, snapshot: &ApprovalsSnapshot, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    match record.kind {
        ApprovalKind::Plan => {
            lines.push(clip(&format!("Plan {} — review", record.id), width));
            for line in plan_review_text(record, snapshot.plan.as_ref()).lines() {
                let line = line.trim_end();
                if line.is_empty() {
                    lines.push(String::new());
                    continue;
                }
                for wrapped in
                    pir_builtin_mode::panel::wrap_display(line, width.saturating_sub(2), 200)
                {
                    lines.push(format!("  {wrapped}"));
                }
            }
        }
        ApprovalKind::Worker => {
            lines.push(clip(&format!("Worker {} — delegation", record.id), width));
            lines.push(clip(&format!("  {}", record.summary), width));
            if let Some(cwd) = snapshot.cwd.as_deref() {
                lines.push(clip(&format!("  cwd: {cwd}"), width));
            }
            lines.push(clip(
                "  Approving admits this worker; it starts in the session's workspace.",
                width,
            ));
        }
    }
    lines
}

impl OverlayComponent for ApprovalsPanel {
    fn render(&self, context: &FactoryRenderContext<'_>) -> Vec<String> {
        let width = context.width.max(24);
        let all = self.rows(width);
        let Some(height) = context.height else {
            return all;
        };
        // Keep the key hint fixed and page the rest; `height` already excludes
        // the frame chrome.
        let viewport = height.saturating_sub(1).max(1);
        self.viewport.store(viewport, Ordering::SeqCst);
        if all.len() <= height {
            self.offset.store(0, Ordering::SeqCst);
            return all;
        }
        let body = &all[..all.len().saturating_sub(1)];
        let hint = all.last().cloned().unwrap_or_default();
        let offset = if self.to_end.swap(false, Ordering::SeqCst) {
            body.len().saturating_sub(viewport)
        } else {
            self.scroll_offset(body.len(), viewport)
        };
        self.offset.store(offset, Ordering::SeqCst);
        let mut out: Vec<String> = body.iter().skip(offset).take(viewport).cloned().collect();
        let more = offset + viewport < body.len();
        let hint = if more || offset > 0 {
            format!("{hint}  [{}/{}]", offset + 1, body.len())
        } else {
            hint
        };
        out.push(hint);
        out
    }

    fn handle_input(&self, data: &str) {
        // The exact upper bound is a render-time function of width; the
        // handler only moves the offset and `render` trims it to the last
        // page. `viewport` is the last height the host handed in.
        let viewport = self.viewport.load(Ordering::SeqCst).max(1);
        match data {
            "\u{1b}" | "q" | "Q" => self.close(JsonValue::Null),
            "\u{1b}[A" | "k" | "K" => self.move_or_scroll(-1),
            "\u{1b}[B" | "j" | "J" => self.move_or_scroll(1),
            "\u{1b}[5~" => self.scroll_by(-(viewport as isize)),
            "\u{1b}[6~" => self.scroll_by(viewport as isize),
            "\u{1b}[H" | "\u{1b}[1~" | "g" => {
                self.to_end.store(false, Ordering::SeqCst);
                self.offset.store(0, Ordering::SeqCst);
            }
            "\u{1b}[F" | "\u{1b}[4~" | "G" => {
                self.to_end.store(true, Ordering::SeqCst);
            }
            // Ctrl+A (0x01): the one bulk action, confirmed by the host.
            // Deliberately not a letter key — a caps-lock `A` meaning
            // "approve everything" would be the panel's worst accident.
            "\u{1}" => {
                self.act("approve_all");
            }
            "a" | "A" => {
                self.act("approve");
            }
            "d" | "D" => {
                self.act("deny");
            }
            "r" | "R" => {
                self.act("deny_feedback");
            }
            "w" | "W" => {
                self.act("delegate");
            }
            _ => {}
        }
    }

    fn live_refresh(&self) -> bool {
        true
    }
}

/// Builds one [`ApprovalsPanel`] per `custom` call.
pub(super) struct ApprovalsPanelFactory {
    pub(super) source: SnapshotSource,
}

impl OverlayComponentFactory for ApprovalsPanelFactory {
    fn create(&self, done: OverlayDone) -> Option<Arc<dyn OverlayComponent>> {
        Some(Arc::new(ApprovalsPanel {
            source: Arc::clone(&self.source),
            done,
            closed: AtomicBool::new(false),
            selected: AtomicUsize::new(0),
            offset: AtomicUsize::new(0),
            to_end: AtomicBool::new(false),
            viewport: AtomicUsize::new(1),
        }))
    }
}

/// Open the panel and wait for one action (or a dismissal).
///
/// `Unavailable` means the host does not implement `ctx.ui.custom`; the caller
/// then falls back to the selector menu, which every host with a `select` can
/// render. Any other failure is reported instead of silently opening a second
/// dialog the user did not ask for.
pub(super) async fn open_approvals_panel(
    state: &Arc<ModeState>,
    ui: Arc<dyn UiService>,
) -> Result<Option<JsonValue>, crate::plugins::services::PluginServiceError> {
    let source_state = Arc::clone(state);
    let factory: Arc<dyn OverlayComponentFactory> = Arc::new(ApprovalsPanelFactory {
        source: Arc::new(move || approvals_snapshot(&source_state)),
    });
    ui.custom(
        factory,
        DialogOptions::with_timeout(std::time::Duration::from_secs(PANEL_TIMEOUT_SECS)),
    )
    .await
}

/// Apply one resolved panel action.
///
/// This is the selector path's decision tail, shared: a panel key and a menu
/// entry must produce the same journal record, allowance and follow-up text.
pub(super) async fn apply_panel_action(
    state: &Arc<ModeState>,
    ui: Arc<dyn UiService>,
    messages: Option<Arc<dyn crate::plugins::services::MessageService>>,
    action: JsonValue,
) -> String {
    let Some(name) = action.get("action").and_then(JsonValue::as_str) else {
        return "Approval cancelled.".to_owned();
    };
    if name == "approve_all" {
        let pending = state.pending_approvals();
        if pending.is_empty() {
            return "No pending approvals.".to_owned();
        }
        let confirmed = ui
            .confirm(
                "Approve all approvals",
                &format!(
                    "Approve all {} pending request(s)? This admits the work they gate.",
                    pending.len()
                ),
                DialogOptions::default(),
            )
            .await
            .ok()
            .flatten()
            .unwrap_or(false);
        if !confirmed {
            return "Approval cancelled.".to_owned();
        }
        let mut count = 0usize;
        let mut approved_plan = false;
        for approval in pending {
            if let Some(record) = state.decide_approval(&approval.id, true) {
                approved_plan |= record.kind == ApprovalKind::Plan;
                apply_decision(state, messages.as_deref(), &record, true, None, false);
                count += 1;
            }
        }
        return if approved_plan {
            format!(
                "Approved {count} request(s); executing the plan under its verification contract."
            )
        } else {
            format!("Approved {count} request(s).")
        };
    }
    let Some(id) = action.get("id").and_then(JsonValue::as_str) else {
        return "Approval cancelled.".to_owned();
    };
    match name {
        "approve" | "deny" | "deny_feedback" => {
            decide_with_feedback(state, &ui, messages.as_deref(), name, id).await
        }
        "delegate" => {
            // `apply_decision` degrades to a local execution when the host
            // has no foreman mode; say so instead of promising a switch that
            // will not happen.
            let delegating = state.knows_mode("foreman");
            if let Some(record) = state.decide_approval(id, true) {
                apply_decision(state, messages.as_deref(), &record, true, None, true);
                return if delegating {
                    format!(
                        "Approved plan {}; switching to foreman to delegate its tasks.",
                        record.id
                    )
                } else {
                    format!(
                        "Approved plan {}; no foreman mode is installed, so the contract \
                         executes in this session.",
                        record.id
                    )
                };
            }
            format!("Plan approval {id} is no longer pending.")
        }
        _ => "Approval cancelled.".to_owned(),
    }
}

/// Decide one record, collecting deny feedback through the editor first.
///
/// A cancelled editor is a cancelled request: the record stays queued instead
/// of being denied behind the user's back.
pub(super) async fn decide_with_feedback(
    state: &Arc<ModeState>,
    ui: &Arc<dyn UiService>,
    messages: Option<&dyn crate::plugins::services::MessageService>,
    decision: &str,
    id: &str,
) -> String {
    let approved = decision == "approve";
    let mut feedback: Option<String> = None;
    if decision == "deny_feedback" {
        let label = state
            .pending_approvals()
            .iter()
            .find(|record| record.id == id)
            .map(|record| record.kind.label())
            .unwrap_or("plan");
        match ui
            .editor(
                &format!("Deny {label} {id} with feedback"),
                Some(""),
                DialogOptions::default(),
            )
            .await
        {
            Ok(Some(text)) => {
                let text = text.trim().to_owned();
                if text.is_empty() {
                    return "Approval cancelled.".to_owned();
                }
                feedback = Some(text);
            }
            Ok(None) | Err(_) => return "Approval cancelled.".to_owned(),
        }
    }
    if let Some(record) = state.decide_approval(id, approved) {
        apply_decision(
            state,
            messages,
            &record,
            approved,
            feedback.as_deref(),
            false,
        );
        return match (record.kind == ApprovalKind::Plan, approved) {
            (true, true) => format!(
                "Approved plan {}; switching to normal mode to execute the verification contract.",
                record.id
            ),
            (true, false) if feedback.is_some() => format!(
                "Denied plan {} with feedback. Still in plan mode; the model revises the plan \
                 with your notes.",
                record.id
            ),
            (true, false) => format!(
                "Denied plan {}. Still in plan mode; revise it and call submit_plan again.",
                record.id
            ),
            (false, true) => format!("Approved worker {}.", record.id),
            (false, false) if feedback.is_some() => {
                format!("Denied worker {} with feedback.", record.id)
            }
            (false, false) => format!("Denied worker {}.", record.id),
        };
    }
    "Approval was already decided.".to_owned()
}

/// Test seam: build the panel over an explicit queue without a plugin.
///
/// The component is engine-internal, and a test that pins "Esc resolves
/// exactly once" or "`w` ignores a worker" must drive it directly rather than
/// reach a terminal; only public engine types cross the seam.
#[doc(hidden)]
pub fn approvals_panel_for_tests(
    pending: Vec<pir_builtin_mode::ApprovalRecord>,
    plan: Option<pir_builtin_mode::PlanFile>,
    cwd: Option<String>,
    done: OverlayDone,
) -> Arc<dyn OverlayComponent> {
    let snapshot = Arc::new(std::sync::RwLock::new(ApprovalsSnapshot {
        mode: "plan".to_owned(),
        pending,
        plan,
        cwd,
    }));
    Arc::new(ApprovalsPanel {
        source: Arc::new(move || {
            snapshot
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }),
        done,
        closed: AtomicBool::new(false),
        selected: AtomicUsize::new(0),
        offset: AtomicUsize::new(0),
        to_end: AtomicBool::new(false),
        viewport: AtomicUsize::new(1),
    })
}

fn clip(line: &str, width: usize) -> String {
    pir_builtin_mode::panel::clip(line, width)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pir_builtin_mode::{ApprovalRecord, PlanFile, PlanTask, Verification};

    fn rendered(component: &Arc<dyn OverlayComponent>) -> Vec<String> {
        component.render(&FactoryRenderContext {
            width: 100,
            height: None,
            theme: None,
            footer_data: None,
            request_render: None,
        })
    }

    fn decided() -> (Arc<std::sync::Mutex<Vec<JsonValue>>>, OverlayDone) {
        let values = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&values);
        let done: OverlayDone = Arc::new(move |value| {
            sink.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(value);
        });
        (values, done)
    }

    fn plan_record(id: &str) -> ApprovalRecord {
        ApprovalRecord::plan_with_verification(
            id.to_owned(),
            "call-plan".to_owned(),
            "add the helper".to_owned(),
            "1. read the file\n2. add a helper\n3. run tests".to_owned(),
            Some(Verification(vec!["cargo test".to_owned()])),
        )
        .with_tasks(vec![
            PlanTask::new(1, "read the file"),
            PlanTask::new(2, "add a helper"),
        ])
    }

    fn worker_record(id: &str) -> ApprovalRecord {
        ApprovalRecord::requested(
            id.to_owned(),
            "call-worker".to_owned(),
            "delegate: refactor auth".to_owned(),
        )
    }

    #[test]
    fn the_panel_renders_the_queue_marker_and_plan_details() {
        let plan = PlanFile {
            plan: "1. read\n2. write".to_owned(),
            approval: Some("p1".to_owned()),
            approach: Some("extract a helper".to_owned()),
            files: vec![pir_builtin_mode::PlanFileEntry {
                path: "src/lib.rs".to_owned(),
                change: "add the helper".to_owned(),
            }],
            diff: Some("+ fn helper() {}".to_owned()),
            tasks: vec![PlanTask {
                acceptance: Some("cargo test helper".to_owned()),
                ..PlanTask::new(1, "read the file")
            }],
            ..PlanFile::default()
        };
        let (values, done) = decided();
        let panel = approvals_panel_for_tests(
            vec![plan_record("p1"), worker_record("w1")],
            Some(plan),
            Some("…\\project".to_owned()),
            done,
        );
        let rows = rendered(&panel);
        let text = rows.join("\n");
        assert!(text.contains("2 approvals pending"), "{text}");
        assert!(text.contains("→ plan p1"), "{text}");
        assert!(text.contains("◆ worker w1"), "{text}");
        assert!(text.contains("cwd=…\\project"), "{text}");
        assert!(text.contains("Approach:"), "{text}");
        assert!(text.contains("src/lib.rs"), "{text}");
        assert!(text.contains("Acceptance commands:"), "{text}");
        assert!(text.contains("cargo test"), "{text}");
        assert!(text.contains("Diff (preview only):"), "{text}");
        assert!(text.contains("accept: cargo test helper"), "{text}");
        assert!(text.contains("w approve & delegate"), "{text}");
        assert!(values.lock().unwrap().is_empty(), "render must not decide");
    }

    #[test]
    fn letter_keys_resolve_the_marked_record_once() {
        let (values, done) = decided();
        let panel = approvals_panel_for_tests(
            vec![plan_record("p1"), worker_record("w1")],
            None,
            None,
            done,
        );
        panel.handle_input("j");
        panel.handle_input("a");
        // A second key after the decision must not resolve again.
        panel.handle_input("d");
        let values = values.lock().unwrap().clone();
        assert_eq!(
            values,
            vec![json!({"action": "approve", "id": "w1"})],
            "the marker moved before the decision, and the panel closed"
        );
    }

    #[test]
    fn w_delegates_a_plan_and_ignores_a_worker() {
        let (values, done) = decided();
        let panel = approvals_panel_for_tests(vec![worker_record("w1")], None, None, done);
        panel.handle_input("w");
        assert!(
            values.lock().unwrap().is_empty(),
            "a worker has nothing to delegate"
        );

        let (values, done) = decided();
        let panel = approvals_panel_for_tests(vec![plan_record("p1")], None, None, done);
        panel.handle_input("w");
        assert_eq!(
            values.lock().unwrap().clone(),
            vec![json!({"action": "delegate", "id": "p1"})]
        );
    }

    #[test]
    fn esc_cancels_with_null_and_enter_does_nothing() {
        let (values, done) = decided();
        let panel = approvals_panel_for_tests(vec![plan_record("p1")], None, None, done);
        // Enter is deliberately not a decision key: opening the panel to read
        // the plan must never approve it.
        panel.handle_input("\r");
        assert!(values.lock().unwrap().is_empty(), "enter must not decide");
        panel.handle_input("\u{1b}");
        assert_eq!(values.lock().unwrap().clone(), vec![JsonValue::Null]);
    }

    #[test]
    fn ctrl_a_offers_approve_all_only_for_a_multi_item_queue() {
        let (values, done) = decided();
        let panel = approvals_panel_for_tests(vec![plan_record("p1")], None, None, done);
        panel.handle_input("\u{1}");
        assert!(
            values.lock().unwrap().is_empty(),
            "one pending record needs no bulk action"
        );

        let (values, done) = decided();
        let panel = approvals_panel_for_tests(
            vec![plan_record("p1"), worker_record("w1")],
            None,
            None,
            done,
        );
        panel.handle_input("\u{1}");
        assert_eq!(
            values.lock().unwrap().clone(),
            vec![json!({"action": "approve_all"})]
        );
    }

    #[test]
    fn the_empty_queue_explains_itself_and_closes_with_esc() {
        let (values, done) = decided();
        let panel = approvals_panel_for_tests(Vec::new(), None, None, done);
        let text = rendered(&panel).join("\n");
        assert!(text.contains("Nothing is waiting"), "{text}");
        panel.handle_input("\u{1b}");
        assert_eq!(values.lock().unwrap().clone(), vec![JsonValue::Null]);
    }
}
