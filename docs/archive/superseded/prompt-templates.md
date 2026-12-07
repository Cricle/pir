# Prompt templates

Prompt templates are markdown files that become `/` commands: the body is the
template, the file stem is the command name. They never join the system prompt —
they are editor-side expansions (upstream parity). Skills
(see [skills.md](skills.md)) are the system-prompt counterpart.

## Where templates are found

Discovery runs in this order; the first definition of a name wins and a
diagnostic records the collision.

| Precedence | Source | Notes |
|---|---|---|
| 1 | `--prompt-template <PATH>` | explicit; loads even with `--no-prompt-templates` |
| 2 | project settings `prompts` paths | trust-gated |
| 3 | `<cwd>/.pi/prompts` | trust-gated |
| 4 | user settings `prompts` paths | always |
| 5 | `<agentDir>/prompts` | always |
| 6 | installed packages | filtered by the package's own patterns |

`--no-prompt-templates` disables rows 2–6 — the settings paths, both automatic
directories, and package-provided prompts. An explicitly passed
`--prompt-template` path still loads, because it is an explicit request.

Relative settings entries resolve against `<cwd>/.pi` (project scope) or
`<agentDir>` (global scope). The two automatic directories load direct `.md`
children only; a settings entry may name a file or a directory, and package
filters can select nested markdown files.

## File format

```markdown
---
description: Review a diff for concurrency hazards
argument-hint: <path or area>
---

Review $1 for concurrency hazards. Compare against the rest of $@.
```

| Front-matter field | Effect |
|---|---|
| `description` | shown in `/` completion. Default: the first non-empty body line, truncated to 60 chars |
| `argument-hint` | optional hint shown next to the command |

Both fields are optional; a file with no front-matter is a valid template whose
description is its first line.

## Using a template

`/review concurrency` expands the template, then sends the result as the
prompt. Arguments are split with shell-like quoting: a quote only opens a
quoted argument at the start of an argument, so apostrophes inside words stay
literal, and a quoted empty string (`""`) is kept as an argument.

| Substitution | Expands to |
|---|---|
| `$1`, `$2`, … | the Nth positional argument |
| `$@`, `$ARGUMENTS` | all arguments, space-joined |
| `${1:-default}` | argument 1, or `default` when absent |
| `${@:-default}`, `${ARGUMENTS:-default}` | all arguments, or `default` |
| `${@:N}` | arguments from position N onwards |
| `${@:N:L}` | L arguments starting at position N |

`${@:0}` is treated as `${@:1}`, following the bash convention.

Run `/reload` after adding or changing a template in an active session —
discovery happens at startup and on reload, not per keystroke.

## See also

- [`skills.md`](skills.md) — the system-prompt counterpart
- [`cli.md`](../../cli.md) — `--prompt-template`, `--no-prompt-templates`
- [`packages.md`](packages.md) — how a package contributes templates
