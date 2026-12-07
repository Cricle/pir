# Custom providers

Every upstream protocol adapter is implemented natively — see
[models.md](models.md) for the `api` values. A "custom provider" is therefore
just a `models.json` entry whose `baseUrl` points at your gateway: no code, no
plugin, no rebuild.

This page covers the four things that actually go wrong when you add one:
picking the adapter, knowing which wire format the endpoint needs, routing
requests dynamically, and getting the credential to the right header.

## Where the file lives and how it layers

`models.json` lives in the agent directory: `~/.pi/agent/models.json`, or
`$PIR_AGENT_DIR/models.json` when that is set. It is JSONC — comments, trailing
commas and a UTF-8 BOM are accepted and stripped before parsing, because a
hand-written config is the only kind there is. The file is capped at 8 MiB.

A provider entry is composed in four layers, in this order
(`compose_provider_models`, `crates/pir-core/src/ai/providers/pi_config.rs`):

| Layer | What it contributes |
|---|---|
| Built-in catalog | The provider's shipped models, if the id matches one (43 providers / 1,767 entries) |
| Provider fields | `baseUrl`, `api`, `headers`, `compat` applied to every model of the provider |
| `models[]` entries | Upserted by `id`: an existing catalog model is replaced, a new id is appended |
| `modelOverrides` | Patched onto the merged list by `id` last, chat models only |

The practical consequence: **you can override one field of a catalog model**
without restating it. A `models[]` entry whose `id` matches a shipped model
replaces that model wholesale, but a `modelOverrides` entry patches it.

## Choosing the adapter

`api` selects the protocol. It is per-model, falling back to the provider, then
to a catalog default for that model id, then to `openai-chat`:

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

Leaving `api` out is a supported choice, not an omission: an unknown endpoint
gets `openai-chat` and pir does not probe the endpoint to discover otherwise.

## What a minimal entry looks like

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

## The `cost` object

`cost` is not optional decoration: `/session` reports spend from it, and the
schema validator rejects a definition that omits any of the four per-Mtok rates
(`input`, `output`, `cacheRead`, `cacheWrite` —
`validate_cost` in `pi_config.rs`). Tiered pricing uses `cost.tiers[]`, where
each tier must carry `inputTokensAbove` **and** all four rates.

The one exception is `modelOverrides`, which is a partial schema: there, every
cost field is optional, because an override is a patch.

## Credentials and headers

The credential is resolved once, in this order:

1. `--api-key` on the command line
2. `apiKey` in `models.json` — a literal, `$ENV`, `${ENV}`, or `!command`
3. A stored credential from `pir auth` (OAuth first, then a stored API key)
4. The provider's environment variables (`OPENAI_API_KEY`, ...)

Headers merge provider-first, then per-model: a model's `headers` win over the
provider's for the same name. A JSON `null` value is meaningful — it suppresses
a same-named default header rather than sending it empty, which is how you turn
off a header a catalog provider would otherwise add.

`authHeader: true` at the provider level sends the resolved key as
`Authorization: Bearer` instead of
whatever that adapter's default placement is. Reach for it when a gateway
accepts only bearer auth on an otherwise OpenAI-compatible endpoint.

`settings.httpProxy` (or `PI_HTTP_PROXY` / `HTTPS_PROXY` / `HTTP_PROXY`) applies
as the request proxy for every request, including custom providers.

## OpenAI-compatible auto-detection

An endpoint behind a known id or host gets the right wire shapes without any
`compat` block, because pir derives them from the provider id and base URL
(`detect_compat`, `crates/pir-core/src/ai/api/openai/compat_detect.rs`). This
covers the differences that actually break a request:

- whether the token cap goes out as `max_tokens` or `max_completion_tokens`
- whether tool calls arrive in the legacy `function_call` shape
- which `thinking` / reasoning payload the model expects
- cache-control and session-affinity header formats
- whether streaming needs `stream_options.include_usage`

Detection matches on ids such as `deepseek`, `moonshotai`, `zai`, `together`,
`cerebras`, `nvidia`, `openrouter`, `ant-ling` and the Cloudflare hosts, plus
their base URLs. An explicit `compat` block on the model or provider wins
per field over anything detected.

For an endpoint none of that recognises, set `compat` by hand — it is per-field,
so you only state what differs:

```json
"compat": { "supportsReasoningEffort": true, "supportsStrictMode": false }
```

The knobs that decide whether a request is even accepted are
`supportsReasoningEffort`, `supportsStrictMode`, `samplingParamsByThinkingLevel`,
and — on the Anthropic adapters that share the struct —
`supportsStrictTools`, `forceAdaptiveThinking`, `supportsTemperature`,
`supportsCacheControlOnTools` and `allowEmptySignature`. Defaults lean to the
conservative side: `supportsStrictMode` is off unless you say so, because
OpenAI compatibility does not imply JSON-schema strictness.

## Virtual models: routing per request

A virtual model is a catalog entry that exists only to route. JS extensions
register one with `pi.registerVirtualModel`; the registration names the provider
it appears under, a model `id`, and the `physical` model every request goes to:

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

An optional `route(request)` callback can pick the physical model per request
instead, overriding `physical`. The request carries the virtual `model`, the
requested `thinkingLevel`, and the `messages` for this call, plus any `state`
returned on the previous route. The callback returns
`{ model: { provider, id }, thinkingLevel?, state? }` — it names the model it
wants, and the host turns that into the physical route:

```js
route: (request) => ({
  model: { provider: "my-gateway", id: pickByTokenCount(request.messages) },
  thinkingLevel: "high",
  state: { routed: (request.state?.routed ?? 0) + 1 },
})
```

A callback that returns anything without a non-empty `model.provider` and
`model.id` is rejected, and the request falls back to the static `physical`
model rather than failing.

`state` is the sticky router state: it is stored per registration and fed back
as `request.state` on later routes, so a callback can count requests or remember
a choice.

A decision's `thinkingLevel` is advisory: it is carried on the decision, but a
request keeps the level it was made with. Thinking levels are set through
`thinkingLevelMap` in `models.json` (see [models.md](models.md)).

The virtual model joins the session's model registry, so `/model` cycling and
the TUI model list see it. Usage and cost flow through the routed provider's
accounting, and `modelOverride.contextWindow` / `modelOverride.maxTokens`
override the limits shown before the first response — compaction thresholds read
them.

Virtual-model state survives resume: new registrations are persisted as
`pi.virtual-model-state` entries on the branch. A plugin's registrations are
re-synced on every prompt, so removing an extension removes its virtual models
without leaving stale entries behind.

## See also

- [models.md](models.md) — `models.json` fields, `thinkingLevelMap`, Claude Code
  environment compatibility
- [providers.md](../../providers.md) — the built-in provider list and credential
  precedence
- [extensions.md](../../extensions.md) — the extension API that hosts
  `registerVirtualModel`
