use super::*;

impl SessionManager {
    /// Open a specific session file (replays and repairs a missing trailing
    /// newline). The constructor cwd comes from the session header, or from
    /// `process.cwd()` when the file has no header (upstream `open`: an empty
    /// file being initialized must not adopt the file's directory as cwd).
    /// Open a session TAIL-FIRST (pir extension, the large-session path): only
    /// a byte- and entry-capped tail window is parsed and resident; the skipped
    /// prefix stays on disk and is reachable through
    /// [`Self::for_each_prefix_entry`] (streaming, one entry at a time) or
    /// [`Self::widen_to_full`].
    ///
    /// Falls back to [`Self::open`] (the full streaming load) when the file is
    /// empty, cannot be mapped, or fits entirely inside the caps — so a small
    /// session is byte-for-byte the normal open.
    ///
    /// Correctness rules for a paged manager:
    ///
    /// - the projection/context APIs see the RESIDENT WINDOW only; a caller
    ///   that needs the whole transcript must call [`Self::widen_to_full`]
    ///   (which materializes the prefix, the cost the paged mode exists to
    ///   avoid) — nothing silently reports a truncated transcript as complete:
    ///   [`Self::is_paged`] is the flag to check;
    /// - writes APPEND (the file is append-only); any REWRITE (migration,
    ///   branch-to-new-file) is refused with an error instead of dropping the
    ///   prefix;
    /// - [`Self::unparsed_raw_lines`] carries the window's undeserializable
    ///   lines only; the prefix is untouched and never rewritten.
    #[cfg(feature = "session")]
    pub fn open_paged(
        path: impl AsRef<Path>,
        max_bytes: usize,
        max_entries: usize,
    ) -> crate::Result<Self> {
        Self::open_paged_with(path, max_bytes, max_entries, None)
    }

    /// [`Self::open_paged`] with an explicit storage directory (the paged twin
    /// of [`Self::open_with`]): `session_dir` replaces the storage directory
    /// the manager's later writes use (fork/branch/new-session), `None` keeps
    /// the historical default (the opened file's parent). A host that was
    /// given a custom `--session-dir` must pass it here, or an entry-based
    /// fork of a resumed session lands in the header cwd's global store
    /// instead of the requested directory.
    #[cfg(feature = "session")]
    pub fn open_paged_with(
        path: impl AsRef<Path>,
        max_bytes: usize,
        max_entries: usize,
        session_dir: Option<&Path>,
    ) -> crate::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let page = tail_page::SessionTailPage::open(&path, max_bytes, max_entries)?;
        let Some(page) = page else {
            return Self::open_with(&path, session_dir, None);
        };
        let stats = page.stats();
        if stats.whole_file {
            // The page covers the file: the normal open is identical.
            return Self::open_with(&path, session_dir, None);
        }
        // The PAGED open deliberately skips the full loader, which is also
        // where a torn trailing line is repaired (upstream appends the missing
        // newline). Without this repair the manager's next append would
        // concatenate its JSON onto the unterminated last line, and EVERY
        // later load would lose both entries (the joined line no longer
        // parses). A crash between the line write and its newline is exactly
        // the state this recovers.
        repair_missing_trailing_newline(&path)?;
        let cwd = std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".to_owned());
        let store_dir = session_dir.unwrap_or_else(|| path.parent().unwrap_or(Path::new(".")));
        let mut manager = Self::new(&cwd, store_dir, None, true, None, None)?;
        // The header comes from the FILE'S first line (a bounded probe), not
        // from the page: a tail page of a huge session does not contain it, and
        // loading a header-less entry list would make `load_entries` fall back
        // to `new_session` — inventing a fresh id/cwd for an existing session.
        // Prepending the real header keeps `header()`, `id()`, `cwd()`, the
        // migration check and the print host's JSON header line correct.
        //
        // INVARIANT (Arc hand-over): the page's entries are adopted by
        // reference-count bump. The old shape deep-cloned every resident entry
        // (`entry.as_ref().clone()`) and then re-wrapped the copies in fresh
        // `Arc`s, so a paged open of a tool-result-heavy window paid a full
        // copy of the transcript it had just parsed.
        let mut entries: Vec<Arc<FileEntry>> = Vec::with_capacity(page.entries().len() + 1);
        match page.file_header() {
            Some(header) => entries.push(Arc::new(FileEntry::Session(header))),
            None => {
                anyhow::bail!(
                    "Cannot open paged: session file has no header: {}",
                    path.display()
                );
            }
        }
        entries.extend(page.entries().iter().cloned());
        // ARM the paged state and the file path BEFORE loading: the load runs
        // the migration check, and a v1/v2 session wants to REWRITE the file
        // (which would drop the unread prefix). Armed first, that rewrite hits
        // the guard and the open fails loudly; armed later it would silently
        // migrate in memory while the file kept its old version.
        manager.session_file = Some(path.clone());
        manager.refresh_writer_lock();
        manager.paged = Some(PagedWindow {
            page_start: page.page_start(),
            // The repair above may have appended one newline byte; the cursor
            // cap is the CURRENT file length (nothing else reads it).
            file_bytes: std::fs::metadata(&path)
                .map(|metadata| metadata.len())
                .unwrap_or_else(|_| page.file_len()),
            parsed_entries: stats.parsed_entries,
        });
        manager.unparsed_raw_lines = page
            .unparsed_lines()
            .iter()
            .map(|line| Arc::<str>::from(line.as_str()))
            .collect();
        // The full loader warns per skipped line with its line number; a tail
        // page does not know the absolute line numbers of its window, so the
        // paged open at least names the count and the first skipped row
        // (PIR-BIN-092: a product of the load must never be silently missing
        // rows it saw in the file).
        if let Some(first) = manager.unparsed_raw_lines.first() {
            tracing::warn!(
                "session {}: skipping {} undeserializable line(s) inside the \
                 resident tail window (earlier resident history is kept; the raw \
                 lines stay in the file): {}",
                path.display(),
                manager.unparsed_raw_lines.len(),
                unparsed_line_preview(first)
            );
        }
        manager.page_cache = Some(Arc::new(page_cache::PageCache::new(
            page_cache::DEFAULT_PAGE_CACHE_PAGES,
            page_cache::DEFAULT_PAGE_CACHE_BYTES,
        )));
        manager.load_shared_entries(entries, None)?;
        manager.flushed = true;
        // One INFO line per paged open (a rare, meaningful event): the
        // counters that prove only the tail window was parsed —
        // `page_bytes` vs `file_bytes` (the skipped prefix is
        // `skipped_bytes`), and the resident entry count. `RUST_LOG` /
        // `--verbose` surfaces it for the big-session probe.
        tracing::info!(
            path = %path.display(),
            page_bytes = stats.page_bytes,
            skipped_bytes = stats.skipped_bytes,
            file_bytes = stats.file_bytes,
            parsed_entries = stats.parsed_entries,
            parsed_lines = stats.parsed_lines,
            "session opened paged (tail window resident; the prefix stays on disk)"
        );
        Ok(manager)
    }

    /// Whether this manager holds only a tail window (see [`Self::open_paged`]).
    pub fn is_paged(&self) -> bool {
        self.paged.is_some()
    }

    /// The paged-open window, when any.
    pub fn paged_window(&self) -> Option<PagedWindow> {
        self.paged
    }

    /// Enable bounded live-session retention (PIR-SDK-018): between prompts a
    /// durable session keeps at most this many bytes/entries resident; the
    /// next prompt widens from the append-only file. `None` (default) keeps
    /// the upstream whole-transcript residency.
    pub fn enable_live_tail_trim(&mut self, max_bytes: usize, max_entries: usize) {
        self.live_tail_trim = Some((max_bytes.max(1), max_entries.max(1)));
    }

    /// Disable bounded live-session retention.
    pub fn disable_live_tail_trim(&mut self) {
        self.live_tail_trim = None;
    }

    /// The configured live-tail budget, when enabled.
    pub fn live_tail_trim(&self) -> Option<(usize, usize)> {
        self.live_tail_trim
    }

    /// Whether the resident tail window was armed by [`Self::trim_resident_tail`]
    /// rather than a user [`Self::open_paged`] (whole-transcript read paths
    /// widen this manager transparently).
    pub fn is_live_trimmed(&self) -> bool {
        self.live_trimmed
    }

    /// Drop the persisted prefix from memory, keeping only the newest tail
    /// window (PIR-SDK-018). The session file is untouched (append-only), so
    /// `widen_to_full` restores the whole transcript on demand and a reopen
    /// sees the complete history. Returns whether anything was trimmed.
    ///
    /// Only a flushed manager is eligible: trimming before the first write
    /// has no file to re-read. A user-opened paged window is already bounded
    /// and is left alone; a LIVE-trimmed manager may be re-trimmed so the
    /// tail stays bounded as new turns are appended (PIR-SDK-018 R46).
    #[cfg(feature = "session")]
    pub fn trim_resident_tail(
        &mut self,
        max_bytes: usize,
        max_entries: usize,
    ) -> crate::Result<bool> {
        if (self.paged.is_some() && !self.live_trimmed)
            || !self.flushed
            || self.live_tail_trim.is_none()
        {
            return Ok(false);
        }
        let Some(path) = self.session_file.clone() else {
            return Ok(false);
        };
        // Header + resident entries; the page's own cap applies to entries
        // excluding the prepended header exactly like `open_paged`.
        if self.file_entries.len() <= max_entries.max(1) {
            return Ok(false);
        }
        self.sync_now()?;
        let Some(page) = SessionTailPage::open(&path, max_bytes.max(1), max_entries.max(1))? else {
            return Ok(false);
        };
        let stats = page.stats();
        if stats.whole_file {
            return Ok(false);
        }
        // PIR-SDK-024: a compaction entry is the model's checkpoint summary
        // for the prefix. The tail window may start AFTER it (a 100-round
        // manual cadence and a 128-entry tail), so carry the newest compaction
        // entry as an extra ANCHOR next to the newest tail entries instead of
        // refusing the trim: the checkpoint stays in the prompt context while
        // the summarized prefix is dropped, and the resident list stays
        // bounded between compactions. The anchor is one entry beyond the
        // entry budget by design (a checkpoint, not transcript content).
        let anchor_entry = self
            .file_entries
            .iter()
            .rev()
            .find_map(|entry| match entry.as_ref() {
                FileEntry::Compaction(compaction) => {
                    Some((compaction.id.clone(), Arc::clone(entry)))
                }
                _ => None,
            });
        let anchor = anchor_entry.filter(|(id, _)| {
            !page
                .entries()
                .iter()
                .any(|entry| entry.id() == Some(id.as_str()))
        });
        let header = self
            .file_entries
            .iter()
            .find(|entry| entry.is_header())
            .cloned();
        let mut entries: Vec<Arc<FileEntry>> =
            Vec::with_capacity(page.entries().len() + usize::from(anchor.is_some()) + 1);
        if let Some(header) = header {
            entries.push(header);
        }
        if let Some((_, anchor)) = &anchor {
            entries.push(Arc::clone(anchor));
        }
        entries.extend(page.entries().iter().cloned());
        self.file_entries = entries;
        self.unparsed_raw_lines = page
            .unparsed_lines()
            .iter()
            .map(|line| Arc::<str>::from(line.as_str()))
            .collect();
        self.paged = Some(PagedWindow {
            page_start: page.page_start(),
            file_bytes: std::fs::metadata(&path)
                .map(|metadata| metadata.len())
                .unwrap_or(stats.file_bytes),
            parsed_entries: stats.parsed_entries,
        });
        self.resident_anchor_id = anchor.map(|(id, _)| id);
        self.page_cache = Some(Arc::new(page_cache::PageCache::new(
            page_cache::DEFAULT_PAGE_CACHE_PAGES,
            page_cache::DEFAULT_PAGE_CACHE_BYTES,
        )));
        self.build_index();
        self.live_trimmed = true;
        Ok(true)
    }

    /// The entries of the resident tail window, oldest first (only the window
    /// of a paged manager; the full list otherwise).
    pub fn resident_entries(&self) -> &[Arc<FileEntry>] {
        &self.file_entries
    }

    /// The storage generation of the resident list (see the field): bumped by
    /// every [`Self::build_index`]. Consumer caches keyed on the storage
    /// IDENTITY include it so a same-path reload of an externally edited file
    /// invalidates them (PIR-BIN-105).
    pub fn storage_generation(&self) -> u64 {
        self.storage_generation
    }

    /// Stream the SKIPPED prefix, one entry at a time (bounded memory: a 1 MiB
    /// read buffer plus one parsed line). Entries that fail to parse are
    /// skipped, like the loader skips them into `unparsed_raw`. Returns the
    /// number of entries visited.
    ///
    /// `callback` receives each entry by value so the caller can materialize
    /// its messages, summarize them and drop them; the entry is not retained
    /// here.
    #[cfg(feature = "session")]
    pub fn for_each_prefix_entry<F>(&self, mut callback: F) -> crate::Result<usize>
    where
        F: FnMut(FileEntry),
    {
        let mut visited = 0usize;
        self.walk_prefix(&mut |entry| {
            visited += 1;
            callback(entry);
            std::ops::ControlFlow::<(), ()>::Continue(())
        })?;
        Ok(visited)
    }

    /// Early-exit twin of [`Self::for_each_prefix_entry`]: `visit` returns
    /// `ControlFlow::Break(value)` to stop the walk at the first match and
    /// `Continue(())` to keep streaming. A `Break` returns immediately — the
    /// rest of the prefix is never read or parsed — which is what a
    /// first-match read (the tab title's first user text) needs: a 100 MB
    /// prefix used to be parsed to its end for a value its first message
    /// already answered.
    ///
    /// Same bounded streaming (one read buffer plus the longest pending
    /// line), same skip-unparseable-lines tolerance and the same resident
    /// anchor handling as [`Self::for_each_prefix_entry`]. A non-paged
    /// manager has no prefix, so this returns `Ok(None)`.
    #[cfg(feature = "session")]
    pub fn find_prefix_entry<T, F>(&self, mut visit: F) -> crate::Result<Option<T>>
    where
        F: FnMut(FileEntry) -> std::ops::ControlFlow<T>,
    {
        self.walk_prefix(&mut visit)
    }

    /// The one streaming reader behind both prefix walks: bounded memory,
    /// entries in file order, `Break` ends the walk and returns its value.
    #[cfg(feature = "session")]
    fn walk_prefix<T>(
        &self,
        callback: &mut impl FnMut(FileEntry) -> std::ops::ControlFlow<T>,
    ) -> crate::Result<Option<T>> {
        let Some(paged) = self.paged.as_ref() else {
            return Ok(None);
        };
        let Some(path) = self.session_file.as_ref() else {
            return Ok(None);
        };
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        // 64 KiB, not the loader's 1 MiB buffer: the prefix is scanned once
        // per consumer (usage totals, virtual-model restore, recorded system
        // messages — three-plus reads per build), and the whole 1 MiB read is
        // appended into `pending` before its lines are processed, so the big
        // buffer grew both allocations AND the drain-retaining `pending` to
        // ~2 MiB per scan. 64 KiB keeps the same streaming guarantees (the
        // cap is per line, not per read) at 1/32nd of the transient footprint.
        let mut buffer = vec![0u8; PREFIX_SCAN_BUFFER_SIZE];
        let mut pending: Vec<u8> = Vec::new();
        // Same `scanned` cursor as `load_entries_from_file`: only the bytes a
        // read appends are searched for the next newline.
        let mut scanned = 0usize;
        let mut header_version: Option<u32> = None;
        let mut consumed = 0u64;
        // PIR-SDK-024: the pinned compaction checkpoint is resident although
        // its line lies before `page_start`; skip it here so a prefix walk plus
        // the resident list enumerate every entry exactly once.
        let resident_anchor_id = self.resident_anchor_id.as_deref();
        while consumed < paged.page_start {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let limit = ((paged.page_start - consumed) as usize).min(read);
            pending.extend_from_slice(&buffer[..limit]);
            consumed += limit as u64;
            let mut line_start = 0usize;
            while let Some(relative) = find_session_newline(&pending[line_start + scanned..]) {
                let end = line_start + scanned + relative;
                // A TERMINATED over-long line must fail like an unterminated
                // one (the check after the drain): the cap bounds a single
                // line's allocation, and a 32 MiB+ line closed by a newline
                // would otherwise be parsed and dropped without tripping it.
                if end - line_start > MAX_PREFIX_ENTRY_LINE_BYTES {
                    anyhow::bail!(
                        "session {} holds an over-long entry line (>{MAX_PREFIX_ENTRY_LINE_BYTES} bytes) before the resident window",
                        path.display()
                    );
                }
                let text = String::from_utf8_lossy(&pending[line_start..end]);
                if let Some(entry) = parse_entry_line_with_version(&text, header_version) {
                    if header_version.is_none() {
                        if let Some(header) = entry.as_header() {
                            header_version = Some(header.version.unwrap_or(1));
                        }
                    }
                    // The anchor stays resident; skip its prefix copy.
                    if resident_anchor_id.is_none() || entry.id() != resident_anchor_id {
                        self.prefix_entries_visited.fetch_add(1, Ordering::Relaxed);
                        if let std::ops::ControlFlow::Break(value) = callback(entry) {
                            return Ok(Some(value));
                        }
                    }
                }
                line_start = end + 1;
                scanned = 0;
            }
            pending.drain(..line_start);
            scanned = pending.len();
            if pending.len() > MAX_PREFIX_ENTRY_LINE_BYTES {
                anyhow::bail!(
                    "session {} holds an over-long entry line (>{MAX_PREFIX_ENTRY_LINE_BYTES} bytes) before the resident window",
                    path.display()
                );
            }
        }
        Ok(None)
    }

    /// Byte cursor of the oldest RESIDENT entry (the paged window's start):
    /// the point a "load more" step walks back from. `None` when the session is
    /// not paged (nothing older on disk) or holds no prefix.
    pub fn prefix_cursor(&self) -> Option<u64> {
        self.paged
            .as_ref()
            .map(|paged| paged.page_start)
            .filter(|cursor| *cursor > 0)
    }

    /// Parse the NEXT OLDER chunk of the skipped prefix, newest-first chunking:
    /// the newest `max_bytes` / `max_entries` of `[0, cursor)`. Bounded by the
    /// same caps as [`SessionTailPage::open`] and — like it — never a
    /// whole-prefix scan; the returned page's
    /// [`SessionTailPage::page_start`] is the cursor for the next step.
    ///
    /// Served from the manager's bounded page cache when the same
    /// `(cursor, caps)` was read (or prefetched) before; a hit returns the
    /// cached parsed entries without touching the file. Concurrent reads of
    /// one key are coalesced onto a single parse.
    ///
    /// `None` for a non-paged session or when the cursor is already the file
    /// start.
    #[cfg(feature = "session")]
    pub fn read_older_page(
        &self,
        cursor: u64,
        max_bytes: usize,
        max_entries: usize,
    ) -> crate::Result<Option<tail_page::SessionTailPage>> {
        let Some(paged) = self.paged.as_ref() else {
            return Ok(None);
        };
        if cursor == 0 {
            return Ok(None);
        }
        let Some(path) = self.session_file.as_ref() else {
            return Ok(None);
        };
        let limit = cursor.min(paged.file_bytes);
        if let Some(cache) = self.page_cache.as_ref() {
            let key = page_cache::PageCacheKey::new(path.clone(), limit, max_bytes, max_entries);
            return Ok(cache
                .get_or_load(key)?
                .map(tail_page::SessionTailPage::from_cached));
        }
        tail_page::SessionTailPage::open_window(path, Some(limit), max_bytes, max_entries)
    }

    /// Prefetch the page [`Self::read_older_page`] would read for `cursor` on
    /// a background thread, so the scroll-up read that follows is a cache hit.
    ///
    /// Returns whether a prefetch thread was started: `false` when the session
    /// is not paged, the cursor is the file start, the page is already cached
    /// or a load/prefetch for the same key is already in flight. Safe (and
    /// cheap) to call repeatedly from the UI's near-top trigger — the cache
    /// dedupes.
    #[cfg(feature = "session")]
    pub fn prefetch_older_page(&self, cursor: u64, max_bytes: usize, max_entries: usize) -> bool {
        let Some(paged) = self.paged.as_ref() else {
            return false;
        };
        if cursor == 0 {
            return false;
        }
        let Some(path) = self.session_file.as_ref() else {
            return false;
        };
        let Some(cache) = self.page_cache.as_ref() else {
            return false;
        };
        let limit = cursor.min(paged.file_bytes);
        cache.prefetch(page_cache::PageCacheKey::new(
            path.clone(),
            limit,
            max_bytes,
            max_entries,
        ))
    }

    /// Whether the page for `(cursor, caps)` is currently in the repage cache
    /// (test/diagnostic helper; a successful [`Self::prefetch_older_page`] is
    /// observable here once its background thread completes).
    #[cfg(feature = "session")]
    pub fn is_older_page_cached(&self, cursor: u64, max_bytes: usize, max_entries: usize) -> bool {
        let Some(paged) = self.paged.as_ref() else {
            return false;
        };
        let Some(path) = self.session_file.as_ref() else {
            return false;
        };
        let Some(cache) = self.page_cache.as_ref() else {
            return false;
        };
        let limit = cursor.min(paged.file_bytes);
        cache.contains(&page_cache::PageCacheKey::new(
            path.clone(),
            limit,
            max_bytes,
            max_entries,
        ))
    }

    /// Cache counters of a paged manager (`None` for a full/in-memory one).
    #[cfg(feature = "session")]
    pub fn older_page_cache_stats(&self) -> Option<page_cache::PageCacheStats> {
        self.page_cache.as_ref().map(|cache| cache.stats())
    }

    /// Materialize the skipped prefix into the resident entry list (the FULL
    /// view) and clear the paged flag. This is the documented escape hatch for
    /// a consumer that genuinely needs the whole transcript in memory; it costs
    /// the whole prefix (the reason paged mode exists).
    #[cfg(feature = "session")]
    pub fn widen_to_full(&mut self) -> crate::Result<()> {
        if let Some(stall) = self.widen_stall.take() {
            std::thread::sleep(stall);
        }
        if self.paged.is_none() {
            return Ok(());
        }
        let Some(path) = self.session_file.clone() else {
            self.paged = None;
            return Ok(());
        };
        // A missing file is NOT an empty session: the loader returns an empty
        // `LoadedSessionFile` for a nonexistent path, and widening must not
        // replace the resident window with a fresh header (that silently
        // dropped the in-memory transcript when the file was moved away).
        if !path.exists() {
            anyhow::bail!(
                "cannot widen session: the session file is missing: {}",
                path.display()
            );
        }
        let mut loaded = load_entries_from_file(&path)?;
        self.unparsed_raw_lines = std::mem::take(&mut loaded.unparsed_lines);
        let entries = loaded.into_shared_entries();
        self.load_shared_entries(entries, None)?;
        self.flushed = true;
        self.paged = None;
        self.live_trimmed = false;
        self.resident_anchor_id = None;
        // The whole transcript is resident now; cached prefix pages are dead
        // weight (and may hold `Arc`s into the old window).
        self.page_cache = None;
        Ok(())
    }

    #[cfg(feature = "session")]
    pub fn open(path: impl AsRef<Path>) -> crate::Result<Self> {
        Self::open_with(path, None, None)
    }

    /// Open a specific session file with the upstream
    /// `SessionManager.open(path, sessionDir, cwdOverride)` overrides:
    /// `session_dir` replaces the storage directory, `cwd_override` replaces
    /// the header cwd (default: the header cwd, else the process cwd). The SDK
    /// extension bridge (`agent_session::ext_session_ops`) exposes this face.
    ///
    /// v1.8.0 (`9063e9d1f`): a `None` directory means the HEADER CWD's default
    /// directory — NOT the opened file's parent. A session file can live
    /// anywhere (an imported or hand-moved transcript); adopting its parent
    /// would make the next branch/fork write into that arbitrary directory
    /// instead of the project's own session store. The upstream constructor
    /// classifies a directory equal to the default as default storage, so
    /// passing it explicitly is the same as omitting it.
    #[cfg(feature = "session")]
    pub fn open_with(
        path: impl AsRef<Path>,
        session_dir: Option<&Path>,
        cwd_override: Option<&str>,
    ) -> crate::Result<Self> {
        let path = path.as_ref();
        let cwd = match cwd_override {
            Some(cwd) => resolve_path_str(cwd),
            None => read_session_header_bounded(path)
                .ok()
                .flatten()
                .map(|header| header.cwd)
                .unwrap_or_else(current_cwd_string),
        };
        let dir = session_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| default_session_dir_path(&cwd));
        let mut manager = Self::new(&cwd, &dir, Some(path.to_path_buf()), true, None, None)?;
        // `load_entries` adopts the header cwd during construction; an explicit
        // override must win for the rest of this manager's lifetime (the TUI
        // "continue in current cwd" path relies on it).
        if let Some(cwd) = cwd_override {
            manager.cwd = resolve_path_str(cwd);
        }
        Ok(manager)
    }

    /// Path of the most recent session in `session_dir` (`None` = no header-cwd
    /// filter), without materializing a listing.
    ///
    /// This is the cheap twin of `Self::list_sessions(dir, cwd)` + `.first()`:
    /// the same candidate rule (`.jsonl`, regular file, mtime) and the same
    /// order (modified time descending, name descending on ties, via
    /// [`find_most_recent_session`]), but only the candidates that can still win
    /// get their header read — and only until the first one whose header cwd
    /// matches. `--continue` and headless `-r`, which want exactly the picker's
    /// default row, used to peek EVERY session file in the directory (message
    /// count, first message, the lazy corpus marker) to then keep only the
    /// first entry: a directory of N large sessions paid N full-file scans for
    /// one path.
    #[cfg(feature = "session")]
    pub fn find_recent_session_path(session_dir: &Path, cwd: Option<&str>) -> Option<PathBuf> {
        find_most_recent_session(session_dir, cwd)
    }

    /// Open the most recent session in `session_dir` whose header `cwd`
    /// matches; create a new one when there is none (upstream
    /// `continueRecent`).
    #[cfg(feature = "session")]
    pub fn continue_recent(session_dir: impl AsRef<Path>, cwd: &str) -> crate::Result<Self> {
        let session_dir = session_dir.as_ref();
        // Upstream: a custom session dir filters by header cwd (it may hold
        // sessions for several projects); the default dir is cwd-encoded, so
        // no filter is needed (see `is_default_session_dir`).
        let recent = if is_default_session_dir(session_dir, cwd) {
            find_most_recent_session(session_dir, None)
        } else {
            find_most_recent_session(session_dir, Some(cwd))
        };
        match recent {
            Some(path) => Self::open(path),
            None => Self::create(cwd, session_dir),
        }
    }

    /// Fork a source session file into `session_dir` under the *target* cwd
    /// (upstream `SessionManager.forkFrom`: new id, `parentSession` pointing
    /// at the source path, full non-header history copied verbatim).
    #[cfg(feature = "session")]
    pub fn fork_from_source(
        source_path: &Path,
        target_cwd: &str,
        session_dir: &Path,
        new_id: Option<&str>,
    ) -> crate::Result<Self> {
        if let Some(id) = new_id {
            assert_valid_session_id(id)?;
        }
        // Upstream `forkFrom` resolves the source path before loading it and
        // stores that resolved path in `parentSession`; a relative argument
        // must not leak into the fork header (a consumer opening it from
        // another cwd could not find the parent).
        let resolved_source = resolve_path_str(&source_path.to_string_lossy());
        let source_path = Path::new(&resolved_source);
        let loaded = load_entries_from_file(source_path)?;
        // Emptiness probe over the parsed lines: no entry is cloned (the fork
        // still needs `loaded.lines`/`parsed` aligned below).
        if loaded.parsed.iter().flatten().next().is_none() {
            anyhow::bail!(
                "Cannot fork: source session file is empty or invalid: {}",
                source_path.display()
            );
        }
        if !loaded.header_valid {
            anyhow::bail!(
                "Cannot fork: source session has no header: {}",
                source_path.display()
            );
        }
        std::fs::create_dir_all(session_dir)?;
        let id = new_id.map(str::to_owned).unwrap_or_else(new_session_id);
        // A fork with an explicit id must obey the same one-file-per-id rule
        // as `create_with_id`: claim the id until the fork's file is renamed
        // into place (the fork writes eagerly, so the claim is short-lived).
        let create_lock = if new_id.is_some() {
            if let Some(path) = Self::find_session_by_id(session_dir, &id) {
                anyhow::bail!("Session already exists with id '{id}': {}", path.display());
            }
            Some(Self::acquire_create_lock(session_dir, &id)?)
        } else {
            None
        };
        let timestamp = iso_from_ms(now_ms());
        let file_timestamp = timestamp.replace([':', '.'], "-");
        let destination = session_dir.join(format!("{file_timestamp}_{id}.jsonl"));
        let mut header = SessionHeader::new(id.clone(), resolve_path_str(target_cwd), timestamp);
        header.parent_session = Some(source_path.to_string_lossy().into_owned());
        let mut content = serde_json::to_string(&FileEntry::Session(header))?;
        content.push('\n');
        for (raw, parsed) in loaded.unparsed_raw.iter().zip(&loaded.parsed) {
            match parsed {
                Some(entry) if !entry.is_header() => {
                    content.push_str(&serde_json::to_string(entry)?);
                    content.push('\n');
                }
                // Undeserializable lines are carried verbatim so the fork
                // never loses source data (upstream drops them with the
                // parsed-entries copy; pir preserves the raw text). `raw` is
                // Some exactly for those lines (blank lines stay None).
                None => {
                    if let Some(line) = raw {
                        content.push_str(line);
                        content.push('\n');
                    }
                }
                _ => {}
            }
        }
        // Atomic fork write: a crash mid-copy must never leave a truncated
        // destination that later looks like a real session (and would be
        // listed/opened as one). The temp is same-directory and exclusive;
        // fsync precedes the rename, and the parent directory is synced after
        // it on Unix. A failed write/rename leaves the previous destination
        // (if any) intact and only removes this attempt's temp.
        let (mut file, tmp_path) = create_new_rewrite_temp(&destination)?;
        let write_result: crate::Result<()> = (|| {
            file.write_all(content.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        let write_result = write_result.and_then(|()| {
            std::fs::rename(&tmp_path, &destination)?;
            sync_parent_dir(&destination);
            Ok(())
        });
        if write_result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        write_result?;
        // The destination now exists (its header is what `--session-id`
        // discovery reads), so the creation claim can be released.
        drop(create_lock);
        Self::open(destination)
    }
}
