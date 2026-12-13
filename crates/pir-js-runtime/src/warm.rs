//! Install-time warm pass: compile on-disk extension modules to QuickJS
//! bytecode before the first session starts.
//!
//! [`super::bytecode_cache`] already removes the per-start SWC/compile cost
//! for every module it has seen, but the first start after an install still
//! pays it. `pir install` / `pir update` know the package's extension entry
//! points up front, so the work can move to install time: this module walks
//! each entry's static import graph, transpiles and compiles every ESM file it
//! reaches, and stores the blobs through the same cache API the runtime uses.
//! A later `pir` start then loads every module from bytecode.
//!
//! This is the one part of an ahead-of-time story that transfers to a
//! plugin host: the artifact is generated once, out of band, and consumption
//! never runs a compiler. (Compiling *plugin source to native code* does not
//! transfer — it needs a different plugin ABI; see `docs/extensions.md`.)
//!
//! Contract:
//!
//! - **Compile only, never execute.** `Module::declare` parses, resolves the
//!   syntactic surface and emits bytecode; module bodies do not run. Warming a
//!   package therefore cannot trigger a plugin's side effects, which matters
//!   for installs into a project whose extensions are not trusted yet.
//! - **Best-effort.** A read failure, a file that does not parse, a missing
//!   relative import, an unsupported specifier: each is counted and skipped.
//!   The runtime's own miss path stays the fallback, so a partial warm is
//!   never worse than no warm.
//! - **Same key, same options.** The key is `bytecode_cache::key(module_name,
//!   raw bytes)` and the blob is written with
//!   [`super::aot::module_write_options`], i.e. exactly what the loader does at
//!   run time. A warmed entry is byte-for-byte the blob the loader would have
//!   written itself.
//! - **Bounded.** A budget caps files visited and total source bytes so a
//!   pathological package (a deep import graph, a vendored bundle) cannot turn
//!   an install into a long scan. `PIR_EXT_WARM=0` disables the pass, and
//!   `PIR_EXT_BYTECODE_CACHE=0` already disables the cache it feeds.
//!
//! Only ESM files are warmed. CommonJS entries and JSON are not cached by the
//! runtime either (their wrappers are cheap and the CJS lexer wants the file's
//! text), so warming them would write blobs nothing reads.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rquickjs::{Context, Module, Runtime};

use super::loader::npm_resolve::{module_kind, ModuleKind};

/// Environment switch: `0`, `false` or `off` disables the warm pass.
pub const ENV_WARM: &str = "PIR_EXT_WARM";

/// Largest number of modules one install may compile.
///
/// The extension set this serves is a package's own entry plus its relative
/// helpers — single digits for real plugins, low tens for a package with a
/// shared library directory. The cap is a safety valve for a pathological
/// graph, not a target.
const MAX_WARM_FILES: usize = 512;

/// Aggregate raw-source budget for one warm pass. Matches the bytecode
/// cache's own per-process memory ceiling so a warm pass cannot exceed what
/// the cache is willing to hold.
const MAX_WARM_SOURCE_BYTES: u64 = 32 * 1024 * 1024;

/// One file that could not be warmed, for the install line's diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmFailure {
    /// The path (`display`), for the diagnostic only.
    pub path: String,
    /// Why it was skipped: read/parse/kind reason.
    pub reason: String,
}

/// Outcome of one warm pass, for the caller's one-line report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WarmStats {
    /// Modules that already had a cache blob (no work done).
    pub cached: usize,
    /// Modules compiled and stored by this pass.
    pub compiled: usize,
    /// Modules that could not be warmed (see [`Self::failures`]).
    pub failed: usize,
    /// Raw source bytes read across the pass.
    pub source_bytes: u64,
    /// Whether a budget stopped the walk before the graph was exhausted.
    pub truncated: bool,
    /// The first failures, capped for the caller's message.
    pub failures: Vec<WarmFailure>,
}

impl WarmStats {
    /// Total modules visited, cached or compiled.
    pub fn visited(&self) -> usize {
        self.cached + self.compiled
    }

    /// One line for `pir install`/`pir update` output.
    pub fn summary(&self, elapsed_ms: u128) -> String {
        let mut line = format!(
            "Warmed {} extension module(s) ({} cached) in {elapsed_ms}ms",
            self.visited(),
            self.cached
        );
        if self.failed > 0 {
            line.push_str(&format!(", {} skipped", self.failed));
        }
        if self.truncated {
            line.push_str(" [budget reached]");
        }
        line
    }
}

/// Whether the operator asked for the warm pass in this process.
///
/// On by default: it only moves work that a first start would do anyway, and
/// it writes nothing the runtime cannot rewrite on a miss. `0`/`false`/`off`
/// disables it for an operator who wants installs to stay off the cache.
pub fn enabled() -> bool {
    !matches!(
        std::env::var(ENV_WARM).ok().as_deref(),
        Some("0") | Some("false") | Some("off")
    )
}

/// Warm every module reachable from `entries`.
///
/// `entries` are extension entry FILES (already discovered: a directory input
/// is resolved by the caller through [`super::discover_extensions`]). Returns
/// statistics; never fails — a caller reports the line and moves on.
///
/// The pass is synchronous by design: install commands are synchronous, and
/// the work is bounded by the budgets above. It creates one throwaway engine
/// runtime for the whole pass.
pub fn warm_entries(entries: &[PathBuf]) -> WarmStats {
    let mut stats = WarmStats::default();
    if !enabled() || !super::bytecode_cache::enabled() || entries.is_empty() {
        return stats;
    }

    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            stats.failures.push(WarmFailure {
                path: "<runtime>".to_owned(),
                reason: format!("quickjs runtime: {error}"),
            });
            stats.failed += 1;
            return stats;
        }
    };
    runtime.set_loader(super::aot::AnyResolver, super::aot::StubLoader);
    let context = match Context::full(&runtime) {
        Ok(context) => context,
        Err(error) => {
            stats.failures.push(WarmFailure {
                path: "<context>".to_owned(),
                reason: format!("quickjs context: {error}"),
            });
            stats.failed += 1;
            return stats;
        }
    };

    context.with(|ctx| {
        let mut queue: VecDeque<PathBuf> = VecDeque::new();
        let mut seen: std::collections::BTreeSet<PathBuf> = Default::default();
        for entry in entries {
            let Some(real) = canonical_file(entry) else {
                stats.failures.push(WarmFailure {
                    path: entry.display().to_string(),
                    reason: "not a real file".to_owned(),
                });
                stats.failed += 1;
                continue;
            };
            if seen.insert(real.clone()) {
                queue.push_back(real);
            }
        }

        while let Some(path) = queue.pop_front() {
            if stats.visited() >= MAX_WARM_FILES {
                stats.truncated = true;
                break;
            }
            // Only ESM files have a runtime cache key; CJS/JSON/native are
            // skipped silently (they cost nothing to re-wrap).
            if module_kind(&path) != ModuleKind::Esm {
                continue;
            }
            let raw = match std::fs::read(&path) {
                Ok(raw) => raw,
                Err(error) => {
                    stats.failures.push(WarmFailure {
                        path: path.display().to_string(),
                        reason: format!("read: {error}"),
                    });
                    stats.failed += 1;
                    continue;
                }
            };
            if stats.source_bytes.saturating_add(raw.len() as u64) > MAX_WARM_SOURCE_BYTES {
                stats.truncated = true;
                break;
            }
            stats.source_bytes += raw.len() as u64;

            let name = super::loader::module_name_for(&path);
            // A source too small to repay a blob transaction is not cached by
            // the runtime either (see `bytecode_cache::worth_caching`), so
            // warming it would only write a blob nothing reads. Its imports
            // still have to be followed — a small entry can reach a large
            // helper — so the scan below runs first.
            let key = super::bytecode_cache::worth_caching(raw.len())
                .then(|| super::bytecode_cache::key(&name, &raw));
            let text = match String::from_utf8(raw) {
                Ok(text) => text,
                Err(_) => {
                    stats.failures.push(WarmFailure {
                        path: path.display().to_string(),
                        reason: "not UTF-8".to_owned(),
                    });
                    stats.failed += 1;
                    continue;
                }
            };

            // Enqueue this file's relative imports BEFORE the cache test: a
            // partially warm graph (a package update that changed only the
            // entry) must still reach the siblings that lost their blobs.
            // Scanning the raw source rather than the transpiled text is a
            // superset — transpiling only strips types, so every surviving
            // specifier is present here too, plus `import type` targets that
            // never load at run time. Warming those costs one bounded compile
            // and is harmless; missing a real one would defeat the pass.
            for dep in super::loader::scan_dependencies(&text) {
                if let Some(target) = super::loader::resolve_relative_module(&path, &dep.specifier)
                {
                    if seen.insert(target.clone()) {
                        queue.push_back(target);
                    }
                }
            }

            let Some(key) = key else {
                // Below the cache cutoff: the runtime compiles it directly.
                continue;
            };

            if super::bytecode_cache::get(&key).is_some() {
                stats.cached += 1;
                continue;
            }

            let sanitized = super::loader::sanitize_module_source(text);
            let actual = path.to_string_lossy();
            let js = match super::transpile::transpile(&actual, &sanitized) {
                Ok(js) => js,
                Err(error) => {
                    stats.failures.push(WarmFailure {
                        path: path.display().to_string(),
                        reason: error,
                    });
                    stats.failed += 1;
                    continue;
                }
            };

            let module = match Module::declare(ctx.clone(), name.as_bytes().to_vec(), js) {
                Ok(module) => module,
                Err(error) => {
                    clear_exception(&ctx);
                    stats.failures.push(WarmFailure {
                        path: path.display().to_string(),
                        reason: format!("compile: {error}"),
                    });
                    stats.failed += 1;
                    continue;
                }
            };
            match module.write(super::aot::module_write_options()) {
                Ok(bytes) => {
                    super::bytecode_cache::put(&key, &bytes);
                    stats.compiled += 1;
                }
                Err(error) => {
                    clear_exception(&ctx);
                    stats.failures.push(WarmFailure {
                        path: path.display().to_string(),
                        reason: format!("write: {error}"),
                    });
                    stats.failed += 1;
                }
            }
        }
    });

    stats
}

/// Warm the modules reachable from a directory of extension resources: the
/// caller's package resource paths are directories or files, so the entry
/// list is discovered exactly as the runtime would discover it.
pub fn warm_paths(paths: &[PathBuf]) -> WarmStats {
    let discovery = super::loader::discover_extensions(paths);
    let entries: Vec<PathBuf> = discovery
        .extensions
        .into_iter()
        .map(|ext| ext.path)
        .collect();
    warm_entries(&entries)
}

/// Convenience wrapper: warm with timing and return the caller-facing line.
pub fn warm_and_report(paths: &[PathBuf]) -> Option<String> {
    if !enabled() || paths.is_empty() {
        return None;
    }
    let started = Instant::now();
    let stats = warm_paths(paths);
    // Nothing reachable and nothing failed: this package contributes no
    // extension modules, so there is no line to print.
    if stats.visited() == 0 && stats.failed == 0 {
        return None;
    }
    Some(stats.summary(started.elapsed().as_millis()))
}

fn canonical_file(path: &Path) -> Option<PathBuf> {
    let path = std::fs::canonicalize(path).ok()?;
    path.is_file().then_some(path)
}

fn clear_exception(ctx: &rquickjs::Ctx<'_>) {
    if ctx.has_exception() {
        let _ = ctx.catch();
    }
}
