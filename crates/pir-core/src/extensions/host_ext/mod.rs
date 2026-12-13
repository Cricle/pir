//! Agent-side host functions for the JS runtime.
//!
//! The runtime crate owns `__pir_host`'s base table (node builtins, stdio,
//! js-jit, and the context/module read surfaces) and the C-ABI `__pir_native`
//! tier. A few entries cannot live there: they reach the agent — the nested
//! tool scheduler (`ctx.executeTool`), the session-command bridge and the
//! codemode sandbox. Those are registered here, through the runtime's
//! [`pir_js_runtime::host_seams::HostFnExtension`] seam, so a standalone
//! embedder simply installs none of it and the prelude's fallbacks answer.
//!
//! This module is also where the `pi.exec` child runner's abort registry lives:
//! the runner itself (spawn, output budget, cancellation) is engine work and
//! stays in `pir_js_runtime::runtime::exec`; what binds it to a JS call id is
//! the `execAbort` host fn below.

use std::sync::{Arc, Mutex as StdMutex};

use pir_js_runtime::runtime::RuntimeState;
use rquickjs::{Ctx, Object};

mod codemode_fns;
mod tool_exec_fns;

/// The extension the runtime calls once per runtime build.
pub struct AgentHostFns;

impl pir_js_runtime::host_seams::HostFnExtension for AgentHostFns {
    fn register(
        &self,
        _ctx: &Ctx<'_>,
        host: &Object<'_>,
        state: &Arc<StdMutex<RuntimeState>>,
        fence: pir_js_runtime::host_seams::HostPathFence,
    ) -> rquickjs::Result<()> {
        // Host-backed SDK `SessionManager` ops use the same effective roots as
        // the fs/sqlite bridges; opening or forking a transcript must not
        // become a side door around the runtime path fence.
        let effective_roots = fence
            .effective_roots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let session_fence =
            crate::agent_session::ext_session_ops::SessionPathFence::with_shared_roots(
                effective_roots,
                fence.allowed_roots,
                fence.cwd,
            );
        crate::agent_session::ext_session_ops::register_ext_session_ops(host, session_fence)?;
        tool_exec_fns::register_tool_exec_host_fns(host, state)?;
        codemode_fns::register_codemode_host_fns(host, state)?;
        Ok(())
    }
}

/// Install the agent's host-function extension (idempotent; first wins).
///
/// Called by the extension host's startup path; a bare `pir_js_runtime`
/// embedder that never calls this keeps the null default.
pub fn install() {
    pir_js_runtime::host_seams::install_host_fn_extension(Arc::new(AgentHostFns));
}
