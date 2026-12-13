//! Re-export of the JS-shim layer that now lives in `pir-js-runtime`.
//!
//! The shims, the virtual module registry, the embedded deflate blobs and the
//! script boot moved to the standalone runtime crate (`pir_js_runtime::api`);
//! the `pi` object surface and the dispatch loop are still written in
//! JavaScript and hosted in QuickJS, so behaviour is unchanged. Everything
//! here keeps its historical `crate::extensions::api::…` path.

pub use pir_js_runtime::api::*;