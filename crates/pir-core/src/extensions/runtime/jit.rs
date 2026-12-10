//! Tiered JIT attach for the extension runtime (`js-jit` feature).
//!
//! The engine edge is the `quickjs-jit` distribution, whose interpreter is the
//! same QuickJS-NG baseline `rquickjs` pinned, so a build without a backend is
//! behaviourally the engine `pir` had before. `js-jit` links
//! `quickjs-jit-runtime` (the Cranelift backend) and attaches it per runtime in
//! [`try_attach`]; the attach, the fallback contract, and the policy below live
//! here.
//!
//! ## Policy: `BaselineOnly`, and why
//!
//! Measured on this host over 14 ordinary JavaScript shapes (one compile
//! worker), wall-time speedup against the same crate as a plain interpreter:
//! `Automatic` (upstream default) won 7/14 with a 0.66x worst case;
//! `BaselineOnly` won 11/14 with nothing below 0.9x. `Automatic` also tripped a
//! reproducible, order-dependent Cranelift panic that `BaselineOnly` never
//! reaches (Tier 2 is the panicking level). So the fork selects `BaselineOnly`.
//!
//! The fork gates three things the upstream `BaselineOnly` path left open, each
//! verified before the patch: a leaf/hot-entry function that cannot repay its
//! native entry cost is refused before the queue (upstream gated it only in the
//! Tier 2 scan `BaselineOnly` never runs); an installed Baseline whose measured
//! per-entry time is dominated by bookkeeping is demoted back to the
//! interpreter by the same measurement; and a Cranelift panic terminally
//! blacklists on the first attempt instead of re-running the identical unwind.
//!
//! ## Fallback contract
//!
//! Attach is offered, never required. A target the engine marks experimental
//! (windows-msvc, macos-arm64), an ABI mismatch, or an already-attached runtime
//! logs one line per process and leaves the interpreter running; tools, hooks
//! and limits are unaffected, so the opt-in cannot drift into a fake "enabled".
//!
//! ## Why it is not the default, even with the fixes
//!
//! The gates make the backend *safe*, not *free*: extension modules are
//! call-dense short bursts where compile/entry cost is barely repaid (the real
//! `pi-tool-repair` plugin measures a small net loss under JIT, ~+5 MB and a
//! slower turn — see `docs/extensions.md`). The feature therefore makes the
//! backend *available*; `PIR_EXT_JIT=1` turns it *on*. `js-jit` stays out of
//! `full` and the release build: generating native code from arbitrary plugin
//! input is a new failure surface not validated on every published target.

#[cfg(feature = "js-jit")]
use std::sync::atomic::{AtomicBool, Ordering};

/// Outcome of offering the runtime to the backend, for callers that surface it
/// (`/status`, tests). The runtime is usable in every case.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub enum JitStatus {
    /// The feature is compiled out; the engine is the plain interpreter.
    FeatureOff,
    /// A tiered backend is attached and compiling.
    Attached,
    /// The backend refused the ABI; the interpreter keeps running.
    AttachRejected,
    /// Attach failed for an environmental reason; the interpreter keeps running.
    AttachFailed,
}

/// Process-wide one-shot guard for the fallback diagnostic. The runtime is
/// rebuilt on `/reload` and once per subagent/worker, so repeating the same
/// message per runtime would be noise.
#[cfg(feature = "js-jit")]
static FALLBACK_LOGGED: AtomicBool = AtomicBool::new(false);

/// The attached backend, kept alive for the lifetime of the runtime.
///
/// Dropping it detaches; `JitRuntimeGuard` order does the same on reload.
#[cfg(feature = "js-jit")]
pub struct JitHandle {
    jit: rquickjs_jit::Jit,
}

#[cfg(feature = "js-jit")]
impl JitHandle {
    /// Performs pending backend work (compilation results, retirement).
    ///
    /// The backend compiles on its own thread and publishes through a
    /// coordinator, so this has to be pumped. Called from the actor's idle
    /// drain and never blocks on the compiler.
    ///
    /// Guarded on real work: `Jit::poll` clones the whole metrics snapshot to
    /// feed a diagnostic callback, which is cheap once but not once per job
    /// round. A pump with nothing queued and nothing compiling cannot publish
    /// anything, so skipping it costs nothing and keeps the drain hot path
    /// free of the clone.
    pub fn poll(&self) {
        if self.jit.has_pending_work() {
            self.jit.poll();
        }
    }
}

/// Offer a freshly built runtime to the tiered backend.
///
/// Returns the status and the handle that keeps the backend attached. The
/// runtime is usable in every case. Deliberately infallible from the boot
/// path's point of view: a target where the engine ABI is marked experimental
/// must lose speed, never the JS extension runtime itself.
#[cfg(feature = "js-jit")]
pub async fn try_attach(rt: &rquickjs::AsyncRuntime) -> (JitStatus, Option<JitHandle>) {
    // Opt-in at runtime, not just at build time. The `js-jit` feature makes the
    // backend *available*; `PIR_EXT_JIT=1` turns it *on*. Measured reason: this
    // policy is a large win on pure-arithmetic loops (1.74x) and a loss on the
    // call-dense shape extension modules are made of (0.80x), so defaulting it
    // on would slow down the thing pir actually runs. An operator who knows
    // their extension is compute-heavy can ask for it.
    if !jit_requested() {
        return (JitStatus::FeatureOff, None);
    }
    match rquickjs_jit::Jit::new_async(rt, jit_config()).await {
        Ok(jit) => (JitStatus::Attached, Some(JitHandle { jit })),
        Err(error) => {
            if !FALLBACK_LOGGED.swap(true, Ordering::Relaxed) {
                crate::ext_diag!(
                    "pir-ext: js-jit backend not attached ({error}); \
                     running the QuickJS interpreter"
                );
            }
            let rejected = matches!(
                error,
                rquickjs_jit::JitError::UnsupportedPlatform
                    | rquickjs_jit::JitError::Abi(_)
                    | rquickjs_jit::JitError::Backend(_)
            );
            let status = if rejected {
                JitStatus::AttachRejected
            } else {
                JitStatus::AttachFailed
            };
            (status, None)
        }
    }
}

/// Whether the one-shot fallback diagnostic has fired in this process.
///
/// Exposed for the integration tests that pin the honest-fallback contract;
/// nothing in the engine reads it.
#[cfg(feature = "js-jit")]
pub fn fallback_logged() -> bool {
    FALLBACK_LOGGED.load(Ordering::Relaxed)
}

/// Whether the operator asked for the backend in this process.
#[cfg(feature = "js-jit")]
fn jit_requested() -> bool {
    matches!(
        std::env::var("PIR_EXT_JIT").as_deref(),
        Ok("1") | Ok("on") | Ok("true")
    )
}

/// The policy the measurements justify.
///
/// `workers(1)`: one compile thread. Measured both ways: an isolated
/// compile-only benchmark favours 4 workers (40 kernels: 386 ms → 232 ms), but
/// in the real event-driven extension runtime the main JS thread is executing
/// hooks while the backend compiles, and extra compile threads contend with it —
/// 20 heavy plugins over 10 turns ran 3597 ms with 4 workers versus 3079 ms with
/// 1. One worker keeps the compiler off the JS thread's cores.
///
/// `BaselineOnly`: see the module docs. `Automatic`/`Optimize` (Tier 2) measured
/// identical on real kernels (320 ms either way for a 2000-call heavy handler)
/// and reintroduce the reproducible Cranelift panic this fork otherwise
/// contains, so Tier 1 is the right terminal tier.
#[cfg(feature = "js-jit")]
fn jit_config() -> rquickjs_jit::JitConfig {
    // A build error here is unreachable while the values above stay in range.
    // `unwrap_or_default` falls back to the builder's defaults so a tuning value
    // can never fail boot.
    rquickjs_jit::JitConfig::builder()
        .workers(1)
        .tier_policy(rquickjs_jit::JitTierPolicy::BaselineOnly)
        .build()
        .unwrap_or_default()
}

/// Same contract for builds without the feature: nothing to do, no log, and no
/// handle to hold. The caller stores the handle under the same `cfg`, so this
/// signature deliberately differs in the second element.
#[cfg(not(feature = "js-jit"))]
pub async fn try_attach(_rt: &rquickjs::AsyncRuntime) -> JitStatus {
    JitStatus::FeatureOff
}
