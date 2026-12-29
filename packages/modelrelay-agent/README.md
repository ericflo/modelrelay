# `@modelrelay/agent` — Optional Agentic Workload Manager (`pi-durable` + PostgreSQL)

An optional LLM-in-the-loop workload manager for [ModelRelay](../../README.md) powered by [`@earendil-works/pi-durable`](https://www.npmjs.com/package/@earendil-works/pi-durable), a native **PostgreSQL `Storage` driver** (`PostgresStorage`), and your own ModelRelay-hosted model (virtual, self-hosted real, or unified pool / grouped).

## How it works

- **Everlasting append-only PostgreSQL sessions**: Runs one persistent `pi-durable` conversation per account stored in PostgreSQL (`PostgresStorage`, conformance-tested against `@earendil-works/pi-durable/testing`). History is strictly append-only except automatic or manual compaction — never reset. Pods run completely stateless with `readOnlyRootFilesystem: true`.
- **Same comprehensive briefing every turn**: Every user message delivers current UTC time, rolling `min / avg / max / stdev / p50 / p95` queue depth & wait-time distributions (`2.5m`, `15m`, `60m`), throughput trends, live workers, live rented GPUs, recently refreshed cloud costs & availability, recent rental/expiry history, host cooldowns, cloud strikes, and routing telemetry.
- **Event-driven orchestration**. The relay streams unmet requests, scaling thresholds, capacity shortfalls, stalled starts, recovery and idle deadlines. Each account batches bursts and queues a follow-up if a turn is running. Operators can also trigger a decision explicitly. See [when the agent runs](../../docs/agentic-workload-manager.md#when-the-agent-runs).
- **Idle behavior**. Startup and settings changes do not schedule turns. Heartbeats report liveness without extending the conversation. On connection the relay supplies still-pending work over `GET /v1/workload/events` or the hosted `GET /admin/workload/events?scope=all` stream.
- **Tools**: Inspect live state/logs/history/events/offers, spin up instances on demand or pre-emptively (with optional cloud/GPU/offer pinning or hedging), gracefully drain or immediately terminate instances, adjust virtual model or smart-routing configs, clear holds, and persist durable operational memory notes across compactions.
- **Server-enforced safety**: Account spending caps (`max_instances`, `max_hourly_usd`, `max_instance_hourly_usd`, `daily_budget_usd`), kill switches, stray cleanup, and optional self-bootstrap of a cold virtual brain model remain hard-enforced inside the Rust relay server.

## Quick start

### Hosted multi-account mode (`serve`)

Shares ModelRelay's PostgreSQL database and `MODELRELAY_INTERNAL_SECRET`, serving every account that enables Agentic mode on `/dashboard/orchestrator`:

```bash
cd packages/modelrelay-agent
npm install && npm run build

MODELRELAY_URL=http://127.0.0.1:8080 \
MODELRELAY_INTERNAL_SECRET=... \
DATABASE_URL=postgres://modelrelay:password@127.0.0.1:5432/modelrelay_relay \
node dist/cli.js serve
```

Or with Docker Compose:

```bash
docker compose --profile agent up -d
```

### Single-account mode (`run`)

```bash
MODELRELAY_URL=https://relay.example.com \
MODELRELAY_API_KEY=mr_live_... \
DATABASE_URL=postgres://modelrelay:password@127.0.0.1:5432/modelrelay_agent \
node dist/cli.js run
```

See [docs/agentic-workload-manager.md](../../docs/agentic-workload-manager.md) for full documentation.
