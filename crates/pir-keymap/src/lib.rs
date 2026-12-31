//! Engine-free keybinding policy.
//!
//! One chord grammar, one binding registry, one scope-aware resolver and one
//! immutable snapshot. The TUI owns key events and handlers; this crate owns
//! what a chord means and which binding wins.

#![deny(unsafe_code)]

mod chord;
mod definition;
mod diagnostics;
mod registry;
mod resolve;
mod snapshot;

pub use chord::{parse_chord, parse_chords, KeyChord, KeyCode};
pub use definition::{BindingDef, BindingKind, DefaultKeys, KeyPlatform, KeyScope};
pub use diagnostics::{Diagnostic, DiagnosticKind};
pub use registry::{definition_by_id, legacy_alias, KEYMAP_DEFINITIONS, LEGACY_ALIASES};
pub use resolve::{
    resolve, user_layer_from_value, Contribution, EffectiveBinding, ResolveInput, ResolveOutput,
    ResolveSource, UserEntry, UserLayer,
};
pub use snapshot::{Conflict, KeymapSnapshot, ScopeTable};
