//! The foreman panel's pure text shapes.
//!
//! The engine-side `mode` builtin owns the live state (mode, phase, pending
//! approvals, lane, worktree/router settings, journal counters). This module
//! turns that state into the lines a front end paints, with no engine types and
//! no I/O: the band under the editor and the full-screen panel are two views of
//! the same [`ForemanSnapshot`].
//!
//! Why the shapes live here rather than in the plugin: the TUI compiles with a
//! feature set that excludes this builtin, exactly like the subagent run rows.
//! Keeping the text pure means the plugin only has to hand over data, and a
//! host without this builtin renders nothing instead of failing to build.

use serde::{Deserialize, Serialize};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::approvals::{ApprovalKind, ApprovalRecord};
use crate::mode::{ModeId, Phase};
use crate::settings::{ApprovalMode, ModeSettings, RouterMode};

/// Everything the panel shows, gathered once per repaint.
///
/// `PartialEq` exists for the band's registration dedupe: the plugin only
/// pushes a new widget when the data actually changed, so a status refresh
/// that recomputed the same row does not invalidate the host's cached one.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForemanSnapshot {
    /// The active mode. `None` (or the `normal` label) means no mode surface is
    /// shown at all.
    #[serde(default)]
    pub mode: Option<ModeId>,
    /// The advisory phase rendered under the mode badge.
    #[serde(default)]
    pub phase: Option<Phase>,
    /// The routing/lane settings in force.
    pub settings: ModeSettings,
    /// Approvals still awaiting a decision.
    #[serde(default)]
    pub pending: Vec<ApprovalRecord>,
    /// The session's todo counts, when the todo builtin reports any. Filled by
    /// the `todos_progress` bus channel; `None` hides the segment.
    #[serde(default)]
    pub todo: Option<TodoLine>,
    /// The tool a run is executing right now, when one is in flight.
    #[serde(default)]
    pub running_tool: Option<String>,
    /// The lane auto-selection chose, as `(size, reason)`, when one was chosen.
    #[serde(default)]
    pub lane: Option<LaneLine>,
    /// Declared verification commands (`--check` or a planned task's checks).
    #[serde(default)]
    pub checks: Vec<String>,
    /// Where those checks came from (`none` / `flag` / `plan`).
    #[serde(default)]
    pub check_source: Option<String>,
    /// Workers started in this session's current generation.
    #[serde(default)]
    pub worker_generation: u32,
    /// Reviewer verdicts that are stale because a newer worker started.
    #[serde(default)]
    pub review_passed: bool,
    /// Whether the active mode accepts a plan of record.
    ///
    /// Distinct from `plan`, which is only `Some` once a sidecar exists: a
    /// plan-mode session that has not submitted anything yet still accepts a
    /// plan, and the band must point at the plan panel's chord (`ctrl+shift+n`)
    /// rather than the foreman one. A foreman snapshot leaves both `false`/None
    /// and renders the routing/approval view it always did.
    #[serde(default)]
    pub accepts_plans: bool,
    /// Whether an approved plan is executing in normal mode.
    ///
    /// An approved plan leaves plan mode and runs under an execution contract.
    /// The band must stay visible then — the checklist progress is exactly
    /// what the user needs after approval — even though `mode` is `normal`.
    /// The band then titles itself `Plan` without claiming the session is in
    /// plan mode.
    #[serde(default)]
    pub contract: bool,
    /// The plan of record, when the active mode keeps one.
    ///
    /// Only the `plan` mode fills this in; a foreman snapshot leaves it `None`
    /// and the panel renders exactly the routing/approval view it always did.
    #[serde(default)]
    pub plan: Option<PlanView>,
    /// Live worker runs, newest last, as reported by the subagent activity
    /// board over its progress bus. Empty until the subagent builtin publishes.
    #[serde(default)]
    pub workers: Vec<WorkerLine>,
    /// Token/cost/context usage for the session: main agent plus workers.
    #[serde(default)]
    pub usage: UsageLine,
    /// The last delivery report emitted when a run settled verified or
    /// unverified.
    #[serde(default)]
    pub report: Option<ReportLine>,
    /// Whether the active mode delegates work to subagents (its definition's
    /// [`SubagentPolicy`] is `Delegate`). The panel's idle prompt says
    /// "type a task to delegate" only for such a mode, never by matching a
    /// mode label.
    #[serde(default)]
    pub delegates: bool,
}

/// One live or settled worker run, as the band and panel render it.
///
/// A pure projection of the subagent activity board's progress row, so a
/// front end compiles without the subagent feature.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerLine {
    /// The agent name (`worker`, `reviewer`, ...).
    #[serde(default)]
    pub agent: String,
    /// The task brief (already truncated by the activity board).
    #[serde(default)]
    pub task: String,
    /// `running` / `done` / `failed` / `aborted`.
    #[serde(default)]
    pub state: String,
    /// Wall clock so far (or total when settled).
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub turns: u64,
    /// Headline tokens: input + output + cache_read.
    #[serde(default)]
    pub tokens: u64,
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
    pub model: Option<String>,
    /// The worker's most recent output line (a preview, not the transcript).
    #[serde(default)]
    pub last: String,
    #[serde(default)]
    pub error: Option<String>,
}

impl WorkerLine {
    /// The glyph the panel shows for the run state.
    pub fn glyph(&self) -> &'static str {
        match self.state.as_str() {
            "running" => "◐",
            "done" => "✓",
            "failed" => "✗",
            "aborted" => "⊘",
            _ => "·",
        }
    }

    /// The single-line summary the panel renders for this worker.
    ///
    /// The task brief and the latest output are each clipped; the caller clips
    /// the whole row to the panel width.
    pub fn summary(&self) -> String {
        let task = first_line(&self.task);
        let mut parts: Vec<String> = vec![
            self.agent.clone(),
            clip(task, 60),
            self.state.clone(),
            format_elapsed_ms(self.elapsed_ms),
            format!(
                "{} turn{}",
                self.turns,
                if self.turns == 1 { "" } else { "s" }
            ),
            format!("{} tok", format_tokens(self.tokens)),
        ];
        if let Some(error) = self
            .error
            .as_deref()
            .map(first_line)
            .filter(|e| !e.is_empty())
        {
            parts.push(format!("error: {}", clip(error, 80)));
        } else if !self.last.is_empty() {
            parts.push(clip(first_line(&self.last), 60));
        }
        format!("{} {}", self.glyph(), parts.join(" · "))
    }
}

/// Token/cost/context usage shown in the panel and the delivery report.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLine {
    /// Headline tokens the main agent spent (`input + output + cache_read`).
    #[serde(default)]
    pub main_tokens: u64,
    /// Headline tokens the workers spent (`input + output + cache_read`).
    #[serde(default)]
    pub worker_tokens: u64,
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
    /// The session's current context size, when the host reports one.
    #[serde(default)]
    pub context_tokens: Option<u64>,
    /// The current model's context window, when known.
    #[serde(default)]
    pub context_window: Option<u64>,
}

impl UsageLine {
    /// Total headline tokens (main + workers).
    pub fn total_tokens(&self) -> u64 {
        self.main_tokens.saturating_add(self.worker_tokens)
    }

    /// Share of input tokens served from cache, as a percentage.
    ///
    /// `None` before any input has been counted. The denominator includes
    /// cache writes: they are input tokens the turn paid to store, so leaving
    /// them out inflates the hit rate on a write-heavy turn. This is the same
    /// definition the footer and `/session` use
    /// (`cacheRead / (input + cacheRead + cacheWrite)`).
    pub fn cache_hit_percent(&self) -> Option<f64> {
        let looked_up = self
            .input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write);
        if looked_up == 0 {
            return None;
        }
        Some((self.cache_read as f64) * 100.0 / (looked_up as f64))
    }

    /// Context-window usage as a percentage, when both numbers are known.
    ///
    /// Zero tokens is "not measured" rather than "0% used": the host reports
    /// `(0, window)` before the first request of a session (and for hosts
    /// that never update the snapshot), and printing `context 0%` there reads
    /// as a real measurement.
    pub fn context_percent(&self) -> Option<f64> {
        let tokens = self.context_tokens?;
        let window = self.context_window?;
        if window == 0 || tokens == 0 {
            return None;
        }
        Some((tokens as f64) * 100.0 / (window as f64))
    }

    /// Whether there is anything worth printing.
    pub fn is_visible(&self) -> bool {
        self.total_tokens() > 0 || self.context_percent().is_some()
    }

    /// The one-line usage summary for the panel and `/foreman status`.
    pub fn summary(&self) -> Option<String> {
        if !self.is_visible() {
            return None;
        }
        if self.total_tokens() == 0 {
            return self
                .context_percent()
                .map(|percent| format!("context {}", format_percent(percent)));
        }
        let mut details: Vec<String> = Vec::new();
        if self.main_tokens > 0 {
            details.push(format!("main {}", format_tokens(self.main_tokens)));
        }
        if self.worker_tokens > 0 {
            details.push(format!("workers {}", format_tokens(self.worker_tokens)));
        }
        if self.cache_read > 0 {
            if let Some(percent) = self.cache_hit_percent() {
                details.push(format!("cache {}", format_percent(percent)));
            }
        }
        if self.turns > 0 {
            details.push(format!(
                "{} turn{}",
                self.turns,
                if self.turns == 1 { "" } else { "s" }
            ));
        }
        if self.cost > 0.0 {
            details.push(format!("${:.2}", self.cost));
        }
        let mut line = if details.is_empty() {
            format!("{} tok", format_tokens(self.total_tokens()))
        } else {
            format!(
                "{} tok ({})",
                format_tokens(self.total_tokens()),
                details.join(" · ")
            )
        };
        if let Some(percent) = self.context_percent() {
            line.push_str(&format!(" · context {}", format_percent(percent)));
        }
        Some(line)
    }
}

/// The panel's one-line pointer at the last delivery report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportLine {
    /// `verified` or `unverified`.
    #[serde(default)]
    pub verdict: String,
    /// Files the workers reported writing/editing.
    #[serde(default)]
    pub changed_files: Vec<String>,
    /// Why the run did not verify (only on `unverified`).
    #[serde(default)]
    pub reason: Option<String>,
}

impl ReportLine {
    /// The one-line summary the panel prints.
    pub fn summary(&self) -> String {
        let verdict = self.verdict.trim().to_ascii_uppercase();
        let verdict = if verdict.is_empty() {
            "UNKNOWN"
        } else {
            &verdict
        };
        let mut text = format!("Last delivery: {verdict}");
        if !self.changed_files.is_empty() {
            text.push_str(&format!(
                " · {} file{}",
                self.changed_files.len(),
                if self.changed_files.len() == 1 {
                    ""
                } else {
                    "s"
                }
            ));
        }
        if let Some(reason) = self
            .reason
            .as_deref()
            .map(first_line)
            .filter(|r| !r.is_empty())
        {
            text.push_str(&format!(" · {reason}"));
        }
        text.push_str(" · /foreman report");
        text
    }
}

/// First non-empty line of `text`, trimmed.
pub fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// Format a wall-clock duration in milliseconds: `<60s` as `12.3s`, minutes as
/// `m:ss`.
pub fn format_elapsed_ms(ms: u64) -> String {
    // Round to tenths first so 59_950ms rolls into `1m00s` instead of printing
    // `60.0s`.
    let tenths = (ms as f64 / 100.0).round() as u64;
    if tenths < 600 {
        format!("{:.1}s", tenths as f64 / 10.0)
    } else {
        let total = tenths / 10;
        format!("{}m{:02}s", total / 60, total % 60)
    }
}

/// A percentage with enough precision to be useful at both ends of the
/// scale: whole numbers for ordinary readings, one decimal below 10% so a
/// small cache hit is not flattened to `0%`.
pub fn format_percent(percent: f64) -> String {
    // Check the rounded value, not the raw one: 9.99 rounds to `10%`, not
    // `10.0%`.
    let rounded = (percent * 10.0).round() / 10.0;
    if rounded > 0.0 && rounded < 10.0 {
        format!("{rounded:.1}%")
    } else {
        format!("{percent:.0}%")
    }
}

/// Compact token counts (`930`, `12.4k`, `1.2M`).
pub fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let millions = tokens as f64 / 1_000_000.0;
        if millions >= 9.95 {
            format!("{millions:.0}M")
        } else {
            format!("{millions:.1}M")
        }
    } else if tokens >= 1_000 {
        let thousands = tokens as f64 / 1_000.0;
        if thousands >= 999.5 {
            // `{:.0}k` would print `1000k`; promote to the next unit instead.
            format!("{:.1}M", tokens as f64 / 1_000_000.0)
        } else if thousands >= 9.95 {
            format!("{thousands:.0}k")
        } else {
            format!("{thousands:.1}k")
        }
    } else {
        tokens.to_string()
    }
}

/// The plan of record as display data.
///
/// A separate shape (not the on-disk [`PlanFile`](crate::plan_file::PlanFile)):
/// the band needs the counters without parsing prose, while the panel needs
/// the body. `body` is only filled by the panel's own reader.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanView {
    /// The sidecar the plan lives in, so the user knows where to look.
    pub path: String,
    /// The plan prose exactly as submitted.
    ///
    /// The panel shows this before the check-list: the steps say *what* the
    /// work is, the prose says *how* and *why*, and a reviewer who cannot see
    /// it is approving a summary instead of the plan. The band's snapshot
    /// leaves this empty so a status refresh never clones the whole plan.
    #[serde(default)]
    pub body: String,
    /// Steps, in plan order.
    #[serde(default)]
    pub tasks: Vec<PlanTaskLine>,
    /// Whether a plan has been submitted at all.
    #[serde(default)]
    pub submitted: bool,
    /// The decision id written at submission time. Its presence does NOT mean
    /// the decision was made; see [`PlanView::awaiting`].
    #[serde(default)]
    pub approval: Option<String>,
    /// Whether a plan decision is still waiting for the user.
    ///
    /// Read from the journal's pending records by the host, because the
    /// sidecar's `approval` id is written when the plan is submitted, before
    /// anyone decides. Keeping it on the view means the band and the panel
    /// share one answer instead of each guessing from the id.
    #[serde(default)]
    pub awaiting: bool,
    /// The journal's decision for [`PlanView::approval`]: `"approved"`,
    /// `"denied"`, or `None` when the journal holds no record of it (a legacy
    /// sidecar, or a decision made in another process).
    ///
    /// Needed because a denied plan keeps its submission-time id: without this
    /// the panel rendered `approval p1` for a plan the user rejected.
    #[serde(default)]
    pub decision: Option<String>,
    /// Verbatim acceptance commands.
    #[serde(default)]
    pub verification: Vec<String>,
}

/// One plan step as a panel row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanTaskLine {
    pub id: u64,
    pub subject: String,
    /// `pending` or `done`, as the panel prints it.
    pub status: String,
}

/// One lane choice as display data.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneLine {
    /// `small` / `medium` / `large`.
    pub size: String,
    /// Why that size was chosen.
    pub reason: String,
}

/// The todo widget's progress, as the normal band reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoLine {
    pub done: usize,
    pub total: usize,
    pub in_progress: usize,
}

impl TodoLine {
    /// Whether there is anything to report (an empty list hides the segment).
    pub fn is_visible(&self) -> bool {
        self.total > 0
    }
}

impl ForemanSnapshot {
    /// Whether this snapshot describes a session the panel should render for.
    ///
    /// Plan mode also gets the surface: its phase and its approval queue are
    /// the same machinery, and a submitted plan is an approval like a worker.
    /// An armed execution contract counts too: the plan is executing in
    /// normal mode and its checklist is the running work.
    pub fn is_active(&self) -> bool {
        self.mode().is_some_and(|mode| !mode.is_normal()) || self.contract
    }

    /// Whether the NORMAL session band has anything to say.
    ///
    /// Normal is the baseline, so it never grows a mode row. It may still
    /// carry the lane, the declared checks, a plan contract, a pending
    /// approval, the todo counts, or the running tool — the exact facts the
    /// old UI left invisible until `/mode` or `/approvals`.
    pub fn normal_has_content(&self) -> bool {
        self.mode().is_none()
            && (self.contract
                || !self.checks.is_empty()
                || !self.pending.is_empty()
                || self.todo.is_some_and(|todo| todo.is_visible())
                || self.running_tool.is_some()
                || self.lane.as_ref().is_some_and(|lane| lane.size != "small"))
    }

    /// The active mode, unless it is the baseline.
    pub fn mode(&self) -> Option<&ModeId> {
        self.mode.as_ref().filter(|mode| !mode.is_normal())
    }

    /// The badge/panel name: the mode, or `Plan` while an approved plan
    /// executes in normal mode.
    pub fn surface_name(&self) -> Option<String> {
        if self.mode().is_none() && self.contract {
            return Some("Plan".to_owned());
        }
        self.display_name()
    }

    /// The mode badge text (`FOREMAN`, `PLAN`, or any plugin-defined label
    /// upper-cased), or `None` when inactive.
    ///
    /// The footer status cell keeps this `KEY: VALUE` spelling; the band and
    /// panel use [`Self::display_name`], because a dock row names the surface
    /// (`Todos`, `Agents`) instead of shouting a key at the user.
    pub fn mode_label(&self) -> Option<String> {
        self.mode().map(|mode| mode.label().to_ascii_uppercase())
    }

    /// The mode as a dock row names it: `Foreman`, `Plan`, and any
    /// plugin-defined label with its first character upper-cased.
    ///
    /// Only the first character moves so a label that is itself an acronym
    /// (`ci`, `ai`) does not become `CI` by accident — that is the footer's
    /// job, not the dock's.
    pub fn display_name(&self) -> Option<String> {
        self.mode().map(|mode| {
            let mut chars = mode.label().chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect::<String>()
            })
        })
    }

    /// The phase label (`PLANNING`, `DELEGATING`, …), or `None` when idle.
    pub fn phase_label(&self) -> Option<&'static str> {
        match self.phase? {
            Phase::Idle => None,
            phase => Some(phase.label()),
        }
    }

    /// The phase as a running activity: `planning`, `delegating`, `reviewing`.
    ///
    /// The band says what is happening *now*, so the phase reads as a verb in
    /// the same lowercase voice as the rest of the dock (`2 running`,
    /// `1 in progress`) rather than as an upper-cased state name. `Idle` has
    /// no activity to report and is skipped.
    pub fn activity(&self) -> Option<&'static str> {
        match self.phase? {
            Phase::Idle => None,
            Phase::Planning => Some("planning"),
            Phase::Delegating => Some("delegating"),
            Phase::Review => Some("reviewing"),
            Phase::Rework => Some("reworking"),
            Phase::Verified => Some("verified"),
            Phase::Unverified => Some("unverified"),
        }
    }

    /// One sentence answering "what is the session doing right now".
    ///
    /// The panel's `Now:` row: the band has one line, the panel has room to say
    /// it plainly. `None` when the phase is idle, because the settings rows
    /// below already describe a mode that is armed but not yet acting.
    pub fn activity_sentence(&self) -> Option<&'static str> {
        match self.phase? {
            Phase::Idle => None,
            Phase::Planning => Some("planning the work"),
            Phase::Delegating => Some("delegating to workers"),
            Phase::Review => Some("reviewing the workers' output"),
            Phase::Rework => Some("reworking after a failed review"),
            Phase::Verified => Some("verified — the checks passed"),
            Phase::Unverified => Some("unverified — the checks failed"),
        }
    }

    /// The non-default settings, as band segments.
    ///
    /// A band that always recites `worktree=off router=inline approvals=auto`
    /// spends its one row on the configuration a user already chose and never
    /// says what is happening. Defaults stay silent, so the common session's
    /// band is just the mode, its activity and the way in. The panel still
    /// spells all three out, because that is where you go to check them.
    fn non_default_settings(&self) -> Vec<String> {
        let mut segments = Vec::new();
        if self.settings.worktree {
            // `worktree=on`, not a bare `worktree`: the other two settings
            // print `key=value`, and a lone word read as a different kind of
            // segment.
            segments.push("worktree=on".to_owned());
        }
        if self.settings.router != RouterMode::Inline {
            segments.push(format!("router={}", self.settings.router.label()));
        }
        if self.settings.approvals != ApprovalMode::Auto {
            segments.push(format!("approvals={}", self.settings.approvals.label()));
        }
        segments
    }

    /// Pending approvals, split into the two kinds the panel lists separately.
    pub fn pending_of(&self, kind: ApprovalKind) -> impl Iterator<Item = &ApprovalRecord> {
        self.pending
            .iter()
            .filter(move |record| record.kind == kind)
    }
}

/// Display width of a string in terminal columns (CJK/emoji are two).
///
/// The wrapping counterpart of [`clip`]: a word budget in `chars().count()`
/// packed two columns per CJK char and overflowed the pane. Callers that only
/// measure (word wrap) use this instead of re-deriving the rule.
pub fn clip_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Word-wrap `text` to `width` display columns, at most `max_lines` rows.
///
/// Two rules the char-count wrappers got wrong:
/// - a word is measured in display columns, not chars (a CJK word is twice as
///   wide as it is long);
/// - a single word wider than the pane is hard-split at `width` columns
///   instead of being emitted whole. CJK text has no spaces, so a long
///   "word" is the normal case there, and emitting it whole overflowed the
///   pane into the frame's width cut (content dropped, no ellipsis).
///
/// A block that hits the line cap with text left over clips its last row and
/// appends `…`, so a truncated block says so.
pub fn wrap_display(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    let width = width.max(8);
    if max_lines == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut used = 0usize;
    let mut truncated = false;
    'outer: for raw in text.lines() {
        for word in raw.split_whitespace() {
            let mut rest = word;
            while !rest.is_empty() {
                let (piece, tail) = if clip_width(rest) <= width {
                    (rest, "")
                } else {
                    split_at_width(rest, width)
                };
                let piece_width = clip_width(piece);
                if !current.is_empty() && used + 1 + piece_width > width {
                    if lines.len() >= max_lines {
                        truncated = true;
                        break 'outer;
                    }
                    lines.push(std::mem::take(&mut current));
                    used = 0;
                }
                if current.is_empty() {
                    current.push_str(piece);
                    used = piece_width;
                } else {
                    current.push(' ');
                    current.push_str(piece);
                    used += 1 + piece_width;
                }
                rest = tail;
            }
        }
        // A source newline ends the row, as in the previous char-count wrap.
        if !current.is_empty() {
            if lines.len() >= max_lines {
                truncated = true;
                break;
            }
            lines.push(std::mem::take(&mut current));
            used = 0;
        }
    }
    if !current.is_empty() {
        truncated = true;
    }
    if truncated && lines.len() >= max_lines {
        if let Some(last) = lines.last_mut() {
            *last = clip(last, width.saturating_sub(1));
            last.push('…');
        }
    }
    lines
}

/// Split `text` at the largest prefix whose display width is `<= width`.
fn split_at_width(text: &str, width: usize) -> (&str, &str) {
    let mut used = 0usize;
    for (index, ch) in text.char_indices() {
        let step = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        if used + step > width {
            return (&text[..index], &text[index..]);
        }
        used += step;
    }
    (text, "")
}

/// Clip a line to `width` display columns, appending `…` when it was cut.
///
/// Counts characters rather than bytes so a CJK task summary is not cut in the
/// middle of a code point; the panel is a status surface, not a transcript, so
/// one `…` in place of the tail is the honest rendering.
///
/// A line that fits exactly is left alone. Reserving the ellipsis column
/// unconditionally truncated `abcde` to `abcd…` at width 5, which cost a
/// column from every full-width row for no reason.
pub fn clip(line: &str, width: usize) -> String {
    let width = width.max(4);
    if UnicodeWidthStr::width(line) <= width {
        return line.to_owned();
    }
    let mut out = String::with_capacity(width);
    let mut used = 0usize;
    for ch in line.chars() {
        let step = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        if used + step > width - 1 {
            out.push('…');
            return out;
        }
        out.push(ch);
        used += step;
    }
    out
}

/// The one-line band painted under the editor while a foreman/plan session is
/// active.
///
/// `None` for an inactive snapshot: a normal session must not grow a foreman
/// row, so the caller clears the widget rather than rendering an empty line.
///
/// The row speaks the dock's language, not the footer's: `Foreman · delegating
/// · 3/7 steps · ctrl+shift+m` reads like `Todos · 1/2 completed · 1 pending ·
/// ctrl+shift+t`, one surface naming its own activity. The `MODE:` and `PHASE:`
/// cells stay in the footer, where they are the durable record; repeating them
/// one row above is what made this look bolted on. The pending count lives in
/// the footer's `APPROVALS:` cell too, so the band spends its row on the
/// *action* (`/approvals`) instead.
///
/// Segments are added in priority order — mode, activity, then the best-effort
/// detail — and a segment that does not fit is dropped instead of shrinking all
/// of them. That keeps the two things a user must never lose: which mode they
/// are in and how to open its panel. A mid-priority detail can fall off a
/// narrow terminal; the alternative is a row that says `Foreman · dele…`.
///
/// Every fit check reserves the hint's own columns. Leaving it out made a row
/// that "fitted" twelve columns too wide, and the final `clip` then cut the
/// tail — the hint first, the activity at narrower widths — which is exactly
/// the loss the order was supposed to prevent.
pub fn status_band(snapshot: &ForemanSnapshot, width: usize) -> Option<String> {
    let mode = snapshot.surface_name()?;
    // The hint is reserved in every measurement, so appending it last can
    // never overflow. If even `mode · hint` does not fit, the terminal is too
    // narrow for a shortcut and the mode alone is what survives.
    let key_hint = if snapshot.accepts_plans || snapshot.contract {
        "ctrl+shift+n"
    } else {
        "ctrl+shift+m"
    };
    let fits_with_hint = |parts: &[String]| {
        let mut candidate = parts.to_vec();
        candidate.push(key_hint.to_owned());
        UnicodeWidthStr::width(candidate.join(" · ").as_str()) <= width
    };
    // The core the band may never drop: the mode, and the activity when the
    // row has room for both. The activity is the first thing to give up — it
    // describes the mode, it does not get you into its panel.
    let mut core: Vec<String> = vec![mode];
    if let Some(activity) = snapshot.activity() {
        let mut candidate = core.clone();
        candidate.push(activity.to_owned());
        if fits_with_hint(&candidate) {
            core = candidate;
        }
    }
    let mut optional: Vec<String> = Vec::new();
    // The plan's own progress first: how far the checklist got is the whole
    // point of plan mode, and a narrow terminal should drop review chatter
    // before it drops that.
    let mut plan_awaiting = false;
    if let Some(plan) = &snapshot.plan {
        if !plan.tasks.is_empty() {
            let (done, total) = (
                plan.tasks
                    .iter()
                    .filter(|task| task.status == "done")
                    .count(),
                plan.tasks.len(),
            );
            optional.push(format!("{done}/{total} steps"));
        }
        // `plan.approval` is the decision *id*, written at submission time —
        // its presence does not mean the decision was made. The host reads
        // whether a plan-kind record is still pending and reports it as
        // `awaiting`, so this row never claims a decision that did not happen.
        plan_awaiting = plan.submitted && plan.awaiting;
        if plan_awaiting {
            optional.push("awaiting approval".to_owned());
        }
    }
    // Declared checks and the plan's acceptance commands are two sources of
    // the same answer, so they share one segment instead of printing two
    // counts. The plan wins when it has any: those commands were written for
    // this task, and they are what the plan panel lists in full.
    // The source tag is the same vocabulary the panel prints, so the two
    // surfaces cannot call one set of checks by two names. `planned_task` is
    // the wire value of a plan's own task checks; it reads `plan` here just as
    // a plan's acceptance commands do.
    let source = match snapshot.check_source.as_deref() {
        Some("flag") => "flag",
        Some("planned_task") | Some("plan") => "plan",
        _ => "declared",
    };
    let checks = match &snapshot.plan {
        Some(plan) if !plan.verification.is_empty() => Some((plan.verification.len(), "plan")),
        _ if !snapshot.checks.is_empty() => Some((snapshot.checks.len(), source)),
        _ => None,
    };
    if let Some((count, source)) = checks {
        optional.push(format!(
            "{count} check{} ({source})",
            if count == 1 { "" } else { "s" }
        ));
    }
    // The reviewer gate is the mode's defining promise: say whether the last
    // worker still needs a verdict. Nothing to say before the first worker, and
    // nothing to add when the activity segment already *is* the verdict —
    // `Foreman · verified · review passed` said it twice.
    let activity_names_the_verdict =
        matches!(snapshot.phase, Some(Phase::Verified | Phase::Unverified));
    if snapshot.worker_generation > 0 && !activity_names_the_verdict {
        optional.push(
            if snapshot.review_passed {
                "review passed"
            } else {
                "review pending"
            }
            .to_owned(),
        );
    }
    // The pending decision is an ACTION: it outranks every informational
    // segment below, because a dropped `tok` line costs a number while a
    // dropped `/approvals` leaves the user with no visible next step.
    // Suppress it only when the band's own `awaiting approval` already named
    // *every* queued decision. With a plan and a worker both waiting, the
    // plan record is the one `awaiting approval` describes, so the worker
    // decision still needs the action segment; dropping it left the band
    // silent about a second decision the user has to make.
    let only_the_plan_is_queued = plan_awaiting
        && snapshot
            .pending
            .iter()
            .all(|record| record.kind == ApprovalKind::Plan);
    if !snapshot.pending.is_empty() && !only_the_plan_is_queued {
        optional.push("/approvals".to_owned());
    }
    // Live worker counts and the session's token spend: the band is the one
    // row that stays visible while the workers run, so it carries the pulse
    // (`1 running · 2 done`, `84k tok`) in addition to the reviewer verdict.
    // Both segments are optional and fit-checked below, so a narrow terminal
    // drops them before the mode or the panel hint.
    if !snapshot.workers.is_empty() {
        let running = snapshot
            .workers
            .iter()
            .filter(|worker| worker.state == "running")
            .count();
        let done = snapshot
            .workers
            .iter()
            .filter(|worker| worker.state == "done")
            .count();
        let failed = snapshot
            .workers
            .iter()
            .filter(|worker| worker.state == "failed" || worker.state == "aborted")
            .count();
        let mut bits: Vec<String> = Vec::new();
        if running > 0 {
            bits.push(format!("{running} running"));
        }
        if done > 0 {
            bits.push(format!("{done} done"));
        }
        if failed > 0 {
            bits.push(format!("{failed} failed"));
        }
        if bits.is_empty() {
            bits.push(format!("{} total", snapshot.workers.len()));
        }
        optional.push(format!("workers {}", bits.join(" · ")));
    }
    if snapshot.usage.total_tokens() > 0 {
        optional.push(format!(
            "{} tok",
            format_tokens(snapshot.usage.total_tokens())
        ));
    }
    if let Some(lane) = &snapshot.lane {
        optional.push(format!("lane {}", lane.size));
    }
    // The todo list outlives the mode: a foreman that recorded its checklist
    // keeps it after `/mode normal`, and a delegating session's `x/y` is the
    // same fact as the normal band's. It sits here too rather than only in the
    // normal branch — the band is the one surface that stays put across the
    // switch, so dropping it here made the counts vanish exactly while the
    // work was running.
    if let Some(todo) = snapshot.todo.filter(TodoLine::is_visible) {
        optional.push(format!("todos {}/{}", todo.done, todo.total));
    }
    optional.extend(snapshot.non_default_settings());

    let mut parts = core.clone();
    for segment in optional {
        let mut candidate = parts.clone();
        candidate.push(segment);
        if fits_with_hint(&candidate) {
            parts = candidate;
        } else {
            // Priority order: once a segment does not fit, every segment after
            // it is lower priority and must not take its place. Without this,
            // a dropped `/approvals` could be followed by a shorter `128k tok`
            // that still fit — the action vanished while the number stayed.
            break;
        }
    }
    // The hint was reserved by every check above, so this can only overflow
    // when even `mode · hint` is wider than the terminal; `clip` then shortens
    // the row and the mode at the front survives the cut.
    parts.push(key_hint.to_owned());
    Some(clip(&parts.join(" · "), width))
}

/// The NORMAL session band: one lightweight row above the footer.
///
/// Normal is the baseline — no mode badge — so this row spends its width on
/// the facts a normal session used to hide: the plan contract's progress,
/// declared `--check` commands, pending approvals, todo counts, the selected
/// lane (medium/large only — every auto-sized session is "small", so showing
/// that would be pure noise) and the running tool. The hint names the session
/// panel's chord. Returns `None` when every segment is empty: an idle, plain
/// normal session must not grow a row.
pub fn normal_band(snapshot: &ForemanSnapshot, width: usize) -> Option<String> {
    if !snapshot.mode().is_none() {
        return None;
    }
    // An executing plan outlives plan mode: after approval the session runs in
    // Normal under the contract, and the plan's own acceptance commands are
    // still what the run is graded on. Point at the plan panel (`ctrl+shift+n`)
    // then, not the session panel — the checklist the user wants to reread
    // lives there, and the band already said `x/y steps`.
    //
    // `contract` matters independently of the sidecar: an armed contract whose
    // file was deleted mid-run still executes, and the plan panel is still the
    // surface that shows what was approved. `plan.submitted` alone sent the
    // hint to the session panel in exactly that state.
    let plan_surface =
        snapshot.contract || snapshot.plan.as_ref().is_some_and(|plan| plan.submitted);
    let hint = if plan_surface {
        "ctrl+shift+n"
    } else {
        "ctrl+shift+m"
    };
    let mut optional: Vec<String> = Vec::new();
    if let Some(plan) = &snapshot.plan {
        if !plan.tasks.is_empty() {
            let done = plan
                .tasks
                .iter()
                .filter(|task| task.status == "done")
                .count();
            optional.push(format!("{done}/{} steps", plan.tasks.len()));
        }
    } else if snapshot.contract {
        // A contract without a sidecar (declared `--check` floor) has its
        // commands in `checks` below.
    }
    // Declared checks and the plan's acceptance commands are two sources of
    // the same answer, so they share one segment — the same rule the mode band
    // applies. The plan wins when it has any: those commands were written for
    // this task, and the plan panel lists them in full.
    let checks = match &snapshot.plan {
        Some(plan) if !plan.verification.is_empty() => Some((plan.verification.len(), "plan")),
        _ if !snapshot.checks.is_empty() => {
            let source = match snapshot.check_source.as_deref() {
                Some("flag") => "flag",
                Some("planned_task") | Some("plan") => "plan",
                _ => "declared",
            };
            Some((snapshot.checks.len(), source))
        }
        _ => None,
    };
    if let Some((count, source)) = checks {
        optional.push(format!(
            "{count} check{} ({source})",
            if count == 1 { "" } else { "s" }
        ));
    }
    if !snapshot.pending.is_empty() {
        optional.push(format!(
            "{} approval{}",
            snapshot.pending.len(),
            if snapshot.pending.len() == 1 { "" } else { "s" }
        ));
    }
    if let Some(todo) = snapshot.todo.filter(TodoLine::is_visible) {
        optional.push(format!("todos {}/{}", todo.done, todo.total));
    }
    if let Some(lane) = &snapshot.lane {
        if lane.size != "small" {
            optional.push(format!("lane {}", lane.size));
        }
    }
    if let Some(tool) = &snapshot.running_tool {
        optional.push(format!("running {tool}"));
    }
    if optional.is_empty() {
        return None;
    }
    // Priority is the push order above: the plan's progress outranks a tool
    // name, checks outrank approvals, approvals outrank todos. A segment that
    // does not fit is dropped rather than clipping the whole row.
    let fits = |parts: &[String]| {
        let mut candidate = parts.to_vec();
        candidate.push(hint.to_owned());
        UnicodeWidthStr::width(candidate.join(" · ").as_str()) <= width
    };
    let mut parts: Vec<String> = Vec::new();
    for segment in optional {
        let mut candidate = parts.clone();
        candidate.push(segment);
        if fits(&candidate) {
            parts = candidate;
        } else {
            // Priority order: a segment that does not fit ends the row; a
            // lower-priority segment must not fill the gap it left.
            break;
        }
    }
    if parts.is_empty() {
        return None;
    }
    parts.push(hint.to_owned());
    Some(clip(&parts.join(" · "), width))
}

/// Where a submitted plan stands, in one phrase, shared by the band, the mode
/// panel and the plan plugin's panel and `status`.
///
/// The three outcomes have to be named separately, because the sidecar's
/// `approval` field is only the decision *id* written at submission: it says
/// nothing about whether anyone decided. Reading it as "approved whenever it
/// exists and nothing is queued" reported a **denied** plan as `approval p1` —
/// a denial just clears the in-memory submission and leaves the sidecar alone.
/// So the caller passes the outcome it read from the journal, not a presence bit.
pub enum PlanOutcome<'a> {
    /// A decision is still queued.
    Awaiting,
    /// The user approved it and it is still executing.
    Approved(&'a str),
    /// The user denied it.
    Denied(&'a str),
    /// Submitted before this build recorded decisions, or no decision yet.
    Undecided(&'a str),
    /// The approval expired without a decision.
    Expired(&'a str),
    /// The plan was withdrawn by leaving plan mode.
    Cancelled(&'a str),
    /// The approved plan's verification contract was satisfied and retired.
    Completed(&'a str),
    /// The sidecar has no decision id at all.
    NotSubmitted,
}

impl PlanOutcome<'_> {
    /// The phrase a status surface prints.
    pub fn phrase(&self) -> String {
        match self {
            Self::Awaiting => "awaiting approval".to_owned(),
            Self::Approved(id) => format!("approved {id}"),
            Self::Denied(id) => format!("denied {id}"),
            Self::Undecided(id) => format!("not decided ({id})"),
            Self::Expired(id) => format!("expired {id}"),
            Self::Cancelled(id) => format!("cancelled {id}"),
            Self::Completed(id) => format!("completed (verified) {id}"),
            Self::NotSubmitted => "not submitted for approval".to_owned(),
        }
    }
}

/// Build a [`PlanOutcome`] from the sidecar's id and the journal's decision.
///
/// `decision` is `None` when the journal has no record of this plan id (a
/// legacy sidecar, or a decision made in another process that has not been
/// re-read yet). That case says `not decided`, never `approved`.
pub fn plan_outcome<'a>(
    approval: Option<&'a str>,
    awaiting: bool,
    decision: Option<&'a str>,
) -> PlanOutcome<'a> {
    if awaiting {
        return PlanOutcome::Awaiting;
    }
    let Some(id) = approval else {
        return PlanOutcome::NotSubmitted;
    };
    match decision {
        Some("approved") => PlanOutcome::Approved(id),
        Some("denied") => PlanOutcome::Denied(id),
        Some("expired") => PlanOutcome::Expired(id),
        Some("cancelled") => PlanOutcome::Cancelled(id),
        Some("completed") => PlanOutcome::Completed(id),
        _ => PlanOutcome::Undecided(id),
    }
}

/// The full-screen panel's lines.
///
/// Sections are separated by one blank line and every row is clipped to
/// `width`. The approval queue is the only section whose length is unbounded;
/// it sits last, so a caller with a height budget can keep the head (the fixed
/// settings rows) and drop the queue's tail.
pub fn panel_lines(snapshot: &ForemanSnapshot, width: usize) -> Vec<String> {
    panel_lines_with_selection(snapshot, width, None)
}

/// [`panel_lines`] with a selectable approval queue.
///
/// `selected` is an index into [`ForemanSnapshot::pending`]; the record it
/// names gets the `→` marker instead of the `◆` bullet. The interactive
/// panel passes its marker position so `a`/`d`/`r` have a visible target;
/// every non-interactive caller passes `None` and gets the read-only shape.
pub fn panel_lines_with_selection(
    snapshot: &ForemanSnapshot,
    width: usize,
    selected: Option<usize>,
) -> Vec<String> {
    let Some(mode) = snapshot.surface_name() else {
        return normal_panel_lines_with_selection(snapshot, width, selected);
    };
    let mut lines: Vec<String> = Vec::new();
    let activity = snapshot.activity().unwrap_or("idle");
    lines.push(clip(&format!("Mode panel · {mode} · {activity}"), width));
    // The first row answers "do I need to do anything?" before the user has
    // to parse the queue. It is a banner, not a section: it disappears into
    // `No action needed` when the foreman is working on its own.
    lines.push(clip(&action_line(snapshot, selected.is_some()), width));

    // Now: what the mode is doing this second. This is the row the user opened
    // the panel for; settings come last because they answer "how was this
    // configured", not "what is happening".
    //
    // The lane, the worker round and the declared checks describe the *mode's
    // setup*, not the phase, so they are not gated on the phase sentence: a
    // foreman that finished a turn drops back to `Idle`, and hiding the
    // configuration then made the panel disagree with the band, which still
    // prints those segments.
    // One blank after the banner, and only when a section actually follows:
    // an idle panel with no setup rows would otherwise end on a dangling
    // separator between the banner and the approvals block.
    let has_setup_rows = snapshot.activity_sentence().is_some()
        || snapshot.lane.is_some()
        || snapshot.worker_generation > 0
        || !snapshot.checks.is_empty()
        || !snapshot.workers.is_empty()
        || snapshot.usage.is_visible()
        || snapshot.report.is_some()
        || snapshot.plan.is_some();
    if has_setup_rows {
        lines.push(String::new());
    }
    if let Some(sentence) = snapshot.activity_sentence() {
        lines.push(clip(&format!("Now: {sentence}"), width));
    }
    if let Some(lane) = &snapshot.lane {
        lines.push(clip(
            &format!("  lane: {} — {}", lane.size, lane.reason),
            width,
        ));
    }
    if snapshot.worker_generation > 0 {
        lines.push(clip(
            &format!(
                // Same words the band uses (`review passed` / `review
                // pending`): one state must not have two names across the two
                // surfaces of the same mode.
                "  workers: round {} · review {}",
                snapshot.worker_generation,
                if snapshot.review_passed {
                    "passed"
                } else {
                    "pending"
                },
            ),
            width,
        ));
    }
    if !snapshot.checks.is_empty() {
        lines.push(clip(
            &format!(
                "  checks: {} ({})",
                snapshot.checks.len(),
                // One tag vocabulary for both surfaces; see the band's map.
                // `declared` is the fallback on both, so a sidecar whose
                // `source` says something this build does not know still reads
                // as "declared checks of unknown producer" instead of
                // `1 declared (none)`, which contradicted itself.
                match snapshot.check_source.as_deref() {
                    Some("flag") => "flag",
                    Some("planned_task") | Some("plan") => "plan",
                    _ => "declared",
                },
            ),
            width,
        ));
    }
    // The workers the subagent activity board is running for this session.
    // Each row is what that worker is doing right now (task, state, elapsed,
    // turns, tokens, latest output); the section is capped so a wide fan-out
    // cannot push the approval queue and settings out of the panel.
    if !snapshot.workers.is_empty() {
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.push(String::new());
        }
        let running = snapshot
            .workers
            .iter()
            .filter(|worker| worker.state == "running")
            .count();
        let done = snapshot
            .workers
            .iter()
            .filter(|worker| worker.state == "done")
            .count();
        let failed = snapshot
            .workers
            .iter()
            .filter(|worker| worker.state == "failed" || worker.state == "aborted")
            .count();
        let mut bits: Vec<String> = Vec::new();
        if running > 0 {
            bits.push(format!("{running} running"));
        }
        if done > 0 {
            bits.push(format!("{done} done"));
        }
        if failed > 0 {
            bits.push(format!("{failed} failed"));
        }
        let header = if bits.is_empty() {
            format!("Workers: {}", snapshot.workers.len())
        } else {
            format!(
                "Workers: {} total ({})",
                snapshot.workers.len(),
                bits.join(" · ")
            )
        };
        lines.push(clip(&header, width));
        // `workers` is documented newest-last (the activity board appends), so
        // the cap keeps the NEWEST rows: a fan-out past the cap must not hide
        // the runs that just started or are still running.
        let start = snapshot.workers.len().saturating_sub(MAX_WORKER_ROWS);
        if start > 0 {
            lines.push(clip(&format!("  … +{start} more"), width));
        }
        for worker in snapshot.workers.iter().skip(start) {
            lines.push(clip(&format!("  {}", worker.summary()), width));
        }
    }
    let usage_line = snapshot.usage.summary();
    let report_line = snapshot.report.as_ref().map(ReportLine::summary);
    if usage_line.is_some() || report_line.is_some() {
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.push(String::new());
        }
        if let Some(usage) = usage_line {
            lines.push(clip(&format!("Usage: {usage}"), width));
        }
        if let Some(report) = report_line {
            lines.push(clip(&report, width));
        }
    }
    if let Some(plan) = &snapshot.plan {
        // A blank separator only when something came before the plan: with an
        // idle phase and no lane/workers/checks the header is the last row,
        // and a leading blank would push the plan one line further down for no
        // reason.
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.push(String::new());
        }
        lines.extend(plan_section(plan, width));
    }
    // One separator before the queue, and never two in a row: a section that
    // was skipped above already left the blank that would double here (an idle
    // foreman with no plan used to print two consecutive empty rows).
    if lines.last().is_some_and(|line| !line.is_empty()) {
        lines.push(String::new());
    }

    // Approval queue: the one section a user opens this panel to act on.
    let workers: Vec<&ApprovalRecord> = snapshot.pending_of(ApprovalKind::Worker).collect();
    let plans: Vec<&ApprovalRecord> = snapshot.pending_of(ApprovalKind::Plan).collect();
    if workers.is_empty() && plans.is_empty() {
        lines.push(clip("Approvals: none pending.", width));
    } else {
        lines.push(clip(
            &format!(
                "Approvals: {} pending ({} worker, {} plan)",
                snapshot.pending.len(),
                workers.len(),
                plans.len()
            ),
            width,
        ));
        // Display order groups workers before plans; the marker index is into
        // the SNAPSHOT list (what the panel's cursor counts), so map each
        // display row back to its snapshot position.
        let order: Vec<usize> = snapshot
            .pending
            .iter()
            .enumerate()
            .filter(|(_, record)| record.kind == ApprovalKind::Worker)
            .chain(
                snapshot
                    .pending
                    .iter()
                    .enumerate()
                    .filter(|(_, record)| record.kind == ApprovalKind::Plan),
            )
            .map(|(index, _)| index)
            .collect();
        for index in order {
            let Some(record) = snapshot.pending.get(index) else {
                continue;
            };
            let kind = record.kind.label();
            let marker = if selected == Some(index) {
                "→"
            } else {
                "◆"
            };
            lines.push(clip(
                &format!("  {marker} {kind} {} · {}", record.id, record.summary),
                width,
            ));
        }
        if selected.is_some() {
            lines.push(clip(
                "  ↑/↓ select · a approve · d deny · r deny with feedback",
                width,
            ));
        } else {
            lines.push(clip(
                "  Decide with /approvals. A detached `pir foreman approve <id>` writes the \
                 decision for the run it resumes; this session sees it on resume.",
                width,
            ));
        }
    }
    lines.push(String::new());
    // Settings last: configuration is reference, not activity.
    lines.push(clip(
        &format!(
            "Settings: worktree={} · router={} · approvals={}",
            if snapshot.settings.worktree {
                "on"
            } else {
                "off"
            },
            snapshot.settings.router.label(),
            snapshot.settings.approvals.label(),
        ),
        width,
    ));
    lines.push(String::new());
    lines.push(clip(
        if selected.is_some() {
            "Esc closes · a/d decide · r deny with feedback · /mode picks the mode"
        } else {
            "Esc closes · /approvals decides · /mode picks the mode"
        },
        width,
    ));
    lines
}

/// Maximum worker rows the panel prints before collapsing the rest.
const MAX_WORKER_ROWS: usize = 8;

/// The panel's top banner: whether the user has to act, and how.
fn action_line(snapshot: &ForemanSnapshot, interactive: bool) -> String {
    if !snapshot.pending.is_empty() {
        let count = snapshot.pending.len();
        let noun = if count == 1 { "approval" } else { "approvals" };
        if interactive {
            format!(
                "Action needed: {count} {noun} waiting — a approve · d deny · r deny with feedback"
            )
        } else {
            format!("Action needed: {count} {noun} waiting — decide with /approvals")
        }
    } else if snapshot.phase == Some(Phase::Unverified) {
        // Only promise a report when one was actually stored (a plan contract
        // completing in Normal mode has no foreman delivery report).
        if snapshot.report.is_some() {
            "Action needed: result UNVERIFIED — /foreman report shows why; send a new task or /mode normal"
                .to_owned()
        } else {
            "Action needed: result UNVERIFIED — send a new task or /mode normal".to_owned()
        }
    } else if snapshot.phase == Some(Phase::Verified) {
        // A verified plan contract (Normal mode) reaches this phase without a
        // foreman delivery report; only claim one is ready when it exists.
        if snapshot.report.is_some() {
            "Done — delivery report ready (/foreman report)".to_owned()
        } else {
            "Done — verified".to_owned()
        }
    } else if snapshot.phase.is_none() || snapshot.phase == Some(Phase::Idle) {
        if snapshot.delegates {
            "Ready — type a task to delegate".to_owned()
        } else {
            "Ready — type a task to start".to_owned()
        }
    } else {
        let label = snapshot
            .mode()
            .map(|mode| mode.label().to_owned())
            .unwrap_or_else(|| "mode".to_owned());
        format!("No action needed — {label} is working")
    }
}

/// The NORMAL session panel (`ctrl+shift+m` when no mode is active).
///
/// It replaces the old two-line "mode is normal" stub with the same facts the
/// band compresses: what the session is doing, its lane and checks, a plan
/// contract, the approval queue, the todo counts, and the way back into a
/// mode. No mode name is shouted at the top — normal IS the baseline.
///
/// The public entry is [`panel_lines`] (via
/// [`panel_lines_with_selection`]); this shape exists because the normal
/// branch needs the marker position its padded rows carry.
fn normal_panel_lines_with_selection(
    snapshot: &ForemanSnapshot,
    width: usize,
    selected: Option<usize>,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(clip("Session · normal mode · full tool surface", width));
    lines.push(String::new());
    if let Some(tool) = &snapshot.running_tool {
        lines.push(clip(&format!("Now: running {tool}"), width));
    } else {
        lines.push(clip("Now: idle", width));
    }
    if let Some(lane) = &snapshot.lane {
        lines.push(clip(
            &format!("  lane: {} — {}", lane.size, lane.reason),
            width,
        ));
    }
    if !snapshot.checks.is_empty() {
        lines.push(clip(
            &format!(
                "  checks: {} ({})",
                snapshot.checks.len(),
                match snapshot.check_source.as_deref() {
                    Some("flag") => "flag",
                    Some("planned_task") | Some("plan") => "plan",
                    _ => "declared",
                }
            ),
            width,
        ));
        for command in &snapshot.checks {
            lines.push(clip(&format!("    $ {command}"), width));
        }
    }
    if let Some(plan) = &snapshot.plan {
        let (done, total) = (
            plan.tasks
                .iter()
                .filter(|task| task.status == "done")
                .count(),
            plan.tasks.len(),
        );
        lines.push(clip(
            &format!(
                "  plan: {} · {done}/{total} steps",
                plan_outcome(
                    plan.approval.as_deref(),
                    plan.awaiting,
                    plan.decision.as_deref()
                )
                .phrase()
            ),
            width,
        ));
    }
    if let Some(todo) = snapshot.todo.filter(TodoLine::is_visible) {
        lines.push(clip(
            &format!(
                "  todos: {}/{} done{}",
                todo.done,
                todo.total,
                if todo.in_progress > 0 {
                    format!(" · {} in progress", todo.in_progress)
                } else {
                    String::new()
                }
            ),
            width,
        ));
    }
    lines.push(String::new());
    if snapshot.pending.is_empty() {
        lines.push(clip("Approvals: none pending.", width));
    } else {
        lines.push(clip(
            &format!("Approvals: {} pending", snapshot.pending.len()),
            width,
        ));
        for (index, record) in snapshot.pending.iter().enumerate() {
            let marker = if selected == Some(index) {
                "→"
            } else {
                "◆"
            };
            lines.push(clip(
                &format!(
                    "  {marker} {} {} · {}",
                    record.kind.label(),
                    record.id,
                    record.summary
                ),
                width,
            ));
        }
        lines.push(clip(
            "  ↑/↓ select · a approve · d deny · r deny with feedback",
            width,
        ));
    }
    lines.push(String::new());
    lines.push(clip("Switch modes with /mode <label>; Esc closes.", width));
    lines
}

/// The plan-of-record section: file, check-list, acceptance commands.
///
/// Rendered only when the snapshot carries a [`PlanView`]. The sidecar path is
/// worth a row of its own — it is the one durable artefact the user can open
/// outside the session, so the panel is where they learn its name.
fn plan_section(plan: &PlanView, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    if !plan.submitted {
        lines.push(clip("Plan · none submitted yet.", width));
        lines.push(clip(
            "  Submit one with the submit_plan tool; it lands next to the session.",
            width,
        ));
        if !plan.path.is_empty() {
            lines.push(clip(&format!("  file: {}", plan.path), width));
        }
        return lines;
    }
    let (done, total) = (
        plan.tasks
            .iter()
            .filter(|task| task.status == "done")
            .count(),
        plan.tasks.len(),
    );
    // `awaiting` is the only thing that means "still waiting": the approval id
    // is written at submission, before anyone decides. One phrase helper for
    // this panel, the band and the plan plugin, so the three cannot disagree.
    let status = plan_outcome(
        plan.approval.as_deref(),
        plan.awaiting,
        plan.decision.as_deref(),
    )
    .phrase();
    let header = format!("Plan · {done}/{total} steps · {status}");
    lines.push(clip(&header, width));
    // The sidecar gets its own row: a long path used to shove the status out
    // of the header, and the path is the one durable artefact the user can
    // open outside the session.
    if !plan.path.is_empty() {
        lines.push(clip(&format!("  file: {}", plan.path), width));
    }
    // The prose first: it is the plan a human is being asked to approve; the
    // checklist below is its index. A cap keeps one runaway plan from pushing
    // every other section out of the panel.
    if !plan.body.trim().is_empty() {
        lines.push(String::new());
        lines.push(clip("Plan:", width));
        for line in wrap_display(plan.body.trim(), width.saturating_sub(2), 40) {
            lines.push(format!("  {line}"));
        }
    }
    if plan.tasks.is_empty() {
        lines.push(clip(
            "  steps: none declared — the plan is incomplete",
            width,
        ));
    } else {
        for task in &plan.tasks {
            // `○` pending, `◐` in progress, `✓` done — the same three glyph
            // shapes the todo dock uses, so the states read the same way.
            let mark = match task.status.as_str() {
                "done" => "✓",
                "in_progress" => "◐",
                _ => "○",
            };
            lines.push(clip(
                &format!("  {mark} {}. {}", task.id, task.subject),
                width,
            ));
        }
    }
    if plan.verification.is_empty() {
        lines.push(clip("  acceptance: none declared", width));
    } else {
        lines.push(clip(
            &format!("  acceptance: {}", plan.verification.len()),
            width,
        ));
        for command in &plan.verification {
            lines.push(clip(&format!("    $ {command}"), width));
        }
    }
    lines
}
