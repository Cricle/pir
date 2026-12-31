//! Public helpers for the detached `pir foreman` CLI.
//!
//! The mode plugin owns the live state; this module is the small bridge that
//! reads its sidecar/journal and applies approval decisions from a separate
//! process. It deliberately exposes plain strings rather than the plugin's
//! internal enums.

use std::path::Path;

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForemanRouter {
    Inline,
    Process,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForemanApprovals {
    Auto,
    Manual,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForemanApproval {
    pub id: String,
    pub call: String,
    pub summary: String,
    pub state: String,
    pub kind: String,
    /// The submitted plan text when `kind == "plan"`.
    pub plan: Option<String>,
    /// The execution verification contract when `kind == "plan"`.
    pub verification: Option<String>,
    /// The ordered plan steps (the detached decision must hand the resumed
    /// run the same checklist the live approval does).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<pir_builtin_mode::PlanTask>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForemanStatus {
    pub mode: String,
    pub phase: String,
    pub generation: u32,
    pub nudges: u32,
    pub allow_next_worker: bool,
    pub pending: Vec<ForemanApproval>,
}

/// Write the `.mode.json` sidecar that the detached child restores on start.
pub fn write_running_sidecar(
    session_path: &Path,
    worktree: bool,
    router: ForemanRouter,
    approvals: ForemanApprovals,
) -> std::io::Result<()> {
    use crate::plugins::builtin::mode::{
        start_foreman_session, ApprovalMode, ModeSettings, RouterMode,
    };
    let settings = ModeSettings {
        approvals: match approvals {
            ForemanApprovals::Auto => ApprovalMode::Auto,
            ForemanApprovals::Manual => ApprovalMode::Manual,
        },
        router: match router {
            ForemanRouter::Inline => RouterMode::Inline,
            ForemanRouter::Process => RouterMode::Process,
        },
        worktree,
    };
    start_foreman_session(session_path, settings)?;
    Ok(())
}

/// Whether a finished run's journal says its gate never passed.
///
/// Every phase other than `VERIFIED` is a failure of the contract:
/// `UNVERIFIED`/`REWORK` are the gate's own terminal states, and
/// `PLANNING`/`DELEGATING`/`REVIEW` mean the run ended before the gate was
/// reachable — e.g. a foreman that refused to delegate and answered directly
/// (measured: journal `PLANNING`, exit 0, no report). Treating only
/// `UNVERIFIED` as failure let both classes report success.
///
/// The one exception is a run paused on an approval: it is not finished, so
/// `foreman run` prints the pause instructions and exits 0.
fn run_is_unverified(phase: &str, has_pending_approval: bool) -> bool {
    phase != "VERIFIED" && !has_pending_approval
}

/// The error message a strict foreman run must report when the journal says
/// the reviewer/evidence gate never passed. `None` covers a verified run, a
/// run paused on an approval, and a run that never wrote a journal (nothing to
/// gate on).
///
/// Foreground `foreman run` and the detached job child (via
/// `PIR_FOREMAN_STRICT_EXIT`) share this rule so CI sees one exit-code
/// contract for both launch modes.
pub fn unverified_exit_error(session_path: &Path) -> Option<String> {
    let status = read_status(session_path)?;
    run_is_unverified(&status.phase, !status.pending.is_empty()).then(|| {
        format!(
            "foreman run finished UNVERIFIED (the verification gate never passed; phase {}); \
             see {}",
            status.phase,
            session_path.display()
        )
    })
}

/// Read the durable foreman state. `None` means no journal has been written.
pub fn read_status(session_path: &Path) -> Option<ForemanStatus> {
    let state = crate::plugins::builtin::mode::read_journal_state(session_path)?;
    // A request past its expiry window is not decidable; listing it as
    // pending sends the user to an `approve` that can only fail. Keep the
    // journal record (audit) but not the actionable listing.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    Some(ForemanStatus {
        mode: state.mode.label().to_owned(),
        phase: state.phase.label().to_owned(),
        generation: state.generation,
        nudges: state.nudges,
        allow_next_worker: state.allow_next_worker,
        pending: state
            .approvals
            .into_iter()
            .filter(|record| record.is_pending() && !record.is_expired_at(now))
            .map(|record| ForemanApproval {
                id: record.id,
                call: record.call,
                summary: record.summary,
                state: record.state.label().to_owned(),
                kind: record.kind.label().to_owned(),
                plan: record.plan.clone(),
                verification: record.verification.as_ref().map(|v| v.display()),
                tasks: record.tasks.clone(),
                created_at_ms: record.created_at_ms,
            })
            .collect(),
    })
}

/// Decide approvals with their TRANSCRIPT turns written first.
///
/// M75/L25: the detached CLI used to call [`decide_approval`] and only then
/// append the `foreman_approval` custom-message turns. If the append failed
/// (disk full, read-only transcript, a concurrent writer), the journal already
/// held the decision while the resumed run had no turn telling the model about
/// it — the approval was consumed invisibly and could not be retried. Here the
/// caller's `append` runs for every pending target BEFORE anything is decided:
/// on failure the request stays pending and the command fails cleanly.
///
/// The target set is resolved with the same rules [`read_status`] uses
/// (pending + not expired) plus the `id` filter, so an unknown or
/// already-decided id fails without writing either side.
pub fn decide_approval_with_transcript<F>(
    session_path: &Path,
    id: Option<&str>,
    approved: bool,
    mut append: F,
) -> Result<Vec<ForemanApproval>, String>
where
    F: FnMut(&ForemanApproval) -> Result<(), String>,
{
    let status = read_status(session_path).ok_or_else(|| {
        "this session has no foreman journal; start it with /mode foreman or pir foreman run"
            .to_owned()
    })?;
    let targets: Vec<ForemanApproval> = status
        .pending
        .into_iter()
        .filter(|record| id.is_none_or(|id| id == record.id))
        .collect();
    if targets.is_empty() {
        return Err(match id {
            Some(id) => format!(
                "approval {id} is not pending (unknown id, already decided, or expired after 24h); run `pir foreman status` to see pending approvals"
            ),
            None => "no pending approvals to decide".to_owned(),
        });
    }
    for record in &targets {
        append(record)?;
    }
    decide_approval(session_path, id, approved)
}

/// Apply an approval decision and persist it. `id=None` decides every pending
/// approval. When an approved plan is decided, the session sidecar is switched
/// to normal mode so the detached execution child starts with full tools.
pub fn decide_approval(
    session_path: &Path,
    id: Option<&str>,
    approved: bool,
) -> Result<Vec<ForemanApproval>, String> {
    crate::plugins::builtin::mode::decide_approval_for_session(session_path, id, approved).map(
        |records| {
            let has_approved_plan = approved
                && records.iter().any(|record| {
                    record.kind == crate::plugins::builtin::mode::ModeApprovalKind::Plan
                });
            if has_approved_plan {
                crate::plugins::builtin::mode::mark_normal_after_plan(session_path);
            }
            records
                .into_iter()
                .map(|record| ForemanApproval {
                    id: record.id,
                    call: record.call,
                    summary: record.summary,
                    state: record.state.label().to_owned(),
                    kind: record.kind.label().to_owned(),
                    plan: record.plan.clone(),
                    verification: record.verification.as_ref().map(|v| v.display()),
                    tasks: record.tasks.clone(),
                    created_at_ms: record.created_at_ms,
                })
                .collect()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journal_with_phase(dir: &Path, name: &str, phase: &str) -> std::path::PathBuf {
        let session = dir.join(name);
        let mut journal =
            pir_builtin_mode::journal::ForemanJournal::open(&session).expect("open journal");
        journal
            .append(
                pir_builtin_mode::journal::JournalEvent::Phase {
                    phase: phase.to_owned(),
                },
                true,
            )
            .expect("append phase");
        session
    }

    /// V5-001: a journal that ended at the gate's open phase (`REWORK`) is a
    /// run that never verified. Reporting it as success (exit 0) let a
    /// truncated gate — its last continuation dropped by the settle cap —
    /// masquerade as a passing review.
    #[test]
    fn an_open_gate_journal_is_unverified_never_success() {
        let dir = std::env::temp_dir().join(format!(
            "pir-f5-gate-foreman-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("create test dir");

        let open = journal_with_phase(&dir, "open.jsonl", "REWORK");
        let message = unverified_exit_error(&open).expect("REWORK must report UNVERIFIED");
        assert!(message.contains("UNVERIFIED"), "{message}");
        assert!(message.contains("REWORK"), "{message}");

        let exhausted = journal_with_phase(&dir, "exhausted.jsonl", "UNVERIFIED");
        assert!(unverified_exit_error(&exhausted).is_some());

        // V5-009: a run that ended before it ever delegated (the model
        // refused and answered directly) is not verified work either.
        let planning = journal_with_phase(&dir, "planning.jsonl", "PLANNING");
        let message = unverified_exit_error(&planning).expect("PLANNING must report UNVERIFIED");
        assert!(message.contains("PLANNING"), "{message}");

        let verified = journal_with_phase(&dir, "verified.jsonl", "VERIFIED");
        assert!(unverified_exit_error(&verified).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The paused-run exception: an approval is still pending, so the run is
    /// not finished and `foreman run` prints the pause instructions instead of
    /// failing.
    #[test]
    fn a_run_paused_on_an_approval_is_not_unverified() {
        assert!(!run_is_unverified("DELEGATING", true));
        assert!(run_is_unverified("DELEGATING", false));
        assert!(!run_is_unverified("VERIFIED", false));
        assert!(run_is_unverified("PLANNING", false));
    }
}
