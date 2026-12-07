//! Markdown → HTML for the docs pages, using `comrak`.
//!
//! Comrak does the work that would otherwise be hand-rolled: GFM tables,
//! footnotes, strikethrough, task lists, and — through `header_ids` — stable,
//! de-duplicated anchor ids on every heading. This module adds only the four
//! site-specific decisions:
//!
//! * the first level-1 heading is the page title and is removed from the body;
//! * levels 2 and 3 are extracted as the table of contents;
//! * the first paragraph becomes a one-sentence card blurb;
//! * links to sibling `.md` files become SPA routes, and links that leave
//!   `docs/` point at the file on GitHub instead of 404ing.

use comrak::nodes::{AstNode, NodeValue};
use comrak::{parse_document, Arena, Options};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct TocEntry {
    pub level: u8,
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct RenderedDoc {
    pub title: String,
    pub summary: String,
    pub html: String,
    pub toc: Vec<TocEntry>,
    pub text: String,
}

/// GFM, with heading ids enabled and no id prefix (so ids are exactly the GFM
/// slug: `what-it-does`).
///
/// Comrak's id support also emits a GitHub-style self-link inside the heading
/// (`<a class="anchor">`). This site's right-hand TOC is the navigation, so the
/// self-link is removed after rendering; see `strip_heading_anchors`.
fn options() -> Options<'static> {
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.tasklist = true;
    options.extension.footnotes = true;
    options.extension.autolink = true;
    options.extension.header_id_prefix = Some(String::new());
    options.render.github_pre_lang = true;
    options
}

/// The plain text of a node's subtree, used for heading labels and the blurb.
fn text_of<'a>(node: &'a AstNode<'a>) -> String {
    let mut out = String::new();
    for descendant in node.descendants() {
        match &descendant.data.borrow().value {
            NodeValue::Text(text) => {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(text);
            }
            NodeValue::Code(code) => {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(&code.literal);
            }
            NodeValue::Math(math) => out.push_str(&math.literal),
            _ => {}
        }
    }
    out
}

struct HeadingInfo<'a> {
    node: &'a AstNode<'a>,
    level: u8,
    text: String,
}

fn collect_headings<'a>(root: &'a AstNode<'a>) -> Vec<HeadingInfo<'a>> {
    root.descendants()
        .filter_map(|node| match &node.data.borrow().value {
            NodeValue::Heading(heading) => Some(HeadingInfo {
                node,
                level: heading.level,
                text: text_of(node),
            }),
            _ => None,
        })
        .collect()
}

/// Heading anchors (level, id, text) from the rendered HTML, in document order.
///
/// Comrak computes the anchor ids inside its renderer, with its own
/// de-duplication for repeated headings, so the rendered `<hN id="...">` is the
/// single source of truth for both the id and the label. Reading them back keeps
/// the TOC and the body in agreement by construction instead of running the slug
/// algorithm a second time.
fn anchors_from_html(html: &str) -> Vec<(u8, String, String)> {
    let mut found: Vec<(usize, u8, String, String)> = Vec::new();
    for level in 1..=6u8 {
        let marker = format!("<h{level} id=\"");
        let mut from = 0usize;
        while let Some(at) = html[from..].find(&marker) {
            let id_start = from + at + marker.len();
            let Some(id_end) = html[id_start..].find('"') else {
                break;
            };
            let id = html[id_start..id_start + id_end].to_owned();
            // The label runs from the closing `>` of the opening tag to `</hN>`.
            let tag_end = html[id_start + id_end..]
                .find('>')
                .map(|offset| id_start + id_end + offset + 1);
            let text = tag_end
                .and_then(|start| {
                    html[start..]
                        .find(&format!("</h{level}>"))
                        .map(|end| html[start..start + end].to_owned())
                })
                .map(|raw| strip_tags(&raw));
            found.push((
                from + at,
                level,
                id,
                text.map(|text| text.trim().to_owned()).unwrap_or_default(),
            ));
            from = id_start + id_end;
        }
    }
    // Interleaved levels must come back in document order, not grouped by level.
    found.sort_by_key(|(position, _, _, _)| *position);
    found
        .into_iter()
        .map(|(_, level, id, text)| (level, id, text))
        .collect()
}

/// Drop HTML tags and collapse whitespace — for the anchor's own inner text.
fn strip_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for character in raw.chars() {
        match character {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Remove the GitHub-style self-link comrak adds inside each heading.
///
/// It always has the exact shape `<a href="#id" aria-label="..." data-heading-
/// content="..." class="anchor"></a>`, so the removal is a targeted scan for
/// `class="anchor"></a>` and the `<a ...>` that precedes it.
fn strip_heading_anchors(html: &str) -> String {
    const TAIL: &str = " class=\"anchor\"></a>";
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(tail_at) = rest.find(TAIL) {
        // Walk back to the `<a` that opens this anchor.
        match rest[..tail_at].rfind("<a ") {
            Some(open_at) => {
                out.push_str(&rest[..open_at]);
                rest = &rest[tail_at + TAIL.len()..];
            }
            None => break,
        }
    }
    out.push_str(rest);
    out
}

/// Rewrite a link target: in-tree `.md` files become SPA routes, anything that
/// resolves outside `docs/` becomes a GitHub link.
///
/// `lang` is the tree the page came from, so a link inside a Chinese page stays
/// in the Chinese tree (`/zh/docs/cli`) instead of silently dropping the reader
/// back into English. `source_dir` is where the file lives relative to `docs/`
/// (`""` for the flat English tree, `"zh"` for the Chinese one), because GitHub
/// resolves a relative link against the linking file, and a link written in
/// `docs/zh/sdk.md` that says `../examples/quickstart.rs` means
/// `docs/examples/quickstart.rs`, not `examples/quickstart.rs`.
fn rewrite_target(target: &str, repo_url: &str, lang: &str, source_dir: &str) -> String {
    if target.starts_with("http://")
        || target.starts_with("https://")
        || target.starts_with("mailto:")
        || target.starts_with('#')
        || target.starts_with('/')
    {
        return target.to_owned();
    }
    let (path, anchor) = match target.split_once('#') {
        Some((path, anchor)) => (path, Some(anchor)),
        None => (target, None),
    };
    if path.is_empty() {
        return target.to_owned();
    }

    if let Some(stem) = path.strip_suffix(".md") {
        let clean = stem.trim_start_matches("./");
        // A bare stem is a sibling page: it has an SPA route.
        if !clean.starts_with("../") && !clean.contains('/') {
            let prefix = if lang == "en" { "" } else { "/zh" };
            let mut url = format!("{prefix}/docs/{clean}");
            if let Some(anchor) = anchor {
                url.push('#');
                url.push_str(anchor);
            }
            return url;
        }
    }

    // Anything else — a sibling that is not markdown, a subdirectory, a parent
    // directory — is a repository path. Resolve it against the linking file's
    // directory and keep the `.md` suffix: GitHub renders the file either way,
    // and dropping it produces a 404.
    let mut parts: Vec<&str> = source_dir.split('/').filter(|s| !s.is_empty()).collect();
    for segment in path.trim_start_matches("./").split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let resolved = parts.join("/");
    format!("{repo_url}/blob/HEAD/{resolved}")
}

fn rewrite_links<'a>(root: &'a AstNode<'a>, repo_url: &str, lang: &str, source_dir: &str) {
    for node in root.descendants() {
        if let NodeValue::Link(link) = &mut node.data.borrow_mut().value {
            link.url = rewrite_target(&link.url, repo_url, lang, source_dir);
        }
    }
}

pub fn render(markdown: &str, repo_url: &str, lang: &str, source_dir: &str) -> RenderedDoc {
    let arena = Arena::new();
    let options = options();
    let root = parse_document(&arena, markdown, &options);

    let all_headings = collect_headings(root);
    let title_index = all_headings.iter().position(|heading| heading.level == 1);
    let title = title_index
        .map(|index| all_headings[index].text.trim().to_owned())
        .filter(|title| !title.is_empty())
        .unwrap_or_default();

    // The blurb: the first top-level paragraph, cut to one sentence.
    let summary = root
        .children()
        .find_map(|node| match &node.data.borrow().value {
            NodeValue::Paragraph => Some(summarise(&text_of(node))),
            _ => None,
        })
        .unwrap_or_default();

    // Plain text for the search index.
    let text = text_of(root);

    // Drop the title from the body: the reader renders it as the page header.
    if let Some(index) = title_index {
        all_headings[index].node.detach();
    }

    rewrite_links(root, repo_url, lang, source_dir);

    let mut html = String::with_capacity(markdown.len() * 3 / 2);
    comrak::format_html(root, &options, &mut html).expect("writing to a String cannot fail");

    // The TOC comes straight from the rendered body: id, level and label all
    // come from the same `<hN>` element, so they cannot disagree.
    let toc: Vec<TocEntry> = anchors_from_html(&html)
        .into_iter()
        .filter(|(level, _, _)| matches!(level, 2 | 3))
        .map(|(level, id, text)| TocEntry { level, id, text })
        .collect();

    RenderedDoc {
        title,
        summary,
        html: strip_heading_anchors(&html),
        toc,
        text,
    }
}

/// One sentence from a paragraph, capped for a card.
///
/// The docs open every page by stating what it documents, so the first sentence
/// is the natural blurb. Cutting at a sentence boundary also means the result
/// never ends mid-parenthesis or mid-clause.
fn summarise(paragraph: &str) -> String {
    const MAX: usize = 200;
    let flat = paragraph.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return String::new();
    }
    // ASCII sentences end with ". "; CJK ones end with a full stop that is not
    // followed by a space. Both are boundaries for a one-sentence blurb.
    let ascii = flat.find(". ").map(|at| at + 1);
    let cjk = ["。", "！", "？"]
        .into_iter()
        .filter_map(|marker| flat.find(marker).map(|at| at + marker.len()))
        .min();
    let sentence = match ascii.into_iter().chain(cjk).min() {
        Some(end) => flat.get(..end).unwrap_or(&flat).to_owned(),
        None => flat,
    };
    if sentence.chars().count() <= MAX {
        return sentence;
    }
    let head: String = sentence.chars().take(MAX).collect();
    match head.rfind(' ') {
        Some(at) => format!("{}…", head.get(..at).unwrap_or(&head).trim_end()),
        None => format!("{head}…"),
    }
}

#[cfg(test)]
mod tests {
    use super::summarise;

    #[test]
    fn cuts_at_an_ascii_sentence_boundary() {
        assert_eq!(
            summarise("First sentence. Second sentence."),
            "First sentence."
        );
    }

    #[test]
    fn cuts_at_a_cjk_sentence_boundary() {
        assert_eq!(summarise("第一句。第二句还在继续。"), "第一句。");
    }

    #[test]
    fn caps_a_sentence_with_no_boundary() {
        let summary = summarise(&"word ".repeat(80));
        assert!(summary.ends_with('…'), "{summary}");
        assert!(summary.chars().count() <= 201, "{summary}");
    }
}
