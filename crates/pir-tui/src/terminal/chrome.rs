use super::*;

/// [`combo_text`] for a live `app.*` action id, falling back to `fallback`
/// when the id is unbound (PIR-TUI-031).
///
/// The `/hotkeys` table used to spell these chords literally, which taught
/// `alt+enter` (a newline in the editor) as "queue follow-up" and
/// `shift+ctrl+p` as cycle-backward on Windows, where the live defaults are
/// `ctrl+q` and `alt+p`. Resolving through the same registry the key handler
/// routes makes the printed help and the working keys one source.
pub(crate) fn app_chord_text(app: &App, id: &str, fallback: &str) -> String {
    app.keybindings
        .keys_for_app_id(id)
        .and_then(|combos| combos.first().map(combo_text))
        .unwrap_or_else(|| fallback.to_owned())
}

/// The first bound chord for a [`TuiAction`], formatted like the table's
/// neighbouring rows; `fallback` when the action is unbound.
///
/// Two namespaces have to be tried: a `tui.*` action resolves through
/// `upstream_id`, an `app.*` one through `app_upstream_id`, and the two
/// actions with neither (the pir-only transcript chords) fall back to their
/// default spelling — which is exactly what the handler would match.
pub(crate) fn action_chord_text(app: &App, action: TuiAction, fallback: &str) -> String {
    let combos = action
        .upstream_id()
        .and_then(|id| app.keybindings.keys_for_id(id))
        .or_else(|| {
            action
                .app_upstream_id()
                .and_then(|id| app.keybindings.keys_for_app_id(id))
        });
    combos
        .and_then(|combos| combos.first().map(combo_text))
        .unwrap_or_else(|| fallback.to_owned())
}

/// The `/hotkeys` row for model cycling: forward and backward resolved
/// separately, joined the way the table shows them (`ctrl+p / alt+p`).
pub(crate) fn model_cycle_chord_text(app: &App) -> String {
    let forward = app_chord_text(app, "app.model.cycleForward", "ctrl+p");
    let backward = app_chord_text(app, "app.model.cycleBackward", "alt+p");
    if forward == backward {
        forward
    } else {
        format!("{forward} / {backward}")
    }
}

impl Component for HeaderLine {
    fn render(&self, width: usize) -> Vec<String> {
        vec![ansi::pad_to_width(
            &crate::app::header_line_styled(self.0),
            width,
        )]
    }
}

/// The built-in startup header as FRAME ROWS: one padded row per header line
/// for `width`, with the expanded key list (`HeaderLineKind::ExpandedKeys`)
/// split into one row per hint.
///
/// Upstream's `expandableInstructions` joins the hints with `\n` and the
/// renderer splits them into lines, so the expanded header is the logo row,
/// the compact row, a blank, then one row PER chord (interactive-mode.ts
/// :1026-1048). [`crate::app::LiveHeaderLine`] paints exactly one row, so the
/// expanded list cannot ride it: its styled text is a single `\n`-joined
/// string whose embedded newlines would land inside one frame row (the frame
/// is row-oriented — `Rows::push` is one row per call — so such a row is
/// truncated by the width clamp and the list never becomes visible). This
/// builder is therefore the ONE place the built-in header becomes rows, shared
/// by [`ExtensionHeaderSlot`]'s render and the regression test.
///
/// Collapsed rows are byte-identical to the pre-PIR-TUI-030 frames: each line
/// is still `ansi::pad_to_width(header_line_styled_for(kind, kb), width)`,
/// exactly what [`crate::app::LiveHeaderLine`]'s memo stores.
///
/// `#[doc(hidden)] pub`: asserted directly by
/// `tests/suites/tui_surface_units.rs` (collapsed bytes, expanded rows, and
/// the collapse-back round trip through a live cell).
#[doc(hidden)]
pub fn builtin_header_rows(expanded: bool, kb: &Keybindings, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for kind in crate::app::startup_header_kinds(expanded) {
        let styled = crate::app::header_line_styled_for(kind, kb);
        if kind == crate::app::HeaderLineKind::ExpandedKeys {
            // One row per hint (upstream `expandedInstructions().join("\n")`
            // split by the renderer). Each hint row is padded like any other
            // header row so the frame stays rectangular.
            for hint in styled.split('\n') {
                rows.push(ansi::pad_to_width(hint, width));
            }
        } else {
            rows.push(ansi::pad_to_width(&styled, width));
        }
    }
    rows
}

impl ExtensionHeaderSlot {
    /// Paint the built-in header, rebuilding the cached rows when the live
    /// `tools_expanded` value (or the width / palette) moved (PIR-TUI-030).
    ///
    /// A rebuild re-derives and re-styles the whole header — 19 chord hints in
    /// the expanded shape — so it is gated on an actual input change: a steady
    /// frame costs one atomic load, three compares and a row copy.
    fn render_builtin(&self, width: usize, out: &mut Rows<'_>) {
        if !self.show_builtin {
            return;
        }
        let expanded = self.expanded.load(Ordering::Relaxed);
        let theme_generation = crate::theme::Theme::generation();
        let keybindings = self
            .keybindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (keymap_revision, kb) = &*keybindings;
        let key = (expanded, width, theme_generation, *keymap_revision);
        let mut built_for = self
            .built_for
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *built_for != Some(key) {
            let rows = builtin_header_rows(expanded, kb, width);
            *self
                .builtin
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = rows;
            *built_for = Some(key);
        }
        let builtin = self
            .builtin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for row in builtin.iter() {
            out.push(row);
        }
    }
}

impl Component for ExtensionHeaderSlot {
    /// The trait's owned-line form: the same rows, built through
    /// [`Component::render_into`] in a fresh pool. The frame renderer drives
    /// the canvas path; this bridge keeps `render` correct for any caller that
    /// asks for lines (tests, alternate drivers).
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        {
            let mut rows = Rows::new(&mut lines);
            self.render_into(width, &mut rows);
            rows.trim();
        }
        lines
    }

    /// Direct-write path: a registered custom header's cached lines are padded
    /// IN PLACE in the frame's recycled row buffers (the old `pad_to_width`
    /// built one throwaway `String` per line per frame only for the canvas to
    /// copy it), and each built-in header row is copied from the slot's own
    /// cache ([`builtin_header_rows`]). Row for row byte-identical to
    /// [`Component::render`].
    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        let custom = self
            .custom
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(widget) = custom.as_ref() {
            // A registered custom header REPLACES the built-in header (like
            // upstream's container-child swap); before the first successful
            // render the area is empty for one frame. The cached lines are
            // borrowed (no snapshot clone) and pushed into the canvas rows.
            for line in &widget.lines {
                push_padded_row(out, line, width);
            }
            return;
        }
        // The built-in header's rows follow the live `tools_expanded` cell
        // (PIR-TUI-030): ctrl+o expands the startup key list one row per
        // hint, exactly like upstream, and the collapsed default is
        // byte-identical to the pre-change bytes.
        self.render_builtin(width, out);
    }

    /// The header is small, but re-rendering it and byte-hashing the rows on
    /// every frame was pure waste. Its live inputs that are not already part
    /// of the frame-cache geometry key are `expanded`, the custom slot's
    /// presence and its lines (`FactoryWidget::revision` bumps on every lines
    /// install/clear), and the KEYMAP revision: the built-in header prints the
    /// live chord hints, and `/reload` swaps the keybinding registry without
    /// touching any of the other inputs — omitting it left stale key hints on
    /// screen. Theme and width are geometry-key inputs.
    fn content_revision(&self) -> Option<u64> {
        let expanded = self.expanded.load(Ordering::Relaxed);
        let revision = self
            .custom
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or(0, |widget| widget.revision);
        let keymap_revision = self
            .keybindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
        Some(crate::core::mix_content_revision(
            u64::from(expanded),
            crate::core::mix_content_revision(revision, keymap_revision),
        ))
    }
}

/// The built-in header rows of a LIVE header slot: the exact frame rows the
/// slot paints for a given `tools_expanded` value.
///
/// `#[doc(hidden)] pub`: the regression seam for
/// `tests/suites/tui_surface_units.rs`. It builds the real
/// [`ExtensionHeaderSlot`] around a fresh cell (the same construction the TUI
/// start path uses, minus the factory slot) and renders it at `width`, so a
/// change to the slot's live-value plumbing cannot pass the builder-level test
/// alone: ctrl+o's effect is asserted on the slot's own output.
#[doc(hidden)]
pub fn live_builtin_header_rows(
    expanded: Arc<AtomicBool>,
    kb: &Keybindings,
    width: usize,
) -> Vec<String> {
    let slot = ExtensionHeaderSlot {
        builtin: Mutex::new(Vec::new()),
        show_builtin: true,
        expanded,
        built_for: Mutex::new(None),
        keybindings: Arc::new(std::sync::RwLock::new((0, kb.clone()))),
        custom: Arc::new(Mutex::new(None)),
    };
    slot.render(width)
}

impl DockComponent {
    /// How many rows the dock paints BELOW the editor/overlay slot.
    ///
    /// The inline overlay (a selector, a dialog, the tool-output pager)
    /// replaces the editor slot, so a page-height overlay must size itself to
    /// what is left: terminal rows minus the rows above the slot, the slot's
    /// own reserved rows, and everything the dock paints below it. Mirrors
    /// `App::dock_rows_below_overlay`, but reads the dock's own fields (the
    /// `App` copy exists for the dialog admission arithmetic).
    fn rows_below_overlay(&self, width: usize) -> usize {
        let static_rows = |widgets: &Mutex<Vec<(String, String)>>| -> usize {
            widgets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|(_, text)| text.lines().count())
                .sum()
        };
        let below = static_rows(&self.widgets_below);
        let factory_widgets = self
            .factory_widgets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|widget| widget.lines.len())
            .sum::<usize>();
        let factory_footer = self
            .factory_footer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|footer| footer.lines.len())
            .unwrap_or(0);
        let footer = if factory_footer > 0 {
            factory_footer
        } else {
            self.footer.render(width).len()
        };
        let pending = {
            let steering = self
                .pending_steering
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let follow_up = self
                .pending_follow_up
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if steering.is_empty() && follow_up.is_empty() {
                0
            } else {
                1 + steering.len() + follow_up.len() + 1
            }
        };
        below + factory_widgets + footer + pending
    }

    /// How many rows the dock needs BESIDES the dialog / overlay slot.
    ///
    /// Unlike [`Self::rows_below_overlay`], this is the budget a *dialog* must
    /// fit into: the dialog paints at the top of the dock but the editor slot
    /// still renders below it (the dialog replaces only the transcript's
    /// lower rows, not the editor). So every row the dock paints after the
    /// dialog counts: pending messages, both widget bands, below-editor
    /// factory widgets, the footer, and the autocomplete popup. Missing one of
    /// these made a windowed select overrun the frame by exactly that many
    /// rows, and the frame clamps from the top — the dialog lost its own top
    /// border and title, the rows that name what is being asked.
    fn rows_around_dialog(&self, width: usize) -> usize {
        let static_rows = |widgets: &Mutex<Vec<(String, String)>>| -> usize {
            widgets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|(_, text)| text.lines().count())
                .sum()
        };
        let above = static_rows(&self.widgets_above);
        let below = static_rows(&self.widgets_below);
        let factory_widgets = self
            .factory_widgets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|widget| widget.lines.len())
            .sum::<usize>();
        let factory_footer = self
            .factory_footer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|footer| footer.lines.len())
            .unwrap_or(0);
        let footer = if factory_footer > 0 {
            factory_footer
        } else {
            self.footer.render(width).len()
        };
        let pending = {
            let steering = self
                .pending_steering
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let follow_up = self
                .pending_follow_up
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if steering.is_empty() && follow_up.is_empty() {
                0
            } else {
                1 + steering.len() + follow_up.len() + 1
            }
        };
        let popup = self
            .autocomplete
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|popup| popup.render_lines(width).len())
            .unwrap_or(0);
        above + below + factory_widgets + footer + pending + popup
    }
}

impl Component for DockComponent {
    /// Canvas-direct render (S1①): every dock row is written into the frame's
    /// recycled row buffers ([`Rows`]) and padded IN PLACE. The old `render`
    /// path allocated, per frame, the dock's line `Vec` plus one padded
    /// `String` per line (`ansi::pad_to_width` for the dialog, widget, popup
    /// and footer lines), and the frame renderer (`core::frame_lines`) then
    /// copied each of those `String`s into a canvas row and dropped the
    /// original — the whole per-line allocation was a throwaway. Rows stay
    /// byte-identical (same order, same padding); `render` below bridges
    /// through this method for the trait's owned-line form.
    fn render_into(&self, width: usize, out: &mut Rows<'_>) {
        // Dock-relative indices (`dock_height`, the cursor cell) are frame
        // indices offset by the row the dock starts on.
        let dock_start = out.len();
        let mut dialog_open = false;
        if let Some(dialog) = self
            .dialog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            dialog_open = true;
            // The dialog paints at the top of the dock and the editor slot
            // still renders BELOW it, so its budget is what the terminal has
            // left after the editor, every other dock row (pending messages,
            // widgets, footer, popup) and one breathing row. A long select
            // list windows itself to fit instead of pushing its own
            // border/hint off the top of a short screen.
            let rows = self
                .terminal_rows
                .load(std::sync::atomic::Ordering::Relaxed);
            let dialog_budget = super::dialog_row_budget(rows, self.rows_around_dialog(width));
            dialog.set_visible_rows(dialog_budget);
            for line in dialog.render(width) {
                push_padded_row(out, &line, width);
            }
        }
        for (_, text) in self
            .widgets_above
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            push_widget_rows(out, text, width);
        }
        // Factory-backed extension widgets (`ctx.ui.setWidget(key, factory)`,
        // e.g. rpiv-todo's overlay): cached lines from the last refresh,
        // padded to the frame width like the static widgets above. The
        // registry is iterated under its guard with the cached lines BORROWED:
        // the old `factory_widget_lines` snapshot cloned the key and every
        // line (one `String` per line per frame) only for `pad_to_width` to
        // copy them again — the padding below is now the only per-line copy.
        {
            let factory_widgets = self
                .factory_widgets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for widget in factory_widgets
                .iter()
                .filter(|widget| widget.placement == "above_transcript")
            {
                for line in &widget.lines {
                    push_padded_row(out, line, width);
                }
            }
        }
        let steering = self
            .pending_steering
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let follow_up = self
            .pending_follow_up
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dequeue_hint = self
            .dequeue_hint
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for line in render_pending_messages(&steering, &follow_up, &dequeue_hint, width) {
            out.push(&line);
        }
        drop(dequeue_hint);
        drop(steering);
        drop(follow_up);
        for (_, text) in self
            .widgets_below
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            push_widget_rows(out, text, width);
        }
        {
            let factory_widgets = self
                .factory_widgets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for widget in factory_widgets
                .iter()
                .filter(|widget| widget.placement == "below_transcript")
            {
                for line in &widget.lines {
                    push_padded_row(out, line, width);
                }
            }
        }
        // P2-7: size the editor's visible window to the dock budget (two
        // borders plus the content rows) so the cursor can never scroll past a
        // row the dock actually renders. The content budget scales with the
        // live terminal height (`editor_rows_for`) instead of the old fixed
        // three rows, so a 40+ row terminal gets a usable compose window.
        let editor_rows = super::editor_rows_for(
            self.terminal_rows
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        // DEFECT-1: an open selector overlay renders in the editor slot
        // instead of the editor (upstream `showSelector` swaps the selector
        // into `editorContainer`, interactive-mode.ts:4903-4905). The dialog
        // keeps priority over the overlay, matching the key routing order in
        // `handle_key` (step 0 dialog → step 1 overlay).
        let overlay_lines = if dialog_open {
            None
        } else {
            let overlay = self
                .overlay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The tool-output pager needs the dock's actual row budget —
            // `render_active_overlay` has no height argument, so the budget is
            // stored on the pager just before it paints. Everything the dock
            // paints below the overlay slot is reserved (footer, pending
            // messages, widgets, autocomplete), plus one slack row.
            if let Some(pager) = overlay.tool_output.as_ref() {
                // The pager is a page-sized reader: it takes what the terminal
                // has left after the rows the dock paints BELOW the slot
                // (footer, pending messages, widgets). The frame clamps any
                // transcript rows above it, exactly like the dialog's own
                // budget; subtracting `above` (the whole transcript) would
                // shrink the body to the editor slot's spare rows.
                let rows = self
                    .terminal_rows
                    .load(std::sync::atomic::Ordering::Relaxed);
                let budget = rows.saturating_sub(self.rows_below_overlay(width) + 1);
                pager.set_height(budget.max(4));
            }
            // The settings modal replaces the editor slot and has a FIXED
            // chrome (border, title, description, hint, help) plus a ten-row
            // list; without the dock's height it overflowed a short terminal
            // and the frame's top clamp pushed the title and the selected row
            // off screen. Same budget arithmetic as the pager/dialog: what is
            // left after the rows painted below the slot, minus one slack.
            if let Some(menu) = overlay.settings.as_ref() {
                let rows = self
                    .terminal_rows
                    .load(std::sync::atomic::Ordering::Relaxed);
                if rows > 0 {
                    let budget = rows.saturating_sub(self.rows_below_overlay(width) + 1);
                    menu.set_visible_rows(budget.max(1));
                }
            }
            render_active_overlay(&overlay, width)
        };
        let editor_replaced = overlay_lines.is_some();
        match overlay_lines {
            Some(overlay_lines) => {
                *self
                    .cursor_cell
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                // W11-C: publish the overlay's screen rows for the main-screen
                // click router (a click selects the row it lands on).
                if let Some(layout) = self.mouse_layout.as_ref() {
                    let mut layout = layout
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    layout.overlay_row = Some(out.len());
                    layout.overlay_height = overlay_lines.len();
                    layout.editor_height = 0;
                }
                for line in &overlay_lines {
                    out.push(line);
                }
            }
            None => {
                // `editor_start` is dock-relative (the cursor cell below is
                // published in dock coordinates); `editor_row` is the frame
                // index of the editor's first row — the row the status splice
                // rewrites through the canvas. The editor writes its top
                // border unconditionally (`render_with_cursor_into` pushes it
                // before anything else), so `editor_row` is in-bounds in `out`
                // once the call returns. The old `render_with_cursor_rows`
                // bridge built a throwaway `Vec<String>` plus one `String` per
                // row here, every frame.
                // BASHMODE: the composer border is the mode indicator. It
                // uses the theme's bashMode color while active and returns to
                // the live thinking-level color on exit; `set_border_color`
                // ignores no-op writes, so this per-frame call is cheap.
                let border_color = if self.editor.is_bash_mode() {
                    with_theme(|theme| theme.bash_border())
                } else {
                    let level = self
                        .thinking_level
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    with_theme(|theme| theme.thinking_border(&level))
                };
                self.editor.set_border_color(border_color);
                let editor_start = out.len() - dock_start;
                let editor_row = out.len();
                let (cursor_row, cursor_col) =
                    self.editor.render_with_cursor_into(width, editor_rows, out);
                // W11-C: publish the editor block's screen rows for the
                // main-screen click router (click-to-position-cursor).
                if let Some(layout) = self.mouse_layout.as_ref() {
                    let mut layout = layout
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    layout.editor_row = editor_row;
                    layout.editor_height = out.len() - editor_row;
                    layout.overlay_row = None;
                    layout.overlay_height = 0;
                }
                *self
                    .cursor_cell
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((editor_start + cursor_row, cursor_col));
                // DEFECT-2: upstream embeds the active status indicator into
                // the editor's TOP border (`CustomEditor.renderTopBorder`,
                // custom-editor.ts:36-79; status labels from
                // status-indicator.ts:38-48, shown via
                // interactive-mode.ts:2346-2358). editor.rs owns the border
                // renderer (off-limits), so the dock splices the status into
                // the top-border row the editor wrote into the canvas,
                // reproducing upstream's renderTopBorder shapes.
                // Transport-retry countdown (upstream `RetryStatusIndicator`
                // via `CountdownTimer`): while a retry wait runs its message
                // REPLACES the working indicator's (the retry happens under
                // the run), even when no working message is set (e.g. a
                // summarization retry between indicator swaps).
                let working = match retry_countdown_message(
                    self.retry_countdown
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_ref(),
                    Instant::now(),
                ) {
                    Some(message) => Some(message),
                    None => self
                        .working
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone(),
                };
                // `ctx.ui.setWorkingVisible(false)` hides ONLY the painted
                // row; the run state (working-message slot) is untouched.
                let working_visible = *self
                    .working_visible
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // `ctx.ui.setWorkingIndicator(options?)`: `frames: []` hides
                // the indicator entirely; custom frames render verbatim (the
                // extension owns their colors).
                let indicator = self
                    .working_indicator
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let indicator_hidden = indicator.as_ref().is_some_and(|options| {
                    options
                        .frames
                        .as_ref()
                        .is_some_and(|frames| frames.is_empty())
                });
                // Background tool calls (`TOOL-BACKGROUND-SCOPE.md` §4) run
                // OUTSIDE the turn — they outlive it — so their running count
                // rides the SAME status line as the working indicator: appended
                // to the working message while a run is active, and shown on
                // its own while the session is otherwise idle. Same row, same
                // shapes: no frame-layout change.
                let background_running = self
                    .background_running
                    .load(std::sync::atomic::Ordering::Relaxed);
                let status_message = background_status_message(working, background_running);
                if let Some(message) = status_message {
                    if working_visible && !indicator_hidden {
                        let top = out.line_at(editor_row);
                        let frame = *self
                            .spinner
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let spinner = working_frame_text(indicator.as_ref(), frame);
                        *top = embed_status_in_border(
                            top,
                            width,
                            &spinner,
                            &render_working_indicator_with(&spinner, &message),
                        );
                    }
                } else if self.editor.is_bash_mode() {
                    // BASHMODE: idle bash composer — the top border carries
                    // the mode label (and the `!` prefix doubles as the
                    // status bullet), so the shell state is visible even on a
                    // blank command line.
                    let top = out.line_at(editor_row);
                    *top = embed_status_in_border(top, width, "!", BASH_STATUS_LABEL);
                }
            }
        }
        // The autocomplete popup belongs to the editor component upstream;
        // with a selector swapped into the editor slot the editor (and its
        // popup) is off screen, so a stale popup must not render below it.
        //
        // `autocomplete_popup_frame` borrows the popup through its slot for
        // the two read-only calls and drops the guard before this method
        // touches the mouse layout, keeping the established lock order (the
        // mouse router takes the layout lock, then the autocomplete slot).
        let popup_rows = autocomplete_popup_frame(&self.autocomplete, editor_replaced, width);
        if let Some((item_rows, lines)) = popup_rows {
            // W11-C main-screen mouse: publish the popup's ITEM rows (the
            // trailing scroll counter is not clickable) so a click selects
            // an autocomplete entry (upstream `Editor.handleMouse`'s
            // autocomplete branch, editor.ts:633-651).
            if let Some(layout) = self.mouse_layout.as_ref() {
                let mut layout = layout
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                layout.autocomplete_row = (item_rows > 0).then_some(out.len());
                layout.autocomplete_height = item_rows;
            }
            for line in &lines {
                push_padded_row(out, line, width);
            }
        } else if let Some(layout) = self.mouse_layout.as_ref() {
            let mut layout = layout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            layout.autocomplete_row = None;
            layout.autocomplete_height = 0;
        }
        // `ctx.ui.setFooter(factory)` (upstream types.ts:195-204): the custom
        // component's rendered lines REPLACE the built-in footer (upstream
        // clears the footer container and adds the custom child);
        // `setFooter(undefined)` restores it. Before the first successful
        // render the slot is registered with no lines yet — the footer area
        // stays empty for that frame rather than briefly flashing the
        // built-in footer over the extension's.
        // The cached lines are padded straight under the slot's guard: the old
        // `footer.lines.clone()` snapshotted the whole `Vec<String>` (one
        // `String` clone per footer line, per frame) only for `pad_to_width`
        // to copy each line a second time. The guard is released before the
        // built-in footer renders (unchanged lock order: `Footer::render`
        // takes the footer's own state lock).
        let mut custom_footer_painted = false;
        {
            let custom_footer = self
                .factory_footer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(footer) = custom_footer.as_ref() {
                for line in &footer.lines {
                    push_padded_row(out, line, width);
                }
                custom_footer_painted = true;
            }
        }
        if !custom_footer_painted {
            // Canvas-direct: the footer writes its rows straight into the
            // frame's recycled buffers (no per-frame line `Vec`, no copy per
            // row on the way to the canvas).
            self.footer.render_into(width, out);
        }
        // Windowed-scroll support: publish the dock height so the renderer
        // can keep the dock on screen while the transcript scrolls.
        self.dock_height
            .store(out.len() - dock_start, std::sync::atomic::Ordering::Relaxed);
    }

    /// The trait's owned-line form: the same rows, built through
    /// [`DockComponent::render_into`] in a fresh pool. The frame renderer
    /// drives the canvas path; this bridge keeps `render` correct for any
    /// caller that asks for lines (tests, alternate drivers).
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        {
            let mut rows = Rows::new(&mut lines);
            self.render_into(width, &mut rows);
            rows.trim();
        }
        lines
    }
}

/// The dock's popup rows for one frame: `(item_rows, rendered_lines)`, or
/// `None` when the editor slot is replaced by a selector overlay.
///
/// Borrows the popup through its slot instead of cloning it: the suggestions
/// list (every item's label/description/value) is deep, and the render path
/// only needs `&AutocompletePopup`. The guard is released when this returns,
/// so the caller can take the mouse-layout lock afterwards without inverting
/// the event loop's lock order.
///
/// Public under `#[doc(hidden)]` so `tests/terminal_overlay_frame.rs` can
/// assert the frame shape; not part of the supported surface.
#[doc(hidden)]
pub fn autocomplete_popup_frame(
    slot: &Mutex<Option<AutocompletePopup>>,
    editor_replaced: bool,
    width: usize,
) -> Option<(usize, Vec<String>)> {
    if editor_replaced {
        return None;
    }
    let popup = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    popup
        .as_ref()
        .map(|popup| (popup.visible_item_rows(), popup.render_lines(width)))
}

/// Append one canvas row holding `line` padded to `width`: [`Rows::push`]
/// writes the line into a pooled row and the padding is applied in place —
/// byte-identical to `ansi::pad_to_width(line, width)`, without its per-line
/// `String` (which the frame path copied into the canvas and dropped).
pub(crate) fn push_padded_row(out: &mut Rows<'_>, line: &str, width: usize) {
    out.push(line);
    pad_row_in_place(out.line_mut(), width);
}

/// Paint one static extension widget's text: one dock row per line.
///
/// `ctx.ui.setWidget(key, content)` normalizes array content to a `\n`-joined
/// string (`src/extensions/api/js/prelude.js.txt`) and the dock paints each
/// line as its own row. A single frame row carrying the embedded `\n` made
/// the terminal advance an extra line per newline: the widget's second line
/// was dropped and every dock row below it shifted (PIR-TUI-035), the same
/// one-row drift the clamp guard in `core.rs` prevents for wrapped rows.
pub fn push_widget_rows(out: &mut Rows<'_>, text: &str, width: usize) {
    for line in text.split('\n') {
        push_padded_row(out, line, width);
    }
}

/// [`ansi::pad_to_width`] in place on an owned row buffer (core.rs
/// `paint_row` without the background painter): same bytes, pooled buffer.
fn pad_row_in_place(row: &mut String, width: usize) {
    let pad = width.saturating_sub(ansi::visible_width(row.as_str()));
    row.reserve(pad);
    for _ in 0..pad {
        row.push(' ');
    }
}

/// Composite the visible floating custom overlay (if any) over the painted
/// frame (upstream `compositeOverlays`). Called from the frame decorator AFTER
/// the alt-screen layer so the overlay is on top; the cached component lines
/// are used (the tick refreshes them), never a render on the frame path.
pub fn composite_floating_overlay(overlay: &Overlay, lines: &mut [String]) {
    let visible = overlay.external.visible().cloned();
    let Some(external) = visible else {
        return;
    };
    if external.is_hidden() || !external.is_floating() {
        return;
    }
    let Some(bounds) = external.bounds() else {
        return;
    };
    if bounds.row >= lines.len() {
        return;
    }
    let overlay_lines = external.lines();
    crate::overlay_position::composite_lines(lines, &overlay_lines, bounds);
}

/// The ACTIVE selector overlay for the dock's editor slot: the externally
/// supplied component first (it is a modal raised above the pickers), then
/// model → thinking → tree → scoped-models — the same order the overlay
/// arrow-key routing applies in (`handle_overlay_key`). `None` while no
/// overlay is open.
#[doc(hidden)]
pub fn render_active_overlay(overlay: &Overlay, width: usize) -> Option<Vec<String>> {
    if let Some(external) = overlay.external.visible() {
        // Cached lines only: the frame path must not run a component render
        // (it may be a QuickJS round trip). The tick refreshes the cache.
        // A hidden overlay (`OverlayHandle.setHidden`) paints nothing and
        // lets the editor slot show the built-in editor instead. A floating
        // overlay (`{ overlay: true }`) is composited over the frame by the
        // decorator, so the editor slot keeps the editor.
        if !external.is_hidden() && !external.is_floating() {
            return Some(external.lines());
        }
    }
    if let Some(selector) = &overlay.model {
        Some(selector.render(width))
    } else if let Some(selector) = &overlay.thinking {
        Some(selector.render(width))
    } else if let Some(editor) = &overlay.tree_label {
        // The label editor replaces the tree list (upstream `LabelInput`
        // swaps in above the tree).
        Some(editor.render(width))
    } else if let Some(pager) = &overlay.tool_output {
        // The pager's height budget is derived by the dock (the same
        // `dock_rows_below_overlay` arithmetic the dialogs use); its `None`
        // path is only for the tests that render at a plain width.
        Some(pager.render(width, None))
    } else if let Some(selector) = &overlay.tree {
        Some(selector.render(width))
    } else if let Some(selector) = &overlay.settings {
        Some(selector.render(width))
    } else if let Some(selector) = &overlay.fork {
        Some(selector.render(width))
    } else if let Some(selector) = &overlay.sessions {
        Some(selector.render(width))
    } else if let Some(selector) = &overlay.trust {
        Some(selector.render(width))
    } else if let Some(selector) = &overlay.auth_type {
        Some(selector.render(width))
    } else if let Some(selector) = &overlay.auth {
        Some(selector.render(width))
    } else if let Some(dialog) = &overlay.confirm {
        // The confirm body renders through the editor slot too.
        Some(dialog.0.render(width))
    } else {
        overlay
            .scoped_models
            .as_ref()
            .map(|selector| selector.render(width))
    }
}

/// Split a painted editor border line `{paint}{raw}{FG_RESET}` (editor.rs
/// `border_paint`, editor.rs:628/655) back into its paint prefix (the stored
/// border color sequence) and the raw, unstyled border text. The prefix is a
/// borrow of `line` and the trailing `FG_RESET` is sliced off before the
/// strip: the old version materialized a throwaway `String` for the raw tail
/// (then truncated it) and another for the prefix, on every frame that
/// embeds the working indicator.
fn split_painted_border(line: &str) -> (&str, String) {
    let bytes = line.as_bytes();
    let mut prefix_end = 0usize;
    if bytes.first() == Some(&0x1b) && bytes.get(1) == Some(&b'[') {
        for (index, byte) in bytes.iter().enumerate().skip(2) {
            if (0x40..=0x7e).contains(byte) {
                prefix_end = index + 1;
                break;
            }
        }
    }
    let prefix = &line[..prefix_end];
    let mut raw = &line[prefix_end..];
    if let Some(stripped) = raw.strip_suffix(ansi::FG_RESET) {
        raw = stripped;
    }
    (prefix, ansi::strip_ansi(raw))
}

/// The ` ↑ N more ` scroll label inside a rendered top border (editor.rs
/// `scroll_border`; upstream `editor.ts:511-514`), when the available width
/// kept it intact (editor.rs narrow-width fallbacks clip it). Borrows from
/// `raw` and is written straight into the assembled border line, dropping the
/// per-frame label `String` the old return type allocated.
fn border_overflow_label(raw: &str) -> Option<&str> {
    let arrow = raw.find('↑')?;
    let rest = &raw[arrow..];
    let more = rest.find(" more ")?;
    // The label is built as `" ↑ N more "` (editor.rs `scroll_border`), so the
    // byte before the arrow is always the label's leading space. Guard the
    // boundary anyway: a non-space predecessor would make `arrow - 1` slice
    // inside a multi-byte character.
    let start = if arrow >= 1 && raw.as_bytes()[arrow - 1] == b' ' {
        arrow - 1
    } else {
        arrow
    };
    Some(&raw[start..arrow + more + " more ".len()])
}

/// `paint` + `text` + `FG_RESET` appended to `out` — byte-identical to the
/// `format!("{paint}{text}{}", ansi::FG_RESET)` it replaces, without the
/// intermediate `String` per painted segment.
fn push_painted(out: &mut String, paint: &str, text: &str) {
    out.push_str(paint);
    out.push_str(text);
    out.push_str(ansi::FG_RESET);
}

/// `paint` + `count` copies of `fill` + `FG_RESET` — byte-identical to
/// `format!("{paint}{}{}", "─".repeat(count), ansi::FG_RESET)` minus the
/// throwaway repeat buffer.
fn push_painted_run(out: &mut String, paint: &str, fill: char, count: usize) {
    out.push_str(paint);
    for _ in 0..count {
        out.push(fill);
    }
    out.push_str(ansi::FG_RESET);
}

/// The narrow-width fallback (custom-editor.ts:71-78): border dashes with
/// just the spinner spliced in, assembled into one buffer instead of three
/// painted `String`s plus their `repeat` runs.
fn spinner_only_border(paint: &str, width: usize, spinner: &str) -> String {
    let status = ansi::truncate_to_width(spinner, width, "");
    let status_width = ansi::visible_width(&status);
    let prefix_width = 3.min(width.saturating_sub(status_width));
    let tail = width.saturating_sub(prefix_width + status_width);
    let mut out = String::with_capacity(paint.len() * 3 + status.len() + prefix_width + tail + 16);
    push_painted_run(&mut out, paint, '─', prefix_width);
    push_painted(&mut out, paint, &status);
    push_painted_run(&mut out, paint, '─', tail);
    out
}

/// Splice an active status indicator into the editor's rendered top border —
/// port of upstream `CustomEditor.renderTopBorder` (custom-editor.ts:36-79)
/// applied to the line editor.rs produced: `── ⠋ Working ───…`, or the
/// overflow-aware `── ⠋ Working ─ ↑ N more ─` / spinner-only fallbacks. The
/// whole line keeps the editor's border color (`borderColor(...)`,
/// custom-editor.ts:59-77; embedded indicator `colorFn`,
/// interactive-mode.ts:2346-2358).
///
/// DRIFT D20 (upstream `dbc7ff87c`, #10810): the compaction indicator takes
/// the same `colorFn` as the working indicator — pir paints every embedded
/// status (spinner and label) with the editor's border paint, so the
/// compaction row follows `editor.borderColor ?? thinking-border-color` and
/// never the old accent/muted pair. Public for the display-layer tests.
pub fn embed_status_in_border(editor_top: &str, width: usize, spinner: &str, body: &str) -> String {
    if width == 0 {
        return editor_top.to_string();
    }
    let (paint, raw) = split_painted_border(editor_top);
    // `renderInBorder` truncates the indicator to `max(1, width - 5)`
    // (custom-editor.ts:41); statusWidth === 0 keeps the plain border (:43).
    let mut status = ansi::truncate_to_width(body, width.saturating_sub(5).max(1), "");
    let mut status_width = ansi::visible_width(&status);
    if status_width == 0 {
        return editor_top.to_string();
    }
    // A top border with hidden lines above carries editor.rs's scroll label;
    // reuse it as upstream's overflowLabel (`hiddenLineCount > 0`,
    // custom-editor.ts:45). A clipped label only happens at the narrowest
    // widths, where `canFitOverflow` always fails — upstream then degrades
    // to the spinner (custom-editor.ts:51-54).
    let has_overflow = raw.chars().any(|ch| ch != '─');
    let label = if has_overflow {
        border_overflow_label(&raw)
    } else {
        None
    };
    if let Some(label) = label {
        let label_width = ansi::visible_width(label);
        let overflow_start = width.saturating_sub(label_width) / 2;
        // custom-editor.ts:46-49 (`canFitOverflow`).
        let fits = |status_width: usize| {
            label_width + 2 <= width && overflow_start >= 3 + status_width + 2
        };
        if !fits(status_width) {
            status = ansi::truncate_to_width(spinner, width, "");
            status_width = ansi::visible_width(&status);
        }
        if fits(status_width) {
            // Left block + centered overflow label (custom-editor.ts:56-64);
            // one buffer instead of the five painted/formatted `String`s the
            // closure form built per frame.
            let left_block = 3 + status_width + 1;
            let gap = overflow_start.saturating_sub(left_block);
            let tail = width.saturating_sub(overflow_start + label_width);
            let mut out = String::with_capacity(
                paint.len() * 3 + status.len() + label.len() + gap + tail + 16,
            );
            push_painted(&mut out, paint, "── ");
            push_painted(&mut out, paint, &status);
            out.push_str(paint);
            out.push(' ');
            for _ in 0..gap {
                out.push('─');
            }
            out.push_str(label);
            for _ in 0..tail {
                out.push('─');
            }
            out.push_str(ansi::FG_RESET);
            return out;
        }
    } else if has_overflow {
        status = ansi::truncate_to_width(spinner, width, "");
        status_width = ansi::visible_width(&status);
    }
    if width >= status_width + 5 {
        // Left-aligned status + dash run (custom-editor.ts:67-69), assembled
        // into one buffer.
        let dashes = width - status_width - 4;
        let mut out = String::with_capacity(paint.len() * 3 + status.len() + dashes + 16);
        push_painted(&mut out, paint, "── ");
        push_painted(&mut out, paint, &status);
        out.push_str(paint);
        out.push(' ');
        for _ in 0..dashes {
            out.push('─');
        }
        out.push_str(ansi::FG_RESET);
        return out;
    }
    spinner_only_border(paint, width, spinner)
}

// ---------------------------------------------------------------------------
// P0.3: the materialized transcript window (huge sessions)
// ---------------------------------------------------------------------------
//
// Opening a session used to build one block — and one per-frame row cache —
// per stored message, and the renderer then assembled the WHOLE undecorated
// frame every frame. On a 100 MB session that is ~700 MB resident and tens of
// seconds before the first paint (measured 2026-10-16 late; the foreman's
// `scripts/perf/tui_session_probe.py`). The transcript is now a WINDOW over
// the entry list:
//
// - only the window's entries are handed to `ChatContainer::set_entries`
//   (blocks outside it are never built; a slide drops their components and
//   with them every cached row);
// - while the view FOLLOWS the end, the window is the tail budget;
// - scrolling up materializes older entries ON DEMAND, one chunk per step
//   (`TRANSCRIPT_WINDOW_STEP_ENTRIES`), as the view approaches the
//   materialized top;
// - once the window is over `TRANSCRIPT_WINDOW_MAX_BYTES` and the view has
//   scrolled clear of the window's top by more than `visible margin`, the
//   rows above the margin are released — the LRU-side of the budget, mirroring
//   the per-block memo caps in `crates/pir-tui/src/messages.rs`. The release count is an
//   average-based estimate capped at one window step per frame, so a
//   mixed-height band can still lose more rows than the margin over
//   consecutive frames (see [`advance_window`]).
//
// Backward transcript search rides on the same window (see
// `altscreen_search::SearchWalk`): it probes older pages in a scratch render
// and, when one holds the query, materializes it — the found page either comes
// off disk (`TranscriptWindow::materialize_from_oldest`) or from the resident
// prefix the window had released (`materialize_from`) — and holds the band's
// top (`TranscriptWindow::set_hold_top`) while the reveal is on screen, so the
// tail/release rules cannot unmaterialize the match the user is looking at.
//
// Budgets are in *payload bytes* (text bodies, tool output, notices), the
// cheap proxy for the rows a block will cache: the renderer's row cost is
// proportional to the payload, and the byte sum costs one bounded pass over
// the window per dirty frame. The window is capped by entries as well
// (`TRANSCRIPT_WINDOW_MAX_ENTRIES`) so a session of many tiny messages cannot
// grow the block count without bound.

/// Payload bytes of a JSON value, without serializing it: strings dominate
/// tool arguments (`write` content, `edit` old/new text) and the window
/// budget must see them, but a per-frame `to_string` would allocate a copy of
/// every argument body on the render hot path.
pub(crate) fn json_payload_bytes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Null => 0,
        serde_json::Value::Bool(_) => 1,
        serde_json::Value::Number(_) => 8,
        serde_json::Value::String(text) => text.len() + 2,
        serde_json::Value::Array(items) => {
            2 + items
                .iter()
                .map(|item| json_payload_bytes(item) + 1)
                .sum::<usize>()
        }
        serde_json::Value::Object(map) => json_map_payload_bytes(map),
    }
}
