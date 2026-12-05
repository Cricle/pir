/** Provider names for the marquee. Order is cosmetic; the count is the fact. */

export const providers: string[] = [
  'OpenAI',
  'Anthropic',
  'Google',
  'Vertex',
  'Bedrock',
  'Mistral',
  'Groq',
  'DeepSeek',
  'Cerebras',
  'Fireworks',
  'Together',
  'OpenRouter',
  'xAI',
  'z.ai',
  'Qwen',
  'Moonshot',
  'MiniMax',
  'Azure',
  'Cloudflare',
  'Vercel',
  'NVIDIA',
  'HuggingFace',
  'GitHub Copilot',
  'Kimi',
  'Meta',
  'Radius',
  'Xiaomi',
]

/** Platforms CI attaches to every tag. */
export const releaseTargets: { label: string; artifact: string }[] = [
  { label: 'Linux x86_64 (static)', artifact: 'pir-<tag>-linux-x86_64-musl.tar.gz' },
  { label: 'Windows x86_64', artifact: 'pir-<tag>-windows-x86_64.zip' },
  { label: 'macOS arm64', artifact: 'pir-<tag>-macos-arm64.tar.gz' },
  { label: 'macOS x86_64', artifact: 'pir-<tag>-macos-x86_64.tar.gz' },
]
