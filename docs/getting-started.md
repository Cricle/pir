# Getting started

pir is a Rust reimplementation of the `pi` coding agent. It runs as an
interactive TUI, a one-shot printer, a JSON-lines RPC server, or an embeddable
Rust SDK. This page gets you from zero to a verified first run.

## Install

The published package is `pir-sdk`; the installed binary is `pir`.

```bash
cargo install pir-sdk
```

Release tags also attach platform archives:

- `pir-<tag>-windows-x86_64.zip` (MSVC)
- `pir-<tag>-linux-x86_64-musl.tar.gz`
- `pir-<tag>-macos-arm64.tar.gz`
- `pir-<tag>-macos-x86_64.tar.gz`

Each contains `pir` and `pir-phone-server`. Download the macOS archive for your
own architecture; the single-arch archives are roughly half the size of a
universal binary.

Building from source needs Rust 1.97 or newer (the MSRV is enforced by
`rust-version` in `Cargo.toml`) and an LLVM C toolchain: `clang` and
`llvm-ar` (SQLite's bundled amalgamation and the QuickJS C sources are compiled
with clang; Rust links with `rust-lld`). On Windows, use a portable
[llvm-mingw](https://github.com/mstorsjo/llvm-mingw) **msvcrt** build (matching
the `x86_64-pc-windows-gnu` target) — gcc/MSYS2 are not required:

```bash
cargo build            # debug build, default `full` features
cargo build --release  # release build
```

The `.cargo/config.toml` pins `CC_x86_64_pc_windows_gnu` / `CXX_...` / `AR_...`
to `clang` / `clang++` / `llvm-ar`, so any LLVM toolchain on `PATH` (or
`LLVM_ROOT`) is enough. A library-only SDK build
(`--no-default-features --features sdk`) compiles no C at all: SQLite and zstd
are optional features of `pir-js-runtime`, off outside the JS engine profile.

The executable requires only the `cli` feature; every optional surface is a
cargo feature and `full` is the default. See
[`architecture.md`](architecture.md#features) for the graph.

## First run

```bash
pir
```

The first run asks you to trust the project, then opens the TUI. If no provider
is configured, run:

```bash
pir auth
```

`pir auth` is a chooser when nothing is configured and a status report
otherwise. Sign in with OAuth (`pir auth login anthropic`) or export an API key
(`export OPENAI_API_KEY=...`). Credentials are stored in
`~/.pi/agent/auth.json`; stored OAuth wins over a stored API key, which wins
over the environment.

Type a prompt and press Enter. Useful first commands:

```text
/help          all slash commands
/model         pick a model
/thinking      pick a thinking level
/sessions      browse and resume sessions
/compact       compact the current context
/hotkeys       the live keybinding table
```

## One-shot and scripted runs

```bash
pir print "explain this repo"                 # print mode
pir print --mode json "list the tests"        # machine-readable events
pir -p "fix the parser" --check "cargo test"  # verified run
```

`--check` makes the run's completion conditional on a declared command actually
running and succeeding after the last mutation. An unverified run still prints
the model's answer but exits **3**, so a script can distinguish:

| Exit | Meaning |
|---|---|
| `0` | success (and, with `--check`, verified) |
| `1` | the request itself failed |
| `3` | the run finished but the declared check was never satisfied |

## Where things live

| Path | Contents |
|---|---|
| `~/.pi/agent/settings.json` | settings (three scopes: user, project, local) |
| `~/.pi/agent/auth.json` | OAuth and API-key credentials |
| `~/.pi/agent/models.json` | provider and model overrides (JSONC) |
| `~/.pi/agent/sessions/` | JSONL transcripts, one directory per cwd |
| `~/.pi/agent/keybindings.json` | keybinding overrides |
| `~/.pi/agent/themes/` | custom theme JSON |
| `~/.pi/agent/skills/`, `prompts/`, `extensions/` | user-scope resources |
| `<cwd>/.pi/settings.json` | project settings (trust-gated) |
| `<cwd>/.pi/skills`, `.pi/extensions` | project resources (trust-gated) |

`PIR_AGENT_DIR` relocates the agent directory. `PIR_SESSION_DIR` relocates only
the session root.

## Common flows

### Pick a model per run

```bash
pir --provider anthropic --model claude-sonnet-4
pir --models "anthropic/*,openai/gpt-*"
pir models list
```

A custom gateway is a `models.json` entry, not a plugin — see
[`providers.md`](providers.md).

### Add a skill or prompt template

A skill is a `SKILL.md` folder whose metadata is injected into the system
prompt; a prompt template is a markdown file that becomes a `/` command. Both
are discovered from `.pi/` and `~/.pi/agent/`. See
[`customization.md`](customization.md).

### Add a tool

Write a JS/TS extension and load it with `-e`, or install a package:

```bash
pir -e ./my-ext.ts
pir install npm:@scope/pi-package
```

See [`extensions.md`](extensions.md).

### Run a long task

```bash
pir task "migrate the API" \
  --phase plan="write a plan" \
  --phase build="implement it" \
  --check "cargo test"
```

Durable tasks survive restarts and carry one budget across phases. See
[`sessions-and-jobs.md`](sessions-and-jobs.md#durable-tasks).

### Drive pir from another process

```bash
pir rpc        # JSON Lines over stdin/stdout
pir server     # framed CBOR server; requires PIR_SERVER_AUTH_TOKEN
pir client     # connect to a server
```

See [`remote.md`](remote.md).

## Next steps

- [`cli.md`](cli.md) — every subcommand and flag.
- [`settings.md`](settings.md) and
  [`environment-variables.md`](environment-variables.md) — configuration.
- [`tui.md`](tui.md) — the terminal interface.
- [`sdk.md`](sdk.md) — embedding the agent in Rust.
- [`architecture.md`](architecture.md) — the workspace layout and feature graph.
