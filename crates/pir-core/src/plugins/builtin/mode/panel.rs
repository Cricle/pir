//! The foreman panel's pure text shapes: the format lives in
//! `pir-builtin-mode`.
//!
//! Re-exported so the plugin keeps the historical `super::panel::…` paths
//! while there is exactly one definition — and so a front end that compiles
//! without this builtin can still name the renderer.

pub use pir_builtin_mode::panel::*;
