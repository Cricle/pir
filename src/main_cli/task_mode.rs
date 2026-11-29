use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pir::ai::providers::load_pi_environment;
use pir::ai::providers::resolution::DEFAULT_THINKING_LEVEL;
use pir::coding_agent::cli::Cli;
use pir::coding_agent::task::{TaskHostConfig, TaskSessionSpec};
use pir::coding_agent::tools::register_core_tools;
use pir::config::settings::PerformanceSettings;
use pir::config::Config;
use pir::durable::harness::task_record::{CheckSpec, TaskBudget, TaskPhase, TaskSpec};
use pir::durable::TaskId as DurableTaskId;
use pir::session_manager::SessionManager;

#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    objective: Option<String>,
    phases: Vec<String>,
    budget_turns: Option<u64>,
    budget_tokens: Option<u64>,
    task_id: Option<String>,
    task_store: Option<String>,
    json: bool,
    cli: &Cli,
    config: &Config,
) -> pir::Result<()> {
    let cwd = std::env::current_dir()?;
    let environment = load_pi_environment(Some(&cwd))?;
    let model = environment
        .settings
        .default_provider
        .as_ref()
        .zip(environment.settings.default_model.as_ref())
        .and_then(|(provider, id)| environment.registry.get_model(provider, id))
        .or_else(|| environment.models.first().cloned())
        .ok_or_else(|| anyhow::anyhow!("no model available; configure a provider first"))?;
    let api_key = environment.api_keys.get(&model.provider).cloned();
    let mut tools = pir::agent::tool_execution::ToolRegistry::new();
    register_core_tools(&mut tools);
    let store = task_store
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&config.session_dir).join("tasks"));
    let transcript_pointer = store.join(".task-session-path");
    let pointed_path = fs::read_to_string(&transcript_pointer)
        .ok()
        .map(|value| PathBuf::from(value.trim()))
        .filter(|path| path.exists());
    let mut session_manager = match pointed_path {
        Some(path) => SessionManager::open(path)?,
        None => SessionManager::create(&cwd.to_string_lossy(), &store)?,
    };
    if task_id.is_none() {
        session_manager.append_custom_entry(
            "task_host",
            Some(serde_json::json!({
                "objective": objective.as_deref().unwrap_or_default()
            })),
        )?;
    }
    let session_path = session_manager
        .session_file()
        .map(PathBuf::from)
        .unwrap_or_else(|| store.join("task-session.jsonl"));
    fs::write(
        &transcript_pointer,
        session_path.to_string_lossy().as_bytes(),
    )?;
    drop(session_manager);
    let transcript = pir::coding_agent::task::SessionTranscript {
        path: session_path.clone(),
        dir: store.clone(),
    };
    let checks = cli
        .check
        .iter()
        .map(|command| CheckSpec::new(command, cwd.to_string_lossy()))
        .collect::<Vec<_>>();
    if !checks.is_empty() {
        write_planned_checks_sidecar(&session_path, &checks)?;
    }
    let session = TaskSessionSpec {
        provider_registry: Arc::new(environment.registry),
        model,
        api_key,
        thinking: cli.thinking_level().unwrap_or(DEFAULT_THINKING_LEVEL),
        tools,
        compaction: Some(Default::default()),
        performance: PerformanceSettings::default(),
        default_max_turns: config.max_turns,
        system_prompt: cli.system_prompt.clone(),
        cwd: Some(cwd.clone()),
        agent_dir: None,
        extensions: None,
        tool_selection: None,
        transcript: Some(transcript),
        objective: objective.clone(),
    };
    let host = pir::coding_agent::task::TaskHost::open(TaskHostConfig {
        store,
        session,
        lane: None,
        lane_reason: None,
        now: None,
        timers: None,
        pause: None,
    })
    .await
    .map_err(anyhow::Error::msg)?;
    let outcome_result: pir::Result<_> = async {
        if let Some(raw) = task_id {
            let value = raw
                .parse::<i64>()
                .map_err(|_| anyhow::anyhow!("invalid --task-id: {raw}"))?;
            host.resume_task(DurableTaskId::from_raw(value))
                .await
                .map_err(anyhow::Error::msg)
        } else {
            let objective =
                objective.ok_or_else(|| anyhow::anyhow!("task objective is required"))?;
            let phases = if phases.is_empty() {
                vec![TaskPhase::new("execute", objective.clone())]
            } else {
                phases
                    .into_iter()
                    .map(|value| {
                        let (name, instruction) = value
                            .split_once('=')
                            .ok_or_else(|| anyhow::anyhow!("--phase must be NAME=INSTRUCTION"))?;
                        if name.trim().is_empty() || instruction.trim().is_empty() {
                            return Err(anyhow::anyhow!(
                                "--phase must have non-empty name and instruction"
                            ));
                        }
                        Ok(TaskPhase::new(name, instruction))
                    })
                    .collect::<pir::Result<Vec<_>>>()?
            };
            let spec = TaskSpec::new(objective, phases)
                .with_budget(TaskBudget {
                    max_turns: budget_turns.unwrap_or(u64::MAX),
                    max_tokens: budget_tokens.unwrap_or(0),
                })
                .with_checks(checks);
            host.run_task(spec).await.map_err(anyhow::Error::msg)
        }
    }
    .await;
    let close_result = host.close().await.map_err(anyhow::Error::msg);
    let outcome = match (outcome_result, close_result) {
        (Ok(outcome), Ok(())) => outcome,
        (Err(error), _) => return Err(error),
        (Ok(_), Err(error)) => return Err(error),
    };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "taskId": outcome.id.to_string(),
                "status": outcome.view.status.as_str(),
                "remainingTurns": outcome.view.budget.max_turns,
                "remainingTokens": outcome.view.budget.max_tokens,
            })
        );
    } else {
        println!(
            "task {} settled: status={:?} remaining_turns={} remaining_tokens={}",
            outcome.id,
            outcome.view.status,
            outcome.view.budget.max_turns,
            outcome.view.budget.max_tokens
        );
    }
    if !matches!(
        outcome.view.status,
        pir::durable::harness::task_record::TaskStatus::Verified
    ) {
        return Err(anyhow::anyhow!("task {} did not verify", outcome.id));
    }
    Ok(())
}

fn write_planned_checks_sidecar(session_path: &Path, checks: &[CheckSpec]) -> pir::Result<()> {
    let path = PathBuf::from(format!("{}.checks.json", session_path.display()));
    let value = serde_json::json!({
        "version": 1,
        "checks": checks.iter().map(|check| &check.command).collect::<Vec<_>>(),
        "source": "planned_task",
    });
    let bytes = serde_json::to_vec(&value)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("checks.json"),
        std::process::id()
    ));
    fs::write(&temp, bytes)?;
    fs::rename(temp, path)?;
    Ok(())
}
