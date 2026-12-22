use super::*;

/// The `subagent` result for `call_id`, normalized so `details`/`isError`
/// sit at the same depth whichever place the payload kept it in.
///
/// `llmMessages` carries the synchronous `toolResult` shell (`details.results`
/// absent, content = "running in the background (callId: …)") and, on a shared
/// call, the inline result. A `custom_message` entry cannot appear there: the
/// projection renders it as plain `role: "user"` text and drops `details`
/// (`session_manager::projection::custom_context_message`), so a background
/// result is only reachable through `contextEntries[].sourceEntry`. That is
/// why the gate used to settle `UNVERIFIED` after a passing reviewer: it looked
/// for a `toolCallId` match in `llmMessages` alone and could only ever find the
/// shell.
///
/// Both lists are searched newest-first; an entry that actually carries
/// `details.results` wins over the shell it replaced.
pub(crate) fn subagent_result<'a>(payload: &'a Value, call_id: &str) -> Option<SubagentResult<'a>> {
    // `contextEntries` first: it is the only place a background result keeps
    // its structured `details`. `llmMessages` merely mirrors the projection,
    // where a `custom_message` became a text user turn, so its matching entry
    // is the synchronous shell with `details.results` absent.
    let mut fallback: Option<SubagentResult<'a>> = None;
    for pointer in ["/context/contextEntries", "/context/llmMessages"] {
        let Some(entries) = payload.pointer(pointer).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries.iter().rev() {
            if !subagent_result_names(entry, call_id) {
                continue;
            }
            // Three depths, because the shapes nest differently:
            //   message          → /details/results
            //   background msg   → /details/results        (llmMessages shape)
            //   background entry → /sourceEntry/details/details/results
            // The last level exists because the background notice wraps the
            // tool's own `details` one layer deeper inside the notice's.
            //
            // `Some(&[])` is kept distinct from `None`: `subagent`'s refusal
            // paths answer `ok` with a *present but empty* `results`, and that
            // is the only signal that nothing ran.
            let found_results = [
                "/details/details/results",
                "/sourceEntry/details/details/results",
                "/details/results",
                "/sourceEntry/details/results",
                "/sourceEntry/message/details/details/results",
                "/sourceEntry/message/details/results",
            ]
            .iter()
            .find_map(|pointer| entry.pointer(pointer).and_then(Value::as_array));
            let found = SubagentResult {
                is_error: entry
                    .get("isError")
                    .or_else(|| entry.pointer("/sourceEntry/message/isError"))
                    .or_else(|| entry.pointer("/sourceEntry/isError"))
                    .and_then(Value::as_bool)
                    == Some(true),
                results: found_results.map(Vec::as_slice),
                // The notice's own `status: "ok"|"error"` is the background
                // worker's only failure flag (its synchronous shell was built
                // as a successful result).
                status: entry
                    .pointer("/details/status")
                    .or_else(|| entry.pointer("/sourceEntry/details/status"))
                    .and_then(Value::as_str),
                content: entry
                    .get("content")
                    .or_else(|| entry.pointer("/sourceEntry/content"))
                    .or_else(|| entry.pointer("/sourceEntry/message/content")),
            };
            // A non-empty list wins immediately. A present-but-empty one is
            // still a real answer ("no children ran"), so it is kept as the
            // fallback rather than skipped; only a *missing* list falls
            // through to the next entry.
            if found_results.is_some_and(|results| !results.is_empty()) {
                return Some(found);
            }
            if found_results.is_none() {
                fallback.get_or_insert(found);
            } else {
                // A refusal answers this call directly; it beats the shell,
                // which only says "running in the background".
                return Some(found);
            }
        }
    }
    fallback
}
