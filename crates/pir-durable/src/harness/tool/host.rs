use super::*;

// ─── `ToolHost`: the join points ────────────────────────────────────────────

/// A call as tool hooks see it; `parent` is set for a nested call.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolHookCall {
    /// The call.
    pub call: ToolCall,
    /// The calling tool call, for a nested call.
    pub parent: Option<ParentCall>,
}

/// The calling tool call of a nested call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParentCall {
    /// The calling tool task.
    pub task_id: TaskId,
    /// The calling tool call's id.
    pub call_id: String,
}

impl ToolHookCall {
    /// The call itself.
    #[must_use]
    pub fn as_call(&self) -> &ToolCall {
        &self.call
    }

    /// The call's id (`<parentCallId>/<key>` for a nested call).
    #[must_use]
    pub fn id(&self) -> &str {
        &self.call.id
    }

    /// The call's tool name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.call.name
    }
}

/// What a `before_tool` hook decided.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BeforeToolDecision {
    /// Replace the call's arguments.
    pub arguments: Option<JsonObject>,
    /// Block the call with this reason.
    pub block: Option<String>,
}

impl BeforeToolDecision {
    /// A decision that blocks the call.
    #[must_use]
    pub fn block(reason: impl Into<String>) -> Self {
        Self {
            arguments: None,
            block: Some(reason.into()),
        }
    }

    /// A decision that replaces the call's arguments.
    #[must_use]
    pub fn with_arguments(arguments: JsonObject) -> Self {
        Self {
            arguments: Some(arguments),
            block: None,
        }
    }
}

/// What hooks may read: committed documents and the asking task's memos.
#[derive(Clone)]
pub struct ToolHookApi {
    pub(super) runtime: TaskRuntime,
}

impl ToolHookApi {
    /// The task that asks.
    #[must_use]
    pub fn task_id(&self) -> TaskId {
        self.runtime.task_id()
    }

    /// The conversation.
    #[must_use]
    pub fn conversation_id(&self) -> ConversationId {
        self.runtime.conversation_id()
    }

    /// Read one memo.
    pub async fn memo(&self, name: &str, context: Context) -> Result<Option<Value>, String> {
        self.runtime
            .memo(name, context)
            .await
            .map_err(|error| error.to_string())
    }

    /// Read one committed document.
    pub async fn snapshot(&self, address: &ResolvedAddress) -> Result<Option<JsonObject>, String> {
        self.runtime
            .snapshot(address)
            .await
            .map_err(|error| error.to_string())
    }
}

/// A `beforeTool` hook. `Ok(None)` declines to decide.
pub type BeforeToolHook = Arc<
    dyn for<'a> Fn(
            ToolHookCall,
            &'a ToolHookApi,
            Context,
        ) -> BoxFuture<'a, Result<Option<BeforeToolDecision>, String>>
        + Send
        + Sync,
>;

/// An `afterTool` hook. `Ok(None)` keeps the result.
pub type AfterToolHook = Arc<
    dyn for<'a> Fn(
            ToolHookCall,
            ToolExecutionResult,
            &'a ToolHookApi,
            Context,
        ) -> BoxFuture<'a, Result<Option<ToolExecutionResult>, String>>
        + Send
        + Sync,
>;

/// Hooks of the built-in tool task, for model-issued and nested calls.
///
/// The hooks lane turns its opaque `HookRegistration` handlers into these; the
/// dispatch stays out of this module and the semantics stay in it.
#[derive(Clone, Default)]
pub struct ToolHooks {
    /// `beforeTool` handlers, in invocation order.
    pub before: Vec<BeforeToolHook>,
    /// `afterTool` handlers, in invocation order.
    pub after: Vec<AfterToolHook>,
}

impl ToolHooks {
    /// Whether any handler is installed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.before.is_empty() && self.after.is_empty()
    }
}

/// Everything the tool task needs from the harness beside its runtime.
///
/// Every member has a default so a test can implement only what it exercises.
pub trait ToolHost: Send + Sync + 'static {
    /// The conversation's resolved agent, as the task's phase resolves it.
    fn agent<'a>(
        &'a self,
        runtime: &'a TaskRuntime,
        context: Context,
    ) -> BoxFuture<'a, Result<Agent, String>> {
        let _ = (runtime, context);
        Box::pin(async { Err("the tool host resolves no agent".to_owned()) })
    }

    /// One committed entry.
    fn entry<'a>(
        &'a self,
        runtime: &'a TaskRuntime,
        id: EntryId,
        context: Context,
    ) -> BoxFuture<'a, Result<Option<EntryRecord>, String>> {
        let _ = (runtime, id, context);
        Box::pin(async { Err("the tool host reads no entries".to_owned()) })
    }

    /// Repair a call's arguments before validation.
    fn prepare_arguments(
        &self,
        _tool: &ToolRegistration,
        arguments: JsonObject,
    ) -> Result<JsonObject, String> {
        Ok(arguments)
    }

    /// Validate (and coerce) a call's arguments against the tool's schema.
    ///
    /// The default accepts the arguments as given; the wave-3D adapter installs
    /// the preflight schema walk ([`crate::agent::tool_scheduler`]'s
    /// `validate_schema_value`).
    fn validate_arguments(
        &self,
        _tool: &ToolRegistration,
        _call: &ToolCall,
        arguments: &JsonObject,
    ) -> Result<JsonObject, String> {
        Ok(arguments.clone())
    }

    /// The output limits a call runs under.
    fn output_limits(&self, _tool: &ToolRegistration) -> OutputLimits {
        OutputLimits::default()
    }

    /// The tool's structured-output schema, when it declares one.
    fn structured_output_schema(&self, _tool: &ToolRegistration) -> Option<Value> {
        None
    }

    /// Why `value` breaks `schema`, or `None` when it keeps the contract.
    fn check_structured_output(&self, _schema: &Value, _value: &Value) -> Option<String> {
        None
    }

    /// Run the tool. An `Err` is a throw: the task ends `failed`.
    fn execute<'a>(
        &'a self,
        tool: &'a ToolRegistration,
        arguments: JsonObject,
        api: &'a ToolExecutionApi<'a>,
        context: Context,
    ) -> BoxFuture<'a, Result<ToolExecutionResult, String>> {
        let _ = (arguments, api, context);
        Box::pin(async move {
            Err(format!(
                "Tool {} has no implementation in this host",
                tool.name
            ))
        })
    }

    /// Mint one record id, outside the commit that uses it.
    ///
    /// A transaction cannot mint; a caller mints here and stores the id. A
    /// crash between the mint and the commit only wastes the id.
    fn mint_id<'a>(&'a self, runtime: &'a TaskRuntime) -> BoxFuture<'a, Result<i64, String>> {
        let _ = runtime;
        Box::pin(async { Err("the tool host mints no ids".to_owned()) })
    }

    /// The resolved settings, read at each use.
    fn settings(&self, _runtime: &TaskRuntime) -> Settings {
        Settings::default()
    }

    /// The host's telemetry handle for tool-side emissions.
    ///
    /// The tool task emits `pi.durable.replay` through this handle. The
    /// default carries no sink, so [`HarnessTelemetry::replay_answered`] is a
    /// branch and allocates nothing.
    fn telemetry(&self) -> HarnessTelemetry {
        HarnessTelemetry::none()
    }

    /// Record the `tool.name` / `tool.call_id` end attributes of the
    /// `pi.durable.phase` span a `pi.tool` handler ran under.
    ///
    /// `settle` calls this for every run and abort phase, with the span handle
    /// from the handler's [`Context`](crate::context::Context) and
    /// the call's name and id. The scheduler owns the span and ends it in
    /// `SchedulerInner::finish_phase`; its
    /// [`HarnessTelemetry::end_phase_span`] call takes the pair as
    /// `tool_name` / `tool_call_id`. The default is a no-op, so a host without
    /// telemetry pays one virtual call.
    fn tool_phase_end(
        &self,
        _span: Option<SpanHandle>,
        _task_id: TaskId,
        _tool_name: &str,
        _call_id: &str,
    ) {
    }

    /// The `pi.tool` hooks the agent's extensions register.
    fn hooks(&self, _agent: &Agent) -> ToolHooks {
        ToolHooks::default()
    }

    /// The extension that registered each `afterTool` hook, parallel to
    /// [`ToolHooks::after`] as [`Self::hooks`] returns it.
    ///
    /// A failing `afterTool` hook is reported as an `extension_error`, and
    /// these names are what the report names (upstream
    /// `runtime.report(error, { extension })`). An implementor whose hooks
    /// come from
    /// [`hooks_for_task`](crate::harness::agent::hooks_for_task)
    /// pairs each handler with its registration's extension name, in the same
    /// order as `ToolHooks::after`. The default leaves the identities unknown:
    /// the failure is still an `extension_error`, reported without a name.
    fn after_hook_extensions(&self, _agent: &Agent) -> Vec<Option<String>> {
        Vec::new()
    }
}

/// The `Any` carrier a task definition holds, so a phase handler can reach the
/// host again.
pub(super) struct ToolHostHolder(pub(super) Arc<dyn ToolHost>);

pub(super) fn host_for(runtime: &TaskRuntime) -> Result<Arc<dyn ToolHost>, String> {
    let catalogue = runtime.registry();
    let definition = catalogue
        .task(TOOL_TASK_NAME)
        .ok_or_else(|| format!("Task definition {TOOL_TASK_NAME} is not installed"))?;
    let hooks = definition
        .hooks()
        .ok_or_else(|| format!("Task definition {TOOL_TASK_NAME} carries no host"))?;
    hooks
        .downcast::<ToolHostHolder>()
        .map(|holder| holder.0.clone())
        .map_err(|_| format!("Task definition {TOOL_TASK_NAME} carries a foreign host"))
}

// ─── The tool execution API ─────────────────────────────────────────────────

/// Options of a nested call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExecuteToolOptions {
    /// An explicit key; defaults to the call's position among this
    /// invocation's nested calls.
    pub key: Option<String>,
    /// `false`: publish nothing to the slot while running.
    pub progress: Option<bool>,
}

/// What a tool reports while it runs.
pub(super) struct Reported {
    pub(super) output: OutputBuffer,
    pub(super) limits: OutputLimits,
    pub(super) diagnostics: Vec<ToolDiagnostic>,
    pub(super) details: Option<Value>,
}

/// Operations available to one tool invocation.
///
/// Every asynchronous operation rejects after the invocation ends; the
/// synchronous ones (`output`, `diagnostic`, `retained_output`) panic with the
/// upstream message, which the scheduler turns into a task fault.
pub struct ToolExecutionApi<'a> {
    pub(super) runtime: &'a TaskRuntime,
    pub(super) host: &'a dyn ToolHost,
    pub(super) input: &'a ToolTaskInput,
    pub(super) call: &'a ToolHookCall,
    pub(super) reported: Arc<Mutex<Reported>>,
    pub(super) progress: &'a Progress,
    pub(super) ended: &'a AtomicBool,
    pub(super) sequence: AtomicU64,
    pub(super) made_memo: tokio::sync::Mutex<()>,
    /// The host's telemetry handle, cloned once per execution. With no sink
    /// every emission is one branch and allocates nothing.
    pub(super) telemetry: HarnessTelemetry,
}

impl<'a> ToolExecutionApi<'a> {
    pub(super) fn assert_live(&self) -> Result<(), TaskRuntimeError> {
        if self.ended.load(Ordering::Acquire) {
            return Err(TaskRuntimeError::Invalid(format!(
                "Tool call {} has settled",
                self.call.id()
            )));
        }
        Ok(())
    }

    pub(super) fn assert_live_sync(&self) {
        assert!(
            !self.ended.load(Ordering::Acquire),
            "Tool call {} has settled",
            self.call.id()
        );
    }

    /// The tool task.
    #[must_use]
    pub fn task_id(&self) -> TaskId {
        self.runtime.task_id()
    }

    /// The conversation.
    #[must_use]
    pub fn conversation_id(&self) -> ConversationId {
        self.runtime.conversation_id()
    }

    /// The call's id.
    #[must_use]
    pub fn call_id(&self) -> &str {
        self.call.id()
    }

    /// The task catalogue snapshot this call resolves against.
    #[must_use]
    pub fn registry(&self) -> TaskCatalogue {
        self.runtime.registry()
    }

    /// The host that owns this call.
    #[must_use]
    pub fn host(&self) -> &dyn ToolHost {
        self.host
    }

    /// The conversation's agent.
    pub async fn agent(&self, context: Context) -> Result<Agent, TaskRuntimeError> {
        self.assert_live()?;
        self.host
            .agent(self.runtime, context)
            .await
            .map_err(TaskRuntimeError::Invalid)
    }

    /// The harness clock.
    pub fn now(&self) -> Result<i64, TaskRuntimeError> {
        self.runtime.now()
    }

    /// Append running output; it becomes the result's `output` when the result
    /// omits it.
    pub fn output(&self, chunk: &str, skipped: Option<SkippedOutput>) {
        self.assert_live_sync();
        let pushed = {
            let mut reported = self
                .reported
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reported.output.push(chunk, skipped)
        };
        if pushed {
            self.progress.mark();
        }
    }

    /// The tail this call's output keeps and the pace of its progress commits;
    /// `None` when the tool keeps the head of its output.
    #[must_use]
    pub fn output_window(&self) -> Option<OutputWindow> {
        let limits = self
            .reported
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .limits;
        if limits.retain != Retain::Tail {
            return None;
        }
        Some(OutputWindow {
            max_bytes: limits.max_bytes,
            max_lines: limits.max_lines,
            min_interval_ms: self.host.settings(self.runtime).progress.output_interval_ms,
            bytes_per_second: PROGRESS_BYTES_PER_SECOND,
        })
    }

    /// The output retained so far, as the model will see it when the result
    /// omits `output`, and whether earlier output was dropped.
    #[must_use]
    pub fn retained_output(&self) -> (String, bool) {
        self.assert_live_sync();
        let snapshot = self
            .reported
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .output
            .snapshot();
        (snapshot.text, snapshot.dropped_bytes > 0)
    }

    /// Record a model-visible remark about this call.
    pub fn diagnostic(&self, diagnostic: ToolDiagnostic) {
        self.assert_live_sync();
        {
            let mut reported = self
                .reported
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reported.diagnostics.push(strict_diagnostic(diagnostic));
        }
        self.progress.mark();
    }

    /// Replace running details; the last value becomes the result details when
    /// the result omits `details`.
    pub async fn details(&self, value: Value, context: Context) -> Result<(), TaskRuntimeError> {
        self.assert_live()?;
        if context.is_aborted() {
            return Err(TaskRuntimeError::Invalid("aborted".to_owned()));
        }
        {
            let mut reported = self
                .reported
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reported.details = Some(value);
        }
        let committed = self.progress.mark_and_wait();
        // Cancelling the wait leaves the update in place; the commit's own
        // outcome stays observed.
        tokio::select! {
            result = committed => {
                result
                    .map_err(|error| TaskRuntimeError::Invalid(error.to_string()))?
                    .map_err(TaskRuntimeError::Invalid)
            }
            () = context.cancelled() => Ok(()),
        }
    }

    /// Stage a change in one runtime commit and return its value.
    pub async fn commit<T, F>(&self, change: F, context: Context) -> Result<T, TaskRuntimeError>
    where
        T: Send + 'static,
        F: for<'b> FnOnce(&'b mut Transaction) -> BoxFuture<'b, Result<T, String>> + Send + 'static,
    {
        self.assert_live()?;
        let slot = Arc::new(Mutex::new(None::<T>));
        let slot_out = slot.clone();
        self.runtime
            .commit(
                move |tx, _record| {
                    Box::pin(async move {
                        let value = change(tx).await.map_err(TaskRuntimeError::Invalid)?;
                        *slot_out
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(value);
                        Ok(None)
                    })
                },
                context,
            )
            .await?;
        let value = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        value.ok_or_else(|| TaskRuntimeError::Invalid("the commit produced no value".to_owned()))
    }

    /// Read one memo.
    pub async fn memo(
        &self,
        name: &str,
        context: Context,
    ) -> Result<Option<Value>, TaskRuntimeError> {
        self.assert_live()?;
        self.runtime.memo(name, context).await
    }

    /// First-writer-wins memo insertion in one commit.
    pub async fn memo_candidate(
        &self,
        name: &str,
        candidate: Value,
        context: Context,
    ) -> Result<Value, TaskRuntimeError> {
        self.assert_live()?;
        self.runtime
            .memo_candidate(name.to_owned(), candidate, context)
            .await
    }

    /// Create a child task and return its id.
    pub async fn create_task(
        &self,
        task: &Arc<dyn ErasedTask>,
        input: Value,
        context: Context,
    ) -> Result<TaskId, TaskRuntimeError> {
        self.assert_live()?;
        self.runtime.create_task(task, input, context).await
    }

    /// One committed task record.
    pub async fn get_task(&self, id: TaskId) -> Result<Option<TaskRecord>, TaskRuntimeError> {
        self.assert_live()?;
        self.runtime.get_task(id).await
    }

    /// Wait for a task this call owns to become terminal.
    pub async fn wait_for_task(&self, id: TaskId) -> Result<TaskRecord, TaskRuntimeError> {
        self.assert_live()?;
        wait_for_terminal(self.runtime, id).await
    }

    /// One committed document value.
    pub async fn snapshot(
        &self,
        address: &ResolvedAddress,
    ) -> Result<Option<JsonObject>, TaskRuntimeError> {
        self.assert_live()?;
        self.runtime.snapshot(address).await
    }

    /// Watch one document incarnation.
    pub async fn watch_doc<F>(
        &self,
        address: &ResolvedAddress,
        listener: F,
    ) -> Result<crate::harness::scheduler::DocumentWatch, TaskRuntimeError>
    where
        F: Fn(&JsonObject) -> bool + Send + Sync + 'static,
    {
        self.assert_live()?;
        self.runtime.watch_doc(address, listener).await
    }

    /// Run tool `name` as a nested call of this one and wait for its result.
    ///
    /// The nested call is its own `pi.tool` task, owned by this call: it
    /// resolves the tool among the conversation's callable tools, validates,
    /// runs the tool hooks (which see `call.parent`), applies output limits and
    /// the tool's replay policy, and reports progress in `pi.live.nestedTools`.
    pub async fn execute_tool(
        &self,
        name: &str,
        arguments: JsonObject,
        options: ExecuteToolOptions,
        context: Context,
    ) -> Result<NestedToolExecutionResult, TaskRuntimeError> {
        self.assert_live()?;
        let key = match options.key {
            Some(key) => {
                check_key(&key).map_err(TaskRuntimeError::Invalid)?;
                key
            }
            None => (self.sequence.fetch_add(1, Ordering::SeqCst) + 1).to_string(),
        };
        // The memo first, once per attempt; a failed one is tried again by the
        // next call.
        {
            let _guard = self.made_memo.lock().await;
            self.runtime
                .memo_candidate(
                    MADE_NESTED_CALLS.to_owned(),
                    Value::Bool(true),
                    context.clone(),
                )
                .await?;
        }
        let progress = options.progress.unwrap_or(self.input.streams_progress());
        let (id, replayed) = start_nested_call(
            self.runtime,
            name,
            arguments,
            NestedAdmission {
                parent_call_id: self.call.id().to_owned(),
                key: key.clone(),
                progress,
            },
            context.clone(),
        )
        .await?;
        if replayed {
            // The member already held this key's result before the call was
            // admitted: `pi.durable.replay`. Observational only; the event
            // attaches to the calling phase's span.
            self.telemetry
                .replay_answered(context.span_handle().filter(|span| !span.is_none()), name);
        }
        let settled = wait_for_terminal(self.runtime, id).await?;
        let address =
            nested_call_address(self.runtime.task_id(), &key).map_err(TaskRuntimeError::Invalid)?;
        let stored = self
            .runtime
            .snapshot(&address)
            .await?
            .and_then(|value| value.get("result").cloned());
        match stored {
            Some(result) => serde_json::from_value(result).map_err(|error| {
                TaskRuntimeError::Invalid(format!(
                    "Nested call {key} stored an invalid result: {error}"
                ))
            }),
            // A copy the tool may change; a nested call the scheduler faulted
            // or orphaned stored none.
            None => Ok(fallback_result(id, name, &settled.state)),
        }
    }
}

/// Drop a diagnostic's empty code, matching `omitUndefinedProperties`.
pub(super) fn strict_diagnostic(mut diagnostic: ToolDiagnostic) -> ToolDiagnostic {
    if diagnostic.code.is_none() {
        diagnostic.code = None;
    }
    diagnostic
}

/// First and maximum interval between [`wait_for_terminal`] checks.
///
/// The scheduler's event-driven `wait_for_task` is not reachable from a tool's
/// [`TaskRuntime`] (its handle is private to the scheduler module), so the
/// child's committed record is the only observable. The interval starts short
/// (a fast nested call is observed within one tick) and DOUBLES up to the cap:
/// a long-running child (a minutes-long subagent or shell task) costs one
/// committed read per half second instead of twenty per second — the poll is
/// only active while a nested call is in flight, never while idle.
pub(super) const TERMINAL_POLL_INITIAL: Duration = Duration::from_millis(50);
pub(super) const TERMINAL_POLL_MAX: Duration = Duration::from_millis(500);

/// Wait for a task to become terminal.
///
/// [`TaskRuntime`] has no arbitrary-task wait on its scheduler handle, so this
/// polls the committed record with an ADAPTIVE interval (see
/// [`TERMINAL_POLL_INITIAL`]). The sleep races [`TaskRuntime::cancelled`] so an
/// abort or an invocation end wakes the loop immediately; the interval only
/// bounds how long a completion may take to be observed.
pub(super) async fn wait_for_terminal(
    runtime: &TaskRuntime,
    id: TaskId,
) -> Result<TaskRecord, TaskRuntimeError> {
    let mut interval = TERMINAL_POLL_INITIAL;
    loop {
        let Some(record) = runtime.get_task(id).await? else {
            return Err(TaskRuntimeError::Invalid(format!(
                "Task {id} does not exist"
            )));
        };
        if record.state.is_terminal() {
            return Ok(record);
        }
        tokio::select! {
            () = tokio::time::sleep(interval) => {}
            // The invocation ended: stop waiting now instead of sleeping out
            // the interval, keeping abort/cancellation responsive.
            () = runtime.cancelled() => {}
        }
        interval = (interval * 2).min(TERMINAL_POLL_MAX);
        // Rejects after the invocation ends.
        runtime.now()?;
    }
}

/// What the caller gets for a nested call without a stored result: one the
/// scheduler faulted or orphaned.
pub(super) fn fallback_result(
    task_id: TaskId,
    name: &str,
    state: &TaskState,
) -> NestedToolExecutionResult {
    let (code, message) = match state {
        TaskState::Terminal { outcome } | TaskState::Completing { outcome } => match outcome {
            TaskOutcome::Faulted { error } => {
                ("faulted", format!("Tool {name} failed: {}", error.message))
            }
            TaskOutcome::Orphaned { reason } => (
                "orphaned",
                format!("Tool {name} could not resume: {reason}"),
            ),
            _ => ("no_result", format!("Tool {name} ended without a result")),
        },
        _ => ("no_result", format!("Tool {name} ended without a result")),
    };
    let error = harness_error(code, message);
    NestedToolExecutionResult {
        task_id,
        structured_output: None,
        is_error: true,
        details: None,
        diagnostics: error.diagnostics,
        usage: None,
        duration_ms: None,
    }
}
