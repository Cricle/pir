use super::*;

pub(crate) fn spill_expand_preview(details: Option<&serde_json::Value>) -> Option<String> {
    let path = details?.get("fullOutputPath")?.as_str()?;
    let lines = crate::spill_preview::MappedLines::open(std::path::Path::new(path))?;
    lines.tail_preview(SPILL_EXPAND_PREVIEW_LINES, SPILL_EXPAND_PREVIEW_BYTES)
}

/// The block's background pair for `color` under the frame's palette
/// `generation`, taken from the block's own memo and shared out behind an
/// `Arc` (handing it out costs a refcount bump, never an allocation).
///
/// Invariant: the pair is a pure function of exactly two inputs — the palette
/// generation and the color (`Theme::bg` reads nothing else) — so a hit is
/// byte-exact. The pre-memo form built the probe `String`, the opener and the
/// closer on every call, i.e. three allocations per painted tool block per
/// frame plus one more probe allocation, for bytes that only change when the
/// palette does. A cache miss (first frame, theme install, or a phase flip
/// between pending/success/error) rebuilds once; a theme installed mid-render
/// repaints on the next frame through the generation check, this file's
/// existing one-palette-per-frame posture.
pub(crate) fn tool_bg_edges(
    state: &mut ToolState,
    color: ThemeColor,
    generation: u64,
) -> Arc<BgEdges> {
    if let Some(cache) = &state.bg_edges {
        if cache.generation == generation && cache.color == color {
            return Arc::clone(&cache.edges);
        }
    }
    bump_memo_work!(bg_rebuilds);
    let edges = Arc::new(bg_edges_uncached(color));
    state.bg_edges = Some(BgEdgesCache {
        generation,
        color,
        edges: Arc::clone(&edges),
    });
    edges
}

/// The uncached pair builder behind [`tool_bg_edges`].
fn bg_edges_uncached(color: ThemeColor) -> BgEdges {
    let probe = with_theme(|theme| theme.bg(color, ""));
    match probe.strip_suffix(BG_RESET) {
        Some(open) => BgEdges {
            open: open.to_string(),
            close: BG_RESET.to_string(),
        },
        None => BgEdges {
            open: String::new(),
            close: String::new(),
        },
    }
}
