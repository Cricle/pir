use super::*;

// ---------------------------------------------------------------------------
// Directory walk (`ctx_index(path: <dir>)`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct WalkedFile {
    pub path: PathBuf,
    /// Slash-separated path relative to the walk root.
    pub relative: String,
}

pub(super) struct IgnoreRule {
    pub(super) pattern: String,
    pub(super) dir_only: bool,
    pub(super) anchored: bool,
}

/// Work actually performed by one directory walk (hidden test seam: proves
/// the walk stops at the file cap instead of traversing/sorting whole trees).
#[derive(Debug, Clone, Copy, Default)]
pub struct WalkStats {
    /// Number of directories whose entries were listed.
    pub directories: usize,
    /// Number of directory entries read (bounded by
    /// [`WALK_MAX_ENTRIES_PER_DIR`] per directory).
    pub entries: usize,
}

/// Bounded, symlink-free walk with the fixed extension allow-list and the
/// built-in directory skip list. `.gitignore` at the walk root is applied
/// (simple globs; cheap, no git invocation).
pub fn walk_directory(root: &Path) -> Result<Vec<WalkedFile>, String> {
    let mut stats = WalkStats::default();
    walk_directory_bounded(root, WALK_MAX_FILES, &mut stats)
}

/// Walk at most `max_files` allowed files, reporting the work performed.
pub(super) fn walk_directory_bounded(
    root: &Path,
    max_files: usize,
    stats: &mut WalkStats,
) -> Result<Vec<WalkedFile>, String> {
    let metadata = std::fs::metadata(root)
        .map_err(|error| format!("cannot stat `{}`: {error}", root.display()))?;
    if !metadata.is_dir() {
        return Err(format!("`{}` is not a directory", root.display()));
    }
    let rules = read_gitignore(root);
    let mut files = Vec::new();
    walk_dir(root, root, 0, &rules, &mut files, max_files, stats)?;
    Ok(files)
}

/// Hidden test seam: run the walk and report `(files, dirs, entries)`, so a
/// bounded-walk test can assert a pathological subtree was never listed
/// without relying on timing.
pub fn walk_directory_probe(
    root: &Path,
    max_files: usize,
) -> Result<(usize, usize, usize), String> {
    let mut stats = WalkStats::default();
    let files = walk_directory_bounded(root, max_files, &mut stats)?;
    Ok((files.len(), stats.directories, stats.entries))
}

pub(super) fn walk_dir(
    root: &Path,
    dir: &Path,
    depth: usize,
    rules: &[IgnoreRule],
    files: &mut Vec<WalkedFile>,
    max_files: usize,
    stats: &mut WalkStats,
) -> Result<(), String> {
    // Stop as soon as the file budget is spent: no further directory is
    // listed, let alone sorted. The directory budget independently bounds a
    // tree that never produces files.
    if files.len() >= max_files || stats.directories >= WALK_MAX_DIRECTORIES {
        return Ok(());
    }
    stats.directories += 1;
    let entries = std::fs::read_dir(dir)
        .map_err(|error| format!("cannot read directory `{}`: {error}", dir.display()))?;
    // Bounded breadth: read at most WALK_MAX_ENTRIES_PER_DIR entries, then
    // sort only that window. A flat directory of hundreds of thousands of
    // entries costs one bounded scan instead of an unbounded collect+sort.
    let mut paths: Vec<PathBuf> = Vec::new();
    for (scanned, entry) in entries.enumerate() {
        if scanned >= WALK_MAX_ENTRIES_PER_DIR {
            break;
        }
        stats.entries += 1;
        let Ok(entry) = entry else {
            continue;
        };
        paths.push(entry.path());
    }
    paths.sort();

    // Files first, then subdirectories: if this directory already supplies
    // the remaining budget, no subtree is listed at all.
    let mut subdirectories: Vec<PathBuf> = Vec::new();
    for path in paths {
        if files.len() >= max_files {
            break;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        // Never follow symlinks: cycles and escape-by-link are both avoided.
        if metadata.file_type().is_symlink() {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if metadata.is_dir() {
            if WALK_SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            if depth >= WALK_MAX_DEPTH {
                continue;
            }
            if is_ignored(rules, &relative, &name, true) {
                continue;
            }
            subdirectories.push(path);
        } else if metadata.is_file() {
            if metadata.len() > MAX_INDEX_FILE_BYTES {
                continue;
            }
            let extension = path
                .extension()
                .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if !WALK_EXTENSIONS.contains(&extension.as_str()) {
                continue;
            }
            if is_ignored(rules, &relative, &name, false) {
                continue;
            }
            files.push(WalkedFile { path, relative });
        }
    }
    for path in subdirectories {
        if files.len() >= max_files {
            break;
        }
        walk_dir(root, &path, depth + 1, rules, files, max_files, stats)?;
    }
    Ok(())
}

pub(super) fn read_gitignore(root: &Path) -> Vec<IgnoreRule> {
    let Ok(contents) = std::fs::read_to_string(root.join(".gitignore")) else {
        return Vec::new();
    };
    let mut rules = Vec::new();
    for raw in contents.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        let dir_only = line.ends_with('/');
        let line = line.trim_end_matches('/');
        let anchored = line.starts_with('/');
        let line = line.trim_start_matches('/');
        if line.is_empty() {
            continue;
        }
        rules.push(IgnoreRule {
            pattern: line.to_owned(),
            dir_only,
            anchored,
        });
    }
    rules
}

pub(super) fn is_ignored(rules: &[IgnoreRule], relative: &str, name: &str, is_dir: bool) -> bool {
    rules.iter().any(|rule| {
        if rule.dir_only && !is_dir {
            return false;
        }
        if rule.anchored {
            glob_match(&rule.pattern, relative)
        } else {
            glob_match(&rule.pattern, name) || glob_match(&rule.pattern, relative)
        }
    })
}

/// Tiny gitignore glob: `*` (any run), `?` (one char), literals. `*` may cross
/// `/` — deliberately permissive; the goal is cheap default noise filtering.
pub(super) fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut p = 0usize;
    let mut t = 0usize;
    let mut star: Option<usize> = None;
    let mut star_text = 0usize;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            star_text = t;
            p += 1;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            star_text += 1;
            t = star_text;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// Content type for an indexed file extension.
pub fn content_type_for_extension(extension: &str) -> &'static str {
    match extension {
        "md" | "mdx" => "markdown",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "ts" | "tsx" | "js" | "jsx" | "py" | "rs" | "go" | "sh" => "code",
        _ => "text",
    }
}
