use super::*;

// ---------------------------------------------------------------------------
// Member lifecycle
// ---------------------------------------------------------------------------

/// One spawned persistent shell member — the product of the injectable
/// [`MemberSpawn`] seam. Construct with [`SpawnedMember::from_child`].
pub struct SpawnedMember {
    pub(in crate::coding_agent::tools) child: tokio::process::Child,
    pub(in crate::coding_agent::tools) stdin: tokio::process::ChildStdin,
    pub(in crate::coding_agent::tools) tree_kill: ProcessTreeKill,
    /// An opaque member tag for logs and diagnostics. It is deliberately NOT
    /// a sentinel secret: the completion nonce is generated per invocation
    /// (see [`compose_bash_script`]), so nothing shared across commands can be
    /// used to forge a completion.
    pub(in crate::coding_agent::tools) token: String,
    /// Whether the child is the embedded shell (`pir __brush`), which changes
    /// how the command script spells its null device on Windows.
    pub(in crate::coding_agent::tools) embedded: bool,
}

impl SpawnedMember {
    /// Attach the process-tree kill handle to a freshly spawned persistent
    /// shell child. `token` is the member's diagnostic tag (not a sentinel
    /// secret — see the field docs). The job carries kill-on-close: a pooled
    /// member is pool plumbing that must die with the process (per-call spawns
    /// keep the leave-backgrounded semantics via `ProcessTreeKill::attach`
    /// instead).
    pub fn from_child(
        child: tokio::process::Child,
        stdin: tokio::process::ChildStdin,
        token: String,
    ) -> Self {
        Self::from_child_with_embedded(child, stdin, token, false)
    }

    /// [`SpawnedMember::from_child`] for the embedded shell member: the flag
    /// selects the null-device spelling its command scripts use.
    pub fn from_child_with_embedded(
        child: tokio::process::Child,
        stdin: tokio::process::ChildStdin,
        token: String,
        embedded: bool,
    ) -> Self {
        let tree_kill = ProcessTreeKill::attach_for_pool(&child);
        Self {
            child,
            stdin,
            tree_kill,
            token,
            embedded,
        }
    }
}

/// The member-spawn seam: production spawns a real persistent shell; tests
/// inject a counting wrapper to observe spawn counts and failure modes.
pub trait MemberSpawn: Send + Sync + 'static {
    fn spawn(
        &self,
        protocol: ShellProtocol,
        program: &str,
        cwd: &Path,
    ) -> Result<SpawnedMember, String>;
}

pub(in crate::coding_agent::tools) struct RealSpawner;

/// The program (and `PATH` fixup) a member is actually spawned with: the
/// shared [`shell_spawn_target`] rules, with the pool's debug log.
///
/// A Git-for-Windows `bin\bash.exe` is a launcher/shim, not the MSYS bash: a
/// member spawned through it is a non-MSYS process, which was measured to
/// defeat every tree-kill mechanism (no MSYS identity for the subtree sweep,
/// descendants escaping the Job Object, stale Windows PPIDs for
/// `taskkill /T`) — an aborted or timed-out command then keeps running. The
/// member is therefore spawned with the real MSYS bash. Every other shell is
/// used verbatim.
pub(in crate::coding_agent::tools) fn member_spawn_target(
    program: &str,
) -> (String, Option<String>) {
    let target = shell_spawn_target(program);
    if target.1.is_some() {
        tracing::debug!(
            target: "pir::shell_pool",
            program,
            real = %target.0,
            "shell pool: spawning the real MSYS bash instead of the launcher shim"
        );
    }
    target
}

/// Resolve the program a bash member is actually spawned with. `resolve_shell_config`
/// already prefers an installed Git Bash (it carries coreutils/PATH); when it
/// fell back to the embedded shell (`pir __brush`), the pooled member must use
/// that same embedded program. `shellPath` always wins. The boolean is `true`
/// when the embedded program was chosen (the spawn arguments differ:
/// `__brush`).
pub(in crate::coding_agent::tools) fn resolve_member_program(program: &str) -> (String, bool) {
    #[cfg(feature = "brush")]
    {
        let prefs = crate::config::settings::current_shell_prefs();
        if prefs.shell_path.is_none() {
            if let Some(embedded) = crate::shell_embed::embedded_shell_program() {
                if program == embedded {
                    tracing::debug!(
                        target: "pir::shell_pool",
                        embedded = %embedded,
                        "shell pool: using the embedded brush shell for the bash member"
                    );
                    return (embedded, true);
                }
            }
        }
    }
    (program.to_owned(), false)
}

impl MemberSpawn for RealSpawner {
    fn spawn(
        &self,
        _protocol: ShellProtocol,
        program: &str,
        _cwd: &Path,
    ) -> Result<SpawnedMember, String> {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let (member_program, embedded) = resolve_member_program(program);
        let (spawn_program, spawn_path) = if embedded {
            // The embedded program is this very executable: the MSYS shim
            // rules do not apply.
            (member_program, None)
        } else {
            member_spawn_target(&member_program)
        };
        let mut spawn = tokio::process::Command::new(&spawn_program);
        // `PIR_BIN` + the binary's directory prepended to `PATH` (the same
        // rule the per-call spawn applies), so `pir grep|sed …` works
        // inside a pooled command. An MSYS shim PATH override is the base
        // that gets the prefix, never something we replace — and both that
        // base and an ambient PATH inherited from a pir launched in Git Bash
        // are POSIX-spelled, so the prepend uses the POSIX dialect. A
        // native-spelled entry joined with `;` onto a `:` list is a hybrid
        // MSYS cannot convert, which breaks native→native command resolution
        // inside the member (PIR-BIN-076).
        crate::coding_agent::tools::bash::apply_pir_bin_env(
            &mut spawn,
            spawn_path.as_deref(),
            crate::coding_agent::tools::bash::PathDialect::Posix,
        );
        spawn
            .args(member_args_for(embedded))
            // Spawn the member in a neutral directory, NOT the first call's
            // cwd: the member outlives the call, and on Windows a directory
            // that is any live process's current directory cannot be deleted
            // or renamed. Upstream never pins one either (its fresh shells
            // exit right after the call); every command still runs at the
            // call's cwd via the composed script's cd/Set-Location.
            .current_dir(std::env::temp_dir())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        apply_tree_kill_spawn_attributes(&mut spawn);
        let mut child = spawn.spawn().map_err(|error| error.to_string())?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "stdin pipe unavailable".to_owned())?;
        if child.stdout.is_none() || child.stderr.is_none() {
            return Err("output pipe unavailable".to_owned());
        }
        Ok(SpawnedMember::from_child_with_embedded(
            child, stdin, token, embedded,
        ))
    }
}

pub(in crate::coding_agent::tools) struct PoolMember {
    pub(in crate::coding_agent::tools) child: tokio::process::Child,
    /// The member's root pid, captured at spawn.
    ///
    /// `Child::id()` is not a reliable source here: `Child::wait()` moves the
    /// inner child into its `Done` state and `id()` then returns `None`
    /// forever (tokio 1.x). The select loop waits on `child.wait()` to notice
    /// the member dying, so by the time the cleanup path runs, `id()` is
    /// already gone — which silently skipped the Unix process-group kill and
    /// left the member's descendants running after the tool reported the call
    /// lost (JOBS-2). The pid is therefore taken once at spawn and kept.
    pub(in crate::coding_agent::tools) root_pid: Option<u32>,
    pub(in crate::coding_agent::tools) stdin: tokio::process::ChildStdin,
    pub(in crate::coding_agent::tools) tree_kill: ProcessTreeKill,
    /// The member runs the embedded shell (see [`SpawnedMember`]).
    pub(in crate::coding_agent::tools) embedded: bool,
    pub(in crate::coding_agent::tools) gate: Arc<Gate>,
    /// Reader tasks; they end at pipe EOF (i.e. when the member dies).
    pub(in crate::coding_agent::tools) _readers:
        (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>),
}

impl PoolMember {
    pub(in crate::coding_agent::tools) fn new(spawned: SpawnedMember) -> Self {
        let SpawnedMember {
            mut child,
            stdin,
            tree_kill,
            // The member tag is a diagnostic label only; no sentinel secret
            // lives on the member (each invocation generates its own).
            token: member_tag,
            embedded,
        } = spawned;
        tracing::debug!(
            target: "pir::shell_pool",
            member = %member_tag,
            pid = child.id().unwrap_or_default(),
            "shell pool: member started"
        );
        // Capture the root pid while the child is still running: `wait()` will
        // clear it (see `root_pid`).
        let root_pid = child.id();
        let gate = Arc::new(Gate {
            active: Mutex::new(None),
        });
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let gate_out = Arc::clone(&gate);
        let out_task = tokio::spawn(async move {
            if let Some(mut pipe) = stdout {
                let mut buf = [0u8; 8192];
                loop {
                    match pipe.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => gate_out.feed_stdout(&buf[..n]),
                    }
                }
            }
            gate_out.on_stdout_eof();
        });
        let gate_err = Arc::clone(&gate);
        let err_task = tokio::spawn(async move {
            if let Some(mut pipe) = stderr {
                let mut buf = [0u8; 8192];
                loop {
                    match pipe.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => gate_err.feed_stderr(&buf[..n]),
                    }
                }
            }
        });
        Self {
            child,
            root_pid,
            stdin,
            tree_kill,
            embedded,
            gate,
            _readers: (out_task, err_task),
        }
    }

    /// Kill the member's whole descendant tree (upstream `killProcessTree`).
    /// The MSYS sweep runs BEFORE the root kill (the walk needs the root's
    /// process-table entry), and it is SYNCHRONOUS: the helper-process spawns
    /// block here while the member-slot guard is held (measured 150-300 ms
    /// idle, seconds under load). Callers must not assume this returns
    /// immediately; the block happens only on the abort/timeout path.
    ///
    /// The tree kill uses the pid captured at spawn, never `child.id()`: the
    /// lost-member path reaches here after `Child::wait()` already resolved
    /// the child, and `id()` returns `None` from then on. Using it there
    /// skipped the Unix `killpg` entirely and left the command's descendants
    /// alive (JOBS-2). `start_kill` still covers the root itself when the pid
    /// was never available.
    pub(in crate::coding_agent::tools) fn terminate(&mut self) {
        if let Some(pid) = self.root_pid {
            self.tree_kill.terminate(pid);
        }
        let _ = self.child.start_kill();
    }
}

pub(in crate::coding_agent::tools) struct Entry {
    pub(in crate::coding_agent::tools) member: PoolMember,
    pub(in crate::coding_agent::tools) program: String,
}

/// The outcome of one pooled command.
pub(in crate::coding_agent::tools) enum ProtocolOutcome {
    /// Sentinel received; `rc` is the command's exit code (the bash
    /// subshell's `$?`, signal deaths already mapped to 128+signal by bash).
    Completed { rc: i64, capture: Capture },
    /// The abort signal fired: member killed, next call respawns.
    Aborted { capture: Capture },
    /// The deadline expired: member killed, next call respawns.
    TimedOut { capture: Capture },
    /// The command script could not be written at all (zero bytes reached the
    /// member / stdin broken before the first byte): no command was
    /// dispatched, so the caller may safely fall back to the per-call spawn
    /// path. A *partial* write is never reported as `Lost` — see
    /// [`ProtocolOutcome::LostAfterWrite`].
    Lost,
    /// Sentinel protocol lost after bytes of the command script were handed to
    /// the member (or the member died mid-command): the command may have run
    /// (and produced side effects), so the caller must NOT replay it.
    /// `capture` holds whatever output arrived before the loss; the caller
    /// reports it as a terminated run.
    ///
    /// This is terminal for every shell kind. Only a zero-byte failed write
    /// (`Lost`) may fall back, so a lost pool member can never replay side
    /// effects.
    LostAfterWrite { capture: Capture },
}

pub(in crate::coding_agent::tools) enum PoolWait {
    Completed(i64),
    Lost,
    Aborted,
    Deadline,
    /// The CALLER's `execute` future was dropped while the pool task was
    /// still running (task abort / host teardown — e.g. the TUI aborting its
    /// prompt task without arming the session abort signal). The pool task
    /// detaches, so it must not keep holding the member slot until the
    /// command finishes naturally; it tears the member down like an abort.
    CallerGone,
}

/// Caller-life link for one pooled command: the sender lives in a local of
/// the `execute` future, the receiver rides into the spawned `execute_local`
/// task and is polled in its wait loop.
///
/// When the caller's future is dropped mid-await (no code in `execute` runs —
/// but every local of the future is dropped, so this guard's `Drop` fires),
/// the oneshot closes and `execute_local` treats the channel as caller-gone:
/// it kills the member, releases the slot, and exits instead of wedging the
/// slot for the natural lifetime of the command (potentially forever for
/// `sleep 100000`). On the normal path the sender drops after the pool task
/// already returned, so the closed channel is never observed.
pub(in crate::coding_agent::tools) struct CallerLink {
    pub(in crate::coding_agent::tools) _sender: oneshot::Sender<()>,
}

impl Drop for CallerLink {
    fn drop(&mut self) {
        // Dropping the oneshot sender is the signal itself: the receiver
        // resolves (or is already terminated). Nothing to send.
    }
}

/// The shell process pool: one persistent bash member, serialized behind its
/// mutex. (The PowerShell member was removed from the product — see the
/// module docs.)
pub struct ShellPool {
    pub(in crate::coding_agent::tools) spawner: Arc<dyn MemberSpawn>,
    pub(in crate::coding_agent::tools) bash: tokio::sync::Mutex<Option<Entry>>,
    /// This pool's private channel directory (see [`ChannelDir`]).
    pub(in crate::coding_agent::tools) channel_dir: Arc<ChannelDir>,
}

pub(in crate::coding_agent::tools) static GLOBAL_POOL: OnceLock<Arc<ShellPool>> = OnceLock::new();

/// The process-wide pool used by the shell tools. Arc so the execute hop can
/// move a handle onto the pool runtime (`self: &Arc<Self>` receivers).
pub(in crate::coding_agent::tools) fn global() -> &'static Arc<ShellPool> {
    GLOBAL_POOL.get_or_init(|| {
        Arc::new(ShellPool::with_channel_dir(
            Arc::new(RealSpawner),
            global_channel_dir(),
        ))
    })
}

/// The pool's OWN IO runtime: every member (child process, pipes, reader
/// tasks) lives here for the whole process lifetime.
///
/// A pooled member's pipes are tokio IO objects bound to the runtime that
/// first registers them, and a tokio runtime drop waits on their in-flight
/// blocking reads. A global pool whose members are created lazily under
/// whatever runtime called first — a short-lived per-test tokio runtime,
/// or a host like the TUI that runs several single-thread runtimes — hangs
/// cross-runtime IO and teardown. One dedicated reactor removes the problem
/// structurally: member IO never leaves it, and the runtime never drops.
/// `None` (construction failure) disables the pool; callers fall back to the
/// per-call spawn path.
pub(in crate::coding_agent::tools) static POOL_RUNTIME: OnceLock<Option<tokio::runtime::Runtime>> =
    OnceLock::new();

pub(in crate::coding_agent::tools) fn pool_runtime() -> Option<&'static tokio::runtime::Runtime> {
    POOL_RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .thread_name("pir-shell-pool")
                .build()
                .ok()
        })
        .as_ref()
}

/// The borrowed per-call inputs of one pooled command.
pub(in crate::coding_agent::tools) struct PoolCommand<'a> {
    pub(in crate::coding_agent::tools) protocol: ShellProtocol,
    pub(in crate::coding_agent::tools) program: &'a str,
    pub(in crate::coding_agent::tools) cwd: &'a Path,
    pub(in crate::coding_agent::tools) command: &'a str,
    pub(in crate::coding_agent::tools) session_env: Option<&'a ToolSessionEnv>,
    pub(in crate::coding_agent::tools) keep: usize,
    pub(in crate::coding_agent::tools) timeout_secs: Option<f64>,
    pub(in crate::coding_agent::tools) signal: Option<&'a AbortSignal>,
    pub(in crate::coding_agent::tools) on_update: Option<&'a ToolUpdateFn>,
}

/// The owned form of [`PoolCommand`] handed to the pool-runtime task.
pub(in crate::coding_agent::tools) struct PoolCommandOwned {
    pub(in crate::coding_agent::tools) protocol: ShellProtocol,
    pub(in crate::coding_agent::tools) program: String,
    pub(in crate::coding_agent::tools) cwd: std::path::PathBuf,
    pub(in crate::coding_agent::tools) command: String,
    pub(in crate::coding_agent::tools) session_env: Option<ToolSessionEnv>,
    pub(in crate::coding_agent::tools) keep: usize,
    pub(in crate::coding_agent::tools) timeout_secs: Option<f64>,
    pub(in crate::coding_agent::tools) signal: Option<AbortSignal>,
    pub(in crate::coding_agent::tools) on_update: Option<ToolUpdateFn>,
}

/// Drain one invocation's channel to the end of what the command wrote.
///
/// [`OutputChannel::drain`] copies at most [`OUTPUT_FILE_MAX_BYTES`] per pass
/// on purpose: one wait-loop tick must stay finite so the abort, deadline and
/// caller-gone arms keep being served while the command may still run. The
/// FINAL flush is different — it runs after the sentinel, i.e. after the
/// command subshell exited, and there is nothing left to serve — so a single
/// budgeted pass is not enough. When the wait loop's ticks were starved (it
/// shares the pool runtime's single worker with every other pool call, and a
/// synchronous member teardown there blocks that worker for seconds under
/// load), the whole burst is still unread and one budgeted pass would report
/// `Completed` with exactly the cap captured and the tail silently dropped.
///
/// The target is the channel size at this instant: the command is done, so
/// that is everything it wrote. A background writer that appends to the
/// (already finished) call's file afterwards is not chased — the file is
/// unlinked with the call anyway. A compromised channel (a drain that found
/// the directory no longer private) stops the loop: `drain` refuses to read
/// and the capture keeps only the trustworthy prefix.
fn drain_channel_to_end(output: &mut OutputChannel, capture: &Capture) {
    let target = std::fs::metadata(output.path())
        .map(|metadata| metadata.len())
        .unwrap_or(u64::MAX);
    loop {
        let before = output.read_bytes;
        output.drain(capture);
        // No progress means EOF (or a compromised channel); the next pass
        // would copy nothing.
        if output.read_bytes == before || output.read_bytes >= target {
            break;
        }
    }
}

impl ShellPool {
    pub fn new(spawner: Arc<dyn MemberSpawn>) -> Self {
        Self::with_channel_dir(spawner, Arc::new(ChannelDir::process_default()))
    }

    pub(in crate::coding_agent::tools) fn with_channel_dir(
        spawner: Arc<dyn MemberSpawn>,
        dir: Arc<ChannelDir>,
    ) -> Self {
        Self {
            spawner,
            bash: tokio::sync::Mutex::new(None),
            channel_dir: dir,
        }
    }

    /// Test seam: a pool whose channel directory lives at `path`. Production
    /// pools always use their own process path (see [`channel_directory`]);
    /// this lets a security test pre-create a suspicious path (the CL16
    /// lifecycle attack) without touching the real channel directory shared
    /// by every other test in the same binary.
    #[doc(hidden)]
    pub fn with_channel_directory_for_tests(spawner: Arc<dyn MemberSpawn>, path: PathBuf) -> Self {
        Self::with_channel_dir(spawner, Arc::new(ChannelDir::at(path)))
    }

    /// Test seam: how many times this pool's channel directory was refused as
    /// suspicious (pre-existing path or mid-call tampering).
    #[doc(hidden)]
    pub fn channel_directory_rejections_for_tests(&self) -> u64 {
        self.channel_dir
            .rejections
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Test seam: release the cached member, if any.
    ///
    /// A pool keeps its member alive by design (that is what makes the second
    /// call cheap), and the member is only reaped when the `Arc<ShellPool>`
    /// that holds it drops. A test that builds its own pool therefore leaves a
    /// live shell process for the rest of the test binary's life, and under
    /// nextest the *harness* process then has to be waited on: whichever test
    /// happens to be scheduled last inherits that wait and can hold the shard
    /// to its timeout even though its own body finished. Calling this at the
    /// end of such a test hands the slot back deterministically instead of
    /// relying on where the scheduler put it.
    ///
    /// Production never calls this: the process-wide pool is meant to outlive
    /// every call.
    ///
    /// Synchronous on purpose, so a `Drop` guard can call it: the slot lock is
    /// only ever held for the duration of one command, so by the time a test's
    /// body returns it is free. A contended lock means a call is still in
    /// flight, and killing its member out from under it would turn a test bug
    /// into a confusing "lost member" failure — this leaves it alone instead.
    #[doc(hidden)]
    pub fn release_member_for_tests(&self) {
        let Ok(mut slot) = self.bash.try_lock() else {
            return;
        };
        if let Some(entry) = slot.as_mut() {
            entry.member.terminate();
        }
        *slot = None;
    }

    pub(in crate::coding_agent::tools) fn slot(
        &self,
        protocol: ShellProtocol,
    ) -> &tokio::sync::Mutex<Option<Entry>> {
        match protocol {
            ShellProtocol::Bash => &self.bash,
        }
    }

    /// Idempotent get-or-start: ensure a live member for `protocol` and
    /// return its slot lock (held for the whole command — the serialization
    /// point the lazy path and the prewarm path both meet at). Respawns when
    /// no member exists or the shell program changed (settings `shellPath`).
    pub(in crate::coding_agent::tools) async fn ensure_member(
        &self,
        protocol: ShellProtocol,
        program: &str,
        cwd: &Path,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<Entry>>, String> {
        let mut slot = self.slot(protocol).lock().await;
        if slot.as_ref().is_some_and(|entry| entry.program == program) {
            return Ok(slot);
        }
        if let Some(mut old) = slot.take() {
            old.member.terminate();
        }
        let spawned = self
            .spawner
            .spawn(protocol, program, cwd)
            .map_err(|error| {
                tracing::warn!(
                    target: "pir::shell_pool",
                    error = %error,
                    "shell pool: member spawn failed; falling back to per-call spawn"
                );
                error
            })?;
        let member = PoolMember::new(spawned);
        *slot = Some(Entry {
            member,
            program: program.to_owned(),
        });
        Ok(slot)
    }

    /// Run one command through the pool. `None` means the pool is not usable
    /// for this call (runtime construction, spawn failure) and the caller
    /// must fall back to the per-call spawn path.
    ///
    /// The whole body runs on the pool's own runtime (see [`pool_runtime`]):
    /// the member's pipes belong to that reactor, so command I/O must never
    /// be polled from the caller's runtime.
    pub(in crate::coding_agent::tools) async fn execute(
        self: &Arc<Self>,
        command: PoolCommand<'_>,
    ) -> Option<ProtocolOutcome> {
        let PoolCommand {
            protocol,
            program,
            cwd,
            command,
            session_env,
            keep,
            timeout_secs,
            signal,
            on_update,
        } = command;
        let runtime = pool_runtime()?;
        let this = Arc::clone(self);
        // Caller-life link: `_caller_link` is a local of THIS future, so a
        // caller dropping the future mid-await closes the channel the pool
        // task polls (see [`CallerLink`]) — the pool task then releases its
        // member slot instead of wedging it until the command ends.
        let (caller_tx, caller_rx) = oneshot::channel::<()>();
        let _caller_link = CallerLink { _sender: caller_tx };
        runtime
            .spawn(this.clone().execute_local(
                PoolCommandOwned {
                    protocol,
                    program: program.to_owned(),
                    cwd: cwd.to_owned(),
                    command: command.to_owned(),
                    session_env: session_env.cloned(),
                    keep,
                    timeout_secs,
                    signal: signal.cloned(),
                    on_update: on_update.cloned(),
                },
                caller_rx,
            ))
            .await
            .ok()
            .flatten()
    }

    /// The execute body, polled on the pool runtime only. Owned `Arc` so the
    /// spawned future is `'static`.
    pub(in crate::coding_agent::tools) async fn execute_local(
        self: Arc<Self>,
        command: PoolCommandOwned,
        mut caller_rx: oneshot::Receiver<()>,
    ) -> Option<ProtocolOutcome> {
        let PoolCommandOwned {
            protocol,
            program,
            cwd,
            command,
            session_env,
            keep,
            timeout_secs,
            signal,
            on_update,
        } = command;
        let program = program.as_str();
        let cwd = cwd.as_path();
        let command = command.as_str();
        let capture: Capture = Arc::new(Mutex::new(ShellCapture::new(keep)));
        // An abort that already fired must not touch the pool at all: no
        // member acquisition, no command write (the command would otherwise
        // start and be killed right after).
        if signal.as_ref().is_some_and(|signal| signal.is_aborted()) {
            return Some(ProtocolOutcome::Aborted {
                capture: Arc::clone(&capture),
            });
        }
        // Dispatch-liveness guard: acquiring the member must not block the
        // call invisibly. A long-running (or wedged) pooled command holds the
        // member mutex until it finishes, and the next call would otherwise
        // wait forever *before* emitting any update or start event — the
        // measured "accepted but never started" gap. On expiry the pool
        // reports "not usable" and the tool starts the command on a fresh
        // per-call shell (the pre-pool floor), logging why.
        let mut slot = match tokio::time::timeout(
            MEMBER_DISPATCH_TIMEOUT,
            self.ensure_member(protocol, program, cwd),
        )
        .await
        {
            Ok(Ok(slot)) => slot,
            Ok(Err(_)) => return None,
            Err(_) => {
                tracing::warn!(
                    target: "pir::shell_pool",
                    timeout_ms = MEMBER_DISPATCH_TIMEOUT.as_millis() as u64,
                    "shell pool: member not acquired within the dispatch-liveness window \
                     (a long-running command is holding it); falling back to a fresh shell"
                );
                return None;
            }
        };
        // Caller dropped while the member was being spawned:
        // release the freshly started (or about-to-be-reused) member right
        // away instead of running a command nobody waits for.
        if caller_rx.is_terminated() {
            if let Some(entry) = slot.as_mut() {
                entry.member.terminate();
            }
            *slot = None;
            tracing::debug!(
                target: "pir::shell_pool",
                "shell pool: caller dropped the pool call during member setup; member released"
            );
            return None;
        }
        // The abort may have fired while this call waited for the member
        // (up to MEMBER_DISPATCH_TIMEOUT): do not write the command at all.
        // The idle member is torn down like the running-abort path so the
        // "aborted => next call respawns" invariant holds.
        if signal.as_ref().is_some_and(|signal| signal.is_aborted()) {
            if let Some(entry) = slot.as_mut() {
                entry.member.terminate();
            }
            *slot = None;
            return Some(ProtocolOutcome::Aborted { capture });
        }
        let entry = slot.as_mut()?;
        let member = &mut entry.member;
        let gate = Arc::clone(&member.gate);
        // Fresh secrets for THIS invocation only (see `compose_bash_script`):
        // nothing derived from a previous command is reused, so a command that
        // learned one nonce (or its own random rc name) cannot forge the
        // completion of any other invocation.
        let nonce = fresh_nonce();
        let command_started_at = std::time::Instant::now();

        // Initial empty snapshot (upstream emits before exec; the per-call
        // path emits at the same point after its spawn succeeded).
        if let Some(emit) = on_update.as_ref() {
            let mut initial = serde_json::Map::new();
            initial.insert("content".to_owned(), serde_json::json!([]));
            emit(serde_json::Value::Object(initial));
        }

        // Install the per-invocation output channel and scanner, then write
        // the command script. The channel is what scopes output to THIS call:
        // a background writer left by an earlier call writes into that call's
        // file, never into this capture (see [`OutputChannel`]). Creation is
        // best effort; without it the call keeps the pre-channel behavior
        // (the member's stdout is the capture channel).
        let mut output = OutputChannel::create(Arc::clone(&self.channel_dir));
        let capture_stdout = output.is_none();
        let (done_tx, mut done_rx) = oneshot::channel();
        *gate
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ActiveScan::new(
            Arc::clone(&capture),
            nonce.clone(),
            capture_stdout,
            done_tx,
        ));
        let script = compose_script(
            cwd,
            command,
            session_env.as_ref(),
            &nonce,
            member.embedded,
            output.as_ref().map(OutputChannel::path),
        );
        // Deliver the script. A failed `write_all` is NOT automatically
        // replay-safe: the write may have delivered a prefix of the script
        // before failing, and the prefix already contains the command (the
        // sentinel framing is the tail). Counting the delivered bytes makes
        // the distinction precise — zero bytes means nothing could have run
        // (safe fallback), any byte means the command may have started (a
        // terminal loss, never a replay). This closes the last replay window
        // of F14: the bash script is written through this same path, so a
        // partial write can never be reported as replay-safe.
        //
        // The delivery itself is bounded by the same caller/abort/deadline
        // gates as the wait below: a wedged member (or a full stdin pipe held
        // by a background descendant) must not hold the slot past the call's
        // deadline or consume a command after the caller/abort is gone. Once a
        // write is in flight, any of those wins is a terminal loss (a prefix
        // may have reached a shell), never a replay.
        let deadline = timeout_secs
            .map(|secs| std::time::Instant::now() + std::time::Duration::from_secs_f64(secs));
        let abort_wait = async {
            match signal.as_ref() {
                Some(signal) => signal.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(abort_wait);
        let deadline_wait = async {
            match deadline {
                Some(deadline) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(deadline_wait);
        let mut written = 0usize;
        let mut write_failed = false;
        let mut write_interrupted = false;
        while written < script.len() {
            let write = member.stdin.write(&script.as_bytes()[written..]);
            tokio::select! {
                biased;
                // Already-ready caller/abort/deadline wins before the write is
                // polled, so those paths deliver no byte.
                _ = &mut caller_rx => {
                    write_interrupted = true;
                    break;
                }
                _ = &mut abort_wait => {
                    write_interrupted = true;
                    break;
                }
                _ = &mut deadline_wait => {
                    write_interrupted = true;
                    break;
                }
                result = write => {
                    match result {
                        Ok(0) => {
                            write_failed = true;
                            break;
                        }
                        Ok(count) => written += count,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            write_failed = true;
                            break;
                        }
                    }
                }
            }
        }
        if write_interrupted {
            if let Some(output) = output.as_mut() {
                output.drain(&capture);
            }
            gate.flush_pending();
            gate.clear();
            member.terminate();
            *slot = None;
            tracing::warn!(
                target: "pir::shell_pool",
                delivered = written,
                total = script.len(),
                "shell pool: member stdin delivery interrupted by abort/deadline/caller-gone; the command may have started, returning a terminal loss without replay"
            );
            return Some(ProtocolOutcome::LostAfterWrite { capture });
        }
        if write_failed {
            if let Some(output) = output.as_mut() {
                output.drain(&capture);
            }
            gate.flush_pending();
            gate.clear();
            member.terminate();
            *slot = None;
            if written == 0 {
                tracing::warn!(
                    target: "pir::shell_pool",
                    "shell pool: member stdin write failed before any byte was delivered; falling back to per-call spawn"
                );
                return Some(ProtocolOutcome::Lost);
            }
            tracing::warn!(
                target: "pir::shell_pool",
                delivered = written,
                total = script.len(),
                "shell pool: member stdin write failed after a partial script was delivered; the command may have started, returning a terminal loss without replay"
            );
            return Some(ProtocolOutcome::LostAfterWrite { capture });
        }

        // Wait for the sentinel / timeout / abort, streaming throttled
        // rolling snapshots exactly like the per-call loop.
        let mut last_update_total = 0usize;
        // Heartbeat clock: reset on every output snapshot (see
        // `SHELL_HEARTBEAT_INTERVAL`).
        let mut last_heartbeat_at = std::time::Instant::now();
        // The sentinel wait, caller-gone, abort, deadline, member death and the
        // throttled streams each get their own branch: no 50 ms poll tick for
        // the first four, and the output snapshot keeps its ~100 ms cadence.
        let update_period = std::time::Duration::from_millis(UPDATE_THROTTLE_MS as u64);
        let mut update_ticker =
            tokio::time::interval_at(tokio::time::Instant::now() + update_period, update_period);
        update_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut maintenance_ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + STALE_FLUSH_INTERVAL,
            STALE_FLUSH_INTERVAL,
        );
        maintenance_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Size-only backlog probe. Separate from the read drains on purpose: it
        // does no reading (its cost stays one `stat`) and it fires a drain the
        // moment the writer runs past the backlog cap instead of waiting for the
        // 100 ms update tick. Only armed when a channel file exists — without
        // one the member's stdout is the capture channel and there is no file
        // to probe.
        let mut cap_ticker = tokio::time::interval(OUTPUT_CAP_POLL_INTERVAL);
        cap_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let wait = loop {
            tokio::select! {
                biased;
                // Caller-gone first: a dropped caller future closes the
                // channel, and the pool task must release the slot instead of
                // running on detached until the command finishes.
                _ = &mut caller_rx => {
                    break PoolWait::CallerGone;
                }
                signal_result = &mut done_rx => {
                    break match signal_result {
                        Ok(Signal::Done(rc)) => PoolWait::Completed(rc),
                        Ok(Signal::Lost) | Err(_) => PoolWait::Lost,
                    };
                }
                // The member process dying is protocol loss even when the
                // sentinel never arrives through the readers: the reader
                // tasks live on the member's OWNING runtime, so if that
                // runtime dropped (e.g. a concurrent caller's test runtime
                // exited) the pipe EOF would never reach the gate. Waiting on
                // the child notices the death immediately (the polled
                // `try_wait` used to add up to 50 ms). The script was already
                // written, so the command is never replayed.
                _ = member.child.wait() => {
                    break PoolWait::Lost;
                }
                _ = &mut abort_wait => {
                    break PoolWait::Aborted;
                }
                _ = &mut deadline_wait => {
                    break PoolWait::Deadline;
                }
                // Stale-tail flush for output smaller than the sentinel
                // holdback window (see `ActiveScan::flush_stale`) and the
                // per-invocation channel drain (file output streams on the
                // same cadence as the per-call path's pipe readers).
                _ = maintenance_ticker.tick() => {
                    if let Some(output) = output.as_mut() {
                        output.drain(&capture);
                    }
                    gate.flush_stale(std::time::Instant::now());
                    // A drain that found the channel directory subverted ends
                    // the call now: its bytes are untrustworthy from here on,
                    // so waiting for a completion would only report output we
                    // refuse to trust. The terminal loss below keeps what was
                    // captured before the tampering was seen.
                    if output.as_ref().is_some_and(OutputChannel::failed) {
                        break PoolWait::Lost;
                    }
                }
                _ = update_ticker.tick() => {
                    if let Some(output) = output.as_mut() {
                        output.drain(&capture);
                    }
                    if output.as_ref().is_some_and(OutputChannel::failed) {
                        break PoolWait::Lost;
                    }
                    if let Some(emit) = on_update.as_ref() {
                        let snapshot = capture
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .update_snapshot(&mut last_update_total);
                        match snapshot {
                            Some(payload) => {
                                emit(payload);
                                last_heartbeat_at = std::time::Instant::now();
                            }
                            None if last_heartbeat_at.elapsed() >= SHELL_HEARTBEAT_INTERVAL => {
                                let guard = capture
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                emit(shell_heartbeat_payload(&guard, command_started_at.elapsed()));
                                drop(guard);
                                last_heartbeat_at = std::time::Instant::now();
                            }
                            None => {}
                        }
                    }
                }
                // Last in priority: a size-only check that must never preempt
                // the abort, deadline, member-death or caller-gone arms above.
                // It exists because the backlog cap is observed, not enforced —
                // a writer that ran ahead of the reader gets an immediate drain
                // (the output spills into the capture's full-output file), so
                // the command keeps running to its own exit code. Ending the
                // call here was the old contract and it killed every command
                // that printed more than the cap.
                // Without a channel file it is not armed at all.
                _ = cap_ticker.tick(), if output.is_some() => {
                    if let Some(output) = output.as_mut() {
                        if output.probe_backlog_over_cap() {
                            output.drain(&capture);
                            // A drain can still discover directory tampering;
                            // that (not capacity) is what ends the call.
                            if output.failed() {
                                break PoolWait::Lost;
                            }
                        }
                    }
                }
            }
        };
        // Final channel drain: the shell writes the sentinel only after the
        // command subshell/scriptblock has finished, so everything the
        // command produced is in the channel by now. Then the final snapshot
        // flush (upstream `finishOutput`'s emit), for every outcome, exactly
        // like the per-call path.
        //
        // This one drains to the END of the channel, not just the per-pass
        // budget of [`OutputChannel::drain`]: that budget keeps a wait-loop
        // tick finite while there is still an abort/deadline to serve, but it
        // is exactly wrong for the final flush. The wait loop shares the pool
        // runtime's single worker with every other pool call, and a
        // synchronous member teardown there can block it for seconds under
        // load (measured); when the ticks were starved, a whole output burst
        // is still unread at the sentinel and a single budgeted pass captures
        // exactly the cap and silently drops the command's tail (measured: a
        // 70 MB burst kept 64 MiB and lost the marker written after it, in a
        // `Completed` run with the real exit code). The final flush is bounded
        // by the bytes that exist when it starts — a background writer that
        // appends afterwards is not chased (see `drain_channel_to_end`).
        if let Some(output) = output.as_mut() {
            drain_channel_to_end(output, &capture);
        }
        // A channel that stopped being private during the call never yields
        // an authoritative result, even if the sentinel arrived: report the
        // bytes captured before the tampering was detected as a terminal loss
        // (never a replay, never Completed).
        let wait = match wait {
            PoolWait::Completed(_) if output.as_ref().is_some_and(OutputChannel::failed) => {
                PoolWait::Lost
            }
            other => other,
        };
        if let Some(emit) = on_update.as_ref() {
            let guard = capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(payload) = guard.update_snapshot(&mut last_update_total) {
                emit(payload);
            }
        }

        match wait {
            PoolWait::Completed(rc) => {
                gate.clear();
                Some(ProtocolOutcome::Completed { rc, capture })
            }
            PoolWait::Lost => {
                // The script was already written: the command may have run,
                // so this is a terminal result, never a replay. Flush the
                // scanner's held-back tail so the returned capture is complete.
                gate.flush_pending();
                gate.clear();
                member.terminate();
                *slot = None;
                tracing::warn!(
                    target: "pir::shell_pool",
                    "shell pool: sentinel protocol lost after the command write; returning captured output without replay"
                );
                Some(ProtocolOutcome::LostAfterWrite { capture })
            }
            PoolWait::Aborted => {
                // Flush the scanner's held-back tail, kill the whole member
                // tree, and respawn on the next call (a killed command never
                // poisons the pool).
                gate.flush_pending();
                member.terminate();
                gate.clear();
                *slot = None;
                Some(ProtocolOutcome::Aborted { capture })
            }
            PoolWait::Deadline => {
                gate.flush_pending();
                member.terminate();
                gate.clear();
                *slot = None;
                Some(ProtocolOutcome::TimedOut { capture })
            }
            PoolWait::CallerGone => {
                // Same teardown as an abort: the caller's future was dropped
                // (task abort / host teardown), so nobody consumes the result
                // or streams updates. Kill the command's process tree and
                // release the slot so a queued call (this session or another)
                // is not wedged behind a command that nobody waits for; the
                // next call respawns a fresh member.
                gate.flush_pending();
                member.terminate();
                gate.clear();
                *slot = None;
                tracing::debug!(
                    target: "pir::shell_pool",
                    "shell pool: caller dropped the pool call; member terminated and slot released"
                );
                None
            }
        }
    }

    /// Public inspection/test surface: run one command through this pool
    /// (no session env, no abort signal, unbounded capture) and report the
    /// sentinel exit code plus the captured output.
    pub async fn run_test(
        self: &Arc<Self>,
        protocol: ShellProtocol,
        program: &str,
        cwd: &Path,
        command: &str,
        timeout_secs: Option<f64>,
    ) -> PooledTestOutcome {
        match self
            .execute(PoolCommand {
                protocol,
                program,
                cwd,
                command,
                session_env: None,
                keep: usize::MAX,
                timeout_secs,
                signal: None,
                on_update: None,
            })
            .await
        {
            Some(ProtocolOutcome::Completed { rc, capture }) => {
                let output = capture
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .tail_string();
                PooledTestOutcome::Completed {
                    exit_code: rc,
                    output,
                }
            }
            Some(ProtocolOutcome::TimedOut { .. }) => PooledTestOutcome::TimedOut,
            Some(ProtocolOutcome::Aborted { .. }) => PooledTestOutcome::Aborted,
            Some(ProtocolOutcome::LostAfterWrite { capture }) => {
                PooledTestOutcome::LostAfterWrite {
                    output: capture
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .tail_string(),
                }
            }
            Some(ProtocolOutcome::Lost) | None => PooledTestOutcome::Lost,
        }
    }
}

thread_local! {
    /// Nesting depth of [`without_prewarm`] on this thread. A prompt RENDER
    /// (`prepare_loadout` run to derive the declared/hidden set) must not spawn
    /// the member: it happens while the session is being built, and the first
    /// real run loadout repeats the hook and starts the member before the
    /// provider request anyway.
    static PREWARM_SUPPRESSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Run `f` with the shell-pool warm-up suppressed on this thread.
///
/// Scoped to prompt derivation, never to a run loadout: [`prewarm`] still
/// starts the member from the first real `build_tool_loadout` (and from print's
/// loadout pass), so the first bash call keeps its warm member. A nested
/// suppression is counted, and the guard restores the depth on panic.
pub fn without_prewarm<T>(f: impl FnOnce() -> T) -> T {
    struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            PREWARM_SUPPRESSED.with(|depth| depth.set(depth.get().saturating_sub(1)));
        }
    }

    PREWARM_SUPPRESSED.with(|depth| depth.set(depth.get() + 1));
    let guard = Guard;
    let value = f();
    drop(guard);
    value
}

/// Whether this thread is currently deriving a prompt (see
/// [`without_prewarm`]).
pub fn prewarm_suppressed() -> bool {
    PREWARM_SUPPRESSED.with(|depth| depth.get() > 0)
}

/// Fire-and-forget pool warm-up for the bash member: when the pool is
/// enabled, start the persistent member in the background so the first real
/// tool call skips the process-creation cost. Idempotent with the lazy path
/// (both meet at the same `ensure_member` mutex, so there is no double-spawn
/// race); failures are ignored — the lazy path and the per-call fallback
/// remain.
///
/// Call from the session tool-loadout preparation when the bash tool is in
/// the enabled set (gating lives at the call site). There is no PowerShell
/// warm-up: that tool always spawns one-shot (see the module docs).
///
/// Prompt RENDERING calls the same hook while the session is built; that pass
/// is wrapped in [`without_prewarm`], so a session that is constructed but
/// never prompted does not hold a shell member (measured: ~9.5 MB of the
/// process tree at TUI startup). The first `build_tool_loadout` warms normally.
pub fn prewarm(protocol: ShellProtocol) {
    if prewarm_suppressed() {
        return;
    }
    if !crate::config::settings::current_shell_prefs().pool {
        return;
    }
    // Members always live on the pool's own runtime (see [`pool_runtime`]);
    // construction failure leaves the pool disabled and the lazy per-call
    // fallback covers everything.
    let Some(runtime) = pool_runtime() else {
        return;
    };
    runtime.spawn(async move {
        let prefs = crate::config::settings::current_shell_prefs();
        // The external program is the member KEY (the tool passes the same
        // one); `RealSpawner` substitutes the embedded shell at spawn time
        // when `shellPath` is unset.
        let Ok(shell) =
            crate::coding_agent::tools::bash::resolve_shell_config(prefs.shell_path.as_deref())
        else {
            return;
        };
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let _ = global()
            .ensure_member(protocol, shell.program(), &cwd)
            .await;
    });
}

/// Test/inspection outcome of one pooled run.
#[derive(Debug)]
pub enum PooledTestOutcome {
    Completed {
        exit_code: i64,
        output: String,
    },
    TimedOut,
    Aborted,
    /// The pool could not dispatch the command at all (spawn failure,
    /// zero-byte script write): the caller may safely fall back to
    /// the per-call spawn path.
    Lost,
    /// Sentinel protocol lost after the script was delivered (a member death
    /// mid-call or a partial write): terminal, never replayed. `output` is
    /// whatever the call captured before the loss.
    LostAfterWrite {
        output: String,
    },
}
