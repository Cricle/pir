# 添加模型

pir 按以下顺序解析模型：`--provider/--model`、`--models` 模式（或 settings
的 `enabledModels` 作用域）、settings 的 `defaultProvider`/`defaultModel`，以及内置 catalog
（`crates/pir-core/src/ai/providers/catalog/*.json`，43 个 provider / 1,767 个模型条目）。

## models.json

将 `models.json` 放在 agent 目录中（`~/.pi/agent/models.json`，或 `PIR_AGENT_DIR`）：

```json
{
  "providers": {
    "my-gateway": {
      "name": "My Gateway",
      "baseUrl": "https://gw.example.com/v1",
      "api": "openai-completions",
      "apiKey": "sk-...",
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

模型的 `cost` 对象要求全部四项每 Mtok 费率——`input`、`output`、`cacheRead`、`cacheWrite`；schema
校验器会拒绝省略其中任何一项的定义（`crates/pir-core/src/ai/providers/pi_config.rs:477`）。

`apiKey` 允许使用 `$ENV` 和 `!command` 模板（与上游一致）。`api` 选择适配器：
`openai-completions`（别名 `openai-chat`）、`openai-responses`、`anthropic-messages`、`google-generative-ai`、
`google-vertex`、`mistral-conversations`、`bedrock-converse-stream`、`azure-openai-responses`、
`openai-codex-responses`、`pi-messages`（Radius）。省略 `api` 时会回退到 provider 配置，然后是
catalog 模型默认值，最后是 `openai-chat`（`crates/pir-core/src/ai/providers/pi_config.rs:1013`）；OpenAI 兼容适配器
会从 provider id/base URL 自动侦测其兼容性开关（`crates/pir-core/src/ai/api/openai/compat_detect.rs`）。

## Claude Code 环境兼容性

Claude Code 的 Anthropic 协议环境可原样工作，无需 `models.json`：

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

这些值仅从进程环境读取，绝不写入磁盘；它们配置内置的 `anthropic`
provider，因此 `--model anthropic/<id>`、`/model`、`pir print` 和 `--list-models` 都能看到合成的条目。

### 认证头优先级

对于 `anthropic-messages` 请求，按顺序：

1. 显式的 models.json `apiKey`（也包括 `--api-key` / 已存储的凭据）会作为 `x-api-key` 发送——或者当它是
   包含 `sk-ant-oat` 的 OAuth token 时作为 `Authorization: Bearer` 发送。models.json `headers` 中显式的 `authorization` 或
   `x-api-key` 总是优先（最后应用）。
2. `ANTHROPIC_AUTH_TOKEN`，然后是 `ANTHROPIC_OAUTH_TOKEN`，作为 `Authorization: Bearer <token>` 发送。
3. `ANTHROPIC_API_KEY` 作为 `x-api-key` 发送。

没有显式的 key、token 或 auth 头时，请求会在发送前失败。OAuth 访问 token
（包含 `sk-ant-oat`）保持 Claude Code 的隐蔽请求形状。

### 引导优先级

环境值填补空缺；显式配置优先：

- **Base URL**：显式的 models.json provider `baseUrl` 优先；否则 `ANTHROPIC_BASE_URL` 替换
  anthropic 模型的 base URL。显式的按模型 `baseUrl` 仍按模型优先。
- **模型**：来自 `ANTHROPIC_MODEL` 和三个 `ANTHROPIC_DEFAULT_{OPUS,SONNET,HAIKU}_MODEL` 别名的 id
  仅在尚未被 catalog 或 models.json 定义时才添加；定义绝不会被重复或
  覆盖（name、context、限制、headers、base URL 保持显式）。
- **合成条目**：id/name 是环境中的模型 id；`reasoning: true`；输入 `["text", "image"]`；
  `contextWindow` 来自 `CLAUDE_CODE_MAX_CONTEXT_TOKENS`（默认 `200000`）；`maxTokens` 来自
  `CLAUDE_CODE_MAX_OUTPUT_TOKENS`（默认 `32000`）。
- **默认模型**：仅当 settings.json 和
  models.json 都未声明 `defaultProvider`/`defaultModel` 时，`ANTHROPIC_MODEL`（或第一个别名 id）才成为默认值；
  当 `ANTHROPIC_MODEL` 和别名未设置时不会凭空发明 id，且仅 `ANTHROPIC_BASE_URL` 会保留
  catalog 默认值。

## 思考等级

`thinkingLevelMap` 把请求的等级映射到模型支持的内容：

```json
"thinkingLevelMap": { "minimal": null, "low": "low", "medium": "low", "high": "high" }
```

`null` 值会禁用该等级；shift+tab 会按映射钳制（页脚显示被钳制的请求，worker
报告真实结果）。

## 模型级元数据

- `input: ["text", "image"]`——视觉支持（`read` 的内联图像路径会对非视觉模型降级）。
- `inputLimits.images.resize`——内联图像缩放 profile
  （`maxWidth`/`maxHeight`/`maxBytes`/`jpegQuality`）；`cost`——用于 `/session` 成本渲染和
  用量重新计费的每 Mtok 费率。`--list-models [search]` 列出解析后的注册表（模糊过滤）；`pir models` 打印
  已配置的模型。
