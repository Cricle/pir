use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pir::ai::providers::load_pi_environment;
use pir::coding_agent::cli::Cli;
use pir::coding_agent::resources::{DiscoveredResources, ResourceDiscoveryOptions};
use pir::coding_agent::task::{TaskHostConfig, TaskHostError, TaskSessionSpec, TaskStoreLock};
use pir::coding_agent::tools::register_core_tools;
use pir::config::settings::{PerformanceProfile, SettingsManager};
use pir::config::Config;
use pir::durable::harness::task_record::{CheckSpec, TaskBudget, TaskPhase, TaskSpec};
use pir::durable::TaskId as DurableTaskId;
use pir::session_manager::{FileEntry, SessionManager};

/// The store-wide transcript pointer. Kept (and still written) because
/// `session_manager::retention` uses it to exclude a task transcript from the
/// session-pruning budget; it is NOT trustworthy as a per-task resume source.
const LEGACY_TRANSCRIPT_POINTER: &str = ".task-session-path";

/// The custom transcript entry recording the owning durable task.
const TASK_HOST_ENTRY: &str = "task_host";

#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    objective: Option<String>,
    phases: Vec<String>,
    budget_turns: Option<u64>,
    budget_tokens: Option<u64>,
    task_id: Option<String>,
    retry: bool,
    task_store: Option<String>,
    json: bool,
    extension_paths: &[PathBuf],
    extension_config: pir::extensions::ExtensionConfig,
    cli: &Cli,
    config: &Config,
    settings_manager: &SettingsManager,
) -> pir::Result<()> {
    if retry && task_id.is_none() {
        return Err(anyhow::anyhow!(
            "--retry clears a parked task's restart count; it needs --task-id"
        ));
    }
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
    // A durable task owns its transcript: it creates one per store, or resumes
    // the one its `--task-id` pointer names. The session-selection flags are
    // read by the print/TUI hosts, never by this one, so passing one used to be
    // accepted and silently dropped — `pir task --session abc` reported nothing
    // and ran against a brand-new transcript.
    //
    // `--no-session` belongs here too, despite looking harmless: its contract
    // is "nothing is persisted", while a task ALWAYS writes a transcript (the
    // phases, their prompts and the checkpoint's evidence live there). Measured:
    // `pir task --no-session` still created `<store>/<timestamp>.jsonl` and the
    // `.task-session-path.<id>` pointer, so accepting the flag promised a
    // no-write run it cannot deliver.
    let ignored_session_flags: Vec<&str> = [
        ("--continue", cli.continue_session),
        ("--resume", cli.resume),
        ("--session", cli.session.is_some()),
        ("--session-id", cli.session_id.is_some()),
        ("--fork", cli.fork.is_some()),
        ("--no-session", cli.no_session),
    ]
    .into_iter()
    .filter_map(|(flag, given)| given.then_some(flag))
    .collect();
    if !ignored_session_flags.is_empty() {
        return Err(anyhow::anyhow!(
            "{} cannot be used with `pir task`; a durable task owns its transcript — \
             use --task-id to resume a task, or --task-store to choose where it lives",
            ignored_session_flags.join(", ")
        ));
    }
    let cwd = std::env::current_dir()?;
    // Phase syntax is validated BEFORE any session, pointer, or store side
    // effect (and before model resolution), and the SAME parsed phases feed
    // both the advisory lane and the execution spec. The previous code parsed
    // twice with different rules: the lane accepted a bare `--phase VALUE` as
    // an `execute` phase while the execution path rejected it.
    let declared_phases = parse_phase_specs(&phases)?;
    if budget_turns == Some(0) {
        return Err(anyhow::anyhow!("a task turn budget must be positive"));
    }
    let resume_id = task_id
        .as_deref()
        .map(|raw| {
            let value = raw
                .parse::<i64>()
                .map_err(|_| anyhow::anyhow!("invalid --task-id: {raw}"))?;
            Ok::<DurableTaskId, anyhow::Error>(DurableTaskId::from_raw(value))
        })
        .transpose()?;
    let store = resolve_task_store(task_store.as_deref(), &config.session_dir, &cwd);
    // Validate the spec BEFORE the store directory exists. `TaskHost::run_task`
    // also validates, but by then `TaskStoreLock::acquire` has already created
    // the directory, so a rejected spec (65 checks, an empty check command, a
    // duplicate phase name) still left an empty store behind. `run_task` keeps
    // its own check for library callers that build a spec directly.
    let pending_spec = match resume_id {
        // A resume validates the record it reads back, not a new spec.
        Some(_) => None,
        None => {
            let objective = objective
                .clone()
                .ok_or_else(|| anyhow::anyhow!("task objective is required"))?;
            let phases = if declared_phases.is_empty() {
                vec![TaskPhase::new("execute", objective.clone())]
            } else {
                declared_phases.clone()
            };
            Some(
                TaskSpec::new(objective, phases)
                    .with_budget(TaskBudget {
                        max_turns: budget_turns.unwrap_or(u64::MAX),
                        max_tokens: budget_tokens.unwrap_or(0),
                    })
                    .with_checks(
                        cli.check
                            .iter()
                            .map(|command| CheckSpec::new(command, cwd.to_string_lossy()))
                            .collect(),
                    ),
            )
        }
    };
    if let Some(spec) = pending_spec.as_ref() {
        spec.validate()
            .map_err(|error| anyhow::anyhow!("invalid task specification: {error}"))?;
    }
    let store_lock = TaskStoreLock::acquire(&store).map_err(|error| match error {
        TaskHostError::StoreInUse(lock) => anyhow::anyhow!(
            "task store `{}` is already in use: lock `{}` is held by another live task run",
            store.display(),
            lock.display()
        ),
        other => anyhow::Error::msg(other),
    })?;
    let store_root = normalize_store_path(&fs::canonicalize(&store)?);
    // A fresh task must never be blocked by a stale pointer. The previous code
    // canonicalized the pointer unconditionally, so a leftover pointer to a
    // deleted transcript aborted a brand-new task.
    let mut resumed_session = match resume_id {
        Some(id) => {
            let resume = resolve_resume_transcript(&store, &store_root, id)?;
            let manager = SessionManager::open(&resume.path)?;
            verify_transcript_task_association(
                &manager,
                id,
                &resume.path,
                resume.from_per_task_pointer,
            )?;
            let mut manager = manager;
            manager.ensure_exclusive_writer()?;
            Some(manager)
        }
        None => None,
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
        is_continuing: resume_id.is_some(),
    };
    if resume_id.is_some() && model_overrides.provider.is_none() && model_overrides.model.is_none()
    {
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
            &std::collections::BTreeSet::from([
                "mode".to_owned(),
                "foreman".to_owned(),
                "plan".to_owned(),
            ]),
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
    // Tool availability must describe the FINAL runtime, which no longer
    // contains `builtin:mode` (stripped above). `mode` registers
    // `submit_plan`; leaving it in the available set made
    // `--tools submit_plan` resolve to a phantom tool the task session never
    // has. The disabled set therefore includes `mode` on both branches.
    let mut task_disabled_builtins = settings_manager
        .disabled_builtins_with_flags(&pir::plugins::disabled_from_flags(cli.no_mcp));
    // The mode host and both mode plugins: `plan` registers `submit_plan`, so
    // leaving any of them in the available set reintroduces the phantom tool.
    task_disabled_builtins.insert("mode".to_owned());
    task_disabled_builtins.insert("foreman".to_owned());
    task_disabled_builtins.insert("plan".to_owned());
    let builtin_tools = match extensions.as_ref() {
        // The stripped runtime plan is the exact plan the phase sessions'
        // plugin hosts will instantiate.
        Some(runtime) => {
            pir::coding_agent::tool_selection::extension_plan_available_tools(&runtime.path_plan())
        }
        None => pir::coding_agent::tool_selection::builtin_plan_available_tools(
            &cli.extension,
            cli.no_extensions,
            &task_disabled_builtins,
        ),
    };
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
    let (lane, lane_reason) = if resume_id.is_none() {
        pir::coding_agent::task::advisory_lane(
            objective.as_deref().unwrap_or_default(),
            &declared_phases,
        )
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
    if resume_id.is_none() {
        // A task transcript must exist on disk before the first phase opens it:
        // `SessionManager::create` only reserves a path, and a custom entry is
        // not a conversation entry, so nothing is written yet. The phase's own
        // `open_with` would then take the "new file" branch and collide with
        // the reserved path. Persisting the objective as the transcript's
        // opening user message both fixes that and gives every task a truthful
        // starting record.
        let objective = objective.as_deref().unwrap_or_default();
        session_manager.append_message(objective_message(objective))?;
        session_manager.append_custom_entry(
            TASK_HOST_ENTRY,
            Some(serde_json::json!({ "objective": objective })),
        )?;
    }
    let session_path = session_manager
        .session_file()
        .map(PathBuf::from)
        .unwrap_or_else(|| store.join("task-session.jsonl"));
    session_manager.ensure_exclusive_writer()?;
    write_pointer(&store.join(LEGACY_TRANSCRIPT_POINTER), &session_path)?;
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
            store: store.clone(),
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
        if let Some(id) = resume_id {
            if retry {
                // Clearing the restart count is what makes the task
                // dispatchable again; without it `resume_task` can only report
                // the park it is stuck behind.
                host.retry_task(id).await.map_err(anyhow::Error::msg)?;
            }
            host.resume_task(id).await.map_err(anyhow::Error::msg)
        } else {
            // Validated above, before the store existed.
            let spec =
                pending_spec.ok_or_else(|| anyhow::anyhow!("task specification is missing"))?;
            host.run_task(spec).await.map_err(anyhow::Error::msg)
        }
    }
    .await;
    // A task the restart limit parked returns non-terminal on purpose (it
    // would otherwise hang the wait), so capture WHY before `close` consumes
    // the host: "did not verify" alone would leave the user with no action.
    let parked = outcome_result.as_ref().ok().and_then(|outcome| {
        host.scheduler()
            .blocked_reason(&outcome.record)
            .map(|reason| (outcome.id, reason))
    });
    // `--retry` only clears a restart count, which exists on a LIVE task. On a
    // settled one it is a silent no-op (`retry_task` returns Ok and
    // `stage_task` refuses to touch a terminal record), so the user would see
    // the same verdict again with no hint that nothing was retried.
    let retry_ignored = retry
        && outcome_result
            .as_ref()
            .ok()
            .is_some_and(|outcome| outcome.record.state.is_terminal());
    // A settled record carries an OUTCOME, not a live checkpoint: resuming a
    // `Terminal/Aborted` task re-reads the checkpoint it stopped with, whose
    // own `status` still says `running`. Printing that as "settled:
    // status=Running" claims a task is in flight when it can never advance, so
    // the terminal verdict is what the summary must show.
    let terminal = outcome_result.as_ref().ok().and_then(|outcome| {
        use pir::durable::types::{TaskOutcome, TaskState};
        match &outcome.record.state {
            TaskState::Terminal {
                outcome: TaskOutcome::Aborted { reason, .. },
            } => Some(("aborted", reason.clone())),
            TaskState::Terminal {
                outcome: TaskOutcome::Orphaned { reason },
            } => Some(("orphaned", Some(reason.clone()))),
            TaskState::Terminal {
                outcome: TaskOutcome::Faulted { error },
            } => Some(("faulted", Some(error.message.clone()))),
            TaskState::Terminal {
                outcome: TaskOutcome::Failed { error, .. },
            } => Some(("failed", Some(error.message.clone()))),
            _ => None,
        }
    });
    let close_result = host.close().await.map_err(anyhow::Error::msg);
    let outcome = match (outcome_result, close_result) {
        (Ok(outcome), Ok(())) => outcome,
        (Err(error), _) => return Err(error),
        (Ok(_), Err(error)) => return Err(error),
    };
    if resume_id.is_none() {
        // The task id only exists now, so the per-task association is written
        // here: the transcript records its owning task and a per-task pointer
        // names the transcript. A later `--task-id` resume reads the per-task
        // pointer instead of the store-wide legacy one.
        record_task_association(&session_path, &store, &outcome.view.objective, outcome.id);
    }
    let remaining_turns = (outcome.view.initial_budget.max_turns != u64::MAX)
        .then_some(outcome.view.budget.max_turns);
    let remaining_tokens =
        (outcome.view.initial_budget.max_tokens > 0).then_some(outcome.view.budget.max_tokens);
    // A terminal record's own verdict wins over the checkpoint status it
    // stopped with (see `terminal` above).
    let settled_status = terminal
        .as_ref()
        .map(|(label, _)| (*label).to_owned())
        .unwrap_or_else(|| outcome.view.status.as_str().to_owned());
    if retry_ignored {
        // Diagnostics go to stderr so `--json`'s stdout stays one object.
        eprintln!(
            "task {}: --retry had no effect; the task already settled as `{settled_status}` \
             and a terminal task keeps its outcome",
            outcome.id
        );
    }
    if json {
        println!(
            "{}",
            serde_json::json!({
                "taskId": outcome.id.to_string(),
                "status": settled_status,
                "remainingTurns": remaining_turns,
                "remainingTokens": remaining_tokens,
                "lane": outcome.view.lane,
            })
        );
    } else {
        println!(
            "task {} settled: status={} lane={} remaining_turns={} remaining_tokens={}",
            outcome.id,
            settled_status,
            outcome.view.lane.as_deref().unwrap_or("none"),
            remaining_turns.map_or_else(|| "unlimited".to_owned(), |value| value.to_string()),
            remaining_tokens.map_or_else(|| "unlimited".to_owned(), |value| value.to_string())
        );
    }
    if let Some((label, reason)) = &terminal {
        return Err(anyhow::anyhow!(
            "task {} is {}: {}{}",
            outcome.id,
            label,
            reason
                .as_deref()
                .unwrap_or("the record holds a terminal outcome"),
            if resume_id.is_some() {
                "; a terminal task cannot be resumed"
            } else {
                ""
            }
        ));
    }
    if !matches!(
        outcome.view.status,
        pir::durable::harness::task_record::TaskStatus::Verified
    ) {
        if let Some((id, reason)) = parked {
            // "blocked" without the way out leaves the user with the same
            // record and no action; the restart limit is the only reason a
            // `--retry` can clear.
            return Err(anyhow::anyhow!(
                "task {id} did not verify: it is blocked ({}) and will not advance \
                 until it is retried{}",
                reason.as_str(),
                if reason == pir::durable::harness::scheduler::BlockedReason::RestartLimit {
                    format!(" (`--task-id {id} --retry` clears the restart count)")
                } else {
                    String::new()
                }
            ));
        }
        return Err(anyhow::anyhow!("task {} did not verify", outcome.id));
    }
    Ok(())
}

/// Parse `--phase NAME=INSTRUCTION` entries with the ONE rule both the
/// advisory lane and the execution path use. Empty input is the caller's
/// "default execute phase" signal, not an error.
fn parse_phase_specs(phases: &[String]) -> pir::Result<Vec<TaskPhase>> {
    if phases.len() > pir::durable::harness::task_record::TASK_RECORD_MAX_PHASES {
        return Err(anyhow::anyhow!(
            "a task declares {} phases; the limit is {}",
            phases.len(),
            pir::durable::harness::task_record::TASK_RECORD_MAX_PHASES
        ));
    }
    let mut names = std::collections::BTreeSet::new();
    phases
        .iter()
        .map(|value| {
            let (name, instruction) = value
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("--phase must be NAME=INSTRUCTION"))?;
            let name = name.trim();
            if name.is_empty() || instruction.trim().is_empty() {
                return Err(anyhow::anyhow!(
                    "--phase must have non-empty name and instruction"
                ));
            }
            if !names.insert(name.to_owned()) {
                return Err(anyhow::anyhow!("a task repeats phase name {name:?}"));
            }
            Ok(TaskPhase::new(name, instruction))
        })
        .collect()
}

/// `--task-store` through the upstream `resolvePath` rules (`~` expansion,
/// `file://` conversion, relative paths against the process cwd), then made
/// absolute so a later cwd change cannot reinterpret the store.
fn resolve_task_store(task_store: Option<&str>, session_dir: &str, cwd: &Path) -> PathBuf {
    match task_store {
        Some(value) => pir::coding_agent::cli::resolve_cli_path(value, cwd),
        None => PathBuf::from(session_dir).join("tasks"),
    }
}

/// `canonicalize` on Windows yields `\\?\C:\...`; strip it so a hand-built
/// path and a canonical one compare equal.
fn normalize_store_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn per_task_pointer(store: &Path, id: DurableTaskId) -> PathBuf {
    store.join(format!(".task-session-path.{}", id.as_i64()))
}

/// Resolve the transcript a `--task-id` resume may open.
///
/// The per-task pointer is authoritative. The legacy store-wide pointer is
/// only a fallback whose target is then verified against the task id the
/// transcript itself records ([`verify_transcript_task_association`]), so a
/// second task in the same store cannot silently resume another task's
/// transcript.
fn resolve_resume_transcript(
    store: &Path,
    store_root: &Path,
    id: DurableTaskId,
) -> pir::Result<ResumeTranscript> {
    let per_task = per_task_pointer(store, id);
    let legacy = store.join(LEGACY_TRANSCRIPT_POINTER);
    let (pointer, exact) = if per_task.is_file() {
        (per_task, true)
    } else if legacy.is_file() {
        (legacy, false)
    } else {
        return Err(anyhow::anyhow!(
            "task {} has no transcript in store {}: neither {} nor {} exists",
            id,
            store.display(),
            per_task.display(),
            legacy.display()
        ));
    };
    let raw = fs::read_to_string(&pointer)?;
    let value = raw.trim();
    if value.is_empty() {
        return Err(anyhow::anyhow!(
            "task transcript pointer {} is empty",
            pointer.display()
        ));
    }
    let candidate = PathBuf::from(value);
    let target = if candidate.is_absolute() {
        candidate
    } else {
        pointer
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(candidate)
    };
    let canonical = fs::canonicalize(&target).map_err(|error| {
        anyhow::anyhow!(
            "cannot resolve task transcript pointer {} -> {}: {error}",
            pointer.display(),
            target.display()
        )
    })?;
    let canonical = normalize_store_path(&canonical);
    if !canonical.starts_with(store_root) {
        return Err(anyhow::anyhow!(
            "task transcript pointer {} escapes the task store {}",
            pointer.display(),
            store_root.display()
        ));
    }
    Ok(ResumeTranscript {
        path: canonical,
        from_per_task_pointer: exact,
    })
}

/// A transcript a `--task-id` resume may open, plus which pointer named it.
///
/// `from_per_task_pointer` is not decoration: `verify_transcript_task_association`
/// has to explain a mismatch, and a per-task pointer that names another task
/// means the store was tampered with, while the store-wide legacy pointer
/// naming another task only means it belongs to whichever task wrote it last.
struct ResumeTranscript {
    path: PathBuf,
    from_per_task_pointer: bool,
}

/// The transcript's opening user turn (the task objective).
///
/// The timestamp is the real wall clock: the first version used `1`, which put
/// every task objective at 1970-01-01 in exports and in any timestamp-sorted
/// view — a fabricated time, not merely an imprecise one. Nothing needs the
/// objective to sort first: it is the first entry in the file.
fn objective_message(objective: &str) -> pir::ai::types::Message {
    pir::ai::types::Message::User(pir::ai::types::UserMessage {
        role: pir::ai::types::UserRole::User,
        content: vec![pir::ai::types::ContentBlock::Text(
            pir::ai::types::TextContent {
                text: objective.to_owned(),
                text_signature: None,
            },
        )],
        tools_added: None,
        tools_removed: None,
        timestamp: pir::ai::types::util::now_ms(),
        sections: None,
    })
}

/// The task id a transcript records, if any. Transcripts written before the
/// per-task association existed carry a `task_host` entry with no `taskId`.
fn transcript_task_id(manager: &SessionManager) -> Option<i64> {
    manager
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::Custom(custom) if custom.custom_type == TASK_HOST_ENTRY => custom
                .data
                .as_ref()
                .and_then(|data| data.get("taskId"))
                .and_then(serde_json::Value::as_i64),
            _ => None,
        })
        .next_back()
}

/// Refuse to resume a transcript that records a DIFFERENT task id: opening it
/// would append one task's phases to another task's history.
///
/// `from_per_task_pointer` selects between the two very different ways a caller
/// arrives here; see the match arms for which message each gets (PIR-BIN-127:
/// an unknown `--task-id` used to be reported as "refusing to resume the wrong
/// transcript", which blamed the caller and hid that the task never existed).
fn verify_transcript_task_association(
    manager: &SessionManager,
    id: DurableTaskId,
    path: &Path,
    from_per_task_pointer: bool,
) -> pir::Result<()> {
    match transcript_task_id(manager) {
        Some(recorded) if recorded != id.as_i64() => {
            // Two very different situations reach the same refusal, and the
            // recovery differs, so they get different messages:
            //
            // - A per-task pointer that names another task means the store was
            //   edited by hand (or a bug wrote the wrong pointer). Nothing may
            //   be appended; the operator has to look at the store.
            // - The store-wide legacy pointer is the normal fallback for an id
            //   with no per-task pointer, and it always names whichever task
            //   wrote it last. So reaching it with a DIFFERENT id almost always
            //   means the requested task never existed (a typo, or a mistyped
            //   `--task-id`), which the message must say plainly.
            let message = if from_per_task_pointer {
                format!(
                    "task {id} cannot be resumed: its own per-task pointer names {}, a \
                     transcript that records task {recorded}. A per-task pointer should never \
                     name another task, so this store needs looking at. Resume task {recorded} \
                     with `--task-id {recorded}`, or re-create task {id}'s pointer",
                    path.display()
                )
            } else {
                format!(
                    "task {id} does not exist in this task store: no per-task pointer was ever \
                     written for it. The store-wide legacy pointer (which names whichever task \
                     wrote it last) points at {}, and that transcript records task {recorded}. \
                     Resume task {recorded} with `--task-id {recorded}`, or start task {id} by \
                     running `pir task \"<objective>\"`",
                    path.display()
                )
            };
            Err(anyhow::anyhow!(message))
        }
        Some(_) => Ok(()),
        None => {
            // Legacy transcript (or one whose run never settled): no id was
            // recorded, so the pointer itself is the only association. The
            // per-task pointer is exact; a legacy pointer is accepted for
            // compatibility but reported, because it is store-wide.
            Ok(())
        }
    }
}

/// Write the transcript path with the settings layer's atomic writer: a
/// same-directory temp file, a replace-existing rename (Windows
/// `MoveFileEx`/POSIX `rename`), and temp cleanup on failure. The previous
/// hand-rolled writers used a pid-named temp and could fail to replace an
/// existing target, leaving a stale pointer behind.
fn write_pointer(path: &Path, transcript: &Path) -> pir::Result<()> {
    pir::config::settings::write_text_atomic(path, &transcript.to_string_lossy())?;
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
    let text = String::from_utf8(bytes)
        .map_err(|error| anyhow::anyhow!("planned checks sidecar is not UTF-8: {error}"))?;
    pir::config::settings::write_text_atomic(&path, &text)?;
    Ok(())
}

/// Record which durable task owns a transcript (inside the transcript) and
/// where that transcript lives (per-task pointer). Best effort: the task has
/// already settled, so a failure here is a diagnostic, not a lost run.
///
/// The pointer is written FIRST, and independently of the transcript edit: it
/// is only a path record, and a resumed task needs it even when the transcript
/// is momentarily locked (the host's writer lock may still be releasing) or
/// when the ownership entry cannot be appended. Writing it second meant a
/// failed task lost its per-task pointer entirely.
fn record_task_association(session_path: &Path, store: &Path, objective: &str, id: DurableTaskId) {
    if let Err(error) = write_pointer(&per_task_pointer(store, id), session_path) {
        pir::ext_diag!("[task] per-task transcript pointer failed: {error}");
    }
    match SessionManager::open(session_path) {
        Ok(mut manager) => {
            if let Err(error) = manager.ensure_exclusive_writer() {
                pir::ext_diag!("[task] transcript association lock failed: {error}");
                return;
            }
            if let Err(error) = manager.append_custom_entry(
                TASK_HOST_ENTRY,
                Some(serde_json::json!({
                    "objective": objective,
                    "taskId": id.as_i64(),
                })),
            ) {
                pir::ext_diag!("[task] transcript association entry failed: {error}");
            }
        }
        Err(error) => {
            pir::ext_diag!("[task] transcript association open failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P3: the objective turn carried `timestamp: 1` and every export showed
    /// the task's opening message at 1970-01-01. The stamp must be the wall
    /// clock at write time, and it must never be the old placeholder.
    #[test]
    fn the_objective_turn_is_stamped_with_the_wall_clock_not_1970() {
        let before = pir::ai::types::util::now_ms();
        let message = objective_message("audit the bash tools");
        let after = pir::ai::types::util::now_ms();
        let pir::ai::types::Message::User(user) = message else {
            panic!("objective_message must build a user message");
        };
        assert!(
            (before..=after).contains(&user.timestamp),
            "timestamp {} is outside the [{before}, {after}] window",
            user.timestamp
        );
        assert_ne!(user.timestamp, 1, "the 1970 placeholder came back");
        // 2020-09-13: catches a future coarse/dry-run clock, while staying far
        // below any plausible real time.
        assert!(
            user.timestamp > 1_600_000_000_000,
            "{} is not a real time",
            user.timestamp
        );
    }
}
