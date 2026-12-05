//! Shared state and the docs index.
//!
//! The whole point of this server is that the documentation is not baked into
//! the frontend bundle: a request re-reads the file and re-renders it when the
//! file changed on disk. The index is therefore keyed on a file stamp, not on a
//! build step.
//!
//! Docs live in two trees: English in the flat `docs/` directory (that is where
//! the pages have always been, so the repo's own links and every in-code
//! `docs/cli.md` reference keep working) and Chinese under `docs/zh/`. A slug is
//! looked up requested-language-first, then flat, then the other language, and
//! the response says which one answered (`lang`, `translated`) so the reader can
//! be honest about it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use serde::Serialize;
use tokio::sync::RwLock;

use crate::markdown::{self, RenderedDoc, TocEntry};
use crate::nav;

pub const LANGS: [&str; 2] = ["en", "zh"];

#[derive(Debug, Clone)]
pub struct Config {
    pub web_dir: PathBuf,
    pub docs_dir: PathBuf,
    pub repo_url: String,
    pub version: String,
    /// `pir_protocol::schemas::PROTOCOL_VERSION`; reported by `/api/site`.
    pub protocol_version: i64,
    /// Provider/model counts read once at startup.
    pub catalog: crate::stats::CatalogStats,
}

#[derive(Debug, Clone, Serialize)]
pub struct DocMeta {
    pub slug: String,
    pub title: String,
    pub summary: String,
    pub group: String,
    /// The language the returned text is actually in — not the one requested.
    pub lang: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DocNeighbour {
    pub slug: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DocPage {
    pub slug: String,
    pub title: String,
    pub html: String,
    pub toc: Vec<TocEntry>,
    /// Milliseconds since the Unix epoch, or `null` when the file is gone.
    pub updated_at: Option<u64>,
    /// Language of the returned text.
    pub lang: String,
    /// False when the requested language had no page and a fallback answered.
    pub translated: bool,
    pub prev: Option<DocNeighbour>,
    pub next: Option<DocNeighbour>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchEntry {
    pub slug: String,
    pub title: String,
    pub group: String,
    pub text: String,
    pub lang: String,
}

/// One rendered document plus the file stamp it was rendered from.
struct Doc {
    meta: DocMeta,
    stamp: Stamp,
    rendered: RenderedDoc,
}

/// `(mtime millis, byte length)`. Length is part of the key because a rewrite
/// within the same millisecond would otherwise look unchanged, and this server
/// promises that an edit shows up on the next request.
type Stamp = (u64, u64);

fn stamp_of(path: &Path) -> Option<Stamp> {
    let metadata = std::fs::metadata(path).ok()?;
    let millis = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0);
    Some((millis, metadata.len()))
}

pub fn is_lang(value: &str) -> bool {
    LANGS.contains(&value)
}

/// Cheap to clone: `config` and the index are behind an `Arc`, and axum clones
/// the state for every request.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    /// One index per language.
    docs: Arc<RwLock<Vec<Arc<Vec<Doc>>>>>,
    /// Serialises rebuilds so a burst of requests renders once, not N times.
    rebuild: Arc<tokio::sync::Mutex<()>>,
}

impl AppState {
    pub fn new(config: Config) -> Self {
        Self {
            config: Arc::new(config),
            docs: Arc::new(RwLock::new(Vec::new())),
            rebuild: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Path of a page in a language, if it exists on disk.
    fn lang_path(&self, lang: &str, slug: &str) -> PathBuf {
        self.config.docs_dir.join(lang).join(format!("{slug}.md"))
    }

    /// The pre-split flat layout, kept as a fallback while pages migrate.
    fn legacy_path(&self, slug: &str) -> PathBuf {
        self.config.docs_dir.join(format!("{slug}.md"))
    }

    /// Resolve a slug for a language: requested tree, then flat, then the other
    /// language. Returns the path and the language that actually answered.
    ///
    /// The flat `docs/*.md` tree is the historical English layout, so a page
    /// served from it reports `en` — that is what makes `translated: false`
    /// honest on a Chinese request that had no Chinese page.
    fn resolve(&self, lang: &str, slug: &str) -> Option<(PathBuf, String)> {
        let preferred = self.lang_path(lang, slug);
        if preferred.is_file() {
            return Some((preferred, lang.to_owned()));
        }
        let legacy = self.legacy_path(slug);
        if legacy.is_file() {
            return Some((legacy, "en".to_owned()));
        }
        let other = if lang == "zh" { "en" } else { "zh" };
        let fallback = self.lang_path(other, slug);
        if fallback.is_file() {
            return Some((fallback, other.to_owned()));
        }
        None
    }

    /// The current document set for a language, rebuilt when any stamp changed.
    async fn docs_for(&self, lang: &str) -> Arc<Vec<Doc>> {
        let index = LANGS
            .iter()
            .position(|candidate| *candidate == lang)
            .unwrap_or(0);

        let current = self.docs.read().await.get(index).cloned();
        if let Some(docs) = current.as_ref() {
            if !docs.is_empty() && self.stamps_match(docs) {
                return Arc::clone(docs);
            }
        }

        let _guard = self.rebuild.lock().await;
        let current = self.docs.read().await.get(index).cloned();
        if let Some(docs) = current.as_ref() {
            if !docs.is_empty() && self.stamps_match(docs) {
                return Arc::clone(docs);
            }
        }

        let rebuilt = Arc::new(self.build(lang));
        let mut guard = self.docs.write().await;
        if guard.len() < LANGS.len() {
            guard.resize_with(LANGS.len(), || Arc::new(Vec::new()));
        }
        guard[index] = Arc::clone(&rebuilt);
        rebuilt
    }

    fn stamps_match(&self, docs: &[Doc]) -> bool {
        docs.iter()
            .all(|doc| match self.resolve(&doc.meta.lang, &doc.meta.slug) {
                Some((path, _)) => stamp_of(&path) == Some(doc.stamp),
                None => false,
            })
    }

    /// Read and render every page listed in the navigation for one language.
    fn build(&self, lang: &str) -> Vec<Doc> {
        let mut docs = Vec::new();
        for group in nav::groups(&self.config.docs_dir, lang) {
            for slug in &group.slugs {
                let Some((path, actual_lang)) = self.resolve(lang, slug) else {
                    continue;
                };
                let (Ok(source), Some(stamp)) = (std::fs::read_to_string(&path), stamp_of(&path))
                else {
                    continue;
                };
                // The rewrite needs to know where the file sits in the repo:
                // English pages are `docs/<slug>.md`, Chinese ones are
                // `docs/zh/<slug>.md`, and a relative link resolves against
                // that directory. `resolve` reports the language that actually
                // answered, so a fallback page still gets its own directory
                // rather than the requested one.
                let source_dir = if actual_lang == "en" {
                    "docs"
                } else {
                    "docs/zh"
                };
                let rendered =
                    markdown::render(&source, &self.config.repo_url, &actual_lang, source_dir);
                let meta = DocMeta {
                    slug: slug.clone(),
                    title: if rendered.title.is_empty() {
                        titleize(slug)
                    } else {
                        rendered.title.clone()
                    },
                    summary: rendered.summary.clone(),
                    group: group.title.clone(),
                    lang: actual_lang,
                };
                docs.push(Doc {
                    meta,
                    stamp,
                    rendered,
                });
            }
        }
        docs
    }

    /// A slug is a bare file stem: no separators, no `..`, no extension. This is
    /// the traversal guard for `/api/docs/{slug}` — the path is always built
    /// from `docs_dir/<lang>` plus one validated component.
    fn is_valid_slug(slug: &str) -> bool {
        !slug.is_empty()
            && !slug.starts_with('.')
            && slug.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            })
    }

    pub async fn doc_list(&self, lang: &str) -> Vec<DocMeta> {
        self.docs_for(lang)
            .await
            .iter()
            .map(|doc| doc.meta.clone())
            .collect()
    }

    pub async fn search_entries(&self, lang: &str) -> Vec<SearchEntry> {
        self.docs_for(lang)
            .await
            .iter()
            .map(|doc| SearchEntry {
                slug: doc.meta.slug.clone(),
                title: doc.meta.title.clone(),
                group: doc.meta.group.clone(),
                text: doc.rendered.text.clone(),
                lang: doc.meta.lang.clone(),
            })
            .collect()
    }

    pub async fn doc_page(&self, lang: &str, slug: &str) -> Option<DocPage> {
        if !Self::is_valid_slug(slug) || !is_lang(lang) {
            return None;
        }
        let docs = self.docs_for(lang).await;
        let position = docs.iter().position(|doc| doc.meta.slug == slug)?;
        let doc = docs.get(position)?;
        let neighbour = |offset: isize| -> Option<DocNeighbour> {
            let index = position.checked_add_signed(offset)?;
            docs.get(index).map(|doc| DocNeighbour {
                slug: doc.meta.slug.clone(),
                title: doc.meta.title.clone(),
            })
        };
        Some(DocPage {
            slug: doc.meta.slug.clone(),
            title: doc.meta.title.clone(),
            html: doc.rendered.html.clone(),
            toc: doc.rendered.toc.clone(),
            updated_at: Some(doc.stamp.0),
            lang: doc.meta.lang.clone(),
            translated: doc.meta.lang == lang,
            prev: neighbour(-1),
            next: neighbour(1),
        })
    }
}

fn titleize(slug: &str) -> String {
    slug.split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut characters = part.chars();
            match characters.next() {
                Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
