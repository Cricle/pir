//! Production host for the durable `pir.task` record.
//!
//! The durable crate deliberately knows nothing about the engine. This module is
//! the engine-side adapter: it supplies a [`PhaseRunner`] and owns the small
//! Harness lifecycle needed to create, resume, and settle one task.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use crate::agent::tool_execution::ToolRegistry;
use crate::agent_session::{AgentSession, AgentSessionConfig};
use crate::ai::provider::ProviderRegistry;
use crate::ai::types::{Model, StopReason, ThinkingLevel};
use crate::coding_agent::tool_selection::ToolSelection;
use crate::compaction::CompactionConfig;
use crate::config::settings::PerformanceSettings;
use crate::extensions::ExtensionHandle;
use crate::session_manager::SessionManager;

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
    pub cwd: Option<PathBuf>,
    pub agent_dir: Option<PathBuf>,
    pub extensions: Option<ExtensionHandle>,
    pub tool_selection: Option<ToolSelection>,
    pub transcript: Option<SessionTranscript>,
    pub objective: Option<String>,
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
        budget: &'a TaskBudget,
        checks: &'a [CheckSpec],
        _context: Context,
    ) -> PhaseRunFuture<'a> {
        let phase = phase.clone();
        let budget = *budget;
        let checks = checks.to_vec();
        let session = Arc::clone(&self.session);
        let pause = self.pause.clone();
        Box::pin(async move {
            let mut performance = session.performance.clone();
            performance.max_total_tokens = (budget.max_tokens > 0).then_some(budget.max_tokens);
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
            let agent = AgentSession::new_arc(AgentSessionConfig {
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
            });
            let prompt = format!(
                "Objective: {}\n\nPhase `{}`:\n{}",
                session.objective.as_deref().unwrap_or("durable task"),
                phase.name,
                phase.instruction
            );
            let message = agent
                .prompt(&prompt, Arc::new(|_| {}))
                .await
                .map_err(|error| error.to_string())?;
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
            if matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
                let note = message
                    .error_message
                    .clone()
                    .unwrap_or_else(|| format!("agent stopped with {}", message.stop_reason));
                return Ok(PhaseOutcome::failed(turns, tokens, note));
            }
            let mut outcome = PhaseOutcome::ran(turns, tokens);
            for check in &checks {
                if let Err(note) = run_check(check) {
                    outcome.status = pir_durable::harness::task_record::PhaseStatus::CheckFailed;
                    outcome.note = Some(note);
                    break;
                }
            }
            if let Some(until) = pause.as_ref().and_then(|callback| callback(&phase, spend)) {
                outcome = outcome.then_pause_until(until);
            }
            Ok(outcome)
        })
    }
}

fn run_check(check: &CheckSpec) -> Result<(), String> {
    let cwd = Path::new(&check.cwd);
    let output = if cfg!(windows) {
        Command::new("cmd")
            .args(["/C", check.command.as_str()])
            .current_dir(cwd)
            .output()
    } else {
        Command::new("sh")
            .args(["-c", check.command.as_str()])
            .current_dir(cwd)
            .output()
    }
    .map_err(|error| format!("check {:?} could not start: {error}", check.command))?;
    if output.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    let detail = if detail.trim().is_empty() {
        String::from_utf8_lossy(&output.stdout).into_owned()
    } else {
        detail.into_owned()
    };
    Err(format!(
        "check {:?} exited {:?}: {}",
        check.command,
        output.status.code(),
        detail.trim()
    ))
}

/// Owns a durable Harness and the runner installed in its catalogue.
pub struct TaskHost {
    harness: Harness,
    definition: Arc<dyn pir_durable::harness::task::ErasedTask>,
    config: TaskHostConfig,
    runner: Arc<EnginePhaseRunner>,
}

impl TaskHost {
    pub async fn open(config: TaskHostConfig) -> Result<Self, TaskHostError> {
        tokio::fs::create_dir_all(&config.store)
            .await
            .map_err(|error| {
                TaskHostError::Engine(format!(
                    "create task store {}: {error}",
                    config.store.display()
                ))
            })?;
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
        self.harness.close().await?;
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
