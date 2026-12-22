use super::*;

/// `/check`: inspect, replace, or clear the declared verification command.
///
/// The `--check` flag had no in-session exit: it wrote `<session>.checks.json`,
/// the session restored it on every start, and the only way to change it was
/// to start a new session or delete the sidecar by hand. This command is that
/// exit.
///
/// A change is refused while a run is in flight: the declared check arms the
/// settle gate at the prompt boundary, so mutating it mid-run would change the
/// promise a run is already being judged by.
pub(crate) fn handle_check_command(state: &Arc<ModeState>, args: &str) -> CommandOutcome {
    let args = args.trim();
    let (subcommand, rest) = match args.split_once(char::is_whitespace) {
        Some((head, tail)) => (head.to_ascii_lowercase(), tail.trim()),
        None => (args.to_ascii_lowercase(), ""),
    };
    // Busy guard: the checks arm a contract at the next prompt boundary, so a
    // change mid-run would retroactively alter what this run is graded on.
    if let Some(context) = state.context() {
        if let Some(session) = context.session() {
            if !session.is_idle() {
                return CommandOutcome {
                    ok: false,
                    error: Some(BUSY_MESSAGE.to_owned()),
                };
            }
        }
    }
    match subcommand.as_str() {
        "" | "show" | "status" => {
            let checks = state.declared_checks();
            if checks.is_empty() {
                return CommandOutcome {
                    ok: true,
                    error: Some(
                        "No declared check in this session. Set one with /check set <command>, \
                         or start with --check <command>."
                            .to_owned(),
                    ),
                };
            }
            let source = state.check_source().as_str();
            let mut text = format!(
                "Declared check ({source}): {}",
                checks
                    .iter()
                    .map(|check| format!("`{check}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            if state
                .active_contract()
                .is_some_and(|contract| !contract.plan.trim().is_empty())
            {
                text.push_str(
                    "\nAn approved plan's contract is active; it takes precedence over this check.",
                );
            }
            CommandOutcome {
                ok: true,
                error: Some(text),
            }
        }
        "set" => {
            let command = rest.trim();
            if command.is_empty() {
                return CommandOutcome {
                    ok: false,
                    error: Some("Usage: /check set <command>".to_owned()),
                };
            }
            if let Some(vacuous) = vacuous_check_command(command) {
                return CommandOutcome {
                    ok: false,
                    error: Some(format!(
                        "`{vacuous}` cannot fail, so it would verify nothing. Name a command that \
                         actually exercises the work."
                    )),
                };
            }
            state.set_declared_checks(vec![command.to_owned()]);
            state.set_check_source(CheckSource::Flag);
            if let Some(context) = state.context() {
                persist_declared_checks(&context, &[command.to_owned()], CheckSource::Flag);
            }
            state.refresh_status();
            CommandOutcome {
                ok: true,
                error: Some(format!(
                    "Declared check set to `{command}`. The next prompt must run it (verbatim) \
                     and show a successful result before reporting done."
                )),
            }
        }
        "clear" => {
            let had = !state.declared_checks().is_empty();
            state.set_declared_checks(Vec::new());
            state.set_check_source(CheckSource::None);
            // Drop the persisted sidecar: leaving it would make `/check clear`
            // a session-only change that comes back on the next start.
            if let Some(context) = state.context() {
                delete_declared_checks(&context);
            }
            // A declared-check floor is the contract a `--check` line armed;
            // retiring it is what makes the clear real. An approved plan's
            // contract is NOT touched here (that needs `/plan clear --force`),
            // so say so instead of pretending the floor never existed.
            let retired = state
                .active_contract()
                .is_some_and(|contract| contract.plan.trim().is_empty());
            if retired {
                // Shared with `/plan clear --force`: one cancellation
                // implementation keeps the journal line and the cleared pass
                // markers from drifting between the two entry points.
                cancel_active_contract(state, "", Some("cleared with /check clear"));
            }
            state.refresh_status();
            CommandOutcome {
                ok: true,
                error: Some(match (had, retired) {
                    (true, true) => {
                        "Declared check cleared; the verification gate is retired.".to_owned()
                    }
                    (true, false) => "Declared check cleared.".to_owned(),
                    (false, _) => "No declared check to clear.".to_owned(),
                }),
            }
        }
        _ => CommandOutcome {
            ok: false,
            error: Some("Usage: /check | /check set <command> | /check clear".to_owned()),
        },
    }
}
