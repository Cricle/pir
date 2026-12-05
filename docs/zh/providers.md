# Provider 与认证

pir 如何解析凭据，以及哪些 provider 随附。模型*定义*
（models.json、思考等级、成本）在 [`models.md`](models.md) 中；内置的
`anthropic` Claude Code 环境也在那里有记载。

## 凭据优先级

对于每个请求，第一个可用的来源胜出：

1. `~/.pi/agent/auth.json` 中存储的凭据——存储的 OAuth 优先于
   存储的 API key。
2. Provider 的环境变量（见下文）。
3. `models.json` provider 条目中显式的 `apiKey`
   （[`models.md`](models.md)），或 `--api-key`。

Session 作用域的动态/OAuth overlay 隔离父/子 provider 解析；
原生 auth 钩子保持进程范围，后者胜出。

`pir auth status` 会打印两个面：`OAuth providers` 及其登录
状态，然后是 `API-key providers` 及其每个环境变量的设置/未设置状态，以及是否
存在存储的凭据。

裸 `pir auth` 在未配置任何内容时是一个**选择器**——三种按优先排序的获取凭据方式，
每种都以一条可粘贴的命令结束——否则打印 `status`
报告。该报告面向在若干 provider 之间做决定的人；
一台什么都没配置的机器需要知道下一步该做什么，而不是全部 45 个 provider
叫什么。

## 命令

```bash
pir auth                   # chooser when unconfigured, else the status report
pir auth status            # OAuth + API-key state per provider
pir auth login <provider>  # run the provider's OAuth flow (browser/device code)
pir auth logout <provider> # clear the stored credential
pir auth check             # resolve credentials without sending a request
pir auth print-api-key     # print the resolved key for the current model
```

## OAuth provider

`pir auth login <provider>` 可用于九个具有已注册流程的
provider（`crates/pir-core/src/ai/auth/resolve.rs`，`OAUTH_PROVIDERS`）：

```text
anthropic, github-copilot, kimi-coding, meta, openai, openai-codex,
openrouter, radius, xai
```

Token 连同其到期时间落入 `~/.pi/agent/auth.json`；`pir` 在使用时刷新它们。

## API-key provider

每个 provider 的环境变量（`crates/pir-core/src/ai/auth/mod.rs`，`env_api_keys`）。
`anthropic` 把 `ANTHROPIC_AUTH_TOKEN`/`ANTHROPIC_OAUTH_TOKEN` 解析为
`Authorization: Bearer` 头，把 `ANTHROPIC_API_KEY` 解析为 `x-api-key`；其
优先级在 [`models.md`](models.md#authentication-header-precedence) 中有记载。

| Provider | 环境变量 |
|---|---|
| `amazon-bedrock` | `AWS_BEARER_TOKEN_BEDROCK`, `AWS_ACCESS_KEY_ID` |
| `anthropic` | `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_OAUTH_TOKEN`, `ANTHROPIC_API_KEY` |
| `ant-ling` | `ANT_LING_API_KEY` |
| `azure` | `AZURE_OPENAI_API_KEY` |
| `baseten` | `BASETEN_API_KEY` |
| `cerebras` | `CEREBRAS_API_KEY` |
| `cloudflare-ai-gateway` | `CLOUDFLARE_API_KEY` |
| `cloudflare-workers-ai` | `CLOUDFLARE_API_KEY` |
| `deepseek` | `DEEPSEEK_API_KEY` |
| `fireworks` | `FIREWORKS_API_KEY` |
| `github-copilot` | `COPILOT_GITHUB_TOKEN` |
| `google` | `GEMINI_API_KEY`, `GOOGLE_API_KEY` |
| `google-vertex` | `GOOGLE_CLOUD_API_KEY` |
| `groq` | `GROQ_API_KEY` |
| `huggingface` | `HF_TOKEN` |
| `kimi-coding` | `KIMI_API_KEY` |
| `meta` | `META_API_KEY` |
| `minimax` | `MINIMAX_API_KEY` |
| `minimax-cn` | `MINIMAX_CN_API_KEY` |
| `mistral` | `MISTRAL_API_KEY` |
| `moonshotai` | `MOONSHOT_API_KEY` |
| `moonshotai-cn` | `MOONSHOT_API_KEY` |
| `nvidia` | `NVIDIA_API_KEY` |
| `openai` | `OPENAI_API_KEY` |
| `openrouter` | `OPENROUTER_API_KEY` |
| `opencode` / `opencode-go` | `OPENCODE_API_KEY` |
| `qwen-token-plan` / `qwen-token-plan-individual` | `QWEN_TOKEN_PLAN_API_KEY` |
| `qwen-token-plan-cn` / `qwen-token-plan-individual-cn` | `QWEN_TOKEN_PLAN_CN_API_KEY` |
| `radius` | `RADIUS_API_KEY` |
| `together` | `TOGETHER_API_KEY` |
| `typesafe` | `TYPESAFE_API_KEY` |
| `vercel-ai-gateway` | `AI_GATEWAY_API_KEY` |
| `xai` | `XAI_API_KEY` |
| `xiaomi` | `XIAOMI_API_KEY` |
| `xiaomi-token-plan-ams` | `XIAOMI_TOKEN_PLAN_AMS_API_KEY` |
| `xiaomi-token-plan-cn` | `XIAOMI_TOKEN_PLAN_CN_API_KEY` |
| `xiaomi-token-plan-sgp` | `XIAOMI_TOKEN_PLAN_SGP_API_KEY` |
| `zai` | `ZAI_API_KEY` |
| `zai-coding-cn` | `ZAI_CODING_CN_API_KEY` |

此表涵盖具有有文档记载的环境变量的 provider；冻结的 catalog
更大。见下方的 catalog。

## 内置 catalog

pir 随附上游 provider catalog 的冻结快照：**43 个 provider /
1,767 个模型条目**，从
`crates/pir-core/src/ai/providers/catalog/*.json` 嵌入，并由
`tests/suites/ai_catalog_full_w10.rs` 逐条目固定。它是快照，不是实时的 models.dev
镜像。

`pir models list` 和 `--list-models [search]` 显示解析后的注册表；
`pir models` 打印已配置的模型。`models.json` 条目会按 provider 覆盖或
扩展 catalog。

适配器选择（`api`）和 OpenAI 兼容自动侦测在
[`models.md`](models.md) 中有记载。
