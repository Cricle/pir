//! Host glue for the legacy `__pir_host.node(module, op, payloadJson)` string
//! entry used by the shims' async pumps, plus the two pieces of the Node
//! surface pir still owns: npm resolution / module-source transpilation
//! (`NodeHooks::npm_lookup`/`npm_source`) and the sandbox root computation
//! the loader hands to `pir-node`.
//!
//! Every Node builtin op itself lives in `crates/pir-node`: this module only
//! parses the JSON payload once and forwards it, so there is exactly one
//! implementation of each module (including its `NodeError` shape, the capped
//! readers and the libuv errno tables, which all come from `pir_node`).

use std::path::{Path, PathBuf};

use rquickjs::Object;

use super::*;
use crate::pir_node::error::{NodeError, NodeResult};

// ---------------------------------------------------------------------------
// Registration + dispatch
// ---------------------------------------------------------------------------

/// Install the legacy string entry `__pir_host.node(module, op, payloadJson)`.
/// Only the wire lives here; [`super::node_string_call`] dispatches into
/// `pir-node`, which owns every implementation.
pub(super) fn register_node_host_fns(
    host: &Object,
    runtime: &Arc<crate::pir_node::NodeRuntime>,
) -> rquickjs::Result<()> {
    let runtime = runtime.clone();
    host.set(
        "node",
        Func::from(
            move |module: String, op: String, payload: String| -> String {
                super::node_string_call(&runtime, &module, &op, &payload)
            },
        ),
    )?;
    Ok(())
}

/// Borrowing payload accessor for the fields that are only read: the text
/// stays inside the parsed payload instead of being copied into an owned
/// `String` that is dropped right after use.
fn payload_text<'a>(payload: &'a JsonValue, key: &str) -> Result<&'a str, NodeError> {
    payload
        .get(key)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| NodeError::new("EINVAL", format!("missing string payload field `{key}`")))
}

// ---------------------------------------------------------------------------
// Path resolution + write sandbox
// ---------------------------------------------------------------------------

/// Effective sandbox roots: the loader allow-list, the pi config root and the
/// runtime cwd. These roots govern write-side checks; Node read operations are
/// intentionally broader for pi compatibility, so extensions are not an OS
/// sandbox (see `docs/extensions.md`).
pub(super) fn effective_roots(
    state: &Arc<StdMutex<RuntimeState>>,
    allowed_roots: &Arc<StdMutex<Vec<PathBuf>>>,
) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = allowed_roots
        .lock()
        .map(|roots| roots.clone())
        .unwrap_or_default();
    let agent_dir = pir_agent_dir();
    // Allowing `~/.pi/agent` (with credentials) while rejecting sibling
    // extension data dirs (`~/.pi/<ext>`, e.g. context-mode's sessions) was
    // not coherent; the whole pi config root is the extension data boundary.
    if let Some(pi_root) = agent_dir.parent() {
        roots.push(pi_root.to_path_buf());
    }
    roots.push(agent_dir);
    // Extensions use os.tmpdir() as scratch space (pi-subagents'
    // `pi-subagents-<scope>` temp root and result dirs are created during
    // load); the OS temp dir is the designated per-process scratch area.
    roots.push(std::env::temp_dir());
    roots.push(lock_state(state).config.cwd.clone());
    roots
        .into_iter()
        .map(|root| normalize_for_check(&root))
        .collect()
}

pub(super) use crate::pir_node::bridge::normalize_for_check;

pub(super) fn npm_resolve_op(payload: &JsonValue) -> NodeResult {
    use crate::extensions::api::node_shims::canonical_node_name;
    use crate::extensions::loader::npm_resolve::{
        module_kind, resolve_bare_searching, resolve_path_specifier, ModuleKind, ResolveMode,
    };

    let dir = PathBuf::from(payload_text(payload, "dir")?);
    let spec = payload_text(payload, "spec")?;
    let mode = match payload.get("mode").and_then(JsonValue::as_str) {
        Some("require") => ResolveMode::Require,
        _ => ResolveMode::Esm,
    };
    // Builtins win over node_modules for both spellings (Node precedence).
    if let Some(canonical) = canonical_node_name(spec) {
        let name = canonical.trim_start_matches("@node/");
        return Ok(serde_json::json!({ "kind": "builtin", "name": name }));
    }
    // Bare-package virtual shims (better-sqlite3): a real npm package sits in
    // node_modules, but its native binding cannot load in this runtime — the
    // virtual shim wins so `require("better-sqlite3")` resolves like a
    // builtin and hands back the host-backed JS implementation.
    if let Some(alias) = crate::extensions::api::shims::canonical_bare_package_alias(spec) {
        return Ok(serde_json::json!({ "kind": "builtin", "name": alias }));
    }
    // `node:` outside the shimmed table keeps the scan-stage wording.
    if spec.starts_with("node:") {
        return Ok(serde_json::json!({
            "kind": "error",
            "code": "ERR_UNKNOWN_BUILTIN_MODULE",
            "message": format!(
                "unsupported dependency `{spec}`: npm/node modules are not available in this runtime"
            ),
        }));
    }
    let resolved =
        if spec.starts_with('.') || spec.starts_with('/') || Path::new(spec).is_absolute() {
            resolve_path_specifier(&dir, spec)
        } else {
            // The search roots cover standalone-script requires (`pir js`):
            // a script has no extension directory to derive an npm root
            // from, so the user npm root backs the walk-up (NODE_PATH
            // fallback semantics, same as the loader's ESM path).
            resolve_bare_searching(
                &dir,
                &crate::extensions::loader::bare_search_roots(),
                spec,
                mode,
            )
            .map(|resolved| resolved.path)
        };
    let path = match resolved {
        Ok(path) => path,
        Err(error) => return Ok(resolve_error_value(&error)),
    };
    let kind = module_kind(&path);
    if kind == ModuleKind::Native {
        return Ok(serde_json::json!({
            "kind": "error",
            "code": "ERR_DLOPEN_DISABLED",
            "message": "native addons (.node) are not supported in this runtime",
        }));
    }
    Ok(serde_json::json!({
        "kind": "file",
        "path": path.to_string_lossy(),
        "moduleKind": match kind {
            ModuleKind::Esm => "esm",
            ModuleKind::Cjs => "cjs",
            ModuleKind::Json => "json",
            ModuleKind::Native => "native",
        },
    }))
}

/// Map a resolve failure onto the `{kind}` value the JS layer consumes:
/// not-found shapes are "missing" (MODULE_NOT_FOUND), everything else is a
/// coded "error".
fn resolve_error_value(error: &crate::extensions::loader::npm_resolve::ResolveError) -> JsonValue {
    use crate::extensions::loader::npm_resolve::ResolveError;
    let kind = match error {
        ResolveError::NotFound { .. } | ResolveError::ModuleNotFound { .. } => "missing",
        _ => "error",
    };
    serde_json::json!({
        "kind": kind,
        "code": error.code(),
        "message": error.to_string(),
    })
}

/// Read + transpile one already-fenced module source for the `__pirNode` npm
/// hook.
pub(super) fn npm_source_value(path: &Path, as_cjs: bool) -> NodeResult {
    use crate::extensions::loader::npm_resolve::{module_kind, ModuleKind};

    let display = path.to_string_lossy().into_owned();
    match module_kind(path) {
        // Without `asCjs` an ESM source stays on the loader's native async
        // pipeline (the empty source is a marker the JS layer never
        // dereferences). With `asCjs` (the require(esm) path) the source is
        // TS-stripped and rewritten to a CommonJS body by `esm_cjs`, so the
        // synchronous CJS wrapper can evaluate it like Node 22+ does.
        ModuleKind::Esm => {
            if !as_cjs {
                return Ok(serde_json::json!({ "kind": "esm", "source": "" }));
            }
            let source = crate::pir_node::modules::fs::read_text_capped(path, "open", &display)?;
            let js = crate::extensions::transpile::transpile(&display, &source)
                .map_err(|error| NodeError::new("ERR_INVALID_SYNTAX", error))?;
            let cjs = crate::extensions::esm_cjs::esm_to_cjs(&display, &js)
                .map_err(|error| NodeError::new(error.code, error.message))?;
            Ok(serde_json::json!({ "kind": "esm", "source": cjs }))
        }
        ModuleKind::Json => {
            let source = crate::pir_node::modules::fs::read_text_capped(path, "open", &display)?;
            Ok(serde_json::json!({ "kind": "json", "source": source }))
        }
        ModuleKind::Cjs => {
            let source = crate::pir_node::modules::fs::read_text_capped(path, "open", &display)?;
            // TS-strip first: CJS files may still carry modern/TS syntax.
            let js = crate::extensions::transpile::transpile(&display, &source)
                .map_err(|error| NodeError::new("ERR_INVALID_SYNTAX", error))?;
            Ok(serde_json::json!({ "kind": "cjs", "source": js }))
        }
        ModuleKind::Native => Err(NodeError::new(
            "ERR_DLOPEN_DISABLED",
            "native addons (.node) are not supported in this runtime",
        )),
    }
}
