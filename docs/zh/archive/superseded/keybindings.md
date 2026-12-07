# 快捷键

pir 从 `<agentDir>/keybindings.json` 加设置中的 `keybindings` 映射（设置优先）解析快捷键，覆盖内置 registry —— 上游的 `tui.*` 命名空间（32 个 id）加 `app.*` 组。

## 设置结构

```json
{
  "keybindings": {
    "tui.input.submit": "enter",
    "app.editor.external": "ctrl+g",
    "tui.select.up": ["up", "k"]
  }
}
```

值是一个 chord 字符串或 chord 字符串数组。设置 schema 接受 `string | string[]`。未知 id 会被静默忽略（上游行为）；显式空列表（`[]`）解绑某 id 的默认值。

## Chord 语法

| Token | 含义 |
|---|---|
| `ctrl+`、`alt+`、`shift+` | 修饰键，按此顺序 |
| 命名键 | `enter`、`esc`、`tab`、`space`、`backspace`、`delete`、`home`、`end`、`pageUp`、`pageDown`、`up`/`down`/`left`/`right` |
| 单个字符 | 字面键，例如 `k`、`/`、`?` |

## 可以重新绑定什么

| 来源 | 优先级 | 能否重新绑定 registry id？ |
|---|---|---|
| `settings.keybindings` | 最高 | 是 |
| `<agentDir>/keybindings.json` | 次之 | 是 |
| `pi.registerShortcut`（扩展） | 高于内置 **actions** | 否 —— registry 的 id 本身是固定的 |
| 内置 registry | 最低 | — |

扩展快捷键优先于内置 actions，但模块的 `setKeybindings` 只驱动该模块自己的组件 —— registry 不可由扩展重新绑定。

## ID 分组

| 前缀 | 覆盖范围 |
|---|---|
| `tui.editor.*` | 光标移动、行首/行尾、word kill、kill-ring、undo |
| `tui.input.*` | submit、newline、tab 插入、history |
| `tui.select.*` | 上/下、翻页、确认/取消、过滤 |
| `tui.autocomplete.*` | 接受、关闭、下一个/上一个 |
| `tui.altScreen.*` | alt-screen 搜索：打开、向前/向后搜索、翻页、关闭 |
| `app.*` | interrupt、clear、exit、thinking、model 循环/选择、message follow-up/dequeue/copy、剪贴板粘贴、外部编辑器 |
| `models.*`、`tree.*`、`session.*` | 各自的 picker |

`tui.altScreen.*` 的 id 与其他 id 一样解析：设置覆盖 → 平台默认值 → `crates/pir-tui/src/altscreen_search.rs` 中的上游逐字表。

## 冲突

默认值会有意跨 id 冲突 —— `ctrl+d` 既是 `tui.editor.deleteCharForward` 也是 pir 的 `exit`；`enter` 既是 `tui.input.submit` 也是 `tui.select.confirm`。匹配由焦点上下文解析，这正是 registry 不是全局 chord → action 表的原因。

## 查看实时表

`/hotkeys` 渲染完整的实时表 —— 已应用你的设置的 registry 行，因此重新绑定的 chord 会显示在同一列。`pir --help` 从不执行扩展代码，因此扩展贡献的快捷键出现在 `/hotkeys` 中，而不在 `--help` 中。

## Undo 因平台而异

`tui.editor.undo` 保留 tui 包的默认值（`ctrl+-`），但 coding-agent 层会按平台重新绑定它：原生 Windows 上为 `ctrl+z`，WSL 上为 `alt+z`，其他平台为 `ctrl+-`。该覆盖位于 `tui_effective_default_keys_for`，与上游的 `KEYBINDINGS = { ...TUI_KEYBINDINGS }` 展开一致。

## 另见

- [`themes.md`](themes.md) — 另一个 TUI 定制文件
- [`tui.md`](../../tui.md) — 组件与 alt-screen 搜索界面
