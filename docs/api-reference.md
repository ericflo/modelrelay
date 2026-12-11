# API Reference (`api.modelrelay.io`)

ModelRelay exposes a single OpenAI- and Anthropic-compatible HTTPS endpoint — **`https://api.modelrelay.io`** (or your self-hosted relay URL) — backed by your connected WebSocket workers.

## Authentication

Every request needs an API key. Make one on the dashboard's **API Keys** page, and send it in either header format:

- `Authorization: Bearer <MODELRELAY_API_KEY>` (OpenAI Chat Completions, Responses, `/v1/models`)
- `x-api-key: <MODELRELAY_API_KEY>` (Anthropic Messages `/v1/messages`)

Without a valid key the relay answers `401`. A request reaches only the workers and models of the key's account. The key is never passed on to a worker or its backend.

## Endpoints

| Method & Path | Protocol | Notes |
|---|---|---|
| `GET /v1/models` | OpenAI model list | Live models across your account's workers, preserving backend metadata (context length, max tokens, reasoning efforts, modalities) |
| `POST /v1/chat/completions` | OpenAI Chat Completions | Unary JSON or unbuffered SSE streaming (`"stream": true`) |
| `POST /v1/responses` | OpenAI Responses API | Supports `input` and SSE event pass-through |
| `POST /v1/messages` | Anthropic Messages API | Send `x-api-key` and `anthropic-version: 2023-06-01` |
| `GET /health` | Relay health | Unauthenticated JSON status (`status`, `version`, `workers_connected`, `queue_depth`, `uptime_secs`, `models_provider`) |
| `GET` `PUT /v1/routing` | Routing settings | Your account's routing settings |
| `GET /v1/routing/stats` | Routing counters | What your account's requests did: how many were routed, how many landed on a warm cache, and so on. Counted per account |
| `/v1/virtual-models`, `/v1/fleet/*` | Virtual models | Register models that rent a GPU on the first request, with your own GPU cloud keys and spending limits. See [Virtual Models](virtual-models.md) |

## `curl` Examples

### List live models

```bash
curl https://api.modelrelay.io/v1/models \
  -H "Authorization: Bearer $MODELRELAY_API_KEY"
```

### Chat Completions

```bash
curl https://api.modelrelay.io/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -d '{
    "model": "qwen3.5-27b",
    "messages": [{"role": "user", "content": "Explain WebSockets in one sentence."}]
  }'
```

### Streaming Chat Completions (SSE)

Pass `-N` to disable curl buffering. Pressing `Ctrl+C` drops the HTTP connection and propagates a `Cancel` message over WebSocket to stop generation on the worker:

```bash
curl -N https://api.modelrelay.io/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -d '{
    "model": "qwen3.5-27b",
    "stream": true,
    "messages": [{"role": "user", "content": "Write a haiku about local GPUs."}]
  }'
```

### OpenAI Responses API

```bash
curl https://api.modelrelay.io/v1/responses \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -d '{
    "model": "qwen3.5-27b",
    "input": "List three advantages of local inference."
  }'
```

### Anthropic Messages API

```bash
curl https://api.modelrelay.io/v1/messages \
  -H "Content-Type: application/json" \
  -H "x-api-key: $MODELRELAY_API_KEY" \
  -H "anthropic-version: 2023-06-01" \
  -d '{
    "model": "qwen3.5-27b",
    "max_tokens": 256,
    "messages": [{"role": "user", "content": "Hello!"}]
  }'
```

## Routing & Status Codes

- Model selection reads the JSON `"model"` field (or falls back to an `X-Model` header).
- Optional worker-group routing accepts `X-Provider: <name>` or `"provider": "<name>"`.
- `400` missing `model`, `401` invalid/missing API key, `413` request exceeds the configured HTTP body limit (default 64 MiB) or WebSocket message limit (default 129 MiB, including JSON envelope/escaping overhead), `502` local backend error, `503` no eligible worker, queue full, or timed out waiting in the queue, `504` timed out waiting for the worker's response.

## OAuth PKCE for Browser & Web Apps

Web apps (such as [chat.neuralcolumn.com](https://chat.neuralcolumn.com)) can connect a user's ModelRelay account using OAuth 2.0 PKCE (`S256`):

1. Redirect the user to `https://modelrelay.io/oauth/authorize` with `callback_url` (or `redirect_uri`), `code_challenge`, `code_challenge_method=S256`, optional `state`, and optional `key_label`.
2. After approval, ModelRelay redirects to `callback_url?code=<single-use-code>&state=<state>`.
3. Exchange the code directly from the browser via CORS-enabled `POST https://modelrelay.io/api/v1/auth/keys` (JSON) or `POST https://modelrelay.io/oauth/token` (form-urlencoded or JSON):

```bash
curl -X POST https://modelrelay.io/api/v1/auth/keys \
  -H "Content-Type: application/json" \
  -d '{
    "code": "mrc_...",
    "code_verifier": "...",
    "code_challenge_method": "S256"
  }'
# Returns: {"key":"mr_live_...","access_token":"mr_live_...","token_type":"Bearer","api_base_url":"https://api.modelrelay.io/v1"}
```
