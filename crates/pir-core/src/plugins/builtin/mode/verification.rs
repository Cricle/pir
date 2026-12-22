use super::*;

/// The model-facing (nudge, cap-warning) pair for a contract's verification
/// gate.
///
/// A contract from an approved plan carries that plan, and the plan wording is
/// correct there. A declared-check floor (`--check`, `PIR_CHECK`) has NO plan —
/// telling the model that "the approved plan is not verified" sends it looking
/// for an approval that never happened (observed on a live `pir print --check`
/// run). Keying the wording off the plan's presence keeps each gate honest
/// without adding a second state flag.
pub fn contract_gate_messages(contract: &ExecutionContract) -> (&'static str, &'static str) {
    if contract.plan.trim().is_empty() {
        (
            DECLARED_CHECK_GATE_MESSAGE,
            DECLARED_CHECK_UNVERIFIED_MESSAGE,
        )
    } else {
        (VERIFICATION_GATE_MESSAGE, VERIFICATION_UNVERIFIED_MESSAGE)
    }
}
