//! The plan of record: `<session>.plan.json`.
//!
//! Plan mode used to keep its output only inside the foreman journal, which
//! meant a plan was invisible to every reader except the mode plugin and left
//! no step-level state at all — a long task could lose which steps were done
//! simply by living through a compaction or a resume. This module gives a
//! submitted plan its own file next to the transcript, with an explicit
//! check-list, so "the plan we agreed on" survives independently of the
//! conversation that produced it.
//!
//! The shape is deliberately small and stable: the prose, the verification
//! commands (the same strings [`ExecutionContract`](crate::journal::ExecutionContract)
//! accepts), and an ordered list of steps. Steps carry a status, not a
//! sub-plan: a plan inside a plan is how these files stop being readable.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::approvals::now_ms;
use crate::journal::write_atomic_json;

/// The sidecar suffix, matching the other per-session sidecars next to a
/// transcript (`.mode.json`, `.checks.json`, `.lane.json`).
pub const PLAN_SUFFIX: &str = ".plan.json";

/// Current on-disk version. A file from a newer build is refused rather than
/// silently reinterpreted.
pub const PLAN_VERSION: u8 = 1;

/// How one plan step stands.
///
/// Deserialization is **lenient on purpose**: this file is read back from disk
/// across builds, and a status a later version wrote (or a hand-edit) must
/// degrade to `Pending` rather than make the whole plan unreadable. Reports
/// always fail open toward "still to do", which is the honest direction: a
/// garbled status never claims work as finished.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub enum PlanTaskStatus {
    #[default]
    #[serde(rename = "pending")]
    Pending,
    /// `in_progress`, not serde's `lowercase` spelling `inprogress`: the wire
    /// form is the tool schema's enum and `label()`'s string. `lowercase`
    /// silently folded the underscore away, so a file written by `plan_step`
    /// carried `"inprogress"` while every reader looked for `"in_progress"`
    /// (the parser accepts both, but the panel glyph lookup did not).
    #[serde(rename = "in_progress")]
    InProgress,
    #[serde(rename = "done")]
    Done,
}

impl<'de> Deserialize<'de> for PlanTaskStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(match value.as_str() {
            Some(label) => Self::from_label(label),
            // A non-string (a number, an object) is equally not a verdict we
            // understand; keep the step open.
            None => Self::Pending,
        })
    }
}

impl PlanTaskStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Done => "done",
        }
    }

    /// Parse a status; anything unrecognized is `Pending`.
    ///
    /// Failing open toward "still to do" is the honest default: a garbled
    /// status must not report work as finished.
    pub fn from_label(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "done" | "completed" | "complete" => Self::Done,
            "in_progress" | "in-progress" | "inprogress" | "doing" | "active" => Self::InProgress,
            _ => Self::Pending,
        }
    }

    pub fn is_done(self) -> bool {
        matches!(self, Self::Done)
    }
}

/// One step of an approved plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanTask {
    /// Stable ordinal within the plan (1-based, as the model wrote them).
    pub id: u64,
    /// What the step is, in the model's own words — also the join key when a
    /// `todo` item tracks the same work.
    pub subject: String,
    /// Per-step acceptance check (a command or a concrete observable). The
    /// reviewer is asked to verify each step against this, so a plan cannot
    /// pass on a global command alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<String>,
    #[serde(default)]
    pub status: PlanTaskStatus,
}

impl PlanTask {
    pub fn new(id: u64, subject: impl Into<String>) -> Self {
        Self {
            id,
            subject: subject.into(),
            acceptance: None,
            status: PlanTaskStatus::Pending,
        }
    }
}

/// One file the plan expects to touch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanFileEntry {
    pub path: String,
    #[serde(default)]
    pub change: String,
}

/// The review-only half of a submission: the chosen approach, the files, and
/// an optional diff preview. None of it is applied by approval; it exists so a
/// reviewer can see the shape of the change without reading the prose.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanDetails {
    pub approach: Option<String>,
    pub files: Vec<PlanFileEntry>,
    pub diff: Option<String>,
}

/// A submitted plan as it lives on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanFile {
    pub version: u8,
    #[serde(default)]
    pub plan: String,
    /// The chosen approach and the alternatives it beat, when the model
    /// supplied them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approach: Option<String>,
    /// Files the plan expects to touch, with a one-line change description.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<PlanFileEntry>,
    /// Optional unified-diff preview. Display-only: approval installs the
    /// contract, not a patch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// Verbatim shell commands that accept the work.
    #[serde(default)]
    pub verification: Vec<String>,
    #[serde(default)]
    pub tasks: Vec<PlanTask>,
    #[serde(default)]
    pub revised_at_ms: u64,
    /// The approval id once the plan has been decided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<String>,
    /// The decision written when it is made: `approved`, `denied`,
    /// `expired`, or `cancelled`. The journal stays authoritative; this is
    /// the sidecar's own record so a reader without the journal (a script,
    /// `pir foreman approve`) sees the outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    /// Wall-clock time of the decision, milliseconds since the epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at_ms: Option<u64>,
}

impl Default for PlanFile {
    fn default() -> Self {
        Self {
            version: PLAN_VERSION,
            plan: String::new(),
            approach: None,
            files: Vec::new(),
            diff: None,
            verification: Vec::new(),
            tasks: Vec::new(),
            revised_at_ms: 0,
            approval: None,
            decision: None,
            decided_at_ms: None,
        }
    }
}

impl PlanFile {
    /// Build a plan file from a submission.
    pub fn submitted(
        plan: impl Into<String>,
        verification: Vec<String>,
        tasks: Vec<PlanTask>,
        approval: Option<String>,
    ) -> Self {
        Self::submitted_with_details(plan, verification, tasks, approval, PlanDetails::default())
    }

    /// [`Self::submitted`] with the review-only approach/files/diff fields.
    pub fn submitted_with_details(
        plan: impl Into<String>,
        verification: Vec<String>,
        tasks: Vec<PlanTask>,
        approval: Option<String>,
        details: PlanDetails,
    ) -> Self {
        Self {
            version: PLAN_VERSION,
            plan: plan.into(),
            approach: details.approach,
            files: details.files,
            diff: details.diff,
            verification,
            tasks,
            revised_at_ms: now_ms(),
            approval,
            decision: None,
            decided_at_ms: None,
        }
    }

    /// Record the decision in the sidecar. A later decision (a reopened plan)
    /// overwrites the previous one.
    pub fn set_decision(&mut self, decision: &str) {
        self.decision = Some(decision.to_owned());
        self.decided_at_ms = Some(now_ms());
    }

    /// Whether this file holds anything worth showing.
    pub fn is_empty(&self) -> bool {
        self.plan.trim().is_empty() && self.tasks.is_empty()
    }

    /// Steps done out of total, for the band's `plan=3/7` segment.
    pub fn progress(&self) -> (usize, usize) {
        let done = self
            .tasks
            .iter()
            .filter(|task| task.status.is_done())
            .count();
        (done, self.tasks.len())
    }

    /// Where this plan stands, for the band, the mode panel and the plan plugin.
    ///
    /// `approval` is the decision *id* written at submission time — its
    /// presence does not mean the decision was made — so the verdict comes from
    /// the journal, which the caller passes as `awaiting` (a decision is still
    /// queued) and `decision` (`"approved"` / `"denied"` / `None`).
    pub fn status_phrase(&self, awaiting: bool, decision: Option<&str>) -> String {
        crate::panel::plan_outcome(self.approval.as_deref(), awaiting, decision).phrase()
    }

    /// Apply a list of `(step id, status)` updates from the model.
    ///
    /// Ids are the plan's own stable ordinals (1-based). Unknown ids are
    /// ignored: a step that does not exist cannot be marked. Returns whether
    /// anything changed, so the caller can skip a redundant rewrite.
    pub fn apply_statuses<I>(&mut self, updates: I) -> bool
    where
        I: IntoIterator<Item = (u64, PlanTaskStatus)>,
    {
        let mut changed = false;
        for (id, status) in updates {
            if let Some(task) = self.tasks.iter_mut().find(|task| task.id == id) {
                if task.status != status {
                    task.status = status;
                    changed = true;
                }
            }
        }
        if changed {
            self.revised_at_ms = now_ms();
        }
        changed
    }

    fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }

    /// Atomically write the plan next to its session.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        write_atomic_json(path, &self.to_value())
    }

    /// Read a plan file; `Ok(None)` when it is absent.
    ///
    /// A newer `version` is an error the caller should report once, not a
    /// reason to fail a session: the session still runs, it just cannot show
    /// the plan this build does not understand.
    pub fn read(path: &Path) -> io::Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let file: Self = serde_json::from_str(&text)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if file.version > PLAN_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "plan file version {} is newer than the supported {PLAN_VERSION}",
                    file.version
                ),
            ));
        }
        Ok(Some(file))
    }
}

/// `<session>.plan.json`.
pub fn plan_path(session_path: &Path) -> PathBuf {
    let mut name = session_path
        .file_name()
        .map(|value| value.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("session"));
    name.push(PLAN_SUFFIX);
    session_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(name)
}
