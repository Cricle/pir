use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pir::ai::providers::load_pi_environment;
use pir::coding_agent::cli::Cli;
use pir::coding_agent::task::{TaskHostConfig, TaskSessionSpec, TaskStoreLock};
use pir::coding_agent::tools::register_core_tools;
use pir::config::settings::{PerformanceProfile, SettingsManager};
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
    settings_manager: &SettingsManager,
) -> pir::Result<()> {
    if task_id.is_some() && objective.is_some() {
        return Err(anyhow::anyhow!(
            "an objective cannot be supplied when resuming with --task-id"
        ));
    }
    if task_id.is_some() && !cli.check.is_empty() {
        return Err(anyhow::anyhow!(
            "--check cannot be combined with --task-id; the task checkpoint owns its checks"
        ));
    }
    let cwd = std::env::current_dir()?;
    let store = task_store
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&config.session_dir).join("tasks"));
    let store_lock = TaskStoreLock::acquire(&store).map_err(anyhow::Error::msg)?;
    let transcript_pointer = store.join(".task-session-path");
    let store_root = fs::canonicalize(&store)?;
    let pointed_path = if transcript_pointer.is_file() {
        let raw = fs::read_to_string(&transcript_pointer)?;
        let candidate = PathBuf::from(raw.trim());
        let canonical = fs::canonicalize(&candidate)
            .map_err(|error| anyhow::anyhow!("cannot resolve task transcript pointer: {error}"))?;
        if !canonical.starts_with(&store_root) {
            return Err(anyhow::anyhow!(
                "task transcript pointer escapes the task store"
            ));
        }
        Some(canonical)
    } else {
        None
    };
    let mut resumed_session = if task_id.is_some() {
        let pointed_path = pointed_path.ok_or_else(|| {
            anyhow::anyhow!("task transcript pointer is missing or its file no longer exists")
        })?;
        let mut manager = SessionManager::open(pointed_path)?;
        manager.ensure_exclusive_writer()?;
        Some(manager)
    } else {
        None
    };
    let recorded = resumed_session
        .as_ref()
        .map(pir::session_manager::recorded_settings::recorded_session_settings);
    let environment = load_pi_environment(Some(&cwd))?;
    let mut model_overrides = pir::coding_agent::overrides::CliModelOverrides {
        provider: cli.provider.clone(),
        model: cli.model.clone(),
        thinking: cli.thinking_level(),
        api_key: cli.api_key.clone(),
        model_patterns: cli.models_patterns(),
        is_continuing: task_id.is_some(),
    };
    if task_id.is_some() && model_overrides.provider.is_none() && model_overrides.model.is_none() {
        if let Some((provider, model)) = recorded
            .as_ref()
            .and_then(|settings| settings.model.clone())
        {
            model_overrides.provider = Some(provider);
            model_overrides.model = Some(model);
        }
    }
    if model_overrides.thinking.is_none() {
        model_overrides.thinking = recorded.as_ref().and_then(|settings| settings.thinking);
    }
    let selection = pir::coding_agent::overrides::resolve_model(
        &model_overrides,
        &environment.models,
        &environment.api_keys,
        &environment.settings,
    )?;
    let model = selection.model;
    let api_key = selection.api_key;
    let mut tools = pir::agent::tool_execution::ToolRegistry::new();
    register_core_tools(&mut tools);
    let mut performance = settings_manager.performance();
    if let Some(profile) = cli.perf_profile.as_deref() {
        performance.profile = match profile {
            "balanced" => Some(PerformanceProfile::Balanced),
            "efficient" => Some(PerformanceProfile::Efficient),
            _ => performance.profile,
        };
    }
    let available_tools = tools
        .names()
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let tool_selection = pir::coding_agent::tool_selection::resolve_tool_selection(
        settings_manager.default_tools().as_deref(),
        &cli.tools_entries(),
        &cli.exclude_tools_entries(),
        cli.no_tools,
        cli.no_builtin_tools,
        &available_tools,
        &pir::config::settings::DEFAULT_TOOL_NAMES,
    )
    .map_err(anyhow::Error::msg)?;
    let mut session_manager = match resumed_session.take() {
        Some(manager) => manager,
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
    session_manager.ensure_exclusive_writer()?;
    write_atomic_text(&transcript_pointer, &session_path.to_string_lossy())?;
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
        thinking: selection.thinking,
        tools,
        compaction: Some(Default::default()),
        performance,
        default_max_turns: config.max_turns,
        system_prompt: cli.system_prompt.clone(),
        cwd: Some(cwd.clone()),
        agent_dir: Some(pir::coding_agent::context::agent_dir()),
        extensions: None,
        tool_selection,
        transcript: Some(transcript),
    };
    let host = pir::coding_agent::task::TaskHost::open_with_store_lock(
        TaskHostConfig {
            store,
            session,
            lane: None,
            lane_reason: None,
            now: None,
            timers: None,
            pause: None,
        },
        store_lock,
    )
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
    let remaining_turns = (outcome.view.initial_budget.max_turns != u64::MAX)
        .then_some(outcome.view.budget.max_turns);
    let remaining_tokens =
        (outcome.view.initial_budget.max_tokens > 0).then_some(outcome.view.budget.max_tokens);
    if json {
        println!(
            "{}",
            serde_json::json!({
                "taskId": outcome.id.to_string(),
                "status": outcome.view.status.as_str(),
                "remainingTurns": remaining_turns,
                "remainingTokens": remaining_tokens,
            })
        );
    } else {
        println!(
            "task {} settled: status={:?} remaining_turns={} remaining_tokens={}",
            outcome.id,
            outcome.view.status,
            remaining_turns.map_or_else(|| "unlimited".to_owned(), |value| value.to_string()),
            remaining_tokens.map_or_else(|| "unlimited".to_owned(), |value| value.to_string())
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

fn write_atomic_text(path: &Path, value: &str) -> pir::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("task-session-path"),
        std::process::id()
    ));
    fs::write(&temp, value.as_bytes())?;
    fs::rename(temp, path)?;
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
