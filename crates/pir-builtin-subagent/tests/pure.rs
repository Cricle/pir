use pir_builtin_subagent::*;
use serde_json::json;

#[test]
fn frontmatter_parses_name_description_tools_and_model() {
    let text =
        "---\nname: scout\ndescription: looks\ntools: read, bash\nmodel: p/m\n---\nbody here\n";
    let parsed = parse_agent_markdown(text).expect("frontmatter");
    assert_eq!(parsed.name.as_deref(), Some("scout"));
    assert_eq!(parsed.description.as_deref(), Some("looks"));
    assert_eq!(
        parsed.tools,
        Some(vec!["read".to_owned(), "bash".to_owned()])
    );
    assert_eq!(parsed.model.as_deref(), Some("p/m"));
    assert_eq!(parsed.body, "body here\n");
}

#[test]
fn frontmatter_rules_reject_incomplete_documents() {
    assert!(split_frontmatter("no frontmatter").is_none());
    assert!(parse_agent_markdown("---\nname: only\n---\nbody").is_none());
    // BOM and CRLF are both tolerated.
    let text = "\u{feff}---\r\nname: a\r\ndescription: d\r\n---\r\nb";
    assert!(parse_agent_markdown(text).is_some());
}

/// rv-subagent P3: one fence rule for agents and skills. The closing fence is
/// any line whose `trim()` is `---`, so an indented or trailing-space fence —
/// already accepted by `pir-core`'s skills parser — must not silently skip a
/// valid agent file. Byte offsets still have to agree, including for CRLF and
/// multibyte frontmatter.
#[test]
fn frontmatter_fence_rule_matches_the_skills_parser() {
    // Trailing space on the closing fence.
    let trailing = "---\nname: a\ndescription: d\n--- \nbody\n";
    let (yaml, body) = split_frontmatter(trailing).expect("trailing-space fence");
    assert_eq!(yaml, "name: a\ndescription: d\n");
    assert_eq!(body, "body\n");
    assert!(parse_agent_markdown(trailing).is_some());

    // Indented closing fence, CRLF line endings.
    let indented = "---\r\nname: a\r\ndescription: d\r\n  ---  \r\nbody\r\n";
    let (yaml, body) = split_frontmatter(indented).expect("indented fence");
    assert_eq!(yaml, "name: a\r\ndescription: d\r\n");
    assert_eq!(body, "body\r\n");

    // The last frontmatter line is multibyte: offsets must stay on char
    // boundaries (a byte-counting close would slice through 描述).
    let multibyte = "---\nname: demo\ndescription: 中文描述\n---\n正文\n";
    let (yaml, body) = split_frontmatter(multibyte).expect("multibyte");
    assert_eq!(yaml, "name: demo\ndescription: 中文描述\n");
    assert_eq!(body, "正文\n");

    // An opening fence with no closing one is not a frontmatter block, and a
    // bare `---` with no line terminator cannot open one.
    assert!(split_frontmatter("---\nname: demo\n").is_none());
    assert!(split_frontmatter("---").is_none());
}

#[test]
fn tool_lists_accept_both_yaml_spellings() {
    let string = serde_yaml::from_str("read, bash").expect("yaml");
    let seq = serde_yaml::from_str("[read, bash]").expect("yaml");
    assert_eq!(
        parse_tool_list(&string),
        Some(vec!["read".into(), "bash".into()])
    );
    assert_eq!(
        parse_tool_list(&seq),
        Some(vec!["read".into(), "bash".into()])
    );
    let malformed = serde_yaml::from_str("3").expect("yaml");
    assert_eq!(parse_tool_list(&malformed), None);
}

#[test]
fn an_explicit_empty_tool_list_means_no_tools() {
    // `tools: []` / `tools: ""` are the least-privilege contract the host
    // applies as `--no-tools`; collapsing them into `None` ("use the default
    // set") silently handed the child the FULL toolset.
    let seq = serde_yaml::from_str("[]").expect("yaml");
    assert_eq!(parse_tool_list(&seq), Some(Vec::new()));
    let string = serde_yaml::from_str("\"\"").expect("yaml");
    assert_eq!(parse_tool_list(&string), Some(Vec::new()));
    let blank = serde_yaml::from_str("\"  \"").expect("yaml");
    assert_eq!(parse_tool_list(&blank), Some(Vec::new()));

    // End to end through the markdown frontmatter, both spellings.
    for tools in ["[]", "\"\""] {
        let text = format!("---\nname: a\ndescription: d\ntools: {tools}\n---\nbody");
        let parsed = parse_agent_markdown(&text).expect("frontmatter");
        assert_eq!(
            parsed.tools,
            Some(Vec::new()),
            "`tools: {tools}` must declare zero tools"
        );
        let agents = builtin_agents_from(&[text.as_str()]);
        assert_eq!(agents[0].tools, Some(Vec::new()));
    }

    // The key being ABSENT still means "the host's default set".
    let text = "---\nname: a\ndescription: d\n---\nbody";
    assert_eq!(parse_agent_markdown(text).expect("frontmatter").tools, None);
}

#[test]
fn failure_classification_covers_truncation_and_stderr() {
    let mut result = SingleResult::failed("a", "t", "boom".to_owned(), None);
    assert!(is_failed(&result));
    assert_eq!(result_output(&result), "boom");

    result = SingleResult::placeholder("a", "t");
    assert!(result.pending);
    assert!(!is_failed(&result));

    let mut length = SingleResult::placeholder("a", "t");
    length.pending = false;
    length.stop_reason = Some("length".to_owned());
    assert!(is_failed(&length), "truncated output is not a success");
}

#[test]
fn final_output_is_the_last_assistant_text() {
    let messages = vec![
        json!({"role": "assistant", "content": [{"type": "text", "text": "first"}]}),
        json!({"role": "user", "content": [{"type": "text", "text": "ignored"}]}),
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "x"},
            {"type": "text", "text": "second"}
        ]}),
    ];
    assert_eq!(get_final_output(&messages).as_deref(), Some("second"));
    assert_eq!(get_final_output(&[]), None);
}

#[test]
fn bounded_transcript_drops_thinking_and_tool_result_internals() {
    let messages = vec![
        json!({"role": "system", "content": [{"type": "text", "text": "sys"}]}),
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "secret"},
            {"type": "toolCall", "arguments": {"path": "a"}},
            {"type": "text", "text": "kept"}
        ]}),
        json!({"role": "toolResult", "content": [],
               "details": {"x": 1}, "structuredContent": {}, "nestedCalls": []}),
    ];
    let (retained, dropped) = bounded_messages_json(&messages);
    let rows = retained.as_array().expect("array");
    assert_eq!(dropped, 0);
    assert_eq!(rows.len(), 3);
    let assistant_blocks = rows[1]["content"].as_array().expect("blocks");
    assert!(assistant_blocks.iter().all(|b| b["type"] != "thinking"));
    assert!(rows[2].get("details").is_none());
    assert!(rows[2].get("nestedCalls").is_none());
}

#[test]
fn transcript_budget_drops_oldest_non_system_messages() {
    let mut messages = vec![json!({"role": "system", "content": [{"type": "text", "text": "s"}]})];
    for index in 0..40 {
        messages.push(json!({
            "role": "user",
            "content": [{"type": "text", "text": "x".repeat(8 * 1024)}],
            "index": index,
        }));
    }
    let (retained, dropped) = bounded_messages_json(&messages);
    let rows = retained.as_array().expect("array");
    assert!(dropped > 0, "the budget must actually trim");
    assert_eq!(rows[0]["role"], "system", "system message survives");
    assert!(rows.len() > 1, "the final message is never dropped");
}

#[test]
fn parallel_aggregate_counts_successes() {
    let mut ok = SingleResult::placeholder("a", "t");
    ok.pending = false;
    ok.messages = vec![json!({"role": "assistant",
        "content": [{"type": "text", "text": "done"}]})];
    let bad = SingleResult::failed("b", "t", "nope".to_owned(), None);
    let text = aggregate_parallel_text(&[ok, bad]);
    assert!(text.starts_with("Parallel: 1/2 succeeded"));
    assert!(text.contains("### [a] completed"));
    assert!(text.contains("### [b] failed (error)"));
    // The upstream summaries format separates blocks with a horizontal rule;
    // a plain blank line was an unnoticed deviation in this crate.
    assert!(text.contains("\n\n---\n\n"), "{text}");
}

#[test]
fn chain_helpers_substitute_the_previous_placeholder() {
    assert_eq!(apply_previous("do {previous}", "x"), "do x");
    assert_eq!(apply_previous("no placeholder", "x"), "no placeholder");
    assert_eq!(
        results_by_agent(&[
            SingleResult::placeholder("a", "t"),
            SingleResult::placeholder("a", "u")
        ])
        .get("a")
        .copied(),
        Some(2)
    );
}

#[test]
fn truncation_is_utf8_safe() {
    let long = "é".repeat(PER_TASK_OUTPUT_CAP);
    let cut = truncate_parallel_output(&long);
    assert!(cut.len() <= PER_TASK_OUTPUT_CAP + 200);
    assert!(cut.contains("Output truncated"));
    assert_eq!(truncate_parallel_output("short"), "short");
}

#[test]
fn plugin_identity() {}

/// Serialized size of a retained transcript as the budget loop accounts for
/// it: the messages plus one separator between each pair.
fn retained_budget_bytes(retained: &serde_json::Value) -> usize {
    let rows = retained.as_array().expect("array");
    let message_bytes: usize = rows
        .iter()
        .map(|row| {
            serde_json::to_string(row)
                .map(|text| text.len())
                .unwrap_or(0)
        })
        .sum();
    message_bytes + rows.len().saturating_sub(1)
}

/// M12: the trim loop must actually bring the transcript UNDER the budget.
///
/// The pre-fix guard compared `retained.len() - dropped` while `retained` was
/// already shrinking by every removal, so each drop was subtracted twice and
/// the loop quit after roughly half the needed removals — leaving the details
/// payload well above `PER_TASK_OUTPUT_CAP` whenever the transcript was long.
#[test]
fn budget_trim_brings_a_long_transcript_under_the_cap() {
    use pir_builtin_subagent::{bounded_messages_json, PER_TASK_OUTPUT_CAP};
    let mut messages = vec![json!({"role": "system", "content": [{"type": "text", "text": "s"}]})];
    for index in 0..40 {
        // Non-final text is capped to 8 KiB, so 40 of them are ~320 KiB: the
        // loop has to remove most of them.
        messages.push(json!({
            "role": "user",
            "content": [{"type": "text", "text": "x".repeat(8 * 1024)}],
            "index": index,
        }));
    }
    let (retained, dropped) = bounded_messages_json(&messages);
    let rows = retained.as_array().expect("array");
    assert_eq!(rows[0]["role"], "system", "system message survives");
    assert_eq!(
        rows.len(),
        41 - dropped,
        "every reported drop removed exactly one message"
    );
    assert!(
        retired_within_budget(&retained, PER_TASK_OUTPUT_CAP),
        "the retained transcript is {} bytes, over the {PER_TASK_OUTPUT_CAP}-byte cap:          {dropped} messages dropped, {} retained",
        retained_budget_bytes(&retained),
        rows.len()
    );
}

fn retired_within_budget(retained: &serde_json::Value, cap: usize) -> bool {
    let rows = retained.as_array().expect("array");
    rows.len() == 1 || retained_budget_bytes(retained) <= cap
}

/// M12: the final message is NEVER dropped by the budget loop.
///
/// rv-subagent P2: never dropping is not the same as unbounded. The final
/// message's text block is capped at `FINAL_MESSAGE_TEXT_CAP` with a marker
/// naming how much was omitted, so a one-element tail slice (every live
/// partial and the settled `details`) still has an absolute bound.
#[test]
fn budget_trim_never_drops_the_final_message_but_caps_its_text() {
    use pir_builtin_subagent::{
        bounded_messages_json, FINAL_MESSAGE_TEXT_CAP, PER_TASK_OUTPUT_CAP,
    };
    let huge = "y".repeat(FINAL_MESSAGE_TEXT_CAP * 2);
    let messages = vec![
        json!({"role": "system", "content": [{"type": "text", "text": "s"}]}),
        json!({"role": "assistant", "content": [{"type": "text", "text": huge}]}),
    ];
    let (retained, dropped) = bounded_messages_json(&messages);
    let rows = retained.as_array().expect("array");
    assert_eq!(rows.len(), 2, "nothing was dropped: {rows:#?}");
    assert_eq!(dropped, 0, "the final message is never dropped");
    assert_eq!(rows[1]["role"], "assistant");
    let text = rows[1]["content"][0]["text"]
        .as_str()
        .expect("final text is a string");
    assert!(
        text.contains("characters omitted"),
        "an over-cap final text must say it was cut: {}",
        &text[text.len().saturating_sub(200)..]
    );
    // The head is 50 KiB chars; the marker adds the omitted count + reason.
    assert!(
        text.chars().count() <= FINAL_MESSAGE_TEXT_CAP + 256,
        "the final text still carries {} chars",
        text.chars().count()
    );
    // The whole retained payload is bounded too, not just the one string.
    assert!(
        retained_budget_bytes(&retained) <= PER_TASK_OUTPUT_CAP + 1024,
        "the retained payload is {} bytes",
        retained_budget_bytes(&retained)
    );
}

/// A final message whose text fits keeps its exact bytes (the cap must not
/// rewrite, trim or re-encode short answers).
#[test]
fn final_message_under_the_cap_is_unchanged() {
    use pir_builtin_subagent::bounded_messages_json;
    let messages = vec![json!({"role": "assistant",
        "content": [{"type": "text", "text": "FINAL ANSWER"}]})];
    let (retained, dropped) = bounded_messages_json(&messages);
    assert_eq!(dropped, 0);
    assert_eq!(
        retained[0]["content"][0]["text"].as_str(),
        Some("FINAL ANSWER")
    );
}
