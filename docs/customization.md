# Skills, prompt templates, and packages

Three resource types extend what the model can do without writing an
extension: **skills** (system-prompt knowledge), **prompt templates**
(`/` commands), and **packages** (installable bundles of both). Discovery
precedence is deterministic: the first definition of a name wins and a
diagnostic records the collision.

## Skills

A skill is a `SKILL.md` folder, or a root-level `.md` file, whose validated
metadata is injected into the system prompt. Its body is expanded on demand
with `/skill:<name>`.

### Discovery

| Precedence | Source | Notes |
|---|---|---|
| 1 | `--skill <PATH>` | explicit |
| 2 | project settings `skills` paths | trust-gated |
| 3 | `<cwd>/.pi/skills` | trust-gated |
| 4 | ancestor `.agents/skills` | from the cwd outward through the enclosing git repo root; trust-gated |
| 5 | user settings `skills` paths | never trust-gated |
| 6 | `<agentDir>/skills` | never trust-gated |
| 7 | `~/.agents/skills` | never trust-gated |
| 8 | installed packages | filtered by the package's own patterns |

The walk honors `.gitignore`, `.ignore` and `.fdignore`, and never descends into
`node_modules` or `.git`. Symlinked folders are followed.

### Format

```markdown
---
name: release-notes
description: Summarize changes into release notes
---

Instructions for the model, markdown. Referenced files resolve relative to
this folder.
```

| Field | Required | Limit / effect |
|---|---|---|
| `name` | yes | ≤ 64 characters |
| `description` | yes | ≤ 1,024 characters |
| `disable-model-invocation` | no | when true the skill is not advertised in the system prompt, but `/skill:<name>` still works |

Validation failures are structured diagnostics (missing name, empty
description, over-length, malformed front-matter) and the skill is skipped —
never loaded with a partial contract.

`<available_skills>` is injected into the system prompt as name + description +
path, matching upstream's XML block. The path is how the model opens the body:
the block does **not** inline the instructions. `/skill:<name> [args]` expands
the body with the arguments appended. The system-prompt section and `/skill`
autocomplete share the same discovered set.

The discovery walk sits behind the `skills` cargo feature. With it off, entry
points return "found nothing" plus a one-time warning diagnostic, rather than an
empty list that would read like "there are no skills here".

## Prompt templates

Prompt templates are markdown files that become `/` commands: the body is the
template, the file stem is the command name. They never join the system prompt —
they are editor-side expansions.

### Discovery

| Precedence | Source | Notes |
|---|---|---|
| 1 | `--prompt-template <PATH>` | explicit; loads even with `--no-prompt-templates` |
| 2 | project settings `prompts` paths | trust-gated |
| 3 | `<cwd>/.pi/prompts` | trust-gated |
| 4 | user settings `prompts` paths | always |
| 5 | `<agentDir>/prompts` | always |
| 6 | installed packages | filtered by the package's own patterns |

`--no-prompt-templates` disables rows 2–6. An explicitly passed
`--prompt-template` path still loads, because it is an explicit request.
Relative settings entries resolve against `<cwd>/.pi` (project scope) or
`<agentDir>` (global scope). The two automatic directories load direct `.md`
children only; a settings entry may name a file or a directory.

### Format and substitution

```markdown
---
description: Review a diff for concurrency hazards
argument-hint: <path or area>
---

Review $1 for concurrency hazards. Compare against the rest of $@.
```

Both front-matter fields are optional; a file with no front-matter is valid, and
its description defaults to the first non-empty body line (truncated to 60
characters).

Arguments are split with shell-like quoting: a quote only opens a quoted
argument at the start of an argument, so apostrophes inside words stay literal,
and a quoted empty string (`""`) is kept as an argument.

| Substitution | Expands to |
|---|---|
| `$1`, `$2`, … | the Nth positional argument |
| `$@`, `$ARGUMENTS` | all arguments, space-joined |
| `${1:-default}` | argument 1, or `default` when absent |
| `${@:-default}`, `${ARGUMENTS:-default}` | all arguments, or `default` |
| `${@:N}` | arguments from position N onwards |
| `${@:N:L}` | L arguments starting at position N |

`${@:0}` is treated as `${@:1}`, following the bash convention. Run `/reload`
after adding or changing a template in an active session — discovery happens at
startup and on reload, not per keystroke.

## Packages

`pir install <source>` installs an extension package and records it in
settings; entries are consumed at every startup.

### Sources

- `npm:<name>[@version]` — installed with the configured `npmCommand` into
  `<agentDir>/npm/node_modules/<name>` (project scope:
  `<cwd>/.pi/npm/...`).
- `git@host:path`, `https://host/path.git`, or `git:host/path` — cloned into
  `<agentDir>/git/<host>/<path>` (project scope: `<cwd>/.pi/git/...`).
- A local directory path, recorded relative to the scope base directory.

User scope writes `~/.pi/agent/settings.json`; project scope writes
`<cwd>/.pi/settings.json` (trust-gated). Project entries win over global per
source identity.

```bash
pir install <source> [-l]     # install; -l writes project scope
pir list                      # show installed sources
pir remove <source> [-l]      # drop the entry and its copy
pir update [source]           # re-clone / refresh
pir config [--json]           # inspect resources and enable/disable them
```

### What a package contributes

At startup each recorded package's installed directory is scanned for:

1. A `package.json` `"pi"` manifest:

   ```json
   {
     "pi": {
       "extensions": ["ext/*.ts"],
       "skills": ["skills/"],
       "prompts": ["prompts/"],
       "themes": ["theme.json"]
     }
   }
   ```

   Paths and globs are relative to the package root (`*` per segment, `**`
   across).

2. Otherwise the convention directories: `extensions/`, `skills/`, `prompts/`
   (recursive `*.md`), and `themes/` (recursive `*.json`).

Package-contributed resources rank below settings/auto paths and above
builtins; CLI `-e` / `--skill` paths still win. Missing installs are skipped
with a log line (run `pir install`). Package extensions run under QuickJS with
the same Rust-backed Node built-ins as any other extension; a module or entry
point outside that surface fails when used and is reported as a warning, never
blocking startup.

### Virtual SDK modules

Packages importing the pi SDK resolve to built-in shims — no `node_modules`
copy needed. The full surface is documented in [`extensions.md`](extensions.md);
the entry points are:

- `@earendil-works/pi-coding-agent`, `pi-agent-core`, `pi-tui`, `pi-ai`.
- `@earendil-works/pi-codemode` — declarations/renderers; sandbox calls route
  to the host's native QuickJS sandbox.
- `@earendil-works/pi-env` — the env client over the protocol-v1 daemon.
- `@earendil-works/pi-durable` — the durable SDK thin surface; unsupported
  faces throw `<api> is not supported by the pir extension runtime` with a
  `code`.

## See also

- [`extensions.md`](extensions.md) — writing JS/TS extensions.
- [`cli.md`](cli.md) — `--skill`, `--prompt-template`, `-e`, `--no-*`.
- [`settings.md`](settings.md) — `skills`, `prompts`, `packages`,
  `enableSkillCommands`.
