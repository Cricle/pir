use super::*;

/// Scan every page of a task query, inside a commit callback.
pub(crate) async fn scan_all(
    state: &SessionState<'_>,
    query: TaskQuery,
) -> Result<Vec<TaskRecord>, StorageError> {
    let mut out = Vec::new();
    let mut cursor = None;
    loop {
        let storage = state.storage.storage();
        let page = state
            .storage
            .read(
                &Context::background(),
                storage.scan_tasks(query.clone(), SCAN_PAGE_SIZE, cursor),
            )
            .await?;
        out.extend(page.items);
        match page.next {
            Some(next) => cursor = Some(next),
            None => return Ok(out),
        }
    }
}

/// Read one conversation inside a commit callback.
pub(crate) async fn read_conversation_in(
    state: &SessionState<'_>,
    id: ConversationId,
) -> Result<Option<ConversationRecord>, StorageError> {
    let storage = state.storage.storage();
    state
        .storage
        .read(&Context::background(), storage.conversation(id))
        .await
}

/// The system clock in epoch milliseconds.
pub(crate) fn system_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|delta| delta.as_millis() as i64)
        .unwrap_or(0)
}
