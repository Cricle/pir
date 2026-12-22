use super::*;

/// Run the agent loop with default lifecycle options.
pub async fn run(deps: LoopDeps, context: Context, signal: Option<AbortSignal>) -> LoopResult {
    run_with_options(deps, context, signal, LoopOptions::default()).await
}
