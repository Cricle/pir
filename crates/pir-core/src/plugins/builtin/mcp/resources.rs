use super::*;

/// `stringArgument` (resources.ts:158-164): non-strings are an error, absent /
/// empty / whitespace-only values are `None`.
pub(crate) fn resource_string_argument(
    args: &JsonValue,
    key: &str,
) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(text)) => {
            let trimmed = text.trim();
            Ok(if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            })
        }
        Some(_) => Err(format!("{key} must be a string")),
    }
}
