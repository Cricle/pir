//! Non-fatal keymap problems. Loading never fails a session because one
//! binding is wrong; it reports what was ignored or shadowed instead.

/// One diagnostic class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticKind {
    UnknownId,
    InvalidChord,
    DuplicateModifier,
    Shadowed,
    ReservedConflict,
    UnsupportedId,
}

impl DiagnosticKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::UnknownId => "unknown id",
            Self::InvalidChord => "invalid chord",
            Self::DuplicateModifier => "duplicate modifier",
            Self::Shadowed => "shadowed",
            Self::ReservedConflict => "reserved conflict",
            Self::UnsupportedId => "unsupported id",
        }
    }
}

/// One diagnostic row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub kind: DiagnosticKind,
    pub id: Option<String>,
    pub message: String,
}
