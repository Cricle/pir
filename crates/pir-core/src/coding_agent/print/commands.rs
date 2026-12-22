use super::*;

/// Apply the session-control actions a print-dispatched command recorded
/// (`ctx.newSession` / `ctx.fork` / `ctx.switchSession` / `ctx.navigateTree`
/// / `ctx.reload`), shared by the JS and native dispatch branches.
///
/// Only the actions stamped with THIS host's identity are claimed — actions
/// recorded by other hosts stay queued for their owner. The print host is the
/// one host for both output modes: `SessionOrigin::for_runtime_mode` maps the
/// text-print `"print"` label AND the `--mode json` `"json"` label to
/// [`SessionOrigin::Print`](crate::agent_session::SessionOrigin::Print), so a
/// json-print extension command's `ctx.fork(entryId)` reaches this same
/// storage seam (PIR-BIN-052's residual). Each claimed action
/// is consumed even when its application fails; an ephemeral run
/// (`--no-session`, `None` storage) keeps `newSession` in-memory like the
/// upstream runtimeHost (agent-session-runtime.ts:236-240) and rejects the
/// leaf-bound actions it cannot satisfy (an entry fork is already refused at
/// record time — `commandAction`, PIR-BIN-107).
pub(crate) async fn apply_print_command_actions(
    name: &str,
    session: &SharedSession,
    session_dir: &std::path::Path,
    navigate_summary: Option<&crate::agent_session::NavigateSummaryBinding>,
    session_events: Option<PrintSessionEventSink>,
) {
    // Apply the command-context session actions (see the doc above). Only the
    // actions stamped with THIS host's identity are claimed — actions recorded
    // by other hosts stay queued for their owner. Each claimed action is
    // consumed even when its application fails; on an ephemeral run
    // (`--no-session`, `None` storage) `newSession` swaps in an in-memory
    // manager (upstream agent-session-runtime.ts:236-240) and the remaining
    // storage-bound actions are rejected like the upstream runtimeHost
    // without session storage.
    for entry in crate::agent_session::take_session_command_actions_for(
        &crate::agent_session::SessionOrigin::Print,
    ) {
        // Three phases so the provider call for `navigateTree({summarize})`
        // runs with the shared session lock RELEASED (it used to be held for
        // the whole summarizer stream):
        //   1. prepare under the lock — synchronous actions are applied, the
        //      navigate plan (abandoned branch + leaf) is captured;
        //   2. summarize without the lock;
        //   3. re-lock and commit after the leaf re-check.
        let prepared = {
            let mut guard = session.lock().await;
            crate::agent_session::prepare_session_command_to_storage(
                &mut guard,
                session_dir,
                &entry.action,
                navigate_summary,
            )
        };
        let result = match prepared {
            Err(error) => Err(error),
            Ok(crate::agent_session::SessionCommandStep::Applied) => Ok(()),
            Ok(crate::agent_session::SessionCommandStep::Navigate(plan)) => {
                match navigate_summary {
                    Some(binding) => {
                        // The storage-level summarizer entry point takes no
                        // observer (it is shared with hosts that build their
                        // own channel), so the print host scopes the
                        // compaction module's public observer around the call
                        // itself: the summarizer's dropped-stream retry then
                        // reports `summarization_retry_*` (source
                        // `branchSummary`) through the same sink.
                        let generated = match session_events.as_ref() {
                            Some(sink) => {
                                generate_navigation_summary_with_retry_events(
                                    &plan,
                                    binding,
                                    Arc::clone(sink),
                                )
                                .await
                            }
                            None => {
                                crate::agent_session::generate_navigation_summary(&plan, binding)
                                    .await
                            }
                        };
                        match generated {
                            Err(error) => Err(error),
                            Ok(summary) => {
                                let mut guard = session.lock().await;
                                crate::agent_session::commit_navigation_to_storage(
                                    &mut guard, plan, summary,
                                )
                            }
                        }
                    }
                    None => Err(
                        "navigateTree(summarize) requires a provider-backed session host"
                            .to_owned(),
                    ),
                }
            }
        };
        if let Err(error) = result {
            eprintln!("[ext] command:{name}: {:?}: {error}", entry.action);
        }
    }
}
