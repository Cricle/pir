#[allow(unused_imports)] // the facade scope carries the shared types
use super::*;

/// Sidecar for the declared verification checks (`--check`).
///
/// Deliberately a separate file from `<session>.mode.json`: the mode sidecar
/// is rewritten wholesale by every mode transition, so a field stored there
/// would be lost the first time the user switches mode. Two files, two
/// owners, no read-modify-write dance.
pub(crate) const DECLARED_CHECKS_SUFFIX: &str = ".checks.json";
