//! Durable foreman journal.
//!
//! One append-only JSONL sidecar next to the session file. A `snapshot` event
//! resets the replayed state; later events are applied in order. The journal
//! is small (tens of records per session), so it is rewritten as one snapshot
//! when it exceeds [`MAX_JOURNAL_BYTES`] or at shutdown.
//!
//! Two replay rules are deliberately stricter than the live state, because
//! the live state is allowed to be optimistic between two events while a
//! replay must never *invent* a verdict:
//!
//! - `Delegation` events are classified against the judge the mode recorded
//!   (`judge_agent`). A journal written before that field recorded no roles at
//!   all; the built-in default judge is then used only when the event names it,
//!   and a call with no identifiable judge is left unclassified rather than
//!   guessed to be a worker (guessing bumped the generation and flipped the
//!   phase for a plugin mode's judge-only call).
//! - A `Review { pass: true }` is the model's own `submit_evidence`
//!   submission, journaled before the settle gate reads the judge. It replays
//!   as `VERIFIED` with `review_passed_generation` set only when the gate's
//!   acceptance marker (`Phase { verified }`, written by `mark_verified` after
//!   the judge passed) follows it; otherwise it replays as `REVIEW` with no
//!   pass, so a resumed run needs a fresh verdict.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::approvals::{now_ms, ApprovalKind, ApprovalRecord, ApprovalState};
use super::plan_file::{plan_path, PlanFile};
use super::settings::ModeSettings;
use super::{ModeId, Phase, DEFAULT_JUDGE_AGENT};

const JOURNAL_SUFFIX: &str = ".foreman.jsonl";
const JOURNAL_VERSION: u8 = 1;
const MAX_JOURNAL_BYTES: u64 = 256 * 1024;
/// Total approval records replayed. Mirrors the live plugin's
/// `MAX_APPROVAL_RECORDS`: the replay and the live vector must agree, or a
/// resume loses decisions (or keeps a stale queue) the other side made.
const MAX_APPROVAL_HISTORY: usize = 256;

/// Stable hash of a tool-call id. Evidence watermarks store hashes instead of
/// raw ids so a long session's journal stays small. FNV-1a is used instead of
/// `DefaultHasher` because the latter is not guaranteed stable across Rust
/// releases, while these hashes persist in the journal and are compared after
/// an upgrade.
pub fn call_id_hash(id: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Verification clause of an approved plan: one or more concrete shell
/// commands. The exact command (one of the listed strings) must be executed
/// and succeed. Free-form prose is deliberately not representable: it cannot
/// be checked, so it would let a probabilistic model's claim stand in for
/// evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Verification(pub Vec<String>);

impl Verification {
    /// The verification commands, in order.
    pub fn commands(&self) -> &[String] {
        &self.0
    }

    /// The commands as one newline-joined block.
    ///
    /// ```
    /// use pir_builtin_mode::Verification;
    ///
    /// let v = Verification(vec!["cargo test".into(), "cargo clippy".into()]);
    /// assert_eq!(v.display(), "cargo test\ncargo clippy");
    /// assert_eq!(v.commands().len(), 2);
    /// ```
    pub fn display(&self) -> String {
        self.0.join("\n")
    }

    /// Deterministic material for approval-id hashing.
    pub fn hash_key(&self) -> String {
        let mut joined = String::from("commands:");
        joined.push_str(&self.0.join("\u{1f}"));
        joined
    }
}

/// Execution-time acceptance contract carried from an approved plan.
///
/// A contract is **one-shot**: the first settle boundary that sees a matching
/// successful command records completion and retires it. Later work is plain
/// Normal and is not judged by a stale plan.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionContract {
    #[serde(default)]
    pub plan: String,
    #[serde(default)]
    pub verification: Option<Verification>,
    #[serde(default)]
    pub approval_id: Option<String>,
    /// Hashes of shell tool-call ids that already existed when the contract was
    /// approved. A result from one of those calls can never satisfy the
    /// contract. `None` (host could not enumerate the transcript) makes the
    /// gate fail closed rather than accept unknown history.
    #[serde(default)]
    pub evidence_baseline: Option<Vec<u64>>,
    /// The plan's check-list, carried so the executing turn can see which steps
    /// are still open instead of re-deriving them from prose.
    ///
    /// `#[serde(default)]` keeps every journal written before this field
    /// replayable: an old contract simply has no steps, which is exactly how
    /// the pre-task engine behaved.
    #[serde(default)]
    pub tasks: Vec<crate::plan_file::PlanTask>,
}

/// Main-agent usage accumulated since the mode was entered, persisted for the
/// delivery report (`/foreman report` after a resume). Workers' usage travels
/// in the subagent result payload; this is only the routing agent's own spend.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MainUsage {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write: u64,
    #[serde(default)]
    pub cost: f64,
    #[serde(default)]
    pub turns: u64,
}

impl MainUsage {
    /// Headline tokens: input + output + cache_read (same rule as the workers).
    pub fn tokens(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
    }

    /// Fold one assistant turn's usage into the running total.
    pub fn add(&mut self, input: u64, output: u64, cache_read: u64, cache_write: u64, cost: f64) {
        self.input = self.input.saturating_add(input);
        self.output = self.output.saturating_add(output);
        self.cache_read = self.cache_read.saturating_add(cache_read);
        self.cache_write = self.cache_write.saturating_add(cache_write);
        self.cost += cost;
        self.turns = self.turns.saturating_add(1);
    }

    /// Whether anything has been recorded.
    pub fn is_empty(&self) -> bool {
        self.tokens() == 0 && self.turns == 0
    }
}

/// Replayed foreman state.
#[derive(Debug, Clone)]
pub struct JournalState {
    pub mode: ModeId,
    pub phase: Phase,
    pub generation: u32,
    /// Latest worker (non-reviewer) subagent call id, for failure detection.
    pub last_worker_call: Option<String>,
    pub reviewer: Option<String>,
    pub nudges: u32,
    /// Worker generation with a persisted reviewer PASS.
    pub review_passed_generation: Option<u32>,
    /// The approved plan's execution contract, carried into Normal mode.
    pub active_contract: Option<ExecutionContract>,
    /// The approval id whose verification tool evidence passed. Kept as an
    /// audit marker after the contract is retired; it never gates by itself.
    pub verification_passed_id: Option<String>,
    /// The tool-call id whose successful result completed the contract.
    pub verified_call: Option<String>,
    pub settings: ModeSettings,
    pub approvals: Vec<ApprovalRecord>,
    /// Derived compatibility flag: true iff `allow_next_worker_id` is Some.
    pub allow_next_worker: bool,
    /// The specific approval id authorized to pass once. Bound to a specific
    /// request so approving A can never admit a different task B. Kept as the
    /// single "latest" mirror for older journal snapshots.
    pub allow_next_worker_id: Option<String>,
    /// All approval ids authorized to pass once (approve-all can grant several
    /// distinct workers in one decision). Each is consumed independently.
    pub allow_next_worker_ids: Vec<String>,
    /// The most recently submitted plan text (plan mode).
    pub submitted_plan: Option<String>,
    /// The evidence judge the replayed mode names, so `Delegation` events
    /// are classified the way the live plugin classified them.
    pub judge_agent: Option<String>,
    /// Main-agent usage accumulated since the mode was entered.
    pub main_usage: MainUsage,
    /// The text of the last delivery report (verified or unverified), kept so
    /// `/foreman report` works after a resume.
    pub last_report: Option<String>,
    /// Worker generation whose delivery report was already emitted. Persisted
    /// so a resume + settle of the same generation does not post a duplicate.
    pub last_report_generation: Option<u32>,
}

impl Default for JournalState {
    fn default() -> Self {
        Self {
            mode: ModeId::normal(),
            phase: Phase::Idle,
            generation: 0,
            last_worker_call: None,
            reviewer: None,
            nudges: 0,
            review_passed_generation: None,
            active_contract: None,
            verification_passed_id: None,
            verified_call: None,
            settings: ModeSettings::default(),
            approvals: Vec::new(),
            allow_next_worker: false,
            allow_next_worker_id: None,
            allow_next_worker_ids: Vec::new(),
            submitted_plan: None,
            judge_agent: None,
            main_usage: MainUsage::default(),
            last_report: None,
            last_report_generation: None,
        }
    }
}

/// Replay-only bookkeeping that is not part of the persisted state.
#[derive(Debug, Default)]
struct ReplayScratch {
    /// A `Review { pass: true }` not yet confirmed by the gate's
    /// `Phase { verified }` acceptance marker. Kept off [`JournalState`] on
    /// purpose: it is not durable (a snapshot never carries it) and must not be
    /// mistaken for the accepted `review_passed_generation`.
    pending_pass: Option<PendingPass>,
}

/// A model-submitted `pass`, provisionally. It names the call id the
/// submission cited as the judge delegation; promotion to a replayed PASS also
/// requires the journal to have recorded that call as the judge and the gate to
/// have written its acceptance marker afterwards.
#[derive(Debug)]
struct PendingPass {
    generation: u32,
    call: String,
}

/// Trim terminal approval history down to [`MAX_APPROVAL_HISTORY`].
///
/// Mirrors the live plugin's `trim_approval_history` exactly: pending records
/// are always kept (they are decisions the user still owes), and only the
/// oldest terminal records are dropped to reach the cap.
fn trim_approval_history(approvals: &mut Vec<ApprovalRecord>) {
    if approvals.len() <= MAX_APPROVAL_HISTORY {
        return;
    }
    let mut excess = approvals.len() - MAX_APPROVAL_HISTORY;
    approvals.retain(|record| {
        if excess > 0 && !record.is_pending() {
            excess -= 1;
            false
        } else {
            true
        }
    });
}

impl JournalState {
    fn apply(&mut self, event: JournalEvent, replay: &mut ReplayScratch) {
        match event {
            JournalEvent::Snapshot {
                mode,
                phase,
                generation,
                last_worker_call,
                reviewer,
                nudges,
                review_passed_generation,
                active_contract,
                verification_passed_id,
                verified_call,
                settings,
                approvals,
                allow_next_worker,
                allow_next_worker_id,
                allow_next_worker_ids,
                submitted_plan,
                judge_agent,
                main_usage,
                last_report,
                last_report_generation,
            } => {
                self.mode = ModeId::from_label(&mode);
                self.phase = Phase::from_label(&phase).unwrap_or(Phase::Idle);
                self.generation = generation;
                self.last_worker_call = last_worker_call;
                self.reviewer = reviewer;
                self.nudges = nudges;
                // A pass is a verdict only when the gate accepted it, and
                // acceptance is the VERIFIED phase (`mark_verified` sets the
                // phase and then snapshots). The live field is also set on a
                // bare `submit_evidence` (before the judge is consulted), so a
                // shutdown snapshot of a rejected or not-yet-judged submission
                // carries `review_passed_generation` with a non-VERIFIED phase;
                // restoring that armed the resume gate over a FAIL. Legacy text
                // modes journal no `Review` event, so their snapshot is the
                // only acceptance record and it does have phase VERIFIED.
                self.review_passed_generation = if self.phase == Phase::Verified {
                    review_passed_generation
                } else {
                    None
                };
                self.active_contract = active_contract;
                self.verification_passed_id = verification_passed_id;
                self.verified_call = verified_call;
                self.settings = settings;
                self.approvals = approvals;
                self.allow_next_worker_id = allow_next_worker_id;
                // Old snapshots only carry the single id; seed the set from it.
                self.allow_next_worker_ids = if allow_next_worker_ids.is_empty() {
                    self.allow_next_worker_id.clone().into_iter().collect()
                } else {
                    allow_next_worker_ids
                };
                // Prefer the explicit ids; fall back to the legacy bool.
                self.allow_next_worker =
                    !self.allow_next_worker_ids.is_empty() || allow_next_worker;
                self.submitted_plan = submitted_plan;
                self.judge_agent = judge_agent;
                self.main_usage = main_usage;
                self.last_report = last_report;
                self.last_report_generation = last_report_generation;
            }
            JournalEvent::Mode {
                mode,
                settings,
                judge_agent,
            } => {
                self.mode = ModeId::from_label(&mode);
                self.settings = settings;
                // The judge is what later `Delegation` events are classified
                // against. Current builds record it for every mode that has an
                // evidence spec; `None` (a journal written before the field, or
                // a mode with no evidence judge) falls back to the built-in
                // default only when the delegation itself names it.
                self.judge_agent = judge_agent;
            }
            JournalEvent::Delegation { call, agents, .. } => {
                // Mirror `record_subagent_agents`: only worker calls advance
                // the generation. Judge-only calls must not invalidate the
                // worker's gate state, otherwise a resumed session would
                // re-nudge a run that was already under review.
                //
                // The judge is whatever the mode recorded on its
                // `Mode`/`Snapshot` event (`judge_agent`). A journal written
                // before that field existed recorded no roles at all; the only
                // judge it can name is the built-in default, so the default is
                // used exactly when the event names it. When neither the config
                // nor the event identifies a judge, the call is left
                // unclassified: the old `unwrap_or(DEFAULT_JUDGE_AGENT)`
                // fallback treated a plugin mode's judge-only call as a worker,
                // bumping the generation and flipping the phase — invalidating
                // a review the journal had already accepted. The trade-off is
                // that a legacy journal's worker call (which never names the
                // judge) no longer bumps the replayed generation; such journals
                // predate plugin modes and their live gate re-derives the
                // generation from the transcript.
                let judge = self.judge_agent.as_deref().or_else(|| {
                    agents
                        .iter()
                        .any(|agent| agent.as_str() == DEFAULT_JUDGE_AGENT)
                        .then_some(DEFAULT_JUDGE_AGENT)
                });
                let Some(judge) = judge else {
                    return;
                };
                let has_worker = agents.iter().any(|agent| agent != judge);
                let has_reviewer = agents.iter().any(|agent| agent == judge);
                if has_worker {
                    self.generation = self.generation.saturating_add(1);
                    self.nudges = 0;
                    self.last_worker_call = if call.is_empty() {
                        None
                    } else {
                        Some(call.clone())
                    };
                    self.review_passed_generation = None;
                    self.reviewer = None;
                    self.phase = Phase::Delegating;
                }
                if has_reviewer && !has_worker {
                    // A fresh reviewer verdict supersedes an earlier PASS. A
                    // mixed worker+reviewer call shares one call id and cannot
                    // verify itself, so it never becomes the reviewer.
                    self.review_passed_generation = None;
                    if !call.is_empty() {
                        self.reviewer = Some(call);
                    }
                    self.phase = Phase::Review;
                }
            }
            JournalEvent::Review { call, pass } => {
                // A `pass` here is NOT yet a verdict. `record_evidence`
                // journals the model's own `submit_evidence` at tool-call time,
                // before the settle gate reads the judge, so a FAILED judge
                // leaves a `Review { pass: true }` on disk. It becomes a
                // replayable pass only when the gate's acceptance marker
                // (`Phase { verified }`, written by `mark_verified` after
                // `judge_agent_passed`) follows and the pass names the judge
                // delegation the journal recorded (see the `Phase` arm).
                replay.pending_pass = pass.then_some(PendingPass {
                    generation: self.generation,
                    call,
                });
                self.review_passed_generation = None;
                self.phase = Phase::Review;
            }
            JournalEvent::Gate {
                generation,
                nudge,
                phase,
            } => {
                // A nudge means the gate asked for another turn: whatever
                // submission preceded it was NOT accepted, so it must not
                // survive a replay as a PASS. The live field stays set on a
                // rejected submission, and the resumed settle then trusted it
                // once the judge row was gone.
                self.review_passed_generation = None;
                replay.pending_pass = None;
                self.generation = generation;
                self.nudges = nudge;
                self.phase = Phase::from_label(&phase).unwrap_or(Phase::Rework);
            }
            JournalEvent::Phase { phase } => {
                let phase = Phase::from_label(&phase).unwrap_or(self.phase);
                // The gate's acceptance marker. `mark_verified` writes the
                // `Review` event and this phase back to back, so a pending
                // pass is only promoted to a replayable PASS here, and only
                // when it names the judge delegation the journal recorded
                // (`reviewer`) and belongs to a real worker generation.
                if phase == Phase::Verified {
                    if let Some(pending) = replay.pending_pass.take() {
                        let accepted = pending.generation == self.generation
                            && self.generation > 0
                            && !pending.call.is_empty()
                            && self.reviewer.as_deref() == Some(pending.call.as_str());
                        if accepted {
                            self.review_passed_generation = Some(self.generation);
                        }
                    }
                }
                self.phase = phase;
            }
            JournalEvent::Approval {
                id,
                call,
                state,
                summary,
                kind,
                plan,
                verification,
                tasks,
                created_at_ms,
            } => {
                let Some(state) = ApprovalState::parse(&state) else {
                    return;
                };
                let approval_id = id.clone();
                let created_at = if created_at_ms > 0 {
                    created_at_ms
                } else {
                    now_ms()
                };
                if let Some(record) = self.approvals.iter_mut().find(|record| record.id == id) {
                    record.state = state;
                    if state == ApprovalState::Requested {
                        // A re-submitted approval reuses the stable id; refresh
                        // its timestamp/content so it cannot inherit a stale
                        // expiry from the earlier request. A replay carries the
                        // original timestamp, so replay never extends expiry.
                        record.created_at_ms = created_at;
                        record.plan = plan;
                        record.verification = verification;
                        record.kind = kind;
                        record.summary = summary;
                        record.tasks = tasks;
                    }
                } else if state == ApprovalState::Requested {
                    self.approvals.push(ApprovalRecord {
                        id,
                        call,
                        summary,
                        state,
                        created_at_ms: created_at,
                        plan,
                        verification,
                        kind,
                        tasks,
                    });
                }
                // An approved plan becomes the active execution contract. The
                // verification text is copied from the approval record so a
                // resumed journal does not need the original submitted plan.
                if kind == ApprovalKind::Plan && state == ApprovalState::Approved {
                    if let Some(record) = self
                        .approvals
                        .iter()
                        .find(|record| record.id == approval_id)
                    {
                        self.active_contract = record.plan.as_ref().map(|plan| ExecutionContract {
                            plan: plan.clone(),
                            verification: record.verification.clone(),
                            approval_id: Some(approval_id.clone()),
                            // The approval event does not carry the transcript
                            // baseline; a snapshot written right after the
                            // decision restores it. Without one the gate fails
                            // closed (never guesses a boundary).
                            evidence_baseline: None,
                            // The approval event carries the plan text but not
                            // the step list; the sidecar and the snapshot that
                            // follows a live decision carry it.
                            tasks: Vec::new(),
                        });
                        self.verification_passed_id = None;
                        self.verified_call = None;
                    }
                }
                if kind == ApprovalKind::Worker {
                    if state == ApprovalState::Requested {
                        // A pending request never inherits an older allowance,
                        // matching the live `request_approval` path (the process
                        // may die between its journal append and its snapshot).
                        self.allow_next_worker_ids.retain(|id| id != &approval_id);
                        if self.allow_next_worker_ids.is_empty() {
                            self.allow_next_worker_id = None;
                            self.allow_next_worker = false;
                        } else {
                            self.allow_next_worker_id = self.allow_next_worker_ids.last().cloned();
                        }
                    } else if state == ApprovalState::Approved {
                        self.allow_next_worker_ids.retain(|id| id != &approval_id);
                        self.allow_next_worker_ids.push(approval_id.clone());
                        self.allow_next_worker_id = Some(approval_id);
                        self.allow_next_worker = true;
                    } else if matches!(state, ApprovalState::Denied | ApprovalState::Expired) {
                        self.allow_next_worker_ids.retain(|id| id != &approval_id);
                        if self.allow_next_worker_ids.is_empty() {
                            self.allow_next_worker_id = None;
                            self.allow_next_worker = false;
                        } else {
                            self.allow_next_worker_id = self.allow_next_worker_ids.last().cloned();
                        }
                    }
                }
                // Same policy as the live plugin's `trim_approval_history`:
                // pending records are live decisions the user still owes and
                // are never evicted; the oldest terminal records go first.
                // The old replay preferred workers and then fell back to index
                // 0, which in an all-plan history is the OLDEST plan — possibly
                // a still-pending one — so a resumed session answered "not
                // decided" for a plan the user was still being asked about.
                trim_approval_history(&mut self.approvals);
            }
            JournalEvent::AllowanceConsumed { id } => {
                self.allow_next_worker_ids.retain(|allowed| allowed != &id);
                if self.allow_next_worker_ids.is_empty() {
                    self.allow_next_worker_id = None;
                    self.allow_next_worker = false;
                } else if self.allow_next_worker_id.as_deref() == Some(id.as_str()) {
                    self.allow_next_worker_id = self.allow_next_worker_ids.last().cloned();
                }
            }
            JournalEvent::Report {
                generation,
                text,
                main_usage,
                ..
            } => {
                self.last_report = Some(text);
                self.last_report_generation = Some(generation);
                // The report carries the absolute main usage it was built
                // from; replays overwrite instead of double-counting.
                self.main_usage = main_usage;
            }
            JournalEvent::Usage { main_usage } => {
                // Absolute running total: a replay of several Usage lines in
                // one session keeps the newest value, never the sum.
                self.main_usage = main_usage;
            }
            JournalEvent::Worktree { .. } => {}
            JournalEvent::PlanSubmitted { plan, .. } => {
                self.submitted_plan = Some(plan);
            }
            JournalEvent::PlanRevision => {
                self.submitted_plan = None;
                // A revised plan invalidates any contract derived from it.
                self.active_contract = None;
                self.verification_passed_id = None;
                self.verified_call = None;
            }
            JournalEvent::PlanProgress { tasks } => {
                // Keep the active contract's checklist in step with the
                // sidecar: an execution run resumed after a crash reads the
                // contract, and its steps must not be the submission-time
                // snapshot.
                if let Some(contract) = self.active_contract.as_mut() {
                    contract.tasks = tasks;
                }
            }
            JournalEvent::Contract { contract } => {
                self.active_contract = Some(contract);
                self.verification_passed_id = None;
                self.verified_call = None;
            }
            JournalEvent::ContractCompleted { approval_id, call } => {
                // One-shot contract: completion retires it. The pass id and
                // call stay as audit markers; no later settle is gated by this
                // plan.
                self.active_contract = None;
                self.verification_passed_id = Some(approval_id);
                self.verified_call = call;
                self.phase = Phase::Verified;
            }
            JournalEvent::ContractCancelled { .. } => {
                // The promise was withdrawn, not kept: clear the contract and
                // return to Idle. Deliberately does NOT set the pass id — an
                // abandoned plan must never read as verified on resume.
                self.active_contract = None;
                self.verification_passed_id = None;
                self.verified_call = None;
                self.phase = Phase::Idle;
            }
            JournalEvent::Verification {
                approval_id,
                pass,
                call,
            } => {
                if pass {
                    self.verification_passed_id = Some(approval_id);
                    self.verified_call = call;
                    self.phase = Phase::Verified;
                } else {
                    self.verification_passed_id = None;
                    self.verified_call = None;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
// `Snapshot` intentionally carries the whole persisted state; it is written
// once per compaction, and boxing it would complicate the wire shape.
#[allow(clippy::large_enum_variant)]
pub enum JournalEvent {
    Snapshot {
        mode: String,
        phase: String,
        generation: u32,
        #[serde(default)]
        last_worker_call: Option<String>,
        reviewer: Option<String>,
        nudges: u32,
        #[serde(default)]
        review_passed_generation: Option<u32>,
        settings: ModeSettings,
        #[serde(default)]
        approvals: Vec<ApprovalRecord>,
        #[serde(default)]
        allow_next_worker: bool,
        #[serde(default)]
        allow_next_worker_id: Option<String>,
        #[serde(default)]
        allow_next_worker_ids: Vec<String>,
        #[serde(default)]
        submitted_plan: Option<String>,
        /// The replayed mode's evidence judge (absent on older snapshots).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        judge_agent: Option<String>,
        #[serde(default)]
        active_contract: Option<ExecutionContract>,
        #[serde(default)]
        verification_passed_id: Option<String>,
        #[serde(default)]
        verified_call: Option<String>,
        /// Main-agent usage accumulated since the mode was entered.
        #[serde(default)]
        main_usage: MainUsage,
        /// Text of the last delivery report.
        #[serde(default)]
        last_report: Option<String>,
        /// Worker generation whose delivery report was already emitted.
        #[serde(default)]
        last_report_generation: Option<u32>,
    },
    Mode {
        mode: String,
        settings: ModeSettings,
        /// The mode's evidence judge agent: what its `Delegation` events are
        /// classified against on replay. Absent for the built-in modes (and for
        /// journals written before this field existed), meaning `reviewer`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        judge_agent: Option<String>,
    },
    Delegation {
        call: String,
        agents: Vec<String>,
        #[serde(default)]
        executor: String,
        #[serde(default)]
        worktree: bool,
    },
    Review {
        call: String,
        pass: bool,
    },
    Gate {
        generation: u32,
        nudge: u32,
        phase: String,
    },
    Phase {
        phase: String,
    },
    Approval {
        id: String,
        call: String,
        state: String,
        summary: String,
        #[serde(default)]
        kind: ApprovalKind,
        #[serde(default)]
        plan: Option<String>,
        #[serde(default)]
        verification: Option<Verification>,
        /// The submitted plan's check-list. Replays as empty for records
        /// written before plans carried one.
        #[serde(default)]
        tasks: Vec<crate::plan_file::PlanTask>,
        /// Original request time. Replaying an old journal must not reset the
        /// 24h expiry to `now`; a genuine re-submission writes a fresh value.
        #[serde(default)]
        created_at_ms: u64,
    },
    /// A one-shot worker approval was consumed by a delegation. Persisted so a
    /// crash or restart cannot re-arm the same allowance.
    AllowanceConsumed {
        id: String,
    },
    /// A plan was submitted for approval (plan mode).
    PlanSubmitted {
        id: String,
        plan: String,
        #[serde(default)]
        verification: Option<Verification>,
    },
    /// The submitted plan was revised/replaced; clear the persisted copy.
    PlanRevision,
    /// Checklist progress under an approved plan. The full task list is
    /// carried (it is small) so a journal replay and the sidecar agree even
    /// when the sidecar write was lost.
    PlanProgress {
        #[serde(default)]
        tasks: Vec<crate::plan_file::PlanTask>,
    },
    /// An approved plan became the active execution contract (Normal mode).
    Contract {
        contract: ExecutionContract,
    },
    /// The one-shot contract was satisfied and retired. The approval id and
    /// successful call id remain as audit markers.
    ContractCompleted {
        approval_id: String,
        #[serde(default)]
        call: Option<String>,
    },
    /// The user withdrew the active contract (`/check clear` on a
    /// declared-check floor, `/plan clear --force` on an approved plan).
    ///
    /// Distinct from [`Self::ContractCompleted`] on purpose: completion means
    /// the promise was kept (the phase becomes `Verified`), cancellation means
    /// it was abandoned. The approval id stays in the journal as the audit
    /// trail, and no later settle is gated by this contract.
    ContractCancelled {
        #[serde(default)]
        approval_id: Option<String>,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Execution-time verification evidence was judged (pass/fail) for a contract.
    Verification {
        approval_id: String,
        pass: bool,
        /// The tool-call id that satisfied the contract.
        #[serde(default)]
        call: Option<String>,
    },
    /// A delivery report was emitted when the run settled verified/unverified.
    Report {
        generation: u32,
        /// `verified` or `unverified`.
        verdict: String,
        /// The rendered report text (the same string `/foreman report` prints).
        text: String,
        #[serde(default)]
        main_usage: MainUsage,
    },
    /// Main-agent usage running total (absolute, not a delta).
    Usage {
        #[serde(default)]
        main_usage: MainUsage,
    },
    Worktree {
        state: String,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        call: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalLine {
    #[serde(default = "journal_version")]
    v: u8,
    #[serde(flatten)]
    event: JournalEvent,
}

fn journal_version() -> u8 {
    JOURNAL_VERSION
}

/// `<session>.foreman.jsonl`.
pub fn journal_path(session_path: &Path) -> PathBuf {
    let mut os = session_path.as_os_str().to_owned();
    os.push(JOURNAL_SUFFIX);
    PathBuf::from(os)
}

/// Read and replay the journal. `None` when the file is missing or contains no
/// usable event.
///
/// Public because the host plugin reads the persisted journal directly when it
/// starts or rebinds a session (the crate owns the format, the engine owns the
/// session path).
pub fn read_state(session_path: &Path) -> Option<JournalState> {
    let path = journal_path(session_path);
    let mut file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    let mut state = JournalState::default();
    let mut replay = ReplayScratch::default();
    let mut saw_event = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<JournalLine>(line) else {
            // A torn trailing line is the normal crash shape; skip it.
            continue;
        };
        if record.v != JOURNAL_VERSION {
            continue;
        }
        state.apply(record.event, &mut replay);
        saw_event = true;
    }
    saw_event.then_some(state)
}

/// Append-only journal handle.
pub struct ForemanJournal {
    path: PathBuf,
    file: std::fs::File,
    bytes: u64,
}

impl ForemanJournal {
    /// Open (creating if needed) the `<session>.foreman.jsonl` sidecar for
    /// `session_path`, positioned to append.
    pub fn open(session_path: &Path) -> std::io::Result<Self> {
        let path = journal_path(session_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let bytes = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        Ok(Self { path, file, bytes })
    }

    pub fn append(&mut self, event: JournalEvent, sync: bool) -> std::io::Result<()> {
        let line = JournalLine {
            v: JOURNAL_VERSION,
            event,
        };
        let mut bytes = serde_json::to_vec(&line).map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        self.file.write_all(&bytes)?;
        self.file.flush()?;
        if sync {
            self.file.sync_data()?;
        }
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        Ok(())
    }

    pub fn maybe_compact(&mut self, state: &JournalState) -> std::io::Result<()> {
        if self.bytes > MAX_JOURNAL_BYTES {
            self.write_snapshot(state, true)?;
        }
        Ok(())
    }

    /// Rewrite the journal as one snapshot. The temp-file + rename swap means
    /// a concurrent reader sees either the old stream or the new snapshot.
    pub fn write_snapshot(&mut self, state: &JournalState, sync: bool) -> std::io::Result<()> {
        let line = JournalLine {
            v: JOURNAL_VERSION,
            event: JournalEvent::Snapshot {
                mode: state.mode.label().to_owned(),
                phase: state.phase.label().to_owned(),
                generation: state.generation,
                last_worker_call: state.last_worker_call.clone(),
                reviewer: state.reviewer.clone(),
                nudges: state.nudges,
                review_passed_generation: state.review_passed_generation,
                settings: state.settings,
                approvals: state.approvals.clone(),
                allow_next_worker: state.allow_next_worker,
                allow_next_worker_id: state.allow_next_worker_id.clone(),
                allow_next_worker_ids: state.allow_next_worker_ids.clone(),
                submitted_plan: state.submitted_plan.clone(),
                judge_agent: state.judge_agent.clone(),
                active_contract: state.active_contract.clone(),
                verification_passed_id: state.verification_passed_id.clone(),
                verified_call: state.verified_call.clone(),
                main_usage: state.main_usage,
                last_report: state.last_report.clone(),
                last_report_generation: state.last_report_generation,
            },
        };
        let mut bytes = serde_json::to_vec(&line).map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        write_atomic(&self.path, &bytes, sync)?;
        self.bytes = bytes.len() as u64;
        self.file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        Ok(())
    }
}

/// Atomically replace one sidecar. Used for `.mode.json` and journal
/// snapshots.
pub fn write_atomic_json(path: &Path, value: &serde_json::Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    write_atomic(path, &bytes, true)
}

/// Replace `to` with `from`, retrying the Windows sharing violations a
/// concurrent writer (or a scanner briefly holding the destination) can cause:
/// `MoveFileExW` reports `ERROR_ACCESS_DENIED`/`ERROR_SHARING_VIOLATION` even
/// though the same rename succeeds a millisecond later. The retry is bounded
/// (8 attempts, ~140 ms worst case) and only covers those errors; every other
/// failure is returned unchanged.
fn rename_replacing(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let mut delay = std::time::Duration::from_millis(2);
        for attempt in 1..=8u32 {
            match std::fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(error)
                    if attempt < 8
                        && matches!(error.raw_os_error(), Some(5) | Some(32) | Some(33)) =>
                {
                    std::thread::sleep(delay);
                    delay = (delay * 2).min(std::time::Duration::from_millis(40));
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("the loop returns on the last attempt")
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(from, to)
    }
}

fn write_atomic(path: &Path, bytes: &[u8], sync: bool) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("foreman");
    // `(pid, millisecond)` alone collides when two writes to the same file
    // land in one millisecond (two workers committing in the same tick). A
    // process-wide sequence makes the temporary name unique; `create_new`
    // still refuses an accidental overlap, and the retry covers a stale temp
    // left by a crashed process with the same name.
    static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut last_error = None;
    let mut tmp = None;
    for _ in 0..8 {
        let sequence = TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{file_name}.tmp-{}-{}-{sequence}",
            std::process::id(),
            now_ms()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                let result = (|| {
                    file.write_all(bytes)?;
                    if sync {
                        file.sync_all()?;
                    }
                    Ok(())
                })();
                drop(file);
                if let Err(error) = result {
                    let _ = std::fs::remove_file(&candidate);
                    return Err(error);
                }
                tmp = Some(candidate);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    let Some(tmp) = tmp else {
        return Err(last_error.unwrap_or_else(|| {
            std::io::Error::other("could not create an atomic-write temporary file")
        }));
    };
    let result = (|| {
        rename_replacing(&tmp, path)?;
        if sync {
            sync_parent_directory(parent)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(unix)]
fn sync_parent_directory(parent: &Path) -> std::io::Result<()> {
    std::fs::File::open(parent)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent_directory(_parent: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Apply an approval decision to a session journal and return the affected
/// records. Used by the detached `pir foreman approve/deny` command.
/// Hashes of shell tool calls already present in the session transcript at
/// approval time. Used as the contract's evidence baseline in the CLI approval
/// path, where there is no live plugin context to scan.
fn session_shell_call_hashes(path: &Path) -> Option<Vec<u64>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut hashes = Vec::new();
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if entry.get("type").and_then(serde_json::Value::as_str) != Some("message") {
            continue;
        }
        let Some(message) = entry.get("message") else {
            continue;
        };
        collect_shell_call_hashes(message, &mut hashes);
    }
    hashes.sort_unstable();
    hashes.dedup();
    Some(hashes)
}

/// Collect shell tool-call ids from one message's content blocks.
///
/// Shared with the engine's live approval path (`builtin::mode`'s
/// `shell_call_baseline`), which used to carry a byte-identical copy: the two
/// baselines must hash exactly the same calls or a pre-approval command could
/// satisfy the execution contract.
pub fn collect_shell_call_hashes(message: &serde_json::Value, hashes: &mut Vec<u64>) {
    let Some(blocks) = message.get("content").and_then(serde_json::Value::as_array) else {
        return;
    };
    for block in blocks {
        if block.get("type").and_then(serde_json::Value::as_str) != Some("toolCall") {
            continue;
        }
        let name = block
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if !matches!(name, "bash" | "shell" | "powershell" | "sh") {
            continue;
        }
        if let Some(id) = block.get("id").and_then(serde_json::Value::as_str) {
            hashes.push(call_id_hash(id));
        }
    }
}

/// Whether `id` is the plan of record: the approval id the plan sidecar names
/// as its current one. The live plugin refuses to decide a plan whose id the
/// sidecar no longer names (`plan_id_is_current`) — a revised submission
/// replaced the plan the user was shown, and approving the old text executes
/// work the user rejected. A missing sidecar is not a veto: journal-only hosts
/// (tests, protocol shells) have no file.
fn plan_is_current(session_path: &Path, id: &str) -> bool {
    match PlanFile::read(&plan_path(session_path)) {
        Ok(Some(plan)) => plan.approval.as_deref() == Some(id),
        _ => true,
    }
}

pub fn decide_approval_for_session(
    session_path: &Path,
    id: Option<&str>,
    approved: bool,
) -> Result<Vec<ApprovalRecord>, String> {
    let mut state = read_state(session_path).ok_or_else(|| {
        "this session has no foreman journal; start it with /mode foreman or pir foreman run"
            .to_owned()
    })?;
    // Apply the same expiry rule as the live plugin before deciding: an
    // approval that aged past the window is never decidable from the CLI.
    let now = now_ms();
    for record in state.approvals.iter_mut() {
        if record.is_expired_at(now) {
            record.state = ApprovalState::Expired;
        }
    }
    let mut decided = Vec::new();
    let mut superseded = Vec::new();
    let state_name = if approved {
        ApprovalState::Approved
    } else {
        ApprovalState::Denied
    };
    for record in state.approvals.iter_mut() {
        if !record.is_pending() {
            continue;
        }
        if id.is_some_and(|id| id != record.id) {
            continue;
        }
        // A superseded plan is not decidable even though its journal record is
        // still pending: the sidecar names the plan of record (the live rule,
        // state_0.rs `decide_approval`). Without this an approve-all installed
        // the plan the user had replaced.
        if record.kind == ApprovalKind::Plan && !plan_is_current(session_path, &record.id) {
            superseded.push(record.id.clone());
            continue;
        }
        record.state = state_name;
        decided.push(record.clone());
    }
    if decided.is_empty() {
        return Err(match id {
            Some(id) if !superseded.is_empty() => format!(
                "approval {id} is superseded: the plan sidecar names a newer plan, so this \
                 request is not decidable"
            ),
            Some(id) => format!("approval not found or already decided: {id}"),
            None if !superseded.is_empty() => format!(
                "no decidable pending approvals in this session ({} superseded plan request(s) \
                 left pending)",
                superseded.len()
            ),
            None => "no pending approvals in this session".to_owned(),
        });
    }
    // Only worker approvals gate the next worker; plan approvals are handled
    // by the live plugin's mode switch and must not leave a stale allowance.
    // A single CLI decision can approve several pending workers at once, so
    // grant every one of them (each is consumed independently by take_allow_for).
    let approved_worker_ids: Vec<String> = if approved {
        decided
            .iter()
            .filter(|record| record.kind == ApprovalKind::Worker)
            .map(|record| record.id.clone())
            .collect()
    } else {
        Vec::new()
    };
    if !approved || !approved_worker_ids.is_empty() {
        // A decision is the latest authority for the ids it names, and only
        // those: the live plugin's `decide_approval` removes and re-inserts the
        // decided record's id alone, and its comment says other ids already
        // approved stay valid. A `clear()` here revoked an unrelated worker's
        // allowance, which re-queued it at the next tool call and blocked the
        // run.
        let decided_worker_ids: Vec<String> = decided
            .iter()
            .filter(|record| record.kind == ApprovalKind::Worker)
            .map(|record| record.id.clone())
            .collect();
        for id in &decided_worker_ids {
            state
                .allow_next_worker_ids
                .retain(|existing| existing != id);
        }
        if approved {
            for id in &approved_worker_ids {
                state.allow_next_worker_ids.push(id.clone());
            }
        }
        state.allow_next_worker = !state.allow_next_worker_ids.is_empty();
        state.allow_next_worker_id = state.allow_next_worker_ids.last().cloned();
    }
    // An approved plan transitions the session to normal mode in the journal
    // too, so a resumed/child process (which prefers the journal over the
    // sidecar) restores the full tool surface and executes the plan.
    let plan_approved = approved
        && decided
            .iter()
            .any(|record| record.kind == ApprovalKind::Plan);
    if plan_approved {
        state.mode = ModeId::normal();
        state.phase = Phase::Idle;
        state.submitted_plan = None;
        // Carry the approved plan into an execution contract instead of
        // dropping it: the resumed Normal run must keep the acceptance criteria.
        // Only the plan of record survived the filter above, so this is the
        // plan the user was shown; the `created_at_ms` tie-break (not vector
        // position) matches the live "latest decision wins" rule when the
        // sidecar is absent and several plan records are decidable at once.
        let plan_record = decided
            .iter()
            .filter(|record| record.kind == ApprovalKind::Plan && record.plan.is_some())
            .max_by_key(|record| record.created_at_ms);
        if let Some(record) = plan_record {
            state.active_contract = record.plan.as_ref().map(|plan| ExecutionContract {
                plan: plan.clone(),
                verification: record.verification.clone(),
                approval_id: Some(record.id.clone()),
                evidence_baseline: session_shell_call_hashes(session_path),
                // A detached decision has only the approval record. The step
                // list lives in the plan sidecar, which the resuming process
                // reads separately.
                tasks: Vec::new(),
            });
            state.verification_passed_id = None;
            state.verified_call = None;
        }
    }
    let mut journal = ForemanJournal::open(session_path)
        .map_err(|error| format!("cannot open foreman journal: {error}"))?;
    // Decisions first, the mode switch last. A plan approval switches the
    // session to `normal`, and writing that switch before the decision meant a
    // failed approval append left a durable `normal` with the plan still
    // `Requested` — the next replay saw a normal session with no contract and
    // no decidable request. With the order reversed, a failure leaves the mode
    // where it was and the user can simply retry.
    for record in &decided {
        journal
            .append(
                JournalEvent::Approval {
                    id: record.id.clone(),
                    call: record.call.clone(),
                    state: state_name.label().to_owned(),
                    summary: record.summary.clone(),
                    kind: record.kind,
                    plan: record.plan.clone(),
                    verification: record.verification.clone(),
                    tasks: record.tasks.clone(),
                    created_at_ms: record.created_at_ms,
                },
                true,
            )
            .map_err(|error| format!("cannot append approval decision: {error}"))?;
    }
    if plan_approved {
        journal
            .append(
                JournalEvent::Mode {
                    mode: ModeId::normal().label().to_owned(),
                    settings: state.settings,
                    judge_agent: None,
                },
                true,
            )
            .map_err(|error| format!("cannot append plan mode switch: {error}"))?;
    }
    journal
        .write_snapshot(&state, true)
        .map_err(|error| format!("cannot persist approval decision: {error}"))?;
    Ok(decided)
}
