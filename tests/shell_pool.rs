//! Persistent shell pool (settings `shellPool`): member reuse, fresh-shell
//! cwd semantics, variable-pollution isolation, exit codes, timeout kill +
//! respawn, fallback paths, and concurrent queueing — with the member-spawn
//! seam injected so spawn counts are observable.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pir::coding_agent::tools::resolve_shell_config;
use pir::coding_agent::tools::shell_pool::{
    member_args, MemberSpawn, ShellPool, ShellProtocol, SpawnedMember,
};

// ---------------------------------------------------------------------------
// Injectable spawners
// ---------------------------------------------------------------------------

/// Spawns real persistent shells and counts every spawn.
#[derive(Default)]
struct CountingSpawner {
    count: AtomicUsize,
}

impl MemberSpawn for CountingSpawner {
    fn spawn(
        &self,
        protocol: ShellProtocol,
        program: &str,
        cwd: &Path,
    ) -> Result<SpawnedMember, String> {
        self.count.fetch_add(1, Ordering::SeqCst);
        spawn_real(protocol, program, cwd)
    }
}

/// Always fails (e.g. no shell executable): the pool must fall back.
struct FailingSpawner;

impl MemberSpawn for FailingSpawner {
    fn spawn(
        &self,
        _protocol: ShellProtocol,
        _program: &str,
        _cwd: &Path,
    ) -> Result<SpawnedMember, String> {
        Err("no shell available".to_owned())
    }
}

/// Fails the first spawn, then succeeds (prewarm/lazy handoff races).
struct RecoveringSpawner {
    count: AtomicUsize,
}

impl MemberSpawn for RecoveringSpawner {
    fn spawn(
        &self,
        protocol: ShellProtocol,
        program: &str,
        cwd: &Path,
    ) -> Result<SpawnedMember, String> {
        if self.count.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err("transient spawn failure".to_owned());
        }
        spawn_real(protocol, program, cwd)
    }
}

/// Spawn a real persistent shell member (the production shape).
fn spawn_real(protocol: ShellProtocol, program: &str, cwd: &Path) -> Result<SpawnedMember, String> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let mut spawn = tokio::process::Command::new(program);
    spawn
        .args(member_args(protocol))
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = spawn.spawn().map_err(|error| error.to_string())?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "stdin pipe unavailable".to_owned())?;
    Ok(SpawnedMember::from_child(child, stdin, token))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn temp_pool_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-shell-pool-{}-{}",
        tag,
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// The bash executable the bash tool would resolve (git-bash / /bin/bash).
fn bash_program() -> String {
    resolve_shell_config(None)
        .expect("bash shell must be resolvable for pool tests")
        .program()
        .to_string()
}

/// Trim the capture tail so assertions compare logical output.
fn trimmed(output: &str) -> String {
    output.trim().to_owned()
}

// ---------------------------------------------------------------------------
// Bash pool
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bash_pool_reuses_one_member_across_calls() {
    let dir = temp_pool_dir("bash-reuse");
    // The pool owns the spawner; keep a shared handle to read the count.
    let spawner = Arc::new(CountingSpawner::default());
    let pool = std::sync::Arc::new(ShellPool::new(Arc::clone(&spawner) as Arc<dyn MemberSpawn>));
    let program = bash_program();
    for index in 0..5 {
        let outcome = pool
            .run_test(
                ShellProtocol::Bash,
                &program,
                &dir,
                &format!("echo n{index}"),
                None,
            )
            .await;
        match outcome {
            pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed {
                exit_code,
                output,
            } => {
                assert_eq!(exit_code, 0);
                assert_eq!(trimmed(&output), format!("n{index}"));
                // The sentinel must never leak into the capture.
                assert!(!output.contains('\x1e'));
            }
            other => panic!("command {index} did not complete: {other:?}"),
        }
    }
    assert_eq!(
        spawner.count.load(Ordering::SeqCst),
        1,
        "N calls must spawn exactly one persistent member"
    );
    let _ = dir;
}

#[tokio::test]
async fn bash_pool_cwd_matches_fresh_shell_semantics() {
    // Upstream spawns a fresh shell per call at the session cwd: a `cd`
    // inside one command must NOT persist into the next call.
    let dir = temp_pool_dir("bash-cwd");
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).expect("create sub dir");
    let spawner = Arc::new(CountingSpawner::default());
    let pool = std::sync::Arc::new(ShellPool::new(Arc::clone(&spawner) as Arc<dyn MemberSpawn>));
    let program = bash_program();

    let first = pool
        .run_test(ShellProtocol::Bash, &program, &dir, "cd sub", None)
        .await;
    assert!(matches!(
        first,
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed { exit_code: 0, .. }
    ));

    let second = pool
        .run_test(
            ShellProtocol::Bash,
            &program,
            &dir,
            "basename \"$PWD\"",
            None,
        )
        .await;
    match second {
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed {
            exit_code,
            output,
        } => {
            assert_eq!(exit_code, 0);
            assert_eq!(
                trimmed(&output),
                dir.file_name().unwrap().to_string_lossy(),
                "cd side effects must not persist across calls (upstream fresh-shell behavior)"
            );
        }
        other => panic!("pwd command did not complete: {other:?}"),
    }
}

#[tokio::test]
async fn bash_pool_isolates_variable_pollution() {
    // The subshell boundary must block exports/functions/options from
    // leaking into the next call (fresh-shell behavior upstream).
    let dir = temp_pool_dir("bash-pollution");
    let spawner = Arc::new(CountingSpawner::default());
    let pool = std::sync::Arc::new(ShellPool::new(Arc::clone(&spawner) as Arc<dyn MemberSpawn>));
    let program = bash_program();

    let first = pool
        .run_test(
            ShellProtocol::Bash,
            &program,
            &dir,
            "export PIR_POOL_LEAK=1 && echo set",
            None,
        )
        .await;
    match first {
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed {
            exit_code,
            output,
        } => {
            assert_eq!(exit_code, 0);
            assert_eq!(trimmed(&output), "set");
        }
        other => panic!("export command did not complete: {other:?}"),
    }

    let second = pool
        .run_test(
            ShellProtocol::Bash,
            &program,
            &dir,
            "echo ${PIR_POOL_LEAK:-clean}",
            None,
        )
        .await;
    match second {
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed {
            exit_code,
            output,
        } => {
            assert_eq!(exit_code, 0);
            assert_eq!(
                trimmed(&output),
                "clean",
                "export must not leak across calls"
            );
        }
        other => panic!("leak probe did not complete: {other:?}"),
    }

    // A failed command must not poison the member either.
    let failed = pool
        .run_test(ShellProtocol::Bash, &program, &dir, "false", None)
        .await;
    assert!(matches!(
        failed,
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed { exit_code: 1, .. }
    ));
    let next = pool
        .run_test(ShellProtocol::Bash, &program, &dir, "echo ok", None)
        .await;
    match next {
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed {
            exit_code,
            output,
        } => {
            assert_eq!(exit_code, 0);
            assert_eq!(trimmed(&output), "ok");
        }
        other => panic!("post-failure command did not complete: {other:?}"),
    }
}

#[tokio::test]
async fn bash_pool_exit_codes_streams_and_empty_command() {
    let dir = temp_pool_dir("bash-exit");
    let spawner = Arc::new(CountingSpawner::default());
    let pool = std::sync::Arc::new(ShellPool::new(Arc::clone(&spawner) as Arc<dyn MemberSpawn>));
    let program = bash_program();

    // Non-zero exit code propagates; stdout+stderr both captured.
    let outcome = pool
        .run_test(
            ShellProtocol::Bash,
            &program,
            &dir,
            "echo hello; echo oops >&2; exit 7",
            None,
        )
        .await;
    match outcome {
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed {
            exit_code,
            output,
        } => {
            assert_eq!(exit_code, 7);
            assert!(output.contains("hello"), "stdout captured: {output:?}");
            assert!(output.contains("oops"), "stderr captured: {output:?}");
            assert!(!output.contains('\x1e'), "sentinel must not leak");
        }
        other => panic!("exit-7 command did not complete: {other:?}"),
    }

    // Empty command: upstream `bash -c ""` exits 0 with no output.
    let empty = pool
        .run_test(ShellProtocol::Bash, &program, &dir, "", None)
        .await;
    assert!(matches!(
        empty,
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed { exit_code: 0, .. }
    ));
}

#[tokio::test]
async fn bash_pool_timeout_kills_member_and_respawns() {
    let dir = temp_pool_dir("bash-timeout");
    let spawner = Arc::new(CountingSpawner::default());
    let pool = std::sync::Arc::new(ShellPool::new(Arc::clone(&spawner) as Arc<dyn MemberSpawn>));
    let program = bash_program();

    let hung = pool
        .run_test(ShellProtocol::Bash, &program, &dir, "sleep 30", Some(0.4))
        .await;
    assert!(
        matches!(
            hung,
            pir::coding_agent::tools::shell_pool::PooledTestOutcome::TimedOut
        ),
        "hung command must report the timeout outcome"
    );

    // The next call respawns a fresh member and works normally.
    let next = pool
        .run_test(
            ShellProtocol::Bash,
            &program,
            &dir,
            "echo after-timeout",
            None,
        )
        .await;
    match next {
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed {
            exit_code,
            output,
        } => {
            assert_eq!(exit_code, 0);
            assert_eq!(trimmed(&output), "after-timeout");
        }
        other => panic!("post-timeout command did not complete: {other:?}"),
    }
    assert_eq!(
        spawner.count.load(Ordering::SeqCst),
        2,
        "timeout kills the member; the next call respawns"
    );
}

/// A command whose output passes the 64 MiB channel-file cap must still run to
/// completion: the real exit code and the real tail survive, and the cap is a
/// truncate+spill boundary, not a terminal protocol loss. `yes | head` writes
/// the burst faster than one drain tick, so the size probe sees a >64 MiB file
/// (the exact shape that used to kill the member and report "Command
/// terminated without an exit code").
#[tokio::test]
async fn bash_pool_runs_past_the_channel_cap_and_keeps_exit_code() {
    let dir = temp_pool_dir("bash-over-cap");
    let spawner = Arc::new(CountingSpawner::default());
    let pool = std::sync::Arc::new(ShellPool::new(Arc::clone(&spawner) as Arc<dyn MemberSpawn>));
    let program = bash_program();

    let outcome = pool
        .run_test(
            ShellProtocol::Bash,
            &program,
            &dir,
            // 70 MB (> the 64 MiB cap), a marker line, then a non-zero exit:
            // the marker proves the call waited for the real end of the
            // stream, the code proves the sentinel (not a kill) decided it.
            "yes 0123456789abcdef | head -c 70000000; echo; echo TAIL-MARKER; exit 7",
            None,
        )
        .await;
    match outcome {
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed {
            exit_code,
            output,
        } => {
            assert_eq!(exit_code, 7, "the real exit code must survive the cap");
            assert!(
                output.contains("TAIL-MARKER"),
                "the tail written AFTER the cap must be captured (len {})",
                output.len()
            );
            assert!(
                !output.contains("terminated without an exit code"),
                "the cap must never be reported as a terminated run"
            );
        }
        other => panic!("an over-cap command must complete with its real exit code, got {other:?}"),
    }
    // The member was not killed by the cap, so the slot still serves calls.
    let next = pool
        .run_test(ShellProtocol::Bash, &program, &dir, "echo after-cap", None)
        .await;
    assert!(matches!(
        next,
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed { exit_code: 0, .. }
    ));
    assert_eq!(
        spawner.count.load(Ordering::SeqCst),
        1,
        "the over-cap call must not terminate the member"
    );
}

/// Tool-level shape of the same guarantee — the message the model sees. A
/// >64 MiB run on the pooled default path must come back as a completed run
/// with the shared truncation notice (`details.truncation`, plus the spill
/// path or the honest spill failure), never as "Command terminated without an
/// exit code" (the string `finalize_shell_result` emits when there is no exit
/// code, i.e. the pool killed the member at the cap).
#[tokio::test]
async fn bash_tool_past_the_channel_cap_reports_truncation_not_a_kill() {
    use pir::agent::tool_execution::{ToolContext, ToolRegistry};
    use pir::coding_agent::register_core_tools;

    // The pinned default is on; a local settings file could turn the pool off
    // (this test drives the global pool, so it must skip rather than lie).
    if !pir::config::settings::current_shell_prefs().pool {
        return;
    }
    let dir = temp_pool_dir("bash-tool-over-cap");
    let mut registry = ToolRegistry::new();
    register_core_tools(&mut registry);
    let context = ToolContext::new(dir.clone());
    let result = registry
        .get("bash")
        .expect("bash tool registered")
        .run(
            &serde_json::json!({
                "command": "yes 0123456789abcdef | head -c 70000000; echo; echo TAIL-MARKER",
                // Explicit, generous deadline: this test verifies the CAP
                // boundary, not the settings default (`tools.commandTimeoutMs`,
                // 120 s). Without it, a loaded machine turns a slow 70 MB
                // stream into `Command timed out ...`, which is a different
                // failure the assertions below would misread.
                "timeout": 600
            }),
            &context,
        )
        .await;
    assert!(
        !result.content.contains("terminated without an exit code"),
        "the cap must never surface as a terminated run: {}",
        result.content
    );
    assert!(
        !result.is_error,
        "exit 0 must stay a successful result: {}",
        result.content
    );
    assert!(
        result.content.contains("TAIL-MARKER"),
        "the tail written AFTER the cap must reach the model: {}",
        result.content
    );
    let details = result.details.expect("truncated run must carry details");
    assert_eq!(
        details["truncation"]["truncated"],
        serde_json::json!(true),
        "truncation must be machine-readable: {details}"
    );
    assert!(
        details.get("fullOutputPath").is_some() || details.get("fullOutputError").is_some(),
        "the full-output file must be a spill path or an honest failure: {details}"
    );
}

#[tokio::test]
async fn bash_pool_falls_back_when_spawn_fails() {
    let dir = temp_pool_dir("bash-fallback");
    let pool = std::sync::Arc::new(ShellPool::new(Arc::new(FailingSpawner)));
    let program = bash_program();
    let outcome = pool
        .run_test(ShellProtocol::Bash, &program, &dir, "echo anything", None)
        .await;
    assert!(
        matches!(
            outcome,
            pir::coding_agent::tools::shell_pool::PooledTestOutcome::Lost
        ),
        "spawn failure must surface as the fallback outcome"
    );
}

#[tokio::test]
async fn bash_pool_recovers_after_transient_spawn_failure() {
    let dir = temp_pool_dir("bash-recover");
    let spawner = Arc::new(RecoveringSpawner {
        count: AtomicUsize::new(0),
    });
    let pool = std::sync::Arc::new(ShellPool::new(Arc::clone(&spawner) as Arc<dyn MemberSpawn>));
    let program = bash_program();

    let first = pool
        .run_test(ShellProtocol::Bash, &program, &dir, "echo one", None)
        .await;
    assert!(matches!(
        first,
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Lost
    ));
    let second = pool
        .run_test(ShellProtocol::Bash, &program, &dir, "echo two", None)
        .await;
    match second {
        pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed {
            exit_code,
            output,
        } => {
            assert_eq!(exit_code, 0);
            assert_eq!(trimmed(&output), "two");
        }
        other => panic!("recovery command did not complete: {other:?}"),
    }
    assert_eq!(spawner.count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn bash_pool_concurrent_calls_serialize_on_one_member() {
    let dir = temp_pool_dir("bash-concurrent");
    let spawner = Arc::new(CountingSpawner::default());
    let pool = std::sync::Arc::new(ShellPool::new(Arc::clone(&spawner) as Arc<dyn MemberSpawn>));
    let program = bash_program();

    let mut handles = Vec::new();
    for index in 0..4 {
        let pool = Arc::clone(&pool);
        let program = program.clone();
        let dir = dir.clone();
        handles.push(tokio::spawn(async move {
            pool.run_test(
                ShellProtocol::Bash,
                &program,
                &dir,
                &format!("echo c{index}"),
                None,
            )
            .await
        }));
    }
    for (index, handle) in handles.into_iter().enumerate() {
        match handle.await.expect("task join") {
            pir::coding_agent::tools::shell_pool::PooledTestOutcome::Completed {
                exit_code,
                output,
            } => {
                assert_eq!(exit_code, 0);
                assert_eq!(trimmed(&output), format!("c{index}"));
            }
            other => panic!("concurrent command {index} did not complete: {other:?}"),
        }
    }
    assert_eq!(
        spawner.count.load(Ordering::SeqCst),
        1,
        "concurrent calls queue on the single member (bash is Sequential upstream)"
    );
}

/// Dispatch liveness: a call queued behind a busy member must not wait
/// forever for the member mutex. It gives up after the pool's dispatch window
/// and reports "not usable", so the tool starts the command on a fresh
/// per-call shell instead of stalling invisibly (the measured
/// accepted-but-never-started gap).
#[tokio::test]
async fn dispatch_behind_a_busy_member_times_out_and_falls_back() {
    let dir = temp_pool_dir("dispatch-liveness");
    let pool = std::sync::Arc::new(ShellPool::new(Arc::new(CountingSpawner::default())));
    let program = bash_program();
    let marker = dir.join("holder-running");
    let holder_command = format!(
        "touch '{}'; sleep 30",
        marker.to_string_lossy().replace('\\', "/")
    );
    let holder = {
        let pool = Arc::clone(&pool);
        let dir = dir.clone();
        let program = program.clone();
        tokio::spawn(async move {
            pool.run_test(ShellProtocol::Bash, &program, &dir, &holder_command, None)
                .await
        })
    };
    let mut running = false;
    for _ in 0..600 {
        if marker.exists() {
            running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(running, "the holder command never started");

    let started = Instant::now();
    let outcome = pool
        .run_test(
            ShellProtocol::Bash,
            &program,
            &dir,
            "echo second",
            Some(60.0),
        )
        .await;
    let elapsed = started.elapsed();

    assert!(
        matches!(
            outcome,
            pir::coding_agent::tools::shell_pool::PooledTestOutcome::Lost
        ),
        "the queued call reports the pool unusable instead of blocking: {outcome:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(15),
        "the dispatch-liveness window bounded the wait (elapsed {elapsed:?})"
    );

    holder.abort();
}

// ---------------------------------------------------------------------------
// Private channel directory names (orphan-sweep identity parsing)
// ---------------------------------------------------------------------------

/// Only `pir-pool-<pid>-<start-token>-<random>` and the legacy
/// `pir-pool-<pid>-<random>` shapes carry a reclaimable owner. Anything else
/// (zero/absent pid, empty token, extra fields) must parse to `None` so the
/// orphan sweep never deletes a directory it cannot attribute.
#[test]
fn private_channel_dir_identity_accepts_only_known_shapes() {
    use pir::coding_agent::tools::shell_pool::private_dir_identity;

    assert_eq!(private_dir_identity("pir-pool-42-random"), Some((42, None)));
    assert_eq!(
        private_dir_identity("pir-pool-42-123-random"),
        Some((42, Some(123)))
    );
    for name in [
        "pir-pool-0-random",
        "pir-pool-nope-random",
        "pir-pool-42",
        "pir-pool-42--random",
        "pir-pool-42-123-",
        "pir-pool-42-123-random-extra",
    ] {
        assert_eq!(private_dir_identity(name), None, "{name}");
    }
}

/// A channel directory that is merely **gone** is not tampering: the
/// classification reports `vanished`, so a drain keeps the already-open channel
/// (and the call's exit code) instead of killing the member. A path that exists
/// but no longer has the private shape must still report `changed`, which is
/// the fatal case.
#[test]
fn channel_directory_state_separates_vanished_from_changed() {
    use pir::coding_agent::tools::shell_pool::{
        channel_directory_state_for_tests, create_channel_probe_for_tests,
        validate_channel_directory_for_tests,
    };

    let root = temp_pool_dir("state");
    let dir = root.join("channel");
    assert!(
        create_channel_probe_for_tests(&dir),
        "private channel directory must be creatable"
    );
    assert_eq!(channel_directory_state_for_tests(&dir), "intact");
    assert!(validate_channel_directory_for_tests(&dir));

    std::fs::remove_dir(&dir).expect("remove empty private channel directory");
    assert_eq!(
        channel_directory_state_for_tests(&dir),
        "vanished",
        "a missing channel directory is not tampering (the open handle still drains)"
    );

    // A plain directory (default DACL/mode: no deny-list ACE, not 0o300) is a
    // path this process must never adopt.
    std::fs::create_dir(&dir).expect("plain directory");
    assert_eq!(channel_directory_state_for_tests(&dir), "changed");
    let _ = std::fs::remove_dir_all(&root);
}

/// The one-retry rule behind `channel_directory_state`: a transient platform
/// probe failure is retried exactly once, a probe that is still transient after
/// the retry fails closed as `changed`, and `intact`/`vanished`/`changed` never
/// retry.
#[test]
fn transient_probe_failure_is_retried_once_before_failing_closed() {
    use pir::coding_agent::tools::shell_pool::channel_state_with_retry_for_tests;

    // Probe script: 0=intact, 1=vanished, 2=changed, 3=transient.
    assert_eq!(channel_state_with_retry_for_tests(&[3, 0]), "intact");
    assert_eq!(channel_state_with_retry_for_tests(&[3, 3]), "changed");
    assert_eq!(channel_state_with_retry_for_tests(&[0]), "intact");
    assert_eq!(channel_state_with_retry_for_tests(&[1]), "vanished");
    assert_eq!(channel_state_with_retry_for_tests(&[2, 0]), "changed");
}
