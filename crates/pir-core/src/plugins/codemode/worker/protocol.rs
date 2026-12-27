use super::*;

// ---------------------------------------------------------------------------
// Wire protocol (versioned)
// ---------------------------------------------------------------------------

/// Wire-protocol version. Carried on EVERY frame as `v`; a mismatch on the
/// handshake (or any frame) means the exe is not a compatible worker and the
/// parent falls back to the thread sandbox.
pub const CODEMODE_WORKER_PROTOCOL_VERSION: u32 = 1;

/// Default single-frame size cap for the JSON-lines protocol, at the default
/// output budget: [`crate::plugins::codemode::MAX_OUTPUT_CHARS`] (the output budget) plus
/// [`crate::plugins::codemode::FRAME_ENVELOPE_MARGIN`] (the constant envelope overhead of one
/// frame line). The ENFORCED cap is [`crate::plugins::codemode::frame_line_cap`], which scales
/// with `PIR_CODEMODE_MAX_OUTPUT_CHARS`; this const is that function's value
/// when no override is set, and stays the public/default anchor the tests
/// and docs use.
///
/// The single definition the whole protocol enforces in BOTH directions:
/// the SERIALIZED FRAME LINE's byte count (the JSON envelope, all escaping
/// and the trailing newline included). Every reader and every writer checks
/// that one number before a frame crosses the pipe:
///
/// - readers refuse a completed line over the cap instead of buffering it
///   unboundedly (the child's stdin reads use `take(cap + 1)`, so the memory
///   spent before the verdict is bounded by one line);
/// - writers refuse an over-cap frame BEFORE writing it, so a frame is never
///   delivered and then judged (the parent turns an over-cap result into an
///   explicit host-side error reply, the child refuses an over-cap tool-call
///   frame as a host-side tool error, and an over-cap init frame falls back
///   to the thread sandbox before any side effect — see the call sites);
/// - `MAX_OUTPUT_CHARS` is itself measured in the same escaped bytes
///   (codemode.rs `frame_line_cap`), so a payload admitted by the sandbox
///   accounting always fits one frame: the guarantee "a legal payload up to
///   the 16 MiB budget is transmittable" holds by construction instead of by
///   the two limits coincidentally matching. What the accounting does NOT
///   cover (residual boundary): a script's RETURN VALUE and a bridge call's
///   arguments are not output-budget items, so an over-cap frame from one of
///   those is refused with an explicit error naming this limit (never a
///   silent kill, never a "script crash" classification).
pub const MAX_FRAME_LINE_BYTES: usize =
    crate::plugins::codemode::MAX_OUTPUT_CHARS + crate::plugins::codemode::FRAME_ENVELOPE_MARGIN;

/// The read-side over-limit verdict, shared by the parent's frame reader, the
/// child's init read, and the child's stdin reader thread, so both sides
/// report the same error text for an over-limit frame.
pub fn frame_size_limit_message() -> String {
    format!(
        "codemode worker frame exceeds the protocol size limit ({} bytes)",
        crate::plugins::codemode::frame_line_cap()
    )
}

/// The write-side over-limit verdict: a frame was refused BEFORE it was
/// written, with the attempted size known. Used by both directions' writers
/// so an over-cap frame reports an explicit boundary error instead of
/// surfacing as a worker crash or a script crash.
pub fn frame_over_limit_message(bytes: usize) -> String {
    format!(
        "codemode worker frame exceeds the protocol size limit ({bytes} bytes > {} bytes)",
        crate::plugins::codemode::frame_line_cap()
    )
}

/// The script-visible host-side error for a payload the frame definition
/// refuses (`what` = "tool call arguments" in the child, "the tool result"
/// in the parent). The bridge turns it into a regular tool-call failure, so
/// an over-cap payload is a failed call — never a protocol teardown and
/// never a "script crash" classification.
pub fn frame_payload_limit_message(what: &str, bytes: usize) -> String {
    format!(
        "host error: {what} too large for the codemode worker frame limit ({bytes} bytes > {} bytes)",
        crate::plugins::codemode::frame_line_cap()
    )
}

/// The hidden subcommand the parent spawns (`<current_exe> __codemode-worker`).
/// Handled in `main.rs` before clap parsing so it stays out of `--help`.
pub const WORKER_SUBCOMMAND: &str = "__codemode-worker";

/// Parent → worker frames (upstream `HostToWorkerMessage` + init/abort).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerRequest {
    /// First frame: the script and the sandbox budgets (upstream `WorkerData`:
    /// code, tool list, memory limit; the timeout feeds the interrupt
    /// deadline). Tool calls execute in the PARENT, so nothing else crosses.
    Init {
        v: u32,
        code: String,
        /// Allowlist of tool names (upstream `tools`); `None` allows every
        /// registered tool except `codemode` itself.
        #[serde(default)]
        allowed_tools: Option<Vec<String>>,
        max_output_chars: usize,
        max_output_items: usize,
        /// Hard deadline for the whole script, including tool calls.
        timeout_ms: u64,
        /// QuickJS heap cap in bytes (`codemode.sandboxMemoryMb`, the
        /// `PIR_CODEMODE_MEMORY_MB` override, or the 128 MiB default);
        /// `None` = no cap. Defaulted on decode so an older/simpler init
        /// frame stays valid (the child then runs uncapped, like the
        /// pre-configuration default of a custom frame).
        #[serde(default)]
        memory_bytes: Option<u64>,
    },
    /// Reply to a `call` frame (upstream `{type:"result", id, ok, payload}`).
    /// `json` marks `value` as structured output (upstream resolves
    /// outputSchema tools to structuredContent).
    Result {
        v: u32,
        id: u64,
        ok: bool,
        #[serde(default)]
        value: String,
        #[serde(default)]
        json: bool,
        #[serde(default)]
        error: Option<String>,
    },
    /// Cancel the script: the child's QuickJS interrupt handler stops the JS
    /// job uncatchably (the same mechanics as the thread sandbox's abort).
    Abort { v: u32 },
}

/// Worker → parent frames (upstream `WorkerToHostMessage` + ready/crash).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerEvent {
    /// Handshake ack, sent right after the init frame is accepted (before any
    /// script runs). The parent's fallback gate.
    Ready { v: u32 },
    /// Tool call (upstream `{type:"call", id, target:"tool", name, args}`);
    /// `args` is the JSON-serialized arguments text, exactly what the thread
    /// sandbox bridge passes.
    Call {
        v: u32,
        id: u64,
        name: String,
        args: String,
    },
    /// One output item, `kind` = `"text"` | `"console"` (upstream
    /// `{type:"output", item}`).
    Output { v: u32, kind: String, text: String },
    /// Script finished (upstream `done`). `value` is the return-value JSON
    /// text (thread-sandbox bridge shape); `name`/`error` classify a failed
    /// script; `head` (when present) is the verbatim error head for
    /// worker-side failures — setup errors, JS errors, the timeout — which
    /// the parent must not re-classify.
    Done {
        v: u32,
        ok: bool,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        head: Option<String>,
    },
    /// The VM failed outside the script's control (upstream `crash`).
    Crash { v: u32, message: String },
}

/// Serialize a parent→worker frame (no trailing newline; see the writers).
pub fn encode_request(frame: &WorkerRequest) -> Result<String, serde_json::Error> {
    serde_json::to_string(frame)
}

/// Serialize a worker→parent frame.
pub fn encode_event(frame: &WorkerEvent) -> Result<String, serde_json::Error> {
    serde_json::to_string(frame)
}

pub(in crate::plugins::codemode) fn request_version(frame: &WorkerRequest) -> u32 {
    match frame {
        WorkerRequest::Init { v, .. }
        | WorkerRequest::Result { v, .. }
        | WorkerRequest::Abort { v } => *v,
    }
}

pub(in crate::plugins::codemode) fn event_version(frame: &WorkerEvent) -> u32 {
    match frame {
        WorkerEvent::Ready { v }
        | WorkerEvent::Call { v, .. }
        | WorkerEvent::Output { v, .. }
        | WorkerEvent::Done { v, .. }
        | WorkerEvent::Crash { v, .. } => *v,
    }
}

/// Decode one parent→worker frame from a JSON line. Tolerates trailing
/// `\r\n` (Windows pipes) and surrounding whitespace; rejects unknown frame
/// types and wrong protocol versions so the caller can fall back cleanly.
pub fn decode_request(line: &str) -> Result<WorkerRequest, String> {
    let line = line.trim();
    if line.is_empty() {
        return Err("empty request frame".to_owned());
    }
    let frame: WorkerRequest =
        serde_json::from_str(line).map_err(|error| format!("invalid request frame: {error}"))?;
    let got = request_version(&frame);
    if got != CODEMODE_WORKER_PROTOCOL_VERSION {
        return Err(format!(
            "protocol version mismatch (expected {CODEMODE_WORKER_PROTOCOL_VERSION}, got {got})"
        ));
    }
    Ok(frame)
}

/// Decode one worker→parent frame from a JSON line (same rules).
pub fn decode_event(line: &str) -> Result<WorkerEvent, String> {
    let line = line.trim();
    if line.is_empty() {
        return Err("empty event frame".to_owned());
    }
    let frame: WorkerEvent =
        serde_json::from_str(line).map_err(|error| format!("invalid event frame: {error}"))?;
    let got = event_version(&frame);
    if got != CODEMODE_WORKER_PROTOCOL_VERSION {
        return Err(format!(
            "protocol version mismatch (expected {CODEMODE_WORKER_PROTOCOL_VERSION}, got {got})"
        ));
    }
    Ok(frame)
}

/// One JSON line: frame bytes + `\n` (never `\r\n`; readers trim `\r`).
pub(in crate::plugins::codemode) fn frame_line(
    encoded: Result<String, serde_json::Error>,
) -> std::io::Result<String> {
    let mut line =
        encoded.map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    line.push('\n');
    Ok(line)
}

/// Size-check one serialized frame line against the single definition (the
/// line's byte count, newline included): `Ok(line)` when it fits, `Err(bytes)`
/// when it does not — the caller must not write it.
pub(in crate::plugins::codemode) fn check_frame_line(line: String) -> Result<String, usize> {
    if line.len() > crate::plugins::codemode::frame_line_cap() {
        Err(line.len())
    } else {
        Ok(line)
    }
}

/// Serialize one worker→parent frame and enforce the frame-size definition
/// BEFORE it crosses the protocol. `Ok(Ok(line))` is write-ready;
/// `Ok(Err(bytes))` is an over-cap frame that was NOT written (the attempted
/// size is carried so the caller can report it); `Err` is a serialization
/// failure.
pub(in crate::plugins::codemode) fn checked_event_line(
    frame: &WorkerEvent,
) -> std::io::Result<Result<String, usize>> {
    Ok(check_frame_line(frame_line(encode_event(frame))?))
}

/// Serialize one parent→worker frame under the same definition.
pub(in crate::plugins::codemode) fn checked_request_line(
    frame: &WorkerRequest,
) -> std::io::Result<Result<String, usize>> {
    Ok(check_frame_line(frame_line(encode_request(frame))?))
}

/// Write one already-serialized frame line to stdout (locked, flushed).
pub(in crate::plugins::codemode) fn write_out_line(line: &str) -> std::io::Result<()> {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    lock.write_all(line.as_bytes())?;
    lock.flush()
}
