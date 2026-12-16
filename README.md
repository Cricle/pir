# Pi in Rust (pir)

A coding agent in pure Rust, reimplementing [`pi`](https://github.com/badlogic/pi-mono):
the same session format, wire protocol, provider catalog and extension API, with
no Node.js, V8 or WASM runtime in the process.

It runs as an interactive TUI, a one-shot printer, a JSON-lines RPC server, or an
embeddable Rust SDK — all on one agent loop. Rendered frames from a real session
are in [Field verification](docs/field-verification.md).

## What it does

- **Sessions that survive.** Every turn is a JSONL entry, byte-compatible with
  `pi`, so a run resumes, forks and compacts. `pir -c` continues, `pir -r` opens
  a picker.
- **Background work.** `pir jobs` runs detached commands that outlive the agent;
  `pir task` runs durable multi-phase work with per-phase budgets and resume.
- **Delegation when it must happen.** `foreman` mode writes delegation into the
  task contract instead of leaving it to the model's judgement, then tracks
  workers and approvals.
- **Extensions in TS/JS.** Skills, prompt templates, hooks, MCP servers and
  packages, with a documented API and per-extension limits.
- **Embeddable.** `pir::sdk` embeds the agent loop with no terminal dependency;
  the bare core keeps providers, sessions, config and the plugin framework.

## Install

```bash
cargo install pir-sdk      # package `pir-sdk`; the installed binary is `pir`
```

Rust 1.97 or newer, plus an LLVM C toolchain (`clang` + `llvm-ar`): the
bundled SQLite amalgamation and the QuickJS sources are compiled with clang,
and Rust links through `rust-lld`. On Windows a portable
[llvm-mingw](https://github.com/mstorsjo/llvm-mingw) msvcrt build matches the
`x86_64-pc-windows-gnu` target; gcc/MSYS2 are not required. Release tags also
attach per-platform archives (MSVC on Windows, musl on Linux, arm64 and x86_64
on macOS), each containing `pir` and `pir-phone-server`. To build from source
instead:

```bash
cargo build --release
```

`cargo install` installs the latest published release, which can lag this tree;
`cargo install --git https://github.com/Cricle/pir pir-sdk` builds the
checked-out version instead.

## First run

```bash
pir auth      # sign in with OAuth, or export a provider key
pir           # the interactive TUI
```

`pir auth` is a chooser when nothing is configured and a status report after.
Credentials live in `~/.pi/agent/auth.json`; a stored OAuth credential beats a
stored API key, which beats the environment. Then type a prompt and press Enter.

Other entry points, same engine:

```bash
pir print "<prompt>"              # one-shot, human-readable
pir print --mode json "<prompt>"  # one-shot, JSON events
pir rpc                           # JSON-lines RPC on stdin/stdout
pir server / pir client           # remote sessions
```

## Commands

| Area | Commands |
|---|---|
| Agent | `pir`, `pir print`, `pir rpc`, `pir server`, `pir client` |
| Credentials and models | `pir auth`, `pir models list` |
| Sessions | `pir session`, `pir sessions prune`, `pir checkpoint` |
| Long work | `pir jobs`, `pir task`, `pir foreman` |
| Repository tools | `pir grep`, `pir sed`, `pir mcp` |
| Config and packages | `pir config`, `pir install`, `pir update` |

`pir grep`/`sed` forward argv to the native implementation, fall back to the
system tool, and keep GNU exit codes; `--no-fallback` (or
`PIR_NATIVE_FALLBACK=0`) disables the fallback. Every subcommand, flag and exit
code is in [`docs/cli.md`](docs/cli.md).

## Documentation

Start at [`docs/README.md`](docs/README.md) — the handbook is layered by what you
are about to do (get it running → sessions → configuration → extension → SDK),
and the first three layers are enough to use pir every day.

- [Getting started](docs/getting-started.md) · [CLI](docs/cli.md) · [TUI](docs/tui.md)
- [Sessions and jobs](docs/sessions-and-jobs.md) · [Foreman](docs/foreman.md)
- [Settings](docs/settings.md) · [Providers](docs/providers.md)
- [Environment variables](docs/environment-variables.md)
- [Extensions](docs/extensions.md) · [Hooks](docs/hooks.md) · [MCP](docs/mcp.md)
- [SDK](docs/sdk.md) · [Architecture](docs/architecture.md)
- [Field verification](docs/field-verification.md) — what a real campaign on a
  real gateway produced: artefacts, token cost, cache curve, UI frames, and a
  hidden-test quality A/B against upstream `pi`.

## Status

0.3.5-rc.4. End-to-end functional: agent loop, providers, sessions, extensions, TUI,
RPC, server/client, SDK, builtins, and durable multi-phase tasks. The crate is
the product; the CLI is one front end.

Not ported, by decision: the experimental `chord` family beyond its delta
closure, and the llama.cpp router/classifier extensions. [`MAPPING.md`](MAPPING.md)
records every such gap, module by module.

Current gates, performance numbers and known residuals are in
[`RESULTS.md`](RESULTS.md) (Chinese); the feature contract is
[`docs/architecture.md#features`](docs/architecture.md#features).

## Security boundaries

`pir server` requires `PIR_SERVER_AUTH_TOKEN`. The token provides pre-handshake
authentication, **not TLS**: keep `PIR_SERVER_ADDRESS` on loopback or a private
network, or behind an authenticated TLS proxy or VPN — and note that loopback
alone does not isolate other local users. `--allow-unauthenticated` is
local-development only. Remote bash is off by default, body limits are enforced,
and `PIR_ALLOW_REMOTE_AGENT=false` disables remote agent execution. See
[`docs/remote.md`](docs/remote.md).

## Compatibility

A from-scratch reimplementation, not a port. Public JSON uses camelCase and
matches upstream field names, missing/null semantics and status codes. Protocol
version 8. The provider catalog is frozen at 43 providers / 1,775 model entries
(pinned by `tests/suites/ai_catalog_full_w10.rs`). Session files are JSONL,
byte-compatible with `pi`.

## License

MIT OR Apache-2.0
