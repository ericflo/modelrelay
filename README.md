<p align="center">
  <img src="assets/logo.png" width="180" alt="ModelRelay logo — a carrier pigeon mid-flight with a rolled scroll">
</p>

<h1 align="center">ModelRelay</h1>

<p align="center">
  <strong>Stop configuring clients for every GPU box. Workers connect out; requests route in.</strong>
</p>

<p align="center">
  <a href="https://ci.eflorenzano.com"><img src="https://ci.eflorenzano.com/api/badges/ericflo/modelrelay/status.svg" alt="Woodpecker CI"></a>
  <a href="https://github.com/ericflo/modelrelay/releases/latest"><img src="https://img.shields.io/github/v/release/ericflo/modelrelay" alt="Latest Release"></a>
  <a href="https://crates.io/crates/modelrelay-protocol"><img src="https://img.shields.io/crates/v/modelrelay-protocol" alt="crates.io"></a>
  <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/rustc-1.94+-orange.svg" alt="Minimum Rust Version"></a>
  <a href="https://ericflo.github.io/modelrelay/"><img src="https://img.shields.io/badge/docs-GitHub%20Pages-blue" alt="Documentation"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License"></a>
</p>

---

You have GPU boxes running `llama-server` (or Ollama, or vLLM, or anything OpenAI-compatible). Today you either expose each one directly — port forwarding, DNS, firewall rules — or you stick a load balancer in front that doesn't understand LLM streaming or cancellation.

ModelRelay flips the model: a central proxy receives standard inference requests while worker daemons on your GPU boxes connect *out* to it over WebSocket. The proxy handles queueing, routing, streaming pass-through, and cancellation propagation. Clients see one stable endpoint and never need to know about your hardware.

```
  Clients (curl, Claude Code, LiteLLM, Open WebUI, ...)
         │
         │  POST /v1/chat/completions
         │  POST /v1/messages
         ▼
  ┌──────────────────────┐
  │   modelrelay-server  │◄─── workers connect out (WebSocket)
  │   (one stable        │     no inbound ports needed on GPU boxes
  │    endpoint)         │
  └──────────────────────┘
         │  routes request to best available worker
         ▼
  ┌────────┐  ┌────────┐  ┌────────┐
  │worker-1│  │worker-2│  │worker-3│
  │ llama  │  │ ollama │  │ vllm   │  ← your GPU boxes,
  │ server │  │        │  │        │    anywhere on any network
  └────────┘  └────────┘  └────────┘
```

## Desktop App

ModelRelay Desktop is a native tray application that wraps the worker daemon in a lightweight GUI. It stays in your system tray and manages the connection to your relay server — no terminal required.

**Features:**
- System tray icon showing connection status (connected / disconnected / relaying)
- Settings UI for backend URL, relay server, API key, model selection, and poll interval
- Auto-reconnect on connection loss with status notifications
- Auto-start on login
- Live model list that refreshes as your backend models change

<p align="center">
  <img src="docs/screenshots/desktop/dashboard.png" width="720" alt="ModelRelay Desktop dashboard showing connected status, relay server, active requests, and live model list">
</p>

<p align="center">
  <em>Dashboard with live connection status and model list. Onboarding wizard and full settings pane shown below.</em>
</p>

<p align="center">
  <img src="docs/screenshots/desktop/onboarding.png" width="360" alt="ModelRelay Desktop onboarding wizard on the test-connection step showing a successful result">
  &nbsp;
  <img src="docs/screenshots/desktop/settings.png" width="360" alt="ModelRelay Desktop settings pane with connection, identity, performance, and behavior sections">
</p>

**Download:** Grab the latest installer for your platform from the [Desktop Releases](https://github.com/ericflo/modelrelay/releases?q=desktop) page.

| Platform | Installer |
|----------|-----------|
| Windows | `.msi` or `.exe` |
| macOS | `.dmg` |
| Linux | `.AppImage` or `.deb` |

**Getting started:**
1. Download and install the app for your platform
2. Launch ModelRelay Desktop — it appears in your system tray
3. Right-click the tray icon and open **Settings**
4. Enter your backend URL (e.g. `http://127.0.0.1:8000`), relay server URL, and an API key from your dashboard
5. Click **Connect** — the tray icon updates to show your connection status

The desktop app uses the same `modelrelay-worker` library under the hood, so it supports all the same backends (llama-server, Ollama, vLLM, LM Studio, etc.).

**Auto-updates:** The app checks for new releases on launch and from the tray's **Check for Updates…** menu, then installs signed updates in place — no manual reinstall needed. See [docs/auto-updates.md](docs/auto-updates.md) for how it works and how to cut a release.

## Who is this for?

- **Home GPU users** running local models who want a single API endpoint across multiple machines
- **Teams with on-prem hardware** that need to pool GPU capacity without a service mesh
- **Researchers** juggling models across heterogeneous boxes who are tired of updating client configs

## Why this instead of...

| Alternative | What's missing |
|---|---|
| **Pointing clients directly at llama-server** | No HA, no queue, clients must know about every box, no cancellation |
| **nginx / HAProxy** | Doesn't understand LLM streaming semantics, no queueing, no worker auth, no cancellation propagation |
| **LiteLLM / OpenRouter** | Cloud-first routing — not designed for your own private hardware calling home |

## Hosted Version

Don't want to run the infrastructure yourself? A fully-managed hosted version is available at [modelrelay.io](https://modelrelay.io) — no server setup, no infrastructure to manage. Just get an API key, point your workers at it, and start routing requests. Same open protocol, zero ops burden. It runs the same relay and dashboard you would run yourself.

The hosted service's delivery path is repository-owned and cluster-run: a push
to `main` checks the TLA+ protocol and agent scheduler models (including all 18
negative controls), formatting, strict Clippy, every non-desktop workspace test,
RustSec audit, and cargo-deny policy before publishing `modelrelay-server` and
`modelrelay-cloud`. The same pipeline type-checks and tests the
[event-driven orchestrator](docs/agentic-workload-manager.md#when-the-agent-runs)
before publishing `modelrelay-agent`. Other branches and pull requests
are tested locally and do not execute inside the production cluster. Epsilon
records and rolls out only successful immutable image digests. Kubernetes
manifests and runtime secrets live exclusively in Epsilon; this repository has
no cluster credential. GitHub-hosted workflows are retained only for Pages and
tagged public/cross-platform distribution; they do not deploy or gate the
hosted service.

A hosted release is complete only after Epsilon reconciles signed promotions
for all three images and `https://api.modelrelay.io/health` plus
`https://modelrelay.io/health` return HTTP 200. Roll back by reverting the exact
digests in Epsilon; never retag an image or deploy from here.
If the Woodpecker quality gate fails, no internal image tags are published and
both current production digests are left untouched.

## Quickstart

ModelRelay is two programs and Postgres. The relay (`modelrelay-server`) is what workers connect to and clients send requests to. The dashboard (`modelrelay-cloud`) is where people make an account, sign in, and get API keys. Workers (`modelrelay-worker`) run next to your model servers and join with an API key. The hosted service runs exactly this.

### Docker Compose (recommended)

**1. Start the relay, the dashboard and Postgres:**

```bash
git clone https://github.com/ericflo/modelrelay.git
cd modelrelay
cp .env.example .env   # set POSTGRES_PASSWORD and MODELRELAY_INTERNAL_SECRET
docker compose up -d   # relay on :8080, dashboard on :8081
```

**2. Make the first account.** Open `http://localhost:8081` and sign up. The first account made is the administrator. After that, registration is closed until an administrator opens it or makes accounts for people on the dashboard's **Accounts** tab.

**3. Make an API key** on the dashboard's **API Keys** page.

**4. Start a worker** with that key, next to `llama-server`, Ollama, vLLM, or any OpenAI-compatible backend. On the same machine, put the key in `.env` as `MODELRELAY_API_KEY`, set `WORKER_BACKEND_URL` and `WORKER_MODELS` there to your backend and its models, and run:

```bash
docker compose --profile worker up -d
```

On another machine, run only the worker and point it at the relay:

```bash
./modelrelay-worker \
  --proxy-url http://<relay-host>:8080 \
  --api-key mr_live_... \
  --backend-url http://127.0.0.1:8000 \
  --models llama3.2:3b,llama3.2:1b
```

When other machines connect, set `PUBLIC_RELAY_URL` and `PUBLIC_SITE_URL` in `.env` to the addresses they use. The dashboard shows those addresses on its pages.

### Try it

Every request carries an API key. Without a valid one the relay answers `401`.

```bash
export MODELRELAY_API_KEY=mr_live_...

# Non-streaming
curl http://localhost:8080/v1/chat/completions \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -H 'Content-Type: application/json' \
  -d '{
    "model": "llama3.2:3b",
    "messages": [{"role": "user", "content": "Hello!"}],
    "stream": false
  }'

# Streaming (SSE chunks pass through from the backend)
curl http://localhost:8080/v1/chat/completions \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -H 'Content-Type: application/json' \
  -d '{
    "model": "llama3.2:3b",
    "messages": [{"role": "user", "content": "Hello!"}],
    "stream": true
  }'
```

### Pre-built binaries

Download the latest release for your platform from the [Releases page](https://github.com/ericflo/modelrelay/releases):

| Platform | modelrelay-server | modelrelay-worker |
|----------|-------------------|-------------------|
| Linux x86_64 | `modelrelay-server-linux-amd64` | `modelrelay-worker-linux-amd64` |
| Linux arm64 | `modelrelay-server-linux-arm64` | `modelrelay-worker-linux-arm64` |
| macOS Intel | `modelrelay-server-darwin-amd64` | `modelrelay-worker-darwin-amd64` |
| macOS Apple Silicon | `modelrelay-server-darwin-arm64` | `modelrelay-worker-darwin-arm64` |
| Windows x86_64 | `modelrelay-server-windows-amd64.exe` | `modelrelay-worker-windows-amd64.exe` |
| Windows arm64 | `modelrelay-server-windows-arm64.exe` | `modelrelay-worker-windows-arm64.exe` |

The dashboard has no pre-built binary. Run it from its Docker image, or build it with `cargo build --release -p modelrelay-cloud`.

**Run the relay and the dashboard by hand.** Both need Postgres, each with a database of its own, and both are given the same internal secret:

```bash
export MODELRELAY_INTERNAL_SECRET="$(openssl rand -hex 32)"

# The relay
DATABASE_URL=postgres://modelrelay:<password>@localhost:5432/modelrelay_relay \
  ./modelrelay-server --listen 0.0.0.0:8080

# The dashboard, pointed at the relay
DATABASE_URL=postgres://modelrelay:<password>@localhost:5432/modelrelay_dashboard \
MODELRELAY_RELAY_URL=http://127.0.0.1:8080 \
PUBLIC_RELAY_URL=http://<relay-host>:8080 \
PUBLIC_SITE_URL=http://<relay-host>:8081 \
PORT=8081 \
  ./modelrelay-cloud
```

Then make the first account on the dashboard, copy an API key, and start a worker with it as above.

### Docker

Pre-built public images are published to GitHub Container Registry for versioned releases.

```bash
docker pull ghcr.io/ericflo/modelrelay/modelrelay-server:latest      # the relay
docker pull ghcr.io/ericflo/modelrelay/modelrelay-dashboard:latest   # the dashboard
docker pull ghcr.io/ericflo/modelrelay/modelrelay-worker:latest      # a worker
```

[`docker-compose.yml`](docker-compose.yml) runs the first two with Postgres. To run only a worker on a GPU box:

```bash
docker run \
  --add-host host.docker.internal:host-gateway \
  -e PROXY_URL=http://<relay-host>:8080 \
  -e MODELRELAY_API_KEY=mr_live_... \
  -e BACKEND_URL=http://host.docker.internal:8000 \
  -e MODELS=llama3.2:3b \
  ghcr.io/ericflo/modelrelay/modelrelay-worker:latest
```

For pinned versions, replace `:latest` with a release tag.

### From crates.io

> **Note:** The crates are not yet published to crates.io. Use [pre-built binaries](#pre-built-binaries) or [Docker](#docker) in the meantime. See [CONTRIBUTING.md](CONTRIBUTING.md#ci-secrets) for how to configure the `CRATES_IO_TOKEN` secret for publishing.

```bash
cargo install modelrelay-server modelrelay-worker
```

### Build from source

```bash
cargo build --release -p modelrelay-server -p modelrelay-cloud -p modelrelay-worker
# Binaries: target/release/modelrelay-server  target/release/modelrelay-cloud  target/release/modelrelay-worker
```

## Connecting your tools

Once the relay is running, point your existing tools at it — no special client needed. Each tool needs the relay's URL and an API key.

**curl** — see [Try it](#try-it) above.

**Claude Code** — set the base URL and the key:

```bash
export ANTHROPIC_BASE_URL=http://localhost:8080
export ANTHROPIC_AUTH_TOKEN=mr_live_...
claude    # requests now route through ModelRelay
```

**LiteLLM** — add a model entry in your `config.yaml`:

```yaml
model_list:
  - model_name: llama3.2:3b
    litellm_params:
      model: openai/llama3.2:3b
      api_base: http://localhost:8080/v1
      api_key: mr_live_...
```

**Open WebUI** — point the OpenAI-compatible backend at the relay:

```bash
export OPENAI_API_BASE_URL=http://localhost:8080/v1
export OPENAI_API_KEY=mr_live_...
```

Any tool that speaks OpenAI or Anthropic API formats works — change the base URL and give it the key as `Authorization: Bearer <key>` or `x-api-key: <key>`.

## Make it persistent

Once your worker is running, set it up as a system service so it starts automatically on boot:

- **Linux (systemd):** Use the template unit in [`extras/modelrelay-worker@.service`](extras/modelrelay-worker@.service) — supports multiple workers per machine (`modelrelay-worker@gpu0`, `@gpu1`, etc.). See [Systemd](#systemd-bare-metal--vm) below for full instructions.
- **macOS (launchd):** Create a Launch Daemon plist pointing at the binary and your `config.toml`. The worker starts on boot and restarts on crash.
- **Windows (Service):** Install with the NSSM-based script in [`extras/`](extras/) and set env vars with `[Environment]::SetEnvironmentVariable`. See [Windows Service](#windows-service) below for full instructions.

The setup wizard at `/setup` on the dashboard walks through this interactively with copy-paste commands.

## llamafile Integration

The `extras/modelrelay-llamafile` script is a self-contained CLI for downloading, running, and relaying [llamafile](https://mozilla-ai.github.io/llamafile/) models through ModelRelay. No dependencies beyond bash and curl.

```bash
# See what fits your hardware
./extras/modelrelay-llamafile recommend

# Browse models by category
./extras/modelrelay-llamafile list --tag reasoning

# Save your relay config once
./extras/modelrelay-llamafile config set proxy-url https://relay.example.com
./extras/modelrelay-llamafile config set api-key mr_live_...

# Now just serve — no flags needed
./extras/modelrelay-llamafile serve qwen3.5-4b

# Verify it works end-to-end
./extras/modelrelay-llamafile test qwen3.5-4b

# Manage running models
./extras/modelrelay-llamafile status
./extras/modelrelay-llamafile logs qwen3.5-4b -f
./extras/modelrelay-llamafile stop all

# Import your own llamafiles
./extras/modelrelay-llamafile import ./my-model.llamafile --slug my-model

# Refresh catalog when Mozilla publishes new models
./extras/modelrelay-llamafile update-catalog
```

Run `./extras/modelrelay-llamafile help` for full usage, or `./extras/modelrelay-llamafile doctor` to check system readiness.

## Features

- **Cross-platform** — pre-built binaries for Linux, macOS, and Windows (x86_64 + arm64)
- **OpenAI + Anthropic compatible** — `POST /v1/chat/completions`, `POST /v1/responses`, `POST /v1/messages`, `GET /v1/models`
- **No inbound ports on GPU boxes** — workers connect out to the proxy over WebSocket
- **Request queueing** — configurable depth and timeout when all workers are busy
- **Streaming pass-through** — SSE chunks forwarded with preserved ordering and termination
- **End-to-end cancellation** — client disconnect propagates through the proxy to the worker to the backend
- **Pre-stream requeue & failover** — if a worker disconnects before streaming begins, the request is requeued (up to 3 attempts), and a pre-stream `backend_error` fails over once to a healthy peer; mid-stream failures emit an SSE `error` event instead of splicing two completions
- **Heartbeat and load tracking** — stale workers are cleaned up; workers report current load
- **Graceful drain** — workers can shut down while replacement workers pick up queued work
- **Model catalog refresh** — workers can update their model list without reconnecting
- **Auth cooldown recovery** — workers recover gracefully from authentication failures
- **Accounts** — every API key, worker, model and setting belongs to one account, and no account sees another's
- **Virtual models** — register a model ID with nothing behind it; the first request rents a GPU (RunPod, Vast.ai, Lium, SaladCloud, Clore.ai), boots vLLM, SGLang, llama.cpp, NInfer, Basalt, TensorRT-LLM or your Dockerfile there, attaches a worker, and gives the machine back when idle. See [Virtual models](docs/virtual-models.md)

## Configuration

### modelrelay-server

| Flag | Env var | Default | Description |
|------|---------|---------|-------------|
| `--listen` | `LISTEN_ADDR` | `127.0.0.1:8080` | Address to listen on |
| `--provider` | `PROVIDER_NAME` | `local` | Provider name used for worker routing and request dispatch |
| `--max-queue-len` | `MAX_QUEUE_LEN` | `100` | Maximum number of queued requests (0 = unlimited) |
| `--queue-timeout` | `QUEUE_TIMEOUT_SECS` | `30` | Seconds before a queued request times out (0 = no timeout) |
| `--request-timeout` | `REQUEST_TIMEOUT_SECS` | `300` | Seconds before an in-flight HTTP request, or a gap between streaming chunks, times out (0 = no timeout) |
| `--max-body-mb` | `MAX_BODY_MB` | `64` | Maximum HTTP request body size in MiB |
| `--max-ws-message-mb` | `MAX_WS_MESSAGE_MB` | `2 * MAX_BODY_MB + 1` | Maximum WebSocket frame/message size in MiB for worker traffic |
| `--log-level` | `LOG_LEVEL` | `info` | Log level filter (e.g. `info`, `debug`, or `modelrelay_server=debug`). Overridden by `RUST_LOG` if set. |
| `--internal-secret` | `MODELRELAY_INTERNAL_SECRET` | *(none)* | The secret shared with the dashboard. Set the same value on both. Without it `/admin/*` answers nothing and no API key can be made. See [The internal secret](#the-internal-secret). |
| `--database-url` | `DATABASE_URL` | *(none)* | PostgreSQL URL where API keys, routing settings and virtual model state are kept. Without it keys live in memory and are lost at restart, which is only good for trying the relay out. |
| `--routing-config` | `ROUTING_CONFIG_PATH` | *(none)* | JSON file for routing settings when `DATABASE_URL` is not set. |
| `--cors-allowed-origins` | `CORS_ALLOWED_ORIGINS` | *(any origin)* | Comma-separated origins that may call `/v1/*` and `/health` from a browser, `*` for any, or `none` for no other origin. `/admin/*` never allows another origin. |
| `--trust-proxy-headers` | `TRUST_PROXY_HEADERS` | `false` | Trust `X-Forwarded-For` / `Forwarded` when rate-limiting failed worker sign-ins. Only enable behind a trusted reverse proxy. |
| `--public-url` | `MODELRELAY_PUBLIC_URL` | *(none)* | URL rented GPU machines use to reach this relay. [Virtual models](docs/virtual-models.md) rent nothing without it. |
| `--fleet-state` | `MODELRELAY_FLEET_STATE` | *(none)* | JSON file for virtual model state when `DATABASE_URL` is not set. With neither, nothing is rented. |
| `--secrets-key` | `MODELRELAY_SECRETS_KEY` | *(none)* | Passphrase that encrypts stored GPU cloud keys at rest. |
| `--fleet-worker-url` | `MODELRELAY_FLEET_WORKER_URL` | *(none)* | URL rented machines download `modelrelay-worker` from, tried before the GitHub release. |
| `--fleet-worker-binary` | `MODELRELAY_FLEET_WORKER_BINARY` | *(none)* | Path of a Linux x86-64 `modelrelay-worker` this relay serves to its rented machines, tried before the GitHub release. |
| `--healthcheck` | | | Probe the local `/health` and exit 0 if healthy, 1 otherwise. For container health checks. |

### modelrelay-worker

| Flag | Env var | Default | Description |
|------|---------|---------|-------------|
| `--config` | | *(none)* | Path to a TOML configuration file |
| `--proxy-url` | `PROXY_URL` | `http://127.0.0.1:8080` | Base URL of the relay |
| `--api-key` | `MODELRELAY_API_KEY` | *(required)* | An API key of the account the worker serves. Its models are served to that account's keys and to nobody else. |
| `--backend-url` | `BACKEND_URL` | `http://127.0.0.1:8000` | Base URL of the local model backend |
| `--models` | `MODELS` | `default` | Comma-separated list of model names this worker supports. `*` advertises whatever the backend's `/v1/models` lists. |
| `--provider` | `PROVIDER_NAME` | `local` | Provider name to register with on the relay |
| `--worker-name` | `WORKER_NAME` | `worker` | Human-readable name for this worker instance |
| `--max-concurrency` | `MAX_CONCURRENCY` | `1` | Maximum number of concurrent requests this worker will handle |
| `--endpoint-prefixes` | `ENDPOINT_PREFIXES` | *(any)* | Comma-separated endpoint path prefixes this worker supports (e.g. `/v1/chat,/v1/messages`). Empty accepts any endpoint. |
| `--models-poll-interval` | `MODELS_POLL_INTERVAL_SECS` | `30` | Seconds between `/v1/models` polls of the backend when `models` contains `*` (0 = disabled) |
| `--max-body-mb` | `MAX_BODY_MB` | `64` | Maximum HTTP request body size in MiB this worker supports |
| `--max-ws-message-mb` | `MAX_WS_MESSAGE_MB` | `2 * MAX_BODY_MB + 1` | Maximum WebSocket frame/message size in MiB |
| `--log-level` | `LOG_LEVEL` | `info` | Log level filter (e.g. `info`, `debug`, or `modelrelay_worker=debug`). Overridden by `RUST_LOG` if set. |

The worker also reads these from a TOML file given with `--config`: `proxy_url`, `api_key`, `backend_url`, `models` (a list), `provider`, `worker_name`, `max_concurrency`, `endpoint_prefixes` (a list), `models_poll_interval_secs`, `max_body_mb`, `max_ws_message_mb` and `log_level`. Flags override environment variables, which override the file.

### Dashboard (modelrelay-cloud)

The dashboard is set with environment variables only.

| Env var | Default | Description |
|---------|---------|-------------|
| `DATABASE_URL` | *(none)* | PostgreSQL URL of the dashboard's own database, separate from the relay's. Accounts and sign-ins are kept there. |
| `MODELRELAY_RELAY_URL` | *(none)* | Where the dashboard reaches the relay, e.g. `http://relay:8080` |
| `MODELRELAY_INTERNAL_SECRET` | *(none)* | The secret shared with the relay. Set the same value on both. |
| `PUBLIC_RELAY_URL` | `https://api.modelrelay.io` | The relay address people and their machines use, shown on the dashboard's pages |
| `PUBLIC_SITE_URL` | `https://modelrelay.io` | The dashboard address people use. The sign-in cookie is marked `Secure` only when this is an `https://` address. Set it: a site left at the default takes itself for the hosted one, and shows the project's front page at `/` where yours leads to the dashboard. |
| `PORT` | `8000` | Port to listen on |
| `ADMIN_EMAILS` | *(none)* | Comma-separated emails. Accounts with these emails are made administrators at start. |
| `STRIPE_SECRET_KEY`, `STRIPE_WEBHOOK_SECRET`, `STRIPE_PRICE_ID` | *(none)* | Only for a site that sells subscriptions. Without `STRIPE_SECRET_KEY` nothing is charged, every account may use the relay, and `/` and `/pricing` lead to the dashboard. |

## Accounts, API Keys & the Dashboard

### Accounts

A relay has accounts. Everything on it belongs to exactly one account: API keys, connected workers, the models those workers serve, routing settings, virtual models, GPU cloud keys and spending limits. Nothing is shared across accounts, and no account sees another's.

People make an account and sign in on the dashboard. On a new install nobody has an account, and the first one made on the dashboard's `/signup` is the administrator. After that registration is closed. An administrator either opens it, so that anyone who reaches the site can sign up, or makes accounts for people (an email and a first password) on the dashboard's **Accounts** page. An administrator can also make another account an administrator and set an account's password.

Accounts differ only in being an administrator or not. An administrator's dashboard has the extra **Accounts** page; everything else is the same for every account. Every account can change its own password on the **Settings** page.

### API keys

Each account makes as many API keys as it wants on the dashboard's **API Keys** page and can revoke any of them. One kind of key does everything for its account:

- **Clients** send it as `Authorization: Bearer <key>` or `x-api-key: <key>`. Without a valid key the relay answers `401`. A request reaches only the workers and models of the key's account. The key is never passed on to a worker or its backend.
- **Workers** join with it (`--api-key`, `MODELRELAY_API_KEY`, or `api_key` in the config file) and serve the key's account.

Where the dashboard sells subscriptions, an account may hold keys while its subscription is active. With no payments configured, every account may.

### Relay endpoints

| Method | Path | Auth | Description |
|--------|------|------|-------------|
| GET | `/health` | None | Reports `status`, `version`, `workers_connected`, `queue_depth`, `uptime_secs` and `models_provider`. It names no worker and no model. |
| GET | `/v1/models` | API key | The models the account's workers serve |
| POST | `/v1/chat/completions`, `/v1/responses`, `/v1/messages` | API key | Inference, routed to the account's workers |
| GET, PUT | `/v1/routing` | API key | The account's routing settings |
| GET | `/v1/routing/stats` | API key | Routing counters for the account's own requests |
| * | `/v1/virtual-models`, `/v1/fleet/*` | API key | The account's virtual models, GPU cloud keys, spending limits, rented machines and spend — see [Virtual models](docs/virtual-models.md) |
| GET | `/v1/worker/connect` | API key | The WebSocket workers join on |
| * | `/admin/*` | Internal secret | The interface between the dashboard and the relay. Not for people or scripts. |

### The internal secret

The relay and the dashboard share one secret, `MODELRELAY_INTERNAL_SECRET`, set to the same value on both. It is a link between the two programs, not a login. Nobody types it into a page, it acts for no account, and no worker or request is accepted with it.

With it the dashboard calls the relay's `/admin/*` routes to make and revoke keys and to show each account its own workers, models and settings. Every call that acts for an account names it with `?account_id=`; one that names none is refused with `400` and `account_required`. Without the secret, or with a wrong one, `/admin/*` answers `403`.

To script what the dashboard does for an account, use that account's API key on `/v1/routing`, `/v1/virtual-models` and `/v1/fleet/*`.

### Dashboard & Setup Wizard

The dashboard is the only UI. Signed in, an account sees:

- **Overview** — what needs attention, what is running and what it costs right now
- **Models** — every model in one list, on your own machines or rented on demand, with its routing; make and edit virtual models
- **Machines** — your connected machines with their load, and the GPUs rented now and before
- **Spend** — what renting costs, by day, cloud and model, with the spending limits and the off switch
- **API Keys** — make and revoke keys
- **GPU Clouds** — the cloud keys virtual models rent with
- **Settings** — the account, its password and the theme
- **Accounts** (administrators only) — open or close registration, make accounts, make an account an administrator, set an account's password

Each has an address of its own (`/dashboard/models`, `/dashboard/spend` and so on), so a page can be reloaded, bookmarked or linked to.

**Connect a machine** at `/setup` walks through connecting a worker: installing `modelrelay-worker`, writing its config file with your key filled in, starting it on boot, and checking the connection. It can also hand the whole job to your coding agent. Use it whenever you add a machine.

## Production deployment

### Docker Compose

The included [`docker-compose.yml`](docker-compose.yml) runs Postgres, the relay and the dashboard, with health checks, restart policies, memory limits, and log rotation. One Postgres server holds two databases, the relay's and the dashboard's.

```bash
cp .env.example .env   # set POSTGRES_PASSWORD, MODELRELAY_INTERNAL_SECRET and the public addresses
docker compose up -d
```

Set `PUBLIC_RELAY_URL` and `PUBLIC_SITE_URL` to the addresses people and their machines use. Use `https://` addresses behind TLS.

A worker is included under the `worker` profile: put an API key in `.env` as `MODELRELAY_API_KEY`, set `WORKER_BACKEND_URL` and `WORKER_MODELS`, and run `docker compose --profile worker up -d`. Add more workers by duplicating the worker service block and adjusting `MODELS`, `BACKEND_URL`, and `WORKER_NAME`. Workers usually run on other machines, next to the GPUs; there, run only the worker with `PROXY_URL` set to the relay's address.

### Upgrading from 0.1.15 or earlier

Releases up to 0.1.15 ran the relay alone, with a worker secret, an admin token, and an admin page. All three are gone.

1. Start the Compose stack with the relay on its existing data, and make the first account on the dashboard. A relay that kept its data in a Postgres of its own goes on using it: set `RELAY_DATABASE_URL` in `.env` to the URL its `DATABASE_URL` named. A relay started from the old `docker-compose.yml` kept everything in memory and has nothing to bring. The first account takes over what the relay kept before it had accounts: the API keys made on the old admin page, routing settings, virtual models, GPU cloud keys and limits. Those keys keep working. They show on the **API Keys** tab without their secret and can be revoked there.

   Keys from 0.1.14 and earlier, which 0.1.15 kept each in an account of its own, are all in the first account afterwards and reach one another's workers: revoke the ones that should not. An account you named yourself on 0.1.15 is not taken over; its keys keep working and show on no dashboard. To hand it to a dashboard account, copy that account's ID from the **Accounts** tab and ask the relay:

   ```bash
   curl -X POST "$RELAY/admin/accounts/transfer" \
     -H "Authorization: Bearer $MODELRELAY_INTERNAL_SECRET" \
     -H 'Content-Type: application/json' \
     -d '{"from_account_id": "the-name", "to_account_id": "the-id"}'
   ```
2. Give every worker an API key in place of the worker secret. A worker from 0.1.15 or earlier can stay installed as it is if the key is put where the worker secret was: the worker still reads `--worker-secret`, `WORKER_SECRET` and `worker_secret` as the API key, and the relay still reads the key from the old `x-worker-secret` header and `worker_secret` query parameter.
3. Give a key to every client that sent none. Requests without a key now get `401`.

The relay no longer reads `WORKER_SECRET`, `MODELRELAY_REQUIRE_API_KEYS`, `MODELRELAY_BOOTSTRAP_API_KEY` or `MODELRELAY_BOOTSTRAP_API_KEY_ACCOUNT`, and logs a warning at start for each one still set. `MODELRELAY_ADMIN_TOKEN` is read as the internal secret when `MODELRELAY_INTERNAL_SECRET` is not set, and the dashboard reads `MODELRELAY_ADMIN_URL` as `MODELRELAY_RELAY_URL` the same way.

### Systemd (bare metal / VM)

Service files for the relay and for workers live in [`extras/`](extras/). The relay still needs Postgres and the dashboard beside it; run the dashboard from its Docker image or build `modelrelay-cloud`.

```bash
# Install binaries (from a release archive or cargo build --release)
sudo install -m 755 modelrelay-server modelrelay-worker /usr/local/bin/

# Create a service user
sudo useradd --system --no-create-home modelrelay
sudo mkdir -p /var/lib/modelrelay /etc/modelrelay

# Relay
sudo cp extras/modelrelay-server.service /etc/systemd/system/
sudo cp extras/proxy.env.example /etc/modelrelay/proxy.env
sudo vim /etc/modelrelay/proxy.env   # set DATABASE_URL and MODELRELAY_INTERNAL_SECRET
sudo systemctl enable --now modelrelay-server

# Workers — the template unit lets you run multiple instances:
sudo cp extras/modelrelay-worker@.service /etc/systemd/system/
sudo cp extras/worker.env.example /etc/modelrelay/worker-gpu0.env
sudo vim /etc/modelrelay/worker-gpu0.env   # set PROXY_URL, MODELRELAY_API_KEY, BACKEND_URL, MODELS
sudo systemctl enable --now modelrelay-worker@gpu0
```

See [`extras/`](extras/) for the full service files and annotated env examples.

### Windows Service

ModelRelay ships Windows binaries. They are console programs, so a service wrapper such as [NSSM](https://nssm.cc) runs them as Windows Services. Two install scripts do this: [`extras/install-windows-service.ps1`](extras/install-windows-service.ps1) for the relay and [`extras/install-windows-service-worker.ps1`](extras/install-windows-service-worker.ps1) for a worker. Run them as Administrator, then set the environment variables the service reads and start it:

```powershell
# Relay
[Environment]::SetEnvironmentVariable("LISTEN_ADDR", "0.0.0.0:8080", "Machine")
[Environment]::SetEnvironmentVariable("DATABASE_URL", "postgres://modelrelay:<password>@localhost:5432/modelrelay_relay", "Machine")
[Environment]::SetEnvironmentVariable("MODELRELAY_INTERNAL_SECRET", "<the secret the dashboard has>", "Machine")
Start-Service ModelRelayServer

# Worker
[Environment]::SetEnvironmentVariable("PROXY_URL", "http://your-relay:8080", "Machine")
[Environment]::SetEnvironmentVariable("MODELRELAY_API_KEY", "mr_live_...", "Machine")
[Environment]::SetEnvironmentVariable("BACKEND_URL", "http://localhost:8000", "Machine")
Start-Service ModelRelayWorker
```

The service runs as `LocalSystem` by default; to use a dedicated account, set the service log-on via `services.msc`.

### TLS

The relay, the dashboard and workers communicate over plain HTTP/WebSocket by default. For production, terminate TLS at a reverse proxy like nginx, in front of both the relay and the dashboard. An annotated configuration for the relay is provided at [`examples/tls-nginx.conf`](examples/tls-nginx.conf) — it handles HTTPS for client requests and `wss://` WebSocket upgrades for workers, with streaming-friendly settings (buffering disabled, long timeouts). See [TLS Setup](docs/tls.md).

### Load Testing

A ready-made load test script lives at [`extras/load-test.sh`](extras/load-test.sh). It uses `hey` if installed, falls back to `wrk`, and finally to parallel `curl` loops. It sends requests with the API key in `MODELRELAY_API_KEY`:

```bash
MODELRELAY_API_KEY=mr_live_... ./extras/load-test.sh -n 200 -c 20 -m llama3-8b
```

### Shell Completions

Both `modelrelay-server` and `modelrelay-worker` can generate shell completion scripts via the hidden `--completions` flag:

```bash
# Bash
modelrelay-server --completions bash > ~/.local/share/bash-completion/completions/modelrelay-server
modelrelay-worker --completions bash > ~/.local/share/bash-completion/completions/modelrelay-worker

# Zsh (add the target directory to $fpath)
modelrelay-server --completions zsh > ~/.zfunc/_modelrelay-server
modelrelay-worker --completions zsh > ~/.zfunc/_modelrelay-worker

# Fish
modelrelay-server --completions fish > ~/.config/fish/completions/modelrelay-server.fish
modelrelay-worker --completions fish > ~/.config/fish/completions/modelrelay-worker.fish
```

Supported shells: `bash`, `zsh`, `fish`, `powershell`, `elvish`.

## Documents

> **Full documentation:** [ericflo.github.io/modelrelay](https://ericflo.github.io/modelrelay/)

- [Behavior contract](docs/behavior-contract.md) — the full specification of proxy, queue, streaming, and cancellation semantics
- [Verification](docs/verification.md) — formal TLA+ protocol model (`spec/ModelRelay.tla`), negative controls, bounds, and test suites
- [Architecture sketch](docs/architecture.md) — how the pieces fit together internally
- [Protocol walkthrough](docs/protocol-walkthrough.md) — ASCII wire traces for every message flow
- [Operational runbook](docs/runbook.md) — health checks, draining, scaling, troubleshooting
- [Virtual models](docs/virtual-models.md) — models that rent their own GPU when a request arrives

## Validation

The behavior matrix is exercised at four layers: a formal TLA+ protocol model with 14 refuted negative controls in [`spec/ModelRelay.tla`](spec/ModelRelay.tla) (see [Verification](docs/verification.md)), black-box contract harnesses in `modelrelay-contract-tests`, live HTTP integration tests in `modelrelay-server`, and end-to-end live backend tests in `modelrelay-worker`.

```bash
./scripts/check-model.sh
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
```

## Contributing

Bug reports, feature requests, and PRs are welcome. See
[CONTRIBUTING.md](CONTRIBUTING.md) for code style, test expectations,
branch naming, and CI secrets.

To report a security vulnerability, follow the process in
[SECURITY.md](SECURITY.md).

## License

MIT
