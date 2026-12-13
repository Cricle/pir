//! JS-side shims, virtual modules and the boots that install them.
//!
//! The `pi` object surface, per-event `ctx` construction, handler dispatch
//! (registration order + per-handler error isolation), tool/command registries
//! and the load/commit/discard lifecycle are all implemented in JavaScript
//! (hosted in QuickJS); the Rust host talks to it through a small
//! `__pir_host` function table (registered in [`crate::runtime`]) and
//! JSON-string arguments. Keeping the dispatch loop in JS avoids storing
//! JS values on the Rust side.

pub mod bytecode;
pub mod embedded;
pub mod node_shims;
mod prelude;
pub mod shims;

pub use prelude::{HOST_PRELUDE, HOST_PRELUDE_MODULE};

/// Script-mode boot overlay (`pir js` argv/execPath/execArgv + real-stdio
/// console + `process.exit`).
///
/// Embedded in this crate so a packaged build does not reach outside its own
/// source tree. The `pir` binary reads it through [`script_boot_source`] rather
/// than `include_str!`, and the AOT path needs the bytes for the bytecode
/// generator as well.
pub const SCRIPT_BOOT: &str = include_str!("../../assets/js/script_boot.js.txt");

/// The script-mode boot overlay source (see [`SCRIPT_BOOT`]).
pub fn script_boot_source() -> &'static str {
    SCRIPT_BOOT
}

/// Every embedded JS shim asset as `(source file name, blob)`.
///
/// Aggregates the three `api` registries with the worker boot overlay the
/// runtime host finds embeds, so the byte-identity test in `g_extensions` can
/// walk exactly the set that is `include_bytes!`-embedded.
pub fn all_shims() -> Vec<(&'static str, &'static embedded::Shim)> {
    let mut shims = Vec::with_capacity(90);
    shims.extend_from_slice(prelude::SHIMS);
    shims.extend_from_slice(shims::SHIMS);
    shims.extend_from_slice(node_shims::SHIMS);
    shims.extend_from_slice(crate::runtime::worker_shim_manifest());
    shims
}

/// Every virtual module the loader can resolve, as `(canonical name, shim)`.
/// The AOT generator compiles each one under its canonical name so QuickJS's
/// module cache (keyed by the resolved name) sees a single instance.
pub fn all_virtual_modules() -> Vec<(&'static str, &'static embedded::Shim)> {
    let mut modules = shims::known_modules();
    modules.extend(node_shims::known_modules());
    modules
}
