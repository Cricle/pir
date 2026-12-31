//! One truthiness rule for boolean environment switches.
//!
//! The workspace grew several subtly different readers: `env_flag` accepted
//! `1/true/yes`, `is_truthy_env_flag` accepted the same three, the config
//! override parser compared `"true" || "1"` case-SENSITIVELY, a default-on
//! context-mode switch inverted a disable list, and `pir-js-runtime` carried a
//! byte-identical copy of the helper. `PI_X=TRUE` therefore enabled some
//! switches and not others. Every call site now routes through this module.

/// Whether an environment VALUE spells "on": `1`, `true`, `yes` or `on`,
/// trimmed and case-insensitive. Anything else (including an empty or absent
/// value) is off.
pub fn is_truthy(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Whether the environment variable `name` is on (unset = off).
pub fn enabled(name: &str) -> bool {
    enabled_or(name, false)
}

/// Whether the environment variable `name` is on, with `default` for the
/// unset case (a default-on switch: only an explicit falsey value turns it
/// off).
pub fn enabled_or(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(value) => is_truthy(Some(&value)),
        // A non-Unicode value (only reachable through `var_os`) cannot spell
        // any of the accepted tokens; it keeps the caller's default.
        Err(_) => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truthy_spellings_are_case_insensitive_and_trimmed() {
        for value in ["1", "true", "TRUE", " True ", "yes", "YES", "on", "ON"] {
            assert!(is_truthy(Some(value)), "{value:?} must be on");
        }
        for value in ["", "0", "false", "FALSE", "no", "off", "maybe", "2"] {
            assert!(!is_truthy(Some(value)), "{value:?} must be off");
        }
        assert!(!is_truthy(None));
    }

    #[test]
    fn the_default_applies_only_when_the_variable_is_unset() {
        // A unique name so a parallel test cannot race the environment.
        let name = format!("PIR_FLAG_TEST_{}", std::process::id());
        std::env::remove_var(&name);
        assert!(!enabled(&name));
        assert!(enabled_or(&name, true));
        std::env::set_var(&name, "OFF");
        assert!(!enabled_or(&name, true));
        std::env::set_var(&name, "YeS");
        assert!(enabled(&name) && enabled_or(&name, false));
        std::env::remove_var(&name);
    }
}
