//! Mode and phase domain types.
//!
//! A mode is a **label**, not a variant of a closed enum. The engine no longer
//! knows that `foreman` or `plan` exist: each mode is a `ModeDefinition` a
//! plugin registers (see `pir_core::plugins::mode_registry`), and this crate
//! owns only the identity ([`ModeId`]) and the shared phase vocabulary
//! ([`Phase`]). That is what lets a third-party plugin define a mode without
//! touching the engine.
//!
//! The host persists labels, not discriminants, so [`ModeId`] serializes as a
//! plain string and an unknown label can only ever fall back to
//! [`ModeId::normal`] — forward/backward compatibility across builds is the
//! parser's job, not a match arm's.

use std::fmt;

use serde::{Deserialize, Serialize};

/// The wire label of the baseline session mode: no mode plugin is governing.
pub const NORMAL_LABEL: &str = "normal";

/// The evidence judge the built-in modes use. It is also the only judge name
/// a journal written before `judge_agent` existed can carry, which is why the
/// replay recognizes it as the judge role when the mode config does not name
/// one (see [`crate::journal::read_state`]).
pub const DEFAULT_JUDGE_AGENT: &str = "reviewer";

/// Identity of a session mode.
///
/// ```
/// use pir_builtin_mode::ModeId;
///
/// let plan = ModeId::new("plan");
/// assert_eq!(plan.label(), "plan");
/// assert_eq!(plan.to_string(), "plan");
/// assert!(!plan.is_normal());
/// // Parsing preserves any label: the identity is the string.
/// assert_eq!(ModeId::from_label("audit").label(), "audit");
/// // Only an empty label has no identity to preserve.
/// assert_eq!(ModeId::from_label(""), ModeId::normal());
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModeId(String);

impl Default for ModeId {
    fn default() -> Self {
        Self::normal()
    }
}

impl fmt::Debug for ModeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl fmt::Display for ModeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl ModeId {
    /// The baseline mode.
    pub fn normal() -> Self {
        Self(NORMAL_LABEL.to_owned())
    }

    /// A mode by its wire label. The label is the identity: `ModeId::new("plan")`
    /// is equal to every other `ModeId::new("plan")`.
    pub fn new(label: impl Into<String>) -> Self {
        Self(label.into())
    }

    /// The wire label, as stored in settings, the lane sidecar and the journal.
    pub fn label(&self) -> &str {
        &self.0
    }

    /// Whether this is the baseline (ungoverned) mode.
    pub fn is_normal(&self) -> bool {
        self.0 == NORMAL_LABEL
    }

    /// Parse a label; only an empty one falls back to [`ModeId::normal`].
    ///
    /// An unregistered label is deliberately **not** coerced here: this crate
    /// has no registry, so it cannot tell a plugin-defined mode from a typo.
    /// The host resolves that question (it owns the mode registry) and coerces
    /// an unregistered label to the baseline there, keeping the same
    /// forward/backward compatibility rule the closed enum had.
    pub fn from_label(value: &str) -> Self {
        if value.trim().is_empty() {
            Self::normal()
        } else {
            Self(value.to_owned())
        }
    }
}

impl From<&str> for ModeId {
    fn from(value: &str) -> Self {
        Self::from_label(value)
    }
}

impl PartialEq<str> for ModeId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

/// The advisory phase rendered under the mode badge.
///
/// Phase stays a closed vocabulary: every mode reports progress in the same
/// terms, so a mode definition only chooses its *initial* phase. A mode that
/// needs a richer state machine carries it in its own definition.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    #[default]
    Idle,
    Planning,
    Delegating,
    Review,
    Rework,
    Verified,
    Unverified,
}

impl Phase {
    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Planning,
            2 => Self::Delegating,
            3 => Self::Review,
            4 => Self::Rework,
            5 => Self::Verified,
            6 => Self::Unverified,
            _ => Self::Idle,
        }
    }

    /// The persisted/journal label (upper-case, as used by the engine).
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Planning => "PLANNING",
            Self::Delegating => "DELEGATING",
            Self::Review => "REVIEW",
            Self::Rework => "REWORK",
            Self::Verified => "VERIFIED",
            Self::Unverified => "UNVERIFIED",
        }
    }

    pub fn from_label(value: &str) -> Option<Self> {
        match value {
            "IDLE" => Some(Self::Idle),
            "PLANNING" => Some(Self::Planning),
            "DELEGATING" => Some(Self::Delegating),
            "REVIEW" => Some(Self::Review),
            "REWORK" => Some(Self::Rework),
            "VERIFIED" => Some(Self::Verified),
            "UNVERIFIED" => Some(Self::Unverified),
            _ => None,
        }
    }
}
