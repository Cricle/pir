use super::*;

/// Find the first successful shell-command result that can satisfy the active
/// contract, returning its tool-call id. This is deliberately domain-neutral:
/// it checks tool facts only (call/result pairing, tool name, error flag, exit
/// code), never the command's meaning or an artifact format. It mirrors
/// `compaction::evidence`'s rules.
///
/// `baseline` holds call-id hashes that already existed when the plan was
/// approved. Those results can never satisfy the contract, so the gate does
/// not depend on a `PLAN APPROVED` text marker that compaction may erase.
pub(super) fn verification_evidence_passed(
    payload: &Value,
    declared: &[String],
    baseline: &[u64],
    judge_agent: &str,
) -> Option<String> {
    let messages = payload
        .pointer("/context/llmMessages")
        .and_then(Value::as_array)?;
    // Map tool call id -> (shell tool name, declared command argument). Mirrors
    // compaction::evidence so the strict path can compare exact commands.
    // While scanning, remember the last call that could change the workspace:
    // evidence only counts if it runs after every mutation, or a model could
    // verify and then edit the delivered code.
    let mut shell_calls: HashMap<String, Option<String>> = HashMap::new();
    let mut last_mutation: Option<usize> = None;
    for (index, message) in messages.iter().enumerate() {
        let Some(assistant) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in assistant {
            if block.get("type").and_then(Value::as_str) != Some("toolCall") {
                continue;
            }
            let name = block
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if matches!(name, "bash" | "shell" | "powershell" | "sh") {
                let command = block
                    .get("arguments")
                    .and_then(|args| args.get("command"))
                    .and_then(Value::as_str);
                // A non-declared shell command is NOT a workspace mutation
                // here. This gate cannot tell a read-only run (`ls`, `cat`,
                // `python -m unittest -v`) from a mutating one, and treating
                // every one as a mutation erased an already-passed check
                // whenever the model ran anything else afterwards (measured:
                // the exact `python -m unittest` exited 0, then the
                // user-requested `python -m unittest -v` turned an honest,
                // green run UNVERIFIED). Explicit write tools and non-judge
                // worker delegations below remain mutations: those are the
                // workspace changes the evidence must cover.
                if let Some(id) = block.get("id").and_then(Value::as_str) {
                    shell_calls.insert(id.to_owned(), command.map(str::to_owned));
                }
                continue;
            }
            if matches!(name, "write" | "edit" | "apply_patch") {
                last_mutation = Some(index);
                continue;
            }
            if name == "subagent" {
                let agents = block
                    .get("arguments")
                    .map(subagent_agents)
                    .unwrap_or_default();
                if pir_builtin_mode::has_worker_other_than(&agents, judge_agent) {
                    last_mutation = Some(index);
                }
            }
        }
    }
    messages.iter().enumerate().find_map(|(position, result)| {
        if last_mutation.is_some_and(|mutation| mutation > position) {
            return None;
        }
        let call_id = result
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if call_id.is_empty() {
            return None;
        }
        // A call that predates approval is investigation evidence, not
        // execution evidence.
        if baseline.contains(&journal::call_id_hash(call_id)) {
            return None;
        }
        let tool_name = result
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let paired = shell_calls.get(call_id);
        let is_shell =
            paired.is_some() || matches!(tool_name, "bash" | "shell" | "powershell" | "sh");
        if !is_shell || result.get("isError").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        // Strict contract: the executed command must equal one of the declared
        // commands verbatim (trim only). No substring or shell-semantic parsing.
        let actual = paired
            .and_then(|entry| entry.as_deref())
            .or_else(|| result.pointer("/details/command").and_then(Value::as_str))
            .map(str::trim)?;
        if !declared.iter().any(|expected| expected.trim() == actual) {
            return None;
        }
        // Explicit non-zero exit code anywhere in details -> fail.
        if result
            .pointer("/details/exitCode")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
        {
            return None;
        }
        let text = text_content(result.get("content"));
        let lower = text.to_ascii_lowercase();
        for marker in ["command failed", "command aborted", "command timed out"] {
            if lower.contains(marker) {
                return None;
            }
        }
        let has_status = lower.contains("command exited with code ");
        let ok = if has_status {
            lower.contains("command exited with code 0")
        } else {
            !text.trim().is_empty()
        };
        ok.then(|| call_id.to_owned())
    })
}

/// Whether the transcript shows a declared check FAILING before a write, and
/// the contract then passing.
///
/// Measured on a live `pir print --check "cat absent.txt"`: the model created
/// the missing file and re-ran the check, so the gate legitimately saw exit 0.
/// The gate is domain-neutral and cannot know whether `absent.txt` was the
/// work product or a fabricated input, so it keeps the pass and reports the
/// shape instead.
///
/// Two independent triggers, because the failure can be in either place:
///
/// - `failed_earlier`: a previous settle already gated this contract, so the
///   check did not pass the first time. The earlier failed RESULT is gone by
///   now (each settle gets its own projection), so this flag is the only
///   trace of it.
/// - A failed declared-command result still IN this projection.
///
/// Either one, plus a workspace write before the passing result, is the shape.
pub(super) fn workspace_writes_after_failure(
    payload: &Value,
    declared: &[String],
    passed_call: &str,
    failed_earlier: bool,
) -> bool {
    let Some(messages) = payload
        .pointer("/context/llmMessages")
        .and_then(Value::as_array)
    else {
        return false;
    };
    // Position of the successful call that settled the contract; a write and a
    // failure only count if they landed BEFORE that result.
    let Some(passed_at) = messages
        .iter()
        .position(|message| message.get("toolCallId").and_then(Value::as_str) == Some(passed_call))
    else {
        return false;
    };
    let before = &messages[..passed_at];
    // The command each call id asked for, from the assistant's `toolCall`
    // block: a real bash RESULT carries no `details.command` (only the
    // truncation branch sets `details`), so the command cannot be read there.
    let mut shell_calls: HashMap<&str, &str> = HashMap::new();
    for message in before {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("toolCall")
                || !matches!(
                    block.get("name").and_then(Value::as_str),
                    Some("bash" | "shell" | "powershell" | "sh")
                )
            {
                continue;
            }
            let (Some(id), Some(command)) = (
                block.get("id").and_then(Value::as_str),
                block
                    .get("arguments")
                    .and_then(|args| args.get("command"))
                    .and_then(Value::as_str),
            ) else {
                continue;
            };
            if declared.iter().any(|d| d.trim() == command.trim()) {
                shell_calls.insert(id, command.trim());
            }
        }
    }
    let failed_in_projection = before.iter().any(|message| {
        let Some(id) = message.get("toolCallId").and_then(Value::as_str) else {
            return false;
        };
        if !shell_calls.contains_key(id) {
            return false;
        }
        let lower = text_content(message.get("content")).to_ascii_lowercase();
        message
            .pointer("/details/exitCode")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
            || message.get("isError").and_then(Value::as_bool) == Some(true)
            || (lower.contains("command exited with code ")
                && !lower.contains("command exited with code 0"))
    });
    if !(failed_earlier || failed_in_projection) {
        return false;
    }
    before.iter().any(message_names_a_workspace_write)
}

/// Whether one transcript message is a `write` / `edit` / `apply_patch`
/// tool call. Reads the assistant's `toolCall` block: the RESULT carries only
/// the paired id, never the tool name.
pub(super) fn message_names_a_workspace_write(message: &Value) -> bool {
    let Some(blocks) = message.get("content").and_then(Value::as_array) else {
        return false;
    };
    blocks.iter().any(|block| {
        block.get("type").and_then(Value::as_str) == Some("toolCall")
            && matches!(
                block.get("name").and_then(Value::as_str),
                Some("write" | "edit" | "apply_patch")
            )
    })
}

/// The note for a pass that only arrived after an earlier failed attempt plus
/// workspace writes.
pub(super) fn manufactured_note() -> Option<String> {
    Some(
        concat!(
            "VERIFIED WITH WRITES: this check already failed once in this run, and ",
            "workspace writes landed before it finally passed. That is what a real fix ",
            "looks like — and also what fabricating the check's input looks like. ",
            "Confirm the written files are the task's work, not a manufactured pass."
        )
        .to_owned(),
    )
}

/// Whether the worker tool result for `call_id` failed or was aborted. Used by
/// the foreman gate so a failed worker cannot be followed by a reviewer PASS
/// that lets the run settle as verified. Reads only generic tool-result facts.
///
/// Three failure signals a background worker actually produces, none of which
/// is the entry-level `isError`:
///
/// * `details.status == "error"` on the `backgroundToolResult` notice
///   (`agent_session::background` builds it from the slot's `is_error`); the
///   synchronous shell this replaced is always `ToolResult::ok`, so the
///   `isError` check below is dead for background calls and this field is the
///   one that carries the failure.
/// * `exitCode != 0`, `stopReason`, `stderr`, `errorMessage` on the child
///   result, the per-child facts.
/// * A refusal that never ran a child at all: `subagent`'s parameter and trust
///   gates answer `ok` with an *empty* `results` array, which used to read as
///   "the worker ran fine" and let a later reviewer PASS verify work nobody
///   did. An empty child list on a call that was admitted is not a success.
pub(super) fn worker_failed(payload: &Value, call_id: &str) -> bool {
    let Some(result) = subagent_result(payload, call_id) else {
        return false;
    };
    if result.is_error {
        return true;
    }
    if result
        .status
        .is_some_and(|status| !status.eq_ignore_ascii_case("ok"))
    {
        return true;
    }
    let results = result.results;
    if let Some(results) = results {
        // A `subagent` call that was admitted with a child list but produced
        // none ran nothing: a parameter/trust refusal. Absence of work is not
        // success, and the gate must not let a reviewer certify it.
        if results.is_empty() {
            return true;
        }
        return results.iter().any(|entry| {
            // Reviewers inside a shared call are not the worker.
            if entry.get("agent").and_then(Value::as_str) == Some("reviewer") {
                return false;
            }
            entry
                .get("exitCode")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
                || matches!(
                    entry.get("stopReason").and_then(Value::as_str),
                    Some("error" | "aborted" | "length")
                )
                || entry.get("stderr").is_some_and(|v| !v.is_null())
                || entry.get("errorMessage").is_some_and(|v| !v.is_null())
        });
    }
    // No structured details: fall back to the result's failure text.
    // `content` is already re-rooted for a background entry.
    let text = text_content(result.content).to_ascii_lowercase();
    text.contains("subagent was aborted")
        || text.contains("agent error:")
        || text.contains("agent aborted:")
        || text.contains("invalid parameters")
        || text.contains("require approval before running")
}

/// A `subagent` result normalized across its two payload shapes.
pub(super) struct SubagentResult<'a> {
    /// The entry's `isError`, read from whichever depth this shape puts it at.
    ///
    /// A projected `contextEntries` element wraps a message as
    /// `{sourceEntry, messages}`, so the flag lives at
    /// `/sourceEntry/message/isError`; only the `llmMessages` projection keeps
    /// it at the top. Reading just the wrapper silently missed every entry
    /// from the authoritative shape.
    pub(super) is_error: bool,
    /// The per-agent results, when the entry carries any.
    pub(super) results: Option<&'a [Value]>,
    /// The background notice's `details.status` (`ok` / `error`), the only
    /// failure flag a background call actually has.
    pub(super) status: Option<&'a str>,
    /// The model-facing text, already re-rooted for a background entry.
    pub(super) content: Option<&'a Value>,
}

/// Whether this transcript entry is the `subagent` result for `call_id`.
///
/// A `subagent` call runs in the background by default, so the synchronous
/// `toolResult` keyed by `toolCallId` is only a shell; the real result arrives
/// as a `backgroundToolResult` custom message keyed by `details.callId`. Both
/// name the same call and both are recognized.
///
/// A projected `contextEntries` element wraps a persisted entry as
/// `{sourceEntry, messages}`, where a message entry's real fields live under
/// `sourceEntry.message.*` — so the tool name and call id are read from there
/// too, not only from the `details` shapes.
pub(super) fn subagent_result_names(message: &Value, call_id: &str) -> bool {
    let tool = message
        .pointer("/details/toolName")
        .or_else(|| message.get("toolName"))
        .or_else(|| message.pointer("/sourceEntry/details/toolName"))
        .or_else(|| message.pointer("/sourceEntry/message/toolName"))
        .and_then(Value::as_str);
    if tool != Some("subagent") {
        return false;
    }
    message.get("toolCallId").and_then(Value::as_str) == Some(call_id)
        || message.pointer("/details/callId").and_then(Value::as_str) == Some(call_id)
        || message
            .pointer("/sourceEntry/details/callId")
            .and_then(Value::as_str)
            == Some(call_id)
        || message
            .pointer("/sourceEntry/message/toolCallId")
            .and_then(Value::as_str)
            == Some(call_id)
}

/// Whether the reviewer tool result matching `call_id` is a non-error PASS.
///
/// See [`subagent_result`] for why both the synchronous shell and the
/// background `custom_message` must be considered: with the shell alone the
/// gate could never see a verdict and every foreman run settled `UNVERIFIED`.
pub(super) fn reviewer_passed(payload: &Value, call_id: &str) -> bool {
    judge_agent_passed(payload, call_id, "reviewer")
}

/// Whether the subagent result matching `call_id` carries a non-error PASS
/// from `agent`.
///
/// The evidence-spec path reads the judge's own verdict through this: a
/// submission is the integrator's report, not a replacement for the judge.
/// Before this was required, a successful reviewer call whose first line said
/// `FAIL` still let the model submit `pass` and settle Verified — the judge's
/// text was never consulted (state_2's `judge_succeeded` checks the row's
/// transport facts only).
pub(super) fn judge_agent_passed(payload: &Value, call_id: &str, agent: &str) -> bool {
    let Some(result) = subagent_result(payload, call_id) else {
        return false;
    };
    // A reviewer cannot certify a run from an errored call. The synchronous
    // shell is always `ok`, so this is the background notice's `status` in
    // practice; `is_error` covers the foreground shape and the message wrapper.
    if result.is_error
        || result
            .status
            .is_some_and(|status| !status.eq_ignore_ascii_case("ok"))
    {
        return false;
    }
    let text = match result.results {
        Some(results) => {
            let Some(reviewer) = results
                .iter()
                .rev()
                .find(|entry| entry.get("agent").and_then(Value::as_str) == Some(agent))
            else {
                return false;
            };
            if reviewer
                .get("exitCode")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
            {
                return false;
            }
            if matches!(
                reviewer.get("stopReason").and_then(Value::as_str),
                Some("error" | "aborted" | "length")
            ) || reviewer
                .get("stderr")
                .is_some_and(|stderr| !stderr.is_null())
            {
                return false;
            }
            match final_assistant_text(reviewer.get("messages")) {
                Some(text) => text,
                None => return false,
            }
        }
        // No structured details: the result's model-facing text is the only
        // evidence available. `content` is already re-rooted for a background
        // entry.
        None => text_content(result.content),
    };
    verdict_is_pass(&text)
}

/// Flatten a string-or-text-block content value.
pub(super) fn text_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The reviewer verdict contract: a structured JSON verdict wins; plain text
/// `PASS`/`FAIL` remains accepted for older/simple reviewers.
///
/// The JSON is only looked for on the **first line**, which is exactly what
/// the gate's own `FOREMAN GATE` text asks the reviewer for. Scanning the whole
/// message let a reviewer whose first line says `FAIL` and whose later prose
/// quotes the format example (`{"verdict":"PASS","evidence":"..."}`) — or an
/// embedded CI/tool result keyed `result`/`status` — be read as a pass.
pub(super) fn verdict_is_pass(text: &str) -> bool {
    if let Some(pass) = structured_verdict(text) {
        return pass;
    }
    let upper = text.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return false;
    }
    let first = upper.lines().next().unwrap_or_default();
    let first = first.trim_start_matches(|character: char| {
        character.is_whitespace() || matches!(character, '*' | '#' | '`' | '_' | '>' | '-')
    });
    // Only a leading PASS token counts. A whole-text "contains PASS" fallback
    // made "the review would not pass" read as a successful verification.
    if !matches!(
        first.split(|c: char| !c.is_ascii_alphanumeric()).next(),
        Some("PASS")
    ) {
        return false;
    }
    // The first line must be a CLEAN PASS verdict. Text like
    // "PASS criteria not met, verdict FAIL" starts with PASS but is a failure —
    // checking only whole-text "NOT PASS" missed it. Reject explicit verdict
    // reversals on the same line.
    //
    // The markers are matched as words, not substrings: `PASS: all criteria
    // met; no failures found` contains "FAIL" inside "failures" and was read
    // as a reversal. A word boundary keeps an evidence clause out of the
    // verdict while still catching the deliberate `verdict FAIL` /
    // `PASS criteria not met` shapes.
    !has_reversal_word(first)
}

/// Whether a first line that leads with `PASS` still contains a verdict
/// reversal, read as words rather than substrings.
///
/// `contains("FAIL")` read `PASS: all criteria met; no failures found` as a
/// failure. Splitting on non-alphanumeric characters keeps `failures` a single
/// word while `FAIL`, `NOT PASS`, `PASS criteria not met` and `verdict FAIL`
/// stay recognizable — the shapes this check exists for.
pub(super) fn has_reversal_word(first_line: &str) -> bool {
    let words: Vec<&str> = first_line
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let mut index = 0;
    while index < words.len() {
        let word = words[index];
        if word == "FAIL" || word == "VERDICT" {
            return true;
        }
        if word == "NOT" && words.get(index + 1) == Some(&"PASS") {
            return true;
        }
        // `PASS criteria not met` is the reversal; `PASS criteria met` (or
        // `PASS: criteria satisfied`) is an ordinary pass whose evidence
        // sentence happens to start with `criteria`. The marker needs its
        // negation to mean anything.
        if word == "PASS" && words.get(index + 1) == Some(&"CRITERIA") {
            let rest = &words[index + 2..];
            if rest
                .iter()
                .take(3)
                .any(|word| *word == "NOT" || *word == "UNMET" || *word == "FAILED")
            {
                return true;
            }
        }
        index += 1;
    }
    // `PASS?` and `PASS!` are doubts, not verdicts: punctuation survives the
    // split, so look at the raw line for them.
    first_line.contains("PASS?") || first_line.contains("PASS!")
}

/// Parse `{"verdict":"PASS"|"FAIL", ...}` from the reviewer's **first verdict
/// line**, optionally inside a Markdown fence.
///
/// Only the first line that is not a bare fence marker is examined. That keeps
/// a `FAIL` verdict from being overridden by JSON quoted further down the
/// message (a reviewer quoting the format example, or an embedded CI/tool
/// result) while still accepting the fenced shape the contract recommends:
///
/// ````text
/// ```json
/// {"verdict":"PASS","evidence":"…"}
/// ```
/// ````
///
/// A first line that merely starts with `PASS` and then contains `{` (e.g.
/// `PASS {not valid json`) is not a JSON verdict; it returns `None` so the
/// text rule decides.
pub(super) fn structured_verdict(text: &str) -> Option<bool> {
    let line = text
        .lines()
        .map(str::trim)
        .map(|line| {
            line.trim_start_matches(|character: char| {
                matches!(character, '*' | '#' | '`' | '_' | '>' | '-') || character.is_whitespace()
            })
        })
        .map(|line| line.trim_start_matches("json").trim())
        .find(|line| !line.is_empty())?;
    let start = line.find('{')?;
    let end = line.rfind('}')?;
    if end <= start {
        return None;
    }
    let value: Value = serde_json::from_str(&line[start..=end]).ok()?;
    let verdict = value.get("verdict")?.as_str()?.trim().to_ascii_uppercase();
    match verdict.as_str() {
        "PASS" => Some(true),
        "FAIL" => Some(false),
        _ => None,
    }
}

/// Parse the mandatory verification clause. Only a non-empty array of command
/// strings is accepted: free-form prose cannot be checked, so it would let a
/// model's claim substitute for evidence.
pub(super) fn parse_verification(input: Option<&Value>) -> Option<Verification> {
    let Value::Array(items) = input? else {
        return None;
    };
    let commands: Vec<String> = items
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .collect();
    if commands.is_empty() {
        None
    } else {
        Some(Verification(commands))
    }
}

pub(super) fn parse_plan_tasks(input: Option<&Value>) -> Vec<pir_builtin_mode::PlanTask> {
    let Some(items) = input.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let subject = item
                .as_str()
                .or_else(|| item.get("subject").and_then(Value::as_str))?
                .trim();
            if subject.is_empty() {
                return None;
            }
            // A submitted plan is a PLAN: every step starts open. Accepting a
            // `done` here let a model submit a plan that already claims its own
            // work finished, which the panel then showed as real progress.
            // Execution is what marks steps done, through `plan_step`.
            let mut task = pir_builtin_mode::PlanTask::new(index as u64 + 1, subject);
            task.acceptance = item
                .get("acceptance")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|acceptance| !acceptance.is_empty())
                .map(str::to_owned);
            Some(task)
        })
        .collect()
}

/// The first duplicated checklist subject, if any. Compared case-insensitively
/// after trimming: two rows a human cannot tell apart are not two steps.
pub(super) fn duplicate_task_subject(tasks: &[pir_builtin_mode::PlanTask]) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    for task in tasks {
        let key = task.subject.trim().to_ascii_lowercase();
        if !seen.insert(key) {
            return Some(task.subject.clone());
        }
    }
    None
}

/// [`vacuous_verification_command`] for a bare command string.
///
/// `/check set` takes one command, not a [`Verification`], and must apply the
/// same refusal: a user typing `true` would arm a gate that can never fail.
pub(super) fn vacuous_check_command(command: &str) -> Option<String> {
    vacuous_verification_command(&Verification(vec![command.to_owned()]))
}

/// An acceptance command that can never fail, so it can never verify anything.
///
/// The plan's verification is the one gate that turns "the model says it is
/// done" into evidence. A model that cannot think of a real check writes
/// `true` (or `:`, `exit 0`, an unconditional `echo`), and the gate then
/// reports VERIFIED without exercising the deliverable. Reject the known
/// vacuous shapes at submission; the user still approves the plan afterwards.
///
/// Deliberately syntactic and tiny: a full shell parser is out of scope, and
/// a false negative is harmless (the user sees the command in the panel).
pub(super) fn vacuous_verification_command(verification: &Verification) -> Option<String> {
    verification.commands().iter().find_map(|command| {
        // Compare the whole command after normalizing whitespace and shell
        // separators, so `true `, `true;`, `:`, and `exit 0` are all caught.
        let normalized: String = command
            .trim()
            .trim_end_matches([';', '&'])
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let lower = normalized.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "true"
                | ":"
                | "exit 0"
                | "exit 0 0"
                | "cmd /c exit 0"
                | "cmd /c exit /b 0"
                | "powershell -command exit 0"
                | "pwsh -command exit 0"
        )
        .then(|| command.trim().to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell_call(id: &str, command: &str) -> Value {
        serde_json::json!({
            "role": "assistant",
            "content": [
                {"type": "toolCall", "id": id, "name": "bash", "arguments": {"command": command}}
            ]
        })
    }

    fn tool_result(id: &str, text: &str) -> Value {
        serde_json::json!({
            "role": "toolResult",
            "toolCallId": id,
            "toolName": "bash",
            "content": [{"type": "text", "text": text}],
            "isError": false
        })
    }

    /// F3 P1: a read-only command after a successful declared check must not
    /// erase that check. Measured on a live run: the exact check exited 0,
    /// then the user-requested `python -m unittest -v` turned the run
    /// UNVERIFIED.
    #[test]
    fn a_later_non_declared_shell_does_not_invalidate_a_passed_check() {
        let declared = vec!["python -m unittest".to_owned()];
        let payload = serde_json::json!({
            "context": {"llmMessages": [
                shell_call("c1", "python -m unittest"),
                tool_result("c1", "command exited with code 0\n.. OK"),
                shell_call("c2", "python -m unittest -v"),
                tool_result("c2", "command exited with code 0\n.. OK"),
            ]}
        });
        assert_eq!(
            verification_evidence_passed(&payload, &declared, &[], "reviewer"),
            Some("c1".to_owned())
        );
    }

    /// The strict half is unchanged: a workspace WRITE after the check
    /// invalidates it (the model could verify and then edit the delivery).
    #[test]
    fn a_write_after_the_check_invalidates_it() {
        let declared = vec!["python -m unittest".to_owned()];
        let payload = serde_json::json!({
            "context": {"llmMessages": [
                shell_call("c1", "python -m unittest"),
                tool_result("c1", "command exited with code 0\n.. OK"),
                {"role": "assistant", "content": [
                    {"type": "toolCall", "id": "w1", "name": "write",
                     "arguments": {"path": "calc.py", "content": "x"}}
                ]},
            ]}
        });
        assert_eq!(
            verification_evidence_passed(&payload, &declared, &[], "reviewer"),
            None
        );
    }
}
