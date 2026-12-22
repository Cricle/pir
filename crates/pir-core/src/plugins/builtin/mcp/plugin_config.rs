use super::*;

/// A source's display text (the config file path, or the extension path).
pub(crate) fn source_text_of(source: &McpServerSource) -> String {
    match source {
        McpServerSource::GlobalConfig(path) | McpServerSource::ProjectConfig(path) => {
            path.display().to_string()
        }
        McpServerSource::Extension(path) => path.clone(),
    }
}
