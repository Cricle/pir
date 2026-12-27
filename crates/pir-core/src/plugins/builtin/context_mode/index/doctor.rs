use super::*;

// ---------------------------------------------------------------------------
// ctx_doctor
// ---------------------------------------------------------------------------

pub struct CtxDoctorTool {
    state: Arc<super::super::ContextModeState>,
}

impl CtxDoctorTool {
    pub fn new(state: Arc<super::super::ContextModeState>) -> Self {
        Self { state }
    }
}

impl AgentTool for CtxDoctorTool {
    fn name(&self) -> &'static str {
        super::super::CTX_DOCTOR_TOOL_NAME
    }

    fn description(&self) -> &'static str {
        "Report local context-mode diagnostics without touching any service: platform, embedded JavaScript sandbox status (and worker spawn count), the knowledge-base database path/size/WAL size, FTS5 availability and schema version, chunk/source counts, and the hook settings (routing/auto-index on/off plus thresholds) with routing/index counters and the last hook error. Read-only: it never starts the JS worker and never creates the database; an absent knowledge base reads as zero chunks with exists=false. Use it instead of the upstream npm/cloud-only ctx_upgrade/ctx_insight tools to verify the local install and schema."
    }

    fn prompt_snippet(&self) -> Option<String> {
        Some(
            "Report local context-mode diagnostics: sandbox status, FTS5/schema version, \
database size, hook settings and last error"
                .to_owned(),
        )
    }

    fn parameters(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }))
    }

    fn has_external_side_effects(&self) -> bool {
        false
    }

    fn run(&self, _args: &serde_json::Value, _ctx: &ToolContext) -> BoxFuture<'static, ToolResult> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let js_started = state.js.has_worker();
            let spawn_count = state.js.spawn_count();
            let executions = state.stats.snapshot();
            let database = match state.index.diagnostics().await {
                Ok(db) => serde_json::json!({
                    "path": db.path,
                    "exists": db.exists,
                    "open": db.open,
                    "sizeBytes": db.size_bytes,
                    "walBytes": db.wal_bytes,
                    "fts5Available": db.fts5_available,
                    "schemaVersion": db.schema_version,
                    "chunks": db.chunks,
                    "sources": db.sources,
                }),
                Err(error) => {
                    let message = error.to_string();
                    state.hooks.record_error(format!("ctx_doctor: {message}"));
                    serde_json::json!({
                        "path": state.index.path().to_string_lossy(),
                        "exists": std::fs::metadata(state.index.path())
                            .map(|meta| meta.is_file())
                            .unwrap_or(false),
                        "open": state.index.is_open(),
                        "error": message,
                    })
                }
            };
            let hooks = state.hooks.snapshot();
            // Retention: the active caps plus this session's stored rows. A
            // session that already exceeds a cap (written by an older build)
            // reads `overLimit: true` until its next write trims it.
            let retention = match hooks.session_id.clone() {
                Some(session) => match state.index.retention(session).await {
                    Ok(report) => serde_json::json!({
                        "limits": state.index.retention_limits(),
                        "session": report,
                    }),
                    Err(error) => serde_json::json!({
                        "limits": state.index.retention_limits(),
                        "error": error.to_string(),
                    }),
                },
                None => serde_json::json!({
                    "limits": state.index.retention_limits(),
                    "session": serde_json::Value::Null,
                }),
            };
            let value = serde_json::json!({
                "platform": {
                    "os": std::env::consts::OS,
                    "arch": std::env::consts::ARCH,
                    "family": std::env::consts::FAMILY,
                },
                "sandbox": {
                    "available": true,
                    "engine": "embedded QuickJS + node compatibility suite",
                    "languages": ["javascript", "typescript"],
                    "status": if js_started { "running" } else { "not started" },
                    "workerStarted": js_started,
                    "spawnCount": spawn_count,
                },
                "database": database,
                "retention": retention,
                "hooks": {
                    "routingEnabled": super::super::routing_enabled(),
                    "indexResultsEnabled": super::super::result_indexing_enabled(),
                    "fileRoutingThresholdBytes": super::super::ROUTING_FILE_THRESHOLD_BYTES,
                    "toolResultIndexThresholdBytes": super::super::TOOL_RESULT_INDEX_THRESHOLD_BYTES,
                    "toolResultIndexMaxBytes": super::super::TOOL_RESULT_INDEX_MAX_BYTES,
                },
                "session": {
                    "id": hooks.session_id,
                    "sourcePrefix": "session:",
                },
                "counters": {
                    "routingBlocks": hooks.routing_blocks,
                    "indexedResults": hooks.indexed_results,
                    "hookErrors": hooks.hook_errors,
                    "lastError": hooks.last_error,
                },
                "executions": {
                    "executions": executions.executions,
                    "fileExecutions": executions.file_executions,
                    "bytesIn": executions.bytes_in,
                    "bytesOut": executions.bytes_out,
                    "autoIndexes": executions.auto_indexes,
                },
            });
            ToolResult {
                content: serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned()),
                images: Vec::new(),
                details: None,
                structured_content: Some(value),
                is_error: false,
                blocked: false,
                terminate: false,
            }
        })
    }
}
