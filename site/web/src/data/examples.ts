/**
 * Code samples and the feature-size table.
 *
 * The Rust samples are copied from examples/ and docs/sdk.md so the website and
 * the repository cannot disagree; the size figures are the measured table from
 * docs/archive/superseded/FEATURES.md §4.1 (fat LTO, stripped).
 */

import type { Localized } from './features'

export interface Sample {
  id: string
  title: Localized
  body: Localized
  language: string
  code: string
  /** Shell command: identical in both locales, never translated. */
  command?: string
}

export const sdkSamples: Sample[] = [
  {
    id: 'quickstart',
    title: { en: 'Build an agent and run one prompt', zh: '构建一个智能体并跑一条 prompt' },
    body: { en: 'One complete offline program: a custom Provider, one prompt, then shutdown. No network, no API key, no ~/.pi state, and no provider-* feature — with_registry dispatches straight to your provider.', zh: '一个完整的离线程序：自定义 Provider、一条 prompt，然后关闭。不需要网络、不需要 API key、不碰 ~/.pi 状态，也不需要任何 provider-* feature——with_registry 直接把请求交给你的 provider。' },
    language: 'rust',
    code: `use pir::sdk::testing::{text_message, ScriptedProvider}; // your backend instead of the scripted double
use pir::sdk::{AgentBuilder, SdkError};

#[tokio::main]
async fn main() -> Result<(), SdkError> {
    let (registry, model) = ScriptedProvider::registry(vec![text_message("Hello from the pir SDK.")]);

    let agent = AgentBuilder::new()
        .with_registry(registry, model)
        .system_prompt("You are a tiny offline example agent.")
        .hermetic()
        .build()
        .await?;

    println!("assistant: {}", agent.ask("Say hello.").await?);
    agent.shutdown().await?;
    Ok(())
}`,
    command: 'cargo run --example quickstart --no-default-features --features "sdk,sdk-testkit"',
  },
  {
    id: 'tools',
    title: { en: 'Add a tool as a closure', zh: '用闭包加一个工具' },
    body: { en: 'A closure tool receives the argument object and returns a ToolResult; a typed AgentTool additionally receives a ToolContext with cwd, abort state and the session environment.', zh: '闭包工具收到参数对象并返回 ToolResult；强类型的 AgentTool 还会收到一个 ToolContext，里面有 cwd、abort 状态和会话环境。' },
    language: 'rust',
    code: `.tool(
    "shout",
    "Upper-case the provided text",
    json!({
        "type": "object",
        "properties": {
            "text": { "type": "string", "description": "Text to upper-case" }
        },
        "required": ["text"]
    }),
    |args| async move {
        let text = args["text"].as_str().unwrap_or_default();
        ToolResult::ok(text.to_uppercase())
    },
)`,
    command: 'cargo run --example tools --no-default-features --features "sdk,sdk-testkit,tools"',
  },
  {
    id: 'streaming',
    title: { en: 'Stream typed events instead of one outcome', zh: '用类型化事件流代替单个结果' },
    body: { en: 'prompt_stream hands back a bounded SdkEvent stream: turn boundaries, message deltas, tool execution and the settle that ends the run.', zh: 'prompt_stream 返回一个有界的 SdkEvent 流：轮次边界、消息增量、工具执行，以及结束整次运行的 settle。' },
    language: 'rust',
    code: `let mut events = agent.prompt_stream_with_outcome("Call echo, then explain.");

while let Some(event) = events.next().await {
    match event {
        SdkEvent::TurnStart { turn_index } => println!("[{turn_index}] turn start"),
        SdkEvent::MessageUpdate { delta, thinking } => {
            // token deltas, and reasoning text when thinking is on
        }
        SdkEvent::ToolExecutionEnd {
            tool_name,
            is_error,
            duration_ms,
            ..
        } => println!("{tool_name} error={is_error} {duration_ms}ms"),
        SdkEvent::AgentSettled { aborted } => break,
        other => println!("    [{}]", event_name(&other)),
    }
}`,
    command: 'cargo run --example streaming --no-default-features --features "sdk,sdk-testkit"',
  },
]

export interface SizeRow {
  features: string
  size: string
}

/**
 * Release binary sizes by feature set, across two build profiles.
 *
 * The first three rows are the embed profile from `docs/sdk.md` (opt-level
 * `"s"`, fat LTO, one codegen unit) — the sizes a consumer of the crate pays.
 * The last two are the default `[profile.release]` (opt-level 3, *thin* LTO,
 * four codegen units, stripped): what `cargo build --release` produces with no
 * overrides. They are not comparable row-for-row, which is why the footnote
 * names both profiles instead of implying one table.
 *
 * `pir, full` was re-measured at 77.5 MiB by `scripts/perf/site_facts.py`; the
 * 73.3 MiB it replaced came from the 0.3.4 planning document and had drifted.
 */
export const sizeTable: SizeRow[] = [
  { features: 'sdk only', size: '8.67 MiB' },
  { features: 'sdk, sdk-testkit, session, skills + tool', size: '9.15 MiB' },
  { features: 'sdk, sdk-testkit, session, skills, tool, provider-openai', size: '10.11 MiB' },
  { features: 'pir-minimal (zero features)', size: '12.74 MiB' },
  { features: 'pir, full', size: '77.5 MiB' },
]

export interface ExampleRow {
  name: string
  demonstrates: Localized
  features: string
}

export const examples: ExampleRow[] = [
  { name: 'quickstart', demonstrates: { en: 'Custom provider, one prompt', zh: '自定义 provider，一条 prompt' }, features: 'sdk, sdk-testkit' },
  { name: 'streaming', demonstrates: { en: 'Typed event stream', zh: '类型化事件流' }, features: 'sdk, sdk-testkit' },
  { name: 'tools', demonstrates: { en: 'Closure and typed tools', zh: '闭包工具与强类型工具' }, features: 'sdk, sdk-testkit, tools' },
  { name: 'plugin', demonstrates: { en: 'Inline plugins and on_event', zh: '内联插件与 on_event' }, features: 'sdk, sdk-testkit' },
  { name: 'control', demonstrates: { en: 'steer, follow_up, abort', zh: 'steer、follow_up、abort' }, features: 'sdk, sdk-testkit' },
  { name: 'builtin', demonstrates: { en: 'A compiled-in builtin', zh: '编译进二进制的 builtin' }, features: 'sdk, sdk-testkit, subagent' },
  { name: 'builtins_matrix', demonstrates: { en: 'todo, memory, tool-search, tool-repair', zh: 'todo、memory、tool-search、tool-repair' }, features: 'sdk, sdk-testkit, full' },
  { name: 'extension', demonstrates: { en: 'A JS/TS extension on QuickJS', zh: '运行在 QuickJS 上的 JS/TS 扩展' }, features: 'sdk, sdk-testkit, extensions' },
  { name: 'sessions', demonstrates: { en: 'Sessions plus plugins', zh: '会话与插件' }, features: 'sdk, sdk-testkit, session' },
  { name: 'session_lifecycle', demonstrates: { en: 'start / continue / fork across processes', zh: '跨进程的 start / continue / fork' }, features: 'sdk, sdk-testkit, session' },
  { name: 'session_compaction', demonstrates: { en: 'Manual compaction', zh: '手动压缩' }, features: 'sdk, sdk-testkit, session' },
  { name: 'mini_coding', demonstrates: { en: 'A real read → edit → bash repair', zh: '真实的 read → edit → bash 修复流程' }, features: 'sdk, sdk-testkit, tools' },
  { name: 'real_endpoint', demonstrates: { en: 'A live provider endpoint', zh: '连接真实的 provider 端点' }, features: 'sdk, sdk-testkit, session, skills' },
  { name: 'proxy', demonstrates: { en: 'Routing through an app proxy', zh: '通过应用代理转发' }, features: 'sdk, sdk-testkit' },
]
