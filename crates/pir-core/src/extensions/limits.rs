//! Settings-scope resolution for the engine limits.
//!
//! The limit *values* and their env/`extensionLimits` precedence moved to the
//! standalone `pir-js-runtime` crate with the rest of the QuickJS host (see
//! `pir_js_runtime::limits`). What stays here is the one thing that needs the
//! host's settings files: reading the GLOBAL scope and returning the
//! `extensionLimits` object. A project `settings.json` must never loosen the
//! engine limits, so the loader is called untrusted and only the global scope
//! is consulted.

use std::path::Path;

use crate::config::settings::SettingsManager;
use pir_js_runtime::limits_settings::ExtensionLimitsSettings;

// Every limit value, default, env name and resolution rule lives in the
// runtime crate now. This glob keeps `crate::extensions::limits::<item>` (and
// `pir::extensions::limits::<item>`) resolving exactly as before.
pub use pir_js_runtime::limits::*;

/// [`global_settings`] against an explicit global directory (the test seam;
/// keeps the scope decision in one place).
///
/// Per-field parse diagnostics of the settings file are routed through
/// `ext_diag_debug!`: an invalid `extensionLimits` value is ignored, never
/// fatal, and the host's startup printer already reported the file problem
/// once (PIR-BIN-071/072).
pub fn global_settings_from_dir(global_dir: &Path) -> ExtensionLimitsSettings {
    let manager = SettingsManager::load(
        global_dir, global_dir, global_dir,
        // Untrusted: the project scope must not contribute to engine limits.
        false,
    );
    for message in manager
        .error_messages()
        .into_iter()
        .chain(manager.warning_messages())
    {
        crate::ext_diag_debug!("pir-ext: global settings: {message}");
    }
    manager
        .settings
        .extension_limits
        .clone()
        .unwrap_or_default()
}
/// The host's whole settings snapshot answers the runtime's limit seam: the
/// `extensionLimits` section is one field of it.
impl pir_js_runtime::limits::ExtensionLimitsSource for crate::config::settings::Settings {
    fn extension_limits(
        &self,
    ) -> Option<&pir_js_runtime::limits_settings::ExtensionLimitsSettings> {
        self.extension_limits.as_ref()
    }
}
