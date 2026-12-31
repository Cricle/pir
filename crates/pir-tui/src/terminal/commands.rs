use super::*;

/// Request autocomplete with the upstream force model
/// (`requestAutocomplete` / `runAutocompleteRequest`,
/// `editor.ts:2287-2316, 2364-2414`): forced (Tab) requests are gated by
/// `shouldTriggerFileCompletion` and auto-apply a single suggestion on an
/// explicit Tab; empty results close an open popup; an open popup keeps
/// its forced mode across re-queries.
pub(crate) fn request_autocomplete(app: &App, force: bool, explicit_tab: bool) {
    // BASHMODE: the shell composer has no slash-command/file popup; `!` must
    // never be confused with `/` command completion.
    if app.editor.is_bash_mode() {
        *app.autocomplete
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        return;
    }
    if force {
        let state = app.editor.state_snapshot();
        if !app.autocomplete_provider.should_trigger_file_completion(
            &state.lines,
            state.cursor_line,
            state.cursor_col,
        ) {
            return;
        }
    }
    let state = app.editor.state_snapshot();
    let suggestions = app
        .autocomplete_provider
        .suggestions(&state.lines, state.cursor_line, state.cursor_col, force)
        .filter(|suggestions| !suggestions.items.is_empty());
    let Some(suggestions) = suggestions else {
        // Argument completions may come from a dynamic provider (native
        // `CompletionService` or JS `getArgumentCompletions`) with no static
        // candidates at all — `/mode ` is the canonical case. Give the async
        // surface a chance even when the static provider returned nothing;
        // the reply opens the popup later through `apply_extension_completions`.
        let slash_argument = {
            let state = app.editor.state_snapshot();
            state.lines.get(state.cursor_line).is_some_and(|line| {
                let before: String = line.chars().take(state.cursor_col).collect();
                before.starts_with('/') && before.contains(' ')
            })
        };
        if slash_argument {
            request_extension_completions(app);
        }
        // Empty results cancel an open popup (upstream `editor.ts:2387-2391`).
        *app.autocomplete
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        return;
    };
    // Single-suggestion auto-apply on an explicit forced Tab (upstream
    // `editor.ts:2393-2410`).
    if force && explicit_tab && suggestions.items.len() == 1 {
        let item = suggestions.items[0].clone();
        let (lines, cursor_line, cursor_col) = app.autocomplete_provider.apply_completion(
            &state.lines,
            state.cursor_line,
            state.cursor_col,
            &item,
            &suggestions.prefix,
        );
        app.editor.apply_state(lines, cursor_line, cursor_col);
        app.note_editor_change();
        return;
    }
    let mut popup =
        AutocompletePopup::new(suggestions).with_max_visible(app.autocomplete_max_visible);
    popup.forced = force;
    // Upstream default highlight (`getBestAutocompleteMatchIndex`): an
    // exact value match is preselected so Enter submits what the user
    // typed (e.g. `/bug`), not a fuzzy neighbour.
    popup.select_best_match();
    *app.autocomplete
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(popup);
    // Extension completion surface (argument completions + registered
    // suggesters) rides the async dispatcher; results merge later.
    request_extension_completions(app);
}

/// Tab completion with no popup open (upstream `handleTabCompletion`,
/// `editor.ts:2266-2277`): a slash command being typed on the first editor
/// line (no space yet) completes the command list; everything else forces
/// file completion.
pub(crate) fn handle_tab_completion(app: &App) {
    let state = app.editor.state_snapshot();
    let Some(line) = state.lines.get(state.cursor_line) else {
        return;
    };
    let before: String = line.chars().take(state.cursor_col).collect();
    let trimmed = before.trim_start();
    if state.cursor_line == 0 && trimmed.starts_with('/') && !trimmed.contains(' ') {
        // Slash command completion (upstream `handleSlashCommandCompletion`,
        // `editor.ts:2279-2281`): natural force with the explicit-tab flag.
        request_autocomplete(app, false, true);
    } else {
        // Forced file completion (upstream `forceFileAutocomplete(true)`).
        request_autocomplete(app, true, true);
    }
}

/// Backslash-Enter submit gate — port of upstream `shouldSubmitOnBackslashEnter`
/// (`editor.ts:1353-1362`): true only when the pressed key is a plain,
/// enter-shaped key, shift+enter is actually bound to submit (the
/// terminal-conflation scenario the workaround exists for), and the
/// character before the cursor is `\`. Public for the display-layer tests.
pub fn should_submit_on_backslash_enter(
    kb: &crate::keybindings::Keybindings,
    key: &KeyEvent,
    state: &EditorState,
) -> bool {
    // Upstream `matchesKey(data, "enter")` (modifier 0): a plain Enter, or
    // the LF shape non-kitty terminals emit for Ctrl+J / shift+enter
    // fallbacks.
    let plain_enter = key.code == KeyCode::Enter
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
    let ctrl_j = key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL;
    if !plain_enter && !ctrl_j {
        return false;
    }
    // The gate: shift+enter must be part of the bound submit keys (upstream
    // `hasShiftEnter`, checked through the `tui.input.submit` registry id).
    let has_shift_enter = kb.keys_for_id("tui.input.submit").is_some_and(|combos| {
        combos
            .iter()
            .any(|combo| combo.code == KeyCode::Enter && combo.shift && !combo.ctrl && !combo.alt)
    });
    if !has_shift_enter {
        return false;
    }
    state.cursor_col > 0
        && state
            .lines
            .get(state.cursor_line)
            .is_some_and(|line| line.chars().nth(state.cursor_col - 1) == Some('\\'))
}

/// Apply the highlighted completion to `editor` and CLOSE the popup.
///
/// Upstream accepts with `cancelAutocomplete()` and does NOT re-run
/// `updateAutocomplete` (`editor.ts:771-810`). Re-querying here reopened the
/// popup on the text just completed: a slash command completes to
/// `/model ` (trailing space), whose argument candidates were immediately
/// offered again, so the menu stayed on screen after Enter/Tab.
/// Public for the display-layer tests.
pub fn accept_autocomplete_selection(
    slot: &Mutex<Option<AutocompletePopup>>,
    provider: &CombinedAutocompleteProvider,
    editor: &Editor,
) -> Option<String> {
    let (popup, prefix) = {
        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let popup = guard.take()?;
        let prefix = popup.suggestions.prefix.clone();
        (popup, prefix)
    };
    let item = popup.selected_item()?.clone();
    let state = editor.state_snapshot();
    let (lines, cursor_line, cursor_col) = provider.apply_completion(
        &state.lines,
        state.cursor_line,
        state.cursor_col,
        &item,
        &prefix,
    );
    editor.apply_state(lines, cursor_line, cursor_col);
    // `take()` above already emptied the slot; clear it again so the
    // post-condition (an accepted completion never leaves a live popup)
    // stays pinned if this path ever grows a refresh.
    *slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    Some(prefix)
}

/// App-side wrapper: apply the accept through the shared slot and bump the
/// editor revision so the extension snapshot republishes the accepted text.
pub(crate) fn accept_autocomplete(app: &App) -> Option<String> {
    let accepted =
        accept_autocomplete_selection(&app.autocomplete, &app.autocomplete_provider, &app.editor);
    if accepted.is_some() {
        app.note_editor_change();
    }
    accepted
}

/// Insert clipboard text at the cursor; degradation is graceful (status
/// notice, no crash).
pub(crate) fn paste_into_editor(app: &App, text: &str, entries: &mut Vec<ChatEntry>) {
    // The caller only needs the empty/non-empty distinction; the full
    // expanded payload is never materialized as a second owned copy.
    let pasted = app.editor.paste_text_discard(text);
    app.note_editor_change();
    if !pasted {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: "Clipboard contained no text".to_string(),
        });
    }
}

/// Ctrl+V / `app.clipboard.pasteImage`: request a full clipboard paste
/// (file paths → image → text) and insert it when the reply lands. A read
/// that could not be started reports the upstream error notice directly —
/// the event-loop thread still never touches arboard.
pub(crate) fn paste_from_clipboard(app: &App, entries: &mut Vec<ChatEntry>) {
    if let Err(message) = request_clipboard_paste(app) {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Error,
            text: format!("Failed to paste from clipboard: {message}"),
        });
    }
}

/// Insert a clipboard FILE-PATH or IMAGE-PATH result at the cursor
/// (upstream `insertTextAtCursor`): no paste folding, no paste-registry
/// marker. File lists get the cursor spacing rule; image paths arrive as
/// `@"…"` prompt references (see the `ImagePath` arm in the event loop) and
/// use the same spacing so the reference stays its own token.
pub(crate) fn insert_clipboard_path(app: &App, text: &str, apply_spacing: bool) {
    let state = app.editor.state_snapshot();
    let line = state
        .lines
        .get(state.cursor_line)
        .map(String::as_str)
        .unwrap_or_default();
    let before = state
        .cursor_col
        .checked_sub(1)
        .and_then(|column| line.chars().nth(column));
    let after = line.chars().nth(state.cursor_col);
    let insert = if apply_spacing {
        crate::clipboard::insert_with_cursor_spacing(text, before, after)
    } else {
        text.to_owned()
    };
    app.editor.insert_text(&insert);
    app.note_editor_change();
    update_autocomplete(app);
}

/// Insert one pasted image as a `[image #N]` chip, with the cursor spacing a
/// path insertion gets so the chip never fuses with the surrounding word.
pub(crate) fn insert_image_chip(app: &App, path: &str) {
    let state = app.editor.state_snapshot();
    let line = state
        .lines
        .get(state.cursor_line)
        .map(String::as_str)
        .unwrap_or_default();
    let before = state
        .cursor_col
        .checked_sub(1)
        .and_then(|column| line.chars().nth(column));
    // A chip is marker-shaped, so it separates like a path token.
    if before.is_some_and(|character| !character.is_whitespace()) {
        app.editor.insert_text(" ");
    }
    app.editor.insert_image_chip(path);
    app.note_editor_change();
    update_autocomplete(app);
}

/// Bash mode is the composer's explicit `!` mode bit (BASHMODE): copied file
/// paths are then space-joined and shell-quoted instead of newline-joined.
/// Text that merely starts with `!` from a paste is NOT bash mode.
pub(crate) fn editor_is_bash_mode(app: &App) -> bool {
    app.editor.is_bash_mode()
}

/// Ask for one full clipboard paste on a side thread; the outcome arrives as
/// [`WorkerEvent::ClipboardPaste`]. Returns the failure message when the read
/// could not be started (no event-loop sender, or the thread could not be
/// spawned).
///
/// The event loop must never touch arboard itself: `Clipboard::new()` /
/// `get_text()` / clipboard commands block while another process holds the
/// platform clipboard open. The read runs through
/// [`crate::clipboard::spawn_read_paste_with_exit`]; the READER THREAD retires
/// the [`App::clipboard_pending`] slot from its exit hook, so the active poll
/// cadence clears even when the read panics or its event never reaches the
/// loop.
fn request_clipboard_paste(app: &App) -> Result<(), String> {
    let events = app
        .event_tx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(events) = events else {
        return Err("clipboard event channel unavailable".to_owned());
    };
    app.clipboard_pending.fetch_add(1, Ordering::Relaxed);
    // The pending slot is retired by the READER THREAD (`on_exit`), not by the
    // `ClipboardPaste` handler: on_exit runs on every exit path — normal
    // return, a panicking reader (which delivers an error), and a failed event
    // send (where the handler never runs).
    let pending = Arc::clone(&app.clipboard_pending);
    let spawned = crate::clipboard::spawn_read_paste_with_exit(
        move |result| {
            let _ = events.send(WorkerEvent::ClipboardPaste { result });
        },
        move || {
            pending.fetch_sub(1, Ordering::Relaxed);
        },
    );
    match spawned {
        Ok(()) => Ok(()),
        Err(error) => {
            // The thread never started, so `on_exit` never runs: retire the
            // slot here (the spawn error IS this path's exit).
            app.clipboard_pending.fetch_sub(1, Ordering::Relaxed);
            Err(error.to_string())
        }
    }
}

/// Ask for one clipboard read on a side thread; the outcome arrives as
/// [`WorkerEvent::ClipboardText`]. Returns `false` when the read could not be
/// started (no event-loop sender, or the thread could not be spawned), so the
/// caller applies its existing unavailable behavior itself.
///
/// The event loop must never touch arboard itself: `Clipboard::new()` /
/// `get_text()` block while another process holds the platform clipboard
/// open, which used to freeze input and rendering. The read runs through
/// [`crate::clipboard::spawn_read_text_with_exit`]; the READER THREAD retires
/// the [`App::clipboard_pending`] slot from its exit hook, so the active poll
/// cadence clears even when the read panics or its event never reaches the
/// loop. The reply itself still carries the text for insertion.
pub(crate) fn request_clipboard_read(app: &App, target: ClipboardPasteTarget) -> bool {
    let events = app
        .event_tx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(events) = events else {
        return false;
    };
    app.clipboard_pending.fetch_add(1, Ordering::Relaxed);
    // The pending slot is retired by the READER THREAD (`on_exit`), not by the
    // `ClipboardText` handler: on_exit runs on every exit path — normal return,
    // a panicking reader, and a failed event send (where the handler never
    // runs). That is what keeps the active poll cadence from sticking when the
    // clipboard read dies instead of replying.
    let pending = Arc::clone(&app.clipboard_pending);
    let spawned = crate::clipboard::spawn_read_text_with_exit(
        move |text| {
            let _ = events.send(WorkerEvent::ClipboardText { target, text });
        },
        move || {
            pending.fetch_sub(1, Ordering::Relaxed);
        },
    );
    if spawned.is_err() {
        // The thread never started, so `on_exit` never runs: retire the slot
        // here (the spawn error IS this path's exit).
        app.clipboard_pending.fetch_sub(1, Ordering::Relaxed);
    }
    spawned.is_ok()
}

/// The path argument of a `/export <path>`-style command (upstream
/// `getPathCommandArgument`): absent for a bare command, empty for a blank
/// argument, and unquoting for a quoted path. Public for the display-layer
/// tests.
pub fn path_command_argument(command: &str, name: &str) -> Option<String> {
    let prefix = format!("/{name}");
    if command == prefix {
        return None;
    }
    let rest = command.strip_prefix(&prefix)?.trim_start();
    if rest.is_empty() {
        return None;
    }
    let first = rest.chars().next()?;
    if first == '"' || first == '\'' {
        let after_open: String = rest.chars().skip(1).collect();
        // `find` yields a BYTE offset; taking it as a char count (the old
        // shape) swallowed the closing quote whenever multibyte text
        // preceded it. `char_indices` gives a valid char boundary for
        // slicing (`/export "报告.md"` must yield `报告.md`).
        let closing = after_open
            .char_indices()
            .find(|(_, c)| *c == first)
            .map(|(index, _)| index)?;
        let path = &after_open[..closing];
        return (!path.is_empty()).then_some(path.to_owned());
    }
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let path = rest[..end].to_owned();
    (!path.is_empty()).then_some(path)
}

/// [`UnknownCommandRoute`] for a non-built-in name with BOTH registries in
/// hand. A native plugin command dispatches through the session's
/// `PluginHost`; a JS extension command dispatches through the extension
/// runtime; everything else is a prompt (upstream's fall-through).
///
/// Native wins when both sets contain the name: `PluginHost::dispatch_command`
/// resolves the shared registry entry first and only falls back to the JS
/// runtime when no registered command matched, so sending the name through
/// the worker preserves the registry's own precedence.
pub fn non_builtin_command_route(
    is_native_command: bool,
    is_extension_command: bool,
) -> UnknownCommandRoute {
    if is_native_command {
        UnknownCommandRoute::NativePlugin
    } else if is_extension_command {
        UnknownCommandRoute::Extension
    } else {
        UnknownCommandRoute::Prompt
    }
}

/// [`UnknownCommandRoute`] for a non-built-in name when only the JS registry
/// is consulted: extension commands dispatch, everything else is a prompt
/// (upstream's fall-through).
pub fn unknown_command_route(is_extension_command: bool) -> UnknownCommandRoute {
    non_builtin_command_route(false, is_extension_command)
}

/// Built-in slash-command dispatch (upstream `BUILTIN_SLASH_COMMANDS` +/// interactive-mode's editor submit handler). Parsing and name→action
/// routing live in [`crate::slash`] so the dispatch contract is testable
/// without a terminal; the caller turns [`SlashCommandOutcome::SubmitAsPrompt`]
/// into a normal prompt submission.
pub(crate) fn handle_command(
    command: &str,
    app: &mut App,
    entries: &mut Vec<ChatEntry>,
    worker: &WorkerHandle,
) -> SlashCommandOutcome {
    let Some(invocation) = crate::slash::parse_slash_command(command) else {
        // `/` or `/   `: no command name. Upstream has no separate case —
        // the text falls through to the normal prompt submission.
        return SlashCommandOutcome::SubmitAsPrompt;
    };
    let name = invocation.name;
    let args = invocation.args;
    // The reload latch is the source of truth (the working label is only a
    // display and is cleared by run-end events). `/quit` stays available so a
    // long scan cannot trap the user.
    if app.reload.is_active() && name != "quit" {
        entries.push(ChatEntry::Notice {
            kind: crate::app::NoticeKind::Warning,
            text: "Wait for the reload to finish before running another command.".to_string(),
        });
        return SlashCommandOutcome::Handled;
    }
    // Upstream matches its exact-only commands as `text === "/<name>"`: with a
    // trailing argument the whole text falls through to `session.prompt(text)`
    // — prompt-template expansion, then the model — never the command
    // (interactive-mode.ts:3161-3300, :3320-3350). pir used to run the action
    // and silently drop the argument, so `/quit now` quit and `/new please` /
    // `/clone x` hit their destructive branches (PIR-BIN-089 #3).
    if !args.is_empty() && crate::slash::exact_match_only(name) {
        return SlashCommandOutcome::SubmitAsPrompt;
    }
    // `/keys [list|check|<id>]` inspects the live keymap. It is handled here
    // (before the builtin-action and plugin routing) because it is a debug
    // surface over `app.keybindings`, not an action with side effects; the
    // rendering itself is pure and lives in `crate::slash` so it is testable
    // without a terminal.
    if name == "keys" {
        use crate::slash::{keys_argument, keys_id_text, keys_text_with_ids, KeysArgument};
        let (kind, text) = match keys_argument(args) {
            KeysArgument::List => {
                // Plugin ids live only in the resolved snapshot; the side map
                // carries them in host registration order.
                let plugin_ids: Vec<String> = app
                    .plugin_shortcuts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .bindings
                    .iter()
                    .map(|binding| binding.id.clone())
                    .collect();
                (
                    crate::app::NoticeKind::Status,
                    keys_text_with_ids(&app.keybindings, &plugin_ids),
                )
            }
            KeysArgument::Check => {
                let plugin_diagnostics = app
                    .plugin_shortcuts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .diagnostics
                    .clone();
                (
                    crate::app::NoticeKind::Status,
                    crate::slash::keys_check_text_with(&app.keybindings, &plugin_diagnostics),
                )
            }
            KeysArgument::Id(id) => match keys_id_text(&app.keybindings, &id) {
                Ok(text) => (crate::app::NoticeKind::Status, text),
                Err(text) => (crate::app::NoticeKind::Warning, text),
            },
        };
        entries.push(ChatEntry::Notice { kind, text });
        return SlashCommandOutcome::Handled;
    }
    let Some(action) = crate::slash::builtin_action(name) else {
        // Plugin-registered slash command. Two registries are consulted:
        // - NATIVE commands (Rust backend in the session's `PluginHost`:
        //   `/todos`, `/phone-start`, ...) run on the worker through
        //   `PluginHost::dispatch_command` — they are not JS extension
        //   commands and never appear in `command_defs()`;
        // - JS extension commands keep the existing dispatcher path.
        // Every other name is NOT a command upstream — the text falls
        // through to the normal prompt submission (see
        // [`non_builtin_command_route`]; this is the `/skill:<name>` /
        // template path).
        let is_native_command = app
            .native_commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|command| command == name);
        let is_extension_command = app
            .ext
            .as_ref()
            .is_some_and(|extensions| extensions.command_defs().iter().any(|def| def.name == name));
        return match non_builtin_command_route(is_native_command, is_extension_command) {
            UnknownCommandRoute::NativePlugin => {
                if worker.dispatch_plugin_command(name.to_string(), args.to_string()) {
                    SlashCommandOutcome::Handled
                } else {
                    entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Warning,
                        text: format!("Command /{name} has no worker to run it"),
                    });
                    SlashCommandOutcome::Handled
                }
            }
            UnknownCommandRoute::Extension => {
                if let Some(dispatcher) = &app.ext_dispatcher {
                    dispatcher.dispatch_command(name.to_string(), args.to_string());
                    entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Status,
                        text: format!("Dispatched extension command /{name}"),
                    });
                } else {
                    entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Warning,
                        text: format!("Extension command /{name} has no dispatcher"),
                    });
                }
                SlashCommandOutcome::Handled
            }
            UnknownCommandRoute::Prompt => SlashCommandOutcome::SubmitAsPrompt,
        };
    };

    match action {
        crate::slash::SlashAction::Model => {
            if args.is_empty() {
                let mut overlay = app
                    .overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let scoped = has_model_scope(app);
                let models = selector_model_pairs(app);
                let scoped_models = scoped_model_pairs(app);
                let names = model_names(app);
                let current = app
                    .configured
                    .as_ref()
                    .map(|c| format!("{}/{}", c.model.provider, c.model.id));
                let selector =
                    ModelSelector::new_with_names(&models, &names, current.as_deref(), None);
                if scoped && !scoped_models.is_empty() {
                    selector.set_scoped_models_with_names(&scoped_models, &names);
                }
                overlay.model = Some(selector);
            } else {
                // `/model <term>`: match the argument directly (upstream
                // `handleModelCommand` → `findExactModelReferenceMatch`;
                // matching runs against the scoped list when a scope is
                // active, interactive-mode.ts:5219-5223); fall back to the
                // selector only when absent/ambiguous.
                let models = selector_model_pairs(app);
                match crate::slash::resolve_model_argument(args, &models) {
                    crate::slash::ModelMatch::Found {
                        provider,
                        model_id,
                        thinking_level,
                    } => {
                        worker.set_model(provider.clone(), model_id.clone(), true);
                        app.apply_local_model(&provider, &model_id);
                        // A `:level` suffix on the reference rides the
                        // `/thinking <level>` path, resolved against the
                        // model just applied (upstream `d7f7e0dfe`).
                        if let Some(level) = thinking_level {
                            apply_thinking_level_command(
                                app,
                                entries,
                                worker,
                                level,
                                level.wire_key(),
                            );
                        }
                    }
                    crate::slash::ModelMatch::Ambiguous(matches) => {
                        let list = matches
                            .iter()
                            .map(|(p, m)| format!("{p}/{m}"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Warning,
                            text: format!("Ambiguous model \"{args}\": {list}"),
                        });
                    }
                    crate::slash::ModelMatch::NotFound => {
                        // Upstream `findExactModelMatch` (interactive-mode.ts
                        // :5217-5249): a miss refreshes the model catalogs
                        // (15s deadline upstream; per-provider warnings) and
                        // then re-opens the selector with the query. pir runs
                        // `update_model_catalogs` on a background thread; the
                        // reply (`WorkerEvent::CatalogRefreshed`) re-opens the
                        // selector.
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Status,
                            text: "Refreshing model catalogs…".to_string(),
                        });
                        let event_tx = app
                            .event_tx
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        let query = args.to_string();
                        let agent_dir = super::global_agent_dir();
                        let scoped = has_model_scope(app);
                        let session = app.session.clone();
                        let _ = std::thread::Builder::new()
                            .name("pir-catalog-refresh".to_owned())
                            .spawn(move || {
                                let error = if scoped {
                                    // A scope pins the match set upstream
                                    // (`cachedMatch || scopedModels.length >
                                    // 0` short-circuits the refresh).
                                    None
                                } else {
                                    pir_core::coding_agent::package_manager::update_model_catalogs(
                                        &agent_dir,
                                    )
                                    .err()
                                    .map(|error| {
                                        format!("Could not refresh model catalogs: {error}")
                                    })
                                };
                                // Provider-owned model lists refresh through
                                // the live session (overlay first); the
                                // `CatalogRefreshed` handler re-reads
                                // `model_pairs`, which is session-scoped.
                                let _ = refresh_session_provider_models(&session);
                                if let Some(event_tx) = event_tx {
                                    let _ = event_tx
                                        .send(WorkerEvent::CatalogRefreshed { error, query });
                                }
                            });
                    }
                }
            }
        }
        crate::slash::SlashAction::Thinking => {
            if args.is_empty() {
                let levels = thinking_levels_for_active_model(app);
                let mut overlay = app
                    .overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let current = app
                    .thinking_level
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let default = app.configured.as_ref().and_then(|c| {
                    c.settings
                        .default_thinking_level
                        .map(|level| level.wire_key().to_string())
                });
                overlay.thinking =
                    Some(ThinkingSelector::new(&current, &levels, default.as_deref()));
            } else {
                // `/thinking <level>`: apply the argument directly (upstream
                // `handleThinkingCommand`), validated against the ACTIVE
                // model's supported ladder — offering/accepting a level the
                // model maps to null would silently clamp (medium → high).
                match crate::slash::thinking_level_argument(args) {
                    Ok(level) => {
                        apply_thinking_level_command(app, entries, worker, level, args.trim());
                    }
                    Err(message) => entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Error,
                        text: message,
                    }),
                }
            }
        }
        // `/image [path]` — pir-only local image preview. It honors
        // `terminal.showImages` / `terminal.imageWidthCells` (upstream feeds
        // both into every image render through `getShowImages()` /
        // `getImageWidthCells()`); without the `image-protocol` feature the
        // row is the upstream text fallback instead of halfblocks.
        crate::slash::SlashAction::Image => {
            // No argument: preview the image the composer currently carries a
            // chip for. That is the reading half of the paste flow — the user
            // dropped an image in and wants to check it before sending — so an
            // empty composer falls back to the usage line.
            let args = if args.is_empty() {
                match app.editor.latest_image_path() {
                    Some(path) => path,
                    None => {
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Warning,
                            text: "Usage: /image <path> (or paste an image first)".to_string(),
                        });
                        return SlashCommandOutcome::Handled;
                    }
                }
            } else {
                args.to_owned()
            };
            let terminal_settings = app
                .configured
                .as_ref()
                .and_then(|configured| configured.settings.terminal.as_ref())
                .cloned();
            let image_settings =
                crate::image_preview::ImageSettings::from_terminal(terminal_settings.as_ref());
            // Resolve a relative argument against the active session cwd;
            // absolute paths pass through unchanged.
            let image_path = crate::image_preview::resolve_image_path(
                std::path::Path::new(&args),
                &app.image_cwd(),
            );
            // Read/decode/base64 on a helper thread: a 32 MiB camera image
            // took long enough to freeze input on the UI thread.
            let event_tx = app
                .event_tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let thread_path = image_path.clone();
            let _ = std::thread::Builder::new()
                .name("pir-image-preview".to_owned())
                .spawn(move || {
                    let result = crate::image_preview::render_image_with_terminal(
                        &thread_path,
                        IMAGE_PREVIEW_MAX_ROWS,
                        image_settings,
                        terminal_settings.as_ref(),
                    );
                    if let Some(event_tx) = event_tx {
                        let _ = event_tx.send(WorkerEvent::ImagePreview {
                            path: thread_path,
                            result,
                        });
                    }
                });
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: format!("/image: rendering {}…", image_path.display()),
            });
            return SlashCommandOutcome::Handled;
        }
        // `/new` starts the same session switch as the `app.session.new`
        // keybinding; `/clear` is a hidden alias that routes here too
        // (`slash::HIDDEN_ALIASES`).
        crate::slash::SlashAction::New => {
            start_new_session(app, entries, worker);
        }
        crate::slash::SlashAction::Compact => {
            // The reload's resource/tool-set swap must not land mid-compaction
            // (and vice versa): the global slash guard covers this too, but
            // keep the dedicated refusal explicit for this action.
            if app.reload.is_active() {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: "Wait for the reload to finish before compacting.".to_string(),
                });
                return SlashCommandOutcome::Handled;
            }
            // Manual compaction through the worker's AgentSession; custom
            // instructions pass through (upstream `/compact [instructions]`).
            // The outcome (tokens before / failure) arrives as a Status/Error
            // worker event.
            worker.compact(crate::slash::compact_instructions(args));
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: "Compacting session…".to_string(),
            });
        }
        crate::slash::SlashAction::Export => {
            // Upstream `handleExportCommand`: `/export` exports to the derived
            // path, `/export <path>` to the given file.
            let output = path_command_argument(command, "export");
            worker.export(output);
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: "Exporting session to HTML…".to_string(),
            });
        }
        crate::slash::SlashAction::Resume => {
            handle_resume_command(app, entries, worker);
        }
        crate::slash::SlashAction::Fork => {
            // Upstream `showUserMessageSelector`: pick a previous user
            // message, then fork the session from it. The message list
            // arrives as a worker event (`WorkerEvent::UserMessages`) and
            // opens the fork selector overlay; Esc keeps the current
            // position.
            worker.user_message_list();
        }
        crate::slash::SlashAction::Clone => {
            // Duplicate the current session at the current position (upstream
            // `/clone`): the clone carries the same transcript, so the rebind
            // clears the TUI side and the worker replays the copy. A rebind
            // aborts the in-flight run; refuse the command instead of silently
            // truncating the reply (A44-F01).
            if worker.is_streaming() {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: "Cannot clone while the agent is running; stop or wait for the current response first."
                        .to_string(),
                });
                return SlashCommandOutcome::Handled;
            }
            app.program_status_session_reset();
            reset_session_transcript(app, entries);
            let switch_epoch = app.session_switch.begin();
            let sent = worker.fork_session("Cloned", switch_epoch);
            arm_session_switch(app, sent, switch_epoch);
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: "Cloning session…".to_string(),
            });
        }
        crate::slash::SlashAction::Name => {
            // `/name <name>` sets the display name (upstream
            // `handleNameCommand`); bare `/name` shows the current one —
            // dim `Session name: <current>` upstream, with the usage warning
            // only when no name is set (interactive-mode.ts:6664-6690).
            if args.is_empty() {
                match crate::slash::name_display(app.session_name.as_deref()) {
                    Ok(current) => entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Status,
                        text: current,
                    }),
                    Err(usage) => entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Warning,
                        text: usage,
                    }),
                }
            } else {
                match crate::slash::name_argument(args) {
                    Ok(name) => worker.set_session_name(name),
                    Err(usage) => entries.push(ChatEntry::Notice {
                        kind: crate::app::NoticeKind::Warning,
                        text: usage,
                    }),
                }
            }
        }
        crate::slash::SlashAction::Session => {
            // Hidden `/session` info view (the `/sessions` picker is the
            // menu-visible surface); the report arrives as a worker event.
            worker.session_info();
        }
        crate::slash::SlashAction::Sessions => {
            // Same-window session tabs: bare `/sessions` opens the picker;
            // `new`/`next`/`prev`/`close`/`<index>`/`<path>` switch directly.
            handle_sessions_command(args, app, entries, worker);
        }
        crate::slash::SlashAction::Copy => {
            // `/copy` copies the last agent message (upstream `/copy`); the
            // optional argument copies the last N messages, or every message
            // with `all`.
            match crate::slash::copy_count_argument(args) {
                Ok(count) => copy_agent_messages(app, entries, count),
                Err(message) => entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: message,
                }),
            }
        }
        crate::slash::SlashAction::Settings => {
            // Upstream `showSettingsSelector`: the interactive settings menu
            // (upstream `SettingsSelectorComponent` + `SettingsList`). Values
            // cycle with the arrow keys and write back through the global
            // settings store immediately.
            let cwd = std::env::current_dir().unwrap_or_default();
            let global_dir = super::global_agent_dir();
            let trusted = pir_core::config::trust::resolve_cwd_trust(&cwd, &global_dir);
            let manager = pir_core::config::settings::SettingsManager::load(
                &global_dir,
                &cwd.join(".pi"),
                &cwd,
                trusted,
            );
            let context = SettingsMenuContext {
                // The theme SUBMENU detects the automatic (`light/dark` pair)
                // setting from this value, so it must be the raw settings
                // string, not the resolved palette name.
                current_theme: manager
                    .settings
                    .theme
                    .clone()
                    .or_else(|| Some(crate::theme::current_theme_name())),
                available_themes: crate::theme::all_theme_entries()
                    .into_iter()
                    .map(|entry| entry.name)
                    .collect(),
                // W11-C: the per-model thinking submenu's model list is the
                // registry's catalog (upstream `availableDefaultModels`).
                models: app
                    .configured
                    .as_ref()
                    .map(|configured| {
                        configured
                            .registry
                            .get_models()
                            .iter()
                            .map(|model| crate::settings_menu::ModelThinkingOption {
                                provider: model.provider.clone(),
                                id: model.id.clone(),
                                levels: crate::settings_menu::thinking_levels_for_model(model),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                model_thinking_levels: manager
                    .settings
                    .model_thinking_levels
                    .as_ref()
                    .map(|levels| {
                        levels
                            .iter()
                            .filter_map(|(model, level)| {
                                serde_json::to_value(level)
                                    .ok()
                                    .and_then(|value| value.as_str().map(str::to_string))
                                    .map(|level| (model.clone(), level))
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                default_thinking_level: manager
                    .settings
                    .default_thinking_level
                    .map(|level| {
                        serde_json::to_value(level)
                            .ok()
                            .and_then(|value| value.as_str().map(str::to_string))
                            .unwrap_or_default()
                    })
                    .unwrap_or_default(),
            };
            let menu = SettingsMenu::new(&manager.settings, context);
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .settings = Some(menu);
        }
        crate::slash::SlashAction::Quit => {
            return if crate::slash::action_quits(action) {
                SlashCommandOutcome::Quit
            } else {
                SlashCommandOutcome::Handled
            };
        }
        crate::slash::SlashAction::Help => {
            // Discoverability is the complaint that started this pass: the
            // old list omitted every native plugin command (`/plan`, `/check`,
            // `/todos`, …) because it was a hand-kept string. Build it from
            // the live registries instead — builtin autocomplete commands,
            // the host's native command names, and the loaded extensions — so
            // a command is never missing from its own help output.
            let native: Vec<String> = app
                .native_commands
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let extensions: Vec<String> = app
                .ext
                .as_ref()
                .map(|extensions| {
                    extensions
                        .command_defs()
                        .into_iter()
                        .map(|command| command.name)
                        .collect()
                })
                .unwrap_or_default();
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: crate::slash::help_text(&native, &extensions),
            });
        }
        crate::slash::SlashAction::Tree => {
            // List the session tree on the worker; the entries open the tree
            // selector overlay, Enter branches (upstream `showTreeSelector`).
            worker.tree_list();
        }
        crate::slash::SlashAction::ScopedModels => {
            // Open the session-only enable/disable selector (upstream
            // `showModelsSelector` → `ScopedModelsSelectorComponent`):
            // Changes apply per toggle through the worker
            // (`session.setScopedModels`) and are session-only — persisting
            // to settings (`app.models.save`) needs the settings-menu seam
            // pir does not have yet.
            // Upstream seeds this selector from `getAvailableSnapshot()`, so
            // unconfigured catalog providers stay out of the enable list.
            let models = app_configured_model_pairs(app, model_pairs(app));
            let enabled = {
                let scoped = app
                    .scoped_refs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if scoped.is_empty() {
                    crate::slash::EnabledModels::all()
                } else {
                    crate::slash::EnabledModels::explicit(scoped)
                }
            };
            let mut overlay = app
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let selector =
                ScopedModelsSelector::new_with_names(&models, &model_names(app), enabled);
            // Live in-selector catalog refresh (upstream
            // `showModelsSelector`, interactive-mode.ts:5447-5494): the
            // selector opens on the cached catalog with the pending status
            // and refreshes in the background; the reply
            // (`WorkerEvent::ScopedModelsRefreshed`) updates the OPEN
            // selector in place.
            let (pending, pending_kind) = scoped_models_refresh_pending();
            selector.set_refresh_status(pending, pending_kind);
            overlay.scoped_models = Some(selector);
            drop(overlay);
            // A fresh selector starts unfiltered; drop any shared query left
            // by the previously open selector.
            *app.selector_query
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = String::new();
            let event_tx = app
                .event_tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let agent_dir = super::global_agent_dir();
            let session = app.session.clone();
            let _ = std::thread::Builder::new()
                .name("pir-scoped-models-refresh".to_owned())
                .spawn(move || {
                    let (pairs, error, timed_out) =
                        match pir_core::coding_agent::package_manager::update_model_catalogs(
                            &agent_dir,
                        ) {
                            Ok(()) => {
                                // Refresh the live session's provider lists
                                // through `refresh_for_session` (its overlay,
                                // never the process-shared last writer) and
                                // list the refreshed session catalog.
                                let models =
                                    refresh_session_provider_models(&session).unwrap_or(models);
                                let store = catalog_store_ids(&agent_dir, &models);
                                (merged_catalog_pairs(&models, &store), None, false)
                            }
                            Err(error) => {
                                let text = error.to_string();
                                if text.starts_with("Model catalog refresh timed out") {
                                    (Vec::new(), None, true)
                                } else {
                                    // The aggregate CLI text already carries
                                    // the upstream `Could not refresh model
                                    // catalogs: …` prefix for the CLI; the
                                    // status line re-adds it, so only the
                                    // provider detail is forwarded.
                                    let detail = text
                                        .strip_prefix("Could not refresh model catalogs: ")
                                        .unwrap_or(&text)
                                        .to_string();
                                    (Vec::new(), Some(detail), false)
                                }
                            }
                        };
                    if let Some(event_tx) = event_tx {
                        let _ = event_tx.send(WorkerEvent::ScopedModelsRefreshed {
                            pairs,
                            error,
                            timed_out,
                        });
                    }
                });
        }
        crate::slash::SlashAction::Trust => {
            // Upstream `showTrustSelector`: the project-trust decision
            // selector; Enter persists the decision into trust.json
            // (`trustStore.setMany(selection.updates)`).
            let cwd = std::env::current_dir().unwrap_or_default();
            let global_dir = super::global_agent_dir();
            let store = pir_core::config::trust::ProjectTrustStore::new(&global_dir);
            let options = pir_core::config::trust::get_project_trust_options(&cwd);
            let saved = store.get(&cwd);
            let saved_index = saved.as_ref().and_then(|entry| {
                options.iter().position(|option| {
                    option.trusted == entry.decision
                        && option.updates.iter().any(|(path, decision)| {
                            *decision == Some(entry.decision)
                                && pir_core::config::trust::normalize_cwd(path) == entry.path
                        })
                })
            });
            let saved_text = match &saved {
                Some(entry) => format!(
                    "{} ({})",
                    if entry.decision {
                        "trusted"
                    } else {
                        "untrusted"
                    },
                    entry.path.display()
                ),
                None => "none".to_string(),
            };
            let trusted = pir_core::config::trust::resolve_cwd_trust(&cwd, &global_dir);
            let selector = TrustSelector::new(
                cwd.display().to_string(),
                saved_text,
                trusted,
                options.iter().map(From::from).collect(),
                saved_index,
            );
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .trust = Some(selector);
        }
        crate::slash::SlashAction::Login => {
            // Upstream `handleLoginCommand` (interactive-mode.ts:5848-5872):
            // no argument starts the auth-TYPE selector ("Sign in with an
            // account" → "Sign in with an API key" → the dedicated "Sign in
            // with Radius" entry last, RADIUS_LOGIN_INTRO description);
            // a provider argument with both auth types opens the scoped
            // auth-type selector; a single-method provider starts its login
            // directly. `login_provider_options` builds the provider rows
            // (upstream `getLoginProviderOptions`, :5788-5821): one OAuth row
            // AND one API-key row per provider, each carrying the
            // stored-credential status markers and the subscription flag.
            let providers = login_provider_options(app);
            let requested = args.trim().to_lowercase();
            let matching: Vec<AuthProviderOption> = providers
                .iter()
                .filter(|provider| provider.id == requested)
                .cloned()
                .collect();
            if let [single] = &matching[..] {
                app.overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .auth = Some(AuthSelector::login(providers));
                start_provider_login(app, entries, single.clone());
                return SlashCommandOutcome::Handled;
            }
            if let [first, second] = &matching[..] {
                // Both auth methods of ONE provider: the scoped auth-type
                // selector (upstream interactive-mode.ts:5860-5869).
                if first.id == second.id {
                    let oauth_row = first.kind == crate::command_dialogs::AuthProviderKind::OAuth;
                    let session = live_session(app);
                    let subscription_label = tui_oauth_flow_for(session.as_deref(), &first.id)
                        .and_then(|flow| flow.login_label().map(str::to_string));
                    app.overlay
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .auth_type = Some(crate::command_dialogs::AuthTypeSelector::for_provider(
                        &first.label,
                        oauth_row,
                        !oauth_row,
                        subscription_label,
                    ));
                    return SlashCommandOutcome::Handled;
                }
            }
            // The top-level flow starts with the auth-type selector (upstream
            // `showOAuthSelector("login")` → `showLoginAuthTypeSelector`).
            app.overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .auth_type = Some(crate::command_dialogs::AuthTypeSelector::login());
        }
        crate::slash::SlashAction::Logout => {
            // Upstream `showOAuthSelector("logout")`: list the stored
            // credentials `/login` saved; selecting one removes it
            // (environment variables and models.json are untouched).
            let storage = pir_core::ai::auth::FileAuthStorage::default_storage();
            let providers: Vec<AuthProviderOption> = storage
                .list_stored()
                .unwrap_or_default()
                .into_iter()
                .map(|(provider, credential_type)| AuthProviderOption {
                    label: provider.clone(),
                    id: provider.clone(),
                    status: "stored credential".to_string(),
                    status_kind: Some(match credential_type {
                        pir_core::ai::auth::StoredCredentialType::OAuth => {
                            crate::command_dialogs::AuthProviderKind::OAuth
                        }
                        pir_core::ai::auth::StoredCredentialType::ApiKey => {
                            crate::command_dialogs::AuthProviderKind::ApiKey
                        }
                    }),
                    kind: crate::command_dialogs::AuthProviderKind::OAuth,
                    subscription: pir_core::ai::auth::oauth_flow_for(&provider, None)
                        .is_some_and(|flow| flow.is_subscription()),
                    description: (provider == "radius")
                        .then(|| crate::command_dialogs::RADIUS_LOGIN_INTRO.to_string()),
                })
                .collect();
            if providers.is_empty() {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Status,
                    text: "No stored credentials to remove. /logout only removes credentials saved by /login; environment variables and models.json config are unchanged.".to_string(),
                });
            } else {
                app.overlay
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .auth = Some(AuthSelector::logout(providers));
            }
        }
        crate::slash::SlashAction::Changelog => {
            // Parse the repo CHANGELOG.md (upstream `handleChangelogCommand`
            // → `parseChangelog`): entries render newest first; a missing or
            // unparsable file reports "No changelog entries found.".
            // Upstream reads the changelog SHIPPED WITH THE PACKAGE
            // (changelog.ts), never the CWD: pir resolves it next to the
            // binary, then the agent dir, then the CWD.
            let text = changelog_content()
                .map(|content| crate::slash::changelog_text(&content))
                .unwrap_or_else(|| "No changelog entries found.".to_string());
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text,
            });
        }
        crate::slash::SlashAction::Hotkeys => {
            // Full shortcut table (upstream `handleHotkeysCommand`): the
            // `tui.*` registry rows from the live (settings-overridden)
            // keybindings plus the app-level hints. The extension-shortcut
            // section is upstream-only (pir has no extension shortcut
            // renderer here).
            let kb = &app.keybindings;
            let keys_for = |ids: &[&str]| -> String {
                ids.iter()
                    .filter_map(|id| kb.keys_for_id(id))
                    .flat_map(|combos| combos.iter().map(combo_text).collect::<Vec<_>>())
                    .collect::<Vec<_>>()
                    .join(" / ")
            };
            let row = |ids: &[&str], action: &str| (keys_for(ids), action.to_owned());
            let navigation = vec![
                row(
                    &["tui.editor.cursorUp", "tui.editor.cursorDown"],
                    "Move cursor / browse history",
                ),
                row(
                    &["tui.editor.cursorLeft", "tui.editor.cursorRight"],
                    "Move cursor",
                ),
                row(
                    &["tui.editor.cursorWordLeft", "tui.editor.cursorWordRight"],
                    "Move by word",
                ),
                row(&["tui.editor.cursorLineStart"], "Start of line"),
                row(&["tui.editor.cursorLineEnd"], "End of line"),
                row(
                    &["tui.editor.pageUp", "tui.editor.pageDown"],
                    "Scroll by page",
                ),
            ];
            let editing = vec![
                row(&["tui.input.submit"], "Send message"),
                row(&["tui.input.newLine"], "New line"),
                row(&["tui.editor.deleteWordBackward"], "Delete word backwards"),
                row(&["tui.editor.deleteWordForward"], "Delete word forwards"),
                row(&["tui.editor.deleteToLineStart"], "Delete to start of line"),
                row(&["tui.editor.deleteToLineEnd"], "Delete to end of line"),
                row(&["tui.editor.yank"], "Paste the most-recently-deleted text"),
                row(
                    &["tui.editor.yankPop"],
                    "Cycle through the deleted text after pasting",
                ),
                row(&["tui.editor.undo"], "Undo"),
            ];
            let other = vec![
                row(&["tui.input.tab"], "Path completion / accept autocomplete"),
                (
                    app_chord_text(app, "app.interrupt", "esc"),
                    "Cancel autocomplete / abort streaming".to_owned(),
                ),
                (
                    app_chord_text(app, "app.clear", "ctrl+c"),
                    "Abort run (streaming) / clear editor, twice exits".to_owned(),
                ),
                (
                    app_chord_text(app, "app.exit", "ctrl+d"),
                    "Exit (when editor is empty)".to_owned(),
                ),
                (
                    app_chord_text(app, "app.thinking.cycle", "shift+tab"),
                    "Cycle thinking level".to_owned(),
                ),
                (
                    // Resolve the LIVE chords like the neighbouring rows do
                    // (PIR-TUI-031): the Windows defaults are `ctrl+p` /
                    // `alt+p`, not the `shift+ctrl+p` this table used to
                    // hardcode, so the help surface now teaches the keys the
                    // handler actually routes.
                    model_cycle_chord_text(app),
                    "Cycle models".to_owned(),
                ),
                (
                    app_chord_text(app, "app.model.select", "ctrl+l"),
                    "Open model selector".to_owned(),
                ),
                (
                    app_chord_text(app, "app.tools.expand", "ctrl+o"),
                    "Toggle tool output expansion".to_owned(),
                ),
                (
                    app_chord_text(app, "app.tools.output", "alt+o"),
                    "Page the last tool output".to_owned(),
                ),
                (
                    app_chord_text(app, "app.message.copy", "ctrl+x"),
                    "Copy the last agent message".to_owned(),
                ),
                (
                    app_chord_text(app, "app.message.dequeue", "alt+up"),
                    "Restore queued messages to the editor".to_owned(),
                ),
                (
                    {
                        let label = app
                            .keybindings
                            .keys_for_app_id("app.editor.external")
                            .and_then(|combos| combos.first().map(combo_text))
                            .unwrap_or_else(|| "ctrl+g".to_string());
                        label
                    },
                    "Edit message in external editor".to_owned(),
                ),
                (
                    // Same rule as the model-cycle row (PIR-TUI-031): the
                    // Windows default for `app.message.followUp` is `ctrl+q`,
                    // and `alt+enter` is a NEWLINE in the editor — printing it
                    // here taught a key that does something else entirely.
                    app_chord_text(app, "app.message.followUp", "ctrl+q"),
                    "Queue follow-up message".to_owned(),
                ),
                (
                    app_chord_text(app, "app.thinking.toggle", "ctrl+t"),
                    "Show/hide thinking blocks".to_owned(),
                ),
                // The two pir-only transcript chords have no `app.*` id (they
                // are `TuiAction`s, not upstream ids), so they resolve through
                // the action table.
                (
                    action_chord_text(app, TuiAction::AgentViewCycle, "ctrl+shift+s"),
                    "Cycle main/subagent transcript".to_owned(),
                ),
                ("/".to_owned(), "Slash commands".to_owned()),
                ("!".to_owned(), "Run bash command".to_owned()),
                (
                    "!!".to_owned(),
                    "Run bash command (excluded from context)".to_owned(),
                ),
            ];
            // Extension-registered shortcuts (upstream
            // interactive-mode.ts:6901-6914): one row per
            // `pi.registerShortcut` binding, the description falling back to
            // the extension source path.
            let mut sections = vec![
                ("Navigation", navigation),
                ("Editing", editing),
                ("Other", other),
            ];
            {
                // Render ONLY the resolved plugin bindings: the raw JS
                // `registerShortcut` cache is a second registry that cannot
                // reflect a `[]` disable, a user rebind, a reserved-chord
                // rejection or a shadowing conflict. `plugin_shortcuts.bindings`
                // is the host's accepted set and `keybindings.key_text_for`
                // applies the user layer.
                let plugin_bindings = app
                    .plugin_shortcuts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .bindings
                    .clone();
                let mut rows: Vec<(String, String)> = Vec::new();
                for shortcut in &plugin_bindings {
                    let key = app.keybindings.key_text_for(&shortcut.id);
                    if key.is_empty() {
                        continue;
                    }
                    rows.push((
                        key,
                        shortcut
                            .description
                            .clone()
                            .unwrap_or_else(|| "Plugin shortcut".to_owned()),
                    ));
                }
                if !rows.is_empty() {
                    sections.push(("Extensions", rows));
                }
            }
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: crate::slash::hotkeys_text(&sections),
            });
        }
        crate::slash::SlashAction::Reload => {
            // Upstream `handleReloadCommand` (interactive-mode.ts:5357-5365):
            // a reload swaps keybindings, themes, skills, prompts, extensions
            // and the MCP plan; doing that under a live request can swap the
            // declared tool set mid-run (the observed MCP "Tool not found"
            // window) or deadlock the worker. Refuse until the run settles.
            if worker.is_streaming() {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: "Wait for the current response to finish before reloading.".to_string(),
                });
                return SlashCommandOutcome::Handled;
            }
            // One reload at a time: the discovery runs on a helper thread and
            // applies on completion. A second `/reload` before then would
            // scan concurrently and race two outcomes (upstream replaces the
            // editor with a modal reload box, so no second command can be
            // entered).
            if app.reload.is_active() {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: "A reload is already in progress.".to_string(),
                });
                return SlashCommandOutcome::Handled;
            }
            let compacting = app
                .working_message
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_deref()
                .is_some_and(|message| message.starts_with("Compacting"));
            if compacting {
                entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: "Wait for compaction to finish before reloading.".to_string(),
                });
                return SlashCommandOutcome::Handled;
            }
            // Full resource reload (upstream `handleReloadCommand`): the
            // settings/theme/resource discovery runs on a helper thread so a
            // large repository or agent dir cannot freeze input/repaint
            // (upstream paints a reload box, yields a tick, then awaits
            // `session.reload()`). The UI applies the result when the worker
            // event channel delivers it.
            let cwd = std::env::current_dir().unwrap_or_default();
            let global_dir = super::global_agent_dir();
            let resource_paths = app.resource_paths.clone();
            let event_tx = app
                .event_tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let start_text =
                "Reloading keybindings, extensions, skills, prompts, themes, and context files...";
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: start_text.to_string(),
            });
            // Keeps the event loop at its active cadence until the result
            // arrives (the reload completes on the worker event channel, which
            // is not a pollable input handle), and paints the same reload
            // label upstream shows. The LATCH, not this label, gates input.
            *app.working_message
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(start_text.to_string());
            app.reload.begin();
            if let Some(event_tx) = event_tx {
                std::thread::spawn(move || {
                    let outcome =
                        catch_contained(|| discover_reload_inputs(cwd, global_dir, resource_paths))
                            .unwrap_or_else(|_| ReloadOutcome::failed("reload discovery panicked"));
                    let _ = event_tx.send(WorkerEvent::Reloaded(outcome));
                });
            } else {
                let outcome = discover_reload_inputs(cwd, global_dir, resource_paths);
                apply_reload_outcome(app, entries, worker, outcome);
            }
        }
        crate::slash::SlashAction::Debug => {
            // `/debug [enable|disable|last]` (v1): the worker owns the
            // session-scoped mode latch and renders the last run's timing
            // block from `AgentSession::last_run_diagnostics()`; every reply
            // (mode state, the timing block, an unknown-option error from the
            // worker) arrives as a Status/Error notice. Parsing stays pure in
            // [`crate::slash::debug_command_argument`].
            //
            // Bare `/debug` ALSO writes the render-frame dump (upstream
            // `handleDebugCommand`): terminal size, painted layout, every
            // rendered line with its visible width, and the agent messages as
            // JSONL, to `<agentDir>/pir-debug.log`.
            match crate::slash::debug_command_argument(args) {
                Ok(crate::slash::DebugArgument::Status) => {
                    worker.debug_info(crate::slash::DebugArgument::Status);
                    write_debug_dump(app, entries);
                }
                Ok(request) => worker.debug_info(request),
                Err(message) => entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: message,
                }),
            }
        }
        crate::slash::SlashAction::Share => {
            // `/share`: upload the session branch to the `sessionShareDestination`
            // destination (upstream `shareSession`, `cea257439`); the outcome
            // arrives as a worker Status/Error line. `auto` is undecided until
            // the worker resolves the Radius credential, so its notice stays
            // generic (upstream's loader text appears only after that check).
            let destination = {
                let cwd = std::env::current_dir().unwrap_or_default();
                let global_dir = super::global_agent_dir();
                let trusted = pir_core::config::trust::resolve_cwd_trust(&cwd, &global_dir);
                pir_core::config::settings::SettingsManager::load(
                    &global_dir,
                    &cwd.join(".pi"),
                    &cwd,
                    trusted,
                )
                .session_share_destination()
            };
            let notice = match destination {
                pir_core::config::settings::SessionShareDestination::Gist => {
                    "Creating a secret gist…"
                }
                pir_core::config::settings::SessionShareDestination::Radius => {
                    "Uploading the session to Radius…"
                }
                pir_core::config::settings::SessionShareDestination::Auto => "Sharing the session…",
            };
            worker.share();
            entries.push(ChatEntry::Notice {
                kind: crate::app::NoticeKind::Status,
                text: notice.to_string(),
            });
        }
        crate::slash::SlashAction::Import => {
            // `/import <path.jsonl>`: replace the current session with the
            // file's session (upstream `handleImportCommand`). The path goes
            // through the shared `getPathCommandArgument` unquoting (same as
            // `/export`), so a quoted path loses its quotes.
            match path_command_argument(command, "import") {
                Some(path) => {
                    // Validate before asking to replace the live session: a
                    // typo used to show the destructive confirm modal first
                    // and only fail after the user accepted (A71-F01/A54-F01).
                    if !std::path::Path::new(&path).is_file() {
                        entries.push(ChatEntry::Notice {
                            kind: crate::app::NoticeKind::Error,
                            text: format!(
                                "Failed to import session: file not found or not a file: {path}"
                            ),
                        });
                        return SlashCommandOutcome::Handled;
                    }
                    // Upstream confirms before replacing
                    // (`showExtensionConfirm("Import session", ...)`); No/Esc
                    // cancels.
                    let dialog = ConfirmDialog::new(
                        "Import session".to_string(),
                        format!("Replace current session with {path}?"),
                    );
                    app.overlay
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .confirm = Some((dialog, PendingConfirm::ImportSession { path }));
                }
                None => entries.push(ChatEntry::Notice {
                    kind: crate::app::NoticeKind::Warning,
                    text: "Usage: /import <path.jsonl>".to_string(),
                }),
            }
        }
        crate::slash::SlashAction::Bug => {
            // `/bug [description]`: upstream `reportBug` collects consent
            // (include the transcript?), then uploads the bundle to the
            // Radius endpoint with a local export fallback. pir opens the
            // consent select and dispatches the upload to the worker; the
            // local markdown bundle stays as the offline / failure path.
            let hint = crate::slash::bug_hint(args);
            let id = app
                .internal_next_id
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            app.internal_replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id, InternalReply::BugReport { hint });
            let options = vec![
                crate::dialogs::DialogOption {
                    value: serde_json::Value::String("yes".to_string()),
                    label: "Yes, include the transcript".to_string(),
                    description: Some(
                        "The transcript contains your messages, model output, tool calls and results."
                            .to_string(),
                    ),
                },
                crate::dialogs::DialogOption {
                    value: serde_json::Value::String("no".to_string()),
                    label: "No".to_string(),
                    description: Some(
                        "Only diagnostics (version, model, provider config without keys, errors)."
                            .to_string(),
                    ),
                },
            ];
            app.open_dialog(DialogOverlay::internal(
                id,
                crate::dialogs::DialogBody::Select {
                    title: "Include the session transcript?".to_string(),
                    options,
                    default: Some(0),
                },
            ));
        }
    }
    SlashCommandOutcome::Handled
}

/// Drop the per-session footer fields (token/cost totals, context usage,
/// session display name, cache-hit rate, routed model). Split out of
/// [`reset_session_view_state`] so the rebind contract is testable without a
/// terminal-bound [`App`] (an integration test cannot construct one).
pub fn clear_session_view_fields(
    usage_totals: &mut UsageTotals,
    context_percent: &mut Option<f64>,
    session_name: &mut Option<String>,
    cache_hit_rate: &mut Option<f64>,
    last_routed: &mut Option<(String, Option<String>)>,
) {
    *usage_totals = UsageTotals::default();
    *context_percent = None;
    *session_name = None;
    *cache_hit_rate = None;
    *last_routed = None;
}
