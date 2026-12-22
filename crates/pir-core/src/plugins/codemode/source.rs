use super::*;

// ---------------------------------------------------------------------------
// Source format: optional `// @options:` preamble (upstream
// `packages/codemode/src/source.ts`)
// ---------------------------------------------------------------------------

/// The options prefix of a script's optional first line (upstream
/// `CODEMODE_OPTIONS_PREFIX`).
pub const CODEMODE_OPTIONS_PREFIX: &str = "// @options:";

/// Fields a `// @options:` object may carry (upstream `SUPPORTED_FIELDS`).
pub(crate) const SUPPORTED_FIELDS_TEXT: &str = "`max_output_tokens` and `timeout_ms`";

/// Largest delay `setTimeout` supports, which bounds `timeout_ms` (upstream
/// `MAX_TIMEOUT_MS`).
pub(crate) const MAX_OPTIONS_TIMEOUT_MS: u64 = 2_147_483_647;

/// Largest JSON safe integer (upstream `Number.isSafeInteger`), which bounds
/// `max_output_tokens` and `timeout_ms`.
pub(crate) const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Parsed `// @options:` values (upstream `CodemodeSourceOptions`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CodemodeSourceOptions {
    /// Token budget for the script's output.
    pub max_output_tokens: Option<u64>,
    /// Hard deadline for the whole script in milliseconds, including tool
    /// calls.
    pub timeout_ms: Option<u64>,
}

pub(crate) fn options_object_error() -> String {
    format!("@options must be a JSON object with supported fields {SUPPORTED_FIELDS_TEXT}")
}

/// Validate the directive JSON after `// @options:` (upstream `parseOptions`).
pub(crate) fn parse_options(directive: &str) -> Result<CodemodeSourceOptions, String> {
    if directive.is_empty() {
        return Err(options_object_error());
    }
    let value: JsonValue = match serde_json::from_str(directive) {
        Ok(value) => value,
        Err(error) => {
            return Err(format!(
                "@options must be valid JSON with supported fields {SUPPORTED_FIELDS_TEXT}: {error}"
            ))
        }
    };
    let Some(fields) = value.as_object() else {
        return Err(options_object_error());
    };
    for key in fields.keys() {
        if key != "max_output_tokens" && key != "timeout_ms" {
            return Err(format!(
                "@options only supports {SUPPORTED_FIELDS_TEXT}; got `{key}`"
            ));
        }
    }
    let mut options = CodemodeSourceOptions::default();
    if let Some(max_output_tokens) = fields.get("max_output_tokens") {
        let Some(max_output_tokens) = max_output_tokens
            .as_u64()
            .filter(|value| *value <= MAX_SAFE_INTEGER)
        else {
            return Err(
                "@options field `max_output_tokens` must be a non-negative safe integer".to_owned(),
            );
        };
        options.max_output_tokens = Some(max_output_tokens);
    }
    if let Some(timeout_ms) = fields.get("timeout_ms") {
        let Some(timeout_ms) = timeout_ms
            .as_u64()
            .filter(|value| *value > 0 && *value <= MAX_OPTIONS_TIMEOUT_MS)
        else {
            return Err(format!(
                "@options field `timeout_ms` must be a positive integer up to {MAX_OPTIONS_TIMEOUT_MS}"
            ));
        };
        options.timeout_ms = Some(timeout_ms);
    }
    Ok(options)
}

/// Split an optional first-line `// @options: {...}` from the script
/// (upstream `parseCodemodeSource`). Returns the code with the options line
/// replaced by an empty line (so line numbers are unchanged) plus the parsed
/// options; `Err` carries the upstream `CodemodeSourceError` text for empty
/// input, invalid options, and an options line that is not the first line.
pub fn parse_codemode_source(input: &str) -> Result<(String, CodemodeSourceOptions), String> {
    if input.trim().is_empty() {
        return Err(
            "Expected JavaScript source text (non-empty). Provide JS only, optionally with a first line `// @options: {\"max_output_tokens\": 1000}`."
                .to_owned(),
        );
    }
    // An options line on any line but the first was ignored silently, so its
    // `timeout_ms` never applied and the script ran without a deadline
    // (upstream #10631): reject it before the script runs.
    for (index, line) in input.split('\n').enumerate().skip(1) {
        if line.trim_start().starts_with(CODEMODE_OPTIONS_PREFIX) {
            return Err(format!(
                "The {CODEMODE_OPTIONS_PREFIX} line must be the first line of the input; found one on line {}",
                index + 1
            ));
        }
    }
    let newline = input.find('\n');
    let first_line = match newline {
        Some(index) => &input[..index],
        None => input,
    };
    let first_line = first_line.strip_suffix('\r').unwrap_or(first_line);
    let trimmed = first_line.trim_start();
    if !trimmed.starts_with(CODEMODE_OPTIONS_PREFIX) {
        return Ok((input.to_owned(), CodemodeSourceOptions::default()));
    }
    let code = match newline {
        Some(index) => &input[index..],
        None => "",
    };
    if code.trim().is_empty() {
        return Err(
            "The @options line must be followed by JavaScript source on subsequent lines"
                .to_owned(),
        );
    }
    let directive = trimmed[CODEMODE_OPTIONS_PREFIX.len()..].trim();
    let options = parse_options(directive)?;
    Ok((code.to_owned(), options))
}
// ---------------------------------------------------------------------------
// The sandbox: one minimal QuickJS runtime per execution
// ---------------------------------------------------------------------------

/// The identifier a script uses for a tool (upstream `identifier.ts`
/// `toCodemodeIdentifier`): characters that are not valid in an identifier
/// become `_`, a leading digit is prefixed with `_`, and an empty result is
/// `_`.
///
/// Delegates to the engine-free `pir-builtin-codemode` crate: the rule is pure
/// string mapping, and a second copy here had already drifted (it turned
/// `1abc` into `_abc`, dropping the digit, instead of `_1abc`).
pub use pir_builtin_codemode::to_codemode_identifier;

/// Whether `query` names `namespace`: its name or one of its `aliases`, as
/// written or as the same script identifier (upstream `isNamespaceName`,
/// execute.ts:559-568 — `dev-radius` and `dev_radius` are both `dev_radius`).
/// This is the lookup `describeNamespace()` and the `namespace` option of
/// `searchTools()` use, so an MCP namespace registered with
/// `aliases: [server]` is found by the server name.
///
/// pir note: the Rust codemode sandbox has no discovery globals (the
/// documented deviation in this module's header), so nothing in Rust calls
/// this yet; the JS-side codemode/durable discovery must apply the same rule
/// to the namespace's `aliases` (see the `UPDATING.md` ledger, D23).
pub fn namespace_matches(namespace: &ToolNamespace, query: &str) -> bool {
    let query_identifier = to_codemode_identifier(query);
    std::iter::once(&namespace.name)
        .chain(namespace.aliases.iter())
        .any(|name| name == query || to_codemode_identifier(name) == query_identifier)
}

/// The hidden `models` bridge tool names: they cross the same host bridge as
/// `tools.<name>()` but are NOT part of the callable-tools set (upstream: the
/// models namespace is independent of the `tools` allowlist), so the
/// allowlist never rejects them. Public for the whitelist tests
/// (`tests/codemode_whitelist.rs`).
pub fn is_models_bridge_name(name: &str) -> bool {
    name == "models.generateImages" || name == "models.classify"
}

/// Whether the tool-call allowlist rejects a bridge call to `name`:
/// `None` = the run is unconstrained (every registered tool except
/// `codemode` itself, which the bridge hard-rejects separately); a
/// constrained run refuses every name outside the list. The upstream
/// equivalent never hands the sandbox a tool outside the list (host.ts
/// `start()` passes the already-filtered tool table to the worker); pir
/// keeps the full table and enforces the list at BOTH enforcement points —
/// the thread sandbox's `__pir_callTool` bridge and the worker-process
/// parent's `call`-frame handler — so the prelude's `tools` Proxy is never
/// the only gate. Public for the whitelist tests.
pub fn allowlist_rejects(allowed: Option<&[String]>, name: &str) -> bool {
    if is_models_bridge_name(name) {
        return false;
    }
    matches!(allowed, Some(list) if !list.iter().any(|tool| tool == name))
}

/// The bridge error text for an allowlist-rejected call. The reply carries
/// the standard "not ok" tool-failure shape, which the prelude turns into a
/// rejected `tools.<name>()` promise — the same observable effect as the
/// Proxy denial, where a tool outside the list is simply not exposed.
pub fn allowlist_error_text(name: &str) -> String {
    format!("tool '{name}' is not in the allowed tools for this script")
}

/// The full bridge reply for an allowlist-rejected call (the prelude turns it
/// into a rejected `tools.<name>()` promise). Public for tests/
/// (`tests/codemode_whitelist.rs` locks the bridge reply shape).
pub fn allowlist_error_json(name: &str) -> String {
    ToolCallReply::failed(allowlist_error_text(name)).to_bridge_json()
}

// ---------------------------------------------------------------------------
// MCP result schemas (DRIFT D25 / upstream mcp `tools.ts`)
//
// A tool that reaches other tools describes what a call resolves to through
// its plain `outputSchema`; pi-codemode owns no MCP shape any more
// (`24382bedd` dropped `MCP_TYPESCRIPT_PREAMBLE`/`mcpStructuredContentSchema`,
// `c661bc574` the durable copy). The MCP bridge therefore declares the
// `CallToolResult` scripts receive *itself*, as an output schema, and codemode
// renders it like any other schema (upstream `createMcpResultSchema`).
// ---------------------------------------------------------------------------

/// MCP content blocks as one compact type with the fields scripts read most
/// (upstream `CONTENT_BLOCK_SCHEMA`): `type` is required, the text/image
/// payload fields are optional, and additional server fields ride the open
/// index.
pub(crate) fn mcp_content_block_schema() -> JsonValue {
    serde_json::json!({
        "type": "object",
        "properties": {
            "type": {
                "enum": ["text", "image", "audio", "resource_link", "resource"],
            },
            "text": { "type": "string" },
            "data": { "type": "string" },
            "mimeType": { "type": "string" },
        },
        "required": ["type"],
        "additionalProperties": true,
    })
}

/// Keywords whose values are data, so a `$ref` key inside them is not a
/// reference (upstream `SCHEMA_DATA_KEYWORDS`).
pub(crate) fn is_schema_data_keyword(key: &str) -> bool {
    matches!(key, "const" | "enum" | "default" | "examples")
}

/// Keywords whose values map names to schemas, so their keys are names, not
/// keywords (upstream `SCHEMA_MAP_KEYWORDS`).
pub(crate) fn is_schema_map_keyword(key: &str) -> bool {
    matches!(
        key,
        "properties"
            | "patternProperties"
            | "dependentSchemas"
            | "dependencies"
            | "$defs"
            | "definitions"
    )
}

/// `schema` as a subschema at the JSON pointer `pointer`
/// (`#/properties/structuredContent`) of another schema: its local references
/// (`#`, `#/$defs/Item`) are rewritten to point below `pointer`, so they
/// resolve to the same subschemas as before (upstream `relocateSchema`).
pub fn relocate_schema(schema: &JsonValue, pointer: &str) -> JsonValue {
    match schema {
        JsonValue::Array(items) => JsonValue::Array(
            items
                .iter()
                .map(|item| relocate_schema(item, pointer))
                .collect(),
        ),
        JsonValue::Object(map) => {
            let mut relocated = serde_json::Map::with_capacity(map.len());
            for (key, value) in map {
                if key == "$ref" {
                    // A local reference (upstream: `value === "#" ||
                    // value.startsWith("#/")`); a remote reference stays as
                    // sent and renders `unknown`.
                    if let Some(reference) = value.as_str() {
                        if reference == "#" || reference.starts_with("#/") {
                            relocated.insert(
                                key.clone(),
                                JsonValue::String(format!("{pointer}{}", &reference[1..])),
                            );
                            continue;
                        }
                    }
                    // Anything else (remote string, or a non-string value —
                    // upstream's object check gates only the rewrite) falls
                    // through to the recursive branch, so a nested local
                    // `$ref` inside a malformed `$ref` is relocated too.
                    relocated.insert(key.clone(), relocate_schema(value, pointer));
                } else if is_schema_data_keyword(key) {
                    // Data that looks like a reference is kept as is.
                    relocated.insert(key.clone(), value.clone());
                } else if is_schema_map_keyword(key) {
                    // A name→schema map: every entry's schema is relocated.
                    // A non-object value is not a map, but upstream still
                    // walks it (the object check gates only the entry loop;
                    // the value falls through to the recursive branch), so
                    // the key is kept and recursed into rather than dropped.
                    if let JsonValue::Object(entries) = value {
                        let mut renamed = serde_json::Map::with_capacity(entries.len());
                        for (name, subschema) in entries {
                            renamed.insert(name.clone(), relocate_schema(subschema, pointer));
                        }
                        relocated.insert(key.clone(), JsonValue::Object(renamed));
                    } else {
                        relocated.insert(key.clone(), relocate_schema(value, pointer));
                    }
                } else {
                    relocated.insert(key.clone(), relocate_schema(value, pointer));
                }
            }
            JsonValue::Object(relocated)
        }
        other => other.clone(),
    }
}

/// Output schema of an MCP tool: the `CallToolResult` codemode scripts receive
/// (upstream `createMcpResultSchema`; `_meta` is dropped by
/// [`crate::plugins::builtin::convert_mcp_result`]), with the tool's own output
/// schema as `structuredContent`.
///
/// `structured_content_schema` is the server tool's `outputSchema`. Without
/// one, `structuredContent` declares the empty schema: servers may send
/// structured content without declaring a schema for it, and it may be any
/// JSON value (upstream `67996ab75` — the D6 leftover), which renders as
/// `unknown`.
///
/// Public for the MCP declaration tests; the MCP bridge is the caller
/// (`src/plugins/builtin/mcp.rs::McpToolBridge::output_schema`).
pub fn mcp_result_schema(structured_content_schema: Option<&JsonValue>) -> JsonValue {
    let structured_content = structured_content_schema
        .filter(|schema| !schema.is_null())
        .map(|schema| relocate_schema(schema, "#/properties/structuredContent"))
        .unwrap_or_else(|| serde_json::json!({}));
    serde_json::json!({
        "type": "object",
        "properties": {
            "content": {
                "type": "array",
                "items": mcp_content_block_schema(),
            },
            "structuredContent": structured_content,
            "isError": { "type": "boolean" },
        },
        "required": ["content"],
        // Fields newer protocol versions add.
        "additionalProperties": true,
    })
}
