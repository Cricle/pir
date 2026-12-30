use super::*;

// ---------------------------------------------------------------------------
// Pluggable execution backend (upstream `BashOperations`, bash.ts:75-94)
// ---------------------------------------------------------------------------

/// Streamed stdout/stderr chunk callback (`on_data` in [`BashExecOptions`]).
pub type BashDataCallback = std::sync::Arc<dyn Fn(&[u8]) + Send + Sync>;

/// Per-call execution options handed to a [`BashOperations`] backend.
///
/// `on_data` receives every stdout/stderr chunk as it arrives (the tool feeds
/// it into its own rolling capture, so truncation/footer/structured-content
/// shaping stays identical across backends). `env` carries only the session
/// variables the tool manages, with `None` meaning "remove this variable"
/// (upstream deletes then re-sets them at every spawn).
pub struct BashExecOptions {
    /// Streamed output chunks, stdout and stderr interleaved.
    pub on_data: BashDataCallback,
    /// Abort signal: the backend should terminate the command when it fires.
    pub signal: Option<pir_ai_types::AbortSignal>,
    /// Per-call timeout in seconds (upstream passes the raw value through).
    pub timeout: Option<f64>,
    /// PI_* session environment overrides (see [`super::super::bash::session_env_overrides`]).
    pub env: std::collections::BTreeMap<String, Option<String>>,
}

/// A pluggable command-execution backend (upstream `BashOperations`).
///
/// Override this to delegate command execution to a remote system (SSH, a
/// container, an in-process test double). `Ok(None)` reports the upstream
/// "terminated without an exit code" case; the two recognized error strings
/// are `"aborted"` and `"timeout:<seconds>"`, which the tool turns into the
/// same status lines the local shell produces.
pub trait BashOperations: Send + Sync {
    fn exec<'a>(
        &'a self,
        command: &'a str,
        cwd: &'a std::path::Path,
        options: BashExecOptions,
    ) -> BoxFuture<'a, Result<Option<i64>, String>>;
}

/// One spill file the capture owns: the write handle plus the path the tools
/// advertise. Dropping the guard without [`SpillHandle::advertised`] deletes the
/// file — a capture that ends up never handing its path out (an aborted run, a
/// latched spill failure that makes the file incomplete) must not leave a
/// secret-bearing temp file behind. An advertised file is kept for the model's
/// follow-up read and reaped later by the age/count/bytes sweep.
pub struct SpillHandle {
    pub(super) file: super::super::spill::SpillFile,
    pub(super) advertised: bool,
}

impl SpillHandle {
    /// Create a fresh restricted spill file (see `super::super::spill`). The error
    /// string is the reason a truncated result reports as `fullOutputError`.
    pub(super) fn create() -> Result<Self, String> {
        let file = super::super::spill::try_create_spill_file()?;
        Ok(Self {
            file,
            advertised: false,
        })
    }

    /// The capped writer (the per-file byte cap is enforced inside it).
    pub(super) fn file_mut(&mut self) -> &mut super::super::spill::SpillFile {
        &mut self.file
    }

    pub(super) fn path(&self) -> &std::path::Path {
        self.file.path()
    }

    pub(super) fn path_string(&self) -> String {
        self.file.path().to_string_lossy().into_owned()
    }

    /// Keep the file past this run: the caller is about to hand its path to the
    /// model (`fullOutputPath` / `full_output_path`).
    pub(super) fn advertised(mut self) -> String {
        self.advertised = true;
        self.path_string()
    }
}

impl Drop for SpillHandle {
    fn drop(&mut self) {
        if self.advertised {
            return;
        }
        // Best effort: the file is owned by this process and was never handed
        // out, so a failure to remove it only leaves a temp file the age sweep
        // collects later.
        let _ = std::fs::remove_file(self.file.path());
    }
}

/// Read at most `len` bytes at `offset` from `file` into `out` (`&File`
/// implements `Seek` + `Read`, so the bounded head/tail reads in
/// `ShellCapture::full_output` never materialize the whole spill file).
pub(super) fn read_file_at(
    file: &std::fs::File,
    offset: u64,
    len: usize,
    out: &mut Vec<u8>,
) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut handle = file;
    handle.seek(SeekFrom::Start(offset))?;
    handle.take(len as u64).read_to_end(out)?;
    Ok(())
}

// 流式 shell 输出捕获：内存保留末尾 2×max_bytes 的滚动缓冲（涨到窗口的
// 2 倍时才裁剪回窗口，避免每个 chunk 都 memmove）；一旦裁剪，被挤出的前缀
// 全部落盘到临时文件（等价上游 OutputAccumulator 的 rolling buffer + spill
// 语义），截断时 footer 指向全量文件。
pub struct ShellCapture {
    pub(super) tail: Vec<u8>,
    pub(super) total: usize,
    /// 全量换行计数（上游 OutputAccumulator `completedLines`）：滚动窗口
    /// 只保留末尾，全量行数必须随 append 增量维护。
    pub(super) completed_lines: usize,
    /// 末尾停留在未闭合行（上游 `hasOpenLine`）：totalLines =
    /// completed_lines + (has_open_line ? 1 : 0)。
    pub(super) has_open_line: bool,
    pub(super) keep: usize,
    pub(super) spill: Option<SpillHandle>,
    /// The spill path once [`ShellCapture::spill_if_needed`] handed it out (the
    /// owning handle is released at that point so the file survives the
    /// capture; repeats of the call return this same path).
    pub(super) advertised_path: Option<String>,
    /// Latched spill failure: spill-file creation or an evicted-prefix write
    /// failed once, so the file can no longer be the full stream and must not
    /// be advertised as `fullOutputPath`/`full_output_path` (advertising a
    /// truncated file would point the model at silent output loss). Creation
    /// is never retried per chunk once this is set.
    ///
    /// The REASON is latched too: upstream reports it as
    /// `fullOutputError`/`full_output_error` when the output was truncated and
    /// the file could not be written (`core/bash-executor.ts:143-158`).
    pub(super) spill_failed: Option<String>,
    /// The retained `tail` was appended to the spill file, so the file now
    /// holds the complete stream: a later eviction must not re-write the
    /// buffered head (`append` latches a failure instead).
    pub(super) tail_flushed: bool,
    /// Instant of the last appended chunk (re-arms the post-exit stdio
    /// quiet window, extensions/runtime/exec.rs `StreamCapture.last_data`).
    pub(super) last_data: std::time::Instant,
}

impl ShellCapture {
    pub fn new(keep: usize) -> Self {
        Self {
            tail: Vec::new(),
            total: 0,
            completed_lines: 0,
            has_open_line: false,
            keep,
            spill: None,
            advertised_path: None,
            spill_failed: None,
            tail_flushed: false,
            last_data: std::time::Instant::now(),
        }
    }

    /// The complete captured output (upstream `readFullOutput`): without a
    /// spill file the in-memory tail (no cap), else the file — plus the
    /// retained tail when it has not been flushed into the file yet (calls
    /// made before `spill_if_needed`). Past `max_bytes` the view keeps the
    /// first `max_bytes / 2` bytes and the final `max_bytes - head` bytes,
    /// both cut at UTF-8 boundaries, around an omission marker.
    ///
    /// The spill file holds the entire stream, so the reads are bounded
    /// exactly like upstream: `stat` the file, and for an oversized stream
    /// read only the head at offset 0 and the tail at `size - tail_bytes`
    /// instead of materializing every byte to keep `max_bytes`.
    pub fn full_output(&self, max_bytes: usize) -> (String, bool) {
        // A latched spill failure means the file may be missing an evicted
        // prefix: the in-memory tail is then incomplete and must be reported
        // as truncated instead of advertising dropped bytes as the full output.
        if self.spill_failed.is_some() {
            return (self.tail_string(), true);
        }
        // No spill file (and no failure) means nothing was ever evicted, so
        // the tail is the complete stream. An advertised path keeps its file
        // readable after the owning handle was released.
        let path: &std::path::Path = match (self.spill.as_ref(), &self.advertised_path) {
            (Some(handle), _) => handle.path(),
            (None, Some(path)) => std::path::Path::new(path),
            (None, None) => return (self.tail_string(), false),
        };
        // Open a SEPARATE read handle (upstream `readFullOutput` opens the
        // temp path too): seeking the capture's write handle would move the
        // offset its later `spill_if_needed` append writes at.
        // A spill file that cannot be read leaves the evicted prefix
        // unavailable: the tail alone is incomplete, so report truncation.
        let Ok(file) = std::fs::File::open(path) else {
            return (self.tail_string(), true);
        };
        // The spill file holds the evicted prefix; the retained tail is only
        // in the file after `spill_if_needed` flushed it (the structured
        // builders run before that call), so the full stream is
        // `file ++ buffered_tail` until then.
        let buffered: &[u8] = if self.tail_flushed { &[] } else { &self.tail };
        let Ok(size) = file.metadata().map(|meta| meta.len() as usize) else {
            return (self.tail_string(), true);
        };
        let total = size.saturating_add(buffered.len());
        if total <= max_bytes {
            // Bounded by `max_bytes`: the whole-concatenation read stays at
            // or below the requested cap (upstream's `size <= maxBytes`
            // branch reads the file whole for the same reason).
            let mut bytes: Vec<u8> = Vec::with_capacity(total);
            if read_file_at(&file, 0, size, &mut bytes).is_err() {
                return (self.tail_string(), true);
            }
            bytes.extend_from_slice(buffered);
            return (String::from_utf8_lossy(&bytes).into_owned(), false);
        }
        let head_bytes = max_bytes / 2;
        let tail_bytes = max_bytes - head_bytes;
        // Head: the first `head_bytes` stream bytes plus ONE lookahead byte
        // for the boundary fixup (the stream is longer than `head_bytes`
        // here, so the lookahead is always available).
        let mut head: Vec<u8> = Vec::with_capacity(head_bytes + 1);
        let head_from_file = size.min(head_bytes + 1);
        if read_file_at(&file, 0, head_from_file, &mut head).is_err() {
            return (self.tail_string(), true);
        }
        if head.len() < head_bytes + 1 {
            // The file ended inside the head window: the rest is buffered.
            let from_tail = (head_bytes + 1 - head.len()).min(buffered.len());
            head.extend_from_slice(&buffered[..from_tail]);
        }
        // Tail: the final `tail_bytes` of the stream.
        let mut tail: Vec<u8> = Vec::with_capacity(tail_bytes);
        if buffered.len() >= tail_bytes {
            tail.extend_from_slice(&buffered[buffered.len() - tail_bytes..]);
        } else {
            let from_file = tail_bytes - buffered.len();
            let offset = size.saturating_sub(from_file);
            if read_file_at(&file, offset as u64, from_file, &mut tail).is_err() {
                return (self.tail_string(), true);
            }
            tail.extend_from_slice(buffered);
        }
        // UTF-8 boundary fixes (upstream streaming decoder + leading
        // continuation-byte skip): the head keeps whole characters, the tail
        // starts at a character start. `head` carries the byte at the cut
        // index, so the scan backs over an incomplete trailing sequence.
        let mut head_cut = head_bytes.min(head.len());
        while head_cut > 0 && head_cut < head.len() && (head[head_cut] & 0xC0) == 0x80 {
            head_cut -= 1;
        }
        let mut tail_start = 0;
        while tail_start < tail.len() && (tail[tail_start] & 0xC0) == 0x80 {
            tail_start += 1;
        }
        let head = String::from_utf8_lossy(&head[..head_cut]);
        let tail = String::from_utf8_lossy(&tail[tail_start..]);
        let omitted = total - head_bytes - tail_bytes;
        (
            format!("{head}\n\n[... {omitted} bytes omitted ...]\n\n{tail}"),
            true,
        )
    }

    /// Record the FIRST spill failure and its reason. The reason is what
    /// upstream reports as `fullOutputError` when the output was truncated and
    /// the file could not be written (`core/bash-executor.ts:143-158`); later
    /// failures add nothing (the first one already explains the loss).
    pub(super) fn latch_spill_failure(&mut self, reason: String) {
        if self.spill_failed.is_none() {
            self.spill_failed = Some(reason);
        }
    }

    /// The first spill failure that left the full-output file incomplete, if
    /// any — `None` while the spill file (or the in-memory tail) is complete.
    pub fn spill_failed_error(&self) -> Option<&str> {
        self.spill_failed.as_deref()
    }

    pub fn append(&mut self, chunk: &[u8]) {
        self.total = self.total.saturating_add(chunk.len());
        self.last_data = std::time::Instant::now();
        // 全量行计数（上游 appendDecodedText 的行语义）：换行累计 + 「末尾
        // 是否停在未闭合行」；空块不改变状态。'\n' 永不被分块切分，故
        // 「最后一个换行之后仍有内容」等价于块尾不是 '\n'。
        if !chunk.is_empty() {
            self.completed_lines = self
                .completed_lines
                .saturating_add(chunk.iter().filter(|&&byte| byte == b'\n').count());
            self.has_open_line = !chunk.ends_with(b"\n");
        }
        self.tail.extend_from_slice(chunk);
        // Trim only once the buffer has grown to twice the keep window: the
        // evicted range is then written in keep-sized blocks, so a steady
        // stream moves each retained byte O(1) times instead of memmoving the
        // whole window on every chunk past the cap (a 1 GB stream used to copy
        // roughly keep/chunk times the window: ~11 GB at the default keep).
        if self.tail.len() <= self.keep.saturating_mul(2) {
            return;
        }
        let mut excess = self.tail.len() - self.keep;
        {
            // Keep the retained tail starting at a character boundary. The
            // cut is otherwise a raw byte offset, and a multi-byte character
            // straddling it would begin `tail_string()` with a replacement
            // char (the same boundary rule `full_output` applies to its
            // head/tail cuts). A UTF-8 character has at most three
            // continuation bytes, so the cut moves back at most three bytes.
            let mut backed = 0;
            // `excess > 0` is load-bearing: a tail that STARTS with
            // continuation bytes (a small `keep`, or a chunk that began
            // mid-character) walks the cut down to 0, and one more decrement
            // would underflow — a panic in debug and an out-of-bounds index
            // after the release wrap.
            while excess > 0
                && excess < self.tail.len()
                && backed < 3
                && (self.tail[excess] & 0xC0) == 0x80
            {
                excess -= 1;
                backed += 1;
            }
            if excess == 0 {
                return;
            }
            if self.tail_flushed {
                // Defensive: the buffered head already went into the file
                // with the tail flush, so writing it again would duplicate
                // it. Real callers only finalize once the stream closed.
                self.latch_spill_failure(
                    "the full-output file already holds the flushed tail".to_string(),
                );
            } else {
                // Latch spill failures: a failed creation is never retried per
                // chunk, and a failed evicted-prefix write (disk full, the file
                // vanishing) marks the spill file incomplete so the result
                // builders stop advertising it as the full output.
                if self.spill.is_none() && self.spill_failed.is_none() {
                    match SpillHandle::create() {
                        Ok(spill) => self.spill = Some(spill),
                        Err(error) => self.latch_spill_failure(error),
                    }
                }
                if let Some(spill) = self.spill.as_mut() {
                    if let Err(error) = spill.file_mut().write_all(&self.tail[..excess]) {
                        self.latch_spill_failure(format!(
                            "could not append to the full-output file: {error}"
                        ));
                    }
                }
            }
            self.tail.drain(..excess);
        }
    }

    /// Ensure the spill file holds the COMPLETE decoded stream, then return
    /// its path (idempotent). With no file yet, `full_text` — the whole
    /// captured output — is written; an eviction spill is completed by
    /// appending the retained tail exactly once (upstream `ensureTempFile`
    /// flushes the buffered raw chunks). A latched spill failure (or a fresh
    /// failure here) yields `None` — an incomplete file must not be
    /// advertised as the full output.
    pub fn spill_if_needed(&mut self, full_text: &str) -> Option<String> {
        if self.spill_failed.is_some() {
            return None;
        }
        if let Some(path) = &self.advertised_path {
            return Some(path.clone());
        }
        if self.spill.is_none() {
            let mut spill = match SpillHandle::create() {
                Ok(spill) => spill,
                Err(error) => {
                    self.latch_spill_failure(error);
                    return None;
                }
            };
            if let Err(error) = spill.file_mut().write_all(full_text.as_bytes()) {
                self.latch_spill_failure(format!(
                    "could not write the full output to the temp file: {error}"
                ));
                return None;
            }
            self.spill = Some(spill);
            self.tail_flushed = true;
        } else if !self.tail_flushed {
            if let Some(spill) = self.spill.as_mut() {
                if let Err(error) = spill.file_mut().write_all(&self.tail) {
                    self.latch_spill_failure(format!(
                        "could not write the full output to the temp file: {error}"
                    ));
                    return None;
                }
            }
            self.tail_flushed = true;
        }
        // The path is about to be advertised, so the file must outlive the
        // capture: take the guard out and hand it over as an advertised file.
        let path = self.spill.take().map(SpillHandle::advertised)?;
        self.advertised_path = Some(path.clone());
        Some(path)
    }

    pub fn tail_string(&self) -> String {
        String::from_utf8_lossy(&self.tail).into_owned()
    }

    /// Borrowed form of [`Self::tail_string`]: the same lossy UTF-8 view, but
    /// a `Cow::Borrowed(&str)` when the captured tail is valid UTF-8 (the
    /// normal case). The streaming snapshot path runs on every throttled
    /// update / heartbeat, and copying the whole rolling tail there only to
    /// feed `truncate_tail` (which allocates its own retained window) was a
    /// pure per-tick allocation + memcpy.
    pub fn tail_lossy(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.tail)
    }

    /// The spill file's path, once the rolling buffer evicted a prefix AND
    /// no spill failure was latched (a failed spill must not be advertised).
    pub fn spill_path(&self) -> Option<String> {
        if self.spill_failed.is_some() {
            return None;
        }
        match (&self.spill, &self.advertised_path) {
            (_, Some(path)) => Some(path.clone()),
            (Some(handle), None) => Some(handle.path_string()),
            (None, None) => None,
        }
    }

    /// The instant of the last appended chunk (the stdio quiet-window
    /// re-arm timestamp shared with the post-exit grace loop).
    pub fn last_chunk_at(&self) -> std::time::Instant {
        self.last_data
    }

    /// Overlay the incremental full-stream totals onto a window truncation
    /// (upstream `OutputAccumulator.snapshot`): `content` stays the retained
    /// tail, `totalLines`/`totalBytes` describe the whole stream. While
    /// nothing was evicted the tail IS the full stream, so its own counts
    /// already are the full counts and the result stays untouched (behavior
    /// below the window size is bit-identical); after an eviction only the
    /// incremental totals know the dropped prefix. The window's
    /// `truncated`/`truncatedBy` need no overlay: the window is a stream
    /// suffix, and the spill keep (`2 * tool_output_max_bytes()`) already exceeds
    /// `DEFAULT_MAX_BYTES`, so an evicted prefix always implies a truncated
    /// window too.
    pub fn with_full_totals(&self, mut truncation: TruncationResult) -> TruncationResult {
        if self.tail.len() == self.total {
            return truncation;
        }
        truncation.total_lines = self.completed_lines + usize::from(self.has_open_line);
        truncation.total_bytes = self.total;
        truncation
    }

    /// The throttled-update snapshot (upstream `OutputAccumulator.snapshot`):
    /// the tail view with truncation/full-path details. `None` until output
    /// arrived past `last_total` (which is advanced in place).
    pub fn update_snapshot(&self, last_total: &mut usize) -> Option<serde_json::Value> {
        if self.total == *last_total {
            return None;
        }
        *last_total = self.total;
        let (max_lines, max_bytes) = tool_output_limits();
        let view = self.with_full_totals(truncate_tail(
            // Borrow the rolling tail (Cow) instead of `tail_string()`'s full
            // copy: this runs per throttled update while a command streams.
            &self.tail_lossy(),
            max_lines,
            max_bytes,
        ));
        let mut details = serde_json::Map::new();
        if view.truncated {
            details.insert("truncation".to_owned(), view.to_details_json());
            if let Some(path) = self.spill_path() {
                details.insert("fullOutputPath".to_owned(), serde_json::json!(path));
            }
            if let Some(error) = self.spill_failed_error() {
                details.insert("fullOutputError".to_owned(), serde_json::json!(error));
            }
        }
        let details = if details.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(details))
        };
        Some(shell_update_payload(&view.content, details))
    }
}

#[cfg(test)]
mod tests {
    use super::ShellCapture;

    /// The eviction cut backs over at most three continuation bytes. A tail
    /// that starts with continuation bytes and a `keep` small enough for the
    /// cut to reach byte 0 used to underflow (`excess -= 1` at 0): a debug
    /// panic and, after the release wrap, an out-of-bounds index. The guard
    /// must leave the capture intact instead of panicking.
    #[test]
    fn eviction_cut_at_offset_zero_does_not_underflow() {
        let mut capture = ShellCapture::new(1);
        // Three continuation bytes: the cut walks 2 -> 1 -> 0 and then stops.
        capture.append(&[0xA0, 0xA1, 0xA2]);
        assert_eq!(capture.tail.len(), 3, "the retained tail survives");
        // A second append still works (no poisoned state, no spill written).
        capture.append(&[0xA3]);
        assert!(capture.tail.len() >= 3, "capture stays usable");
    }

    /// The same walk with a normal `keep`: a whole 3-byte character straddling
    /// the cut is retained from its first byte (the P2-9 boundary rule), and
    /// the evicted prefix is written to the spill file.
    #[test]
    fn eviction_cut_keeps_a_whole_character() {
        let mut capture = ShellCapture::new(3);
        // 8 bytes; the cut lands at 8-3 = 5, the last byte of the second '€'.
        capture.append("A€€B".as_bytes());
        assert!(
            capture.tail_string().starts_with('€'),
            "{}",
            capture.tail_string()
        );
    }
}
