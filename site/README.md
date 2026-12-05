# pir site

The project website: a Vue 3 + TypeScript single-page app, served by a small
Rust server that renders the repository's markdown docs on request.

Nothing here is built into the published crate. The root `Cargo.toml` `include`
whitelist does not list `site/`, so `cargo package` never ships it.

## Layout

```
site/
├── server/          crate `pir-site` (axum): SPA + docs API + install scripts
│   └── src/
│       ├── main.rs           clap args, LAN address detection
│       ├── api.rs            /api/site, /api/docs{,/index,/{slug}}
│       ├── state.rs          per-language docs index keyed on (mtime, len)
│       ├── nav.rs            navigation parsed from docs/README.md and docs/zh/README.md
│       ├── markdown.rs       comrak → HTML + TOC + search text
│       └── static_files.rs   dist/ with traversal guards; SPA fallback
└── web/             the app (Vite + Vue 3 + TypeScript)
    ├── public/      install.sh, install.ps1, favicon, OG image
    └── src/
        ├── router/  `/` (English) and `/zh` route trees
        ├── i18n/    message catalogues + `localizedPath`
        ├── data/    technical facts (commands/numbers/names, never translated)
        ├── views/   Home, Features, DocsIndex, Doc, CLI, SDK
        └── components/{layout,home,doc,ui}
```

## Run it

```bash
# 1. build the SPA once (or use `npm run watch` while editing)
cd site/web && npm install && npm run build

# 2. serve it
cd ../..          # repository root
cargo run -p pir-site            # 0.0.0.0:8787, logs the LAN URL too
```

`--addr 127.0.0.1:8787` keeps it local-only. `--web`, `--docs` and `--repo`
override the defaults.

## Why the docs are not in the bundle

The server reads `docs/<slug>.md` (English) or `docs/zh/<slug>.md` per request
and re-renders only when the file's `(mtime, byte length)` pair changed. Editing
a page in `docs/` shows up on the next browser refresh — no frontend rebuild, no
restart. That is why the site is not a static export.

Editing `.vue`/`.ts` still needs a rebuild; `npm run watch` keeps `dist/` fresh
and the server reads it from disk every request.

## Language

Both trees are real routes: `/docs/cli` is English, `/zh/docs/cli` is Chinese,
and the URL alone decides the language (no cookie, no redirect). A page missing
from `docs/zh/` falls back to English and the response says so through
`translated: false`, which the reader shows as a one-line notice.

Technical facts — commands, flag names, settings keys, version numbers,
provider names — live in `src/data/*.ts` and are identical in both locales. A
translated `--check` would be a bug; only the prose around it is `{ en, zh }`.

## Install scripts

`public/install.sh` and `public/install.ps1` are served from the site root, so
the command a visitor copies points at whichever host they are reading from.
Both resolve the latest release from the GitHub API, download the archive for
the platform, and verify it against `SHA256SUMS.txt`. `PIR_DOWNLOAD_BASE`
points them at a mirror with the same `<base>/<tag>/<asset>` layout.

## Checks

```bash
cd site/web && npm run typecheck && npm run build   # vue-tsc + Vite
cargo fmt --all -- --check
cargo clippy -p pir-site --all-targets -- -D warnings
```

The repository hygiene gate (`tests/suites/forbidden_files.rs`) exempts
`site/` because this is a TypeScript app by design; `site/web/node_modules/`,
`site/web/dist/` and `site/server/target/` are gitignored, so no dependency tree
or build output can be committed.
