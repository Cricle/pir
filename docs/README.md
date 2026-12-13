# pir documentation

pir is a Rust reimplementation of the `pi` coding agent. This is the English
handbook; [`zh/`](zh/) mirrors it.

The handbook is ordered by what you are about to do. Each layer assumes only the
layers above it, so you can stop reading as soon as your task is covered — the
first three layers are enough to run pir every day.

## 1. Get it running

Install it, learn the one binary's surface, and see what the terminal UI does.

| Page | Contents |
|---|---|
| [getting-started.md](getting-started.md) | Install, first run, auth, common flows, where files live |
| [cli.md](cli.md) | Every subcommand, global flag, and exit code |
| [tui.md](tui.md) | Terminal UI, keybindings, themes |

## 2. Sessions and long work

What survives the process: session files, checkpoints, background jobs, durable
tasks, and the mode that delegates a long task to workers.

| Page | Contents |
|---|---|
| [sessions-and-jobs.md](sessions-and-jobs.md) | Sessions, checkpoints, background jobs, durable tasks |
| [foreman.md](foreman.md) | Lane sizing, delegation, approvals, worktrees, `--check` |

## 3. Configure it

Every knob, every variable, and how a model gets resolved.

| Page | Contents |
|---|---|
| [settings.md](settings.md) | All 68 `settings.json` keys and performance profiles |
| [environment-variables.md](environment-variables.md) | Every `PI_*` / `PIR_*` variable |
| [providers.md](providers.md) | Model resolution, `models.json`, adapters, credentials, virtual models |

## 4. Extend it

Add behaviour without forking: JS/TS modules, hooks, MCP servers, skills, and
the builtins already compiled in.

| Page | Contents |
|---|---|
| [extensions.md](extensions.md) | JS/TS extensions, the `pi`/`ctx` API, Code Mode, limits |
| [hooks.md](hooks.md) | Every hook/event: both faces, payloads, dispatch budgets, the machine-checked matrix |
| [mcp.md](mcp.md) | MCP config, `pir mcp`, the built-in `sd` server, tool exposure |
| [customization.md](customization.md) | Skills, prompt templates, packages |
| [builtins.md](builtins.md) | Every builtin, its cargo feature, and the mode family (`mode`, `foreman`, `plan`) |

## 5. Embed it

Use the crate as a library, or build on the durable kernel directly.

| Page | Contents |
|---|---|
| [sdk.md](sdk.md) | Rust SDK: builder, events, embedding, packaging |
| [architecture.md](architecture.md) | Workspace crates, feature graph, test paths |
| [crate-extraction.md](crate-extraction.md) | Why `pir-session` was extracted, the compaction/session feature limitation |
| [durable-spec.md](durable-spec.md) | Durable kernel: records, storage, tasks |

## 6. Take it to your phone

Run the relay, pair a device, and drive a session from the PWA.

| Page | Contents |
|---|---|
| [phone.md](phone.md) | Relay deployment, device pairing, `/phone-*` commands, the PWA |
| [remote.md](remote.md) | RPC, server/client, security model, wire protocols |

## 7. See the evidence

What a real run on a real gateway actually produced: artefacts, cost, cache hit
rate, screens, and the harness that reproduces them.

| Page | Contents |
|---|---|
| [field-verification.md](field-verification.md) | Field campaign: accuracy, token cost, cache curve, UI frames, quality A/B |

## Project

| Page | Contents |
|---|---|
| [`../README.md`](../README.md) | Install, status, release gate, security summary |
| [`../RESULTS.md`](../RESULTS.md) | Current status, gates, performance, residuals (Chinese) |
| [`../MAPPING.md`](../MAPPING.md) | Per-module TS → Rust port map |
| [`../UPDATING.md`](../UPDATING.md) | Procedure for absorbing a new upstream release |
| [archive/README.md](archive/README.md) | Historical plans, audits, and superseded specs |
| [archive/upstream-drift-status-v1.8.md](archive/upstream-drift-status-v1.8.md) | Per-commit audit of `v1.5.2..v1.8.0` (historical) |

English is canonical. A Chinese page that does not exist yet falls back to
English on the site; [`hooks.md`](hooks.md) is deliberately English-only.

## Maintaining these docs

Run `python -I scripts/check_docs.py` from the repository root. It verifies
relative links and anchors, that every `settings.json` key and `PI_*`/`PIR_*`
variable is documented, the protocol version, the catalog counts, CLI subcommand
coverage, and that the Chinese tree has the same pages, nav rows and sections as
the English one. The archive is historical and is not checked for accuracy.

Adding a page: create `docs/<name>.md` **and** `docs/zh/<name>.md` with the same
`##` headings, add one row to the table under the layer it belongs to in *both*
indexes, then run the check. The site navigation is parsed from this file, so a
page that is not linked here is a page the sidebar cannot show — `python -I
scripts/check_site.py` replays that parser and prints the layers it derives, and
fails if the landing page's doc-entry block names a different set.