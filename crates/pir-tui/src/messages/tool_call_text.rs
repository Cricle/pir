use super::*;

/// `args?.a ?? args?.b` (nullish coalescing: null/undefined fall through to
/// the next key).
pub(crate) fn first_str_arg<'a>(args: &'a serde_json::Value, keys: &[&str]) -> ArgStr<'a> {
    for key in keys {
        match args.get(*key) {
            None | Some(serde_json::Value::Null) => continue,
            Some(serde_json::Value::String(value)) => return ArgStr::Str(value),
            Some(_) => return ArgStr::Invalid,
        }
    }
    ArgStr::Empty
}

pub(crate) fn str_arg<'a>(args: &'a serde_json::Value, key: &str) -> ArgStr<'a> {
    super::first_str_arg(args, &[key])
}

impl CallLineEnv {
    fn capture() -> Self {
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            home: std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                .ok(),
            package_dir: pir_core::config::env::package_dir(),
        }
    }
}

fn call_line_env_cell() -> &'static RwLock<CallLineEnv> {
    CALL_LINE_ENV.get_or_init(|| RwLock::new(CallLineEnv::capture()))
}

/// Run `f` against the captured environment. `f` receives `&Path`/`&str`
/// borrows, so callers never allocate a `PathBuf`/`String` just to read the
/// cwd or the home prefix.
pub(crate) fn with_call_line_env<T>(f: impl FnOnce(&CallLineEnv) -> T) -> T {
    let env = call_line_env_cell()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(&env)
}

/// The generation of the current environment snapshot (see
/// [`CallRowsCache`]). A steady frame reads one atomic; it never calls into
/// [`with_call_line_env`].
#[doc(hidden)]
pub fn call_line_env_generation() -> u64 {
    CALL_LINE_ENV_GENERATION.load(Ordering::Relaxed)
}

/// Re-capture the environment snapshot (cwd, `HOME`/`USERPROFILE`,
/// `PI_PACKAGE_DIR`) and return the new generation.
///
/// Normal operation never needs this (the process cwd and the relevant
/// variables are fixed at startup); it is the hook a future explicit
/// chdir/env mutation must call — the bumped generation makes every block's
/// cached call text miss on the next frame. Exposed as a test seam so the
/// invalidation path is exercised.
#[doc(hidden)]
pub fn refresh_call_line_env() -> u64 {
    let cell = call_line_env_cell();
    {
        let mut env = cell
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *env = CallLineEnv::capture();
    }
    CALL_LINE_ENV_GENERATION.fetch_add(1, Ordering::Relaxed) + 1
}

/// Replace the home prefix with `~` (render-utils.ts:10-17 `shortenPath`),
/// against the captured [`CallLineEnv`]. Borrows the input when there is no
/// home prefix to rewrite, so a steady-state call line pays neither an
/// allocation nor a `var`/`current_dir` syscall.
fn shorten_path(path: &str) -> Cow<'_, str> {
    super::with_call_line_env(|env| match env.home.as_deref() {
        Some(home) => match path.strip_prefix(home) {
            Some(rest) => Cow::Owned(format!("~{rest}")),
            None => Cow::Borrowed(path),
        },
        None => Cow::Borrowed(path),
    })
}

/// JS template interpolation of a JSON value (`${value}`): strings raw,
/// numbers/bools bare, `null` literal, everything else compact JSON.
fn js_value_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Number(number) => number.to_string(),
        serde_json::Value::Bool(flag) => flag.to_string(),
        serde_json::Value::Null => "null".to_string(),
        other => {
            // `serde_json::to_string` recurses through the value; bounded so
            // a deeply nested MCP argument cannot overflow the formatter.
            let bounded = super::sanitize_json_value(other);
            serde_json::to_string(bounded.as_ref().unwrap_or(other)).unwrap_or_default()
        }
    }
}

/// `renderToolPath` (render-utils.ts:102-112): invalid → `[invalid arg]`;
/// empty → the `emptyFallback` (or `...` in toolOutput); else accent + `~`.
/// The styling core of [`render_tool_path`], for callers ALREADY holding the
/// theme lock — re-entering `with_theme` from inside a `with_theme` closure
/// self-deadlocks the non-reentrant mutex (the write/edit/read/ls tool-line
/// freeze).
fn render_tool_path_with(theme: &Theme, raw: ArgStr<'_>, empty_fallback: Option<&str>) -> String {
    match raw {
        ArgStr::Invalid => theme.fg(ThemeColor::Error, "[invalid arg]"),
        ArgStr::Empty | ArgStr::Str("") => match empty_fallback {
            Some(fallback) => theme.fg(ThemeColor::Accent, &shorten_path(fallback)),
            None => theme.fg(ThemeColor::ToolOutput, "..."),
        },
        ArgStr::Str(path) => theme.fg(ThemeColor::Accent, &shorten_path(path)),
    }
}

/// `parseLineNumber` (render-utils.ts:32-35): numeric strings count, blank
/// strings and non-finite numbers do not.
fn parse_line_number(value: &serde_json::Value) -> Option<f64> {
    let number = match value {
        serde_json::Value::Number(number) => number.as_f64()?,
        serde_json::Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            // `Number()` rejects Rust's `inf`/`nan` spellings too; the finite
            // check below drops them (and `Infinity`) exactly like upstream.
            text.parse::<f64>().ok()?
        }
        _ => return None,
    };
    number.is_finite().then_some(number)
}

/// The unstyled `formatReadLineRange` text (render-utils.ts:38-49): shown
/// whenever either `offset` or `limit` is non-null; a lone `limit` starts at
/// line 1, and a malformed range is omitted rather than guessed at.
///
/// Deliberately theme-free: every caller already holds the theme lock, so the
/// styling step is separated out as [`paint_read_line_range`] — the same
/// "`*_with(theme, …)`" shape [`render_tool_path_with`] uses.
fn read_line_range_text(args: &serde_json::Value) -> String {
    let offset = args.get("offset").filter(|value| !value.is_null());
    let limit = args.get("limit").filter(|value| !value.is_null());
    if offset.is_none() && limit.is_none() {
        return String::new();
    }
    let start = match offset {
        Some(offset) => match parse_line_number(offset) {
            Some(start) => start,
            None => return String::new(),
        },
        None => 1.0,
    };
    match limit {
        Some(limit) => {
            let Some(count) = parse_line_number(limit) else {
                return String::new();
            };
            let end = start + count - 1.0;
            // `endLine ? `-${endLine}` : ""` — 0 is falsy in JS.
            if end != 0.0 {
                format!(":{start}-{end}")
            } else {
                format!(":{start}")
            }
        }
        None => format!(":{start}"),
    }
}

/// [`read_line_range_text`] in warning color. Takes the theme by reference:
/// the read call lines format from inside `format_tool_call_line` /
/// `format_compact_read_call`, which already hold the non-reentrant theme
/// mutex — an inner `with_theme` there self-deadlocks the UI render thread
/// (the `read` + `offset`/`limit` transcript freeze this split fixes).
pub(crate) fn paint_read_line_range(theme: &Theme, args: &serde_json::Value) -> String {
    // `return range ? theme.fg("warning", range) : ""` (read.ts:28-31): an
    // absent/malformed range must contribute nothing at all. `Theme::fg` wraps
    // even "" in its SGR pair, so painting unconditionally would splice two
    // no-op escapes into every plain `read` header.
    let range = read_line_range_text(args);
    if range.is_empty() {
        String::new()
    } else {
        theme.fg(ThemeColor::Warning, &range)
    }
}

/// `formatReadLineRange` for callers that do NOT already hold the theme lock
/// (the `tests/suites` seam; the render path uses [`paint_read_line_range`]).
#[doc(hidden)]
pub fn format_read_line_range(args: &serde_json::Value) -> String {
    with_theme(|theme| super::paint_read_line_range(theme, args))
}

pub(crate) fn replace_tabs(text: &str) -> String {
    text.replace('\t', "   ")
}

/// [`replace_tabs`] without the copy when the text holds no tab — the
/// overwhelming majority of result and diff lines: `String::replace` allocates
/// and copies even when it replaces nothing, so every tab-free output/line paid
/// a full copy on every frame.
pub(crate) fn replace_tabs_cow(text: &str) -> Cow<'_, str> {
    if text.contains('\t') {
        Cow::Owned(super::replace_tabs(text))
    } else {
        Cow::Borrowed(text)
    }
}

/// `text.replace('\t', "   ").replace('\r', "").split('\n').join("\n    ")`
/// appended to `out`: a tab becomes three spaces, a carriage return vanishes,
/// a newline becomes a newline plus the four-space value indent. The chain
/// built four intermediate `String`s per entry (and the `split`/`join` pair a
/// `Vec` on top) every frame.
fn push_indented(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '\t' => out.push_str("   "),
            '\r' => {}
            '\n' => out.push_str("\n    "),
            other => out.push(other),
        }
    }
}

/// Generic tool call header (render-utils.ts:78-96 `formatToolCallWithArgs`):
/// collapsed `key=value` pairs cut to 100 chars; expanded `key: value` lines
/// under the title.
fn format_tool_call_with_args(
    tool_name: &str,
    args: &serde_json::Value,
    expanded: bool,
    theme: &crate::theme::Theme,
) -> String {
    let header = theme.fg(ThemeColor::ToolTitle, &theme.bold(tool_name));
    if args.is_null() {
        return header;
    }
    // The compact and pretty printers below recurse through every JSON
    // level; bound the value first so a deeply nested MCP argument or tool
    // detail renders as a marker instead of exhausting the stack.
    let bounded = super::sanitize_json_value(args);
    let args = bounded.as_ref().unwrap_or(args);
    // Borrowed keys (and a single element for the non-object shape): every
    // reader below formats the key straight into the output, so the per-key
    // `String` clone the old `Vec<(String, …)>` carried was a frame-rate copy
    // of the whole argument name set.
    let entries: Vec<(&str, &serde_json::Value)> = match args {
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(key, value)| (key.as_str(), value))
            .collect(),
        other => vec![("args", other)],
    };
    if entries.is_empty() {
        return header;
    }
    if expanded {
        // One buffer for the whole `key: value` block (the previous shape
        // cloned each string value, tab/CR-normalized it into two more
        // `String`s, split/joined into two more, per entry, per frame).
        let mut body = String::new();
        for (index, (key, value)) in entries.iter().enumerate() {
            if index > 0 {
                body.push('\n');
            }
            body.push_str("  ");
            body.push_str(key);
            body.push_str(": ");
            match value {
                serde_json::Value::String(text) => push_indented(&mut body, text),
                other => push_indented(
                    &mut body,
                    &serde_json::to_string_pretty(other).unwrap_or_default(),
                ),
            }
        }
        format!("{header}\n{}", theme.fg(ThemeColor::Muted, &body))
    } else {
        // `key=value` pairs into one buffer: the old shape collected a
        // `Vec<String>` of formatted pairs and `join`ed a second full copy of
        // them, and the 100-char cut then re-copied the head through
        // `format!`.
        let mut pairs = String::with_capacity(128);
        for (index, (key, value)) in entries.iter().enumerate() {
            if index > 0 {
                pairs.push(' ');
            }
            pairs.push_str(key);
            pairs.push('=');
            pairs.push_str(&serde_json::to_string(value).unwrap_or_default());
        }
        let preview = if pairs.chars().count() > 100 {
            let mut head = String::with_capacity(100);
            head.extend(pairs.chars().take(97));
            head.push_str("...");
            head
        } else {
            pairs
        };
        format!("{header} {}", theme.fg(ThemeColor::Muted, &preview))
    }
}

/// Per-tool call-line formatter (upstream `core/tools/renderers/*`). `expanded`
/// mirrors `ToolRenderContext.expanded` (read cards and generic headers
/// change shape in expanded mode).
pub fn format_tool_call_line(tool_name: &str, args: &serde_json::Value, expanded: bool) -> String {
    with_theme(|theme| {
        let title = |name: &str| theme.fg(ThemeColor::ToolTitle, &theme.bold(name));
        let accent = |text: &str| theme.fg(ThemeColor::Accent, text);
        let output = |text: &str| theme.fg(ThemeColor::ToolOutput, text);
        let invalid = || theme.fg(ThemeColor::Error, "[invalid arg]");
        match tool_name {
            // `formatShellCall` (renderers/bash.ts:31-37): `$ cmd` in bold
            // toolTitle, an empty command shows `...`, a non-string shows
            // `[invalid arg]`; a truthy timeout appends ` (timeout Ns)`.
            "bash" | "powershell" => {
                let prompt = if tool_name == "bash" { "$" } else { "PS>" };
                let command = match super::str_arg(args, "command") {
                    ArgStr::Invalid => invalid(),
                    ArgStr::Empty | ArgStr::Str("") => output("..."),
                    ArgStr::Str(command) => command.to_string(),
                };
                let mut text = theme.fg(
                    ThemeColor::ToolTitle,
                    &theme.bold(&format!("{prompt} {command}")),
                );
                if let Some(timeout) = args.get("timeout").and_then(serde_json::Value::as_f64) {
                    if timeout != 0.0 {
                        text.push_str(
                            &theme.fg(ThemeColor::Muted, &format!(" (timeout {timeout}s)")),
                        );
                    }
                }
                text
            }
            // `formatReadCall` (renderers/read.ts:35-38).
            "read" => format!(
                "{} {}{}",
                title("read"),
                render_tool_path_with(
                    theme,
                    super::first_str_arg(args, &["file_path", "path"]),
                    None
                ),
                super::paint_read_line_range(theme, args)
            ),
            // `formatEditCall` (renderers/edit.ts:83-86).
            "edit" => format!(
                "{} {}",
                title("edit"),
                render_tool_path_with(
                    theme,
                    super::first_str_arg(args, &["file_path", "path"]),
                    None
                )
            ),
            // Write header (renderers/write.ts:106).
            "write" => format!(
                "{} {}",
                title("write"),
                render_tool_path_with(
                    theme,
                    super::first_str_arg(args, &["file_path", "path"]),
                    None
                )
            ),
            // Native subagent (`renderCall`, examples/extensions/subagent/
            // index.ts:721-760): chain/parallel get a headline with the task
            // count, scope and the first three previews; a single task names
            // the child agent and task inline.
            "subagent" => {
                let scope = args
                    .get("agentScope")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("user");
                if let Some(chain) = args
                    .get("chain")
                    .and_then(serde_json::Value::as_array)
                    .filter(|chain| !chain.is_empty())
                {
                    let mut text = format!(
                        "{} {} {}",
                        title("subagent"),
                        accent(&format!("chain ({} steps)", chain.len())),
                        theme.fg(ThemeColor::Muted, &format!("[{scope}]"))
                    );
                    for (index, step) in chain.iter().take(3).enumerate() {
                        // Upstream strips the `{previous}` placeholder before
                        // previewing a chain step.
                        let task = super::subagent_field(step, "task").replace("{previous}", "");
                        let preview = super::subagent_task_preview(task.trim(), 40);
                        text.push_str(&format!(
                            "\n  {} {} {}",
                            theme.fg(ThemeColor::Muted, &format!("{}.", index + 1)),
                            accent(super::subagent_field(step, "agent")),
                            theme.fg(ThemeColor::Dim, &preview)
                        ));
                    }
                    if chain.len() > 3 {
                        text.push_str(&format!(
                            "\n  {}",
                            theme.fg(ThemeColor::Muted, &format!("... +{} more", chain.len() - 3))
                        ));
                    }
                    text
                } else if let Some(tasks) = args
                    .get("tasks")
                    .and_then(serde_json::Value::as_array)
                    .filter(|tasks| !tasks.is_empty())
                {
                    let mut text = format!(
                        "{} {} {}",
                        title("subagent"),
                        accent(&format!("parallel ({} tasks)", tasks.len())),
                        theme.fg(ThemeColor::Muted, &format!("[{scope}]"))
                    );
                    for task in tasks.iter().take(3) {
                        let preview =
                            super::subagent_task_preview(super::subagent_field(task, "task"), 40);
                        text.push_str(&format!(
                            "\n  {} {}",
                            accent(super::subagent_field(task, "agent")),
                            theme.fg(ThemeColor::Dim, &preview)
                        ));
                    }
                    if tasks.len() > 3 {
                        text.push_str(&format!(
                            "\n  {}",
                            theme.fg(ThemeColor::Muted, &format!("... +{} more", tasks.len() - 3))
                        ));
                    }
                    text
                } else {
                    let agent = args
                        .get("agent")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("subagent");
                    let task = args
                        .get("task")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let mut text = format!("{} {}", title("subagent"), output(agent));
                    if !task.is_empty() {
                        text.push_str(&format!(" — {}", output(task)));
                    }
                    text
                }
            }
            // `formatGrepCall` (renderers/grep.ts:17-35).
            "grep" => {
                let pattern = match super::str_arg(args, "pattern") {
                    ArgStr::Invalid => invalid(),
                    ArgStr::Empty => accent("//"),
                    ArgStr::Str(pattern) => accent(&format!("/{pattern}/")),
                };
                let path = match super::str_arg(args, "path") {
                    ArgStr::Invalid => Cow::Owned(invalid()),
                    ArgStr::Empty | ArgStr::Str("") => shorten_path("."),
                    ArgStr::Str(path) => shorten_path(path),
                };
                let mut text = format!(
                    "{} {} {}",
                    title("grep"),
                    pattern,
                    output(&format!(" in {path}"))
                );
                if let ArgStr::Str(glob) = super::str_arg(args, "glob") {
                    if !glob.is_empty() {
                        text.push_str(&output(&format!(" ({glob})")));
                    }
                }
                if let Some(limit) = args.get("limit") {
                    text.push_str(&output(&format!(" limit {}", js_value_text(limit))));
                }
                text
            }
            // `formatFindCall` (renderers/find.ts:17-32).
            "find" => {
                let pattern = match super::str_arg(args, "pattern") {
                    ArgStr::Invalid => invalid(),
                    ArgStr::Empty | ArgStr::Str("") => accent(""),
                    ArgStr::Str(pattern) => accent(pattern),
                };
                let path = match super::str_arg(args, "path") {
                    ArgStr::Invalid => Cow::Owned(invalid()),
                    ArgStr::Empty | ArgStr::Str("") => shorten_path("."),
                    ArgStr::Str(path) => shorten_path(path),
                };
                let mut text = format!(
                    "{} {} {}",
                    title("find"),
                    pattern,
                    output(&format!(" in {path}"))
                );
                if let Some(limit) = args.get("limit") {
                    text.push_str(&output(&format!(" (limit {})", js_value_text(limit))));
                }
                text
            }
            // `formatLsCall` (renderers/ls.ts:17-25) — empty path falls back to ".".
            "ls" => {
                let mut text = format!(
                    "{} {}",
                    title("ls"),
                    render_tool_path_with(theme, super::str_arg(args, "path"), Some("."))
                );
                if let Some(limit) = args.get("limit") {
                    text.push_str(&output(&format!(" (limit {})", js_value_text(limit))));
                }
                text
            }
            // `codemode` (extensions/codemode/renderer.ts:71-96): title row,
            // then the script as JavaScript (`highlightCode(..., "javascript")`,
            // tabs replaced, CRs removed, trailing whitespace trimmed),
            // collapsed to 10 visual lines with the expand hint.
            "codemode" => {
                let mut text = title("codemode");
                match super::str_arg(args, "code") {
                    ArgStr::Invalid => {
                        text.push(' ');
                        text.push_str(&invalid());
                    }
                    ArgStr::Empty | ArgStr::Str("") => {}
                    ArgStr::Str(code) => {
                        let stripped = code.replace('\r', "");
                        let normalized = super::replace_tabs(stripped.trim_end());
                        let highlighted = syntax::highlight_lines_with_theme(
                            theme,
                            &normalized,
                            Some("javascript"),
                            ThemeColor::ToolOutput,
                        );
                        let max = if expanded {
                            highlighted.len()
                        } else {
                            CODEMODE_PREVIEW_LINES
                        };
                        let kept = &highlighted[..max.min(highlighted.len())];
                        if !kept.is_empty() {
                            text.push('\n');
                            text.push_str(&kept.join("\n"));
                            let remaining = highlighted.len() - kept.len();
                            if remaining > 0 {
                                text.push('\n');
                                text.push_str(&super::more_lines_hint(theme, remaining));
                            }
                        }
                    }
                }
                text
            }
            // Tools without a builtin renderer: generic header formatter.
            other => format_tool_call_with_args(other, args, expanded, theme),
        }
    })
}

// ---------------------------------------------------------------------------
// Per-tool result renderers — port of upstream `core/tools/renderers/*.ts`.
//
// The TUI entry carries the call args, the flattened result TEXT and the
// structured `details` (`ChatEntry::ToolExecution.details` mirrors upstream
// `result.details`), so the details-derived presentation — truncation
// warnings, `fullOutputPath`, the edit diff and its live preview — renders
// like upstream. The read result's expanded body and the write call preview
// additionally go through the hand-written `syntax` highlighter
// (`highlightCode`/`getLanguageFromPath`); unknown paths keep `toolOutput`,
// error output and bash output stay plain, and edit diffs keep their own
// added/removed/context colors.
// ---------------------------------------------------------------------------
