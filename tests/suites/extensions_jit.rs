//! The `js-jit` attach seam: does the backend attach, and does the fallback
//! contract hold?
//!
//! Two properties matter and both are cheap to pin:
//!
//! 1. A build without the feature must report `FeatureOff`; a feature-capable
//!    build must report `FeatureOff` until `PIR_EXT_JIT` asks for it, and a real
//!    attempt once it does. This keeps "enabled" from drifting into a fake state.
//! 2. The fallback diagnostic is one line per process, and only when a refusal
//!    actually happened.
//!
//! These live here rather than inline in `src/` because this repository forbids
//! inline test modules in the engine tree (see `source_hygiene`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(feature = "extensions")]
mod tests {
    #[cfg(feature = "js-jit")]
    use pir_core::extensions::runtime::jit::JitStatus;

    /// `PIR_EXT_JIT` is the runtime switch; the build feature only makes the
    /// backend available.
    #[cfg(feature = "js-jit")]
    fn jit_requested() -> bool {
        matches!(
            std::env::var("PIR_EXT_JIT").as_deref(),
            Ok("1") | Ok("on") | Ok("true")
        )
    }

    /// The feature-off build must report `FeatureOff`, and the feature-on build
    /// must follow the operator's request rather than assume one.
    #[test]
    fn status_reports_the_real_state() {
        let rt = rquickjs::AsyncRuntime::new().expect("runtime");

        #[cfg(feature = "js-jit")]
        {
            let (status, _jit) = pir_core::extensions::runtime::block_on(
                pir_core::extensions::runtime::jit::try_attach(&rt),
            )
            .expect("attach");
            if jit_requested() {
                assert!(
                    matches!(
                        status,
                        JitStatus::Attached | JitStatus::AttachRejected | JitStatus::AttachFailed
                    ),
                    "an opted-in js-jit build must report an attempt, got {status:?}"
                );
            } else {
                assert_eq!(
                    status,
                    JitStatus::FeatureOff,
                    "a js-jit build that was not opted in must stay off"
                );
            }
        }

        #[cfg(not(feature = "js-jit"))]
        {
            let status = pir_core::extensions::runtime::block_on(
                pir_core::extensions::runtime::jit::try_attach(&rt),
            )
            .expect("attach");
            assert_eq!(
                format!("{status:?}"),
                "FeatureOff",
                "a feature-off build must be the plain interpreter"
            );
        }
    }

    /// The fallback diagnostic is one-shot per process, and it only fires when
    /// the backend actually refused. On a target that accepts the ABI nothing is
    /// logged, so the assertion follows the real outcome rather than assuming a
    /// rejection — an earlier version asserted the log unconditionally and failed
    /// the moment attach started succeeding.
    #[cfg(feature = "js-jit")]
    #[test]
    fn fallback_diagnostic_matches_the_attach_outcome() {
        use pir_core::extensions::runtime::jit::{fallback_logged, try_attach, JitStatus};

        let rt = rquickjs::AsyncRuntime::new().expect("runtime");
        let (status, _) = pir_core::extensions::runtime::block_on(try_attach(&rt)).expect("attach");
        let logged = fallback_logged();
        match status {
            // Not asked for, or accepted: nothing was refused, nothing logged.
            JitStatus::FeatureOff | JitStatus::Attached => {
                assert!(!logged, "only a refused attach logs a fallback line")
            }
            _ => assert!(
                logged,
                "a refused attach must log exactly one fallback line"
            ),
        }
        // One-shot: a second runtime must not change either answer.
        let (status2, _) =
            pir_core::extensions::runtime::block_on(try_attach(&rt)).expect("attach");
        assert_eq!(fallback_logged(), logged);
        assert_eq!(status2, status);
    }
}
