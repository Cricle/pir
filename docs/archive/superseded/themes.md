# Themes

Custom themes are JSON files in `<agentDir>/themes` (and package
contributions, see [packages.md](packages.md)). Files load at startup before
theme resolution; invalid files are reported and skipped; collisions resolve
first-wins.

## File shape

```json
{
  "name": "my-theme",
  "appearance": "dark",
  "vars": {
    "brand": "oklch(0.72 0.13 180)",
    "surface": "okhsl(229 8% 18%)"
  },
  "colors": {
    "accent": "brand",
    "toolTitle": "brand",
    "toolOutput": "surface",
    "error": "#ff5555"
  },
  "export": {
    "pageBg": "surface",
    "cardBg": "surface",
    "infoBg": "brand"
  }
}
```

| Field | Required | Meaning |
|---|---|---|
| `name` | yes | the theme id that `settings.theme` and `/theme` select |
| `appearance` | no | `"dark"` or `"light"`; omitted means detected from the theme's own colors |
| `vars` | no | named color values other keys can reference by name |
| `colors` | yes | the semantic roles below |
| `export` | no | the three background colors used by HTML export |

## Colors

Colors accept `oklch()`, `okhsl()`, hex, and plain names. A role may also name
one of your `vars` entries, which is how a palette stays internally consistent
across a dozen roles.

Unknown fields are rejected (fail-closed, matching upstream). Five roles may be
omitted and inherit their default: `scrollbarTrack`, `scrollbarThumb`,
`searchMatchBg`, `searchMatchText`, `thinkingMax`.

## Role families

The roles come from upstream's schema. They group by what they paint:

| Family | Examples |
|---|---|
| Surfaces and text | `pageBg`, `cardBg`, `text`, `muted`, `dim` |
| Messages | `userMessageBg`/`Text`, `customMessageBg`/`Text`/`Label` |
| Tools | `toolPendingBg`, `toolSuccessBg`, `toolErrorBg`, `toolTitle`, `toolOutput`, `toolDiffAdded`/`Removed`/`Context` |
| Markdown | `mdHeading`, `mdLink`, `mdLinkUrl`, `mdCode`, `mdCodeBlock`, `mdCodeBlockBorder`, `mdQuote`, `mdHr`, `mdListBullet` |
| Syntax highlighting | `syntaxComment`, `syntaxKeyword`, `syntaxFunction`, `syntaxVariable`, `syntaxString`, `syntaxNumber`, `syntaxType`, `syntaxOperator`, `syntaxPunctuation` |
| Thinking levels | `thinkingOff`, `thinkingMinimal`, … one per level |
| Chrome | `accent`, `error`, `scrollbar*`, `searchMatch*` |

## Limits

A theme document is capped at 1 MiB, checked against the file metadata *before*
reading, so a mis-pointed path (a log file, a session transcript, a device) costs
one `stat` instead of a full read. Real themes are a few kilobytes; the bundled
palettes are ~8 KiB.

## Selecting a theme

- `settings.theme` selects the theme at startup.
- OSC 11 auto-detect picks a dark/light default when the terminal reports its
  background color.
- Extensions switch themes with `ctx.ui.setTheme(name)`.
- `/theme` renders the current theme; export blocks copy the palette.

The theme registry is global; an extension's `getAllThemes` returns every entry
with its source file, which is how you tell a package-provided theme from your
own.

## See also

- [`keybindings.md`](keybindings.md) — the other TUI customization file
- [`settings.md`](../../settings.md) — the `theme` key
- [`packages.md`](packages.md) — how a package contributes a theme
