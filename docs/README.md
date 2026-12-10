# ModelRelay

**Stop configuring clients for every GPU box. Workers connect out; requests route in.**

You have GPU boxes running `llama-server` (or Ollama, or vLLM, or anything OpenAI-compatible). Today you either expose each one directly — port forwarding, DNS, firewall rules — or you stick a load balancer in front that doesn't understand LLM streaming or cancellation.

ModelRelay flips the model: a central proxy receives standard inference requests while worker daemons on your GPU boxes connect *out* to it over WebSocket. The proxy handles queueing, routing, streaming pass-through, and cancellation propagation. Clients see one stable endpoint and never need to know about your hardware.

```
  Clients (Pi Coding Agent, curl, ...)
         |
         |  POST /v1/chat/completions
         |  POST /v1/responses
         |  POST /v1/messages
         v
  +----------------------+
  |   modelrelay-server  |<--- workers connect out (WebSocket)
  |   (one stable        |     no inbound ports needed on GPU boxes
  |    endpoint)         |
  +----------------------+
         |  routes request to best available worker
         v
  +--------+  +--------+  +--------+
  |worker-1|  |worker-2|  |worker-3|
  | llama  |  | ollama |  | vllm   |  <- your GPU boxes,
  | server |  |        |  |        |    anywhere on any network
  +--------+  +--------+  +--------+
```

## Hosted Version

Don't want to run the infrastructure yourself? A fully-managed hosted version is available at [modelrelay.io](https://modelrelay.io) — no server setup, no infrastructure to manage. Just get an API key, point your workers at it, and start routing requests. Same open protocol, zero ops burden.

## Who is this for?

- **Home GPU users** running local models who want a single API endpoint across multiple machines
- **Teams with on-prem hardware** that need to pool GPU capacity without a service mesh
- **Researchers** juggling models across heterogeneous boxes who are tired of updating client configs

## Features

- **OpenAI + Anthropic compatible** — `POST /v1/chat/completions`, `POST /v1/responses`, `POST /v1/messages`, `GET /v1/models`
- **No inbound ports on GPU boxes** — workers connect out to the proxy over WebSocket
- **Request queueing** — configurable depth and timeout when all workers are busy
- **Streaming pass-through** — SSE chunks forwarded with preserved ordering and termination
- **End-to-end cancellation** — client disconnect propagates through the proxy to the worker to the backend
- **Pre-stream requeue & failover** — if a worker disconnects before streaming begins, the request is requeued (up to 3 attempts), and a pre-stream `backend_error` fails over once to a healthy peer; mid-stream failures emit an SSE `error` event instead of splicing two completions
- **Heartbeat and load tracking** — stale workers are cleaned up; workers report current load
- **Graceful drain** — workers can shut down while replacement workers pick up queued work
- **Accounts** — every API key, worker, model and setting belongs to one account, and no account sees another's
- **Cross-platform** — pre-built binaries for Linux, macOS, and Windows (x86_64 + arm64)

## Quick Start

ModelRelay is two programs and Postgres: the relay (`modelrelay-server`) and the dashboard (`modelrelay-cloud`), where people make an account and get API keys. Docker Compose starts all three:

```bash
# 1. Start the relay, the dashboard and Postgres
git clone https://github.com/ericflo/modelrelay.git
cd modelrelay
cp .env.example .env   # set POSTGRES_PASSWORD and MODELRELAY_INTERNAL_SECRET
docker compose up -d   # relay on :8080, dashboard on :8081

# 2. Open http://localhost:8081 and make the first account. It is the administrator.
# 3. Copy an API key from the dashboard's API Keys tab.

# 4. Run a worker with that key (on a GPU box with llama-server or similar)
docker run \
  --add-host host.docker.internal:host-gateway \
  -e PROXY_URL=http://<relay-host>:8080 \
  -e MODELRELAY_API_KEY=mr_live_... \
  -e BACKEND_URL=http://host.docker.internal:8000 \
  -e MODELS=llama3.2:3b \
  ghcr.io/ericflo/modelrelay/modelrelay-worker:latest

# 5. Send a request with the key
curl http://localhost:8080/v1/chat/completions \
  -H 'Authorization: Bearer mr_live_...' \
  -H 'Content-Type: application/json' \
  -d '{
    "model": "llama3.2:3b",
    "messages": [{"role": "user", "content": "Hello!"}]
  }'
```

Every worker and every request presents an API key, and reaches only what belongs to that key's account. For more installation options (pre-built binaries, running the programs by hand, building from source, systemd, Windows services), see the [GitHub README](https://github.com/ericflo/modelrelay).

## Documentation

- **[API Reference (`api.modelrelay.io`)](api-reference.md)** — Endpoints, auth headers, and `curl` examples
- **[Pi Coding Agent Setup](pi-setup.md)** — Register ModelRelay as a dynamic provider + `auth.json`
- **[Architecture](architecture.md)** — System design, component overview, and data flow
- **[Protocol Walkthrough](protocol-walkthrough.md)** — Wire-level protocol details with examples
- **[Behavior Contract](behavior-contract.md)** — The exact behavioral guarantees the system provides
- **[Verification](verification.md)** — Formal TLA+ protocol model, negative controls, bounds, and implementation tests
- **[Operational Runbook](runbook.md)** — Deployment, configuration, monitoring, and troubleshooting
- **[TLS Setup](tls.md)** — Terminating TLS with nginx and Caddy

## Source & Contributing

ModelRelay is MIT-licensed and developed at [github.com/ericflo/modelrelay](https://github.com/ericflo/modelrelay). Bug reports, feature requests, and PRs are welcome — see [CONTRIBUTING.md](https://github.com/ericflo/modelrelay/blob/main/CONTRIBUTING.md) for details.
