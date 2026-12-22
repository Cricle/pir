use super::*;

/// `toPosixPath` (read.ts:46-48).
fn to_posix(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Lexical `path.resolve` approximation (upstream `resolvePath`).
fn lexical_resolve(cwd: &std::path::Path, raw: &str) -> std::path::PathBuf {
    let raw_path = std::path::Path::new(raw);
    let joined = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        cwd.join(raw_path)
    };
    let mut normalized = std::path::PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// `formatPathRelativeToCwdOrAbsolute` / `getCwdRelativePath`
/// (utils/paths.ts:109-123): cwd-relative when inside, absolute otherwise.
fn cwd_relative_or_absolute(path: &std::path::Path, cwd: &std::path::Path) -> String {
    match path.strip_prefix(cwd) {
        Ok(relative) if relative.as_os_str().is_empty() => ".".to_string(),
        Ok(relative) => to_posix(relative),
        Err(_) => to_posix(path),
    }
}

/// `getCompactReadClassification` (read.ts:67-88): `SKILL.md` →
/// `[skill] <parent dir>`, package-docs paths (`README.md`, `docs/…`,
/// `examples/…` under the package root) → `read docs <rel>`, agent resource
/// files → `read resource <path>`. The docs classification needs the package
/// root (`getPackageDir`); pir mirrors `PI_PACKAGE_DIR`
/// (`config::env::package_dir`) and skips the docs tier when it is unset
/// (upstream falls back to its real package directory — gap).
fn compact_read_classification(args: &serde_json::Value) -> Option<CompactReadClassification> {
    let raw_path = match super::first_str_arg(args, &["file_path", "path"]) {
        ArgStr::Str(path) if !path.is_empty() => path,
        _ => return None,
    };
    // The cwd and `PI_PACKAGE_DIR` come from the captured [`CallLineEnv`]:
    // the old per-call `current_dir()`/`package_dir()` reads allocated on
    // every frame and could only change if the process moved or re-set its
    // environment (see [`refresh_call_line_env`]).
    super::with_call_line_env(|env| {
        compact_read_classification_with(raw_path, &env.cwd, env.package_dir.as_deref())
    })
}

/// [`compact_read_classification`] against an explicit environment snapshot —
/// the borrowed `cwd`/`package_dir` keep the read path free of per-call
/// `PathBuf` allocations.
fn compact_read_classification_with(
    raw_path: &str,
    cwd: &std::path::Path,
    package_dir: Option<&std::path::Path>,
) -> Option<CompactReadClassification> {
    // `resolveToCwd` (path-utils.ts:48-50) strips a leading `@`
    // (`stripAtPrefix`); unicode-space normalization is not mirrored.
    let raw = raw_path.strip_prefix('@').unwrap_or(raw_path);
    let absolute = lexical_resolve(cwd, raw);
    let file_name = absolute
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if file_name == "SKILL.md" {
        // `basename(dirname(absolutePath)) || fileName` (read.ts:76-78).
        let label = absolute
            .parent()
            .and_then(std::path::Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| file_name.clone());
        return Some(CompactReadClassification {
            kind: CompactReadKind::Skill,
            label,
        });
    }
    if let Some(root) = package_dir {
        // `getPiDocsClassification` (read.ts:49-66): excluded when the path is
        // the root itself or outside it.
        if let Ok(relative) = absolute.strip_prefix(root) {
            if !relative.as_os_str().is_empty() {
                let label = to_posix(relative);
                if label == "README.md"
                    || label.starts_with("docs/")
                    || label.starts_with("examples/")
                {
                    return Some(CompactReadClassification {
                        kind: CompactReadKind::Docs,
                        label,
                    });
                }
            }
        }
    }
    if COMPACT_RESOURCE_FILE_NAMES.contains(&file_name.as_str()) {
        return Some(CompactReadClassification {
            kind: CompactReadKind::Resource,
            label: cwd_relative_or_absolute(&absolute, cwd),
        });
    }
    None
}

/// `formatCompactReadCall` (read.ts:89-111): compact header +
/// ` (ctrl+o to expand)` hint, both while collapsed.
fn format_compact_read_call(
    classification: &CompactReadClassification,
    args: &serde_json::Value,
) -> String {
    with_theme(|theme| {
        let range = super::paint_read_line_range(theme, args);
        let expand_hint = theme.fg(ThemeColor::Dim, " (ctrl+o to expand)");
        match classification.kind {
            CompactReadKind::Skill => format!(
                "{}{}{range}{expand_hint}",
                theme.fg(
                    ThemeColor::CustomMessageLabel,
                    "\u{1b}[1m[skill]\u{1b}[22m "
                ),
                theme.fg(ThemeColor::CustomMessageText, &classification.label)
            ),
            CompactReadKind::Docs | CompactReadKind::Resource => {
                let kind = if classification.kind == CompactReadKind::Docs {
                    "docs"
                } else {
                    "resource"
                };
                format!(
                    "{} {}{range}{expand_hint}",
                    theme.fg(ThemeColor::ToolTitle, &theme.bold(&format!("read {kind}"))),
                    theme.fg(ThemeColor::Accent, &classification.label)
                )
            }
        }
    })
}

/// The block's call text (upstream `renderCall` composition): the write
/// content preview (write.ts:145-169), the compact read header while
/// collapsed (read.ts:151-160), else the standard per-tool call line.
fn format_block_call_text(
    tool_name: &str,
    args: &Arc<serde_json::Value>,
    expanded: bool,
    write_preview: &mut Option<WritePreviewCache>,
) -> String {
    match tool_name {
        "write" => super::write_call_text(args, expanded, write_preview),
        "read" if !expanded => match compact_read_classification(args) {
            Some(classification) => format_compact_read_call(&classification, args),
            None => format_tool_call_line("read", args, expanded),
        },
        _ => format_tool_call_line(tool_name, args, expanded),
    }
}

/// Ensure [`CallRowsCache`] holds this frame's wrapped call-line rows: one
/// entry per block, rebuilt only when the call line, the content width, the
/// palette or the environment snapshot moves. A steady frame re-pushes the
/// stored rows, where the previous per-frame shape re-formatted the line
/// (several `format!`/`fg`/`bold` allocations) and re-wrapped it (a `Vec`
/// plus one `String` per visual line) on every frame of every block.
///
/// The file-tool formatters read the process environment (`HOME`/cwd —
/// `shortenPath`, `getCompactReadClassification`), so their text is a pure
/// function of the args, the render inputs and the once-captured
/// [`CallLineEnv`] — the generation is part of the key, exactly like the
/// palette generation: an explicit [`refresh_call_line_env`] rebuilds the
/// text, a steady frame never formats it at all.
pub(crate) fn ensure_call_rows(state: &mut ToolState, expanded: bool, content_width: usize) {
    let theme_generation = Theme::generation();
    let env_generation = call_line_env_generation();
    // The args `Arc` identity plus the render inputs are the whole key (the
    // `Value` behind the `Arc` is never mutated in place — the entry holds it
    // shared, `app.rs::TextTag` documents the same invariant). The stored
    // text answers for a width-only move.
    let key_hit = state.call_rows.as_ref().is_some_and(|cache| {
        cache.expanded == expanded
            && cache.blocked == state.blocked
            && cache.theme_generation == theme_generation
            && cache.env_generation == env_generation
            && Arc::ptr_eq(&cache.args, &state.args)
    });
    if key_hit {
        if let Some(cache) = state.call_rows.as_mut() {
            if cache.width != content_width {
                bump_memo_work!(call_rows_rewraps);
                cache.rows = wrap_text_with_ansi(&cache.text, content_width);
                cache.width = content_width;
            }
            return;
        }
    }
    bump_memo_work!(call_text_formats);
    let mut text = format_block_call_text(
        &state.tool_name,
        &state.args,
        expanded,
        &mut state.write_preview,
    );
    if state.blocked {
        text.push_str(&with_theme(|theme| {
            theme.fg(ThemeColor::Warning, " · blocked")
        }));
    }
    // The formatters interpolate args (and, for `write`, file content) with
    // trusted SGR only; a raw OSC/CSI from the model must not survive the
    // formatting step.
    let text = sanitize_terminal_text(&text).into_owned();
    bump_memo_work!(call_rows_rewraps);
    let rows = wrap_text_with_ansi(&text, content_width);
    bump_memo_work!(call_rows_rebuilds);
    state.call_rows = Some(CallRowsCache {
        args: Arc::clone(&state.args),
        expanded,
        blocked: state.blocked,
        theme_generation,
        env_generation,
        width: content_width,
        text,
        rows,
    });
}

/// The block's whole row set behind [`render_user_bash`], served from the
/// per-block memo ([`UserBashRowsCache`]): the rows are rebuilt only when the
/// args/output `Arc`s, the pending/expanded flags, the width or the palette
/// generation move; a steady frame re-pushes the stored rows.
pub(crate) fn render_user_bash(
    state: &mut ToolState,
    width: usize,
    expanded: bool,
    out: &mut Rows<'_>,
) {
    let theme_generation = Theme::generation();
    let key_hit = state.user_bash_rows.as_ref().is_some_and(|cache| {
        cache.pending == state.pending
            && cache.expanded == expanded
            && cache.width == width
            && cache.theme_generation == theme_generation
            && Arc::ptr_eq(&cache.args, &state.args)
            && Arc::ptr_eq(&cache.output, &state.output)
    });
    if !key_hit {
        bump_memo_work!(user_bash_rebuilds);
        // Same shape as [`ResultRowsCache`]: build into a fresh pool the memo
        // keeps, then push the stored rows into the frame canvas.
        let mut rows: Vec<String> = Vec::new();
        {
            let mut canvas = Rows::new(&mut rows);
            super::render_user_bash_rows(state, width, expanded, &mut canvas);
            canvas.trim();
        }
        state.user_bash_rows = Some(UserBashRowsCache {
            args: Arc::clone(&state.args),
            output: Arc::clone(&state.output),
            pending: state.pending,
            expanded,
            width,
            theme_generation,
            rows,
        });
    }
    if let Some(cache) = &state.user_bash_rows {
        for row in &cache.rows {
            out.push(row);
        }
    }
}
