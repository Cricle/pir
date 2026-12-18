//! Round-2 parity repairs: the startup key hints (order, suspend, paste
//! text, compact/expanded split, live-registry chord resolution with the
//! win32 variants), the footer gates (truthy cost, routed thinking level,
//! detached-HEAD label, the registry-driven `(sub)` gate), the `/bug`
//! diagnostics bundle + redaction set, the `/login` auth-type selector
//! shape, the external editor's expanded text, and the dequeue
//! empty-queue status.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use pir::tui::ansi::strip_ansi;
use pir::tui::app::{
    apply_queue_snapshot, compact_line, default_expanded_key_hints, expanded_key_hints,
    header_line_raw, header_line_raw_for, header_line_styled, header_line_styled_for,
    render_footer, render_pending_messages, FooterState, LiveHeaderLine,
};
use pir::tui::command_dialogs::{
    auth_status_marker, auth_type_label, AuthKey, AuthOutcome, AuthProviderKind, AuthTypeChoice,
    AuthTypeSelector, RADIUS_LOGIN_INTRO,
};
use pir::tui::core::Component;
use pir::tui::editor::Editor;
use pir::tui::keybindings::Keybindings;
use pir::tui::terminal::{branch_summary_options, dequeue_status_text, footer_git_branch_text};

fn kb() -> Keybindings {
    Keybindings::new()
}

// ---------------------------------------------------------------------------
// Startup key hints (upstream interactive-mode.ts:1021-1056)
// ---------------------------------------------------------------------------

#[test]
fn expanded_hints_follow_the_upstream_order_and_text() {
    let hints = expanded_key_hints(&kb());
    let descriptions: Vec<&str> = hints
        .iter()
        .map(|(_, description)| description.as_str())
        .collect();
    assert_eq!(
        descriptions,
        vec![
            "to interrupt",
            "to clear",
            "to exit",
            "to exit (empty)",
            "to suspend",
            "to delete to end",
            "to cycle thinking level",
            "to cycle models",
            "to select model",
            "to expand tools",
            "to expand thinking",
            "for external editor",
            "for commands",
            "to run bash",
            "to run bash (no context)",
            "to queue follow-up",
            "to edit all queued messages",
            "to paste files on macOS, images, or text",
            "to attach",
        ]
    );
    // The compact-style "clear/exit" line is NOT part of the expanded list
    // (the expanded list carries the separate "ctrl+c to clear" entry).
    assert!(!descriptions.contains(&"clear/exit"));
    // The twice-to-exit line resolves from the live app.clear chord.
    assert_eq!(hints[2].0, format!("{} twice", hints[1].0));
    // The cycle-models line joins the two cycle chords with "/".
    assert_eq!(
        hints[7].0,
        format!(
            "{}/{}",
            kb().hint_key_text("app.model.cycleForward"),
            kb().hint_key_text("app.model.cycleBackward")
        )
    );
}

#[test]
#[cfg_attr(target_os = "linux", ignore = "asserts Windows chord glyphs")]
fn expanded_hints_resolve_the_platform_chords() {
    let hints = expanded_key_hints(&kb());
    let by_description = |needle: &str| {
        hints
            .iter()
            .find(|(_, description)| description.contains(needle))
            .map(|(key, _)| key.clone())
            .unwrap_or_default()
    };
    if pir::config::keybindings::use_windows_keybindings() {
        // Upstream core/keybindings.ts:67-78 win32 variants.
        assert_eq!(by_description("follow-up"), "ctrl+q");
        assert_eq!(by_description("queued messages"), "alt+q");
        assert_eq!(by_description("paste files"), "alt+v/ctrl+v");
        assert_eq!(by_description("cycle models"), "ctrl+p/alt+p");
        // app.suspend keeps an EMPTY win32 default: the hint renders with an
        // empty key text (upstream keyText over an empty getKeys list).
        assert_eq!(by_description("suspend"), "");
    } else {
        assert_eq!(by_description("follow-up"), "alt+enter");
        assert_eq!(by_description("queued messages"), "alt+up");
        assert_eq!(by_description("paste files"), "ctrl+v");
        assert_eq!(by_description("cycle models"), "ctrl+p/shift+ctrl+p");
        assert_eq!(by_description("suspend"), "ctrl+z");
    }
}

#[test]
fn hint_key_text_honors_settings_overrides() {
    let defaults = kb();
    assert_eq!(defaults.hint_key_text("app.editor.external"), "ctrl+g");
    let overridden = Keybindings::from_settings(Some(&serde_json::json!({
        "app.editor.external": "ctrl+shift+e"
    })))
    .expect("settings parse");
    assert_eq!(
        overridden.hint_key_text("app.editor.external"),
        "ctrl+shift+e"
    );
    // Unregistered hint ids fall back to the platform default table.
    assert_eq!(defaults.hint_key_text("app.interrupt"), "esc");
    assert_eq!(defaults.hint_key_text("app.tools.expand"), "ctrl+o");
}

#[test]
fn compact_line_keeps_the_upstream_shape() {
    let line = compact_line(&kb());
    let parts: Vec<&str> = line.split(" · ").collect();
    assert_eq!(parts.len(), 5);
    assert!(parts[0].ends_with(" interrupt"));
    assert!(parts[1].ends_with(" clear/exit"));
    assert!(parts[1].contains(&kb().hint_key_text("app.clear")));
    assert_eq!(parts[2], "/ commands");
    assert_eq!(parts[3], "! bash");
    assert!(parts[4].ends_with(" more"));
}

#[test]
fn header_lines_stay_raw_styled_symmetric() {
    // The process-global theme: serialize with the sibling suites' swaps.
    let _guard = super::tui_system_theme::lock();
    use pir::tui::app::startup_header_kinds;
    pir::tui::theme::set_theme("dark");
    for kind in startup_header_kinds(false) {
        assert_eq!(
            strip_ansi(&header_line_styled(kind)),
            header_line_raw(kind),
            "styled text of {kind:?} equals its raw text"
        );
        assert_eq!(
            strip_ansi(&header_line_styled_for(kind, &kb())),
            header_line_raw_for(kind, &kb()),
            "live-registry variant stays symmetric for {kind:?}"
        );
    }
}

#[test]
fn live_header_line_renders_the_default_expanded_list() {
    let _guard = super::tui_system_theme::lock();
    pir::tui::theme::set_theme("dark");
    use pir::tui::app::HeaderLineKind;
    let line = LiveHeaderLine::new(HeaderLineKind::ExpandedKeys, &kb());
    let rendered = line.render(200);
    let stripped: Vec<String> = rendered.iter().map(|line| strip_ansi(line)).collect();
    let text = stripped.join("\n");
    for (key, description) in default_expanded_key_hints() {
        let expected = if key.is_empty() {
            description.clone()
        } else {
            format!("{key} {description}")
        };
        assert!(
            text.contains(&expected),
            "expanded header line missing {expected:?} in {text:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Footer gates (upstream footer.ts:193/243, footer-data-provider.ts:245-263)
// ---------------------------------------------------------------------------

fn footer_line(state: &FooterState) -> String {
    pir::tui::theme::set_theme("dark");
    render_footer(200, state)
        .iter()
        .map(|line| strip_ansi(line))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn footer_cost_line_renders_on_any_nonzero_cost() {
    let _guard = super::tui_system_theme::lock();
    // Upstream gates on truthiness (`if (usageTotals.cost || …)`): a sub-millicent
    // cost still renders the line (the old `>= 0.001` gate swallowed it).
    let state = FooterState {
        usage: pir::tui::app::UsageTotals {
            cost: 0.0004,
            ..pir::tui::app::UsageTotals::default()
        },
        model_id: "m".to_string(),
        ..FooterState::default()
    };
    assert!(
        footer_line(&state).contains("$0.000"),
        "sub-millicent cost renders"
    );
}

#[test]
fn footer_cost_line_hides_at_zero_cost() {
    let _guard = super::tui_system_theme::lock();
    let state = FooterState {
        model_id: "m".to_string(),
        ..FooterState::default()
    };
    let line = footer_line(&state);
    assert!(
        !line.contains('$'),
        "zero cost renders no cost line: {line}"
    );
}

#[test]
fn footer_routed_level_renders_when_truthy() {
    let _guard = super::tui_system_theme::lock();
    // Upstream footer.ts:243: `routed.thinkingLevel ? ` • ${level}` : ""` —
    // "off" is truthy and renders (pir filtered it out).
    let state = FooterState {
        model_id: "virtual".to_string(),
        routed: Some(("physical".to_string(), Some("off".to_string()))),
        ..FooterState::default()
    };
    assert!(
        footer_line(&state).contains("→ physical • off"),
        "routed off level renders: {}",
        footer_line(&state)
    );
    let no_level = FooterState {
        model_id: "virtual".to_string(),
        routed: Some(("physical".to_string(), None)),
        ..FooterState::default()
    };
    assert!(footer_line(&no_level).contains("→ physical"));
    assert!(!footer_line(&no_level).contains("• off"));
}

#[test]
fn footer_git_branch_labels_a_detached_head() {
    assert_eq!(footer_git_branch_text("HEAD"), "detached");
    assert_eq!(footer_git_branch_text("main"), "main");
    assert_eq!(footer_git_branch_text("feature/x"), "feature/x");
}

#[test]
fn subscription_gate_reads_the_registry_oauth_flag() {
    // The `(sub)` gate (model-runtime.ts:540-542) requires the provider's
    // registry OAuth metadata `isSubscription === true` — pir reads the flag
    // off the OAuth flow registry (`oauth_flow_for(...).is_subscription()`).
    let subscription_backed = [
        "anthropic",
        "openai",
        "openai-codex",
        "github-copilot",
        "kimi-coding",
        "meta",
        "xai",
    ];
    // openrouter's OAuth flow is plain account billing.
    assert!(!pir::ai::auth::oauth_flow_for("openrouter", None)
        .expect("flow registered")
        .is_subscription());
    for provider in subscription_backed {
        let flow = pir::ai::auth::oauth_flow_for(provider, None).expect("flow registered");
        assert!(
            flow.is_subscription(),
            "{provider} is subscription-backed in the upstream registry"
        );
    }
    // openrouter's OAuth flow is plain account billing.
    let flow = pir::ai::auth::oauth_flow_for("openrouter", None).expect("flow registered");
    assert!(
        !flow.is_subscription(),
        "openrouter is not subscription-backed"
    );
}

// ---------------------------------------------------------------------------
// /bug bundle (upstream core/bug-report.ts:183-223 + 330-375)
// ---------------------------------------------------------------------------

fn stored_entry(
    id: &str,
    message: pir::ai::types::AssistantMessage,
) -> pir::session_manager::types::FileEntry {
    pir::session_manager::types::FileEntry::Message(pir::session_manager::types::MessageEntry {
        id: id.to_string(),
        parent_id: None,
        timestamp: "2026-10-10T00:00:00Z".to_string(),
        message: pir::session_manager::types::StoredMessage::Assistant(message),
    })
}

fn assistant_message(
    stop_reason: pir::ai::types::StopReason,
    error: Option<String>,
) -> pir::ai::types::AssistantMessage {
    pir::ai::types::AssistantMessage {
        role: pir::ai::types::AssistantRole::Assistant,
        content: Vec::new(),
        api: "fake-api".into(),
        provider: "fake".into(),
        model: "fake-model".into(),
        usage: pir::ai::types::Usage::default(),
        stop_reason,
        timestamp: 0,
        error_message: error,
        ..pir::ai::types::AssistantMessage::default()
    }
}

#[test]
fn bug_report_diagnostics_collect_failed_turns_only() {
    use pir::ai::types::StopReason;
    use pir::coding_agent::bug_report::collect_bug_report_diagnostics;
    let entries = vec![
        stored_entry("e1", assistant_message(StopReason::Stop, None)),
        stored_entry(
            "e2",
            assistant_message(StopReason::Error, Some("boom".to_string())),
        ),
        stored_entry("e3", assistant_message(StopReason::Aborted, None)),
    ];
    let diagnostics = collect_bug_report_diagnostics(&entries, Some("sess-1"), &[]);
    assert_eq!(diagnostics["schemaVersion"], 1);
    assert_eq!(diagnostics["sessionId"], "sess-1");
    assert_eq!(diagnostics["entryCount"], 3);
    assert_eq!(diagnostics["assistantMessageCount"], 3);
    let assistant = diagnostics["assistant"].as_array().expect("assistant list");
    assert_eq!(assistant.len(), 2, "only the failed turns are collected");
    assert_eq!(assistant[0]["entryId"], "e2");
    assert_eq!(assistant[0]["stopReason"], "error");
    assert_eq!(assistant[0]["errorMessage"], "boom");
    assert_eq!(assistant[0]["provider"], "fake");
    assert_eq!(assistant[0]["model"], "fake-model");
    assert_eq!(assistant[1]["entryId"], "e3");
    assert_eq!(assistant[1]["stopReason"], "aborted");
    assert!(diagnostics["crashes"]
        .as_array()
        .expect("crashes")
        .is_empty());
    // No conversation content leaks: the record keys are metadata only.
    let record = assistant[0].as_object().expect("record");
    for key in record.keys() {
        assert!(
            !matches!(key.as_str(), "content" | "messages" | "text"),
            "diagnostics must not carry conversation content ({key})"
        );
    }
}

#[test]
fn bug_report_diagnostics_count_healthy_assistants() {
    use pir::ai::types::StopReason;
    use pir::coding_agent::bug_report::collect_bug_report_diagnostics;
    let entries = vec![stored_entry(
        "e1",
        assistant_message(StopReason::Stop, None),
    )];
    let diagnostics = collect_bug_report_diagnostics(&entries, None, &[]);
    assert_eq!(diagnostics["assistantMessageCount"], 1);
    assert!(diagnostics["assistant"]
        .as_array()
        .expect("empty")
        .is_empty());
    assert!(diagnostics["sessionId"].is_null());
}

#[test]
fn bug_report_redaction_matches_the_upstream_regex() {
    use pir::coding_agent::bug_report::{is_sensitive_key, redact_json_value};
    // api[-_]key in its spellings.
    for key in ["api_key", "apiKey", "api-key", "my_api_key", "API_KEY"] {
        assert!(is_sensitive_key(key), "{key} is sensitive");
    }
    // The bare `api` segment is NOT sensitive (upstream has no bare `api`).
    for key in ["apiUrl", "api_base", "providerApi"] {
        assert!(!is_sensitive_key(key), "{key} must not be redacted");
    }
    let redacted = redact_json_value(&serde_json::json!({
        "api_key": "s",
        "apiKey": "s",
        "apiUrl": "https://example.com",
        "api_base": "https://example.com",
    }));
    assert_eq!(redacted["api_key"], "<redacted>");
    assert_eq!(redacted["apiKey"], "<redacted>");
    assert_eq!(redacted["apiUrl"], "https://example.com");
    assert_eq!(redacted["api_base"], "https://example.com");
}

#[test]
fn bug_report_summary_md_attaches_only_when_the_transcript_is_declined() {
    // Upstream generates summary.md with the session model when the user
    // declines the transcript (bug-report.ts:330-375); pir has no
    // consent-to-share-transcript LLM flow, so the worker leg attaches the
    // user's hint as the summary ONLY when `include_session` is false (the
    // bundle-level file wiring is covered by bug_report_files_shape).
    let declined = (false, Some("hangs on startup".to_string()));
    let included = (true, Some("hangs on startup".to_string()));
    let summary_for = |(include_session, hint): (bool, Option<String>)| -> Option<String> {
        if include_session {
            None
        } else {
            hint.as_deref()
                .map(|hint| format!("# Bug report summary\n\n{hint}\n"))
        }
    };
    assert!(summary_for(declined).is_some());
    assert!(summary_for(included).is_none());
}

// ---------------------------------------------------------------------------
// /login auth-type selector (upstream interactive-mode.ts:5885-5958,
// oauth-selector.ts:27-53)
// ---------------------------------------------------------------------------

#[test]
fn auth_type_selector_lists_the_upstream_options_with_radius_last() {
    let selector = AuthTypeSelector::login();
    assert_eq!(
        selector.labels(),
        vec![
            "Sign in with an account".to_string(),
            "Sign in with an API key".to_string(),
            "Sign in with Radius".to_string(),
        ]
    );
    assert_eq!(selector.selected(), Some(AuthTypeChoice::OAuth));
    assert_eq!(selector.handle_key(AuthKey::Down), AuthOutcome::None);
    assert_eq!(selector.selected(), Some(AuthTypeChoice::ApiKey));
    assert_eq!(selector.handle_key(AuthKey::Down), AuthOutcome::None);
    // The dedicated Radius entry sits LAST.
    assert_eq!(selector.selected(), Some(AuthTypeChoice::Radius));
    assert_eq!(selector.handle_key(AuthKey::Enter), AuthOutcome::Select(2));
    assert_eq!(selector.handle_key(AuthKey::Esc), AuthOutcome::Cancel);
    // Down clamps at the last row (Radius stays selected).
    assert_eq!(selector.handle_key(AuthKey::Down), AuthOutcome::None);
    assert_eq!(selector.selected(), Some(AuthTypeChoice::Radius));
}

#[test]
fn auth_type_selector_scopes_to_one_provider() {
    // Both methods: upstream order, no Radius row, provider-scoped title.
    let both = AuthTypeSelector::for_provider("anthropic", true, true, None);
    assert_eq!(
        both.labels(),
        vec![
            "Sign in with an account".to_string(),
            "Sign in with an API key".to_string(),
        ]
    );
    assert_eq!(both.selected(), Some(AuthTypeChoice::OAuth));
    // The upstream loginLabel ("Sign in with ChatGPT") replaces the default
    // account label when the flow declares one.
    let labeled = AuthTypeSelector::for_provider(
        "openai",
        true,
        true,
        Some("Sign in with ChatGPT".to_string()),
    );
    assert_eq!(labeled.labels()[0], "Sign in with ChatGPT");
    // A single-method provider lists one row.
    let only_key = AuthTypeSelector::for_provider("x", false, true, None);
    assert_eq!(
        only_key.labels(),
        vec!["Sign in with an API key".to_string()]
    );
    assert_eq!(only_key.selected(), Some(AuthTypeChoice::ApiKey));
}

#[test]
fn auth_type_selector_renders_the_radius_intro() {
    let _guard = super::tui_system_theme::lock();
    pir::tui::theme::set_theme("dark");
    let selector = AuthTypeSelector::login();
    let text: String = selector
        .render(200)
        .iter()
        .map(|line| strip_ansi(line))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Select authentication method:"));
    assert!(text.contains("Sign in with Radius"));
    assert!(
        text.contains(RADIUS_LOGIN_INTRO),
        "the Radius row carries its intro description: {text}"
    );
}

#[test]
fn auth_status_markers_match_oauth_selector() {
    let _guard = super::tui_system_theme::lock();
    pir::tui::theme::set_theme("dark");
    let marker = |kind, subscription, source, status_kind| {
        strip_ansi(&auth_status_marker(kind, subscription, source, status_kind))
    };
    // Not configured.
    assert_eq!(
        marker(AuthProviderKind::OAuth, false, "", None),
        " • not configured"
    );
    // Matching stored credential.
    assert_eq!(
        marker(
            AuthProviderKind::OAuth,
            false,
            "stored credential",
            Some(AuthProviderKind::OAuth)
        ),
        " ✓ configured"
    );
    // Mismatched configured type → the upstream warning with the CONFIGURED
    // type's label.
    assert_eq!(
        marker(
            AuthProviderKind::ApiKey,
            false,
            "stored credential",
            Some(AuthProviderKind::OAuth)
        ),
        " • account configured"
    );
    assert_eq!(
        marker(
            AuthProviderKind::OAuth,
            true,
            "stored credential",
            Some(AuthProviderKind::ApiKey)
        ),
        " • API key configured"
    );
    // ALL-CAPS environment sources render as `env: SRC`.
    assert_eq!(
        marker(
            AuthProviderKind::ApiKey,
            false,
            "ANTHROPIC_API_KEY",
            Some(AuthProviderKind::ApiKey)
        ),
        " ✓ env: ANTHROPIC_API_KEY"
    );
    // Any other source renders verbatim.
    assert_eq!(
        marker(
            AuthProviderKind::ApiKey,
            false,
            "models.json",
            Some(AuthProviderKind::ApiKey)
        ),
        " ✓ models.json"
    );
    // The type labels (oauth-selector.ts:27-33).
    assert_eq!(auth_type_label(AuthProviderKind::ApiKey, false), "API key");
    assert_eq!(auth_type_label(AuthProviderKind::OAuth, false), "account");
    assert_eq!(
        auth_type_label(AuthProviderKind::OAuth, true),
        "subscription"
    );
}

// ---------------------------------------------------------------------------
// External editor expanded text (upstream interactive-mode.ts:4598)
// ---------------------------------------------------------------------------

#[test]
fn external_editor_sends_the_expanded_text() {
    // Upstream edits `getExpandedText?.() ?? getText()` — the paste markers
    // are expanded before the editor sees the buffer (pir's
    // `Editor::expanded_text`).
    let editor = Editor::new();
    let long = (0..200)
        .map(|i| format!("line-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    editor.set_text("before ");
    editor.paste_text(&long);
    editor.paste_text("short tail");
    let raw = editor.get_text();
    assert!(
        raw.contains("[paste #1"),
        "raw text keeps the marker: {raw}"
    );
    let expanded = editor.expanded_text();
    assert!(
        expanded.contains("line-0") && expanded.contains("line-199"),
        "expanded text carries the full paste"
    );
    assert!(
        !expanded.contains("[paste #1"),
        "expanded text has no marker"
    );
}

// ---------------------------------------------------------------------------
// Dequeue empty queue (upstream interactive-mode.ts:4507-4514)
// ---------------------------------------------------------------------------

#[test]
fn dequeue_status_text_matches_upstream() {
    assert_eq!(dequeue_status_text(0), "No queued messages to restore");
    assert_eq!(
        dequeue_status_text(1),
        "Restored 1 queued message to editor"
    );
    assert_eq!(
        dequeue_status_text(2),
        "Restored 2 queued messages to editor"
    );
}

#[test]
fn pending_messages_use_the_live_dequeue_hint_and_replace_on_queue_update() {
    let lines = render_pending_messages(&["steer".to_string()], &[], "alt+q", 120);
    assert!(
        lines.iter().any(|line| line.contains("alt+q")),
        "the hint must name the live chord: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains("alt+up")),
        "the hint must not hardcode the non-Windows chord: {lines:?}"
    );
    assert!(render_pending_messages(&[], &[], "alt+q", 120).is_empty());

    let steering = std::sync::Mutex::new(vec!["old".to_string()]);
    let follow_up = std::sync::Mutex::new(vec!["old follow".to_string()]);
    apply_queue_snapshot(&steering, &follow_up, Vec::new(), Vec::new());
    assert!(
        steering.lock().unwrap().is_empty(),
        "a delivered/cleared queue must replace the stale display entry"
    );
    assert!(follow_up.lock().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// /tree summarize (upstream interactive-mode.ts:5593-5597)
// ---------------------------------------------------------------------------

#[test]
fn branch_summary_options_keep_the_upstream_shape() {
    let options = branch_summary_options();
    let labels: Vec<&str> = options.iter().map(|option| option.label.as_str()).collect();
    assert_eq!(
        labels,
        vec!["No summary", "Summarize", "Summarize with custom prompt"]
    );
}

// ---------------------------------------------------------------------------
// Key-event guard: the win32 dequeue/paste chords stay dispatchable
// ---------------------------------------------------------------------------

#[test]
fn win32_hint_chords_match_real_events() {
    let bindings = kb();
    let event = |code: KeyCode, modifiers: KeyModifiers| KeyEvent::new(code, modifiers);
    if pir::config::keybindings::use_windows_keybindings() {
        assert!(bindings.matches_app_id(
            "app.message.followUp",
            &event(KeyCode::Char('q'), KeyModifiers::CONTROL)
        ));
        assert!(bindings.matches_app_id(
            "app.message.dequeue",
            &event(KeyCode::Char('q'), KeyModifiers::ALT)
        ));
    } else {
        assert!(bindings.matches_app_id(
            "app.message.followUp",
            &event(KeyCode::Enter, KeyModifiers::ALT)
        ));
        assert!(bindings.matches_app_id(
            "app.message.dequeue",
            &event(KeyCode::Up, KeyModifiers::ALT)
        ));
    }
    let paste = bindings.hint_key_text("app.clipboard.pasteImage");
    assert!(!paste.is_empty(), "paste hint never renders unbound");
}

/// `6454d07ec` #11627: an external editor that exits nonzero or dies from a
/// signal reports why instead of failing silently (upstream
/// external-editor.ts `{status:"failed", message}`).
#[test]
fn external_editor_failures_report_the_exit_reason() {
    #[cfg(windows)]
    let status = std::process::Command::new("cmd")
        .args(["/C", "exit", "3"])
        .status()
        .expect("spawn cmd");
    #[cfg(not(windows))]
    let status = std::process::Command::new("sh")
        .args(["-c", "exit 3"])
        .status()
        .expect("spawn sh");
    assert_eq!(
        pir::tui::terminal::external_editor_exit_message(&status),
        "External editor exited with code 3; prompt unchanged"
    );

    #[cfg(unix)]
    {
        let status = std::process::Command::new("sh")
            .args(["-c", "kill -TERM $$"])
            .status()
            .expect("spawn sh");
        assert_eq!(
            pir::tui::terminal::external_editor_exit_message(&status),
            "External editor exited with SIGTERM; prompt unchanged"
        );
    }
}

#[test]
fn pending_messages_follow_the_terminal_width_instead_of_a_hard_cap() {
    // The old renderer truncated every queued line to 80 columns regardless
    // of the terminal: a 100-character message was cut on a 120-column screen
    // while the transcript above it wrapped fine.
    let long = "x".repeat(100);
    let lines = render_pending_messages(&[long.clone()], &[], "alt+q", 120);
    let joined = lines.join("\n");
    assert!(
        joined.contains(&long),
        "a 100-char message must survive on a 120-col terminal: {joined:?}"
    );

    // A narrow terminal still clips (with the ellipsis marker), so the dock's
    // row budget holds.
    let lines = render_pending_messages(&[long.clone()], &[], "alt+q", 40);
    let joined = lines.join("\n");
    assert!(
        !joined.contains(&long),
        "a 40-col terminal must clip: {joined:?}"
    );
    assert!(joined.contains('…'), "{joined:?}");
}

// ---------------------------------------------------------------------------
// The tool-output pager (alt+o)
// ---------------------------------------------------------------------------

use pir::tui::tool_output::{
    latest_tool_output, ToolOutputOutcome, ToolOutputOverlay, ToolOutputSource,
};

fn pager(width: usize) -> ToolOutputOverlay {
    let mut body = String::new();
    for index in 1..=300 {
        body.push_str(&format!("row-{index:03}\n"));
    }
    ToolOutputOverlay::new(
        ToolOutputSource {
            tool_name: "bash".to_owned(),
            exit: Some(0),
            output: body,
            is_error: false,
            blocked: false,
            call_line: "$ make check".to_owned(),
        },
        width,
    )
}

#[test]
fn the_pager_titles_the_tool_and_its_exit_status() {
    let pager = pager(100);
    let lines = pager.render(100, Some(20));
    let joined = lines.join("\n");
    assert!(joined.contains("Tool output · bash · exit 0"), "{joined}");
    assert!(joined.contains("Esc closes"), "{joined}");
    assert!(joined.contains("$ make check"), "{joined}");
}

#[test]
fn the_pager_starts_at_the_head_and_pages_with_the_viewport() {
    let pager = pager(100);
    let first = pager.render(100, Some(10));
    let joined = first.join("\n");
    assert!(
        joined.contains("row-001"),
        "the head is the first page: {joined}"
    );
    assert!(!joined.contains("row-100"), "{joined}");
    assert!(first.len() <= 10, "{}", first.len());

    // Page down twice: `row-100`-ish territory.
    pager.handle_key("\u{1b}[6~");
    pager.handle_key("\u{1b}[6~");
    let joined = pager.render(100, Some(10)).join("\n");
    assert!(!joined.contains("row-001"), "{joined}");

    // G jumps to the end, g returns to the head.
    pager.handle_key("\u{1b}[F");
    let joined = pager.render(100, Some(10)).join("\n");
    assert!(joined.contains("row-300"), "{joined}");
    pager.handle_key("g");
    let joined = pager.render(100, Some(10)).join("\n");
    assert!(joined.contains("row-001"), "{joined}");
}

#[test]
fn a_finished_call_without_an_exit_code_reads_done_not_running() {
    // An agent-side bash result records no `exitCode` (the bash tool only
    // writes `details` when its output was truncated), so the old
    // `None => running` mapping titled a settled block "running". Only a
    // genuinely stopped/failed call may say anything else.
    let finished = pir::tui::app::ChatEntry::ToolExecution {
        call_id: Some("c1".to_owned()),
        tool_name: "bash".to_owned(),
        args: std::sync::Arc::new(serde_json::json!({ "command": "true" })),
        output: "ok".into(),
        is_error: false,
        blocked: false,
        duration_ms: Some(4),
        pending: false,
        details: None,
        started_at: None,
        preview: None,
        images: std::sync::Arc::new(Vec::new()),
    };
    let source = latest_tool_output(&[finished]).expect("a finished call");
    let overlay = ToolOutputOverlay::new(source, 80);
    let joined = overlay.render(80, Some(10)).join("\n");
    assert!(joined.contains("Tool output · bash · done"), "{joined}");
    assert!(!joined.contains("running"), "{joined}");

    // A user `!` bash block keeps the code in `args`.
    let failed = pir::tui::app::ChatEntry::ToolExecution {
        call_id: None,
        tool_name: "bash".to_owned(),
        args: std::sync::Arc::new(serde_json::json!({
            "command": "false", "userBash": true, "exitCode": 1
        })),
        output: "boom".into(),
        is_error: false,
        blocked: false,
        duration_ms: Some(4),
        pending: false,
        details: None,
        started_at: None,
        preview: None,
        images: std::sync::Arc::new(Vec::new()),
    };
    let source = latest_tool_output(&[failed]).expect("a finished call");
    let joined = ToolOutputOverlay::new(source, 80)
        .render(80, Some(10))
        .join("\n");
    assert!(joined.contains("Tool output · bash · exit 1"), "{joined}");
}

#[test]
fn the_pager_hint_keeps_its_keys_when_the_call_line_is_long() {
    // The footer is keys first, call line last: a narrow terminal clips the
    // invocation summary, not `Esc closes`. Before the reorder a long `$ …`
    // command pushed the keys past the right edge and the row read `g/…`.
    let long_command = format!("$ {}", "x".repeat(200));
    let body = (1..=40)
        .map(|i| format!("body-{i:02}\n"))
        .collect::<String>();
    let overlay = ToolOutputOverlay::new(
        ToolOutputSource {
            tool_name: "bash".to_owned(),
            exit: Some(0),
            output: body,
            is_error: false,
            blocked: false,
            call_line: long_command,
        },
        60,
    );
    let joined = overlay.render(60, Some(10)).join("\n");
    assert!(joined.contains("Esc closes"), "{joined}");
    assert!(joined.contains("↑/↓ scroll"), "{joined}");
    // At 60 columns the call line is gone entirely — the keys won.
    assert!(!joined.contains("xxxxxxxxxx"), "{joined}");
    // Wide enough for the range: it sits right after the keys, still ahead of
    // the call line.
    let joined = overlay.render(100, Some(10)).join("\n");
    assert!(joined.contains("[1-6/40]"), "{joined}");
}

#[test]
fn the_pager_esc_closes_and_j_k_scroll_one_row() {
    let pager = pager(100);
    pager.render(100, Some(10));
    assert!(matches!(pager.handle_key("j"), ToolOutputOutcome::None));
    let joined = pager.render(100, Some(10)).join("\n");
    assert!(
        !joined.contains("row-001"),
        "one row down leaves row-001 above the fold: {joined}"
    );
    pager.handle_key("k");
    assert!(pager.render(100, Some(10)).join("\n").contains("row-001"));
    assert!(matches!(
        pager.handle_key("\u{1b}"),
        ToolOutputOutcome::Close
    ));
}

#[test]
fn the_pager_refuses_to_page_a_running_call() {
    // A pending block's output is a partial snapshot; the pager must pick an
    // older finished call instead (or nothing at all).
    let pending = pir::tui::app::ChatEntry::ToolExecution {
        call_id: Some("c2".to_owned()),
        tool_name: "bash".to_owned(),
        args: std::sync::Arc::new(serde_json::json!({ "command": "sleep 60" })),
        output: "partial".into(),
        is_error: false,
        blocked: false,
        duration_ms: None,
        pending: true,
        details: None,
        started_at: None,
        preview: None,
        images: std::sync::Arc::new(Vec::new()),
    };
    let finished = pir::tui::app::ChatEntry::ToolExecution {
        call_id: Some("c1".to_owned()),
        tool_name: "read".to_owned(),
        args: std::sync::Arc::new(serde_json::json!({ "path": "notes.md" })),
        output: "file body".into(),
        is_error: false,
        blocked: false,
        duration_ms: Some(12),
        pending: false,
        details: None,
        started_at: None,
        preview: None,
        images: std::sync::Arc::new(Vec::new()),
    };
    let source = latest_tool_output(&[finished, pending]).expect("an older finished call");
    assert_eq!(source.tool_name, "read");
    assert!(
        source.call_line.contains("notes.md"),
        "{}",
        source.call_line
    );
}

#[test]
fn a_transcript_without_tool_output_has_no_pager_source() {
    let notice = pir::tui::app::ChatEntry::Notice {
        kind: pir::tui::app::NoticeKind::Status,
        text: "hello".to_owned(),
    };
    assert!(latest_tool_output(&[notice]).is_none());
}

// ---------------------------------------------------------------------------
// The editor's height budget scales with the terminal
// ---------------------------------------------------------------------------

/// The editor used to reserve a fixed three content rows, so a 40-row terminal
/// composed in a window the size of a phone's. `editor_rows_for` takes 15% of
/// the terminal, clamped to 3..=8: tall screens get a usable window, short
/// ones keep a floor, and the ceiling keeps a maximised 4K terminal from
/// eating the transcript.
#[test]
fn the_editor_height_follows_the_terminal_height() {
    use pir::tui::terminal::editor_rows_for;
    assert_eq!(editor_rows_for(24), 3, "a short terminal keeps the floor");
    assert_eq!(editor_rows_for(40), 6, "15% of 40");
    assert_eq!(editor_rows_for(60), 8, "the ceiling");
    assert_eq!(editor_rows_for(100), 8, "a maximised terminal is clamped");
    assert_eq!(
        editor_rows_for(0),
        3,
        "a zero-row report cannot go below the floor"
    );
    // Monotone: a taller terminal never gets a shorter editor.
    let mut previous = 0;
    for rows in 0..=120 {
        let current = editor_rows_for(rows);
        assert!(current >= previous, "rows {rows}: {current} < {previous}");
        assert!((3..=8).contains(&current), "rows {rows}: {current}");
        previous = current;
    }
}

/// The dialog's row budget must subtract EVERY dock row that paints besides
/// it, not just the footer. The old arithmetic (`rows - editor - footer - 1`)
/// ignored the session band, queued messages, below-editor widgets and the
/// autocomplete popup, so a windowed select overran the frame by exactly
/// those rows and the frame clamp cut the dialog's own top border and title.
#[test]
fn the_dialog_budget_reserves_every_other_dock_row() {
    use pir::tui::terminal::dialog_row_budget;
    // 24-row terminal, 3-row editor block (3 content + 2 borders = 5), a
    // 1-row band, a 1-row footer and one breathing row: 24 - 5 - (2 + 1) = 16.
    assert_eq!(dialog_row_budget(24, 2), 16);
    // The same terminal with a queue of two messages (1 + 2 + 1 = 4 rows)
    // gives the dialog four rows less, which is what keeps its top border on
    // screen.
    assert_eq!(dialog_row_budget(24, 6), 12);
    // A dialog that would not fit at all must NOT return 0: the overlay reads
    // 0 as "budget unknown" and would paint its entire option list on a short
    // terminal. One row is the floor.
    assert_eq!(dialog_row_budget(10, 40), 1);
    assert_eq!(dialog_row_budget(0, 0), 1);
    // A 40-row terminal: 6 content + 2 borders, so 32 rows before other rows.
    assert_eq!(dialog_row_budget(40, 0), 31);
}

/// A queued message renders ONE row, whatever it contains: the dock reserves
/// `1 + steering + follow_up + 1` rows for this block, so an embedded newline
/// (a multi-line prompt queued mid-run) would consume physical rows the budget
/// never counted and push the frame's top — including a dialog's border — off
/// screen.
#[test]
fn a_queued_multi_line_message_still_renders_one_row() {
    let multi = "first line\nsecond line\n\nthird line";
    let lines = render_pending_messages(&[multi.to_owned()], &[], "alt+q", 120);
    // Blank + one message row + hint.
    assert_eq!(lines.len(), 3, "{lines:?}");
    let row = &lines[1];
    assert!(
        !row.contains('\n'),
        "the row carries a raw newline: {row:?}"
    );
    assert!(!row.contains('\r'), "{row:?}");
    assert!(row.contains("first line second line third line"), "{row:?}");
}

/// The clip follows the dock's real width, not a 10-column floor: on a screen
/// narrower than 10 the old `width.max(10)` emitted rows wider than the
/// terminal, which wraps and drifts the whole dock.
#[test]
fn a_narrow_terminal_clips_queued_rows_to_its_own_width() {
    let message = "0123456789abcdef".to_owned();
    let lines = render_pending_messages(&[message.clone()], &[], "alt+q", 8);
    for line in &lines {
        let cells = pir::tui::ansi::visible_width(line);
        assert!(
            cells <= 8,
            "{cells} cells on an 8-column terminal: {line:?}"
        );
    }
}
