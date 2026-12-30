//! The workspace's one boolean-environment rule.
//!
//! Re-exported from [`pir_ai_types::flag`] so `pir-core` and the engine-free
//! crates (`pir-js-runtime`) share the same reader: `PI_X=TRUE`, `pi_x=yes`
//! and `PI_X=on` all mean on, and a default-on switch only turns off on an
//! explicit falsey value.

pub use pir_ai_types::flag::{enabled, enabled_or, is_truthy};
