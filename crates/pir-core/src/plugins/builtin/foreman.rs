//! `builtin:foreman` — the read-only router mode, as a plugin-defined mode.
//!
//! A sibling of `builtin:plan` and the other half of the split: both are
//! ordinary plugins that contribute a [`ModeDefinition`], and neither is
//! special-cased in the engine. Foreman's definition is the stronger of the
//! two — it installs a settle handler, so a run cannot finish without an
//! independent reviewer — and that is exactly why the engine asks the
//! definition "do you gate?" instead of asking "are you foreman?".
//!
//! What lives here is only what is *foreman's*: the prompt contract, the tool
//! allowlist, the delegation policy, and the `/foreman` settings command.
//! Everything singular — the active mode, the approval queue, the journal, the
//! execution contract, the status cells, the band and panel — stays in
//! `builtin:mode`, because those must have exactly one owner.

use crate::plugins::mode_registry::{EvidenceSpec, ModeDefinition};
use crate::plugins::plugin::AgentPlugin;
use crate::plugins::source::PluginInfo;
use crate::plugins::RegistrationContext;
use pir_plugin_api::builtin_names;

/// `builtin:foreman` name (the `builtin:` prefix is added by [`PluginInfo`]).
pub const PLUGIN_NAME: &str = builtin_names::FOREMAN;
/// Prompt section this mode writes its contract into.
pub const FOREMAN_SECTION: &str = "foreman_mode";

/// The foreman contract. Static on purpose: user input never becomes part of
/// the system prompt through this plugin. The settings-dependent half
/// (`worktree`/`router`/manual approvals) is appended by
/// [`ModeSettings::prompt_addendum`](pir_builtin_mode::ModeSettings::prompt_addendum).
pub const FOREMAN_PROMPT: &str = r#"<foreman_mode>
You are in FOREMAN mode. The user explicitly enabled this mode.

Your job is to act as the foreman/router:
- Understand the user's goal, then make a short plan. Use the `todo` tool for
  a multi-step plan when useful.
- Do not edit files, run shell commands, or otherwise mutate the workspace
  yourself. Those direct tools are hidden and blocked in this mode.
- Your model-facing tool surface is restricted in this mode. Only the
  read-only tools, `subagent`, `todo`, and background status/abort tools are
  exposed. Never try to call an unlisted tool; delegate that work instead.
- Delegate every workspace mutation and command execution to the existing
  `subagent` tool. Use single mode for one task, parallel mode for independent
  tasks, and chain mode for dependent steps.
- Every worker task must be a compact brief, not a copy of the whole
  conversation: the goal, constraints, files/paths, and a concrete delivery
  contract (deliverable, minimum verifiable result, how success is checked).
  A worker that only reports progress, or whose call errors/aborts, has NOT
  delivered; do not treat it as done.
- Use only read-only tools (`read`, `grep`, `find`, `ls`, `tool_search`) to
  inspect the workspace and worker results.
- A worker whose call is errored or aborted is a failure. Delegate a concrete
  fix or report the blocker; never ask a reviewer to pass failed work. The
  settle gate rejects a reviewer PASS that follows a failed/aborted worker.
- After ANY successful worker delegation, run an independent verification with a
  `subagent` call whose agent is exactly `reviewer` before finishing.
- Give the reviewer the diff/test commands and the acceptance checklist, not
  the whole parent transcript. For a runnable deliverable, also give its path,
  working directory, an authorized smoke command, and the expected startup and
  first execution cycle. Require independent execution on the delivered version,
  not syntax-only evidence or a worker's report. If no safe command is
  available, report the blocker; do not settle with a PASS.
- The reviewer must reply with `PASS` or `FAIL` on its first line, followed by
  the concrete evidence it checked (paths and line numbers, commands run and
  their output). Treat only `PASS` as accepted.
- The reviewer's verdict is evidence, not the submission: after a passing
  review, call the `submit_evidence` tool with verdict "pass", a one-sentence
  summary, and the tool calls the claim rests on. A run without a submitted
  verdict and a successful reviewer call does not settle.
- On `FAIL`, an errored reviewer, or no reviewer result, submit verdict "fail"
  or delegate concrete fixes and verify again. Do not report completion in
  those states.
- If you try to finish without a passing reviewer, the settle gate sends you
  back (at most three times). Treat each gate message as a required next step.
  If the gate limit is reached, the UI marks the run UNVERIFIED.
- Report a short plan/phase summary to the user. Do not dump raw worker
  transcripts; the `/subagents` view already carries the details.
- NEVER waste time with sleep/poll loops. Subagent results and gate messages
  arrive as messages after your turn: issue the tool call, then END your turn
  and wait for the notification instead of sleeping, retrying, or doing busy
  work. If an approval is pending, ask the user and end the turn.
- Stay in foreman mode until the user runs `/mode normal` or `/mode plan`.
</foreman_mode>"#;

/// The foreman mode's definition: what the engine needs to run this mode.
pub fn foreman_definition() -> ModeDefinition {
    ModeDefinition::new(
        PLUGIN_NAME,
        FOREMAN_SECTION,
        // The only settings-dependent prompt half in the tree: a foreman run's
        // routing (worktree, process, manual approvals) changes what the model
        // must know before it delegates.
        |settings| format!("{FOREMAN_PROMPT}{}", settings.prompt_addendum()),
    )
    .read_only(pir_builtin_mode::FOREMAN_ALLOWED_TOOLS)
    .delegates()
    .wants_settle_handler()
    // The evidence contract is what makes this mode a router rather than just
    // a read-only fence: a worker's output is not accepted until the model has
    // submitted a verdict and the reviewer's call succeeded.
    .evidence(EvidenceSpec::foreman())
    .initial_phase(pir_builtin_mode::Phase::Planning)
    .switch_message(
        "Foreman mode enabled. Direct mutations are blocked; delegate via subagent and obtain an \
         independent reviewer PASS before finishing. Type the task you want delegated; \
         ctrl+shift+m shows workers, approvals and usage (or /foreman status for text).",
    )
}

/// `builtin:foreman`.
pub struct ForemanPlugin {
    info: PluginInfo,
}

impl ForemanPlugin {
    pub fn new() -> Self {
        Self {
            info: super::builtin_plugin_info(PLUGIN_NAME),
        }
    }
}

impl Default for ForemanPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentPlugin for ForemanPlugin {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        // Only the definition. `/foreman`, `/mode` and `/approvals` stay with
        // the mode host: they act on state (settings, the active mode, the
        // approval queue) that must have exactly one owner, and a second
        // registration of the same command would only be deduped into
        // `foreman:2`.
        ctx.register_mode(foreman_definition());
        Ok(())
    }
}
