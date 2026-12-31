//! Document navigation, derived from each language's own index page.
//!
//! The index page is the information architecture for that language — the flat
//! `docs/README.md` for English, `docs/zh/README.md` for Chinese. It groups
//! pages under `## ...` headings and links each one from a table row. Parsing
//! it means the site navigation follows the repository instead of a
//! hand-maintained list that silently goes stale.
//!
//! If the table cannot be parsed (the file was reorganised, or a language tree
//! does not exist yet), every `.md` in the two trees is still listed under one
//! fallback group, so a broken parse costs the grouping, never the pages.

use std::path::{Path, PathBuf};

pub struct Group {
    pub title: String,
    pub slugs: Vec<String>,
}

/// The files [`groups`] parses, in its own precedence order: the language's own
/// index first, the legacy flat index second. Both are named whether or not
/// they exist on disk, so the docs index can stamp them — a **new** page is
/// announced by a change to one of these files, never by a page stamp.
pub fn index_paths(docs_dir: &Path, lang: &str) -> [PathBuf; 2] {
    [
        docs_dir.join(lang).join("README.md"),
        docs_dir.join("README.md"),
    ]
}

/// `[name](cli.md)` → `Some("cli")`; anything with a path (`../README.md`) or
/// no `.md` suffix is not a doc page and is ignored.
fn slug_from_link(target: &str) -> Option<String> {
    let path = target.split('#').next()?.trim();
    let stem = path.strip_suffix(".md")?;
    if stem.is_empty()
        || stem.contains('/')
        || stem.contains('\\')
        || stem.contains("..")
        || stem.starts_with('.')
    {
        return None;
    }
    if stem
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        Some(stem.to_owned())
    } else {
        None
    }
}

/// The first `[...](...)` link in a table cell, if any.
fn first_link(cell: &str) -> Option<&str> {
    let open = cell.find('[')?;
    let close = cell[open..].find(']')? + open;
    let rest = cell.get(close + 1..)?.trim_start();
    let rest = rest.strip_prefix('(')?;
    let end = rest.find(')')?;
    rest.get(..end)
}

/// Navigation for one language: its own index first, the legacy flat index
/// second, and a filesystem listing as the last resort.
pub fn groups(docs_dir: &Path, lang: &str) -> Vec<Group> {
    for index in index_paths(docs_dir, lang) {
        let parsed = std::fs::read_to_string(index)
            .ok()
            .map(|source| parse(&source))
            .unwrap_or_default();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    fallback(docs_dir, lang)
}

fn parse(source: &str) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut current: Option<Group> = None;
    let mut in_table = false;

    for line in source.lines() {
        let trimmed = line.trim();

        if let Some(heading) = trimmed.strip_prefix("## ") {
            if let Some(group) = current.take() {
                if !group.slugs.is_empty() {
                    groups.push(group);
                }
            }
            in_table = false;
            current = Some(Group {
                title: heading.trim().to_owned(),
                slugs: Vec::new(),
            });
            continue;
        }

        let is_table_line = trimmed.starts_with('|');
        if !is_table_line {
            in_table = false;
            continue;
        }

        // The separator row is made only of dashes, colons and pipes; the
        // header row names its columns. Both are skipped, and neither test can
        // swallow a data row (a page titled "Page" is still listed).
        let cells: Vec<&str> = trimmed
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        let is_separator = !cells.is_empty()
            && cells
                .iter()
                .all(|cell| !cell.is_empty() && cell.chars().all(|c| matches!(c, '-' | ':')));
        let is_header = !cells.is_empty()
            && cells
                .iter()
                .all(|cell| matches!(*cell, "Page" | "Contents" | "页面" | "内容" | ""));
        if is_separator || is_header {
            in_table = true;
            continue;
        }
        if !in_table {
            continue;
        }

        let first = cells.first().copied().unwrap_or_default();
        let Some(target) = first_link(first) else {
            continue;
        };
        let Some(slug) = slug_from_link(target) else {
            continue;
        };
        if seen.contains(&slug) {
            continue;
        }
        seen.push(slug.clone());
        if let Some(group) = current.as_mut() {
            group.slugs.push(slug);
        }
    }

    if let Some(group) = current {
        if !group.slugs.is_empty() {
            groups.push(group);
        }
    }
    groups
}

/// Every readable `.md` in the language tree (then the legacy root), grouped as
/// one list. `README.md` itself is the navigation source, so it is skipped.
fn fallback(docs_dir: &Path, lang: &str) -> Vec<Group> {
    let mut slugs: Vec<String> = Vec::new();
    for directory in [docs_dir.join(lang), docs_dir.to_path_buf()] {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if path.extension().is_some_and(|ext| ext == "md")
                && stem != "README"
                && !slugs.iter().any(|slug| slug == stem)
            {
                slugs.push(stem.to_owned());
            }
        }
    }
    slugs.sort();
    vec![Group {
        title: "Docs".to_owned(),
        slugs,
    }]
}
