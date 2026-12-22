use super::*;

/// Serialized JSON size of `value`, measured without allocating the JSON.
pub(crate) fn serialized_len<T: serde::Serialize>(value: &T) -> Option<usize> {
    let mut counter = JsonByteCounter::default();
    serde_json::to_writer(&mut counter, value).ok()?;
    Some(counter.0)
}
