use super::*;

// ---------------------------------------------------------------------------
// PI_TUI_WRITE_LOG (upstream terminal.ts:170-183, :521-530)
// ---------------------------------------------------------------------------

/// Resolve the `PI_TUI_WRITE_LOG` path: an existing directory gets a
/// generated `tui-<timestamp>-<pid>.log`, any other value is the file path,
/// and an unset or empty value disables the log.
pub fn write_log_path(
    get: impl FnMut(&str) -> Option<String>,
    now: SystemTime,
    pid: u32,
) -> Option<PathBuf> {
    let mut get = get;
    let raw = get("PI_TUI_WRITE_LOG")?;
    if raw.is_empty() {
        return None;
    }
    let candidate = PathBuf::from(raw);
    if candidate.is_dir() {
        let stamp = log_timestamp(now);
        return Some(candidate.join(format!("tui-{stamp}-{pid}.log")));
    }
    Some(candidate)
}

/// [`write_log_path`] over the process environment.
pub fn write_log_path_from_env() -> Option<PathBuf> {
    write_log_path(
        |key| std::env::var(key).ok(),
        SystemTime::now(),
        std::process::id(),
    )
}

/// `YYYY-MM-DD_HH-MM-SS` (UTC) for the generated log file name.
pub(crate) fn log_timestamp(now: SystemTime) -> String {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let days = seconds / 86_400;
    let seconds_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{year:04}-{month:02}-{day:02}_{:02}-{:02}-{:02}",
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60
    )
}

/// Days-since-epoch to `(year, month, day)`, Howard Hinnant's algorithm.
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    (year, month as u32, day as u32)
}

/// Cap for the `PI_TUI_WRITE_LOG` file. The log is a frame-by-frame trace;
/// 64 MiB is hours of interaction, and past it the sink writes one truncation
/// marker and stops appending instead of filling the disk.
pub(crate) const WRITE_LOG_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Marker written once when the log reaches its cap.
pub(crate) const WRITE_LOG_TRUNCATED_MARKER: &str =
    "\n[pir] PI_TUI_WRITE_LOG truncated: the log reached its size cap\n";

#[derive(Default)]
pub(crate) struct WriteLogState {
    /// The file stays OPEN across appends: the previous shape opened and
    /// closed the path on every frame write.
    pub(crate) file: Option<std::fs::File>,
    pub(crate) written: u64,
    pub(crate) truncated_marker_written: bool,
}

/// `PI_TUI_WRITE_LOG` sink (upstream `ProcessTerminal.writeLogPath`, appended
/// by every `write()`).
pub struct WriteLog {
    pub(crate) path: Option<PathBuf>,
    pub(crate) cap: u64,
    pub(crate) state: std::sync::Mutex<WriteLogState>,
}

impl std::fmt::Debug for WriteLog {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WriteLog")
            .field("path", &self.path)
            .field("cap", &self.cap)
            .finish_non_exhaustive()
    }
}

impl Default for WriteLog {
    fn default() -> Self {
        Self::disabled()
    }
}

impl WriteLog {
    /// Resolve the path from the environment; no path means logging is off.
    pub fn from_env() -> Self {
        Self {
            path: write_log_path_from_env(),
            cap: WRITE_LOG_MAX_BYTES,
            state: std::sync::Mutex::new(WriteLogState::default()),
        }
    }

    /// A permanently disabled sink.
    pub fn disabled() -> Self {
        Self {
            path: None,
            cap: WRITE_LOG_MAX_BYTES,
            state: std::sync::Mutex::new(WriteLogState::default()),
        }
    }

    /// A sink that appends to an explicit path (upstream `PI_TUI_WRITE_LOG`
    /// already pointing at a file).
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self::at_with_cap(path, WRITE_LOG_MAX_BYTES)
    }

    /// [`WriteLog::at`] with an explicit byte cap (tests drive a tiny cap
    /// instead of writing 64 MiB).
    #[doc(hidden)]
    pub fn at_with_cap(path: impl Into<PathBuf>, cap: u64) -> Self {
        Self {
            path: Some(path.into()),
            cap,
            state: std::sync::Mutex::new(WriteLogState::default()),
        }
    }

    /// The log file this sink appends to, when enabled.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Whether writes are logged.
    pub fn enabled(&self) -> bool {
        self.path.is_some()
    }

    /// Append one output chunk. The file is opened once and kept open; once
    /// the cap is reached a single truncation marker is appended and later
    /// chunks are dropped. Errors are ignored (upstream
    /// `fs.appendFileSync`; the log must never break the UI).
    pub fn append(&self, data: &str) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Take the file out while writing so the state fields stay
        // independently borrowable; an early open failure simply leaves it
        // absent and retries on the next append.
        let mut file = match state.file.take() {
            Some(file) => file,
            None => match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                Ok(file) => file,
                Err(_) => return,
            },
        };
        append_capped(&mut file, &mut state, self.cap, data);
        state.file = Some(file);
    }
}

/// Append up to `cap` bytes overall, then one truncation marker, then nothing.
pub(crate) fn append_capped(
    file: &mut std::fs::File,
    state: &mut WriteLogState,
    cap: u64,
    data: &str,
) {
    use std::io::Write as _;
    if state.written >= cap {
        if !state.truncated_marker_written {
            let _ = file.write_all(WRITE_LOG_TRUNCATED_MARKER.as_bytes());
            state.truncated_marker_written = true;
        }
        return;
    }
    let bytes = data.as_bytes();
    let remaining = (cap - state.written) as usize;
    let (chunk, hit_cap) = if bytes.len() > remaining {
        (&bytes[..remaining], true)
    } else {
        (bytes, false)
    };
    let _ = file.write_all(chunk);
    state.written += chunk.len() as u64;
    if hit_cap && !state.truncated_marker_written {
        let _ = file.write_all(WRITE_LOG_TRUNCATED_MARKER.as_bytes());
        state.truncated_marker_written = true;
    }
}
