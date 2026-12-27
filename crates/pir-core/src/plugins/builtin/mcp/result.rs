use super::*;

/// Whether a MIME type is an image the model can receive as an image block.
pub(crate) fn is_image_mime_type(mime_type: Option<&str>) -> bool {
    mime_type.is_some_and(|mime_type| {
        mime_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
            .starts_with("image/")
    })
}

/// The model-facing image payload of one block, if it is an image block or an
/// embedded resource with an image MIME type: `(base64 data, mime)`.
///
/// MCP carries images as `{type:"image", data, mimeType}` blocks and also as
/// `embedded resource` blobs; both reach the model as real
/// [`pir_ai_types::ImageContent`] (non-vision adapters downgrade them to a
/// placeholder themselves — that mechanism already exists).
pub(crate) fn image_payload(
    block: &crate::mcp::protocol::ContentBlock,
) -> Option<(String, String)> {
    match block.kind.as_str() {
        "image" => {
            let data = block.data.as_ref().filter(|data| !data.is_empty())?;
            let mime_type = block
                .mime_type
                .clone()
                .filter(|mime| !mime.trim().is_empty())
                .unwrap_or_else(|| "image/png".to_owned());
            Some((data.clone(), mime_type))
        }
        "resource" => {
            let resource = block.resource.as_ref()?;
            // `text` wins over a blob in the text path; keep that precedence
            // here too.
            if resource.text.is_some() || !is_image_mime_type(resource.mime_type.as_deref()) {
                return None;
            }
            let blob = resource.blob.as_ref().filter(|blob| !blob.is_empty())?;
            Some((
                blob.clone(),
                resource
                    .mime_type
                    .clone()
                    .unwrap_or_else(|| "image/png".to_owned()),
            ))
        }
        _ => None,
    }
}

/// Write one block's bytes to a restricted spill file, returning the path the
/// model can read (`fullOutputPath`). Best effort: `None` leaves the text-only
/// description in place.
pub(crate) fn spill_bytes(bytes: &[u8]) -> Option<String> {
    let mut spill = crate::coding_agent::tools::spill::create_spill_file()?;
    let path = spill.path().to_path_buf();
    // The writer enforces the per-file cap; an oversized block is not
    // advertised (the partial file is removed below).
    if spill.write_all(bytes).is_err() {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    if spill.flush().is_err() {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    drop(spill);
    Some(path.display().to_string())
}

pub(crate) fn spill_text(text: &str) -> Option<String> {
    spill_bytes(text.as_bytes())
}

/// Model-facing text of one content block (upstream `blockToContent`; binary
/// resources are described rather than saved to temp files in this stream —
/// [`convert_mcp_result`] spills non-image blobs before falling back here).
pub(crate) fn block_to_text(block: &crate::mcp::protocol::ContentBlock) -> String {
    match block.kind.as_str() {
        "text" => block.text.clone().unwrap_or_default(),
        "image" => format!(
            "[image: {}]",
            block.mime_type.as_deref().unwrap_or("unknown type")
        ),
        "audio" => format!(
            "[audio: {}]",
            block.mime_type.as_deref().unwrap_or("unknown type")
        ),
        "resource_link" => {
            let uri = block.uri.as_deref().unwrap_or("");
            let name = block
                .title
                .as_deref()
                .or(block.name.as_deref())
                .unwrap_or("");
            let details: Vec<String> = [
                block.mime_type.clone(),
                block.size.map(|size| format!("{size} bytes")),
            ]
            .into_iter()
            .flatten()
            .collect();
            let description = block
                .description
                .as_deref()
                .map(|text| format!(": {text}"))
                .unwrap_or_default();
            let details = if details.is_empty() {
                String::new()
            } else {
                format!(" ({})", details.join(", "))
            };
            format!("[Resource {uri} \"{name}\"{details}{description}]")
        }
        "resource" => {
            let Some(resource) = &block.resource else {
                return String::new();
            };
            match (&resource.text, &resource.blob) {
                (Some(text), _) => text.clone(),
                (None, Some(blob)) => {
                    // Never decode a hostile blob just to measure it: an
                    // oversized payload is described by its encoded size and
                    // dropped (the same budget as `confine_media_block`).
                    let estimated = blob.len().saturating_div(4).saturating_mul(3);
                    if estimated > crate::mcp::protocol::MAX_MCP_MEDIA_BYTES {
                        return format!(
                            "[Binary resource {} ({}, over the MCP media limit; ~{estimated} bytes omitted)]",
                            resource.uri,
                            resource.mime_type.as_deref().unwrap_or("unknown type")
                        );
                    }
                    use base64::Engine as _;
                    let decoded = base64::engine::general_purpose::STANDARD.decode(blob);
                    match decoded {
                        Ok(bytes) if is_text_mime_type(resource.mime_type.as_deref()) => {
                            String::from_utf8_lossy(&bytes).into_owned()
                        }
                        Ok(bytes) => format!(
                            "[Binary resource {} ({}, {} bytes)]",
                            resource.uri,
                            resource.mime_type.as_deref().unwrap_or("unknown type"),
                            bytes.len()
                        ),
                        Err(_) => {
                            format!("[Binary resource {} could not be decoded]", resource.uri)
                        }
                    }
                }
                (None, None) => String::new(),
            }
        }
        _ => String::new(),
    }
}

/// Keep model-facing text within the byte cap with a middle cut (upstream
/// `truncateMiddle`): the kept head/tail ranges are measured in bytes and
/// backed off to UTF-8 character boundaries, so multi-byte text does not
/// overshoot the cap (upstream truncate.ts).
pub(crate) fn truncate_middle(text: &str) -> String {
    let original_bytes = text.len();
    if original_bytes <= MCP_OUTPUT_MAX_BYTES {
        return text.to_owned();
    }
    let tokens = original_bytes / 4;
    let keep = MCP_OUTPUT_MAX_BYTES / 2;
    let mut start_end = keep;
    while start_end > 0 && !text.is_char_boundary(start_end) {
        start_end -= 1;
    }
    let mut end_start = original_bytes.saturating_sub(keep);
    while end_start < original_bytes && !text.is_char_boundary(end_start) {
        end_start += 1;
    }
    let start = &text[..start_end];
    let end = &text[end_start..];
    format!(
        "Warning: truncated output (original token count: {tokens})\n\n{start}\n\n[... output truncated ({original_bytes} bytes total) ...]\n\n{end}"
    )
}

/// Map an MCP `CallToolResult` onto pir's [`ToolResult`] (upstream
/// `convertMcpResult`): content blocks are flattened to text, `details`
/// carries `{server, tool}`, the structured result rides `structuredContent`,
/// and `isError` marks the result as an error for the model.
///
/// `structuredContent` is any JSON value (MCP 2026-07-28; upstream #10416):
/// arrays, `null`, and primitives are kept as sent, and without content blocks
/// the JSON becomes the model-facing text — an explicit `null` renders `null`
/// exactly like upstream `toLlmContent` (rmcp keeps a present
/// `"structuredContent": null` distinct from an absent field).
pub fn convert_mcp_result(server: &str, tool: &str, result: CallToolResult) -> ToolResult {
    // Bound every media payload at the model-facing sink as well as at the
    // transport conversion: an embedded resource blob is promoted to image
    // content below, and `resources/read`/`prompts/get` reach this function
    // through other paths. `confine_media_block` leaves non-media blocks
    // untouched and never decodes the payload to measure it.
    let mut result = result;
    result.content = std::mem::take(&mut result.content)
        .into_iter()
        .map(crate::mcp::protocol::confine_media_block)
        .collect();
    let mut text = String::new();
    let mut text_truncated = false;
    let mut images: Vec<pir_ai_types::ImageContent> = Vec::new();
    // Path of the spill file backing `details.fullOutputPath`: either a
    // truncated model-facing text (the whole text is written) or a non-image
    // embedded resource blob.
    let mut full_output_path: Option<String> = None;
    for block in &result.content {
        // Image blocks / image-MIME resource blobs become real image content
        // (the adapter downgrades them for non-vision models).
        if let Some((data, mime_type)) = image_payload(block) {
            let block_text = format!("[image: {mime_type}]");
            images.push(pir_ai_types::ImageContent {
                data,
                mime_type: mime_type.clone(),
            });
            if !text.is_empty() && !append_bounded(&mut text, "\n", MAX_STRUCTURED_RESULT_BYTES) {
                text_truncated = true;
                break;
            }
            if !append_bounded(&mut text, &block_text, MAX_STRUCTURED_RESULT_BYTES) {
                text_truncated = true;
                break;
            }
            continue;
        }
        // A non-image embedded resource blob is binary the model cannot read
        // as text: write the decoded bytes to a restricted spill file and
        // point at it, instead of dropping the payload after measuring it.
        if block.kind == "resource" {
            if let Some(resource) = &block.resource {
                // Text resources keep the `block_to_text` path (the text wins
                // over any blob, as before).
                if resource.text.is_none() {
                    // An EMPTY blob carries no bytes: spilling it would create
                    // (and advertise) an empty file under `fullOutputPath`.
                    if let Some(blob) = resource.blob.as_ref().filter(|blob| !blob.is_empty()) {
                        let block_text = match base64::engine::general_purpose::STANDARD
                            .decode(blob)
                        {
                            Ok(bytes) if is_text_mime_type(resource.mime_type.as_deref()) => {
                                String::from_utf8_lossy(&bytes).into_owned()
                            }
                            Ok(bytes) => {
                                let mut label = format!(
                                    "[Binary resource {} ({}, {} bytes)]",
                                    resource.uri,
                                    resource.mime_type.as_deref().unwrap_or("unknown type"),
                                    bytes.len()
                                );
                                if let Some(path) = spill_bytes(&bytes) {
                                    label.push_str(&format!(" (saved to {path})"));
                                    // `fullOutputPath` is singular: advertise
                                    // the FIRST spilled blob (the earlier file
                                    // stays reachable through its label text;
                                    // overwriting left the earlier spill
                                    // orphaned and unreachable from details).
                                    if full_output_path.is_none() {
                                        full_output_path = Some(path);
                                    }
                                }
                                label
                            }
                            Err(_) => {
                                format!("[Binary resource {} could not be decoded]", resource.uri)
                            }
                        };
                        if !block_text.is_empty() {
                            if !text.is_empty()
                                && !append_bounded(&mut text, "\n", MAX_STRUCTURED_RESULT_BYTES)
                            {
                                text_truncated = true;
                                break;
                            }
                            if !append_bounded(&mut text, &block_text, MAX_STRUCTURED_RESULT_BYTES)
                            {
                                text_truncated = true;
                                break;
                            }
                        }
                        continue;
                    }
                }
            }
        }
        let block_text = block_to_text(block);
        if block_text.is_empty() {
            continue;
        }
        if !text.is_empty() && !append_bounded(&mut text, "\n", MAX_STRUCTURED_RESULT_BYTES) {
            text_truncated = true;
            break;
        }
        if !append_bounded(&mut text, &block_text, MAX_STRUCTURED_RESULT_BYTES) {
            text_truncated = true;
            break;
        }
    }
    if text_truncated {
        text.push_str(&format!(
            "\n\n[... output truncated at the {}-byte ({}) cap ...]",
            MAX_STRUCTURED_RESULT_BYTES,
            frame_cap_label(MAX_STRUCTURED_RESULT_BYTES)
        ));
    }
    if text.is_empty() {
        if let Some(structured) = &result.structured_content {
            match serialized_len(structured) {
                Some(bytes) if bytes > MAX_STRUCTURED_RESULT_BYTES => {
                    text = format!(
                        "[... structured content omitted: {bytes} bytes exceeds the {}-byte ({}) cap ...]",
                        MAX_STRUCTURED_RESULT_BYTES,
                        frame_cap_label(MAX_STRUCTURED_RESULT_BYTES)
                    );
                }
                _ => {
                    text = serde_json::to_string_pretty(structured)
                        .unwrap_or_else(|_| structured.to_string());
                }
            }
        }
    }
    if result.is_error.unwrap_or(false) && text.trim().is_empty() {
        text = format!("MCP tool {server}/{tool} returned an error");
    }
    // A model-facing text above the cap is cut in the middle; the ORIGINAL
    // text is written to a restricted spill file and advertised through
    // `details.fullOutputPath`, so the model can read what the cut dropped.
    let text_over_cap = text.len() > MCP_OUTPUT_MAX_BYTES;
    let text_spill_path = if text_over_cap {
        spill_text(&text)
    } else {
        None
    };
    let mut model_text = if text_over_cap {
        truncate_middle(&text)
    } else {
        text
    };
    if let Some(path) = &text_spill_path {
        model_text.push_str(&format!("\n\n[Output truncated. Full output: {path}]"));
        // The text spill is the primary advertised output; a binary resource
        // spill only stands in when no text was cut.
        full_output_path = Some(path.clone());
    }
    let mut tool_result = ToolResult::ok(model_text);
    let mut details = serde_json::json!({ "server": server, "tool": tool });
    if let Some(path) = &full_output_path {
        details["fullOutputPath"] = JsonValue::String(path.clone());
    }
    tool_result.details = Some(details);
    tool_result.images = images;
    let mut script_result = serde_json::json!({
        "content": result.content,
        "isError": result.is_error.unwrap_or(false),
    });
    if let Some(structured) = &result.structured_content {
        script_result["structuredContent"] = structured.clone();
    }
    tool_result.structured_content = Some(bounded_structured_payload(
        script_result,
        MAX_STRUCTURED_RESULT_BYTES,
    ));
    tool_result.is_error = result.is_error.unwrap_or(false);
    tool_result
}

// ---------------------------------------------------------------------------
// Aggregate resource tools (upstream `extensions/mcp/resources.ts`)
// ---------------------------------------------------------------------------
//
// `list_mcp_resources`, `list_mcp_resource_templates`, and
// `read_mcp_resource` (upstream the tool names Codex and opencode use) cover
// every connected server with resources through a `server` argument. They are
// registered by [`McpPlugin::register`] like upstream `syncResourceTools`:
// with the WIDEST base exposure among the servers that have resources, and
// `hidden` while no server has any. Their names are what
// [`McpPlugin::waiting_servers`]' resource branch matches, so a call to one of
// them waits for every enabled server.
//
// Two pir notes against upstream:
// - the exposure is read from the cached resource-server snapshot refreshed
//   on event dispatch ([`McpPlugin::refresh_resource_servers`]) instead of at
//   the exact connection-change moment, so a server that gains resources
//   without changing its tool set shows the wider exposure from the next
//   rebuild/dispatch on;
// - `list_mcp_resource_templates` reads `resources/templates/list` through
//   the client ([`crate::mcp::client::McpClient::list_resource_templates`]),
//   which tolerance-maps a server's method-not-found answer to an empty
//   listing (upstream `withoutTemplates`).
