# 模型、Provider 与凭据

pir 内置一份冻结的 provider 目录，并按四层顺序解析每次请求：CLI 参数、设置、
`models.json`、内置目录。本文覆盖模型解析、自定义网关、凭据与 Claude Code
环境。43 个 provider / 1,780 个模型条目由
`tests/suites/ai_catalog_full_w10.rs` 逐条锁定。

## 解析顺序

模型与 provider 按以下顺序解析：

1. `--provider` / `--model`（或 `PI_PROVIDER` / `PI_MODEL`）。
2. `--models` 模式，或设置 `enabledModels` 范围。
3. 设置 `defaultProvider` / `defaultModel`。
4. 内置目录。

`models.json` 按 provider 覆盖或扩展目录。目录是快照，不是 models.dev 的实时镜像；
`pir update --models` 刷新可用的远程覆盖。

## 凭据优先级

每次请求按以下顺序取第一个可用来源：

1. `~/.pi/agent/auth.json` 中的存储凭据——存储的 OAuth 优先于存储的 API key。
2. provider 的环境变量（见下表）。
3. `models.json` 中 provider 条目的显式 `apiKey`，或 `--api-key`。

会话级的动态/OAuth 覆盖会隔离父/子 provider 解析；原生认证钩子是进程级、
后写者胜。token 不会写入会话记录，也不会写日志；只有
`pir auth print-api-key` 会打印。

```bash
pir auth                   # 未配置时引导，否则显示状态
pir auth status            # 逐 provider 的 OAuth + API key 状态
pir auth login <provider>  # 运行 OAuth 流程
pir auth login <provider> --api-key     # 改为保存 API key
pir auth login <provider> --no-browser  # 不打开浏览器（设备码方式）
pir auth logout <provider> # 清除存储凭据
pir auth check             # 只解析凭据，不发送请求
pir auth print-api-key     # 打印当前模型的解析结果
```

`--api-key` 通过 provider 的 API key 登录保存密钥，而不是账号登录；没有该登录
方式的 provider 会报错并指出应改用账号登录。`--no-browser` 不打开浏览器：跳过
首项（浏览器）登录方式、改用下一项（如设备码）；只有浏览器一种方式的流程照常
运行，只是不打开 URL；跳过的方式会以“To use … instead, run …”提示给出。两个
标志不能同时使用（`--no-browser only applies to account sign-in; omit it with
--api-key.`）。登录成功后 pir 会刷新该 provider 的模型目录，Radius 登录还会把
全局 `mcp.json` 中指向 Radius MCP 的服务器改为使用这次登录。

### OAuth provider

有注册流程的九个 provider（`crates/pir-core/src/ai/auth/resolve.rs` 的
`OAUTH_PROVIDERS`）：

```text
anthropic, github-copilot, kimi-coding, meta, openai, openai-codex,
openrouter, radius, xai
```

token 连同过期时间写入 `~/.pi/agent/auth.json`，pir 在需要时刷新。

### API key provider

每个 provider 的环境变量（`crates/pir-core/src/ai/auth/mod.rs` 的
`env_api_keys`）。`anthropic` 把 `ANTHROPIC_AUTH_TOKEN` /
`ANTHROPIC_OAUTH_TOKEN` 作为 `Authorization: Bearer`，把
`ANTHROPIC_API_KEY` 作为 `x-api-key`。

| Provider | 环境变量 |
|---|---|
| `amazon-bedrock` | `AWS_BEARER_TOKEN_BEDROCK`, `AWS_ACCESS_KEY_ID` |
| `anthropic` | `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_OAUTH_TOKEN`, `ANTHROPIC_API_KEY` |
| `ant-ling` | `ANT_LING_API_KEY` |
| `azure` | `AZURE_OPENAI_API_KEY` |
| `baseten` | `BASETEN_API_KEY` |
| `cerebras` | `CEREBRAS_API_KEY` |
| `cloudflare-ai-gateway` / `cloudflare-workers-ai` | `CLOUDFLARE_API_KEY` |
| `deepseek` | `DEEPSEEK_API_KEY` |
| `fireworks` | `FIREWORKS_API_KEY` |
| `github-copilot` | `COPILOT_GITHUB_TOKEN` |
| `google` | `GEMINI_API_KEY`, `GOOGLE_API_KEY` |
| `google-vertex` | `GOOGLE_CLOUD_API_KEY` |
| `groq` | `GROQ_API_KEY` |
| `huggingface` | `HF_TOKEN` |
| `kimi-coding` | `KIMI_API_KEY` |
| `meta` | `META_API_KEY` |
| `minimax` / `minimax-cn` | `MINIMAX_API_KEY` / `MINIMAX_CN_API_KEY` |
| `mistral` | `MISTRAL_API_KEY` |
| `moonshotai` / `moonshotai-cn` | `MOONSHOT_API_KEY` |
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
| `xiaomi-token-plan-ams` / `-cn` / `-sgp` | `XIAOMI_TOKEN_PLAN_AMS_API_KEY` / `_CN_` / `_SGP_` |
| `zai` / `zai-coding-cn` | `ZAI_API_KEY` / `ZAI_CODING_CN_API_KEY` |

上表覆盖有文档环境变量的 provider；冻结目录更大。实时权威列表见
`pir auth status`。

## `models.json`

文件位于 agent 目录：`~/.pi/agent/models.json`，或
`$PIR_AGENT_DIR/models.json`。它是 JSONC——接受注释、尾逗号与 UTF-8 BOM——
上限 8 MiB。

provider 条目按四层合成（`crates/pir-core/src/ai/providers/pi_config.rs` 的
`compose_provider_models`）：

| 层 | 贡献 |
|---|---|
| 内置目录 | 该 provider 已发布的模型（id 匹配时） |
| provider 字段 | `baseUrl`、`api`、`headers`、`compat`，作用于该 provider 的所有模型 |
| `models[]` 条目 | 按 `id` 插入或替换：匹配目录模型则整体替换，新 id 则追加 |
| `modelOverrides` | 最后按 `id` 打补丁，仅聊天模型 |

实际结果是：`models[]` 整体替换目录模型，而 `modelOverrides` 只改一个字段，
不必重述整个模型。

```json
{
  "providers": {
    "my-gateway": {
      "name": "My Gateway",
      "baseUrl": "https://gw.example.com/v1",
      "api": "openai-completions",
      "apiKey": "$MY_GATEWAY_KEY",
      "models": [
        {
          "id": "my-model",
          "name": "My Model",
          "reasoning": true,
          "input": ["text", "image"],
          "contextWindow": 200000,
          "maxTokens": 8192,
          "cost": { "input": 3.0, "output": 15.0, "cacheRead": 0.3, "cacheWrite": 3.75 }
        }
      ]
    }
  }
}
```

`apiKey` 接受字面量、`$ENV`、`${ENV}` 或 `!command`。省略 `api` 时依次回退到
provider、该模型 id 的目录默认值、`openai-chat`；pir 不会探测端点来猜协议。

省略 `maxTokens` 时默认 16384（上游 pi 的默认值），省略 `contextWindow` 时
默认 128000；显式值必须是正整数。模型条目还可以带 `samplingParams`（随每个
请求原样发送）、`samplingParamsByThinkingLevel`（按思考级别覆盖在
`samplingParams` 之上），以及自己的 `compat` 块——它会在 provider 级 `compat`
之下逐字段合并。

### 适配器

| `api` 值 | 协议 |
|---|---|
| `openai-completions`（别名 `openai-chat`） | OpenAI Chat Completions |
| `openai-responses` | OpenAI Responses |
| `anthropic-messages` | Anthropic Messages |
| `google-generative-ai` | Gemini API |
| `google-vertex` | Vertex AI |
| `mistral-conversations` | Mistral |
| `bedrock-converse-stream` | AWS Bedrock |
| `azure-openai-responses` | Azure OpenAI |
| `openai-codex-responses` | Codex responses |
| `pi-messages` | Radius |

### `cost` 对象

`cost` 不是装饰：`/session` 用它报告花费，schema 校验会拒绝缺少四个每 Mtok
费率（`input`、`output`、`cacheRead`、`cacheWrite`）的定义。分层定价用
`cost.tiers[]`，每层必须同时带 `inputTokensAbove` 与四个费率。
`modelOverrides` 是例外：那里每个 cost 字段都可选，因为它是补丁。

### 请求头与兼容性

请求头先 provider 后 per-model 合并，同名时模型胜出。JSON `null` 表示抑制同名
默认头，而不是发送空值。provider 级 `authHeader: true` 会把解析出的 key 作为
`Authorization: Bearer` 发送。

对已知 provider id 与主机，pir 会从 id 和 base URL 推导 OpenAI 兼容的线格式
（`crates/pir-core/src/ai/api/openai/compat_detect.rs` 的 `detect_compat`）：
token 上限字段名、旧式 tool-call 形状、reasoning 载荷、cache-control/会话亲和
头，以及 `stream_options.include_usage`。检测匹配 `deepseek`、`moonshotai`、
`zai`、`together`、`cerebras`、`nvidia`、`openrouter`、`ant-ling` 与 Cloudflare
主机等 id 及其 base URL。显式 `compat` 块按字段胜出。对无法识别的端点，只声明
不同的字段：

```json
"compat": { "supportsReasoningEffort": true, "supportsStrictMode": false }
```

默认偏保守：`supportsStrictMode` 默认关闭，因为 OpenAI 兼容不代表 JSON schema
严格模式。决定请求是否会被接受的关键开关是 `supportsReasoningEffort`、
`supportsStrictMode`、`samplingParamsByThinkingLevel`，以及共享该结构体的
Anthropic 适配器上的 `supportsStrictTools`、`forceAdaptiveThinking`、
`supportsTemperature`、`supportsEagerToolInputStreaming`、
`supportsCacheControlOnTools`、`supportsMidConvoSystemMessages` 与
`allowEmptySignature`。

`settings.httpProxy`（或 `PI_HTTP_PROXY` / `HTTPS_PROXY` / `HTTP_PROXY`）作用于
所有请求，包括自定义 provider。

### 虚拟模型

虚拟模型是只为路由而存在的目录条目。JS 扩展用
`pi.registerVirtualModel` 注册：

```js
export default function (pi) {
  pi.registerVirtualModel({
    provider: "my-gateway",
    id: "my-router",
    name: "My Router",
    physical: { provider: "my-gateway", id: "my-model" },
  });
}
```

可选的 `route(request)` 回调可以按请求选择物理模型，覆盖 `physical`。请求携带
虚拟 `model`、请求的 `thinkingLevel`、本次调用的 `messages` 以及上一次路由返回
的 `state`。它返回 `{ model: { provider, id }, thinkingLevel?, state? }`；没有
非空 `model.provider` 与 `model.id` 的回调会被拒绝，请求回退到静态 `physical`。
`state` 按注册持久，作为后续路由的 `request.state` 回传。决策里的
`thinkingLevel` 只是建议：请求保持发起时的等级。

注册还可携带 `reasoning`（默认取物理模型的标志）、`systemPrompt`（为路由后的
请求前置）以及 `modelOverride.contextWindow` / `modelOverride.maxTokens`（首次
响应前显示的限额；compaction 阈值会读取它们）。

虚拟模型会加入会话模型注册表，因此 `/model` 循环与 TUI 模型列表都能看到它。
用量与花费走被路由 provider 的账目。注册会以 `pi.virtual-model-state` 条目持久化，
并在每次提示时重新同步，移除扩展即移除其虚拟模型；注册的 `source` 是 `session`、
`plugin:<path>` 或 `host`。

## Claude Code 环境

Claude Code 的 Anthropic 协议环境无需 `models.json`：

```bash
ANTHROPIC_BASE_URL=https://gateway.example
ANTHROPIC_AUTH_TOKEN=<token>
ANTHROPIC_MODEL=gpt-5
ANTHROPIC_DEFAULT_OPUS_MODEL=gpt-5
ANTHROPIC_DEFAULT_SONNET_MODEL=gpt-5
ANTHROPIC_DEFAULT_HAIKU_MODEL=gpt-5
CLAUDE_CODE_MAX_CONTEXT_TOKENS=1000000
CLAUDE_CODE_MAX_OUTPUT_TOKENS=65536
```

这些值只从进程环境读取，从不写盘。它们配置内置 `anthropic` provider，因此
`--model anthropic/<id>`、`/model`、`pir print` 与 `--list-models` 都能看到
合成条目。

`anthropic-messages` 请求的**请求头优先级**：

1. 显式 `models.json` `apiKey`（以及 `--api-key` 或存储凭据）作为 `x-api-key`；
   含 `sk-ant-oat` 的 OAuth token 则作为 `Authorization: Bearer`。
   `models.json` `headers` 中显式的 `authorization` 或 `x-api-key` 总是最后胜出。
2. `ANTHROPIC_AUTH_TOKEN`，其次 `ANTHROPIC_OAUTH_TOKEN`，作为
   `Authorization: Bearer`。
3. `ANTHROPIC_API_KEY` 作为 `x-api-key`。

没有显式 key、token 或认证头时，请求在发送前失败。

**引导优先级**：显式 provider `baseUrl` 优先于 `ANTHROPIC_BASE_URL`；环境模型
id 只在目录或 `models.json` 尚未定义时加入；`ANTHROPIC_MODEL` 只在设置与
`models.json` 都未声明默认值时成为默认。合成模型为 `reasoning: true`，接受文本
与图片，上下文/输出上限取 `CLAUDE_CODE_MAX_CONTEXT_TOKENS` /
`CLAUDE_CODE_MAX_OUTPUT_TOKENS`（默认 200000 / 32000）。

## 思考等级

`thinkingLevelMap` 把请求的等级映射到模型支持的等级：

```json
"thinkingLevelMap": { "minimal": null, "low": "low", "medium": "low", "high": "high" }
```

`null` 表示禁用该等级；shift+tab 会按映射钳制。页脚显示钳制后的请求，worker
报告真实结果。

## 模型元数据

- `input: ["text", "image"]` — 视觉支持；`read` 的内联图片路径会为非视觉模型降级。
- `inputLimits.images.resize` — 内联图片缩放配置
  （`maxWidth` / `maxHeight` / `maxBytes` / `jpegQuality`）。
- `cost` — 每 Mtok 费率，用于 `/session` 花费与用量计费。
- `--list-models [search]` 列出解析后的注册表并支持模糊过滤；`pir models`
  打印当前配置模型；`pir models list` 列出全部。

### 图片生成 API

图片模型的 `api` 字段决定由哪个 provider 接口来生成：

| `api` | 端点 | 请求体 |
|---|---|---|
| `openrouter-chat-images` | `POST {baseUrl}/chat/completions` | chat completions；图片随 assistant 消息返回 |
| `openrouter-images` | `POST {baseUrl}/images` | OpenRouter 的图片端点：`model`、`prompt`（文本部分用空行连接）、`response_format: b64_json`，图片输入走 `input_references` |

内置的 OpenRouter 图片条目全部是 `openrouter-chat-images`：catalog 不保留
models.dev 的 `endpoints` 元数据，所以上游据此推导的按模型 `/api/v1/images`
选择无法离线复现。对于声明了 `openrouter-images` 的条目（`models.json` 覆盖可以
做到），该接口是完整实现的，两条路径都有单元测试覆盖。

## 另见

- [`extensions.md`](extensions.md) — `registerVirtualModel` 与 JS API。
- [`settings.md`](settings.md) — `defaultProvider`、`enabledModels`、`httpProxy`。
- [`environment-variables.md`](environment-variables.md) — 全部 provider 环境变量。
