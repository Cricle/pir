# 主题

自定义主题是 `<agentDir>/themes` 中的 JSON 文件（以及包贡献，见 [packages.md](packages.md)）。文件在主题解析之前的启动阶段加载；无效文件会被报告并跳过；冲突按先到先得解析。

## 文件结构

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

| 字段 | 是否必填 | 含义 |
|---|---|---|
| `name` | 是 | 由 `settings.theme` 与 `/theme` 选择的主题 id |
| `appearance` | 否 | `"dark"` 或 `"light"`；省略时从主题自身的颜色探测 |
| `vars` | 否 | 其他键可按名引用的具名颜色值 |
| `colors` | 是 | 下文的语义角色 |
| `export` | 否 | HTML 导出使用的三个背景色 |

## 颜色

颜色接受 `oklch()`、`okhsl()`、hex 与纯名称。角色也可以引用你的某个 `vars` 条目，这正是调色板能在十多个角色之间保持一致的方式。

未知字段会被拒绝（fail-closed，与上游一致）。有五个角色可以省略并继承其默认值：`scrollbarTrack`、`scrollbarThumb`、`searchMatchBg`、`searchMatchText`、`thinkingMax`。

## 角色族

角色来自上游的 schema。它们按所绘制的内容分组：

| 族 | 示例 |
|---|---|
| 表面与文本 | `pageBg`、`cardBg`、`text`、`muted`、`dim` |
| 消息 | `userMessageBg`/`Text`、`customMessageBg`/`Text`/`Label` |
| 工具 | `toolPendingBg`、`toolSuccessBg`、`toolErrorBg`、`toolTitle`、`toolOutput`、`toolDiffAdded`/`Removed`/`Context` |
| Markdown | `mdHeading`、`mdLink`、`mdLinkUrl`、`mdCode`、`mdCodeBlock`、`mdCodeBlockBorder`、`mdQuote`、`mdHr`、`mdListBullet` |
| 语法高亮 | `syntaxComment`、`syntaxKeyword`、`syntaxFunction`、`syntaxVariable`、`syntaxString`、`syntaxNumber`、`syntaxType`、`syntaxOperator`、`syntaxPunctuation` |
| Thinking 级别 | `thinkingOff`、`thinkingMinimal`、……每个级别一个 |
| 界面装饰 | `accent`、`error`、`scrollbar*`、`searchMatch*` |

## 限制

一个主题文档上限为 1 MiB，在读取*之前*就依据文件元数据检查，因此指错路径（日志文件、session 转写、设备）只需一次 `stat` 而非完整读取。真实主题只有几 KB；内置调色板约 8 KiB。

## 选择主题

- `settings.theme` 在启动时选择主题。
- 当终端报告其背景色时，OSC 11 自动探测会选取深色/浅色默认值。
- 扩展用 `ctx.ui.setTheme(name)` 切换主题。
- `/theme` 渲染当前主题；导出块复制调色板。

主题 registry 是全局的；扩展的 `getAllThemes` 返回每个条目及其源文件，据此可以区分包提供的主题与你自己的主题。

## 另见

- [`keybindings.md`](keybindings.md) — 另一个 TUI 定制文件
- [`settings.md`](../../settings.md) — `theme` 键
- [`packages.md`](packages.md) — 包如何贡献主题
