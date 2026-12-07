# Keybindings

pir resolves keybindings from `<agentDir>/keybindings.json` plus the settings
`keybindings` map (settings win) over the built-in registry — upstream's
`tui.*` namespace (32 ids) plus the `app.*` groups.

## Settings shape

```json
{
  "keybindings": {
    "tui.input.submit": "enter",
    "app.editor.external": "ctrl+g",
    "tui.select.up": ["up", "k"]
  }
}
```

Values are a chord string or an array of chord strings. The settings schema
accepts `string | string[]`. Unknown ids are silently ignored (upstream
behavior); an explicit empty list (`[]`) unbinds an id's default.

## Chord syntax

| Token | Meaning |
|---|---|
| `ctrl+`, `alt+`, `shift+` | modifiers, in that order |
| a named key | `enter`, `esc`, `tab`, `space`, `backspace`, `delete`, `home`, `end`, `pageUp`, `pageDown`, `up`/`down`/`left`/`right` |
| a single character | the literal key, e.g. `k`, `/`, `?` |

## What can be rebound

| Source | Precedence | Can rebind registry ids? |
|---|---|---|
| `settings.keybindings` | highest | yes |
| `<agentDir>/keybindings.json` | next | yes |
| `pi.registerShortcut` (extensions) | over built-in **actions** | no — the registry ids themselves are fixed |
| built-in registry | lowest | — |

Extension shortcuts take precedence over built-in actions, but a module's
`setKeybindings` only drives that module's own components — the registry is not
extension-rebindable.

## ID groups

| Prefix | Covers |
|---|---|
| `tui.editor.*` | cursor movement, line start/end, word kill, kill-ring, undo |
| `tui.input.*` | submit, newline, tab insert, history |
| `tui.select.*` | up/down, page, confirm/cancel, filter |
| `tui.autocomplete.*` | accept, dismiss, next/previous |
| `tui.altScreen.*` | the alternate-screen search: open, search previous/next, page, close |
| `app.*` | interrupt, clear, exit, thinking, model cycling/selection, message follow-up/dequeue/copy, clipboard paste, the external editor |
| `models.*`, `tree.*`, `session.*` | the respective pickers |

`tui.altScreen.*` ids resolve like the rest: settings override → platform
default → the upstream-verbatim table in
`crates/pir-tui/src/altscreen_search.rs`.

## Conflicts

Defaults intentionally collide across ids — `ctrl+d` is both
`tui.editor.deleteCharForward` and pir's `exit`; `enter` is both
`tui.input.submit` and `tui.select.confirm`. A match is resolved by focus
context, which is why the registry is not a global chord → action table.

## Seeing the live table

`/hotkeys` renders the full live table — registry rows with your settings
applied, so a rebound chord shows in the same column. `pir --help` never
executes extension code, so shortcuts contributed by an extension appear in
`/hotkeys`, not in `--help`.

## Undo is platform-specific

`tui.editor.undo` keeps the tui-package default (`ctrl+-`), but the
coding-agent layer rebinds it per platform: `ctrl+z` on native Windows,
`alt+z` on WSL, `ctrl+-` elsewhere. That override lives in
`tui_effective_default_keys_for`, matching upstream's
`KEYBINDINGS = { ...TUI_KEYBINDINGS }` spread.

## See also

- [`themes.md`](themes.md) — the other TUI customization file
- [`tui.md`](../../tui.md) — components and the alt-screen search surface
