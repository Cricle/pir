# Skills

Skills are `SKILL.md` folders (or root-level `.md` files) whose validated
metadata is injected into the system prompt and whose body can be expanded on
demand with `/skill:<name>`.

## Where skills are found

Discovery runs in this order; the first definition of a name wins and a
diagnostic records the collision.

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

## SKILL.md format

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

A skill is either a directory containing a `SKILL.md` or a root-level `.md`
file. Validation failures are structured diagnostics (missing name, empty
description, over-length, malformed front-matter) and the skill is skipped —
never loaded with a partial contract.

## How it reaches the model

`<available_skills>` is injected into the system prompt as name + description +
path, matching upstream's XML block. The path is how the model opens the body:
the block does **not** inline the instructions.

`/skill:<name> [args]` expands the skill body into the prompt with the arguments
appended. The system-prompt section and `/skill` autocomplete share the same
discovered set, so a skill that autocompletes is a skill the model was told
about.

## Feature gate

The data plane — skill types, front-matter helpers and the prompt renderer —
is always compiled, because the system prompt and the session's `skills` field
name it. The discovery walk sits behind the `skills` cargo feature.

With `skills` off, the entry points keep their signatures and return "found
nothing" plus a one-time warning diagnostic, rather than an empty list that
would read like "there are no skills here".

## See also

- [`prompt-templates.md`](prompt-templates.md) — editor-side expansions, the
  counterpart to skills
- [`cli.md`](../../cli.md) — `--skill`, `--no-skills`
- [`environment-variables.md`](../../environment-variables.md) — skill paths
