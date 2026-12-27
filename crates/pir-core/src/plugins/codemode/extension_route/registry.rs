use super::*;

pub(in crate::plugins::codemode) fn default_run_mode() -> String {
    "execute".to_owned()
}

/// The host↔JS session registry. Process-global (the host fns are `'static`
/// closures) and keyed by a monotonic id that is never reused.
pub(in crate::plugins::codemode) fn extension_runs(
) -> &'static StdMutex<std::collections::HashMap<u64, Arc<SandboxSession>>> {
    static RUNS: std::sync::OnceLock<
        StdMutex<std::collections::HashMap<u64, Arc<SandboxSession>>>,
    > = std::sync::OnceLock::new();
    RUNS.get_or_init(|| StdMutex::new(std::collections::HashMap::new()))
}

pub(in crate::plugins::codemode) fn next_extension_run_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

/// The VM fingerprint a deterministic run reports (`onStarted`): stable per
/// engine + protocol version. Upstream hashes the compiled wasm module; pir's
/// VM is the native QuickJS compiled into the host binary, so the fingerprint
/// changes with the sandbox protocol instead — a replay that stored the
/// fingerprint still detects a different VM.
pub fn extension_engine_fingerprint() -> String {
    format!(
        "pir-quickjs-native/{}",
        worker::CODEMODE_WORKER_PROTOCOL_VERSION
    )
}
