# TUI

pir 的交互式 TUI 是上游 pi-tui 组件的 crossterm 移植（不依赖 `ratatui`；
帧是 crossterm 之上手写的差分绘制器）：带 kill-ring/undo 的多行编辑器、流式 transcript
（markdown + diff + 工具渲染器）、对话框、选择器、自动补全以及 alt-screen 模式。

> **源码位置（2026-11-21）：** TUI 是 `pir-tui` crate
> （`crates/pir-tui/src/`）；下文引用使用历史的 `src/tui/...`
> 拼写。facade 在 `tui` feature 背后将其重新导出为 `pir::tui`。
> 见 [`architecture.md`](architecture.md)。

## 布局

- **编辑器**：多行输入，`!` 前缀进入 bash 模式，kill-ring（ctrl+u/ctrl+k/ctrl+y，alt+y 轮转）、undo，
  路径的 `@file` 自动补全、命令的 `/` 自动补全、历史（`up`/`down`）、翻页滚动。
- **Transcript**：assistant 消息以 markdown 渲染流式输出；工具调用渲染为卡片（标题行 + shell 工具的实时
  输出 + 状态尾部 `(exit N)` / `Took Xs`）；compaction 和通知渲染为带边框的条目。
- **Alt-screen**（默认全屏 `tuiMode`；在 `/settings` 中循环 `tui-mode` 行）：可滚动的视口，
  带搜索（`ctrl+f`，不是 `/`）、选择复制和滚动条；上游的滚动几何（maxScrollTop 钳制）。
- **图像预览**：`/image <path>` 在存在解析出的内联图像协议时（`terminal.images` 或侦测，包括
  `PI_IMAGE_PROTOCOL`；Kitty 会转码非 PNG 负载），否则以半块真彩色预览
  渲染本地 PNG/JPEG/GIF/WebP（最多 20
  行，`terminal.imageWidthCells`，默认 60 列）。`terminal.showImages: false`（或没有
  `image-protocol` feature 的精简构建）渲染上游文本回退 `[Image: <path> [<mime>] <WxH>]`，并附加读取或
  解码错误。相对路径以活动 session 的 cwd 为基准解析。`/image` **不带参数**时预览编辑器里最新附带的图片（粘贴后 `/image` 就是"发送前先看一眼"这一步）；没有芯片时打印用法行。
- **附带的图片是芯片，不是路径**：粘贴位图（或复制的图片**文件**）以原子 `[image #1]` 芯片进入编辑器。临时路径留在编辑器的 paste 注册表里，只在提交时才展开回 `@"…"` 提示词引用，因此 worker 侧的 `expand_prompt_file_args` 路径完全不变。芯片的行为与 `[paste #N]` 标记一致：方向键整块跨过，退格整块删除并回收其 id，撤销可恢复。
- **你自己发的图片会显示**：提交的图片在用户气泡下方以预览行呈现，`/resume` 重放会从 session 的图片块重建同样的预览。附件路径绝不会出现在转录行里：`@"<tmp>/pi-clipboard-<uuid>.png"` 与面向模型的 `<file name="…"></file>` 标记在显示时都折叠为 `[image <stem>]`——发给模型的文本与 session 文件一字不改。

## 鼠标与选择

鼠标捕获仅在全屏 alt-screen 模式下启用（上游 `EnableMouseCapture`：按钮 + 移动
跟踪、SGR 编码、`?1000h/?1002h/?1003h/?1006h`）；常规模式使用终端滚动缓冲。

在 Windows 上，控制台可能丢弃携带鼠标报告 `ESC` 的记录，因此 `[<Cb;Cx;CyM|m` 会作为逐字节
按键记录到达。`StdinGate::claim_console_mouse`（Windows 上默认开启）会在 50 ms 序列
窗口内保留可信前缀，忽略配对的 key-up 记录，并发出 `Event::Mouse`；无法成为报告的运行（`[x`、在第三个参数之前
出现终止字节、形状不符合按钮文法、窗口过期）会作为
键入输入释放，因此不会吞掉或凭空发明任何字节。只有 Windows 承担代价。由
`scripts/tui_conpty/scenarios/s34_console_mouse_no_typing.py` 锁定。

可用的功能：

- **滚轮**滚动 transcript 视口：一格移动 `fullscreenWheelScrollLines`（`"auto"` 加速快速
  旋转最多六行，数字则固定，钳制在 1..=100）；Alt+滚轮移动 5×。在 dock 上滚动仍然会
  滚动 transcript（上游 primary-scrollable 回退）；当对话框/选择器 overlay 聚焦时，只有
  滚轮被路由。
- **拖动选择**：按下左键并拖动；选区在释放时复制（`fullscreenCopyOnSelect`，默认开启）并闪现
  `Copied!`/`Copy failed`。双击没有特殊行为。选区覆盖所有被绘制的内容——
  transcript 和 dock 行（编辑器、页脚、打开的对话框/选择器）——通过 `TuiCore::screen_row_to_buffer_row`。
  复制文本与屏幕单元格一致：去除 ANSI 样式，按字素簇计数列，宽 CJK
  单元格整体保留/丢弃。
- **滚动条**（`fullscreenScrollbar`，仅全屏 alt-screen——常规模式保留其终端滚动缓冲，
  绝不预留列或绘制条，`"always"` 亦然）：`"always"` 预留 transcript 的最后一列
  并绘制轨道 + 滑块；`"hidden"` 从不绘制；`"auto"`（默认）在 transcript
  溢出*且*最近一秒内有滚动手势时显示瞬态条（1000 ms 淡出）。滑块随视口移动
  （滚轮、翻页键、搜索跳转）。
- **搜索**（仅全屏；原生 Windows/WSL 上为 `ctrl+f`，其他地方为 `ctrl+shift+f`——`tui.altScreen.search`）
  高亮匹配项；搜索框渲染在 transcript 顶部。窗口化搜索按内容为每行缓存
  去除 ANSI 的语料，因此只有变化的行会被重新解析，未变化的帧不做
  语料处理（`altscreen_search.rs` 中的 `SearchFrameCache`）。展开的 shell 工具输出预览以只读 `memmap2::Mmap`
  读取 spill 文件（`tui/spill_preview.rs`，由 `session` 设闸；空/映射失败/非 UTF-8 或
  >8 MiB 的回退体使预览不可用，内存尾部如常渲染——58 MB 的 spill
  预览约 1.0 ms，而整文件读取约 59 ms）。

键入完整的 `[<Cb;Cx;CyM` 形状会被认作鼠标（这是无 ESC 支持的代价）；带 ESC 前缀的
拼写（`PIR_TUI_VT_INPUT` 开启，Windows 默认；Unix 终端始终如此）保持字节解码器路径。

**快速键入爆发合并为一次粘贴。** Windows 控制台在一个排空窗口内以逐字符记录交付一长串快速按键；
一串 `CONSOLE_BURST_MIN_CHARS`（8）或更多可打印键（或任何包含换行符的串）
会被改写为单个 `Event::Paste`，因此编辑器一次插入，而不是逐字符重跑自动补全。
当选择器或打开的 transcript 搜索拥有焦点，以及当不接收文本的对话框打开时，
合并会被跳过，因此这些表面保持逐键语义。打开的搜索框会通过把粘贴块展开进其查询来消费它
（`paste_into_search`，上游聚焦组件的 `handleInput` 行为），而不是
吞掉它——PIR-TUI-023 修复了丢弃爆发的 bug。

滚轮/选择之外的鼠标行为：

- **滚动条拖动**：在可见轨道上按下左键会抓住它，跳到指针位置，移动时拖动，在释放时
  结束；overlay 焦点阻止这一族（滚轮除外）；在隐藏的 `"auto"` 条上按下会显示它并
  落到选择。
- **悬停激活的滑块**：`█` 仅悬停时显示；悬停让 `"auto"` 无需计时器保持活跃；离开会开始新的
  逗留。
- **“↓ Jump to latest message”**：当滚动离开或被搜索固定时，绘制在裁剪区的最后一行；
  点击返回底部并恢复跟随。
- **搜索框**：三行右上 overlay，悬停时下划线的可点击 prev/next（`↑ Shift+Enter · ↓
  Enter`，窄时使用裸箭头）。
- **Windows 右键粘贴**：VS Code 之外的裸次级按下返回 `AltMouseRoute::PasteClipboard`；
  剪贴板通过闸门作为一次带括号粘贴喂入聚焦组件。

`tui.altScreen.*` 组合键（`bottom: ctrl+end`、`top: ctrl+home`、`search: ctrl+f` 在原生 Windows/WSL 否则
`ctrl+shift+f`、`searchNext: enter|ctrl+g`、`searchPrevious: shift+enter|ctrl+shift+g`、`searchClose: escape`，
外加半页/单行滚动与上一条/下一条提示）都是键位注册表中的已注册 id，因此 settings 覆盖与其他绑定走同一个
快照解析，`/reload` 也会刷新 alt-screen 路由器。`src/tui/altscreen_search.rs` 中的
`ALT_SCREEN_KEYBINDINGS` 表保留路由器在没有安装键位映射时（测试、没有 settings 的宿主）所用的上游逐字默认
行；绘制的标签（`key_display_text`）显示默认拼写，而非 settings 覆盖（标签接缝没有实时映射）。

**旧式 X10 报告**（`ESC[M` + 3 字节）会像上游的 `parse_csi_normal_mouse` 一样解码，并喂入
`decode_input_sequence`。**无 ESC** 的 X10 尾部被刻意不认领：`[M` + 3 字节与键入无法区分，
且 Windows 控制台只会在 SGR 模式下丢弃其丢失会产生影响的 ESC。

**OSC-8 超链接**可点击：`osc8_link_at_column` 找到某列的链接；URL 在左键
按下时捕获，任何拖动都会清除，且仅为点击打开（释放单元格 == 按下单元格；无修饰键门控），消费
该手势（`AltMouseRoute::OpenUrl` → `open_browser`，MCP OAuth 流使用的助手）。markdown
渲染器在 `global_hyperlinks()` 开启时发出该 run（在 TUI 启动时由 `terminal.hyperlinks` 固定），否则发出 `text
(url)`；换行的链接保持可点击，且被中段裁剪的链接在省略号之前关闭。

仍与上游不同的是：在窗口化 transcript（巨大 session）中，band 保持有界，因此需要
更旧历史的搜索会执行**有界向后遍历**——探测常驻未物化的条目，然后按页从磁盘加载更旧
历史（`LoadOlder` 向上滚动所用的读取），直到找到匹配页、到达 session 起点，或
触及其边界（16 页 / 4 MiB）。遍历进行时搜索框显示 `…`；仅当整个
session 都被搜索过时才显示 "No matches"，当边界阻止时显示 "No match so far"；`n/m` 统计带入 band 的匹配数。
新的按键会取代遍历，Esc 中止它，晚到的页回复仍作为普通历史加载，但无法
完成遍历（`altscreen_search::SearchWalk`）。Prompt 导航保持在已物化的 band 之上；在 Windows 上
晚到的回复形状串（`[?61;…c`）仍会到达编辑器（`stdin_buffer` 文档）。

## 工具卡片

每次工具调用通过其渲染器渲染：`bash`/`powershell`（`$ cmd` / `PS> cmd`）、`read`（path + 行范围）、
`edit`/`write`（path + diff）、`grep`、`find`、`ls`、MCP（`mcp__server__tool`）以及扩展渲染器。Shell
输出实时流式输出（节流的滚动快照，上游 `emitOutputUpdate`）。后台调用（任何工具上的 `background:
true`）会在该轮之后保持其卡片运行；状态行携带 `bg: N`，卡片在调用
结算时翻转为真实输出。

Extension 渲染器、widget、页脚和头部工厂回调在 TUI 主线程上运行，异步 `ctx.ui`
被抑制（`has_ui=false`）：`ctx.ui.select/confirm/input/editor` 立即解析为 `undefined`，而不是
排队一个唯一的排空者是受阻渲染器线程的对话框。同步 UI（`notify`、`setStatus`、
`setTitle`、编辑器文本）继续工作。

## 活动 overlay

内置活动表面使用与扩展相同的原生 `ctx.ui.custom` overlay 槽位，因此它们仅在打开时
为模态，且除其紧凑的 dock widget 外绝不占用永久的帧行。

- **`/todos`** 打开任务列表。`↑`/`↓` 选择，`enter` 展开描述/所有者/依赖，`space`
  推进 `pending → in_progress → completed`，`d` 删除任务（墓碑），`esc` 关闭。始终可见的
  `todos` widget 上限为 12 行；`ctrl+shift+t` 切换其单行摘要。
- **`/subagents`**（或 `ctrl+shift+a`）打开实时/最近的 subagent 列表。行显示 agent、mode 步骤、状态、
  已用时间、轮次和 token。`↑`/`↓` 选择，`enter` 展开任务/模型/用量/输出，`x` 中止
  选中的运行中子进程（按运行 `AbortSignal` 与父进程的组合），`esc` 关闭。紧凑的
  `subagents` widget 仅在工作运行时或完成后 12 秒内出现。
- **通知。** Subagent 开始/完成/中止和后台工具完成会追加单行 transcript
  通知。并行批次发出一个聚合的开始通知，而非每个子进程一个。原生插件即使
  session 没有 JS 运行时也会排队呈现通知；有 JS 运行时则同样的值经由
  其有界通知队列。完整的 subagent/后台结果仍会落入其正常的 transcript
  块。

## Session 模式

`/mode` 切换当前 session 的工作模式。它是用户触发的；模型无法进入或离开某个
模式。该命令由 `mode` builtin 注册 —— 它是模式*宿主*。模式本身由插件贡献：
`builtin:foreman` 与 `builtin:plan` 内置提供，任何原生插件都可以用
`ctx.register_mode(ModeDefinition::…)` 注册自己的模式，之后 `/mode <label>` 即可
进入。宿主持有当前模式、审批队列、journal、执行契约与 `MODE:`/`PHASE:` 单元格；
定义只说明该 label 激活时 session 如何表现（prompt 段、只读白名单、初始 phase）。

`/mode --json` 以 JSON 打印模式注册表（`{mode, labels, phase, phases, definitions}`），
脚本无需解析散文即可知道本次构建支持哪些模式、每个模式能做什么。

### Normal 模式：会话状态带

Normal 是基线（没有 `MODE:` 徽标），但不再是一片空白：只要会话有内容要表达，编辑器下方
就会出现一条轻量状态带。各段按优先级为：已批准计划的 `x/y steps`、验证检查
（`--check` 显示 `1 check (flag)`，已批准计划的验收命令显示 `1 check (plan)`——同一段，
绝不出现两个计数）、待处理审批（`2 approvals`）、todo 组件的 `todos x/y`、
medium/large lane（`lane large`）与正在运行的工具（`running bash`）。放不下的段会被舍弃
而不是把整行裁断，行尾始终是本面板的快捷键：普通会话是 `ctrl+shift+m`，已批准计划
仍在执行时是 `ctrl+shift+n`（用户想重读的清单在计划面板里）。所有段都为空时状态带被清除，
空闲的普通会话因此仍少一行。

todo 计数经 `todos_progress` 总线通道到达（`builtin:todo` 每次重绘发布
`{done,total,inProgress}`），运行中的工具来自 `tool_execution_start`/`tool_execution_end`；
嵌套的 subagent 调用被忽略，发起它们的最外层工具保持自己的名字。

`ctrl+shift+m` 在 normal 模式下打开会话面板：它报告状态带压缩后的内容——now/idle、lane、
带来源的 checks、计划状态、todos 与审批队列——队列可直接决策：`↑/↓`（或 `j`/`k`）选择、
`a` 批准、`d` 拒绝、`r` 为计划拒绝打开编辑器填写反馈。Esc 关闭。同一套状态带与面板机制
服务于 foreman 与 plan，所以快捷键不会换。

编辑器可见高度随终端缩放而不是固定三行：`editor_rows_for` 保留终端高度的 15%，
夹在 3..=8（24 行→3，40 行→6，60+→8），高终端得到可用的编辑窗口，矮终端则保持 dock 可见。

模式激活时宿主还会在编辑器下方画一条状态带，而它说的是 dock 的语言而不是页脚的语言：
`Foreman · delegating · review pending · /approvals · todos 1/3 · ctrl+shift+m` ——
界面名、此刻在做什么、然后是要紧的细节。它不重复 `MODE:`/`PHASE:`（那是下一行的页脚
单元格），并且写 `/approvals` 而不是计数（数字在页脚的 `APPROVALS:` 里）。todo 计数
在这里同样出现：状态带是 `/mode` 切换前后唯一不动的表面，foreman 下记的清单不能在
工作运行时消失。设置项只在非默认时出现，所以默认会话这一行只有模式、活动与快捷键。整屏面板把同样的状态列在 `Now:` 下，
再加上实时的 `Workers:`/`Usage:`/`Last delivery:` 行与 `Action needed:` 提示条，
并把 `Settings:` 放在最后，因为配置是参考信息而不是活动。`ctrl+shift+m`（或不带参数的
`/foreman`）开 foreman 面板，`ctrl+shift+n` 开 plan 面板，band 的提示跟着当前模式走。

- **`/mode foreman`**——主 agent 变成只读 foreman/router。它制定计划，把每个工作区
  变更或命令委派给现有的 `subagent` 工具，用只读工具检查结果，并且必须在报告完成之前
  获得独立的 `reviewer` 裁决。宿主从面向模型的工具列表中隐藏每个未列入允许清单的工具
  声明（因此 `bash`、`edit`、`write`、`codemode`、`ctx_execute`、
  `memory` 和 MCP 工具不会被提供），且若猜中隐藏的名称，`tool_call` 接缝仍会作为执行围栏阻止它们。
  Worker 子进程保持其正常工具表面；该模式不会改变 `subagent`
  本身。状态行显示 `MODE: FOREMAN`。
- **`/mode plan`**——只读调查与规划模式。会变更的工具被隐藏并阻止；只有
  `scout`、`planner` 和 `reviewer` subagent 可以运行。模型先调查，然后调用模型可见的
  `submit_plan` 工具，附上具体计划（有序步骤、要更改的文件、风险）以及必需的
  `verification` 精确 shell 命令数组；自由文本被拒绝。对于可运行的
  交付物（程序、脚本或页面），至少一条命令应执行交付产物的启动和首次
  执行周期；仅解析器、grep 或源码检查是不够的。该工具在闸门处被阻止
  并创建 plan 审批。批准会把 session 切换到 normal 模式，并作为 follow-up 发回
  已批准的计划，以便使用完整工具表面执行。新计划一提交，plan 面板就会自动打开
  （与 `ctrl+shift+n` 是同一界面；无 UI 时跳过），并可在面板内直接决定（`a` 批准、
  `d` 拒绝、`r` 请求修改）；`alt+m` 可从任意模式切换 plan 模式，`/plan approve [id]`、
  `/plan deny [id] [反馈]` 是等价的文字入口，`/approvals` 仍然可用。被闸门阻断的调用
  ——等待审批的 `submit_plan`、plan/foreman 模式下对直接改动的调用、挂起的 worker 委派
  ——用琥珀色 `toolBlockedBg` 背景加 `· blocked` 后缀渲染（`ToolPhase::Blocked`），
  折叠时只显示摘要首行，而不是错误红色。
  验证命令成为执行契约：只有当某条已声明命令的成功工具调用（零退出状态、无错误）
  发生之后，运行才可正常收尾。否则宿主会注入
  `EXECUTION CONTRACT` 提醒，最多 3 次，然后以 `PHASE: UNVERIFIED` 收尾。首次成功会使契约
  退役（一次性），而通过 id 和调用仍会记入 journal 以供审计。拒绝则保持 plan 模式并
  要求修订。计划文本和决定会记入 journal，并在恢复后保留。状态行显示
  `MODE: PLAN`，直到批准或显式切换模式。

  Plan 模式就是 `builtin:plan`，因此它同时是「插件定义模式」的范例：一条
  `ModeDefinition`（只读白名单、`plan_mode` prompt 段、`Planning` phase、只读子进程、
  `accepts_plans`）加上那些工具。`submit_plan` 还要求一个 `tasks` 数组，每项是
  `{subject, status}` 步骤；提交内容写入 transcript 旁的 `<session>.plan.json`，
  已批准计划的步骤会进入执行契约，所以 resume 后清单仍在。批准后的执行期通过
  `plan_step`（`{steps: [{id, status}]}`）更新清单，因此 band 的 `x/y steps` 反映真实
  进度而不是提交时的快照。计划有自己的整屏面板 `ctrl+shift+n`（或 `/plan panel`）：
  `Plan · 1/2 steps · awaiting approval`（决定之后变成 `· approved <id>` 或
  `· denied <id>`——裁决来自 journal，因为侧车只记录提交时的 id）、单独一行的侧车
  路径、步骤清单之前先显示折行后的计划正文、每步一行 `✓`/`◐`/`○`、以及验收命令，
  每帧重读。面板用 `↑/↓`、`PgUp/PgDn`、`g`/`G` 滚动，最后一行固定为按键提示。
  `alt+m` 可从任意模式切换 plan 模式；面板内 `a` 批准、`d` 拒绝、`r` 在编辑器里
  预填带反馈的拒绝命令。`/plan status` 打印同样内容，`/plan approve [id]` 与
  `/plan deny [id] [反馈]` 是等价的文字入口，`/plan clear` 撤回计划（连同仍在等待的
  审批一起撤销）。已批准计划在其契约下执行时不能被普通 `/plan clear` 清除；
  `/plan clear --force` 会放弃它——契约被取消（journal 记录 `contract_cancelled`，
  phase 回到 idle），而附属文件保留作审计而不是删除。plan 模式激活时状态带加上 `1/2 steps`，而 `awaiting approval`
  只在决定仍在排队时出现。checks 段读作 `2 checks (plan)`：计划的验收命令*就是*
  声明的 checks，所以是一个段而不是对同一批命令的两个计数。
- **Reviewer 闸门**——在任何非 judge 的 `subagent` 调用之后，`agent_before_settle` 边界会检查最新的
  judge 结果。foreman 的 judge 是 `reviewer` agent，闸门读取两个独立信号而不是 reviewer 的文本：
  模型必须用 `submit_evidence` 工具提交裁决（`verdict` 为 `pass`/`fail`，外加 `summary`，可选
  `checks[]` 列出结论所依赖的工具调用），并且最新 reviewer 调用必须成功完成（没有 error、非零退出码或 stderr）。
  reviewer 的推荐回复是首行纯 `PASS`/`FAIL` 加证据要点；该文本会写入报告，但不参与裁决解析。
  `fail` 提交、出错的子进程、失败的 reviewer 调用，或根本没有提交，都会注入一条可见的
  `FOREMAN GATE` 消息并继续运行。新的 worker 会使提交和先前的 reviewer 调用一起失效。
  闸门对每个 worker 代数最多提醒 3 次；当预算耗尽时，运行可以收尾，但页脚变为 `PHASE: UNVERIFIED`
  并发布警告。`subagent` 调用默认后台运行，所以 reviewer 结果要从它出现的两个形态读取：同步的
  `toolResult`（只写着「running in the background」）与稍后到达的
  `backgroundToolResult` 自定义消息——后者的 agent 结果在
  `details.details.results`，而其结构化内容经投影后只保留在
  `contextEntries[].sourceEntry` 里。
- **阶段**——mode 激活期间，页脚携带 `PHASE: PLANNING|DELEGATING|REVIEW|REWORK|VERIFIED|
  UNVERIFIED`。这是建议性状态，不是独立的调度器。
- **边界组合**——来自多个插件的 `turn_end`/`agent_before_settle` 结果会组合
  （`continue` 取或，`entries` 拼接），而不是一个插件的结果覆盖另一个的。
- **`/mode normal`**——清除 mode、闸门状态、待处理审批和阶段，并恢复基线
  prompt、工具和状态行。
- **`/mode`**——打印当前 mode。
- **`/foreman`**——foreman 面板与设置。附加 UI 时，不带参数的 `/foreman` 打开面板；
  `/foreman panel` 显式打开，`/foreman status` 以文本打印阶段、设置与待处理审批
  （无 UI 的宿主对不带参数的 `/foreman` 得到该文本）。`/foreman report` 打印最近的交付
  报告。`/foreman worktree on|off` 要求干净的 git 仓库，`/foreman router
  inline|process` 选择执行后端，`/foreman approvals auto|manual` 选择审批策略，
  `/foreman clean` 移除保留的 worktree。
- **实时 worker、用量与报告**——subagent 活动板通过 `subagents_progress` 总线通道发布
  运行中的任务；状态带从这些行加上主 agent 的 `message_end` 用量补出 `workers 1 running
  · 2 done` 与 `84k tok` 段，面板在 `Workers:` 下每个 worker 一行（`◐ worker · task ·
  running · 12.3s · 3 turns · 4.2k tok · last line`）以及一行 `Usage:`（`128k tok (main
  42k · workers 86k · cache 46% · 7 turns · $0.42) · context 34%`）。面板顶部有
  `Action needed:` / `No action needed` 提示条（待决审批、UNVERIFIED 结果、报告就绪，
  或 foreman 正在工作）。foreman 运行以 Verified 或 Unverified 结束时，每个（worker 代数,
  判定）发一份交付报告并保留给 `/foreman report`：`FOREMAN REPORT · VERIFIED|UNVERIFIED`、
  `Changed:` 文件（来自 worker 的 `write`/`edit`/`apply_patch` 调用）、`Verification:`
  reviewer 判定与证据、`Checks:`、`Worktree:` 分支去向、`Workers:`/`Main:`/`Total:` 的
  token、缓存、成本与上下文行，以及 `Next:`；UNVERIFIED 版本以 `Reason:` 开头。闸门
  消息（`foreman_gate`、`verification_gate`、`foreman_report`）通过原生 message renderer
  渲染为带标题的折行卡片，而不是 `[customType]` JSON dump。面板可交互时 `j`/`k`/方向键
  移动标记，`a` 批准、`d` 拒绝、`r` 带反馈拒绝——worker 委派与计划都适用。
- **`/approvals`**——列出待处理的 worker 委派，并在附加了 UI 时打开批准/拒绝对话框。
  选择器第一行是 `Cancel (Esc)`：以前打开它看一下再按 Enter 会批准一次委派，这是整个
  界面唯一不可逆的默认。计划行与 worker 行都提供 `Deny … with feedback…`，先打开编辑器，
  再把文本随拒绝一起交给模型（取消编辑器则请求保持排队；不带反馈的拒绝仍然可用）。
  worker 行会写出该委派将要运行的目录。手动审批在 `tool_call` 处以稳定的 approval id
  阻止 worker；批准会发送一条触发轮次的自定义消息，使 foreman 重试委派。被拒绝的调用
  不会创建 worker 代数；带反馈的拒绝以 `User feedback:` 段到达 foreman。
- **持久化 journal**——`<session>.foreman.jsonl` 存储 mode、阶段、代数、reviewer 调用 id、
  提醒计数、settings、审批、主会话用量和最近的交付报告。它在恢复/重载时被重放，并优先于
  transcript 扫描；缺失的 journal 回退到 `<session>.mode.json` 加 transcript 重建。
- **Worktree**——当 `worktree on` 时，每个 worker 在干净的 git worktree 中运行；成功的更改会被提交
  并合并回，冲突会保留 worktree 并使任务失败。Reviewer 调用针对合并后的工作区运行；
  FAIL 是正向修复，而非自动回滚。
- **进程路由**——当 `router process` 时，每个 subagent 任务作为独立的 `pir --mode json --no-session`
  进程运行，带 agent 主体、模型和工具允许清单。inline 后端仍是默认。
- 运行进行中时会拒绝切换。新建和 fork/克隆的 session 以 normal 启动；恢复或
  重载的 session 从 journal/附属文件恢复其 mode。临时（`--no-session`）session 仅在内存中
  保留 mode。Normal 和 plan session 完全跳过收尾负载（该 mode 的动态事件谓词
  仅在 foreman 模式中通告 `agent_before_settle`）。

### 脱离式 foreman

`pir foreman run "<task>"` 启动一个脱离式 job（或 `--foreground`），它会从 session
附属文件恢复 foreman mode，并写入普通 session transcript/journal。`status`、`logs [--follow]`、`abort`、`approve`、`deny`、
`resume` 和 `clean` 对该 session 操作。后台手动审批是异步的：第一次运行可能在受阻的委派处
收尾，然后 `approve`/`deny` 追加决定并启动新的运行。不存在
长期存活的多客户端 daemon 或实时 TUI 附加；运行时使用 `logs --follow`，退出后使用 `resume`。
两种启动模式都会把耗尽的 reviewer 闸门报告为失败：`--foreground` 在返回前检查 journal，
且脱离式子进程携带 `PIR_FOREMAN_STRICT_EXIT=1`，使 print 宿主在阶段为
`UNVERIFIED` 时以非零退出（因此 job 的退出状态也失败）。已验证的运行仍以零退出。

## 模式

- Steering：在运行执行时发送消息（排队，在工具批次之间应用）。
- Esc 与 ctrl+c 都会中止流式运行。两者都先把排队的 steering/follow-up 文本恢复到编辑器；
  ctrl+c 空闲时双击退出，`/quit` 退出。Esc 不会取消
  后台工具调用——它们随 session 结束（切换或退出）。
- `alt+o`（或 `ctrl+shift+o`）在编辑器槽位翻页最近一个已完成工具调用的完整输出——
  `Tool output · bash · exit 0`、`Tool output · bash · done`，`↑/↓`、PgUp/PgDn、`g`/`G`、Esc。
  调用记录了退出码时显示 `exit N`（用户 `!` 块，或被截断的 shell 结果），否则显示
  `done`/`failed`；已完成的调用绝不会显示 `running`。Ctrl+O 仍然展开所有工具块；
  翻页器是针对一条长命令的定向阅读。没有已完成的调用时它改为切换展开，而不是什么都不做。
- `/clear` 启动新会话（等同 `/new`，不是清空 transcript），且 `/new`/`/clear` 在运行中
  重置之前会打印 `Starting a new session aborts the current run`。
- `/resume`、`/tree`、`/fork`（默认最新用户消息）、`/clone`、`/export`（HTML）、`/session`
  （用量/成本）。`/fork` 和 `/clone` 报告与上游逐字一致的状态文本（`Forked to new session` /
  `Cloned to new session`，PIR-TUI-019），并用被 fork 出去的用户消息填充输入区。
  `/resume` 列出 session 目录一次，并在内存中过滤当前 cwd（Tab 切换到完整列表）；它
  不会按作用域重新扫描文件。`/export` 使用活动主题的颜色渲染 session（上游
  `themeName`），并且需要一个已持久化的 session 文件：临时 `--no-session` 运行把 transcript 保存在
  `AgentSession.history` 中，没有可渲染的 `SessionManager`，因此 `/export` 和 RPC 的 `export_html` 会
  报告 `cannot export an in-memory session (--no-session)`（上游导出其实时的内存 manager）。
- Session 标签页：`/sessions` 打开一个选择器，列出打开的标签页和 cwd 的已持久化 session；`/sessions
  new|next|prev|close|<index>|<path>` 直接动作；ctrl+tab / ctrl+shift+tab 循环标签页。只有活动标签页的
  session 在 worker 中是实时的（切换复用 `/resume` 的附加）；新标签页的 stem 标题在其首次运行时
  成为第一条 prompt 的预览。
- 分页（巨大）session：`/tree` 和 `/fork` 列出整个历史而不加宽——被跳过的前缀一次流式
  一个条目，transcript 绝不变为常驻。遍历位于
  `SessionManager::for_each_tree_row` 中；`tree_entries_streamed` 把行事实
  （`kind_hint`/`preview`/`tool_name`/labels）映射到选择器。对前缀行采取动作会加载该点的文件；
  session 保持分页，直到某个选择需要条目。

## 终端集成

主题默认值的 OSC 11 背景自动侦测；OSC 7501 程序状态（选择加入，`PI_PROGRAM_STATUS=1`）；
带括号粘贴；可选硬件光标（`PI_HARDWARE_CURSOR` / `Show hardware cursor` settings 行）。

`showHardwareCursor`、`terminal.showTerminalProgress` 和 `terminal.clearOnShrink` 在启动时读取，也会
从 `/settings` 实时应用（PIR-TUI-017/018）：光标单元格和 OSC 9;4 进度闸门在下一
帧/运行时移动，而 `clearOnShrink` 以自上次清除渲染以来绘制的最高帧为准，对主屏幕差分绘制器的全量重绘
设闸（默认 false，上游 `SETTINGS_DEFAULTS`——默认值
未变）。Alt-screen/窗口化渲染器把每一帧钳制到可见行，因此 `clearOnShrink` 在那里
没有可见效果——该设置仅主屏幕有效，与上游独立的 alt-screen 渲染器一致。

页脚的 git 分支直接来自读取 `.git/HEAD`——每 5 秒轮询（`GIT_BRANCH_POLL_INTERVAL`，
`crates/pir-tui/src/terminal.rs`），遍历父目录并跟随 worktree/submodule 使用的 `gitdir:`
间接。`git rev-parse --abbrev-ref HEAD` 仅在直接读取无法回答时作为一次性
回退（裸设置、异常的 `GIT_DIR` 布局）。

`terminal.hyperlinks` 和 `terminal.trueColor` 在 TUI 启动时固定（`set_global_hyperlinks` +
`set_color_mode_override`）。pir 目前还没有 settings 重载钩子，因此之后的更改会在下一次 TUI 启动时应用。

## 快捷键

pir 从 `<agentDir>/keybindings.json` 与设置 `keybindings`（设置优先）解析快捷键，
覆盖 `pir-keymap` 中的单一内置注册表（`KEYMAP_DEFINITIONS`，96 个 id）。该注册表
取代了旧的按界面分表：每个 id 在一行里带着自己的作用域集合（它可能生效的输入
界面），查找时沿当前界面的作用域链由内向外走（`Editor → Global`、
`Dialog → Overlay → Editor → Global` 等）。

```json
{
  "keybindings": {
    "tui.input.submit": "enter",
    "app.editor.external": "ctrl+g",
    "tui.select.up": ["up", "k"],
    "plugin:acme.tools:ctrl+shift+k": "f7"
  }
}
```

值是 chord 字符串或字符串数组。未知注册表 id 会被报告为诊断并忽略；显式空列表
（`[]`）解绑某个 id 的默认值。插件 id（`plugin:<owner>:<key>`）是同一解析器
用户层的普通条目，因此与内置绑定遵循相同优先级来重绑或禁用插件快捷键。

chord 语法：先是修饰键，然后是键。修饰键为 `ctrl`（别名 `control`）、`alt`
（别名 `meta`、`opt`）、`shift`、`super`（别名 `cmd`、`command`、`win`），顺序
任意；规范写法是 `ctrl+alt+shift+super+键`。键可以是命名键（`enter`/`return`、
`esc`/`escape`、`tab`、`backtab`、`space`、`backspace`、`delete`/`del`、
`insert`/`ins`、`home`、`end`、`pageUp`/`pgup`、`pageDown`/`pgdn`、
`up`/`down`/`left`/`right`）、`f1`–`f12`、单个字符，或字面量 `+`
（`"+"`、`"ctrl++"`）。`clear` 不是受支持的键；重复的修饰键（`ctrl+ctrl+x`，
包括 `ctrl+control+x` 这类别名组合）会被拒绝。`schemas/keybindings.schema.json`
接受同一套语法，包括 `super`/`cmd`/`command`/`win` 别名与 `f1`–`f12`。

| 来源 | 优先级 | 能否重绑注册表 id？ |
|---|---|---|
| `settings.keybindings` | 最高 | 能 |
| `<agentDir>/keybindings.json` | 次之 | 能 |
| `pi.registerShortcut`（扩展） | 高于内置动作 | 仅自己的 `plugin:<owner>:<key>` id（内置 chord 保留） |
| 内置注册表 | 最低 | — |

id 组：`tui.editor.*`（移动、kill-ring、undo，历史为
`tui.editor.historyPrevious` / `historyNext`）、`tui.input.*`（提交、换行、
tab）、`tui.select.*`（上下、翻页、确认/取消——对话框、浮层与自动补全弹窗
共用）、`tui.altScreen.*`（完整视口家族：整页/半页/单行滚动、上一条/下一条
提示、搜索及搜索下一个/上一个/关闭、顶部/底部）、`tui.autocomplete.close`
（唯一的自动补全专属 id——不存在单独的 `tui.autocomplete.*` 组），以及 `app.*`
各组（中断/清除/退出、思考、模型、工具、消息、剪贴板、外部编辑器、会话、
模型选择、树）。`tui.input.copy` 仅用于显示：它能解析并出现在列表中，但 pir
没有可供复制的编辑器选区。

默认值会跨 id 故意冲突——`ctrl+d` 同时是 `tui.editor.deleteCharForward` 与
`app.exit`；`enter` 同时是 `tui.input.submit` 与 `tui.select.confirm`。匹配由
作用域决定：每个界面沿自己的作用域链查找，先精确匹配，再用终端的 Shift 宽松
回退。同一作用域内同一 chord 的冲突由更高层胜出（用户 > 内置默认 > 插件），
被遮蔽的 id 会被诊断。

`/keys` 查看实时映射：`/keys` 或 `/keys list` 按作用域列出每个生效绑定及其
chord、来源（`default` / `user` / `plugin`）与描述，并标记被遮蔽的 id；
`/keys check` 报告冲突、加载诊断（非法 chord 与未知 id）以及插件快捷键诊断
（无问题时回答 "no conflicts"）；
`/keys <id>` 显示单个 id 的 chord、作用域、来源，以及它是可派发还是仅显示。
`/hotkeys` 渲染应用了设置的紧凑快捷键表；扩展快捷键出现在那里，不在 `--help`。

`/reload` 重新读取两个快捷键来源并原子替换实时映射：启动头部、编辑器、
alt-screen 路由器和扩展渲染提示都会无需重启地应用新 chord。

`tui.editor.undo` 保留 tui 包默认值（`ctrl+-`），但 coding-agent 层按平台重绑：
原生 Windows 用 `ctrl+z`，WSL 用 `alt+z`，其他平台用 `ctrl+-`。

`app.model.cycleBackward` 在所有平台都使用上游 Windows 的默认键 `alt+p`：
上游非 Windows 的 `ctrl+shift+p` 已被思考选择器（`app.thinking.select`）占用，
沿用会是一个死键。

## 主题

自定义主题是 `<agentDir>/themes` 与包贡献中的 JSON 文件。文件在主题解析前启动时
加载；非法文件报告并跳过；冲突先到先得。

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

| 字段 | 必填 | 含义 |
|---|---|---|
| `name` | 是 | `settings.theme` 与 `/theme` 选择的主题 id |
| `appearance` | 否 | `"dark"` 或 `"light"`；省略时从主题颜色检测 |
| `vars` | 否 | 其他键可按名引用的颜色值 |
| `colors` | 是 | 语义角色 |
| `export` | 否 | HTML 导出用的三个背景色 |

颜色接受 `oklch()`、`okhsl()`、hex 与普通名称；角色也可引用 `vars` 条目。未知
字段会被拒绝（fail-closed）。六个角色可省略并继承默认值：`scrollbarTrack`、
`scrollbarThumb`、`searchMatchBg`、`searchMatchText`、`thinkingMax`、`toolBlockedBg`。

角色族：表面与文本（`pageBg`、`cardBg`、`text`、`muted`、`dim`）、消息、工具
（`toolPendingBg`、`toolSuccessBg`、`toolErrorBg`、`toolBlockedBg`、`toolTitle`、`toolOutput`、
diff 颜色）、markdown（`mdHeading`、`mdLink`、`mdCode` 等）、语法高亮、每个思考
等级一个角色，以及 chrome（`accent`、`error`、`scrollbar*`、`searchMatch*`）。

主题文档上限 1 MiB，读取前按文件元数据检查。`settings.theme` 选择启动主题；
终端报告背景色时 OSC 11 自动检测选择深/浅默认；扩展用
`ctx.ui.setTheme(name)` 切换；`/theme` 渲染当前主题。

## 与上游的刻意偏差

这些是刻意为之，绝不能由对等性检查“修复”回去。每个都命名了
上游行为、pir 的行为和原因。

### 1. PIR-TUI-027——全量重绘绝不清除终端滚动缓冲（`3J`）

上游 `packages/tui/src/tui-main-screen.ts` 的 `fullRender(true)` 发出
`ESC[2J ESC[H ESC[3J`（“清屏、归位、然后清除滚动缓冲”），且
`TuiCore::invalidate_frame` 过去会逐字节镜像该字节序列。

pir 偏离：主屏幕全量重绘仅清除**屏幕**
（`ESC[2J ESC[H`），绝不发出 `ESC[3J`。这覆盖每个调用方：

- `clearOnShrink` 闸门（`src/tui/core.rs`，偏离上游
  `tui-main-screen.ts` 的 `fullRender(true)`），
- 常规模式 transcript 窗口滑动
  （`TuiCore::invalidate_baseline_keep_scrollback`，PIR-TUI-027），
- 写入者丢弃关键帧（`force_screen_clear`，它一直就是这样工作的）。

`TuiCore::invalidate_frame` 仍会发出 `3J`；它保留给表面确实离开并重新进入主屏幕的情形
（`/resume` 选择器、外部编辑器、SIGCONT 重建），此时帧上方陈旧的滚动缓冲会
主动出错（重复的启动头部，见 PIR-TUI-018）。

原因（PROTOCOL v8，“性能优化边界” §1/§5c）：在主屏幕上，终端的
滚动缓冲**就是**用户的 transcript 历史。有界 transcript 窗口
重定基、外观上的收缩重绘或丢弃的写入帧，绝不能丢弃用户已经滚动过去的
行——那是“用用户可见信息换取更廉价的重绘”，而协议禁止这么做。上游付出这一代价；
pir 不付出。

### 2. PIR-TUI-027——有界 transcript 窗口宣告其截断

pir 最多物化巨大 session 的 `TRANSCRIPT_WINDOW_MAX_ENTRIES`（512）/
`TRANSCRIPT_WINDOW_MAX_BYTES`（4 MiB）个条目
（`src/tui/terminal.rs`；上游没有这样的上限）。每当 band 从非零绝对索引开始时，`ChatBlockCache`
会在第一个已物化条目上方绘制一个引导行：

```
... (<N> earlier entries, <load-key> to load)
```

`N` 是窗口的绝对起点（不在屏幕上的确切条目数）。
`<load-key>` 在全屏表面中是 `tui.altScreen.top`（`Ctrl+Home`）；常规模式表面
没有视口绑定，因此该行改为
`scroll up to load`。滚动到 band 顶部会每帧按一个 `TRANSCRIPT_WINDOW_STEP_ENTRIES` 块继续扩展窗口，
且一旦常驻前缀被完全物化，分页加载更多就会从磁盘流式加载更旧的页
（`LoadOlder`），因此条目 1 可触达。在此变更之前，截断是
静默的，用户会将其读作“窗口历史被重置了”。

原因：PROTOCOL v8 §5(a)/(b)——仅尾部窗口是允许的，但它必须
(a) 告诉用户省略了多少，并且 (b) 保持被省略的内容
可触达。

### 3. PIR-TUI-027——窗口扩展仅在移动时自行驱动

有界 transcript 窗口每帧扩展一个 `TRANSCRIPT_WINDOW_STEP_ENTRIES`
块，而帧只在交互循环为脏时发生。
为了让 `Ctrl+Home` 一路走到条目 0 而无需用户反复按键，循环在滚动视图仍
接近 band 顶部**且其上仍有条目**时保持自身为脏。

该自驱动条件以 band 在刚才渲染的那一帧中**确实**移动过为前提
（`transcript_window.start()` 严格低于其帧起始值）。去掉该闸门会重新引入永久的重绘循环：
一旦 band 超过
`TRANSCRIPT_WINDOW_MAX_BYTES`（4 MiB），`advance_window` 就拒绝扩展，因此在肥 session 的顶部，
“接近 band 顶部”的答案永远为真，而扩展永远不会
发生。闸门之前测得：97-99 % CPU 持续占用，且写入 19 MB 日志
而屏幕毫无变化；之后：14 % → 0 %，并在用户请求的物化完成后
降至个位数
（`scripts/tui_conpty/round68_tui027_spin_probe.py`，PIR-TUI-028）。

字节上限不可为了把跳转变成一次性而妥协：它正是
让窗口化值得拥有的同一内存边界。用户反而得到的是
截断引导行，它始终说明 band 上方还有多少条目，因此“还有更多吗”从不含糊。
