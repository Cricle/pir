use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pir::ai::providers::load_pi_environment;
use pir::coding_agent::cli::Cli;
use pir::coding_agent::resources::{DiscoveredResources, ResourceDiscoveryOptions};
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
    extension_paths: &[PathBuf],
    extension_config: pir::extensions::ExtensionConfig,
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
    // Task checks travel through CheckSpec; the mode builtin must not also arm
    // its verification floor from the process-wide handoff.
    std::env::remove_var("PIR_CHECK");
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
    // This consumes the runtime parked by run_mode's strict validation when
    // paths and config match, so extensions are evaluated once for the task.
    let (_, extension_files) = pir::plugins::partition_paths(extension_paths);
    let catalog = (!extension_files.is_empty())
        .then(|| pir::agent_session::ModelCatalog::from_registry(&environment.registry));
    let extensions = pir::agent_session::load_extension_runtime_with_catalog(
        extension_paths,
        extension_config,
        catalog.as_ref(),
    )
    .await;
    if let Some(runtime) = extensions.as_ref() {
        // Phase sessions run durable CheckSpecs, not the mode plugin's D1/D4
        // gate. Strip only the mode builtin; every other extension stays.
        let plan = pir::plugins::filter_disabled_builtins(
            &runtime.path_plan(),
            &std::collections::BTreeSet::from(["mode".to_owned()]),
        );
        runtime.set_path_plan(plan);
    }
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
    let disabled_builtins = settings_manager
        .disabled_builtins_with_flags(&pir::plugins::disabled_from_flags(cli.no_mcp));
    let builtin_tools = pir::coding_agent::tool_selection::builtin_plan_available_tools(
        &cli.extension,
        cli.no_extensions,
        &disabled_builtins,
    );
    let available_tools = pir::coding_agent::tool_selection::host_available_tools(
        &tools,
        builtin_tools,
        extensions.as_ref(),
    );
    let requested_tools = cli.tools_entries();
    let tool_selection =
        pir::coding_agent::tool_selection::resolve_tool_selection_with_availability(
            settings_manager.default_tools().as_deref(),
            &requested_tools,
            &cli.exclude_tools_entries(),
            cli.no_tools,
            cli.no_builtin_tools,
            &available_tools,
            &pir::config::settings::DEFAULT_TOOL_NAMES,
        )
        .map_err(anyhow::Error::msg)?;
    if !cli.no_tools
        && !requested_tools.is_empty()
        && tool_selection
            .as_ref()
            .is_none_or(|selection| selection.enabled.is_empty())
    {
        return Err(anyhow::anyhow!(
            "no tools matched --tools {}; plugin tools require extensions and builtins must be compiled in",
            requested_tools.join(",")
        ));
    }
    let agent_dir = pir::coding_agent::context::agent_dir();
    let project_trusted = pir::extensions::project_trust::resolve_project_trust(&cwd, &agent_dir);
    let resources = DiscoveredResources::discover(&ResourceDiscoveryOptions {
        cwd: &cwd,
        agent_dir: &agent_dir,
        project_trusted,
        cli_skill_paths: &cli.skill,
        cli_prompt_paths: &cli.prompt_template,
        no_skills: cli.no_skills,
        no_prompt_templates: cli.no_prompt_templates,
    });
    for diagnostic in &resources.diagnostics {
        eprintln!("{diagnostic}");
    }
    let system_prompt = cli.system_prompt.clone().map(|mut prompt| {
        for appendix in &cli.append_system_prompt {
            if !appendix.is_empty() {
                if !prompt.is_empty() {
                    prompt.push_str("\n\n");
                }
                prompt.push_str(appendix);
            }
        }
        prompt
    });
    let append_system_prompt = if cli.system_prompt.is_some() {
        Vec::new()
    } else {
        cli.append_system_prompt.clone()
    };
    #[cfg(feature = "subagent")]
    let (lane, lane_reason) = if task_id.is_none() {
        let phases = phases
            .iter()
            .map(|value| {
                let (name, instruction) = value.split_once('=').unwrap_or(("execute", value));
                TaskPhase::new(name, instruction)
            })
            .collect::<Vec<_>>();
        pir::coding_agent::task::advisory_lane(objective.as_deref().unwrap_or_default(), &phases)
            .map_or((None, None), |(lane, reason)| (Some(lane), Some(reason)))
    } else {
        (None, None)
    };
    #[cfg(not(feature = "subagent"))]
    let (lane, lane_reason): (Option<String>, Option<String>) = (None, None);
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
        system_prompt,
        append_system_prompt,
        cwd: Some(cwd.clone()),
        agent_dir: Some(agent_dir),
        extensions,
        tool_selection,
        transcript: Some(transcript),
        skills: resources.skills,
        prompt_templates: resources.prompt_templates,
    };
    let host = pir::coding_agent::task::TaskHost::open_with_store_lock(
        TaskHostConfig {
            store,
            session,
            lane,
            lane_reason,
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
                "lane": outcome.view.lane,
            })
        );
    } else {
        println!(
            "task {} settled: status={:?} lane={} remaining_turns={} remaining_tokens={}",
            outcome.id,
            outcome.view.status,
            outcome.view.lane.as_deref().unwrap_or("none"),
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
