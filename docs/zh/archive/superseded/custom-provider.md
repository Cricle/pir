# 自定义 provider

上游所有协议适配器都已原生实现 —— 关于 `api` 取值见 [models.md](models.md)。因此“自定义
provider”只是一个 `baseUrl` 指向你的网关的 `models.json` 条目：不用写代码，不用插件，也不用重新编译。

本页覆盖添加时真正会出问题的四件事：选适配器、知道端点需要哪种 wire 格式、按请求动态路由、把凭据送到正确的
请求头。

## 文件位置与分层方式

`models.json` 位于 agent 目录：`~/.pi/agent/models.json`，设置 `$PIR_AGENT_DIR` 时则是
`$PIR_AGENT_DIR/models.json`。它是 JSONC —— 注释、尾随逗号和 UTF-8 BOM 都会被接受并在解析前剥除，
因为手写配置就是唯一的配置。文件上限 8 MiB。

一个 provider 条目按以下顺序由四层合成
（`compose_provider_models`，`crates/pir-core/src/ai/providers/pi_config.rs`）：

| 层 | 贡献内容 |
|---|---|
| 内置目录 | 该 provider 随附的模型（id 匹配时，共 43 provider / 1,767 条） |
| provider 字段 | `baseUrl`、`api`、`headers`、`compat`，作用于该 provider 的每个模型 |
| `models[]` 条目 | 按 `id` upsert：已存在的目录模型被整体替换，新 id 追加 |
| `modelOverrides` | 最后按 `id` 打到合并后的列表上，仅限 chat 模型 |

实际后果：**你可以只覆盖目录模型的某一个字段**，不必重述整个模型。`models[]` 里 id 相同的条目会整体替换
该模型，而 `modelOverrides` 里同 id 的条目只做字段级修补。

## 选择适配器

`api` 决定协议。它按模型取值，然后回退到 provider，再到该模型 id 的目录默认值，最后到 `openai-chat`：

| `api` 取值 | wire 协议 |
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

省略 `api` 是受支持的选择而非疏漏：未知端点会得到 `openai-chat`，pir 不会去探测端点来发现别的答案。

## 最小条目长什么样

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

## `cost` 对象

`cost` 不是可选装饰：`/session` 的花费统计来自它，而 schema 校验会拒绝缺少任一每-Mtok 费率的定义
（`input`、`output`、`cacheRead`、`cacheWrite` —— `pi_config.rs` 中的 `validate_cost`）。
分层计价使用 `cost.tiers[]`，其中每一层都必须带 `inputTokensAbove` **以及**四个费率。

唯一的例外是 `modelOverrides`：它是部分 schema，那里每个 cost 字段都可选，因为 override 本身就是补丁。

## 凭据与请求头

凭据按以下顺序解析一次：

1. 命令行上的 `--api-key`
2. `models.json` 的 `apiKey` —— 字面量、`$ENV`、`${ENV}` 或 `!command`
3. `pir auth` 存储的凭据（先 OAuth，再存储的 API key）
4. provider 的环境变量（`OPENAI_API_KEY` 等）

请求头先 provider 后按模型合并：同名时模型的 `headers` 覆盖 provider 的。JSON `null` 值是有意义的 ——
它会抑制同名的默认请求头而不是发一个空值，这就是关掉目录 provider 本会添加的某个请求头的办法。

provider 级的 `authHeader: true` 会把解析出的 key 以 `Authorization: Bearer` 发送，而不管该适配器
默认放在哪里。当一个网关在其它方面兼容 OpenAI、却只接受 bearer 认证时用它。

`settings.httpProxy`（或 `PI_HTTP_PROXY` / `HTTPS_PROXY` / `HTTP_PROXY`）作为所有请求的代理，
自定义 provider 也不例外。

## OpenAI 兼容自动识别

通过已知 id 或主机暴露的端点无需任何 `compat` 块就能得到正确的 wire 形状，因为 pir 会从 provider id 和
base URL 推导它们（`detect_compat`，`crates/pir-core/src/ai/api/openai/compat_detect.rs`）。
这覆盖了真正会让请求失败的那些差异：

- token 上限是以 `max_tokens` 还是 `max_completion_tokens` 发出
- tool call 是否走旧的 `function_call` 形状
- 模型期望哪种 `thinking` / reasoning 载荷
- cache-control 和 session-affinity 的请求头格式
- 流式响应是否需要 `stream_options.include_usage`

识别会匹配 `deepseek`、`moonshotai`、`zai`、`together`、`cerebras`、`nvidia`、`openrouter`、
`ant-ling` 与 Cloudflare 主机等 id 及其 base URL。模型或 provider 上显式的 `compat` 块按字段
覆盖任何自动识别结果。

对于以上都不认识的端点，手写 `compat` —— 它是按字段的，只需要写明差异：

```json
"compat": { "supportsReasoningEffort": true, "supportsStrictMode": false }
```

决定请求能否被接受的关键开关是 `supportsReasoningEffort`、`supportsStrictMode`、
`samplingParamsByThinkingLevel`，以及共用同一结构体的 Anthropic 适配器上的
`supportsStrictTools`、`forceAdaptiveThinking`、`supportsTemperature`、
`supportsCacheControlOnTools` 和 `allowEmptySignature`。默认值偏保守：除非显式开启，
`supportsStrictMode` 是关的，因为 OpenAI 兼容并不代表支持 JSON-schema 严格模式。

## 虚拟模型：按请求路由

虚拟模型是只负责路由的目录条目。JS 扩展用 `pi.registerVirtualModel` 注册；注册时指定它在哪个
provider 下出现、模型 `id`，以及每个请求都路由到的 `physical` 模型：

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

可选的 `route(request)` 回调可以改为按请求选择 physical 模型，覆盖 `physical`。请求携带虚拟
`model`、请求的 `thinkingLevel`、本次调用的 `messages`，以及上一次 route 返回的任何 `state`。
回调返回 `{ model: { provider, id }, thinkingLevel?, state? }` —— 它声明想要的模型，宿主再把它
转成 physical 路由：

```js
route: (request) => ({
  model: { provider: "my-gateway", id: pickByTokenCount(request.messages) },
  thinkingLevel: "high",
  state: { routed: (request.state?.routed ?? 0) + 1 },
})
```

如果回调返回的对象没有非空的 `model.provider` 和 `model.id`，该决定会被拒绝，请求回退到静态
`physical` 模型而不是失败。

`state` 是粘性的路由状态：它按注册项保存，并在之后的 route 中作为 `request.state` 回传，
因此回调可以统计请求数或记住某个选择。

决定里的 `thinkingLevel` 是建议性的：它随决定携带，但请求会保留它被发起时的级别。思考级别通过
`models.json` 的 `thinkingLevelMap` 设置（见 [models.md](models.md)）。

该虚拟模型会加入 session 的模型 registry（因此 `/model` 轮换和 TUI 模型列表都能看到它），
其用量与成本经由被路由 provider 的核算流动，`modelOverride.contextWindow` /
`modelOverride.maxTokens` 会覆盖首响应之前显示的限额 —— 压缩阈值会读取它们。

虚拟模型状态能在 resume 后存活：新的注册会作为 `pi.virtual-model-state` 条目持久化到分支上。
插件的注册在每次 prompt 时重新同步，因此移除某个扩展也会移除它的虚拟模型，不留陈旧条目。

## 参见

- [models.md](models.md) —— `models.json` 字段、`thinkingLevelMap`、Claude Code 环境兼容
- [providers.md](../../providers.md) —— 内置 provider 列表与凭据优先级
- [extensions.md](../../extensions.md) —— 承载 `registerVirtualModel` 的扩展 API
