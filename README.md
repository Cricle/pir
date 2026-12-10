# Pi in Rust (pir)

Pi coding agent reimplemented in pure Rust — a full Rust equivalent of `pi`,
following upstream's development and ecosystem, with no Node.js/V8/WASM runtime
dependency.

## Status

0.3.5. End-to-end functional: agent loop, providers, sessions, extensions, TUI,
RPC, server/client, SDK, builtins, and durable multi-phase tasks. Settled scope:
chord delta subset only; llama.cpp N/A; library-first.

- Current status, gates, performance, and residuals: [`RESULTS.md`](RESULTS.md).
- Per-module TS → Rust port map: [`MAPPING.md`](MAPPING.md).
- Feature contract: [`docs/architecture.md#features`](docs/architecture.md#features).
- User handbook: [`docs/README.md`](docs/README.md).

## Install

```bash
cargo install pir-sdk      # package `pir-sdk`; installed binary `pir`
```

Release tags also attach `pir-<tag>-windows-x86_64.zip` (MSVC),
`pir-<tag>-linux-x86_64-musl.tar.gz`, `pir-<tag>-macos-arm64.tar.gz`, and
`pir-<tag>-macos-x86_64.tar.gz`, each containing `pir` and `pir-phone-server`.
Download the macOS archive for your own architecture; the single-arch archives
are roughly half the size of a universal binary. Local Windows verification in
`RESULTS.md` is GNU-only.

## Build

```bash
cargo build            # debug, default `full` features
cargo build --release
```

Rust 1.97 or newer. The binary requires only the `cli` feature; every optional
surface is a cargo feature, and `full` is the default. See
[`docs/architecture.md`](docs/architecture.md) for the graph and slim profiles.

## Run

```bash
pir                    # interactive TUI agent
pir print "<prompt>"   # non-interactive single run
pir print --mode json "<prompt>"
pir rpc                # JSON-lines RPC over stdin/stdout
pir server / pir client
pir task "<objective>" --phase plan=... --phase build=... --check "cargo test"
pir auth / pir models list / pir session / pir jobs / pir config / pir version
pir grep|sed <args>
```

`pir grep|sed` forward argv, fall back to the system tool, and keep GNU exit
codes; `--no-fallback` / `PIR_NATIVE_FALLBACK=0` disables that. `pir task` runs
durable multi-phase work; its transcript is exempt from `pir sessions prune`
while `.task-session-path` references it.

### SDK

The crate is a library first. `pir::sdk` (`features = ["sdk"]`) embeds the agent
loop without the CLI; the bare core (`default-features = false`) keeps
providers, sessions, config, prompt/skills, and the plugin framework.

```toml
# Package name `pir-sdk`; the library is still imported as `pir`.
pir-sdk = { version = "0.3.5", default-features = false, features = ["sdk"] }
```

The workspace splits the engine (`pir-core`, no terminal dependency), the
terminal front end (`pir-tui`), and the facade (`pir-sdk`). Consumers depend on
one crate and `use pir::...`; another UI is another crate that depends on
`pir-core`. Four engine layers are published crates re-exported at their
historical paths: `pir-protocol` (`crate::protocol`), `pir-telemetry`
(`crate::telemetry`), `pir-ai-types` (`crate::ai::{types,error,event_stream,util}`),
and `pir-durable` (`crate::durable`). See [`docs/sdk.md`](docs/sdk.md) and
[`docs/architecture.md`](docs/architecture.md).

### Sessions

```bash
pir -c / -r                 # continue / resume picker
pir --session <id|path>     # open a session
pir --session-id <uuid>     # exact id
pir --fork <id|path>        # fork
pir --no-session            # ephemeral
pir --no-context-files      # skip AGENTS.md/CLAUDE.md
pir -e ./my-ext.ts          # load an extension
```

Sessions are JSONL under `<agent-dir>/sessions/<encoded-cwd>/`, byte-compatible
with pi; `PIR_SESSION_DIR` overrides. Interactive mode loads
`AGENTS.override.md` / `AGENTS.md` / `CLAUDE.md` and supports `/model`,
`/thinking`, `/compact`, `/sessions`, `/help`, plus extension commands. See
[`docs/sessions-and-jobs.md`](docs/sessions-and-jobs.md).

### Background jobs

`pir jobs` runs detached commands that survive the agent exiting and are
tracked across processes (pir-native; upstream `pi` has no `jobs` command):

```bash
pir jobs start -- <command...>   # detached run, prints the job id
pir jobs list                    # newest first (--json)
pir jobs status <id>             # persisted status (--json)
pir jobs wait <id> [--timeout S] # wait for a terminal state (default 600s)
pir jobs log <id> [--lines N]    # output tail
pir jobs reap <id>               # status + output, mark reaped
pir jobs kill <id>               # kill the supervisor process tree
pir jobs clean [--older-than-days D | --all]
```

Each job is `<agent-dir>/jobs/<job-id>/` with `meta.json` and an `output.log`
capped at 256 MiB, written by a detached supervisor.

### Providers

`pir auth status|login|logout|check|print-api-key`. Ships a frozen catalog
(**43 providers / 1,775 model entries**, pinned by
`tests/suites/ai_catalog_full_w10.rs`) plus OAuth flows; credentials live in
`~/.pi/agent/auth.json` (stored OAuth > stored API key > environment).
`~/.pi/agent/models.json` overrides the catalog. See
[`docs/providers.md`](docs/providers.md).

### Extensions and builtins

Builtins compile behind their features (`subagent`, `tool-repair`,
`tool-search`, `todo`, `mcp-sd`, …); `--only-builtin` loads Rust-only,
`--no-extensions` wins if both are given. `pir --help-extensions` lists the CLI
flags extensions registered with `registerFlag` (it loads them; plain `--help`
never executes extension code). JS limits live in `extensionLimits` +
`PI_EXT_*` (project settings cannot loosen them). The native phone plugin is an
agent client for the standalone relay: `cargo build -p pir-phone-server`, then
`/phone-start wss://<server> <device-token>`. See
[`docs/extensions.md`](docs/extensions.md) and [`docs/remote.md`](docs/remote.md).

## Security boundaries

`pir server` requires `PIR_SERVER_AUTH_TOKEN`. The token provides pre-handshake
authentication, **not TLS**: keep `PIR_SERVER_ADDRESS` on loopback/private
networks or behind an authenticated TLS proxy/VPN, and note that loopback alone
does not isolate other local users. `--allow-unauthenticated` is
local-development only. Remote bash is off by default; body limits are
enforced; `PIR_ALLOW_REMOTE_AGENT=false` disables remote agent execution.
Credentials: `~/.pi/agent/auth.json` — see [`docs/remote.md`](docs/remote.md).

## Compatibility

From-scratch reimplementation. Public JSON uses camelCase and matches upstream
field names, missing/null semantics, and status codes. Protocol version 8.

## License

MIT OR Apache-2.0
