# Models, providers, and credentials

pir ships a frozen provider catalog and resolves every request through the same
four layers: CLI flags, settings, `models.json`, and the built-in catalog. This
page covers model resolution, custom gateways, credentials, and the Claude Code
environment. The 43-provider / 1,782-entry catalog is pinned by
`tests/suites/ai_catalog_full_w10.rs`.

## Resolution order

Model and provider are resolved in this order:

1. `--provider` / `--model` (or `PI_PROVIDER` / `PI_MODEL`).
2. `--models` patterns, or the settings `enabledModels` scope.
3. Settings `defaultProvider` / `defaultModel`.
4. The built-in catalog.

A `models.json` entry overrides or extends the catalog per provider. The catalog
is a snapshot, not a live models.dev mirror; `pir update --models` refreshes the
remote overlays where available.

## Credential precedence

For a request, the first available source wins:

1. A stored credential in `~/.pi/agent/auth.json` — stored OAuth before a
   stored API key.
2. The provider's environment variables (table below).
3. An explicit `apiKey` in a `models.json` provider entry, or `--api-key`.

Session-scoped dynamic/OAuth overlays isolate parent/child provider resolution;
native auth hooks stay process-wide, last-wins. Tokens are never written to
session transcripts and never logged; `pir auth print-api-key` is the only
command that prints one.

```bash
pir auth                   # chooser when unconfigured, else the status report
pir auth status            # OAuth + API-key state per provider
pir auth login <provider>  # run the provider's OAuth flow
pir auth login <provider> --api-key     # save an API key instead
pir auth login <provider> --no-browser  # do not open a browser (device code)
pir auth logout <provider> # clear the stored credential
pir auth check             # resolve credentials without sending a request
pir auth print-api-key     # print the resolved key for the current model
```

`--api-key` saves an API key through the provider's api-key login instead of
signing in with an account; a provider that exposes no such login refuses and
names the account sign-in as the way in. `--no-browser` keeps the browser shut:
the browser sign-in method is skipped in favour of the next one (e.g. device
code), a flow whose only method is the browser sign-in still runs but never
opens the URL, and the "To use … instead, run …" hint names the skipped method.
The two flags cannot be combined (`--no-browser only applies to account
sign-in; omit it with --api-key.`). After a successful login pir refreshes that
provider's model catalog, and a Radius login points the global `mcp.json`'s
Radius server at the login.

### OAuth providers

`pir auth login <provider>` works for the nine providers with a registered flow
(`OAUTH_PROVIDERS` in `crates/pir-core/src/ai/auth/resolve.rs`):

```text
anthropic, github-copilot, kimi-coding, meta, openai, openai-codex,
openrouter, radius, xai
```

Tokens land in `~/.pi/agent/auth.json` with their expiry; pir refreshes them on
use.

### API-key providers

Environment variables per provider (`env_api_keys` in
`crates/pir-core/src/ai/auth/mod.rs`). `anthropic` resolves
`ANTHROPIC_AUTH_TOKEN` / `ANTHROPIC_OAUTH_TOKEN` to an
`Authorization: Bearer` header and `ANTHROPIC_API_KEY` to `x-api-key`.

| Provider | Environment variables |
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

This table covers providers with a documented env var; the frozen catalog is
larger. Run `pir auth status` for the authoritative live list.

## `models.json`

The file lives in the agent directory: `~/.pi/agent/models.json`, or
`$PIR_AGENT_DIR/models.json`. It is JSONC — comments, trailing commas and a
UTF-8 BOM are accepted — and capped at 8 MiB.

A provider entry is composed in four layers
(`compose_provider_models` in `crates/pir-core/src/ai/providers/pi_config.rs`):

| Layer | What it contributes |
|---|---|
| Built-in catalog | The provider's shipped models, if the id matches one |
| Provider fields | `baseUrl`, `api`, `headers`, `compat` applied to every model of the provider |
| `models[]` entries | Upserted by `id`: a matching catalog model is replaced, a new id is appended |
| `modelOverrides` | Patched onto the merged list by `id` last, chat models only |

The practical consequence: a `models[]` entry replaces a catalog model
wholesale, while `modelOverrides` patches one field without restating the model.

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

`apiKey` accepts a literal, `$ENV`, `${ENV}`, or `!command`. An omitted `api`
falls back to the provider, then a catalog default for that model id, then
`openai-chat`; pir never probes the endpoint to discover the protocol.

An omitted `maxTokens` defaults to 16384 (upstream pi's default) and an omitted
`contextWindow` to 128000; a present value must be a positive integer. A model
entry may also carry `samplingParams` (sent verbatim with every request),
`samplingParamsByThinkingLevel` (per-level overrides applied on top of
`samplingParams`), and its own `compat` block, which is merged field-by-field
under the provider-level `compat`.

### Adapters

| `api` value | Wire protocol |
|---|---|
| `openai-completions` (alias `openai-chat`) | OpenAI Chat Completions |
| `openai-responses` | OpenAI Responses |
| `anthropic-messages` | Anthropic Messages |
| `google-generative-ai` | Gemini API |
| `google-vertex` | Vertex AI |
| `mistral-conversations` | Mistral |
| `bedrock-converse-stream` | AWS Bedrock |
| `azure-openai-responses` | Azure OpenAI |
| `openai-codex-responses` | Codex responses |
| `pi-messages` | Radius |

### The `cost` object

`cost` is not optional decoration: `/session` reports spend from it, and the
schema validator rejects a definition that omits any of the four per-Mtok rates
(`input`, `output`, `cacheRead`, `cacheWrite`). Tiered pricing uses
`cost.tiers[]`, where each tier must carry `inputTokensAbove` **and** all four
rates. `modelOverrides` is the exception: every cost field there is optional,
because an override is a patch.

### Headers and compatibility

Headers merge provider-first, then per-model; a model's `headers` win for the
same name. A JSON `null` value suppresses a same-named default header rather
than sending it empty. `authHeader: true` at the provider level sends the
resolved key as `Authorization: Bearer` instead of the adapter's default
placement.

For known provider ids and hosts, pir derives the OpenAI-compatible wire shapes
from the id and base URL (`detect_compat` in
`crates/pir-core/src/ai/api/openai/compat_detect.rs`): token-cap field name,
legacy tool-call shape, reasoning payload, cache-control/session-affinity
headers, and `stream_options.include_usage`. Detection matches ids such as
`deepseek`, `moonshotai`, `zai`, `together`, `cerebras`, `nvidia`, `openrouter`,
`ant-ling` and the Cloudflare hosts, plus their base URLs. An explicit `compat`
block wins per field over anything detected. For an unrecognised endpoint,
state only what differs:

```json
"compat": { "supportsReasoningEffort": true, "supportsStrictMode": false }
```

Defaults are conservative: `supportsStrictMode` is off unless you say so,
because OpenAI compatibility does not imply JSON-schema strictness. The knobs
that decide whether a request is even accepted are `supportsReasoningEffort`,
`supportsStrictMode`, `samplingParamsByThinkingLevel`, and — on the Anthropic
adapters that share the struct — `supportsStrictTools`, `forceAdaptiveThinking`,
`supportsTemperature`, `supportsEagerToolInputStreaming`,
`supportsCacheControlOnTools`, `supportsMidConvoSystemMessages` and
`allowEmptySignature`.

`settings.httpProxy` (or `PI_HTTP_PROXY` / `HTTPS_PROXY` / `HTTP_PROXY`) applies
to every request, including custom providers.

### Virtual models

A virtual model is a catalog entry that exists only to route. JS extensions
register one with `pi.registerVirtualModel`:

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

An optional `route(request)` callback can pick the physical model per request,
overriding `physical`. The request carries the virtual `model`, the requested
`thinkingLevel`, the `messages` for this call, and any `state` returned on the
previous route. It returns `{ model: { provider, id }, thinkingLevel?, state? }`;
a callback without a non-empty `model.provider` and `model.id` is rejected and
the request falls back to the static `physical` model. `state` is sticky per
registration and fed back as `request.state` on later routes. A decision's
`thinkingLevel` is advisory: the request keeps the level it was made with.

Registrations may also carry `reasoning` (defaults to the physical model's flag),
`systemPrompt` (prepended for routed requests), and `modelOverride.contextWindow`
/ `modelOverride.maxTokens` (limits shown before the first response; compaction
thresholds read them).

The virtual model joins the session's model registry, so `/model` cycling and
the TUI model list see it. Usage and cost flow through the routed provider's
accounting. Registrations are persisted as `pi.virtual-model-state` entries and
re-synced on every prompt, so removing an extension removes its virtual models;
a registration's `source` is `session`, `plugin:<path>` or `host`.

## Claude Code environment

The Claude Code Anthropic-protocol environment works without `models.json`:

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

Values are read from the process environment only, never written to disk. They
configure the built-in `anthropic` provider, so `--model anthropic/<id>`,
`/model`, `pir print`, and `--list-models` see the synthesized entries.

**Header precedence** for `anthropic-messages` requests:

1. An explicit `models.json` `apiKey` (also `--api-key` or a stored credential)
   is sent as `x-api-key`, or as `Authorization: Bearer` for an OAuth token
   containing `sk-ant-oat`. An explicit `authorization` or `x-api-key` in
   `models.json` `headers` always wins.
2. `ANTHROPIC_AUTH_TOKEN`, then `ANTHROPIC_OAUTH_TOKEN`, is sent as
   `Authorization: Bearer`.
3. `ANTHROPIC_API_KEY` is sent as `x-api-key`.

With no explicit key, token, or auth header, the request fails before sending.

**Bootstrap precedence**: an explicit provider `baseUrl` wins over
`ANTHROPIC_BASE_URL`; env model ids are added only when the catalog or
`models.json` does not already define them; `ANTHROPIC_MODEL` becomes the
default only when neither settings nor `models.json` declares a default.
Synthesized models are `reasoning: true`, accept text and images, and take their
context/output limits from `CLAUDE_CODE_MAX_CONTEXT_TOKENS` /
`CLAUDE_CODE_MAX_OUTPUT_TOKENS` (defaults 200000 / 32000).

## Thinking levels

`thinkingLevelMap` maps a requested level to what the model supports:

```json
"thinkingLevelMap": { "minimal": null, "low": "low", "medium": "low", "high": "high" }
```

A `null` value disables that level; shift+tab clamps to the map. The footer shows
the clamped request, and the worker reports the truth.

## Model metadata

- `input: ["text", "image"]` — vision support; `read`'s inline-image path
  downgrades for non-vision models.
- `inputLimits.images.resize` — inline-image resize profile
  (`maxWidth` / `maxHeight` / `maxBytes` / `jpegQuality`).
- `cost` — per-Mtok rates for `/session` cost rendering and usage rebilling.
- `--list-models [search]` lists the resolved registry with a fuzzy filter;
  `pir models` prints the configured model; `pir models list` lists all.

### Image-generation APIs

An image model's `api` decides which provider surface generates it:

| `api` | Endpoint | Body |
|---|---|---|
| `openrouter-chat-images` | `POST {baseUrl}/chat/completions` | Chat completions; the image comes back in the assistant message |
| `openrouter-images` | `POST {baseUrl}/images` | OpenRouter's image endpoint: `model`, `prompt` (text parts joined by a blank line), `response_format: b64_json`, plus `input_references` for image inputs |
| `openai-images` | `POST {baseUrl}/images/generations`, and multipart `POST {baseUrl}/images/edits` for image inputs | OpenAI Images API: `model`, `prompt`, `size`, `n`, `quality`, `background`, `output_format` |
| `google-imagen` | `POST {baseUrl}/models/{model}:predict`, long-running: `:predictLongRunning` + `:fetchPredictOperation` | Imagen: `instances[{prompt, negativePrompt}]` + `parameters{sampleCount, aspectRatio, seed}` |

Every built-in OpenRouter image entry carries `openrouter-chat-images`: the
catalog does not retain models.dev `endpoints` metadata, so the per-model
`/api/v1/images` selection upstream derives from it cannot be reproduced
offline. `openrouter-images` is fully implemented for entries that declare it
(a `models.json` override can), and both surfaces are exercised by the unit suites.

#### `openai-images`

Covers OpenAI's own API and every OpenAI-shaped gateway (Azure-style proxies,
third-party resellers): they differ only in base URL, model id, and whether the
gateway insists on asynchronous task submission. The adapter adapts to that at
runtime rather than needing a separate `api` variant:

1. Submit synchronously. A rejection whose message says the model needs async
   submission (`asynchronous` / `async submission` / `requires async` / `异步`)
   is *safe to retry*: such a rejection means the request was never accepted,
   so the resubmission cannot double-bill.
2. Resubmit with `async: true` and `response_format: "url"`.
3. Poll `GET {baseUrl}/images/generations/{task_id}` until the task reaches
   `completed` / `succeeded` (or fails), bounded by
   `ImagesRequestOptions::timeout_ms` (default 180 s) at a 3 s interval.
   `timeout_ms` must not exceed `MAX_IMAGE_TIMEOUT_MS` (one day); a larger
   value is rejected as a validation error before any request is sent, so an
   absurd timeout cannot become an unbounded poll.

Any other error is surfaced verbatim — the original body is passed through so
an unrecognized wording is diagnosable rather than silently rewritten.

Sizes: a native `size` string (`"1536x1024"`) is sent verbatim and wins over
`width`×`height`; without either, the provider default applies. Image inputs
route to `/images/edits` as RFC 7578 multipart (`image`, optional `mask`,
`prompt`, `size`, `n`, ...).

#### `google-imagen`

`width`/`height` are mapped onto Imagen's supported aspect ratios
(`1:1`, `4:3`, `3:4`, `16:9`, `9:16`). The API key travels in the
`x-goog-api-key` header, not a query parameter — a URL lands in logs and proxy
history far more often than a header. Model ids that name a long-running
surface (`veo`, `long-running`, `video`) or requests carrying the
`x-pir-long-running` header take the `:predictLongRunning` +
`:fetchPredictOperation` path; everything else is a single `:predict`.
A safety-filtered prediction surfaces `raiFilteredReason` as the error instead
of a bare "no image".

#### Configuration: three states

The image path works in all three, and each overrides the one before it:

1. **No configuration at all** — `sdk::ImageEndpoint` carries everything a
   request needs (base URL, API protocol, model id, optional key and knobs).
   `sdk::generate_image(&endpoint, prompt)` reads no agent directory, no
   `models.json`, no `auth.json`.
2. **`models.json`** — a provider entry can declare image models with
   `"type": "image"` and `"output": ["image"]`; the loader registers them for
   `Images` dispatch.
3. **Built-in catalog** — the OpenAI (`gpt-image-1`, `gpt-image-1-mini`) and
   Google (`imagen-4.0-generate-001` and friends) entries ship with the
   embedded catalog.

An explicit `ImagesOptions::api_key` wins; otherwise the normal credential
chain applies (stored credential, OAuth, then the provider's environment
variable — `OPENAI_API_KEY` for OpenAI, `GEMINI_API_KEY` / `GOOGLE_API_KEY`
for Google).

## See also

- [`extensions.md`](extensions.md) — `registerVirtualModel` and the JS API.
- [`settings.md`](settings.md) — `defaultProvider`, `enabledModels`, `httpProxy`.
- [`environment-variables.md`](environment-variables.md) — every provider env var.
