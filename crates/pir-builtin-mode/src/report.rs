//! The foreman delivery report: what changed, how it was verified, and what
//! it cost.
//!
//! Emitted once when a foreman run settles `Verified` or `Unverified`. Pure
//! data and pure text like [`crate::panel`], so the same rendering works on a
//! UI host (`ui.notify`), on `/foreman report`, and in the journal replay.

use serde::{Deserialize, Serialize};

use crate::panel::{clip, format_percent, format_tokens, UsageLine, WorkerLine};

/// The report headline: did the run verify?
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    #[default]
    Verified,
    Unverified,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::Verified => "VERIFIED",
            Self::Unverified => "UNVERIFIED",
        }
    }

    /// The lowercase wire spelling (`verified` / `unverified`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Unverified => "unverified",
        }
    }

    pub fn from_label(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "verified" | "pass" | "passed" => Some(Self::Verified),
            "unverified" | "fail" | "failed" => Some(Self::Unverified),
            _ => None,
        }
    }
}

/// The independent reviewer's verdict and the evidence it gave.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewerLine {
    #[serde(default)]
    pub pass: bool,
    /// The reviewer's evidence clause (JSON `evidence`, or the first line of a
    /// plain PASS/FAIL review).
    #[serde(default)]
    pub evidence: String,
    /// `verified`, `failed`, or `not_checked` (no visual claim in the review).
    #[serde(default)]
    pub visual: String,
}

impl ReviewerLine {
    pub fn verdict_label(&self) -> &'static str {
        if self.pass {
            "PASS"
        } else {
            "FAIL"
        }
    }

    /// The visual-evidence tag, normalised to the three words the report
    /// prints.
    pub fn visual_label(&self) -> &'static str {
        match self.visual.trim().to_ascii_lowercase().as_str() {
            "verified" | "yes" | "true" | "pass" => "verified",
            "failed" | "fail" | "no" | "false" => "failed",
            _ => "not_checked",
        }
    }
}

/// One declared verification command and whether the run's evidence satisfied
/// it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckLine {
    pub command: String,
    /// `passed`, `failed`, or `not_run`.
    #[serde(default)]
    pub result: String,
}

impl CheckLine {
    pub fn passed(&self) -> bool {
        self.result.eq_ignore_ascii_case("passed")
    }
}

/// One worker's worktree isolation outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeLine {
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub base: String,
    #[serde(default)]
    pub merged: bool,
    #[serde(default)]
    pub cleaned: bool,
    #[serde(default)]
    pub error: Option<String>,
}

impl WorktreeLine {
    /// `merged, worktree cleaned` / `merge failed: …` / `kept at …`.
    pub fn outcome(&self) -> String {
        if let Some(error) = self.error.as_deref().filter(|error| !error.is_empty()) {
            return format!("merge failed: {error}");
        }
        match (self.merged, self.cleaned) {
            (true, true) => "merged, worktree cleaned".to_owned(),
            (true, false) => format!("merged, worktree kept at {}", self.path),
            (false, true) => "not merged".to_owned(),
            (false, false) => format!("not merged, kept at {}", self.path),
        }
    }
}

/// Everything a delivery report carries.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryReport {
    #[serde(default)]
    pub verdict: Verdict,
    /// Files the workers wrote or edited, in first-seen order.
    #[serde(default)]
    pub changed_files: Vec<String>,
    /// Files a worker CLAIMED in its own delivery text but whose write calls
    /// were not in the persisted record (a truncated worker row omits them,
    /// and a worker can write through `bash`). Never rendered as changed:
    /// prose can describe a plan, not a write, so this is its own
    /// "not verified" row.
    #[serde(default)]
    pub reported_files: Vec<String>,
    /// The last reviewer's verdict and evidence, when a reviewer ran.
    #[serde(default)]
    pub reviewer: Option<ReviewerLine>,
    /// Declared checks (or the plan's verification commands) and their result.
    #[serde(default)]
    pub checks: Vec<CheckLine>,
    /// Worktree isolation outcomes for the run's workers.
    #[serde(default)]
    pub worktrees: Vec<WorktreeLine>,
    /// The delegated subagents that ran in this generation (workers and the
    /// reviewer): the Workers row and usage totals cover every one of them so
    /// the report's total matches the band and panel.
    #[serde(default)]
    pub workers: Vec<WorkerLine>,
    /// Session usage: main + workers.
    #[serde(default)]
    pub usage: UsageLine,
    /// Why the run did not verify (only filled on `Unverified`).
    #[serde(default)]
    pub reason: Option<String>,
    /// The concrete next step for the user.
    #[serde(default)]
    pub next_step: String,
}

impl DeliveryReport {
    /// The default next step for a verdict, used when the caller has none.
    pub fn default_next_step(verdict: Verdict) -> &'static str {
        match verdict {
            Verdict::Verified => "review the diff and continue with a new task, or /mode normal.",
            Verdict::Unverified => {
                "fix the reason above and send the task again (a new worker resets the \
                 gate), or /mode normal to accept as-is."
            }
        }
    }

    /// The report as plain text, one row per block, clipped to `width`.
    pub fn lines(&self, width: usize) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        lines.push(clip(
            &format!("FOREMAN REPORT · {}", self.verdict.label()),
            width,
        ));
        if self.verdict == Verdict::Unverified {
            if let Some(reason) = self.reason.as_deref().filter(|reason| !reason.is_empty()) {
                lines.push(clip(
                    &format!("Reason: {}", clip_one_line(reason, 240)),
                    width,
                ));
            } else {
                lines.push(clip("Reason: the run did not verify.", width));
            }
        }
        if self.changed_files.is_empty() {
            lines.push(clip("Changed: no worker file writes recorded.", width));
        } else {
            let shown = summarize_files(&self.changed_files, 6);
            lines.push(clip(
                &format!(
                    "Changed: {} file{} — {}",
                    self.changed_files.len(),
                    if self.changed_files.len() == 1 {
                        ""
                    } else {
                        "s"
                    },
                    shown
                ),
                width,
            ));
        }
        // A worker's own file list is not proof it wrote them: it is rendered
        // in its own labelled row so the `Changed:` line keeps meaning "the
        // persisted record shows this write".
        if !self.reported_files.is_empty() {
            let shown = summarize_files(&self.reported_files, 6);
            lines.push(clip(
                &format!(
                    "Reported by worker (not verified): {} file{} — {}",
                    self.reported_files.len(),
                    if self.reported_files.len() == 1 {
                        ""
                    } else {
                        "s"
                    },
                    shown
                ),
                width,
            ));
        }
        match &self.reviewer {
            Some(reviewer) => {
                let mut line = format!("Verification: reviewer {}", reviewer.verdict_label());
                let evidence = reviewer.evidence.trim();
                if !evidence.is_empty() {
                    line.push_str(&format!(" — \"{}\"", clip_one_line(evidence, 160)));
                }
                line.push_str(&format!(" (visual: {})", reviewer.visual_label()));
                lines.push(clip(&line, width));
            }
            None if self.verdict == Verdict::Verified => {
                lines.push(clip("Verification: verified", width));
            }
            None => lines.push(clip("Verification: not verified", width)),
        }
        if !self.checks.is_empty() {
            let rendered: Vec<String> = self
                .checks
                .iter()
                .map(|check| {
                    format!(
                        "{} — {}",
                        check.command.trim(),
                        match check.result.trim() {
                            "" | "not_run" => "not run",
                            other => other,
                        }
                    )
                })
                .collect();
            lines.push(clip(&format!("Checks: {}", rendered.join(" · ")), width));
        }
        if !self.worktrees.is_empty() {
            let rendered: Vec<String> = self
                .worktrees
                .iter()
                .map(|worktree| format!("branch {} {}", worktree.branch.trim(), worktree.outcome()))
                .collect();
            lines.push(clip(&format!("Worktree: {}", rendered.join(" · ")), width));
        }
        let worker_usage = self.worker_usage();
        if !self.workers.is_empty() || worker_usage.tokens > 0 {
            let count = worker_usage.count;
            let mut row = if count == 0 {
                // Only the aggregate survived (a process worker that exited
                // before the board could report). Counts of zero would read as
                // "no work happened" next to real token spend.
                format!("Workers: {} tok", format_tokens(worker_usage.tokens))
            } else {
                format!(
                    "Workers: {} worker{} · {} turn{} · {} tok",
                    count,
                    if count == 1 { "" } else { "s" },
                    worker_usage.turns,
                    if worker_usage.turns == 1 { "" } else { "s" },
                    format_tokens(worker_usage.tokens)
                )
            };
            let mut breakdown: Vec<String> = Vec::new();
            if worker_usage.input > 0 {
                breakdown.push(format!("in {}", format_tokens(worker_usage.input)));
            }
            if worker_usage.output > 0 {
                breakdown.push(format!("out {}", format_tokens(worker_usage.output)));
            }
            if worker_usage.cache_read > 0 {
                breakdown.push(format!("cache {}", format_tokens(worker_usage.cache_read)));
            }
            if worker_usage.cache_write > 0 {
                breakdown.push(format!("write {}", format_tokens(worker_usage.cache_write)));
            }
            if worker_usage.cost > 0.0 {
                breakdown.push(format!("${:.2}", worker_usage.cost));
            }
            if !breakdown.is_empty() {
                row.push_str(&format!(" ({})", breakdown.join(" / ")));
            }
            lines.push(clip(&row, width));
        }
        let main_line = self.main_line();
        if let Some(main) = main_line {
            lines.push(clip(&format!("Main: {}", main), width));
        }
        if let Some(total) = self.total_line() {
            lines.push(clip(&format!("Total: {}", total), width));
        }
        let next = if self.next_step.trim().is_empty() {
            Self::default_next_step(self.verdict).to_owned()
        } else {
            self.next_step.clone()
        };
        lines.push(clip(&format!("Next: {}", next), width));
        lines
    }

    /// The report as one newline-joined string.
    pub fn render(&self) -> String {
        self.lines(usize::MAX).join("\n")
    }

    fn worker_usage(&self) -> WorkerUsage {
        let mut usage = WorkerUsage {
            count: self.workers.len(),
            tokens: 0,
            turns: 0,
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cost: 0.0,
        };
        for worker in &self.workers {
            usage.tokens = usage.tokens.saturating_add(worker.tokens);
            usage.turns = usage.turns.saturating_add(worker.turns);
            usage.input = usage.input.saturating_add(worker.input);
            usage.output = usage.output.saturating_add(worker.output);
            usage.cache_read = usage.cache_read.saturating_add(worker.cache_read);
            usage.cache_write = usage.cache_write.saturating_add(worker.cache_write);
            usage.cost += worker.cost;
        }
        // The activity snapshot may not cover a delegated run's finished
        // children (a process worker that already exited, or a payload after a
        // resume). Fall back to the usage aggregate when the worker rows carry
        // no tokens of their own.
        if usage.tokens == 0 {
            usage.tokens = self.usage.worker_tokens;
        }
        usage
    }

    fn main_line(&self) -> Option<String> {
        let workers = self.worker_usage();
        // Only attribute turns/cost to Main when the worker split is known
        // (rows present, or no worker tokens at all). With an aggregate-only
        // fallback, subtracting nothing would hand the workers' turns and cost
        // to Main.
        let split_known = !self.workers.is_empty() || self.usage.worker_tokens == 0;
        let main_turns = if split_known {
            self.usage.turns.saturating_sub(workers.turns)
        } else {
            0
        };
        let main_cost = if split_known {
            (self.usage.cost - workers.cost).max(0.0)
        } else {
            0.0
        };
        if self.usage.main_tokens == 0 && main_turns == 0 {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if main_turns > 0 {
            parts.push(format!(
                "{main_turns} turn{}",
                if main_turns == 1 { "" } else { "s" }
            ));
        }
        parts.push(format!("{} tok", format_tokens(self.usage.main_tokens)));
        if main_cost > 0.0 {
            parts.push(format!("${main_cost:.2}"));
        }
        Some(parts.join(" · "))
    }

    fn total_line(&self) -> Option<String> {
        let total = self.usage.total_tokens();
        if total == 0 && self.usage.context_percent().is_none() {
            return None;
        }
        let mut parts: Vec<String> = vec![format!("{} tok", format_tokens(total))];
        if self.usage.cache_read > 0 {
            if let Some(percent) = self.usage.cache_hit_percent() {
                parts.push(format!("cache {}", format_percent(percent)));
            }
        }
        if self.usage.cost > 0.0 {
            parts.push(format!("${:.2}", self.usage.cost));
        }
        if let Some(percent) = self.usage.context_percent() {
            parts.push(format!("context {}", format_percent(percent)));
        }
        Some(parts.join(" · "))
    }
}

struct WorkerUsage {
    count: usize,
    tokens: u64,
    turns: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cost: f64,
}

/// First non-empty line, clipped to `max` chars.
fn clip_one_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if line.chars().count() <= max {
        line.to_owned()
    } else {
        let mut clipped: String = line.chars().take(max.saturating_sub(1)).collect();
        clipped.push('…');
        clipped
    }
}

/// Up to `max` file names, with a `… +N more` tail.
fn summarize_files(files: &[String], max: usize) -> String {
    let mut text = files
        .iter()
        .take(max)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if files.len() > max {
        text.push_str(&format!(", … +{} more", files.len() - max));
    }
    text
}

/// One-line summary for the panel's `Last delivery:` row.
pub fn report_line(report: &DeliveryReport) -> crate::panel::ReportLine {
    crate::panel::ReportLine {
        verdict: report.verdict.as_str().to_owned(),
        changed_files: report.changed_files.clone(),
        reason: report.reason.clone(),
    }
}
