//! `pir foreman` — detached foreman runs and approval round-trips.
//!
//! A detached run is a normal `pir --mode json` process supervised by the
//! existing `jobs` store. The mode plugin restores `foreman` from the
//! `.mode.json` sidecar written here; no separate daemon protocol is needed.
//! Manual approvals are asynchronous: the first run may settle at the blocked
//! delegation, and `approve`/`deny` appends the decision and starts a new run.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::json;

use pir::coding_agent::cli::ForemanCommand;
use pir::config::Config;
use pir::foreman::{ForemanApprovals, ForemanRouter};
use pir::session_manager::SessionManager;
use ForemanCommand::*;

const LAST_SESSION_FILE: &str = "last_session";
const LOG_TAIL_BYTES: u64 = 1024 * 1024;

/// `cli_session` is the global `--session` the top-level parser accepted.
///
/// `foreman status` has no local `--session` argument (the global flag is what
/// users type), so without this the value was parsed and silently dropped:
/// the command reported the most recent foreman session instead of the one
/// named on the command line.
pub(super) async fn run(
    command: ForemanCommand,
    config: &Config,
    cli_session: Option<&str>,
) -> pir::Result<()> {
    let session_dir = PathBuf::from(&config.session_dir);
    let agent_dir = pir::coding_agent::context::agent_dir();
    let jobs = pir::jobs::JobStore::new(&agent_dir);
    match command {
        Run {
            task,
            cwd,
            session,
            worktree,
            router,
            approvals,
            foreground,
            json,
        } => {
            run_start(
                &jobs,
                &session_dir,
                &agent_dir,
                task,
                cwd,
                session,
                worktree,
                parse_router(router.as_deref()),
                parse_approvals(approvals.as_deref()),
                foreground,
                json,
            )
            .await
        }
        Status { target, json } => run_status(
            &jobs,
            &session_dir,
            &agent_dir,
            target,
            cli_session.map(str::to_owned),
            json,
        ),
        Logs { job, follow } => run_logs(&jobs, &job, follow).await,
        Abort { job } => {
            let killed = jobs.kill(&job).map_err(anyhow::Error::msg)?;
            println!("{}", if killed { "aborted" } else { "not running" });
            Ok(())
        }
        Approve { id, all, session } => {
            run_decision(&jobs, &session_dir, &agent_dir, id, all, session, true).await
        }
        Deny { id, all, session } => {
            run_decision(&jobs, &session_dir, &agent_dir, id, all, session, false).await
        }
        Resume { session } => run_resume(&jobs, &session_dir, &session),
        Clean { session } => run_clean(&agent_dir, &session_dir, &session),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_start(
    jobs: &pir::jobs::JobStore,
    session_dir: &Path,
    agent_dir: &Path,
    task: String,
    cwd: Option<String>,
    session: Option<String>,
    worktree: bool,
    router: ForemanRouter,
    approvals: ForemanApprovals,
    foreground: bool,
    json: bool,
) -> pir::Result<()> {
    let cwd = cwd.unwrap_or_else(|| {
        std::env::current_dir()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| ".".to_owned())
    });
    if worktree && !git_clean(Path::new(&cwd))? {
        anyhow::bail!("--worktree requires a clean git working tree");
    }

    let mut manager = match session.as_deref() {
        Some(target) => open_session(session_dir, target)?,
        None => SessionManager::create(&cwd, session_dir)?,
    };
    manager.ensure_exclusive_writer()?;
    let session_path = manager
        .session_file()
        .ok_or_else(|| anyhow::anyhow!("session has no file path"))?
        .to_path_buf();
    let session_cwd = manager.cwd().to_owned();
    manager.append_custom_entry(
        "foreman_run",
        Some(json!({
            "task": task,
            "worktree": worktree,
            "router": router_name(router),
            "approvals": approvals_name(approvals),
        })),
    )?;
    drop(manager);

    pir::foreman::write_running_sidecar(&session_path, worktree, router, approvals)?;
    write_last_session(agent_dir, &session_path)?;
    let prompt_file = write_prompt(agent_dir, &session_path, &task)?;
    let args = child_args(&session_path, &prompt_file);
    let cwd_path = PathBuf::from(&session_cwd);
    if foreground {
        let status = std::process::Command::new(current_exe()?)
            .args(&args)
            .current_dir(&cwd_path)
            .status()?;
        if !status.success() {
            anyhow::bail!("foreman run exited with {status}");
        }
        // A run that exhausted the reviewer gate settles normally at the model
        // layer; the phase is the only signal that the result is unverified.
        // CI must not read that as success.
        if let Some(message) = pir::foreman::unverified_exit_error(&session_path) {
            anyhow::bail!("{message}");
        }
        // A paused run is not a finished one: say why it stopped and how to
        // continue instead of leaving the zero exit unexplained.
        if let Some(foreman) = pir::foreman::read_status(&session_path) {
            if !foreman.pending.is_empty() {
                eprintln!(
                    "foreman run paused for approval ({} pending). Approve with \
                     `pir foreman approve <id>` (or --all), then continue with \
                     `pir foreman resume \"{}\"`.",
                    foreman.pending.len(),
                    session_path.display()
                );
            }
        }
        return Ok(());
    }
    let meta = jobs
        .spawn_argv(
            &current_exe()?,
            &args,
            &cwd_path,
            &[("PIR_FOREMAN_STRICT_EXIT".to_owned(), "1".to_owned())],
        )
        .map_err(anyhow::Error::msg)?;
    let result = json!({
        "job": meta.id,
        "session": session_path.display().to_string(),
        "cwd": session_cwd,
        "log": jobs.root().join(&meta.id).join("output.log").display().to_string(),
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!(
            "started foreman run {} for {}",
            result["job"].as_str().unwrap_or("?"),
            result["session"].as_str().unwrap_or("?")
        );
        println!("log: {}", result["log"].as_str().unwrap_or("?"));
        println!(
            "check progress: pir foreman status   (approve a pending request: pir foreman approve <id>)"
        );
    }
    Ok(())
}

fn run_status(
    jobs: &pir::jobs::JobStore,
    session_dir: &Path,
    agent_dir: &Path,
    target: Option<String>,
    session_flag: Option<String>,
    json: bool,
) -> pir::Result<()> {
    // The positional target wins over the global `--session`; both accept a
    // job id, a session path, or a partial id.
    let requested = target.or(session_flag);
    let session_path = match requested.as_deref() {
        Some(target) if is_job_id(jobs, target) => {
            jobs.status(target).and_then(|meta| session_from_job(&meta))
        }
        Some(target) => Some(resolve_session_path(session_dir, target)?),
        None => last_session(agent_dir),
    };
    let Some(session_path) = session_path else {
        anyhow::bail!("no foreman session found; pass a session path or start a run");
    };
    let status = pir::foreman::read_status(&session_path);
    let job = find_job_for_session(jobs, &session_path);
    let value = json!({
        "session": session_path.display().to_string(),
        "status": status,
        "job": job.as_ref().map(|meta| json!({
            "id": meta.id,
            "state": meta.status_line(),
            "exit": meta.exit_code,
            "log": jobs.root().join(&meta.id).join("output.log").display().to_string(),
        })),
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    println!("session: {}", session_path.display());
    match status {
        Some(status) => {
            println!(
                "mode: {}  phase: {}  generation: {}  nudges: {}",
                status.mode, status.phase, status.generation, status.nudges
            );
            println!("pending approvals: {}", status.pending.len());
            for approval in &status.pending {
                println!(
                    "  {}  [{}]  {}",
                    approval.id, approval.kind, approval.summary
                );
            }
            if !status.pending.is_empty() {
                println!(
                    "approve: pir foreman approve <id> (or --all)   deny: pir foreman deny <id>"
                );
            }
        }
        None => println!("mode: no foreman journal yet"),
    }
    if let Some(meta) = job {
        println!("job: {} ({})", meta.id, meta.status_line());
    }
    Ok(())
}

async fn run_logs(jobs: &pir::jobs::JobStore, job: &str, follow: bool) -> pir::Result<()> {
    let mut seen = 0usize;
    loop {
        if let Some(log) = jobs.read_log(job, LOG_TAIL_BYTES, 4096) {
            // The tail window can rotate between polls: clamp/reset `seen`
            // and advance to a char boundary so a multibyte line never makes
            // the slice panic.
            if log.text.len() < seen {
                seen = 0;
            }
            let mut start = seen.min(log.text.len());
            while start < log.text.len() && !log.text.is_char_boundary(start) {
                start += 1;
            }
            if start < log.text.len() {
                print!("{}", &log.text[start..]);
            }
            seen = log.text.len();
        } else {
            anyhow::bail!("job not found: {job}");
        }
        if !follow {
            return Ok(());
        }
        let terminal = jobs
            .status(job)
            .map(|meta| meta.status.is_terminal())
            .unwrap_or(true);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        if terminal {
            return Ok(());
        }
    }
}

/// The transcript turn one decided approval writes (the live plugin's
/// `send_approval_message` text, detached-CLI form).
fn decision_text(record: &pir::foreman::ForemanApproval, approved: bool) -> String {
    if record.kind == "plan" && approved {
        let mut text = format!(
            "PLAN APPROVED: `{}` ({}).

{}

Implement this plan now and verify the result.",
            record.id,
            record.summary,
            record.plan.as_deref().unwrap_or("(see session transcript)")
        );
        if let Some(verification) = record
            .verification
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            text.push_str(
                "

Execution verification criteria (a real tool result must show success):
",
            );
            text.push_str(verification);
        }
        if !record.tasks.is_empty() {
            text.push_str("\n\nPlan steps (execute in this order):");
            for task in &record.tasks {
                text.push_str(&format!("\n{}. {}", task.id, task.subject));
            }
        }
        text
    } else if record.kind == "plan" {
        format!(
            "PLAN DENIED: `{}` ({}). Revise the plan and submit it again, or ask a clarifying question.",
            record.id, record.summary
        )
    } else if approved {
        format!(
            "FOREMAN APPROVAL APPROVED: `{}` ({}). Retry that worker delegation now, then run the independent reviewer before finishing.",
            record.id, record.summary
        )
    } else {
        format!(
            "FOREMAN APPROVAL DENIED: `{}` ({}). Do not retry; choose another approach.",
            record.id, record.summary
        )
    }
}

async fn run_decision(
    jobs: &pir::jobs::JobStore,
    session_dir: &Path,
    agent_dir: &Path,
    id: Option<String>,
    all: bool,
    session: Option<String>,
    approved: bool,
) -> pir::Result<()> {
    if !all && id.is_none() {
        anyhow::bail!("pass an approval id or --all");
    }
    let session_path = match session {
        Some(target) => resolve_session_path(session_dir, &target)?,
        None => {
            let active = active_foreman_sessions(jobs);
            if active.len() > 1 {
                let listing = active
                    .iter()
                    .map(|path| format!("  {}", path.display()))
                    .collect::<Vec<_>>()
                    .join(
                        "
",
                    );
                anyhow::bail!(
                    "multiple foreman sessions have running jobs; pass --session to choose one:
{listing}"
                );
            }
            last_session(agent_dir)
                .ok_or_else(|| anyhow::anyhow!("no recent foreman session; pass --session"))?
        }
    };
    if let Some(meta) = find_job_for_session(jobs, &session_path) {
        if !meta.status.is_terminal() {
            anyhow::bail!(
                "job {} is still running; use the TUI /approvals command for a live session",
                meta.id
            );
        }
    }
    // Take the writer lock before touching the journal: a live TUI owns it,
    // and deciding first would mutate the record and then fail, leaving the
    // TUI's next snapshot to overwrite the external decision.
    let mut manager = SessionManager::open(&session_path)?;
    manager.ensure_exclusive_writer()?;
    // M75/L25: the transcript turn is written BEFORE the decision consumes
    // it. A failed append leaves the request pending and the command retryable
    // (see `decide_approval_with_transcript`).
    let decisions = pir::foreman::decide_approval_with_transcript(
        &session_path,
        if all { None } else { id.as_deref() },
        approved,
        |record| {
            let text = decision_text(record, approved);
            manager
                .append_custom_message_entry(
                    "foreman_approval",
                    json!(text),
                    true,
                    Some(json!({"id": record.id, "state": if approved { "approved" } else { "denied" }, "kind": record.kind})),
                )
                .map(|_| ())
                .map_err(|error| error.to_string())
        },
    )
    .map_err(anyhow::Error::msg)?;
    if decisions.is_empty() {
        // `decide_approval` expires stale requests first, so this covers an
        // unknown id, an already-decided one, and one older than 24h. Never
        // resume the run with nothing actually decided.
        anyhow::bail!(match id.as_deref() {
            Some(id) => format!(
                "approval {id} is not pending (unknown id, already decided, or expired after 24h); run `pir foreman status` to see pending approvals"
            ),
            None => "no pending approvals to decide".to_owned(),
        });
    }
    let cwd = manager.cwd().to_owned();
    drop(manager);
    let has_plan = decisions.iter().any(|record| record.kind == "plan");
    let prompt = if approved {
        if has_plan {
            "The plan was approved. Implement the approved plan from the transcript and verify \
             the result."
        } else {
            "Continue the foreman task. The approval decision is in the transcript."
        }
    } else if has_plan {
        "The plan was denied. Revise the plan, ask a clarifying question, or report the blocker."
    } else {
        "Continue without the denied delegation. Choose another approach or report the blocker."
    };
    let prompt_file = write_prompt(agent_dir, &session_path, prompt)?;
    let args = child_args(&session_path, &prompt_file);
    let meta = jobs
        .spawn_argv(
            &current_exe()?,
            &args,
            Path::new(&cwd),
            &[("PIR_FOREMAN_STRICT_EXIT".to_owned(), "1".to_owned())],
        )
        .map_err(anyhow::Error::msg)?;
    println!(
        "{} {} approval(s); resumed as job {}",
        if approved { "approved" } else { "denied" },
        decisions.len(),
        meta.id
    );
    println!("follow it with: pir foreman logs {} --follow", meta.id);
    Ok(())
}

fn run_resume(jobs: &pir::jobs::JobStore, session_dir: &Path, session: &str) -> pir::Result<()> {
    let path = resolve_session_path(session_dir, session)?;
    if let Some(meta) = find_job_for_session(jobs, &path) {
        if !meta.status.is_terminal() {
            anyhow::bail!(
                "job {} is still running; abort it or wait for it to finish",
                meta.id
            );
        }
    }
    let status = std::process::Command::new(current_exe()?)
        .args(resume_args(&path))
        .status()?;
    if !status.success() {
        anyhow::bail!("interactive resume exited with {status}");
    }
    // A resumed foreman run is not a finished one: the child settles at the
    // model layer, so the journal phase is the only signal that the reviewer
    // gate never passed. CI must not read a zero exit as verified.
    if let Some(message) = pir::foreman::unverified_exit_error(&path) {
        anyhow::bail!("{message}");
    }
    Ok(())
}

/// Remove every retained worktree named by a session transcript.
///
/// The record fields (`repo`/`path`/`branch`) are plain JSON in a file a user
/// or another tool can edit, and the removal is forced, so nothing in the
/// transcript is trusted on its own: the transcript must carry the
/// `foreman_run` marker `run_start` writes, and each record must name a
/// worktree this install created — a path under `<agentDir>/foreman/worktrees`
/// (never a path that escapes it, through `..` or a symlink), on a `foreman/`
/// branch, still registered by that repo. Anything else is reported and left
/// untouched; git's exit status is no longer discarded.
fn run_clean(agent_dir: &Path, session_dir: &Path, session: &str) -> pir::Result<()> {
    let path = resolve_session_path(session_dir, session)?;
    let text = std::fs::read_to_string(&path)?;
    if !text.lines().any(is_foreman_run_entry) {
        anyhow::bail!(
            "refusing to clean {}: it has no `foreman_run` entry, so `pir foreman` did not \
             create it and its worktree records cannot be trusted",
            path.display()
        );
    }
    let root = foreman_worktree_root(agent_dir);
    let mut removed = 0usize;
    let mut problems: Vec<String> = Vec::new();
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(results) = entry
            .pointer("/message/details/results")
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        for result in results {
            let Some(worktree) = result.get("worktree") else {
                continue;
            };
            // `cleaned` means the worktree is already gone. A merged worktree
            // whose cleanup failed is still retained and must be removable.
            if worktree.get("cleaned").and_then(serde_json::Value::as_bool) == Some(true) {
                continue;
            }
            let (Some(repo), Some(path), Some(branch)) = (
                worktree.get("repo").and_then(serde_json::Value::as_str),
                worktree.get("path").and_then(serde_json::Value::as_str),
                worktree.get("branch").and_then(serde_json::Value::as_str),
            ) else {
                continue;
            };
            if let Err(reason) = validate_worktree_record(&root, path, branch) {
                problems.push(format!("refused {path} ({branch}): {reason}"));
                continue;
            }
            match repo_lists_worktree(repo, Path::new(path)) {
                Ok(true) => {}
                Ok(false) => {
                    problems.push(format!(
                        "refused {path} ({branch}): {repo} does not list it as a worktree"
                    ));
                    continue;
                }
                Err(error) => {
                    problems.push(format!(
                        "refused {path} ({branch}): cannot query {repo}: {error}"
                    ));
                    continue;
                }
            }
            // Print the exact command before running it: a forced removal is
            // never silent, and a refused record is reported rather than
            // quietly skipped.
            println!("git -C {repo} worktree remove --force {path}");
            match run_git(&["-C", repo, "worktree", "remove", "--force", path]) {
                Ok(()) => {
                    println!("git -C {repo} branch -D {branch}");
                    match run_git(&["-C", repo, "branch", "-D", branch]) {
                        Ok(()) => removed += 1,
                        Err(error) => problems.push(format!(
                            "removed worktree {path} but could not delete branch {branch}: {error}"
                        )),
                    }
                }
                Err(error) => problems.push(format!("could not remove worktree {path}: {error}")),
            }
        }
    }
    // `foreman clean` is also the only maintenance pass over this install's
    // foreman files, so it prunes the prompt files the run/decision children
    // leave behind.
    let pruned = prune_prompt_files(&prompt_root(agent_dir), SystemTime::now());
    println!("removed {removed} retained worktree(s)");
    if pruned > 0 {
        println!("pruned {pruned} stale foreman prompt file(s)");
    }
    if !problems.is_empty() {
        for problem in &problems {
            eprintln!("clean: {problem}");
        }
        anyhow::bail!(
            "foreman clean finished with {} problem(s); see the report above",
            problems.len()
        );
    }
    Ok(())
}

/// `run_start` stamps every foreman transcript with this custom entry. It is
/// the proof that `pir foreman` created the session (and therefore that the
/// worktree records in it came from `WorktreeLease::outcome`).
fn is_foreman_run_entry(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .is_some_and(|entry| {
            entry.get("type").and_then(serde_json::Value::as_str) == Some("custom")
                && entry.get("customType").and_then(serde_json::Value::as_str)
                    == Some("foreman_run")
        })
}

/// The root `WorktreeLease::prepare` creates its worktrees under
/// (`<agentDir>/foreman/worktrees`).
fn foreman_worktree_root(agent_dir: &Path) -> PathBuf {
    agent_dir.join("foreman").join("worktrees")
}

/// A worktree record may authorize a forced removal only when it names a real
/// `WorktreeLease`: a path strictly under this install's worktree root and a
/// branch the lease creates (`foreman/<label>-<pid>-<seq>`).
fn validate_worktree_record(root: &Path, path: &str, branch: &str) -> Result<(), String> {
    let candidate = Path::new(path);
    if path.trim().is_empty() || candidate.file_name().is_none() {
        return Err("empty worktree path".to_owned());
    }
    if !branch.starts_with("foreman/") || branch.len() == "foreman/".len() {
        return Err(format!(
            "branch {branch:?} is not a foreman worktree branch (expected `foreman/<label>-<pid>-<seq>`)"
        ));
    }
    if !path_is_under_worktree_root(root, candidate) {
        return Err(format!(
            "path is outside the foreman worktree root {}",
            root.display()
        ));
    }
    Ok(())
}

/// Strict descendant check: lexically (a worktree that is already gone can
/// still be judged) and, when the filesystem resolves it, through symlinks.
fn path_is_under_worktree_root(root: &Path, candidate: &Path) -> bool {
    let root = normalize_lexical(root);
    let candidate = normalize_lexical(candidate);
    if !is_strict_descendant(&root, &candidate) {
        return false;
    }
    let (Ok(real_root), Ok(real_candidate)) = (
        std::fs::canonicalize(&root),
        std::fs::canonicalize(&candidate),
    ) else {
        // Already removed: the lexical check is all the evidence there is,
        // and `repo_lists_worktree` still has to pass.
        return true;
    };
    is_strict_descendant(&real_root, &real_candidate)
}

/// `path` is strictly below `root` after component normalization (`root/..
/// /elsewhere` and `root` itself do not count). Comparison is
/// case-insensitive on Windows, where the filesystem is.
fn is_strict_descendant(root: &Path, path: &Path) -> bool {
    let root: Vec<Component<'_>> = root.components().collect();
    let path: Vec<Component<'_>> = path.components().collect();
    if path.len() <= root.len() {
        return false;
    }
    root.iter()
        .zip(path.iter())
        .all(|(expected, actual)| component_eq(expected, actual))
}

fn component_eq(left: &Component<'_>, right: &Component<'_>) -> bool {
    #[cfg(windows)]
    {
        left.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Resolve `.` and `..` without touching the filesystem, so a path whose
/// target no longer exists still compares correctly. `..` never pops a root
/// or a prefix (`C:\..` stays `C:\`).
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                _ => normalized.push(component.as_os_str()),
            },
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// The `worktree <path>` lines of `git worktree list --porcelain` (other keys
/// — `HEAD`, `branch`, `bare` — are ignored), lexically normalized so a
/// trailing separator cannot defeat the comparison.
fn parse_worktree_listing(stdout: &str) -> Vec<PathBuf> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(|path| normalize_lexical(Path::new(path.trim())))
        .collect()
}

/// Whether `repo` still registers `path` as one of its worktrees. A `git`
/// that cannot be queried is an error, never an implicit yes.
fn repo_lists_worktree(repo: &str, path: &Path) -> Result<bool, String> {
    let output = std::process::Command::new("git")
        .args(["-C", repo, "worktree", "list", "--porcelain"])
        .output()
        .map_err(|error| format!("cannot run git: {error}"))?;
    if !output.status.success() {
        return Err(git_failure(&output));
    }
    let target = normalize_lexical(path);
    Ok(
        parse_worktree_listing(&String::from_utf8_lossy(&output.stdout))
            .iter()
            .any(|listed| listed == &target),
    )
}

/// Run one git command, turning a non-success into git's own stderr.
fn run_git(args: &[&str]) -> Result<(), String> {
    let output = std::process::Command::new("git")
        .args(args)
        .output()
        .map_err(|error| format!("cannot run git: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(git_failure(&output))
    }
}

fn parse_router(value: Option<&str>) -> ForemanRouter {
    match value {
        Some("process") => ForemanRouter::Process,
        _ => ForemanRouter::Inline,
    }
}

fn parse_approvals(value: Option<&str>) -> ForemanApprovals {
    match value {
        Some("manual") => ForemanApprovals::Manual,
        _ => ForemanApprovals::Auto,
    }
}

fn router_name(router: ForemanRouter) -> &'static str {
    match router {
        ForemanRouter::Inline => "inline",
        ForemanRouter::Process => "process",
    }
}

fn approvals_name(approvals: ForemanApprovals) -> &'static str {
    match approvals {
        ForemanApprovals::Auto => "auto",
        ForemanApprovals::Manual => "manual",
    }
}

/// The builtin extensions a foreman child cannot work without.
///
/// No builtin is default-on, and a foreman session is meaningless without its
/// mode host (`builtin:mode` owns the mode contract, the `.mode.json` sidecar
/// restore, the gate and the approval queue), `builtin:foreman` (the router)
/// and `builtin:subagent` (the only way a foreman run mutates anything). Every
/// child that starts or continues a foreman session — a run, a decision
/// continuation and a resume — must name them explicitly.
fn foreman_extension_args() -> Vec<String> {
    let mut args = Vec::new();
    for builtin in ["mode", "foreman", "subagent"] {
        args.push("-e".to_owned());
        args.push(format!("{}{builtin}", pir::plugins::BUILTIN_PATH_PREFIX));
    }
    args
}

/// The child `pir` invocation for a detached foreman run.
fn child_args(session_path: &Path, prompt_file: &Path) -> Vec<String> {
    let mut args = vec![
        "--session".to_owned(),
        session_path.display().to_string(),
        "--mode".to_owned(),
        "json".to_owned(),
    ];
    args.extend(foreman_extension_args());
    args.push(format!("@{}", prompt_file.display()));
    args
}

/// The child `pir` invocation for an interactive resume.
///
/// `run_resume` used to spawn `pir --session <path>` alone. Those three `-e`
/// flags are what make the child restore the session's mode; without them the
/// mode plugin never loads, the `.mode.json`/journal state is ignored, and the
/// model resumes with the unrestricted normal tool set while the journal stays
/// frozen at DELEGATING (acc2 F1).
fn resume_args(session_path: &Path) -> Vec<String> {
    let mut args = vec!["--session".to_owned(), session_path.display().to_string()];
    args.extend(foreman_extension_args());
    args
}

fn current_exe() -> pir::Result<PathBuf> {
    std::env::current_exe()
        .map_err(|error| anyhow::anyhow!("cannot resolve pir executable: {error}"))
}

/// Prompt files hold the task text (and each decision's continuation prompt);
/// nothing but the spawned child ever reads them. Their retention mirrors the
/// durable caches (`tools/spill.rs`): an age cap, then a file-count cap, then
/// a total-bytes cap, oldest first. `foreman clean` sweeps the same policy.
const PROMPT_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const PROMPT_MAX_FILES: usize = 64;
const PROMPT_MAX_BYTES: u64 = 16 * 1024 * 1024;

fn prompt_root(agent_dir: &Path) -> PathBuf {
    agent_dir.join("foreman").join("prompts")
}

fn write_prompt(agent_dir: &Path, session_path: &Path, task: &str) -> pir::Result<PathBuf> {
    let root = prompt_root(agent_dir);
    std::fs::create_dir_all(&root)?;
    let name = session_path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("session");
    // One prompt per session is enough: a decision's continuation replaces
    // the prompt the previous run was started with, and no child reads an old
    // one.
    remove_stale_session_prompts(&root, name);
    let path = root.join(format!("{name}-{}.md", std::process::id()));
    std::fs::write(&path, task)?;
    prune_prompt_files(&root, SystemTime::now());
    Ok(path)
}

/// Delete this session's previous prompt files (`<stem>-<pid>.md`).
fn remove_stale_session_prompts(root: &Path, stem: &str) {
    let prefix = format!("{stem}-");
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(&prefix) && name.ends_with(".md") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Sweep `root` under [`PROMPT_MAX_AGE`]/[`PROMPT_MAX_FILES`]/
/// [`PROMPT_MAX_BYTES`]; returns how many files were removed. Best effort: a
/// directory that cannot be listed never fails the caller.
fn prune_prompt_files(root: &Path, now: SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(|name| name.ends_with(".md")) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        // An unknown mtime must not make a prompt look ancient: it ages only
        // through the count/bytes caps.
        let modified = metadata.modified().unwrap_or(now);
        files.push((modified, entry.path(), metadata.len()));
    }
    let mut removed = 0;
    for path in prompt_files_to_prune(files, now) {
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The files to remove: expired by age, then the oldest excess past the count
/// and total-bytes caps.
fn prompt_files_to_prune(
    mut files: Vec<(SystemTime, PathBuf, u64)>,
    now: SystemTime,
) -> Vec<PathBuf> {
    files.sort_by_key(|(modified, _, _)| *modified);
    let mut remove = Vec::new();
    let mut keep = Vec::new();
    for entry in files {
        let expired = now
            .duration_since(entry.0)
            .map(|age| age > PROMPT_MAX_AGE)
            .unwrap_or(false);
        if expired {
            remove.push(entry.1);
        } else {
            keep.push(entry);
        }
    }
    // Oldest first: the excess (by count or by bytes) is the front of the
    // list. Both caps are enforced so one huge prompt cannot survive merely
    // because it is one of few files.
    let mut excess = keep.len().saturating_sub(PROMPT_MAX_FILES);
    let mut total_bytes: u64 = keep.iter().skip(excess).map(|(_, _, size)| *size).sum();
    while total_bytes > PROMPT_MAX_BYTES && excess < keep.len() {
        total_bytes = total_bytes.saturating_sub(keep[excess].2);
        excess += 1;
    }
    remove.extend(keep.into_iter().take(excess).map(|(_, path, _)| path));
    remove
}

fn write_last_session(agent_dir: &Path, session_path: &Path) -> pir::Result<()> {
    let root = agent_dir.join("foreman");
    std::fs::create_dir_all(&root)?;
    std::fs::write(
        root.join(LAST_SESSION_FILE),
        session_path.display().to_string(),
    )?;
    Ok(())
}

fn last_session(agent_dir: &Path) -> Option<PathBuf> {
    let path = agent_dir.join("foreman").join(LAST_SESSION_FILE);
    let text = std::fs::read_to_string(path).ok()?;
    let path = PathBuf::from(text.trim());
    path.exists().then_some(path)
}

fn resolve_session_path(session_dir: &Path, target: &str) -> pir::Result<PathBuf> {
    let direct = PathBuf::from(target);
    if direct.is_file() {
        return Ok(direct);
    }
    SessionManager::find_session_by_id(session_dir, target)
        .ok_or_else(|| anyhow::anyhow!("session not found: {target}"))
}

fn open_session(session_dir: &Path, target: &str) -> pir::Result<SessionManager> {
    SessionManager::open(resolve_session_path(session_dir, target)?)
}

fn is_job_id(jobs: &pir::jobs::JobStore, target: &str) -> bool {
    jobs.status(target).is_some()
}

/// Distinct session paths that currently have a non-terminal foreman job.
/// Used to refuse an ambiguous implicit target when several foreman sessions
/// are running in parallel.
fn active_foreman_sessions(jobs: &pir::jobs::JobStore) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = jobs
        .list()
        .into_iter()
        .filter(|meta| !meta.status.is_terminal())
        .filter_map(|meta| session_from_job(&meta))
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

fn find_job_for_session(
    jobs: &pir::jobs::JobStore,
    session_path: &Path,
) -> Option<pir::jobs::JobMeta> {
    jobs.list()
        .into_iter()
        .find(|meta| session_from_job(meta).is_some_and(|path| path == session_path))
}

fn session_from_job(meta: &pir::jobs::JobMeta) -> Option<PathBuf> {
    meta.spec
        .args
        .windows(2)
        .find(|pair| pair[0] == "--session")
        .map(|pair| PathBuf::from(&pair[1]))
}

fn git_clean(cwd: &Path) -> pir::Result<bool> {
    let root = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|error| anyhow::anyhow!("cannot run git: {error}"))?;
    if !root.status.success() {
        anyhow::bail!("--worktree requires a git repository");
    }
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["status", "--porcelain"])
        .output()
        .map_err(|error| anyhow::anyhow!("cannot run git: {error}"))?;
    // A failed probe produced no verdict. Empty stdout here means "git did not
    // answer", not "no changes": treating it as clean started a
    // worktree-isolated run on an unknown tree (held index.lock, dubious
    // ownership, permission error). Surface the reason and stop.
    if !status.status.success() {
        anyhow::bail!(
            "--worktree cannot verify a clean working tree: {}",
            git_failure(&status)
        );
    }
    Ok(status.stdout.is_empty())
}

/// A failed git invocation as one line: the exit status plus git's own stderr
/// (which carries the actionable reason, e.g. "index.lock exists").
fn git_failure(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        format!("git exited with {}", output.status)
    } else {
        format!("git exited with {}: {stderr}", output.status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// acc2 F1: a resume that omits the foreman builtins starts the child in
    /// the normal mode and silently drops the allowlist, the evidence gate and
    /// the journal restore. The resumed child must be spawned with exactly the
    /// builtin set a run is started with.
    #[test]
    fn a_resume_spawns_with_the_foreman_builtins() {
        let session = Path::new("C:/tmp/session.jsonl");
        let args = resume_args(session);
        assert_eq!(args[0], "--session");
        assert_eq!(args[1], session.display().to_string());
        for builtin in ["mode", "foreman", "subagent"] {
            let path = format!("{}{builtin}", pir::plugins::BUILTIN_PATH_PREFIX);
            let position = args
                .iter()
                .position(|arg| arg == &path)
                .unwrap_or_else(|| panic!("resume args missing {path}: {args:?}"));
            assert_eq!(
                args[position - 1],
                "-e",
                "{path} must be enabled with -e: {args:?}"
            );
        }
    }

    /// The run and resume children share one source of truth for the builtin
    /// set; a future run flag cannot drift away from resume again.
    #[test]
    fn run_and_resume_share_the_foreman_builtin_set() {
        let session = Path::new("C:/tmp/session.jsonl");
        let run = child_args(session, Path::new("C:/tmp/prompt.md"));
        let resume = resume_args(session);
        let extensions = foreman_extension_args();
        assert!(!extensions.is_empty());
        for pair in extensions.windows(2) {
            if pair[0] != "-e" {
                continue;
            }
            assert!(run.windows(2).any(|window| window == pair), "{run:?}");
            assert!(resume.windows(2).any(|window| window == pair), "{resume:?}");
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("pir-f25-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        path
    }

    /// A failed `git status --porcelain` has empty stdout; it must never read
    /// as "clean". A directory where the index file belongs makes git fail
    /// while `rev-parse --show-toplevel` still succeeds — the real bug shape
    /// (held lock, dubious ownership, permission error).
    #[test]
    fn a_failed_git_status_is_not_a_clean_tree() {
        let git_works = std::process::Command::new("git")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !git_works {
            return; // no git on PATH: nothing to reproduce against
        }
        let repo = temp_dir("git-clean");
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .output()
            .expect("run git init");
        assert!(init.status.success(), "git init failed: {init:?}");
        // Positive control: an empty repository really is clean.
        assert!(git_clean(&repo).expect("clean repo"));
        std::fs::create_dir_all(repo.join(".git").join("index")).expect("poison the index path");
        let error = git_clean(&repo).expect_err("a failed `git status` must not read as clean");
        let message = error.to_string();
        assert!(
            message.contains("cannot verify a clean working tree"),
            "unhelpful message: {message}"
        );
        assert!(
            message.contains("git exited with"),
            "the git failure itself must be surfaced: {message}"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// `foreman clean` may only force-remove a path under this install's
    /// worktree root, on a branch `WorktreeLease` creates.
    #[test]
    fn clean_refuses_worktree_paths_it_did_not_create() {
        let root = Path::new("C:/agent/foreman/worktrees");
        assert!(validate_worktree_record(
            root,
            "C:/agent/foreman/worktrees/4242-0",
            "foreman/task-4242-0"
        )
        .is_ok());
        for (path, branch, expected) in [
            (
                "C:/agent/foreman/worktrees/../../repo",
                "foreman/task-4242-0",
                "outside the foreman worktree root",
            ),
            (
                "C:/agent/foreman/worktrees",
                "foreman/task-4242-0",
                "outside the foreman worktree root",
            ),
            (
                "C:/someone/else/repo",
                "foreman/task-4242-0",
                "outside the foreman worktree root",
            ),
            (
                "C:/agent/foreman/worktrees/4242-0",
                "main",
                "not a foreman worktree branch",
            ),
            (
                "C:/agent/foreman/worktrees/4242-0",
                "foreman/",
                "not a foreman",
            ),
            ("", "foreman/task-4242-0", "empty worktree path"),
        ] {
            let error = validate_worktree_record(root, path, branch)
                .expect_err(&format!("{path} ({branch}) must be refused"));
            assert!(
                error.contains(expected),
                "refusal for {path} ({branch}) should mention {expected:?}: {error}"
            );
        }
    }

    #[test]
    fn clean_parses_only_worktree_lines_from_the_listing() {
        let listing = "worktree C:/repo\nHEAD abc\nbranch refs/heads/main\n\nworktree C:/agent/worktrees/1-0\nHEAD def\n";
        let paths = parse_worktree_listing(listing);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("C:/repo"),
                PathBuf::from("C:/agent/worktrees/1-0")
            ]
        );
    }

    /// A transcript `pir foreman run` never wrote has no `foreman_run` marker;
    /// none of its records may authorize a deletion.
    #[test]
    fn clean_refuses_a_transcript_without_the_foreman_run_marker() {
        let dir = temp_dir("clean-unowned");
        let agent = dir.join("agent");
        let session = dir.join("session.jsonl");
        std::fs::write(
            &session,
            concat!(
                "{\"type\":\"message\",\"message\":{\"details\":{\"results\":[",
                "{\"worktree\":{\"repo\":\"C:/victim\",\"path\":\"C:/victim\",",
                "\"branch\":\"main\"}}]}}}\n"
            ),
        )
        .expect("write transcript");
        let error = run_clean(&agent, &dir, &session.display().to_string())
            .expect_err("an unmarked transcript must be refused");
        assert!(
            error.to_string().contains("no `foreman_run` entry"),
            "unexplained refusal: {error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Even a marked transcript cannot point the forced removal at a path
    /// outside the worktree root; the refusal must happen before git runs.
    #[test]
    fn clean_refuses_a_hand_edited_worktree_record() {
        let dir = temp_dir("clean-injected");
        let agent = dir.join("agent");
        let victim = dir.join("victim-repo");
        std::fs::create_dir_all(&victim).expect("create victim");
        std::fs::write(victim.join("keep.txt"), "keep me").expect("write victim file");
        let session = dir.join("session.jsonl");
        let marker = serde_json::json!({"type": "custom", "customType": "foreman_run", "data": {}});
        let record = serde_json::json!({
            "type": "message",
            "message": {"details": {"results": [{"worktree": {
                "repo": victim.display().to_string(),
                "path": "C:/elsewhere/repo",
                "branch": "foreman/task-1-0",
            }}]}}
        });
        std::fs::write(&session, format!("{marker}\n{record}\n")).expect("write transcript");
        let error = run_clean(&agent, &dir, &session.display().to_string())
            .expect_err("an out-of-root worktree record must be refused");
        let message = error.to_string();
        assert!(
            message.contains("problem(s)"),
            "the refusal must be reported: {message}"
        );
        // Nothing under the victim may have been removed or queried: its repo
        // is not a git repository, so any query would say "cannot query".
        assert!(victim.join("keep.txt").is_file(), "victim file removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The approved non-plan continuation text is model-facing; the 14-space
    /// gap from a broken string join must not come back.
    #[test]
    fn the_approved_continuation_text_has_single_spaces() {
        let record = pir::foreman::ForemanApproval {
            id: "apr-1".to_owned(),
            call: "review".to_owned(),
            summary: "worker review".to_owned(),
            state: "pending".to_owned(),
            kind: "approval".to_owned(),
            plan: None,
            verification: None,
            tasks: Vec::new(),
            created_at_ms: 1,
        };
        let text = decision_text(&record, true);
        assert_eq!(
            text,
            "FOREMAN APPROVAL APPROVED: `apr-1` (worker review). Retry that worker \
             delegation now, then run the independent reviewer before finishing."
        );
        assert!(
            !text.contains("  "),
            "approval text must not contain a run of spaces: {text:?}"
        );
    }

    /// Prompt files are bounded like the durable caches: expired first, then
    /// the oldest excess over the count cap.
    #[test]
    fn prompt_files_are_pruned_by_age_then_count() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let mut files = vec![(
            now - PROMPT_MAX_AGE - Duration::from_secs(1),
            PathBuf::from("expired.md"),
            1u64,
        )];
        for index in 0..PROMPT_MAX_FILES + 1 {
            files.push((
                now - Duration::from_secs(index as u64),
                PathBuf::from(format!("new-{index}.md")),
                10,
            ));
        }
        let removed = prompt_files_to_prune(files, now);
        assert_eq!(
            removed,
            vec![
                PathBuf::from("expired.md"),
                PathBuf::from(format!("new-{PROMPT_MAX_FILES}.md")),
            ]
        );
    }

    /// The total-bytes cap reaps the oldest large prompts even when the count
    /// is small.
    #[test]
    fn prompt_files_are_pruned_by_bytes() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let chunk = 6 * 1024 * 1024;
        let files = vec![
            (now - Duration::from_secs(3), PathBuf::from("a.md"), chunk),
            (now - Duration::from_secs(2), PathBuf::from("b.md"), chunk),
            (now - Duration::from_secs(1), PathBuf::from("c.md"), chunk),
        ];
        let removed = prompt_files_to_prune(files, now);
        assert_eq!(removed, vec![PathBuf::from("a.md")]);
    }

    /// Every run/decision used to leave a new `<session>-<pid>.md` behind
    /// forever; one session now keeps one prompt, and the sweep bounds the
    /// rest.
    #[test]
    fn a_decision_replaces_the_sessions_previous_prompt() {
        let agent = temp_dir("prompts");
        let session = Path::new("C:/sessions/sess-1.jsonl");
        let first = write_prompt(&agent, session, "first task").expect("first prompt");
        let second = write_prompt(&agent, session, "continuation").expect("second prompt");
        let root = prompt_root(&agent);
        let names: Vec<String> = std::fs::read_dir(&root)
            .expect("list prompts")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "stale prompt files remain: {names:?}");
        assert_eq!(
            second,
            root.join(format!("sess-1-{}.md", std::process::id()))
        );
        // One prompt per session: the rewrite reuses the SAME per-session
        // path and replaces its contents (the sweep removes the stale file
        // first, then the new write lands at the same name). The old
        // `assert_ne!(first, second)` contradicted the feature under test.
        assert_eq!(
            first, second,
            "a prompt rewrite must reuse the session's one prompt path"
        );
        assert_eq!(
            std::fs::read_to_string(&second).expect("read prompt"),
            "continuation"
        );
        let _ = std::fs::remove_dir_all(&agent);
    }
}
