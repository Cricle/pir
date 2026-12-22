#[allow(unused_imports)] // the facade scope carries the shared types
use super::*;

/// Parse a submitted plan's check-list.
///
/// Lenient on purpose: a model that omits `tasks` still submits a valid plan
/// (the prose and the verification commands are the contract), and a malformed
/// entry is dropped rather than failing the whole submission. Ids are assigned
/// by position so the panel's ordinals match the order the model wrote.
/// A mode label as it starts a sentence: `plan` -> `Plan`, `audit-log` ->
/// `Audit-log`.
///
/// Sentence case rather than upper case because these strings are prose a user
/// reads ("Plan mode: ..."), while the status cell is an uppercase badge. The
/// two served different purposes and must not share one transform.
pub(crate) fn mode_label_sentence_case(label: &str) -> String {
    let mut chars = label.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}
