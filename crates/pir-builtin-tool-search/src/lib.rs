//! Independent protocol-facing shell for the deferred-tool search builtin.

#![deny(unsafe_code)]

mod search;

pub const TOOL_SEARCH_TOOL_NAME: &str = "tool_search";

pub use search::{
    tokenize, tool_document, tool_search_document_text, Bm25Document, Bm25Ranker, ToolDocumentText,
    ToolNamespace,
};

pir_plugin_api::builtin_plugin! {
    plugin = ToolSearchPlugin,
    name = pir_plugin_api::builtin_names::TOOL_SEARCH,
    factory = new_tool_search_plugin,
}
