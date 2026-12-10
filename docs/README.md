# pir documentation

pir is a Rust reimplementation of the `pi` coding agent. This is the English
handbook; [`zh/`](zh/) mirrors it. Start with the task you have, not the feature
list.

## Start here

| Page | Contents |
|---|---|
| [getting-started.md](getting-started.md) | Install, first run, auth, common flows, where files live |
| [cli.md](cli.md) | Every subcommand, global flag, and exit code |
| [sessions-and-jobs.md](sessions-and-jobs.md) | Sessions, checkpoints, background jobs, durable tasks |

## Guides

| Page | Contents |
|---|---|
| [providers.md](providers.md) | Model resolution, `models.json`, adapters, credentials, virtual models |
| [extensions.md](extensions.md) | JS/TS extensions, the `pi`/`ctx` API, Code Mode, limits |
| [hooks.md](hooks.md) | Every hook/event: both faces, payloads, dispatch budgets, the machine-checked matrix |
| [customization.md](customization.md) | Skills, prompt templates, packages |
| [builtins.md](builtins.md) | Every builtin, its cargo feature, and the mode family (`mode`, `foreman`, `plan`) |
| [mcp.md](mcp.md) | MCP config, `pir mcp`, the built-in `sd` server, tool exposure |
| [remote.md](remote.md) | RPC, server/client, security model, the phone relay |
| [foreman.md](foreman.md) | Lane sizing, delegation, approvals, worktrees, `--check` |
| [tui.md](tui.md) | Terminal UI, keybindings, themes |

## Reference

| Page | Contents |
|---|---|
| [settings.md](settings.md) | All 68 `settings.json` keys and performance profiles |
| [environment-variables.md](environment-variables.md) | Every `PI_*` / `PIR_*` variable |
| [architecture.md](architecture.md) | Workspace crates, feature graph, test paths |
| [durable-spec.md](durable-spec.md) | Durable kernel: records, storage, tasks |
| [sdk.md](sdk.md) | Rust SDK: builder, events, embedding, packaging |

## Project

| Page | Contents |
|---|---|
| [`../README.md`](../README.md) | Install, status, release gate, security summary |
| [`../RESULTS.md`](../RESULTS.md) | Current status, gates, performance, residuals (Chinese) |
| [`../MAPPING.md`](../MAPPING.md) | Per-module TS → Rust port map |
| [`archive/README.md`](archive/README.md) | Historical plans, audits, and superseded specs |
| [`../UPDATING.md`](../UPDATING.md) | Procedure for absorbing a new upstream release |
| [archive/upstream-drift-status-v1.8.md](archive/upstream-drift-status-v1.8.md) | Per-commit audit of `v1.5.2..v1.8.0` (historical) |

English is canonical. A Chinese page that does not exist yet falls back to
English on the site.

## Maintaining these docs

Run `python -I scripts/check_docs.py` from the repository root. It verifies
relative links, that every `settings.json` key and `PI_*`/`PIR_*` variable is
documented, the protocol version, the catalog counts, and CLI subcommand
coverage. The archive is historical and is not checked for accuracy.
