//! Production host for the durable `pir.task` record.
//!
//! The durable crate deliberately knows nothing about the engine. This module is
//! the engine-side adapter: it supplies a [`PhaseRunner`] and owns the small
//! Harness lifecycle needed to create, resume, and settle one task.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::agent::tool_execution::ToolRegistry;
use crate::agent_session::{AgentSession, AgentSessionConfig};
use crate::ai::provider::ProviderRegistry;
use crate::ai::types::{AbortSignal, Model, StopReason, ThinkingLevel};
use crate::coding_agent::tool_selection::ToolSelection;
use crate::compaction::CompactionConfig;
use crate::config::settings::PerformanceSettings;
use crate::extensions::ExtensionHandle;
use crate::session_manager::{SessionManager, SessionWriterLock};

use pir_durable::harness::harness::{Harness, HarnessError, HarnessOptions};
use pir_durable::harness::scheduler::TaskScheduler;
use pir_durable::harness::task::Task;
use pir_durable::harness::task_record::{
    task_record_task, CheckSpec, PhaseOutcome, PhaseRunFuture, PhaseRunner, PhaseSpend, TaskBudget,
    TaskCheckpoint, TaskPhase, TaskRecordView,
};
use pir_durable::session::facade::ConversationOwnership;
use pir_durable::session::transaction::{TaskOptions, TaskOwnership};
use pir_durable::{Context, JsonlStorage, Storage, TaskId, TaskRecord};

/// A persistent transcript reused by every task phase.
#[derive(Clone, Debug)]
pub struct SessionTranscript {
    pub path: PathBuf,
    pub dir: PathBuf,
}

/// Inputs used to build an isolated engine session for each durable phase.
#[derive(Clone)]
pub struct TaskSessionSpec {
    pub provider_registry: Arc<ProviderRegistry>,
    pub model: Model,
    pub api_key: Option<String>,
    pub thinking: ThinkingLevel,
    pub tools: ToolRegistry,
    pub compaction: Option<CompactionConfig>,
    pub performance: PerformanceSettings,
    pub default_max_turns: usize,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub agent_dir: Option<PathBuf>,
    pub extensions: Option<ExtensionHandle>,
    pub tool_selection: Option<ToolSelection>,
    pub transcript: Option<SessionTranscript>,
    pub skills: Vec<crate::skills::SkillInfo>,
    pub prompt_templates: Vec<crate::coding_agent::prompt_templates::PromptTemplate>,
}

/// Optional producer for a phase's absolute continuation instant.
pub type PausePolicy = Arc<dyn Fn(&TaskPhase, PhaseSpend) -> Option<i64> + Send + Sync>;

/// Host configuration for one durable task store.
pub struct TaskHostConfig {
    pub store: PathBuf,
    pub session: TaskSessionSpec,
    pub lane: Option<String>,
    pub lane_reason: Option<String>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub timers: Option<pir_durable::Timers>,
    pub pause: Option<PausePolicy>,
}

impl std::fmt::Debug for TaskHostConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskHostConfig")
            .field("store", &self.store)
            .field("lane", &self.lane)
            .field("lane_reason", &self.lane_reason)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TaskHostError {
    #[error("invalid task specification: {0}")]
    Spec(#[from] pir_durable::harness::task_record::TaskSpecError),
    #[error("durable host error: {0}")]
    Harness(#[from] HarnessError),
    #[error("durable storage error: {0}")]
    Storage(#[from] pir_durable::StorageError),
    #[error("task record definition is unavailable")]
    MissingDefinition,
    #[error("task id is not valid: {0}")]
    InvalidTaskId(String),
    #[error("durable task store is already in use: {0}")]
    StoreInUse(PathBuf),
    #[error("engine phase failed: {0}")]
    Engine(String),
}

/// A settled durable task and its decoded view.
pub struct TaskRunOutcome {
    pub id: TaskId,
    pub record: TaskRecord,
    pub view: TaskRecordView,
}

/// Engine implementation of the durable phase seam.
pub struct EnginePhaseRunner {
    session: Arc<TaskSessionSpec>,
    pause: Option<PausePolicy>,
}

impl EnginePhaseRunner {
    pub fn new(session: TaskSessionSpec, pause: Option<PausePolicy>) -> Self {
        Self {
            session: Arc::new(session),
            pause,
        }
    }
}

impl PhaseRunner for EnginePhaseRunner {
    fn run_phase<'a>(
        &'a self,
        phase: &'a TaskPhase,
        objective: &'a str,
        budget: &'a TaskBudget,
        checks: &'a [CheckSpec],
        context: Context,
    ) -> PhaseRunFuture<'a> {
        let phase = phase.clone();
        let objective = objective.to_owned();
        let budget = *budget;
        let checks = checks.to_vec();
        let session = Arc::clone(&self.session);
        let pause = self.pause.clone();
        Box::pin(async move {
            let context_signal = context.signal().cloned();
            let mut performance = session.performance.clone();
            if budget.max_tokens > 0 {
                performance.max_total_tokens = Some(match performance.max_total_tokens {
                    Some(configured) if configured > 0 => configured.min(budget.max_tokens),
                    _ => budget.max_tokens,
                });
            }
            let max_turns = if budget.max_turns == u64::MAX {
                session.default_max_turns
            } else {
                budget.max_turns.min(usize::MAX as u64) as usize
            };
            let transcript = match session.transcript.as_ref() {
                Some(transcript) => Some(
                    SessionManager::open_with(&transcript.path, Some(&transcript.dir), None)
                        .map_err(|error| error.to_string())?,
                ),
                None => None,
            };
            let agent = if let Some(agent_dir) = session.agent_dir.as_ref() {
                AgentSession::new_arc_with_agent_dir(
                    AgentSessionConfig {
                        provider_registry: Arc::clone(&session.provider_registry),
                        model: session.model.clone(),
                        api_key: session.api_key.clone(),
                        thinking: session.thinking,
                        tools: session.tools.clone(),
                        session: transcript,
                        compaction: session.compaction.clone(),
                        max_turns: max_turns.max(1),
                        performance,
                        system_prompt: session.system_prompt.clone(),
                        cwd: session.cwd.clone(),
                        event_stream: None,
                        extensions: session.extensions.clone(),
                        tool_selection: session.tool_selection.clone(),
                        phone_child: None,
                    },
                    agent_dir.clone(),
                )
            } else {
                AgentSession::new_arc(AgentSessionConfig {
                    provider_registry: Arc::clone(&session.provider_registry),
                    model: session.model.clone(),
                    api_key: session.api_key.clone(),
                    thinking: session.thinking,
                    tools: session.tools.clone(),
                    session: transcript,
                    compaction: session.compaction.clone(),
                    max_turns: max_turns.max(1),
                    performance,
                    system_prompt: session.system_prompt.clone(),
                    cwd: session.cwd.clone(),
                    event_stream: None,
                    extensions: session.extensions.clone(),
                    tool_selection: session.tool_selection.clone(),
                    phone_child: None,
                })
            };
            if !session.skills.is_empty() || !session.prompt_templates.is_empty() {
                agent
                    .set_prompt_resources(session.skills.clone(), session.prompt_templates.clone());
            }
            if !session.append_system_prompt.is_empty() {
                agent.apply_prompt_overrides(None, session.append_system_prompt.clone());
            }
            // The runtime is shared by every phase: this phase's host may tear
            // down its native plugins/MCP manager, but must not stop the JS
            // actor that later phases still use.
            if let Some(host) = agent.plugin_host() {
                host.mark_js_shared();
            }
            let abort_watcher = context_signal.as_ref().map(|signal| {
                let signal = Arc::clone(signal);
                let agent = Arc::clone(&agent);
                tokio::spawn(async move {
                    signal.cancelled().await;
                    agent.abort();
                })
            });
            let prompt = format!(
                "Objective: {}\n\nPhase `{}`:\n{}",
                objective, phase.name, phase.instruction
            );
            let message = match agent.prompt(&prompt, Arc::new(|_| {})).await {
                Ok(message) => message,
                Err(error) => {
                    let diagnostics = agent.last_run_diagnostics();
                    let turns = diagnostics
                        .as_ref()
                        .map(|value| value.total.turns as u64)
                        .unwrap_or(0);
                    let tokens = diagnostics
                        .as_ref()
                        .map(|value| value.total.usage.total_tokens)
                        .unwrap_or(0);
                    return settle_phase(
                        &agent,
                        abort_watcher,
                        PhaseOutcome::failed(turns, tokens, error.to_string()),
                    )
                    .await;
                }
            };
            let diagnostics = agent.last_run_diagnostics();
            let turns = diagnostics
                .as_ref()
                .map(|value| value.total.turns as u64)
                .unwrap_or(0);
            let tokens = diagnostics
                .as_ref()
                .map(|value| value.total.usage.total_tokens)
                .unwrap_or(message.usage.total_tokens);
            let spend = PhaseSpend { turns, tokens };
            if matches!(
                message.stop_reason,
                StopReason::Error | StopReason::Aborted | StopReason::Length
            ) {
                let note = message
                    .error_message
                    .clone()
                    .unwrap_or_else(|| format!("agent stopped with {}", message.stop_reason));
                return settle_phase(
                    &agent,
                    abort_watcher,
                    PhaseOutcome::failed(turns, tokens, note),
                )
                .await;
            }
            let mut outcome = PhaseOutcome::ran(turns, tokens);
            let check_agent_dir = session
                .agent_dir
                .clone()
                .unwrap_or_else(crate::coding_agent::context::agent_dir);
            let session_cwd = session.cwd.clone();
            for check in &checks {
                if context_signal
                    .as_ref()
                    .is_some_and(|signal| signal.is_aborted())
                {
                    return settle_phase(
                        &agent,
                        abort_watcher,
                        PhaseOutcome::failed(turns, tokens, "task phase aborted"),
                    )
                    .await;
                }
                let check_cwd = resolve_check_cwd(check, session_cwd.as_deref());
                let check_abort = context_signal
                    .as_ref()
                    .map(|signal| signal.as_ref().clone());
                match run_check(check, &check_agent_dir, &check_cwd, check_abort).await {
                    Ok(()) => {}
                    Err(CheckExecutionError::Aborted) => {
                        return settle_phase(
                            &agent,
                            abort_watcher,
                            PhaseOutcome::failed(turns, tokens, "task phase aborted"),
                        )
                        .await;
                    }
                    Err(CheckExecutionError::Failed(note)) => {
                        outcome.status =
                            pir_durable::harness::task_record::PhaseStatus::CheckFailed;
                        outcome.note = Some(note);
                        break;
                    }
                    Err(CheckExecutionError::TimedOut(note)) => {
                        return settle_phase(
                            &agent,
                            abort_watcher,
                            PhaseOutcome::failed(turns, tokens, note),
                        )
                        .await;
                    }
                }
            }
            if let Some(until) = pause.as_ref().and_then(|callback| callback(&phase, spend)) {
                outcome = outcome.then_pause_until(until);
            }
            settle_phase(&agent, abort_watcher, outcome).await
        })
    }
}

/// End one phase's session: stop the abort watcher, then run the plugin
/// host's native `session_shutdown`/MCP teardown. The JS actor stays alive
/// (`mark_js_shared`), so later phases reuse the same runtime and
/// `TaskHost::close` performs the single real shutdown.
async fn settle_phase(
    agent: &AgentSession,
    abort_watcher: Option<tokio::task::JoinHandle<()>>,
    outcome: PhaseOutcome,
) -> Result<PhaseOutcome, String> {
    if let Some(watcher) = abort_watcher {
        watcher.abort();
    }
    agent.shutdown().await;
    Ok(outcome)
}

fn resolve_check_cwd(check: &CheckSpec, session_cwd: Option<&Path>) -> PathBuf {
    let cwd = Path::new(&check.cwd);
    if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        session_cwd
            .map(|base| base.join(cwd))
            .unwrap_or_else(|| cwd.to_path_buf())
    }
}

const TASK_CHECK_TIMEOUT: Duration = Duration::from_secs(10 * 60);

enum CheckExecutionError {
    Aborted,
    Failed(String),
    TimedOut(String),
}

async fn run_check(
    check: &CheckSpec,
    agent_dir: &Path,
    check_cwd: &Path,
    external_abort: Option<AbortSignal>,
) -> Result<(), CheckExecutionError> {
    let abort = AbortSignal::new();
    let external_watcher = external_abort.map(|external| {
        let abort = abort.clone();
        tokio::spawn(async move {
            external.cancelled().await;
            abort.abort();
        })
    });
    let result = match tokio::time::timeout(
        TASK_CHECK_TIMEOUT,
        crate::agent_session::bash::run_shell_command(
            &check.command,
            check_cwd,
            agent_dir,
            Some(abort.clone()),
            None,
        ),
    )
    .await
    {
        Ok(result) => Some(result),
        Err(_) => {
            abort.abort();
            None
        }
    };
    if let Some(watcher) = external_watcher {
        watcher.abort();
    }
    let Some(result) = result else {
        return Err(CheckExecutionError::TimedOut(format!(
            "check {:?} timed out",
            check.command
        )));
    };
    if result.cancelled {
        return Err(CheckExecutionError::Aborted);
    }
    match result.exit_code {
        Some(0) => Ok(()),
        Some(code) => Err(CheckExecutionError::Failed(format!(
            "check {:?} exited {code}: {}",
            check.command,
            result.output.trim()
        ))),
        None => Err(CheckExecutionError::Failed(format!(
            "check {:?} did not complete: {}",
            check.command,
            result.output.trim()
        ))),
    }
}

/// A held exclusive claim on one durable task-store directory.
pub struct TaskStoreLock {
    store: PathBuf,
    lock: Option<SessionWriterLock>,
}

impl TaskStoreLock {
    /// Acquire the standard session-writer lock for a durable store, rejecting
    /// a live owner rather than allowing two JSONL recovery/append writers.
    pub fn acquire(store: &Path) -> Result<Self, TaskHostError> {
        std::fs::create_dir_all(store).map_err(|error| {
            TaskHostError::Engine(format!("create task store {}: {error}", store.display()))
        })?;
        let lock_path = store.join(".task.lock");
        let lock = SessionWriterLock::acquire_at(lock_path.clone())
            .ok_or(TaskHostError::StoreInUse(lock_path))?;
        Ok(Self {
            store: store.to_path_buf(),
            lock: Some(lock),
        })
    }

    /// Directory protected by this claim.
    pub fn store(&self) -> &Path {
        &self.store
    }

    /// Release the claim early; drop also releases it.
    pub fn release(&mut self) {
        self.lock.take();
    }
}

impl Drop for TaskStoreLock {
    fn drop(&mut self) {
        self.release();
    }
}

/// Advisory lane metadata for a task, computed with the same pure sizer the
/// mode plugin uses. This records a label; it does not select a mode lane or
/// enable D1/D4.
#[cfg(feature = "subagent")]
pub fn advisory_lane(objective: &str, phases: &[TaskPhase]) -> Option<(String, String)> {
    let prompt = format!(
        "{objective}\n{}",
        phases
            .iter()
            .map(|phase| phase.instruction.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let size =
        crate::plugins::builtin::mode::size_task(&crate::plugins::builtin::mode::TaskInputs {
            named_files: Vec::new(),
            touched_modules: 0,
            prompt_shape: crate::plugins::builtin::mode::PromptShape::from_prompt(&prompt),
            failed_attempts: None,
        });
    Some((size.label().to_owned(), size.reason().to_owned()))
}

pub struct TaskHost {
    store_lock: Mutex<Option<TaskStoreLock>>,
    harness: Harness,
    definition: Arc<dyn pir_durable::harness::task::ErasedTask>,
    config: TaskHostConfig,
    runner: Arc<EnginePhaseRunner>,
}

impl TaskHost {
    pub async fn open(config: TaskHostConfig) -> Result<Self, TaskHostError> {
        let store_lock = TaskStoreLock::acquire(&config.store)?;
        Self::open_with_store_lock(config, store_lock).await
    }

    /// Open while retaining a store lock acquired before the host began any
    /// session/transcript setup (the CLI uses this to serialize pointer writes).
    pub async fn open_with_store_lock(
        config: TaskHostConfig,
        store_lock: TaskStoreLock,
    ) -> Result<Self, TaskHostError> {
        if store_lock.store() != config.store {
            return Err(TaskHostError::Engine(format!(
                "task store lock is for {}, not {}",
                store_lock.store().display(),
                config.store.display()
            )));
        }
        let storage: Arc<dyn Storage> = Arc::new(JsonlStorage::open(&config.store).await?);
        let runner = Arc::new(EnginePhaseRunner::new(
            config.session.clone(),
            config.pause.clone(),
        ));
        let task: Task = task_record_task(Some(Arc::clone(&runner) as Arc<dyn PhaseRunner>))?;
        let harness = Harness::open(
            storage,
            HarnessOptions {
                registry: Some(Arc::new(pir_durable::harness::create_registry())),
                tasks: vec![task.clone()],
                now: config.now.clone(),
                timers: config.timers.clone(),
                ..HarnessOptions::default()
            },
            Context::background(),
        )
        .await?;
        let definition = Arc::new(task).erased_shared();
        Ok(Self {
            store_lock: Mutex::new(Some(store_lock)),
            harness,
            definition,
            config,
            runner,
        })
    }

    pub async fn run_task(
        &self,
        spec: pir_durable::harness::task_record::TaskSpec,
    ) -> Result<TaskRunOutcome, TaskHostError> {
        spec.validate()?;
        let conversation = self
            .harness
            .create_conversation(ConversationOwnership::Ownerless, Context::background())
            .await?;
        let mut checkpoint = TaskCheckpoint::start(&spec);
        checkpoint.lane = self.config.lane.clone();
        checkpoint.lane_reason = self.config.lane_reason.clone();
        let id = self
            .harness
            .scheduler()
            .create_task(
                &self.definition,
                checkpoint.to_value(),
                TaskOptions {
                    conversation_id: Some(conversation.id()),
                    ownership: TaskOwnership::Conversation,
                    ..TaskOptions::default()
                },
            )
            .await?;
        self.harness.resume()?;
        let record = self.harness.scheduler().wait_for_task(id).await?;
        let view = TaskRecordView::read(&record)
            .map_err(|error| TaskHostError::Engine(error.to_string()))?;
        Ok(TaskRunOutcome { id, record, view })
    }

    pub async fn resume_task(&self, id: TaskId) -> Result<TaskRunOutcome, TaskHostError> {
        self.harness.resume()?;
        let record = self.harness.scheduler().wait_for_task(id).await?;
        let view = TaskRecordView::read(&record)
            .map_err(|error| TaskHostError::Engine(error.to_string()))?;
        Ok(TaskRunOutcome { id, record, view })
    }

    pub fn scheduler(&self) -> &TaskScheduler {
        self.harness.scheduler()
    }

    pub fn phase_runner(&self) -> Arc<dyn PhaseRunner> {
        self.runner.clone()
    }

    pub async fn close(&self) -> Result<(), TaskHostError> {
        let harness = self.harness.close().await;
        // Phase hosts mark the runtime shared, so this is the one shutdown that
        // stops the JS actor and emits its `session_shutdown`.
        if let Some(runtime) = self.config.session.extensions.clone() {
            if let Err(error) = runtime.shutdown().await {
                crate::ext_diag!("[ext] task runtime shutdown failed: {error}");
            }
        }
        self.store_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        harness?;
        Ok(())
    }
}

pub async fn run_task(
    config: TaskHostConfig,
    spec: pir_durable::harness::task_record::TaskSpec,
) -> Result<TaskRunOutcome, TaskHostError> {
    let host = TaskHost::open(config).await?;
    let result = host.run_task(spec).await;
    let close = host.close().await;
    match (result, close) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
    }
}
