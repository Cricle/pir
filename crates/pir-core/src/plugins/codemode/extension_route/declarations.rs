use super::*;

/// One declared tool of an extension sandbox run (upstream
/// `CodemodeTool`/`CodemodeDeclaredTool` reduced to what crosses the bridge:
/// execution happens JS side, so only the names and the description do).
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeclaredScriptTool {
    pub name: String,
    #[serde(default)]
    pub js_name: Option<String>,
    #[serde(default)]
    pub description: String,
}

/// One declared global (upstream `CodemodeDeclaredGlobal`).
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeclaredScriptGlobal {
    pub name: String,
    #[serde(default)]
    pub spread: bool,
}

/// The payload of one `codemodeStart` host call (the JS shim's request).
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionRunRequest {
    pub code: String,
    /// `"execute"` or `"start"`.
    #[serde(default = "default_run_mode")]
    pub mode: String,
    /// `CodemodeExecuteOptions.timeoutMs` / `CodemodeRunOptions.timeoutMs`;
    /// `None` = the face's own default.
    #[serde(default)]
    pub timeout_ms: Option<f64>,
    #[serde(default)]
    pub tools: Vec<DeclaredScriptTool>,
    #[serde(default)]
    pub globals: Vec<DeclaredScriptGlobal>,
    /// `CodemodeExecuteOptions.store` (an object; JSON values).
    #[serde(default)]
    pub store: JsonValue,
    /// `CodemodeRunOptions.startedAt` (deterministic runs; required).
    #[serde(default)]
    pub started_at: Option<f64>,
    /// `CodemodeRunOptions.seed` (deterministic runs; required).
    #[serde(default)]
    pub seed: Option<f64>,
}
