use super::*;

impl ScopedModelsSelector {
    /// `pairs`: the cached `(provider, id)` catalog; `enabled`: the
    /// session-only enabled set.
    pub fn new(pairs: &[(String, String)], enabled: crate::slash::EnabledModels) -> Self {
        Self::new_with_names(pairs, &std::collections::BTreeMap::new(), enabled)
    }

    /// [`Self::new`] with `provider/id` → display-name entries.
    pub fn new_with_names(
        pairs: &[(String, String)],
        names: &std::collections::BTreeMap<String, String>,
        enabled: crate::slash::EnabledModels,
    ) -> Self {
        Self {
            state: Mutex::new(ScopedModelsState {
                all_refs: pairs
                    .iter()
                    .map(|(provider, id)| format!("{provider}/{id}"))
                    .collect(),
                names: names.clone(),
                enabled,
                selected: 0,
                query: String::new(),
                refresh_status: None,
            }),
        }
    }

    /// Replace the model catalog in place (upstream `updateModels`,
    /// scoped-models-selector.ts:139-159): the highlighted row follows the
    /// same ref across the swap when it survives; the enabled set is only
    /// replaced when the caller passes one. Called while the selector is
    /// open by the live catalog refresh reply.
    pub fn update_models(
        &self,
        pairs: &[(String, String)],
        enabled: Option<crate::slash::EnabledModels>,
    ) {
        self.update_models_with_names(pairs, &std::collections::BTreeMap::new(), enabled);
    }

    /// [`Self::update_models`] with display names.
    pub fn update_models_with_names(
        &self,
        pairs: &[(String, String)],
        names: &std::collections::BTreeMap<String, String>,
        enabled: Option<crate::slash::EnabledModels>,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let selected_ref = scoped_visible_ids(&state).get(state.selected).cloned();
        state.all_refs = pairs
            .iter()
            .map(|(provider, id)| format!("{provider}/{id}"))
            .collect();
        state.names = names.clone();
        if let Some(enabled) = enabled {
            state.enabled = enabled;
        }
        let visible = scoped_visible_ids(&state);
        state.selected = selected_ref
            .and_then(|reference| visible.iter().position(|candidate| *candidate == reference))
            .unwrap_or_else(|| state.selected.min(visible.len().saturating_sub(1)));
    }

    /// `setRefreshStatus` (upstream scoped-models-selector.ts:190-192).
    pub fn set_refresh_status(&self, message: String, kind: ScopedModelsRefreshKind) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .refresh_status = Some((message, kind));
    }

    /// The live refresh status (test seam).
    pub fn refresh_status(&self) -> Option<(String, ScopedModelsRefreshKind)> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .refresh_status
            .clone()
    }

    /// Apply the type-to-filter query (upstream `refresh()` after the search
    /// input changes): the visible list narrows and the highlight clamps.
    pub fn set_query(&self, query: &str) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.query = query.to_owned();
        clamp_scoped_selection(&mut state);
    }

    /// The active filter query (test seam).
    pub fn query(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .query
            .clone()
    }

    /// The refs currently matching the query, in display order (test seam;
    /// upstream `filteredItems`).
    pub fn visible_refs(&self) -> Vec<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        scoped_visible_ids(&state)
    }

    /// The highlighted ref in the enabled-first display order (test seam).
    pub fn selected_ref(&self) -> Option<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        scoped_visible_ids(&state).get(state.selected).cloned()
    }

    /// The catalog refs the selector serves (test seam).
    pub fn refs(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .all_refs
            .clone()
    }

    pub(crate) fn move_up(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let visible_len = scoped_visible_ids(&state).len();
        if visible_len == 0 {
            state.selected = 0;
            return;
        }
        // Wrap to the last row (upstream `selectedIndex === 0 ? length - 1`).
        state.selected = if state.selected == 0 {
            visible_len - 1
        } else {
            state.selected - 1
        };
    }

    /// Move the highlight down one row (overlay key routing; test seam).
    pub fn move_down(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let visible_len = scoped_visible_ids(&state).len();
        if visible_len == 0 {
            state.selected = 0;
            return;
        }
        state.selected = if state.selected + 1 >= visible_len {
            0
        } else {
            state.selected + 1
        };
    }

    pub(crate) fn page_up(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.selected = state.selected.saturating_sub(8);
    }

    pub(crate) fn page_down(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let last = scoped_visible_ids(&state).len().saturating_sub(1);
        state.selected = (state.selected + 8).min(last);
    }

    /// W11-C main-screen mouse: highlight the model on click row `row`
    /// (relative to the overlay; border/title/hint/search/blank precede the
    /// list, 12 visible rows). Consumed when the row is a catalog row.
    pub fn click_row(&self, row: usize) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        const HEADER_ROWS: usize = 5;
        const MAX_VISIBLE: usize = 12;
        let Some(offset) = row.checked_sub(HEADER_ROWS) else {
            return false;
        };
        let visible = scoped_visible_ids(&state);
        let count = visible.len();
        let start = state
            .selected
            .saturating_sub(MAX_VISIBLE / 2)
            .min(count.saturating_sub(MAX_VISIBLE.min(count)));
        let index = start + offset;
        if index >= (start + MAX_VISIBLE).min(count) {
            return false;
        }
        state.selected = index;
        true
    }

    /// Toggle the highlighted model (upstream Enter → `toggle`); returns the
    /// enabled refs to push to the worker (empty = no scope).
    pub fn toggle_selected(&self) -> Vec<String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(reference) = scoped_visible_ids(&state).get(state.selected).cloned() {
            let all = state.all_refs.clone();
            state.enabled.toggle(&reference, &all);
        }
        enabled_refs(&state.enabled, &state.all_refs)
    }

    /// Enable every VISIBLE model (upstream `app.models.enableAll`: with a
    /// search query only the filtered ids are targeted).
    pub(crate) fn enable_all(&self) -> Vec<String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let all = state.all_refs.clone();
        let targets = (!state.query.trim().is_empty()).then(|| scoped_visible_ids(&state));
        state.enabled.enable_all(targets.as_deref(), &all);
        enabled_refs(&state.enabled, &all)
    }

    /// Disable every VISIBLE model (upstream `app.models.clearAll`, filtered
    /// like `enable_all` when a query is active).
    pub(crate) fn clear_all(&self) -> Vec<String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let all = state.all_refs.clone();
        let targets = (!state.query.trim().is_empty()).then(|| scoped_visible_ids(&state));
        state.enabled.clear_all(targets.as_deref(), &all);
        enabled_refs(&state.enabled, &all)
    }

    /// Move the highlighted ENABLED model one slot up/down in the enabled
    /// order (upstream `app.models.reorderUp`/`reorderDown`,
    /// scoped-models-selector.ts:299-319). `None` when the highlight is not
    /// an enabled model or the move would leave the list — exactly upstream's
    /// no-op arms; otherwise the new enabled refs to push to the worker.
    pub(crate) fn reorder(&self, delta: isize) -> Option<Vec<String>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let selected = scoped_visible_ids(&state).get(state.selected).cloned()?;
        // Reordering requires an explicit enabled list (`enabledIds === null`
        // is upstream's all-enabled state and is not reorderable).
        let enabled_ids = state.enabled.enabled_ids()?.to_vec();
        let current = enabled_ids.iter().position(|id| *id == selected)?;
        let new_index = current as isize + delta;
        if new_index < 0 || new_index >= enabled_ids.len() as isize {
            return None;
        }
        let mut reordered = enabled_ids;
        reordered.swap(current, new_index as usize);
        state.enabled = crate::slash::EnabledModels::explicit(reordered);
        let all = state.all_refs.clone();
        state.selected = (state.selected as isize + delta).max(0) as usize;
        clamp_scoped_selection(&mut state);
        Some(enabled_refs(&state.enabled, &all))
    }

    /// Toggle every model of the highlighted model's provider (upstream
    /// `app.models.toggleProvider`, scoped-models-selector.ts:353-368). The
    /// provider is enabled only when every one of its models is already
    /// enabled; otherwise the whole provider is enabled.
    pub(crate) fn toggle_provider(&self) -> Option<Vec<String>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let selected = scoped_visible_ids(&state).get(state.selected).cloned()?;
        let (provider, _) = selected.split_once('/')?;
        let all = state.all_refs.clone();
        let provider_ids: Vec<String> = all
            .iter()
            .filter(|reference| {
                reference
                    .split_once('/')
                    .is_some_and(|(candidate, _)| candidate == provider)
            })
            .cloned()
            .collect();
        if provider_ids.is_empty() {
            return None;
        }
        let all_enabled = provider_ids.iter().all(|id| state.enabled.is_enabled(id));
        if all_enabled {
            state.enabled.clear_all(Some(&provider_ids), &all);
        } else {
            state.enabled.enable_all(Some(&provider_ids), &all);
        }
        Some(enabled_refs(&state.enabled, &all))
    }

    /// The overlay's lines (border, hint, catalog rows, live refresh status,
    /// count, border). Public: the live-refresh render seam.
    pub fn render(&self, width: usize) -> Vec<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let order = scoped_visible_ids(&state);
        let enabled_count = order
            .iter()
            .filter(|reference| state.enabled.is_enabled(reference))
            .count();
        let count_text = if state.enabled.is_all_enabled() {
            "all enabled".to_string()
        } else {
            format!("{}/{} enabled", enabled_count, state.all_refs.len())
        };
        let mut lines = vec![
            ansi::pad_to_width("─".repeat(width.max(2)).as_str(), width),
            ansi::pad_to_width(" Model Configuration (session-only)", width),
            ansi::pad_to_width(
                " Enter toggle · ctrl+a all · ctrl+x clear · Esc close · type to filter",
                width,
            ),
            // Upstream renders a focused search input between the hint and
            // the list; pir shows the shared query buffer (filtered on every
            // keystroke).
            ansi::pad_to_width(&format!(" Search: {}", state.query), width),
            String::new(),
        ];
        const MAX_VISIBLE: usize = 12;
        if order.is_empty() {
            lines.push(ansi::pad_to_width("  No matching models", width));
        }
        let start = state
            .selected
            .saturating_sub(MAX_VISIBLE / 2)
            .min(order.len().saturating_sub(MAX_VISIBLE.min(order.len())));
        let end = (start + MAX_VISIBLE).min(order.len());
        for (index, reference) in order.iter().enumerate().skip(start).take(end - start) {
            let cursor = if index == state.selected {
                "→ "
            } else {
                "  "
            };
            let check = if state.enabled.is_enabled(reference) {
                "✓ "
            } else {
                "  "
            };
            let name = reference
                .split_once('/')
                .and_then(|(_, id)| state.names.get(reference).map(|name| (id, name)))
                .and_then(|(id, name)| crate::selector::get_distinct_model_name(id, name))
                .map(|name| format!(" ({name})"))
                .unwrap_or_default();
            lines.push(ansi::pad_to_width(
                &format!("{cursor}{check}{reference}{name}"),
                width,
            ));
        }
        if order.len() > MAX_VISIBLE {
            lines.push(ansi::pad_to_width(
                &format!("  ({}/{})", state.selected + 1, order.len()),
                width,
            ));
        }
        lines.push(String::new());
        // Live refresh status (upstream refreshStatusText, muted while the
        // refresh runs, success/warning once it settles).
        if let Some((message, kind)) = &state.refresh_status {
            let color = match kind {
                ScopedModelsRefreshKind::Pending => crate::theme::ThemeColor::Muted,
                ScopedModelsRefreshKind::Success => crate::theme::ThemeColor::Success,
                ScopedModelsRefreshKind::Warning => crate::theme::ThemeColor::Warning,
            };
            lines.push(ansi::pad_to_width(
                &crate::theme::with_theme(|theme| theme.fg(color, &format!(" {message}"))),
                width,
            ));
        }
        lines.push(ansi::pad_to_width(&format!(" {count_text}"), width));
        lines.push(ansi::pad_to_width("─".repeat(width.max(2)).as_str(), width));
        lines
    }
}

impl SessionPickRow {
    /// The session file behind this row (`None` for the `+ New session`
    /// action row).
    fn session_path(&self) -> Option<&str> {
        match &self.target {
            SessionPickTarget::New => None,
            SessionPickTarget::Tab(path) | SessionPickTarget::Session(path) => Some(path),
        }
    }
}

impl SessionsSelector {
    pub(crate) fn new(rows: Vec<SessionPickRow>) -> Self {
        let mut selector = Self {
            rows,
            visible: Vec::new(),
            selected: 0,
            query: String::new(),
            view: SessionsViewOptions::default(),
            confirm_delete: None,
            rename: None,
            status: None,
        };
        selector.apply_filter();
        selector
    }

    fn apply_filter(&mut self) {
        let tokens: Vec<String> = self
            .query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let mut visible: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| !self.view.named_only || row.named)
            .filter(|(_, row)| {
                if tokens.is_empty() {
                    return true;
                }
                let text = format!("{} {}", row.label, row.detail).to_lowercase();
                tokens.iter().all(|token| text.contains(token))
            })
            .map(|(index, _)| index)
            .collect();
        if self.view.sort_by_name {
            // The `+ New session` action stays first; the rest of the rows
            // are ordered by their display label (case-insensitive).
            visible.sort_by(|a, b| {
                if *a == 0 {
                    std::cmp::Ordering::Less
                } else if *b == 0 {
                    std::cmp::Ordering::Greater
                } else {
                    self.rows[*a]
                        .label
                        .to_lowercase()
                        .cmp(&self.rows[*b].label.to_lowercase())
                }
            });
        }
        self.visible = visible;
        self.selected = self.selected.min(self.visible.len().saturating_sub(1));
    }

    pub(crate) fn set_query(&mut self, query: &str) {
        self.query = query.to_owned();
        self.apply_filter();
    }

    /// Apply one `app.session.toggle*` action and re-filter.
    pub(crate) fn toggle_view(&mut self, action: SessionsKeyAction) {
        self.view = self.view.toggled(action);
        self.apply_filter();
    }

    pub(crate) fn move_up(&mut self) {
        if self.visible.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.visible.len() - 1
        } else {
            self.selected - 1
        };
    }

    pub(crate) fn move_down(&mut self) {
        if self.visible.is_empty() {
            return;
        }
        self.selected = if self.selected + 1 >= self.visible.len() {
            0
        } else {
            self.selected + 1
        };
    }

    pub(crate) fn page_up(&mut self) {
        self.selected = self.selected.saturating_sub(10);
    }

    pub(crate) fn page_down(&mut self) {
        if !self.visible.is_empty() {
            self.selected = (self.selected + 10).min(self.visible.len() - 1);
        }
    }

    pub(crate) fn selected_target(&self) -> Option<&SessionPickTarget> {
        self.visible
            .get(self.selected)
            .and_then(|index| self.rows.get(*index))
            .map(|row| &row.target)
    }

    /// The selected row as a management target (`app.session.rename` /
    /// `delete` / `deleteNoninvasive`).
    pub(crate) fn selected_manage_target(&self) -> Option<SessionManageTarget> {
        self.visible
            .get(self.selected)
            .and_then(|index| self.rows.get(*index))
            .map(|row| match &row.target {
                SessionPickTarget::New => SessionManageTarget::NewSession,
                SessionPickTarget::Tab(path) | SessionPickTarget::Session(path) => {
                    SessionManageTarget::File(std::path::PathBuf::from(path))
                }
            })
    }

    /// Enter the inline rename editor with the stored display name prefilled
    /// (upstream `enterRenameMode`: `renameInput.setValue(currentName ?? "")`).
    pub(crate) fn begin_rename(&mut self, path: std::path::PathBuf) {
        let buffer = crate::session_pick::stored_session_name(&path).unwrap_or_default();
        self.status = None;
        self.rename = Some(crate::session_pick::RenameState::new(path, &buffer));
    }

    /// Persist the renamed display name and refresh the matching row(s)
    /// (upstream `confirmRename` → `renameSession` → `refreshSessionsAfterMutation`).
    pub(crate) fn apply_rename(
        &mut self,
        path: &std::path::Path,
        name: &str,
    ) -> Result<(), String> {
        crate::session_pick::rename_session(path, name)?;
        let next = name.trim().to_string();
        for row in &mut self.rows {
            if row
                .session_path()
                .is_some_and(|candidate| std::path::Path::new(candidate) == path)
            {
                row.named = true;
                if matches!(row.target, SessionPickTarget::Session(_)) {
                    row.label = next.clone();
                }
            }
        }
        self.apply_filter();
        Ok(())
    }

    /// Delete the session behind `path` and drop its row(s) from the list
    /// (upstream `onDeleteSession` + `refreshSessionsAfterMutation`).
    pub(crate) fn apply_delete(
        &mut self,
        path: &std::path::Path,
    ) -> Result<crate::session_pick::SessionDeleteMethod, String> {
        let method = crate::session_pick::delete_session(path)?;
        self.rows.retain(|row| {
            !row.session_path()
                .is_some_and(|candidate| std::path::Path::new(candidate) == path)
        });
        self.apply_filter();
        Ok(method)
    }

    /// Recompute the `[i/n] title` labels of tab rows after a tab was closed
    /// or renamed.
    pub(crate) fn rebuild_tab_labels(&mut self, tabs: &[SessionTab]) {
        for row in &mut self.rows {
            if let SessionPickTarget::Tab(path) = &row.target {
                if let Some(index) = tabs.iter().position(|tab| &tab.path == path) {
                    row.label = format!("[{}/{}] {}", index + 1, tabs.len(), tabs[index].title);
                }
            }
        }
        self.apply_filter();
    }
}

impl Component for SessionsSelector {
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = vec![
            with_theme(|theme| theme.fg(crate::theme::ThemeColor::Accent, &theme.bold("Sessions"))),
            with_theme(|theme| {
                theme.fg(
                    crate::theme::ThemeColor::Muted,
                    "Enter to switch or start a new session · type to filter · Esc to cancel",
                )
            }),
            with_theme(|theme| {
                theme.fg(
                    crate::theme::ThemeColor::Muted,
                    &format!(
                        "  Sort: {} · named: {} · path: {}",
                        if self.view.sort_by_name {
                            "name"
                        } else {
                            "recent"
                        },
                        if self.view.named_only { "named" } else { "all" },
                        if self.view.show_path { "on" } else { "off" }
                    ),
                )
            }),
            with_theme(|theme| {
                if self.query.is_empty() {
                    theme.fg(crate::theme::ThemeColor::Muted, "Type to search:")
                } else {
                    theme.fg(
                        crate::theme::ThemeColor::Muted,
                        &format!(
                            "Type to search: {}",
                            theme.fg(crate::theme::ThemeColor::Accent, &self.query)
                        ),
                    )
                }
            }),
        ];
        // Management hints mirror the full-screen picker: delete confirmation
        // intercepts every key, then the rename editor, then a transient
        // status message (upstream `SessionSelectorComponent` mode/header).
        match (&self.confirm_delete, &self.rename, &self.status) {
            (Some(path), _, _) => lines.push(with_theme(|theme| {
                theme.fg(
                    crate::theme::ThemeColor::Error,
                    &format!(
                        "Delete {}? Enter to confirm · Esc to cancel",
                        path.display()
                    ),
                )
            })),
            (_, Some(rename), _) => {
                lines.push(with_theme(|theme| {
                    theme.fg(crate::theme::ThemeColor::Accent, "Rename Session")
                }));
                lines.push(crate::dialogs::render_input_line(rename.editor(), width));
                lines.push(with_theme(|theme| {
                    theme.fg(
                        crate::theme::ThemeColor::Muted,
                        "Enter to save · Esc to cancel",
                    )
                }));
            }
            (_, None, Some((message, is_error))) => lines.push(with_theme(|theme| {
                theme.fg(
                    if *is_error {
                        crate::theme::ThemeColor::Error
                    } else {
                        crate::theme::ThemeColor::Accent
                    },
                    message,
                )
            })),
            _ => lines.push(with_theme(|theme| {
                theme.fg(
                    crate::theme::ThemeColor::Muted,
                    "ctrl+r rename · ctrl+d delete · ctrl+s sort · ctrl+n named · ctrl+p path",
                )
            })),
        }
        if self.visible.is_empty() {
            lines.push(with_theme(|theme| {
                theme.fg(crate::theme::ThemeColor::Muted, "  No sessions found")
            }));
            lines.push(with_theme(|theme| {
                theme.fg(crate::theme::ThemeColor::Muted, "  (0/0)")
            }));
            return lines;
        }
        const MAX_VISIBLE: usize = 12;
        let start = self.selected.saturating_sub(MAX_VISIBLE / 2).min(
            self.visible
                .len()
                .saturating_sub(MAX_VISIBLE.min(self.visible.len())),
        );
        let end = (start + MAX_VISIBLE).min(self.visible.len());
        for index in start..end {
            let row = &self.rows[self.visible[index]];
            let is_selected = index == self.selected;
            let cursor = if is_selected {
                with_theme(|theme| theme.fg(crate::theme::ThemeColor::Accent, "→ "))
            } else {
                "  ".to_string()
            };
            let current = if row.current {
                with_theme(|theme| theme.fg(crate::theme::ThemeColor::Accent, "✓ "))
            } else {
                "  ".to_string()
            };
            let confirming = self.confirm_delete.as_deref().is_some_and(|path| {
                row.session_path()
                    .is_some_and(|candidate| std::path::Path::new(candidate) == path)
            });
            let label = if confirming {
                with_theme(|theme| theme.fg(crate::theme::ThemeColor::Error, &row.label))
            } else if is_selected {
                with_theme(|theme| theme.fg(crate::theme::ThemeColor::Accent, &row.label))
            } else {
                row.label.clone()
            };
            let detail = if self.view.show_path {
                with_theme(|theme| {
                    theme.fg(
                        crate::theme::ThemeColor::Muted,
                        &format!("  {}", row.detail),
                    )
                })
            } else {
                String::new()
            };
            lines.push(crate::ansi::truncate_to_width(
                &format!("{cursor}{current}{label}{detail}"),
                width,
                "…",
            ));
        }
        lines.push(with_theme(|theme| {
            theme.fg(
                crate::theme::ThemeColor::Muted,
                &format!("  ({}/{})", self.selected + 1, self.visible.len()),
            )
        }));
        lines
    }

    fn invalidate(&self) {}
}

/// The upstream `/scoped-models` live-refresh status line
/// (`showModelsSelector`, interactive-mode.ts:5450/5472-5494):
///
/// - pending: `Refreshing model catalogs…`
/// - ready: `Model catalogs refreshed.` (success)
/// - timeout: `Model refresh timed out; showing cached models.` (warning)
/// - failure: `Could not refresh model catalogs: {error}` (warning)
///
/// `error` carries the provider detail only, so the text keeps upstream's
/// single `Could not refresh model catalogs:` prefix.
pub fn scoped_models_refresh_status(
    error: Option<&str>,
    timed_out: bool,
) -> (String, ScopedModelsRefreshKind) {
    if timed_out {
        return (
            "Model refresh timed out; showing cached models.".to_string(),
            ScopedModelsRefreshKind::Warning,
        );
    }
    match error {
        Some(error) => (
            format!("Could not refresh model catalogs: {error}"),
            ScopedModelsRefreshKind::Warning,
        ),
        None => (
            "Model catalogs refreshed.".to_string(),
            ScopedModelsRefreshKind::Success,
        ),
    }
}

/// The status line shown the moment the selector opens, before the refresh
/// reply lands (upstream `refreshStatus: "Refreshing model catalogs…"`,
/// interactive-mode.ts:5450).
pub fn scoped_models_refresh_pending() -> (String, ScopedModelsRefreshKind) {
    (
        "Refreshing model catalogs…".to_string(),
        ScopedModelsRefreshKind::Pending,
    )
}

/// Merge the persisted remote-catalog ids over the registry pairs (upstream
/// `getAvailableSnapshot()` after `refreshModelCatalogs`): registry order
/// first, then the overlay-only ids the refresh persisted into
/// `models-store.json`. `store` is `(provider, model ids)` per provider.
pub fn merged_catalog_pairs(
    registry: &[(String, String)],
    store: &[(String, Vec<String>)],
) -> Vec<(String, String)> {
    let mut merged = registry.to_vec();
    for (provider, ids) in store {
        for id in ids {
            if !merged
                .iter()
                .any(|(pair_provider, pair_id)| pair_provider == provider && pair_id == id)
            {
                merged.push((provider.clone(), id.clone()));
            }
        }
    }
    merged
}

/// Read the persisted remote-catalog ids for the providers the registry
/// serves (plus the built-in catalog provider ids), in registry order.
pub(crate) fn catalog_store_ids(
    agent_dir: &std::path::Path,
    registry: &[(String, String)],
) -> Vec<(String, Vec<String>)> {
    let mut providers: Vec<String> = Vec::new();
    for (provider, _) in registry {
        if !providers.iter().any(|candidate| candidate == provider) {
            providers.push(provider.clone());
        }
    }
    for (provider_id, _) in pir_core::ai::providers::catalog::CATALOG_FILES {
        if !providers
            .iter()
            .any(|provider| provider.as_str() == *provider_id)
        {
            providers.push((*provider_id).to_string());
        }
    }
    providers
        .iter()
        .filter_map(|provider| {
            let entry = pir_core::ai::providers::read_models_store_entry(agent_dir, provider)?;
            let ids = entry
                .models
                .iter()
                .filter_map(|model| model.get("id").and_then(serde_json::Value::as_str))
                .map(str::to_string)
                .collect::<Vec<_>>();
            Some((provider.clone(), ids))
        })
        .filter(|(_, ids)| !ids.is_empty())
        .collect()
}

/// The refs to push to the worker for the current enabled set (upstream
/// `updateSessionModels`: "all enabled" collapses to no scope, so the empty
/// vec clears the session scope).
fn enabled_refs(enabled: &crate::slash::EnabledModels, all_refs: &[String]) -> Vec<String> {
    if enabled.is_all_enabled() {
        Vec::new()
    } else {
        enabled
            .sorted_ids(all_refs)
            .into_iter()
            .filter(|reference| enabled.is_enabled(reference))
            .collect()
    }
}
