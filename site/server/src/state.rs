//! Shared state and the docs index.
//!
//! The whole point of this server is that the documentation is not baked into
//! the frontend bundle: a request re-reads the file and re-renders it when the
//! file changed on disk. The index is therefore keyed on a file stamp, not on a
//! build step — and it is keyed on the *navigation* files too, because a page
//! listed for the first time in `docs/README.md` has no stamp of its own yet.
//!
//! Docs live in two trees: English in the flat `docs/` directory (that is where
//! the pages have always been, so the repo's own links and every in-code
//! `docs/cli.md` reference keep working) and Chinese under `docs/zh/`. A slug is
//! looked up requested-language-first, then flat, then the other language, and
//! the response says which one answered (`lang`, `served_in_requested_lang`) so
//! the reader can be honest about it.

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
    /// Provider/model counts taken from the catalog embedded at build time.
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
    /// True when the page exists in the requested language. False when the
    /// requested language had no page and a fallback answered — `lang` says
    /// which language answered instead.
    pub served_in_requested_lang: bool,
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

/// Everything the cached index was built from: each page's stamp plus the
/// stamps of the navigation index files it was derived from. `None` for a file
/// that does not exist is itself part of the key, so *creating* an index file
/// also invalidates the cache.
///
/// Cheap to clone: the document set is shared behind an `Arc`.
#[derive(Clone)]
struct Snapshot {
    docs: Arc<Vec<Doc>>,
    /// `None` entries are the navigation index files that did not exist; see
    /// [`nav_stamps`].
    nav: [Option<Stamp>; 2],
}

/// Stamps of the two navigation index files (see [`nav::index_paths`]). A page
/// added to the index is absent from `docs`, so no page stamp can report it —
/// this is what notices the addition.
fn nav_stamps(docs_dir: &Path, lang: &str) -> [Option<Stamp>; 2] {
    nav::index_paths(docs_dir, lang).map(|path| stamp_of(&path))
}

pub fn is_lang(value: &str) -> bool {
    LANGS.contains(&value)
}

/// Cheap to clone: `config` and the index are behind an `Arc`, and axum clones
/// the state for every request.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    /// One snapshot per language; `None` until the first request for it.
    docs: Arc<RwLock<Vec<Option<Snapshot>>>>,
    /// Serialises rebuilds so a burst of requests renders once, not N times.
    rebuild: Arc<tokio::sync::Mutex<()>>,
}

impl AppState {
    pub fn new(config: Config) -> Self {
        Self {
            config: Arc::new(config),
            docs: Arc::new(RwLock::new(vec![None; LANGS.len()])),
            rebuild: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// The current document set for a language, rebuilt when any input changed.
    async fn docs_for(&self, lang: &str) -> Arc<Vec<Doc>> {
        let index = LANGS
            .iter()
            .position(|candidate| *candidate == lang)
            .unwrap_or(0);

        if let Some(snapshot) = self.docs.read().await.get(index).cloned().flatten() {
            if self.is_fresh(&snapshot, lang) {
                return snapshot.docs;
            }
        }

        let _guard = self.rebuild.lock().await;
        if let Some(snapshot) = self.docs.read().await.get(index).cloned().flatten() {
            if self.is_fresh(&snapshot, lang) {
                return snapshot.docs;
            }
        }

        // Rendering is blocking work — a `std::fs` read plus a comrak pass per
        // page — so it runs on the blocking pool. Doing it on a worker would
        // stall every other request (including `/api/site`) for the length of
        // the whole corpus, which is exactly what a cold or just-edited index
        // hits first.
        let config = Arc::clone(&self.config);
        let language = lang.to_owned();
        let rebuilt = match tokio::task::spawn_blocking(move || build(&config, &language)).await {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                tracing::error!(%error, lang, "docs index rebuild failed");
                None
            }
        };

        let mut guard = self.docs.write().await;
        match rebuilt {
            Some(snapshot) => {
                let docs = Arc::clone(&snapshot.docs);
                guard[index] = Some(snapshot);
                docs
            }
            // A failed rebuild serves the last good index; it stays stale, so
            // the next request tries again instead of pinning the failure.
            None => guard[index]
                .as_ref()
                .map(|snapshot| Arc::clone(&snapshot.docs))
                .unwrap_or_default(),
        }
    }

    /// Whether the cached snapshot still describes what is on disk.
    ///
    /// Two things make an index stale: a page changed (`stamp`), or the
    /// navigation changed. The second cannot be derived from page stamps — a
    /// slug that was just added to `docs/README.md` is not in `docs` yet, so no
    /// page stamp can report it. That is what `snapshot.nav` is for.
    ///
    /// Resolution runs with the *requested* language, not the language that
    /// answered: adding `docs/zh/<slug>.md` for a slug that used to fall back
    /// to the flat English tree changes the answer, and only the requested
    /// language notices.
    fn is_fresh(&self, snapshot: &Snapshot, lang: &str) -> bool {
        !snapshot.docs.is_empty()
            && snapshot.nav == nav_stamps(&self.config.docs_dir, lang)
            && snapshot.docs.iter().all(|doc| {
                match resolve(&self.config.docs_dir, lang, &doc.meta.slug) {
                    Some((path, actual_lang)) => {
                        actual_lang == doc.meta.lang && stamp_of(&path) == Some(doc.stamp)
                    }
                    None => false,
                }
            })
    }
}

/// Resolve a slug for a language: requested tree, then the flat legacy tree,
/// then the other language.
///
/// The flat `docs/*.md` tree is the historical English layout, so a page served
/// from it reports `en`.
fn resolve(docs_dir: &Path, lang: &str, slug: &str) -> Option<(PathBuf, String)> {
    let preferred = docs_dir.join(lang).join(format!("{slug}.md"));
    if preferred.is_file() {
        return Some((preferred, lang.to_owned()));
    }
    let legacy = docs_dir.join(format!("{slug}.md"));
    if legacy.is_file() {
        return Some((legacy, "en".to_owned()));
    }
    let other = if lang == "zh" { "en" } else { "zh" };
    let fallback = docs_dir.join(other).join(format!("{slug}.md"));
    if fallback.is_file() {
        return Some((fallback, other.to_owned()));
    }
    None
}

/// Read and render every page listed in the navigation for one language.
///
/// Synchronous on purpose: it does blocking file I/O and comrak rendering, and
/// is only ever called from the blocking pool (see [`AppState::docs_for`]).
fn build(config: &Config, lang: &str) -> Snapshot {
    // Stamped before reading, so an index edited mid-build yields a snapshot
    // that already looks stale and is rebuilt on the next request.
    let nav = nav_stamps(&config.docs_dir, lang);
    let mut docs = Vec::new();
    for group in nav::groups(&config.docs_dir, lang) {
        for slug in &group.slugs {
            let Some((path, actual_lang)) = resolve(&config.docs_dir, lang, slug) else {
                continue;
            };
            // Stamp before reading: an edit that lands between the stamp and
            // the read then leaves the stamp older than the bytes, so the next
            // request rebuilds instead of pinning stale content.
            let Some(stamp) = stamp_of(&path) else {
                continue;
            };
            let Ok(source) = std::fs::read_to_string(&path) else {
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
            let rendered = markdown::render(&source, &config.repo_url, &actual_lang, source_dir);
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
    Snapshot {
        docs: Arc::new(docs),
        nav,
    }
}

impl AppState {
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
            served_in_requested_lang: doc.meta.lang == lang,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A throwaway docs tree. No `tempfile` dependency for two tests' worth of
    /// directories: a pid+counter name under the OS temp dir, removed on drop.
    struct TempDocs {
        root: PathBuf,
    }

    impl TempDocs {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let name = format!(
                "pir-site-state-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let root = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("zh")).expect("create docs tree");
            Self { root }
        }

        fn write(&self, relative: &str, source: &str) {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create parent");
            }
            std::fs::write(path, source).expect("write doc");
        }

        /// Wait until the filesystem clock has moved past the last write, so
        /// the stamp comparison below cannot see "same millisecond, same
        /// length" for an edit that did happen.
        fn tick(&self) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        fn state(&self) -> AppState {
            AppState::new(Config {
                web_dir: self.root.join("web"),
                docs_dir: self.root.clone(),
                repo_url: "https://example.invalid".to_owned(),
                version: "0.0.0".to_owned(),
                protocol_version: 0,
                catalog: crate::stats::CatalogStats {
                    providers: 0,
                    models: 0,
                },
            })
        }
    }

    impl Drop for TempDocs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn slugs(docs: &[DocMeta]) -> Vec<&str> {
        docs.iter().map(|doc| doc.slug.as_str()).collect()
    }

    #[tokio::test]
    async fn a_page_added_to_the_nav_index_appears_without_touching_other_files() {
        // The bug: `stamps_match` only revalidated pages already in the index,
        // so adding `docs/new.md` and listing it in `docs/README.md` left it
        // 404 until some *existing* file changed.
        let tree = TempDocs::new();
        tree.write(
            "README.md",
            "# Docs\n\n## Start\n\n| Page | Contents |\n|---|---|\n| [a.md](a.md) | A |\n",
        );
        tree.write("a.md", "# A\n\nfirst page.\n");

        let state = tree.state();
        assert_eq!(slugs(&state.doc_list("en").await), vec!["a"]);

        tree.tick();
        tree.write("new.md", "# New\n\nsecond page.\n");
        tree.write("README.md", "# Docs\n\n## Start\n\n| Page | Contents |\n|---|---|\n| [a.md](a.md) | A |\n| [new.md](new.md) | New |\n");

        assert_eq!(
            slugs(&state.doc_list("en").await),
            vec!["a", "new"],
            "a page announced by the nav index must be visible on the next request"
        );
        assert!(
            state.doc_page("en", "new").await.is_some(),
            "the new page must not 404"
        );
    }

    #[tokio::test]
    async fn a_page_deleted_from_the_nav_index_disappears() {
        let tree = TempDocs::new();
        tree.write("README.md", "# Docs\n\n## Start\n\n| Page | Contents |\n|---|---|\n| [a.md](a.md) | A |\n| [b.md](b.md) | B |\n");
        tree.write("a.md", "# A\n\nfirst page.\n");
        tree.write("b.md", "# B\n\nsecond page.\n");

        let state = tree.state();
        assert_eq!(slugs(&state.doc_list("en").await), vec!["a", "b"]);

        tree.tick();
        tree.write(
            "README.md",
            "# Docs\n\n## Start\n\n| Page | Contents |\n|---|---|\n| [a.md](a.md) | A |\n",
        );

        assert_eq!(slugs(&state.doc_list("en").await), vec!["a"]);
    }

    #[tokio::test]
    async fn a_new_translation_in_the_requested_language_re_resolves_the_page() {
        // `zh` had no page, so the flat English file answered. Adding
        // `docs/zh/a.md` changes both `lang` and the served-in-requested flag;
        // the cache must notice even though the English file is untouched.
        let tree = TempDocs::new();
        tree.write(
            "README.md",
            "# Docs\n\n## Start\n\n| Page | Contents |\n|---|---|\n| [a.md](a.md) | A |\n",
        );
        tree.write(
            "zh/README.md",
            "# 文档\n\n## 开始\n\n| 页面 | 内容 |\n|---|---|\n| [a.md](a.md) | A |\n",
        );
        tree.write("a.md", "# A\n\nEnglish body.\n");

        let state = tree.state();
        let page = state.doc_page("zh", "a").await.expect("fallback page");
        assert_eq!(page.lang, "en");
        assert!(
            !page.served_in_requested_lang,
            "an English fallback is not in the requested language"
        );

        tree.tick();
        tree.write("zh/a.md", "# A\n\n中文正文。\n");

        let page = state.doc_page("zh", "a").await.expect("translated page");
        assert_eq!(page.lang, "zh");
        assert!(
            page.served_in_requested_lang,
            "a page in the requested language must report true"
        );
    }

    #[tokio::test]
    async fn served_in_requested_lang_is_true_for_a_page_in_the_requested_language() {
        let tree = TempDocs::new();
        tree.write(
            "README.md",
            "# Docs\n\n## Start\n\n| Page | Contents |\n|---|---|\n| [a.md](a.md) | A |\n",
        );
        tree.write("a.md", "# A\n\nEnglish body.\n");

        let state = tree.state();
        let page = state.doc_page("en", "a").await.expect("page");
        assert_eq!(page.lang, "en");
        assert!(page.served_in_requested_lang);
    }

    #[test]
    fn resolve_prefers_the_requested_tree_then_flat_then_other() {
        let tree = TempDocs::new();
        tree.write("a.md", "# A\n");
        tree.write("zh/b.md", "# B\n");

        let docs = &tree.root;
        // Requested tree wins.
        assert_eq!(
            resolve(docs, "zh", "b"),
            Some((docs.join("zh").join("b.md"), "zh".to_owned()))
        );
        // Then the flat legacy tree, reported as `en`.
        assert_eq!(
            resolve(docs, "zh", "a"),
            Some((docs.join("a.md"), "en".to_owned()))
        );
        // Then the other language's tree.
        tree.write("zh/c.md", "# C\n");
        assert_eq!(
            resolve(docs, "en", "c"),
            Some((docs.join("zh").join("c.md"), "zh".to_owned()))
        );
        // Absent everywhere.
        assert_eq!(resolve(docs, "en", "missing"), None);
    }

    #[test]
    fn a_slug_that_would_escape_the_docs_tree_is_rejected() {
        for slug in ["", ".", "..", "../secret", "a/b", "a\\b", ".hidden", "a.b"] {
            assert!(!AppState::is_valid_slug(slug), "{slug:?} must be rejected");
        }
        for slug in ["cli", "getting-started", "a_b", "v2"] {
            assert!(AppState::is_valid_slug(slug), "{slug:?} must be accepted");
        }
    }
}
