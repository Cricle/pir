/**
 * Technical copy lives here, in one module, because code, numbers, command
 * names and setting keys must never be translated — a translated `--check`
 * would be a bug. Prose that wraps those facts is bilingual, keyed by locale,
 * so the two languages cannot drift into different facts.
 */

/** A string that exists in both languages. */
export interface Localized {
  en: string
  zh: string
}

/** A short technical fact: identical in both languages, never translated. */
export type Fact = string

export interface Feature {
  title: Localized
  body: Localized
  facts: Fact[]
  href?: string
}

export interface FeatureGroup {
  id: string
  title: Localized
  lead: Localized
  items: Feature[]
}


export const featureGroups: FeatureGroup[] = [
  {
    id: 'runtime',
    title: { en: 'Runtime & architecture', zh: '运行时与架构' },
    lead: {
      en: 'One binary, no interpreter in the process, and an engine that does not know what a terminal is.',
      zh: '一个二进制，进程里没有解释器，而引擎本身并不认识终端。',
    },
    items: [
      {
        title: { en: 'Pure Rust, no Node runtime', zh: '纯 Rust，不依赖 Node 运行时' },
        body: {
          en: 'The same agent as pi, compiled to a native binary. Extensions still run JavaScript — on an embedded QuickJS with ahead-of-time bytecode, not V8.',
          zh: '与 pi 相同的智能体，编译成原生二进制。扩展依然能跑 JavaScript——在内嵌的 QuickJS 上运行（预编译字节码），而不是 V8。',
        },
        facts: ['QuickJS + SWC', 'no V8 / WASM at runtime'],
      },
      {
        title: { en: 'Library first', zh: '库优先' },
        body: {
          en: 'pir-core is the engine and has no terminal dependency. pir-tui is a front end; another UI is another crate. Embedders depend on one crate and keep using pir::...',
          zh: 'pir-core 是引擎，不依赖终端。pir-tui 只是一个前端；换一个 UI 就是新增一个 crate。嵌入方只依赖一个 crate，继续使用 pir::... 即可。',
        },
        facts: ['pir-core', 'pir-tui', 'pir-sdk'],
        href: '/sdk',
      },
      {
        title: { en: 'Feature-gated surfaces', zh: '所有可选面都是 feature' },
        body: {
          en: 'Every optional surface is a cargo feature, and `full` is the default. The executable itself requires only `cli`; a slim embed can drop the catalog, the TUI and every builtin.',
          zh: '每个可选能力都是一个 cargo feature，默认是 `full`。可执行文件本身只需要 `cli`；精简嵌入可以不要目录、TUI 和全部 builtin。',
        },
        facts: ['default = full', 'bin minimum = cli'],
      },
      {
        title: { en: 'One binary at every size', zh: '规模不同，仍是同一个二进制' },
        body: {
          en: 'There is no second light binary. The same executable serves the interactive TUI, `print`, RPC, the server and client, durable tasks and background jobs.',
          zh: '没有第二个精简二进制。同一个可执行文件同时提供交互 TUI、`print`、RPC、server/client、持久化任务和后台任务。',
        },
        facts: ['pir', 'pir-minimal is a build, not a download'],
      },
    ],
  },
  {
    id: 'agent',
    title: { en: 'Agent capabilities', zh: '智能体能力' },
    lead: {
      en: 'Verified completion, task-sized routing, durable work that survives a crash, and jobs that outlive the agent.',
      zh: '可验证的完成、按任务规模选路、崩溃后仍可恢复的持久任务，以及比智能体活得更久的后台任务。',
    },
    items: [
      {
        title: { en: 'Verification floor', zh: '验证底线' },
        body: {
          en: '`--check "cargo test"` turns a declaration into an execution contract: the command must run, must run after the last mutation, and must match verbatim. Otherwise the run is UNVERIFIED and exits 3.',
          zh: '`--check "cargo test"` 把一句声明变成执行契约：命令必须真的跑过、必须在最后一次修改之后跑、必须逐字匹配。否则这次运行就是 UNVERIFIED，退出码 3。',
        },
        facts: ['exit 0 verified', 'exit 1 request failed', 'exit 3 UNVERIFIED'],
        href: '/docs/foreman',
      },
      {
        title: { en: 'Task-sized lanes', zh: '按任务规模选路' },
        body: {
          en: 'Size is a regression-tested pure function of the first prompt. Small and medium work stays in normal; large work routes to foreman, whose read-only session delegates and gates every result through an independent reviewer.',
          zh: '规模由第一个 prompt 经过一个带回归测试的纯函数判定。中小任务留在 normal；大任务转入 foreman——只读主会话负责分派，每个结果都要过独立 reviewer 的闸门。',
        },
        facts: ['normal', 'plan', 'foreman', 'auto'],
        href: '/docs/foreman',
      },
      {
        title: { en: 'Durable multi-phase tasks', zh: '持久化多阶段任务' },
        body: {
          en: '`pir task` runs ordered phases under one turn/token budget, with declared checks after the final phase. A killed process leaves the record resumable through --task-id; a crash-loop guard parks a task that keeps failing.',
          zh: '`pir task` 在一份轮次/Token 预算下按顺序执行阶段，最后阶段之后跑声明的检查。进程被杀掉，记录仍可用 --task-id 续跑；反复失败的任务会被崩溃循环保护挂起。',
        },
        facts: ['--phase repeatable', '--task-id resume', 'crash-loop guard'],
        href: '/docs/durable-spec',
      },
      {
        title: { en: 'Background jobs', zh: '后台任务' },
        body: {
          en: 'Detached commands that survive the agent exiting and are tracked across processes. pir-native: upstream pi has no jobs command.',
          zh: '脱离式运行的命令，智能体退出后仍在跑，并且可以跨进程追踪。这是 pir 独有的：上游 pi 没有 jobs 命令。',
        },
        facts: ['start / list / wait / log / kill / clean', 'output.log capped at 256 MiB'],
      },
      {
        title: { en: 'Sessions are pi-compatible', zh: '会话与 pi 兼容' },
        body: {
          en: 'JSONL transcripts, byte-compatible with upstream pi. Continue, resume, fork, tail-page open, compact and navigate the branch tree.',
          zh: 'JSONL 记录，与上游 pi 字节兼容。可以续跑、恢复、fork、尾页打开、压缩，并浏览分支树。',
        },
        facts: ['-c / -r / --fork', 'PIR_SESSION_DIR override'],
      },
      {
        title: { en: 'Checkpoints and undo', zh: '检查点与撤销' },
        body: {
          en: 'Every edit and write snapshots its target, so a session can be rewound to a file state rather than reconstructed from memory.',
          zh: '每次 edit / write 都会给目标文件打快照，会话可以回退到某个文件状态，而不是靠记忆重建。',
        },
        facts: ['pir checkpoint list | restore | run'],
      },
    ],
  },
  {
    id: 'providers',
    title: { en: 'Providers & models', zh: 'Provider 与模型' },
    lead: {
      en: 'A frozen catalog rather than a discovery call, so `pir models list` is deterministic and offline.',
      zh: '目录是冻结的内嵌数据，而不是联网发现，所以 `pir models list` 结果确定、离线可用。',
    },
    items: [
      {
        // `{providers}` / `{models}` are substituted at render time from
        // /api/site, so the card never advertises a catalog size that no
        // longer matches the repository.
        title: { en: '{providers} providers, {models} model entries', zh: '{providers} 家 provider，{models} 条模型' },
        body: {
          en: 'Shipped as embedded JSON and pinned by a test. Credential precedence is stored OAuth > stored API key > environment, and models.json overrides the catalog.',
          zh: '以 JSON 内嵌发布，并由测试钉住。凭据优先级为已存储 OAuth > 已存储 API key > 环境变量；models.json 可覆盖目录。',
        },
        facts: ['{providers} providers', '{models} models', 'pinned by a test'],
        href: '/docs/providers',
      },
      {
        title: { en: '{oauth} OAuth flows', zh: '{oauth} 种 OAuth 流程' },
        body: {
          en: 'Browser and device-code logins for the providers that need them, sharing one auth HTTP client.',
          zh: '需要 OAuth 的 provider 都支持浏览器或设备码登录，共用同一个认证 HTTP 客户端。',
        },
        facts: ['{oauth} providers', 'browser + device code', 'shared auth client'],
        href: '/docs/providers',
      },
      {
        title: { en: 'Native adapters', zh: '原生适配器' },
        body: {
          en: 'OpenAI completions and Responses, Anthropic messages, Google/Vertex with service-account JWT, Bedrock with SigV4, and Mistral conversations.',
          zh: 'OpenAI completions 与 Responses、Anthropic messages、Google/Vertex（含服务账号 JWT）、Bedrock（SigV4）以及 Mistral conversations。',
        },
        facts: [
          'provider-openai',
          'provider-anthropic',
          'provider-google',
          'provider-bedrock',
          'provider-mistral',
        ],
      },
      {
        title: { en: 'Bring your own gateway', zh: '接入自己的网关' },
        body: {
          en: 'OpenAI-compatible endpoints are auto-detected; virtual models and Claude Code environment compatibility are supported.',
          zh: '自动识别 OpenAI 兼容端点；支持虚拟模型，也兼容 Claude Code 的环境变量。',
        },
        facts: ['models.json', 'PIR_/PI_ env vars'],
        href: '/docs/providers',
      },
    ],
  },
  {
    id: 'extend',
    title: { en: 'Extensibility', zh: '可扩展性' },
    lead: {
      en: 'pi’s extension API and package format, unchanged: JavaScript extensions run on QuickJS, builtins are compiled in, MCP works both ways, and skills stay plain markdown.',
      zh: 'pi 的扩展 API 与包格式原样可用：JavaScript 扩展跑在 QuickJS 上，builtin 编译进二进制，MCP 双向可用，skill 仍是纯 markdown。',
    },
    items: [
      {
        title: { en: 'pi extensions on QuickJS', zh: 'pi 扩展，跑在 QuickJS 上' },
        body: {
          en: 'The same pi API and package format: registerTool, registerCommand, registerProvider, registerShortcut, registerMCPServer, ctx.ui, plus node:* shims and SWC for TypeScript.',
          zh: '同一套 pi API 与包格式：registerTool、registerCommand、registerProvider、registerShortcut、registerMCPServer、ctx.ui，外加 node:* shim 与 SWC 处理 TypeScript。',
        },
        facts: ['pi.registerTool', 'extensionLimits + PI_EXT_*', 'no npm at runtime'],
        href: '/docs/extensions',
      },
      {
        title: { en: 'Ten builtins', zh: '十个 builtin' },
        body: {
          en: 'subagent, mode, mcp, codemode, context-mode, tool-search, tool-repair, todo, memory and phone. Only subagent, mode and todo are on by default.',
          zh: 'subagent、mode、mcp、codemode、context-mode、tool-search、tool-repair、todo、memory 与 phone。默认只开启 subagent、mode 和 todo。',
        },
        facts: ['10 builtins', 'default-on: subagent, mode, todo'],
      },
      {
        title: { en: 'MCP client and server', zh: 'MCP 客户端与服务端' },
        body: {
          en: 'Four tool-exposure modes (direct, codemode, deferred, hidden) plus a built-in search-and-replace MCP server you can point other agents at.',
          zh: '四种工具暴露模式（direct、codemode、deferred、hidden），外加一个内置的搜索替换 MCP 服务端，也可以给别的智能体用。',
        },
        facts: ['direct', 'codemode', 'deferred', 'hidden', 'pir mcp-sd'],
        href: '/docs/mcp',
      },
      {
        title: { en: 'Skills, templates, packages', zh: 'Skills、模板与包' },
        body: {
          en: 'SKILL.md discovery with /skill:name, markdown prompt templates as slash commands, and package installs from git, npm: or a local path.',
          zh: '自动发现 SKILL.md 并用 /skill:name 调用；markdown 提示模板即斜杠命令；包可以从 git、npm: 或本地路径安装。',
        },
        facts: ['pir install', 'pir list', 'pir update'],
        href: '/docs/customization',
      },
    ],
  },
  {
    id: 'interfaces',
    title: { en: 'Interfaces', zh: '接口' },
    lead: {
      en: 'A hand-rolled terminal UI, a line-oriented RPC surface, an HTML export, a Rust SDK, and a phone client.',
      zh: '手写的终端 UI、按行传输的 RPC、HTML 导出、Rust SDK，以及一个手机客户端。',
    },
    items: [
      {
        title: { en: 'The TUI', zh: '终端 UI' },
        body: {
          en: 'A crossterm diff painter, not ratatui: streaming markdown, tool cards with exit codes and durations, multiline editor with kill-ring, @file completion, image previews, and OKLCH themes.',
          zh: 'crossterm 差分重绘，而不是 ratatui：流式 markdown、带退出码与耗时的工具卡片、带 kill-ring 的多行编辑器、@file 补全、图片预览和 OKLCH 主题。',
        },
        facts: ['/model', '/thinking', '/compact', '/tree', '/export'],
        href: '/docs/tui',
      },
      {
        title: { en: 'RPC and remote server', zh: 'RPC 与远程服务' },
        body: {
          en: 'JSON Lines over stdin/stdout for the local surface, CBOR framing for the client/server wire protocol. Server auth is required and compared in constant time; remote bash is off by default.',
          zh: '本地接口走 stdin/stdout 上的 JSON Lines，client/server 线上协议用 CBOR 分帧。服务端强制认证且常量时间比较；远程 bash 默认关闭。',
        },
        facts: ['protocol v{protocol}', 'PIR_SERVER_AUTH_TOKEN'],
        href: '/docs/remote',
      },
      {
        title: { en: 'Rust SDK', zh: 'Rust SDK' },
        body: {
          en: 'AgentBuilder with an explicit endpoint, the environment, or your own ProviderRegistry. Closure tools, inline plugins, on_event handlers, and a typed SdkEvent stream.',
          zh: 'AgentBuilder 可以接显式端点、环境配置，或你自己的 ProviderRegistry。支持闭包工具、内联插件、on_event 处理器，以及类型化的 SdkEvent 流。',
        },
        facts: ['AgentBuilder', 'prompt()', 'prompt_stream()'],
        href: '/sdk',
      },
      {
        title: { en: 'Phone client', zh: '手机客户端' },
        body: {
          en: 'A PWA plus a standalone relay: the relay routes messages and stores metadata, but never executes the agent and never retains transcripts.',
          zh: '一个 PWA 加一个独立中继：中继只转发消息、保存元数据，从不执行智能体，也不保留会话记录。',
        },
        facts: ['pir-phone-server', 'wss /agent + /ws'],
        href: '/docs/remote',
      },
    ],
  },
  {
    id: 'security',
    title: { en: 'Security boundary', zh: '安全边界' },
    lead: {
      en: 'The trust boundary is explicit, because an agent with a shell is a serious thing to run.',
      zh: '信任边界是明确写出来的——一个带着 shell 的智能体，是件需要认真对待的事。',
    },
    items: [
      {
        title: { en: 'Pre-handshake auth', zh: '握手前认证' },
        body: {
          en: 'The server token authenticates before any request is parsed and is never logged. Loopback binding is not treated as isolation from other local users.',
          zh: '服务端 Token 在任何请求被解析之前完成认证，且永不写日志。仅绑定回环并不等于与其他本地用户隔离。',
        },
        facts: ['constant-time compare', 'never logged'],
        href: '/docs/remote',
      },
      {
        title: { en: 'Confinement', zh: '路径约束' },
        body: {
          en: 'Path helpers are shared between read, edit and write, and re-established against open handles rather than checked once up front.',
          zh: 'read、edit、write 共用同一套路径辅助函数，并且针对已打开的句柄重新校验，而不是开头查一次就算数。',
        },
        facts: ['read / edit / write share helpers'],
      },
      {
        title: { en: 'Opt-in telemetry only', zh: '只在显式开启时收集遥测' },
        body: {
          en: 'Vendor-neutral spans and counters, off unless enabled, and prompt/transcript/file content is never sent.',
          zh: '厂商中立的 span 与计数器，默认关闭；prompt、会话内容与文件内容永不外发。',
        },
        facts: ['pir-telemetry', 'no content in spans'],
      },
    ],
  },
]
