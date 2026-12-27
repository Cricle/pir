use super::*;

/// Read the persisted mode/settings from `<session>.mode.json`. Missing or
/// invalid state loads as normal/default.
pub(super) fn persisted_mode_settings(context: &PluginContext) -> (ModeId, ModeSettings) {
    let Some(path) = sidecar_path(context) else {
        return (ModeId::normal(), ModeSettings::default());
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (ModeId::normal(), ModeSettings::default());
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return (ModeId::normal(), ModeSettings::default());
    };
    // Any label parses; whether this host can *enter* it is the registry's
    // question, answered in `restore_from_context`.
    let mode = value
        .get("mode")
        .and_then(Value::as_str)
        .map(ModeId::from_label)
        .unwrap_or_else(ModeId::normal);
    let settings = value
        .get("settings")
        .cloned()
        .and_then(|settings| serde_json::from_value(settings).ok())
        .unwrap_or_default();
    (mode, settings)
}

pub fn persist_mode(context: &PluginContext, mode: ModeId, settings: ModeSettings) {
    let Some(path) = sidecar_path(context) else {
        return;
    };
    persist_mode_path(&path, mode, settings);
}

/// Sidecar for the lane D3 chose (`<session>.lane.json`), used until B1's task
/// record owns the lane. Same reason as the checks sidecar: the mode sidecar is
/// rewritten wholesale by every transition, and lane selection *causes* such a
/// transition.
pub(super) const LANE_SIDECAR_SUFFIX: &str = ".lane.json";

/// Sidecar counting tasks in this session that ended UNVERIFIED
/// (`<session>.attempts.json`), the D2b sizing input.
///
/// **Why a sidecar rather than B1's task record.** The plan said D2b reads the
/// ledger in `pir-durable`, but nothing connects a session to a task record
/// today: `pir-core` never constructs one, and the record is created by a host
/// that does not exist yet. Reaching for it here would make lane selection
/// depend on that unbuilt wiring for a single `u32`. This sidecar has the same
/// shape as the checks one — per session, atomically written — and its writer
/// is the gate itself, which already knows when a task ended unverified.
///
/// **What counts as one failure.** A task that exhausted the gate's nudge
/// budget and was marked `Phase::Unverified`. Not a nudge, not a tool error: an
/// intervening fix must leave the count alone, or every retry would escalate.
pub(super) const ATTEMPTS_SIDECAR_SUFFIX: &str = ".attempts.json";

/// How many tasks in this session ended UNVERIFIED.
///
/// Read at lane-selection time. `0` when the sidecar is absent, unreadable or
/// malformed — a missing count must never inflate a task into a bigger lane.
pub(super) fn persisted_failed_attempts(context: &PluginContext) -> u32 {
    let Some(path) =
        session_file(context).map(|path| path_for_suffix(path.as_ref(), ATTEMPTS_SIDECAR_SUFFIX))
    else {
        return 0;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return 0;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return 0;
    };
    value
        .get("failed")
        .and_then(Value::as_u64)
        .and_then(|failed| u32::try_from(failed).ok())
        .unwrap_or(0)
}

/// Record one task in this session ending UNVERIFIED.
///
/// Returns the new count so the caller can log it. A write failure is
/// non-fatal: the count only affects *how a later task is sized*, and losing it
/// degrades to "size by the prompt alone", which is exactly the pre-D2b
/// behaviour.
pub(super) fn record_failed_attempt(context: &PluginContext) -> u32 {
    let failed = persisted_failed_attempts(context).saturating_add(1);
    let Some(path) =
        session_file(context).map(|path| path_for_suffix(path.as_ref(), ATTEMPTS_SIDECAR_SUFFIX))
    else {
        return failed;
    };
    let value = serde_json::json!({ "version": 1, "failed": failed });
    if let Err(error) = journal::write_atomic_json(&path, &value) {
        crate::ext_diag!(
            "[mode] failed to persist the unverified-task count to {}: {error}",
            path.display()
        );
    }
    failed
}

/// The session's transcript file, when the session has one.
///
/// A `SessionService` may report the empty placeholder path for an in-memory
/// session (the `session` feature off, or `no_session`). Every sidecar name
/// here is a suffix appended to that base, so an empty base would turn
/// `.mode.json` into a relative path in the process's working directory
/// instead of "no sidecar". An empty path therefore means the same thing as
/// `None`.
pub(crate) fn session_file(context: &PluginContext) -> Option<Arc<Path>> {
    session_file_of(context.session()?)
}

/// [`session_file`] for an already-resolved session service.
pub(crate) fn session_file_of(
    session: &dyn crate::plugins::services::SessionService,
) -> Option<Arc<Path>> {
    session
        .session_path()
        .filter(|path| !path.as_os_str().is_empty())
}

pub(super) fn path_for_suffix(session_path: &Path, suffix: &str) -> PathBuf {
    let mut os = session_path.as_os_str().to_owned();
    os.push(suffix);
    PathBuf::from(os)
}

pub(super) fn declared_checks_path_for(session_path: &Path) -> PathBuf {
    path_for_suffix(session_path, DECLARED_CHECKS_SUFFIX)
}

/// The session's declared checks and where they came from.
///
/// The source is what lets Medium mean something: a lane whose checks came
/// from a *planned task* carries a per-task guarantee, while a lane armed from
/// the `--check` line carries a per-project one. Both are `normal` with D1's
/// floor, so without this the two lanes would be indistinguishable in the
/// ledger — the exact claim §3.3 refuses to make.
///
/// A sidecar without `source` (written before this existed, or by `--check`)
/// reads as [`CheckSource::Flag`]: it can only have come from the flag, since
/// that was the only writer.
pub(super) fn persisted_declared_checks_with_source(
    context: &PluginContext,
) -> (Vec<String>, CheckSource) {
    let Some(path) = session_file(context).map(|path| declared_checks_path_for(path.as_ref()))
    else {
        return (Vec::new(), CheckSource::None);
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (Vec::new(), CheckSource::None);
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return (Vec::new(), CheckSource::None);
    };
    let checks: Vec<String> = value
        .get("checks")
        .and_then(Value::as_array)
        .map(|checks| {
            checks
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if checks.is_empty() {
        return (checks, CheckSource::None);
    }
    let source = value
        .get("source")
        .and_then(Value::as_str)
        .map(CheckSource::from_str)
        .unwrap_or(CheckSource::Flag);
    (checks, source)
}

/// Remove the persisted declared-checks sidecar.
///
/// `/check clear` must survive a restart: leaving the file would make the
/// clear session-only, and the next launch would silently re-arm the check the
/// user just removed. A missing file is success (nothing to delete).
pub(super) fn delete_declared_checks(context: &PluginContext) {
    let Some(path) = session_file(context).map(|path| declared_checks_path_for(path.as_ref()))
    else {
        return;
    };
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => crate::ext_diag!(
            "[mode] failed to remove declared checks at {}: {error}",
            path.display()
        ),
    }
}

pub(super) fn persist_declared_checks(
    context: &PluginContext,
    checks: &[String],
    source: CheckSource,
) {
    let Some(path) = session_file(context).map(|path| declared_checks_path_for(path.as_ref()))
    else {
        return;
    };
    let value = serde_json::json!({
        "version": 1,
        "checks": checks,
        "source": source.as_str(),
    });
    if let Err(error) = journal::write_atomic_json(&path, &value) {
        crate::ext_diag!(
            "[mode] failed to persist declared checks to {}: {error}",
            path.display()
        );
    }
}

/// The lane a resumed session was routed to, if a lane was recorded.
///
/// Read back so a `--resume` keeps the lane it was started with: a task that
/// was routed to `foreman` and interrupted is still that task, and re-sizing it
/// from a fresh prompt would silently re-route it. An unrecognised value reads
/// as "no recorded lane" rather than inventing one.
pub(super) fn persisted_lane(context: &PluginContext) -> Option<LaneChoice> {
    let value = read_lane_record(context)?;
    let size = match value.get("lane").and_then(Value::as_str) {
        Some("small") => size::TaskSize::Small,
        Some("medium") => size::TaskSize::Medium,
        Some("large") => size::TaskSize::Large,
        _ => return None,
    };
    // Any label parses here. Whether this host can honour the lane is a
    // registry question the caller asks when it restores, so this stays a pure
    // parse (and a lane recorded by a plugin that is no longer loaded reads as
    // the baseline there rather than pretending a guarantee is armed).
    let mode = value
        .get("mode")
        .and_then(Value::as_str)
        .map(ModeId::from_label)
        .unwrap_or_else(ModeId::normal);
    Some(LaneChoice {
        size,
        mode,
        reason: size.reason(),
        check_source: value
            .get("checkSource")
            .and_then(Value::as_str)
            .map(CheckSource::from_str)
            .unwrap_or(CheckSource::None),
    })
}

/// Whether the human picked this session's mode, recorded the same way.
pub(super) fn persisted_user_chose_mode(context: &PluginContext) -> bool {
    read_lane_record(context)
        .and_then(|value| value.get("userChose").and_then(Value::as_bool))
        .unwrap_or(false)
}

pub(super) fn read_lane_record(context: &PluginContext) -> Option<Value> {
    let path =
        session_file(context).map(|path| path_for_suffix(path.as_ref(), LANE_SIDECAR_SUFFIX))?;
    let text = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str::<Value>(&text).ok()
}

pub(super) fn persist_lane_record(context: &PluginContext, value: &Value) {
    let Some(path) =
        session_file(context).map(|path| path_for_suffix(path.as_ref(), LANE_SIDECAR_SUFFIX))
    else {
        return;
    };
    if let Err(error) = journal::write_atomic_json(&path, value) {
        crate::ext_diag!(
            "[mode] failed to persist lane to {}: {error}",
            path.display()
        );
    }
}

pub fn persist_mode_path(path: &Path, mode: ModeId, settings: ModeSettings) {
    let value = serde_json::json!({
        "version": 2,
        "mode": mode.label(),
        "settings": settings,
    });
    if let Err(error) = journal::write_atomic_json(path, &value) {
        crate::ext_diag!(
            "[mode] failed to persist mode to {}: {error}",
            path.display()
        );
    }
}

pub fn sidecar_path(context: &PluginContext) -> Option<PathBuf> {
    let path = session_file(context)?;
    Some(sidecar_path_for(path.as_ref()))
}

pub fn sidecar_path_for(session_path: &Path) -> PathBuf {
    let mut os = session_path.as_os_str().to_owned();
    os.push(MODE_SIDECAR_SUFFIX);
    PathBuf::from(os)
}
