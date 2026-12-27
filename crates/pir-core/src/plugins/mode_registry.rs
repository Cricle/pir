//! Plugin-defined session modes: the `registerMode` channel.
//!
//! Until now the set of session modes was a closed enum inside the mode
//! builtin: `normal | foreman | plan`, with every engine branch matching on it.
//! A mode was therefore something only the core could add, which is exactly
//! the property that made third-party modes impossible — an extension could
//! register a command but not a *mode* with a prompt contract, a tool
//! allowlist and an initial phase.
//!
//! This module opens that up. A plugin registers a [`ModeDefinition`] during
//! `register()`; the host merges every definition into one [`ModeRegistry`]
//! and binds it as a service. The `mode` builtin keeps what must stay singular
//! (the active mode, the approval queue, the journal, the execution contract,
//! the status cells) and *consults* the registry instead of matching an enum.
//!
//! # Why registration and not `on_context`
//!
//! `register()` runs before `bind_context` (`PluginHost::build`), so a mode's
//! definition cannot arrive through [`PluginContext`](super::PluginContext).
//! It travels on [`PluginRegistrations`](super::plugin::PluginRegistrations)
//! like tools and commands do, and the host folds it in.
//!
//! # What a definition may and may not do
//!
//! A definition is *data plus two plain function pointers*: labels, an
//! allowlist, a prompt builder, an initial phase. It cannot own state, run
//! code on the event loop, or publish status cells. That is deliberate — the
//! mode host is the single writer for the mode/phase status keys, so two modes
//! can never race the footer, and the builtin replaceability rule stays
//! unchanged.
//!
//! A plugin that needs richer per-mode behaviour registers its own tools and
//! events; a mode definition only says how the *session* behaves while that
//! mode is active.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use pir_builtin_mode::{ModeSettings, Phase};

/// The types a [`ModeDefinition`] is written in, re-exported here.
///
/// A plugin author names exactly these when writing a definition: the prompt
/// builder takes a [`ModeSettings`] and `initial_phase` takes a [`Phase`].
/// Re-exporting them from the registration module means the author imports the
/// channel they are registering through, rather than having to know which
/// engine-free crate those two types live in.
pub use pir_builtin_mode::{ModeSettings as DefinitionSettings, Phase as DefinitionPhase};

/// How a mode proves a run is verified: a tool the model submits the verdict
/// through, and the agent whose successful call makes that verdict credible.
///
/// The engine does not parse evidence text. It records the submission, checks
/// that the judge agent's latest call succeeded, and lets the mode's existing
/// settle gate (worker generations, nudge budget, delivery report) decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvidenceSpec {
    /// Tool name the mode requires the submission through.
    pub tool: &'static str,
    /// Subagent whose successful result the submission is checked against.
    pub judge_agent: &'static str,
}

impl EvidenceSpec {
    /// The built-in contract: `submit_evidence`, judged by `reviewer`.
    pub const fn foreman() -> Self {
        Self {
            tool: pir_builtin_mode::SUBMIT_EVIDENCE_TOOL,
            judge_agent: "reviewer",
        }
    }
}

/// How a session behaves while one mode is active.
///
/// Construct one with [`ModeDefinition::new`] and refine it with the builder
/// methods; the `register_mode` call takes it by value.
#[derive(Clone)]
pub struct ModeDefinition {
    /// Wire label and identity (`"foreman"`, `"plan"`, or a plugin's own).
    /// Persisted as-is, so changing it is a breaking change for existing
    /// sessions.
    pub label: Arc<str>,
    /// Whether direct (non-delegated) tools are restricted to
    /// [`Self::allowed_tools`]. A read-only mode hides and refuses everything
    /// outside its list; a non-restricting definition hides nothing.
    pub read_only: bool,
    /// System-prompt section key. Two modes must not share one: the section is
    /// keyed by this string in the prompt contract.
    pub section: Arc<str>,
    /// The prompt contract, built from the live settings.
    ///
    /// A function pointer rather than a `String` so a definition can reflect
    /// the routing settings (foreman's worktree/router/manual-approval text)
    /// without the registry having to know about settings reconciliation.
    ///
    /// `None` for a definition whose prompt is a fixed string
    /// ([`Self::prompt_text`]): the JS face cannot pass a function, and a
    /// `fn` pointer cannot capture the string it would have to return.
    pub prompt: Option<fn(&ModeSettings) -> String>,
    /// A fixed prompt, used when [`Self::prompt`] is `None`. Empty means the
    /// definition contributes no wording of its own.
    pub prompt_text: Arc<str>,
    /// Direct tools the model may see and call while this mode is active.
    /// Empty for a non-restricting definition.
    pub allowed_tools: Arc<[&'static str]>,
    /// The phase the session enters when this mode activates.
    pub initial_phase: Phase,
    /// The one-line notice a user sees on activation.
    pub switch_message: Arc<str>,
    /// Whether a resumed session announces the mode in a transition message.
    pub announce_on_resume: bool,
    /// Whether this mode installs an `agent_before_settle` handler.
    ///
    /// The settle handler serializes the transcript, so a mode that has no
    /// gate of its own must say so or every such session pays that cost.
    pub wants_settle_handler: bool,
    /// Whether this mode produces **plan** approvals: a submission that, once
    /// approved, becomes the session's execution contract.
    ///
    /// The approval queue is shared and `ApprovalKind` is its only
    /// discriminator, so this flag is how the host knows to render and resolve
    /// a mode's records as plans. A mode that only delegates leaves it false.
    pub accepts_plans: bool,
    /// How `subagent` calls behave under this mode.
    ///
    /// This is the one delegated surface every mode touches, and the two
    /// builtins want opposite things from it: an investigation wants children
    /// that cannot mutate, while a router wants full workers behind a human
    /// decision and a read-only reviewer. Expressing it as a policy keeps the
    /// engine from matching labels.
    pub subagent: SubagentPolicy,
    /// How this mode proves a run is verified, if it gates settling at all.
    ///
    /// `Some` turns on the settle gate's evidence path: the model must submit
    /// the configured tool and the named judge's latest call must have
    /// succeeded before the run may finish. `None` leaves the gate exactly as
    /// the mode's other flags define it.
    pub evidence: Option<EvidenceSpec>,
    /// Whether [`Self::prompt_for`](ModeDefinition::prompt_for) prepends the
    /// shared evidence procedure to the author's prompt.
    ///
    /// Set by [`ModeDefinition::evidence_with_procedure`]. The author's
    /// `prompt` then only has to say what is *different* about the mode; the
    /// delegate → judge → submit procedure comes from
    /// [`evidence_procedure`](pir_builtin_mode::evidence_procedure) with
    /// the mode's own judge and tool names, so a third-party mode cannot get
    /// the procedure wrong (a prompt that sends the model to the wrong agent
    /// opens a worker generation the mode can never close).
    pub use_default_procedure: bool,
}

/// What a mode does with `subagent` calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SubagentPolicy {
    /// No special handling: the call runs exactly as it would in the baseline.
    #[default]
    Unrestricted,
    /// Children may not mutate: the agent must be one of a fixed read-only
    /// set, and every child's tool allowlist is replaced with a read-only one.
    ReadOnlyChildren,
    /// Children are the mode's workers: a worker delegation may queue a human
    /// decision, every worker advances a generation that invalidates earlier
    /// review evidence, and a reviewer child is fenced to inspection tools.
    Delegate,
}

impl ModeDefinition {
    /// A definition with the required identity and prompt, and the permissive
    /// defaults a plugin author has to change explicitly to restrict anything.
    pub fn new(label: &str, section: &str, prompt: fn(&ModeSettings) -> String) -> Self {
        Self {
            label: Arc::from(label),
            read_only: false,
            section: Arc::from(section),
            prompt: Some(prompt),
            prompt_text: Arc::from(""),
            allowed_tools: Arc::from(Vec::new()),
            initial_phase: Phase::Planning,
            switch_message: Arc::from(format!("Mode enabled: {label}.")),
            announce_on_resume: true,
            wants_settle_handler: false,
            accepts_plans: false,
            subagent: SubagentPolicy::Unrestricted,
            evidence: None,
            use_default_procedure: false,
        }
    }

    /// A definition whose prompt is the fixed string `prompt`, for a source
    /// that has no functions to hand over (the JS `pi.registerMode`). The
    /// string is the whole contract unless an evidence procedure is added,
    /// in which case the procedure comes first (see
    /// [`Self::evidence_with_procedure`]).
    pub fn with_prompt_text(label: &str, section: &str, prompt: &str) -> Self {
        Self {
            // `prompt_for` prefers the function when there is one, so the
            // text is only read once this is `None`.
            prompt: None,
            prompt_text: Arc::from(prompt),
            ..Self::new(label, section, |_| String::new())
        }
    }

    /// Restrict direct tools to `allowed`.
    pub fn read_only(mut self, allowed: &[&'static str]) -> Self {
        self.read_only = true;
        self.allowed_tools = Arc::from(allowed.to_vec());
        self
    }

    /// Set the activation notice.
    pub fn switch_message(mut self, message: impl Into<Arc<str>>) -> Self {
        self.switch_message = message.into();
        self
    }

    /// Set the phase entered on activation.
    pub fn initial_phase(mut self, phase: Phase) -> Self {
        self.initial_phase = phase;
        self
    }

    /// Install an `agent_before_settle` handler for this mode.
    pub fn wants_settle_handler(mut self) -> Self {
        self.wants_settle_handler = true;
        self
    }

    /// Produce plan approvals: a submission that becomes the execution
    /// contract once approved.
    pub fn accepts_plans(mut self) -> Self {
        self.accepts_plans = true;
        self
    }

    /// Fence subagent children to a read-only tool set.
    pub fn read_only_children(mut self) -> Self {
        self.subagent = SubagentPolicy::ReadOnlyChildren;
        self
    }

    /// Treat subagent children as this mode's workers.
    pub fn delegates(mut self) -> Self {
        self.subagent = SubagentPolicy::Delegate;
        self
    }

    /// Require an evidence submission through `spec` before the run may settle.
    pub fn evidence(mut self, spec: EvidenceSpec) -> Self {
        self.evidence = Some(spec);
        self
    }

    /// [`Self::evidence`], and render the shared evidence procedure ahead of
    /// the author's prompt.
    ///
    /// The procedure names this mode's own judge and tool, so the author's
    /// prompt only describes what is specific to the mode. An author who
    /// wants full control over the wording uses [`Self::evidence`] instead.
    pub fn evidence_with_procedure(mut self, spec: EvidenceSpec) -> Self {
        self.evidence = Some(spec);
        self.use_default_procedure = true;
        self
    }

    /// Whether `tool` is visible and callable under this definition.
    pub fn allows_tool(&self, tool: &str) -> bool {
        // The evidence tool is the mode's exit surface, not a direct mutation:
        // a read-only definition must still permit the one call its gate
        // requires, or the mode could never verify.
        self.evidence.is_some_and(|spec| spec.tool == tool)
            || pir_builtin_mode::tool_allowed_in_definition(
                self.read_only,
                &self.allowed_tools,
                tool,
            )
    }

    /// The prompt contract for these settings.
    pub fn prompt_for(&self, settings: &ModeSettings) -> String {
        let authored = match self.prompt {
            Some(prompt) => prompt(settings),
            None => self.prompt_text.to_string(),
        };
        if !self.use_default_procedure {
            return authored;
        }
        // The flag is only ever set together with an evidence spec; a
        // definition that somehow has the flag without one renders as
        // authored rather than inventing a judge name.
        let Some(spec) = self.evidence else {
            return authored;
        };
        let procedure = pir_builtin_mode::evidence_procedure(spec.judge_agent, spec.tool);
        if authored.trim().is_empty() {
            procedure
        } else {
            format!("{procedure}\n\n{authored}")
        }
    }
}

impl std::fmt::Debug for ModeDefinition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModeDefinition")
            .field("label", &self.label)
            .field("read_only", &self.read_only)
            .field("section", &self.section)
            .field("allowed_tools", &self.allowed_tools)
            .field("initial_phase", &self.initial_phase)
            .field("wants_settle_handler", &self.wants_settle_handler)
            .field("accepts_plans", &self.accepts_plans)
            .field("subagent", &self.subagent)
            .field("evidence", &self.evidence)
            .field("use_default_procedure", &self.use_default_procedure)
            .finish()
    }
}

/// Why a definition could not be installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeInstallError {
    /// The label is empty or contains whitespace; it is used as a persisted
    /// identity and as a slash-command argument, so it has to be one token.
    InvalidLabel(String),
    /// Another plugin already claimed this label. First registration wins, the
    /// same rule tools and commands follow.
    Duplicate { label: String, existing: String },
}

impl std::fmt::Display for ModeInstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidLabel(label) => write!(
                f,
                "mode label `{label}` must be a single non-empty token (no whitespace)"
            ),
            Self::Duplicate { label, existing } => write!(
                f,
                "mode `{label}` is already defined by `{existing}`; the first definition wins"
            ),
        }
    }
}

/// The JSON face of a definition's evidence contract (`null` when it gates
/// nothing).
fn evidence_json(definition: &ModeDefinition) -> serde_json::Value {
    match definition.evidence {
        Some(spec) => serde_json::json!({
            "tool": spec.tool,
            "judgeAgent": spec.judge_agent,
        }),
        None => serde_json::Value::Null,
    }
}

/// Keep a registration-time string for the life of the process.
///
/// [`EvidenceSpec`] and `allowed_tools` are `'static` because a
/// [`ModeDefinition`] is cloned into every session's registry snapshot and
/// compared by pointer-cheap slices; they cannot borrow the JSON they came
/// from. A JS definition arrives as runtime data, so the only way to give it
/// that lifetime is to keep it.
///
/// The strings are INTERNED: a registry REBUILD re-runs `pi.registerMode`
/// parsing for the same plugin definitions, and the same labels/tool names
/// must not add one leaked copy per rebuild. A process-wide set reuses the
/// first `'static` copy, so growth is bounded by the distinct values a plugin
/// actually declares (a handful), not by rebuild count.
fn keep(value: &str) -> &'static str {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock, PoisonError};

    static INTERNED: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut interned = INTERNED
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = interned.get(value) {
        return existing;
    }
    let leaked: &'static str = Box::leak(value.to_owned().into_boxed_str());
    interned.insert(leaked);
    leaked
}

/// Build a [`ModeDefinition`] from the JSON `pi.registerMode` sends.
///
/// Every field is optional except `label`. The names are the JS face's
/// (camelCase); the defaults are [`ModeDefinition::new`]'s.
///
/// A definition that names no `prompt` gets an empty one, so with an
/// `evidence` spec the shared procedure is the whole contract.
pub fn mode_definition_from_json(definition: &serde_json::Value) -> Result<ModeDefinition, String> {
    use serde_json::Value;

    let text = |key: &str| -> Option<String> {
        definition
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
    };
    let string_list = |key: &str| -> Vec<String> {
        definition
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };

    let label = text("label").ok_or_else(|| "label must be a non-empty string".to_owned())?;
    // The same two rules `ModeRegistry::install` enforces, reported here so
    // the extension author gets the reason rather than a silent drop.
    if label.chars().any(char::is_whitespace) {
        return Err(format!("label must be one word: `{label}`"));
    }
    if label == pir_builtin_mode::NORMAL_LABEL {
        return Err("`normal` is the baseline and cannot be redefined".to_owned());
    }
    let section = text("section").unwrap_or_else(|| format!("{label}_mode"));
    let prompt = text("prompt").unwrap_or_default();
    let mut mode = ModeDefinition::with_prompt_text(&label, &section, &prompt);

    if definition
        .get("readOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        mode.read_only = true;
    }
    let allowed = string_list("allowedTools");
    if !allowed.is_empty() {
        mode.allowed_tools = allowed.iter().map(|tool| keep(tool)).collect();
    }
    mode.subagent = match text("subagent").as_deref() {
        Some("readOnlyChildren") => SubagentPolicy::ReadOnlyChildren,
        Some("delegate") => SubagentPolicy::Delegate,
        Some("unrestricted") | None => SubagentPolicy::Unrestricted,
        Some(other) => return Err(format!("unknown subagent policy `{other}`")),
    };
    if let Some(evidence) = definition.get("evidence").filter(|value| value.is_object()) {
        let tool = evidence
            .get("tool")
            .and_then(Value::as_str)
            .filter(|tool| !tool.is_empty())
            .ok_or_else(|| "evidence.tool must be a non-empty string".to_owned())?;
        let judge_agent = evidence
            .get("judgeAgent")
            .and_then(Value::as_str)
            .filter(|agent| !agent.is_empty())
            .ok_or_else(|| "evidence.judgeAgent must be a non-empty string".to_owned())?;
        // A JS definition has no way to ask for the procedure separately, so
        // an evidence mode always gets it: it is the contract the gate
        // enforces, and a JS author has no function to spell it out with.
        mode = mode.evidence_with_procedure(EvidenceSpec {
            tool: keep(tool),
            judge_agent: keep(judge_agent),
        });
    }
    if let Some(message) = text("switchMessage") {
        mode = mode.switch_message(message);
    }
    match text("initialPhase").as_deref() {
        Some("idle") => mode.initial_phase = Phase::Idle,
        Some("planning") => mode.initial_phase = Phase::Planning,
        Some("delegating") => mode.initial_phase = Phase::Delegating,
        Some("review") => mode.initial_phase = Phase::Review,
        Some("rework") => mode.initial_phase = Phase::Rework,
        Some("verified") => mode.initial_phase = Phase::Verified,
        Some("unverified") => mode.initial_phase = Phase::Unverified,
        Some(other) => return Err(format!("unknown initialPhase `{other}`")),
        None => {}
    }
    Ok(mode)
}

impl super::services::ModeService for ModeRegistry {
    fn labels(&self) -> Vec<String> {
        ModeRegistry::labels(self)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn contains(&self, label: &str) -> bool {
        ModeRegistry::contains(self, label)
    }

    fn definition(&self, label: &str) -> Option<serde_json::Value> {
        let definition = self.get(label)?;
        Some(serde_json::json!({
            "label": definition.label,
            "readOnly": definition.read_only,
            "section": definition.section,
            "allowedTools": definition.allowed_tools,
            "initialPhase": definition.initial_phase.label(),
            "switchMessage": definition.switch_message,
            "wantsSettleHandler": definition.wants_settle_handler,
            "announceOnResume": definition.announce_on_resume,
            "acceptsPlans": definition.accepts_plans,
            "subagent": match definition.subagent {
                SubagentPolicy::Unrestricted => "unrestricted",
                SubagentPolicy::ReadOnlyChildren => "readOnlyChildren",
                SubagentPolicy::Delegate => "delegate",
            },
            "evidence": evidence_json(definition),
        }))
    }

    fn all(&self) -> serde_json::Value {
        self.to_json()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A [`ModeRegistry`] every bound context shares, which the host can republish
/// without rebinding.
///
/// A context captures its services when it binds. The plugin list only
/// changes on a reload, which rebinds, so an immutable registry was enough —
/// until a mode could be registered mid-session: a JS extension may call
/// `pi.registerMode` from `session_start`, after the bind. Replacing the
/// host's `Arc` would leave every bound context on the old one, and rebinding
/// just to hand out a new registry runs every plugin's `on_context`, which for
/// the mode host means "another session" (it clears the worker board and the
/// usage ledger). So the context keeps ONE handle for the life of the host,
/// and [`Self::publish`] swaps the registry behind it.
///
/// Plugins still only read: the trait stays read-only, and only the host
/// holds a way to publish.
#[derive(Clone, Default)]
pub struct SharedModeRegistry {
    current: Arc<RwLock<Arc<ModeRegistry>>>,
}

impl SharedModeRegistry {
    pub fn new(registry: ModeRegistry) -> Self {
        Self {
            current: Arc::new(RwLock::new(Arc::new(registry))),
        }
    }

    /// Make `registry` the one every reader sees from now on.
    ///
    /// Crate-private on purpose: only the plugin host merges the plugin list,
    /// and it is the only caller. Nothing a plugin can reach publishes, so the
    /// read-only promise of `ModeService` holds.
    pub(crate) fn publish(&self, registry: Arc<ModeRegistry>) {
        *self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = registry;
    }

    /// The registry as it is now. A reader that holds this clone keeps the
    /// snapshot it read, which is what a single event wants.
    pub fn load(&self) -> Arc<ModeRegistry> {
        Arc::clone(
            &self
                .current
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

impl crate::plugins::services::ModeService for SharedModeRegistry {
    fn labels(&self) -> Vec<String> {
        self.load()
            .labels()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn contains(&self, label: &str) -> bool {
        self.load().contains(label)
    }

    fn definition(&self, label: &str) -> Option<serde_json::Value> {
        crate::plugins::services::ModeService::definition(&*self.load(), label)
    }

    fn all(&self) -> serde_json::Value {
        crate::plugins::services::ModeService::all(&*self.load())
    }

    /// The handle, not the registry inside it: a consumer that needs the typed
    /// definitions (`ModeState::refresh_mode_definitions`) downcasts to this
    /// type and calls [`Self::load`], so it reads the current registry rather
    /// than the one bound at the time.
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Every mode the loaded plugins defined, in registration order.
///
/// Ordered rather than hashed because the order is user-visible: it is the
/// order `/mode` lists modes in and the order the panel names them.
#[derive(Debug, Clone, Default)]
pub struct ModeRegistry {
    modes: BTreeMap<Arc<str>, ModeDefinition>,
    /// Parallel insertion order, so `labels()` does not re-sort.
    order: Vec<Arc<str>>,
    /// The plugin path that contributed each mode, for diagnostics.
    owners: BTreeMap<Arc<str>, Arc<str>>,
}

impl ModeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install one definition, attributed to `owner` (a plugin path).
    pub fn install(
        &mut self,
        definition: ModeDefinition,
        owner: &str,
    ) -> Result<(), ModeInstallError> {
        let label = definition.label.clone();
        if label.trim().is_empty() || label.chars().any(char::is_whitespace) {
            return Err(ModeInstallError::InvalidLabel(label.to_string()));
        }
        if label.as_ref() == pir_builtin_mode::NORMAL_LABEL {
            // `normal` is the baseline the host always has; letting a plugin
            // redefine it would let an extension silently change what "no mode"
            // means.
            return Err(ModeInstallError::InvalidLabel(label.to_string()));
        }
        if let Some(existing) = self.owners.get(&label) {
            return Err(ModeInstallError::Duplicate {
                label: label.to_string(),
                existing: existing.to_string(),
            });
        }
        self.order.push(Arc::clone(&label));
        self.owners.insert(Arc::clone(&label), Arc::from(owner));
        self.modes.insert(label, definition);
        Ok(())
    }

    /// The definition for `label`, if a loaded plugin contributed one.
    pub fn get(&self, label: &str) -> Option<&ModeDefinition> {
        self.modes.get(label)
    }

    /// Every defined label, in registration order.
    pub fn labels(&self) -> Vec<&str> {
        self.order.iter().map(|label| label.as_ref()).collect()
    }

    /// The plugin path that contributed `label`.
    pub fn owner(&self, label: &str) -> Option<&str> {
        self.owners.get(label).map(|owner| owner.as_ref())
    }

    pub fn is_empty(&self) -> bool {
        self.modes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.modes.len()
    }

    /// Whether `label` is a mode a loaded plugin defines.
    ///
    /// The baseline `normal` always resolves: it is the absence of a mode, not
    /// a definition.
    pub fn contains(&self, label: &str) -> bool {
        label == pir_builtin_mode::NORMAL_LABEL || self.modes.contains_key(label)
    }

    /// Resolve a persisted label to a definition, coercing an unregistered one
    /// to the baseline.
    ///
    /// A session persisted in a mode whose plugin is not loaded in this build
    /// must keep working — in the baseline, not wedged in a mode nobody
    /// governs. The caller sees both facts: `Ok(None)` for the baseline and
    /// `Err(label)` for the coerced case.
    pub fn resolve<'a>(&'a self, label: &'a str) -> Result<Option<&'a ModeDefinition>, &'a str> {
        if label == pir_builtin_mode::NORMAL_LABEL {
            return Ok(None);
        }
        match self.modes.get(label) {
            Some(definition) => Ok(Some(definition)),
            None => Err(label),
        }
    }

    /// A snapshot of every definition, for a consumer that needs the typed
    /// definitions without holding a borrow of the registry.
    ///
    /// The mode host stores this when its context binds: a definition is small
    /// (two `Arc` strings, a function pointer, an allowlist), and re-reading the
    /// service on every `tool_call` would mean a downcast per event.
    pub fn snapshot(&self) -> BTreeMap<Arc<str>, ModeDefinition> {
        self.modes.clone()
    }

    /// A JSON view of every mode, for the JS face and `/mode --json`.
    pub fn to_json(&self) -> serde_json::Value {
        let modes: Vec<serde_json::Value> = self
            .order
            .iter()
            .filter_map(|label| self.modes.get(label))
            .map(|definition| {
                serde_json::json!({
                    "label": definition.label,
                    "readOnly": definition.read_only,
                    "section": definition.section,
                    "allowedTools": definition.allowed_tools,
                    "initialPhase": definition.initial_phase.label(),
                    "switchMessage": definition.switch_message,
                    "wantsSettleHandler": definition.wants_settle_handler,
                    "announceOnResume": definition.announce_on_resume,
                    "acceptsPlans": definition.accepts_plans,
                    "subagent": match definition.subagent {
                        SubagentPolicy::Unrestricted => "unrestricted",
                        SubagentPolicy::ReadOnlyChildren => "readOnlyChildren",
                        SubagentPolicy::Delegate => "delegate",
                    },
                    "evidence": evidence_json(definition),
                })
            })
            .collect();
        serde_json::Value::Array(modes)
    }
}
