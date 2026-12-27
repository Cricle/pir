//! `settings.images.blockImages` request filtering (upstream
//! `convertToLlmWithBlockImages`, `core/sdk.ts:297-330`).
//!
//! When the setting is on, every image block in a USER or TOOL-RESULT
//! message is replaced with a text placeholder before the request reaches
//! the provider, and consecutive placeholders collapse to one. The transform
//! is request-local: the run transcript keeps the real images.

use std::sync::Arc;

use pir_ai_types::{ContentBlock, Context, Message, TextContent, ToolResultMessage, UserMessage};

/// The upstream placeholder text (exact string; tests pin it).
pub const IMAGE_READING_DISABLED_TEXT: &str = "Image reading is disabled.";

fn placeholder() -> ContentBlock {
    ContentBlock::Text(TextContent {
        text: IMAGE_READING_DISABLED_TEXT.to_owned(),
        text_signature: None,
    })
}

fn is_placeholder(block: &ContentBlock) -> bool {
    matches!(block, ContentBlock::Text(text) if text.text == IMAGE_READING_DISABLED_TEXT)
}

/// Replace every image with the placeholder and dedupe consecutive
/// placeholders, mirroring upstream's `.map(...).filter(...)` chain.
///
/// Returns `None` when the message carries no image (so callers can keep the
/// original message instead of cloning it).
fn filtered_content(content: &[ContentBlock]) -> Option<Vec<ContentBlock>> {
    if !content
        .iter()
        .any(|block| matches!(block, ContentBlock::Image(_)))
    {
        return None;
    }
    let mut out: Vec<ContentBlock> = Vec::with_capacity(content.len());
    for block in content {
        let block = match block {
            ContentBlock::Image(_) => placeholder(),
            other => other.clone(),
        };
        if is_placeholder(&block) && out.last().is_some_and(is_placeholder) {
            continue;
        }
        out.push(block);
    }
    Some(out)
}

/// Apply `blockImages` to a context: user and tool-result messages lose their
/// image blocks. Returns `None` when nothing changes (the common case), so
/// the caller can pass the original `Arc` through untouched.
pub fn block_images_in_context(context: &Context) -> Option<Context> {
    let mut messages = Vec::with_capacity(context.messages.len());
    let mut changed = false;
    for message in &context.messages {
        match message {
            Message::User(user) => match filtered_content(&user.content) {
                Some(content) => {
                    changed = true;
                    messages.push(Message::User(UserMessage {
                        content,
                        ..user.clone()
                    }));
                }
                None => messages.push(message.clone()),
            },
            Message::ToolResult(result) => match filtered_content(&result.content) {
                Some(content) => {
                    changed = true;
                    messages.push(Message::ToolResult(ToolResultMessage {
                        content,
                        ..result.clone()
                    }));
                }
                None => messages.push(message.clone()),
            },
            _ => messages.push(message.clone()),
        }
    }
    changed.then(|| Context {
        system_prompt: context.system_prompt.clone(),
        messages,
        tools: context.tools.clone(),
    })
}

/// [`block_images_in_context`] for the shared request handle: a no-op keeps
/// the same `Arc` (no transcript-sized clone on every request).
pub fn apply_block_images(context: Arc<Context>) -> Arc<Context> {
    match block_images_in_context(&context) {
        Some(blocked) => Arc::new(blocked),
        None => context,
    }
}

/// [`block_images_in_context`] for an owned context (the cache warmer builds
/// one directly), avoiding an `Arc` wrap/unwrap at that call site.
pub fn apply_block_images_owned(context: Context) -> Context {
    match block_images_in_context(&context) {
        Some(blocked) => blocked,
        None => context,
    }
}
