# Agentic Workload Manager (`pi-durable` + PostgreSQL)

ModelRelay ships with an optional **Agentic Workload Manager** that lets you swap out the built-in deterministic GPU autoscaler for an LLM-in-the-loop orchestrator powered by [`@earendil-works/pi-durable`](https://www.npmjs.com/package/@earendil-works/pi-durable), a native **PostgreSQL `Storage` driver**, and your **own ModelRelay-hosted model** (virtual, self-hosted real, or unified pool / grouped).

Instead of relying purely on fixed idle timers and rigid scaling rules — which can leave scaling bubbles when traffic surges or let expensive GPUs linger after a wave ends — the agent observes rich rolling distributions, cloud prices/availability, and machine rental history, then exercises judgment using imperative fleet tools.

## Architecture

```text
                       ┌──────────────────────────────────────┐
                       │         modelrelay-server            │
  Client requests ───► │  • Rolling 2.5m / 15m / 60m stats    │
                       │    (min/avg/max/stdev/p50/p95)       │
                       │  • Hard guardrails (caps, kill sw.)  │
                       │  • Imperative fleet APIs             │
                       │  • SSE demand and fleet events       │
                       └───────▲──────────────────────┬───────┘
                               │                      │
       Tools + inference       │                      │ SSE wake stream
       (X-ModelRelay-          │                      │ (unfitted requests, triggers,
        Internal-Agent: 1)     │                      │  compaction, settings changes)
                               │                      ▼
                       ┌───────┴──────────────────────────────┐
                       │  modelrelay-agent (stateless pod)    │
                       │  • Multi-account `serve` mode OR     │
                       │    single-account `run` mode         │
                       │  • Burst coalescing (400 ms)         │
                       │  • One active turn per account       │
                       │  • Market offer cache                │
                       │  • K8s /healthz & /readyz (:4190)    │
                       └──────────────────┬───────────────────┘
                                          │ PostgresStorage
                                          ▼
                       ┌──────────────────────────────────────┐
                       │       PostgreSQL (shared DB)         │
                       │  • 8 namespace-partitioned tables    │
                       │    (`mr_agent_durable_*`)            │
                       │  • Everlasting append-only sessions  │
                       │    (compacted, never reset)          │
                       │  • Durable operational memory notes  │
                       └──────────────────────────────────────┘
```

### Core design properties

1. **Everlasting append-only sessions in PostgreSQL**: `modelrelay-agent` implements a native PostgreSQL `Storage` driver (`PostgresStorage` in `packages/modelrelay-agent/src/postgres-storage.ts`), verified against the official `@earendil-works/pi-durable/testing` conformance suite (33/33 checks). Each account gets an isolated namespace (`namespace = account_id`) across 8 idempotently initialized tables prefixed `mr_agent_durable_*` in ModelRelay's existing PostgreSQL database. History is strictly append-only except automatic or manual compaction — sessions are never reset, survive crashes and restarts cleanly, pods run completely stateless with `readOnlyRootFilesystem: true`, and every session maintains a stable provider `sessionId` for high KV-cache prefix reuse on ModelRelay's `PrefixAware` router.
2. **Every turn gets a fresh briefing** with the following information.
   - Exact current UTC time, day of week, unix epoch, and relay uptime
   - Trigger details including affected models, fleet decisions, operator requests and any request IDs, queue depths and remaining timeouts
   - Fleet guardrails, current hourly burn, daily/7d/30d spend, and cloud credential balances
   - System-wide and per-model **queue depth**, with **queue wait times** reported separately for each model ID across `2.5m (150s)`, `15m (900s)`, and `60m (3600s)` windows, plus arrival RPM and completion/timeout/error counts
   - Connected self-hosted & fleet-managed workers (slots, EWMA TTFT, warm prefixes, errors)
   - Virtual models, real models, unified pools, and live rented GPU instances (state, phase, boot time, hourly rate, accrued cost)
   - Recently refreshed **cloud costs & availability** per hardware constraint profile (with quote freshness age and exact `offer_id`s)
   - Recent **history of machine rental and expiry** (terminated/failed instances, boot times, active serving times, costs, end reasons), active host cooldowns, cloud strikes, and recent fleet events
   - Smart routing and verified prompt-cache hit telemetry
3. **Event-driven decisions**. A request that cannot fit, a fleet condition that needs a decision, or a manual trigger wakes the agent. Starting the process, enabling agentic mode and editing settings do not start an inference on their own.
4. **Live dynamic toggling from the dashboard**: Accounts can toggle between **Deterministic (built-in)** and **Agentic (pi-durable)**, change their chosen brain model, adjust the on-demand cooldown, or edit operator instructions live on `/dashboard/orchestrator` without restarting any pods or losing session history. Switching back to deterministic immediately hibernates the account's active orchestrator loop while preserving its PostgreSQL session intact for whenever Agentic mode is turned back on.
5. **Self-hosted brain (virtual, real, or grouped)**: Pick any model in your account — a self-hosted local worker model, a cloud-backed virtual model, or a `UnifiedPool` grouped model combining both. Every request the agent sends carries `X-ModelRelay-Internal-Agent: 1` so the agent's own inference never triggers recursive demand events.
   - **Self-bootstrap safeguard**: When `auto_bootstrap_agent_model` is enabled (the default) and the agent's own selected model is a cold virtual model with zero running instances, the relay automatically launches one instance so the agent can wake up without deadlocking.

## When the agent runs

The agent listens on `GET /v1/workload/events` or the hosted
`GET /admin/workload/events?scope=all` stream. A `demand` event signals
`cold_virtual_model`, `slots_full`, `no_compatible_workers`, `queue_full` or
`context_too_large`. With [early scaling](virtual-models.md#start-the-next-machine-early)
and zero sustain time, a dispatch reaching the threshold also signals
`scale_up_threshold` before requests have to queue.

The relay uses its existing fleet observations to send a `fleet` event
when a decision becomes possible. The same condition staying true across
observations produces no further events.

| Event kind | Reason to reconsider capacity |
| --- | --- |
| `minimum_shortfall` | The gap between capacity and the higher of the configured and leased minimums opens or grows. |
| `sustained_demand` | Demand qualifies for an additional replica after the sustain period. |
| `stalled_start` | A pending boot qualifies for a hedge while a client or lease still needs capacity. |
| `retry_ready` | A failed start's backoff ends with a client still waiting for capacity. |
| `queued_demand` | A client is still waiting after failover, activation or stream recovery. |
| `surplus_ready` | Another excess replica completes its idle timer. |
| `model_idle` | The last unpinned replica reaches the model-wide idle deadline. |

The agent batches a burst for 400 ms. Each model has a request cooldown
(default 15 seconds, zero disables it). A queue that at least doubles to
two or more requests bypasses the cooldown. Fleet transitions bypass it
too. If a turn is busy, accepted events share a follow-up with the latest
example per model and reason. Before inference the manager rechecks fleet conditions against the fresh
snapshot. Resolved conditions drop out of the batch. **Run check now** requests a manual decision.
Manual compaction is a separate command.

On connection, including after a disconnect or stream overflow, the relay
reports still-waiting clients and active fleet conditions. This can revisit
an unresolved condition. It never replays manual commands. The daemon keeps
sending liveness heartbeats while idle. They use cached status and add
nothing to the conversation.

Upgrade the relay first, then the agent, so both understand fleet events.
Old saved `poll_interval_secs` values are ignored. Remove `--poll-secs`,
`--no-initial-poll` and `MODELRELAY_AGENT_POLL_SECS` from launch scripts.
Historical polling turns remain visible.

## Sustained scale-up

Set `scaling.scale_up_sustain_secs` on a virtual model to require a full
observation period before adding each replica. The default is zero.
The relay wakes the agent once when demand qualifies, even if no new
requests arrive. A brief spike cannot authorize extra capacity. The relay
checks the agent's launch and reallocation requests against the same
observation, including reservations made since the last fleet tick.
Manual API calls can opt into that check with `"autoscale": true`.
Cold starts, minimums and recovery of stalled starts remain separate.

Section 5 shows the last 150 seconds of p95 queue waits by served ID.
Use the model, its aliases and its adapters to assess queue pressure.
They share in-flight slots. Each has its own queue wait distribution.
A missing latency sample means the wait is unknown.

## Scale-down after a burst

On each fleet observation the relay compares ready capacity with the target
for current demand, including the configured and leased minimums. Each extra
replica gets its own `idle_timeout_secs` timer. Traffic on the remaining
capacity can continue. A queue clears the timers, and a rebound in demand
clears the timers for the replicas it needs. Timers restart on relay restart.

While there is spare capacity, the model's `status.scale_down` in
`GET /v1/virtual-models` and `GET /v1/workload/snapshot` reports the ready
target (`keep_ready`), how many replicas have completed their timers
(`eligible`), and the next expiry in Unix seconds (`next_at`, when pending).
Section 5 of the briefing recommends how many replicas the agent can release.
The agent checks current demand and operator policy and can drain busy workers
gracefully. Renewing a lease at the same minimum stays quiet. A lease
expiry can expose a spare or release the last replica from its minimum.

For the last ready replica with no minimum, the relay signals once after
twice `idle_timeout_secs`, bounded to 15–30 minutes. A zero timeout uses
the one-hour dormant threshold. New client activity restarts this clock,
including requests that start and finish between observations. The agent's
own inference does not restart it. Section 7 of the briefing explains
the idle policy.

## Safety guardrails (always enforced in Rust)

Switching an account to `orchestrator_mode: "agentic"` replaces only the deterministic scaling, hedging, and idle-drain rules. The Rust relay (`modelrelay-fleet`) continues to enforce unconditionally:

- Account master switch (`enabled: false` refuses all launches and drains live rentals)
- `max_instances`, `max_hourly_usd`, `max_instance_hourly_usd`, and `daily_budget_usd` caps
- Cloud reconciliation, stray instance cleanup, and `Ready` / `Draining` / `Terminating` lifecycle transitions
- Beat-the-race cleanup for explicit hedges (`hedge_for`) and replacements (`replaces`)
- Replay safety: mutating tools (`spin_up_instance`, `drain_instance`, `terminate_instance`, `update_virtual_model`, `update_routing_config`) are marked `replay: "unsafe"` in `pi-durable` so a crash mid-call will never double-rent a GPU.

## Agent tools

### Inspection & research (`replay: "safe"`)
- `inspect_system_snapshot` — Fetch a fresh live `WorkloadSnapshot`
- `inspect_instance` — Inspect one rented instance including bootstrap `log_tail`
- `list_instance_history` — Query live and historical machine rentals & expiries
- `list_fleet_events` — Read recent fleet audit events
- `search_cloud_offers` — Live-query fresh cloud GPU prices and availability (bypasses cache)
- `get_virtual_model` — Read full spec, constraints, scaling policy, and status for a virtual model
- `get_routing_state` — Inspect smart routing config, unified pools, worker TTFT, and KV cache metrics

### Orchestration actions (`replay: "unsafe"`)
- `spin_up_instance` — Rent a GPU for a virtual model with optional `cloud`, `gpu_models`, `max_hourly_usd`, `offer_id`, `hedge_for`, `replaces`, and audit `reason`. Launch filters can narrow the saved GPU list and price cap. Supplying an offer ID selects only that offer. If it disappears or the cloud refuses it, refresh quotes and choose an eligible offer. Omit the ID to let the fleet retry other offers within the model's constraints.
- `drain_instance` — Gracefully stop routing new work to an instance, finish in-flight requests, and terminate once idle
- `terminate_instance` — Immediately terminate an instance (ideal for stuck boots, beaten hedges, or idle machines with 0 in-flight requests)
- `update_virtual_model` — Adjust virtual model constraints, scaling parameters, or `enabled` state
- `update_routing_config` — Update default or per-model routing strategy, spillover mode, or worker priority
- `clear_model_hold` — Clear failure backoffs or configuration holds on a virtual model

### Durable memory (`replay: "safe"`)
- `save_orchestrator_note` — Persist concise operational insights (traffic wave schedules, cloud boot durations, flaky hosts, operator preferences) in a `pi-durable` PostgreSQL conversation document that is rendered into the system prompt on every turn and survives compaction forever.

## Quick start

### 1. Configure via the Dashboard

Open **Orchestrator** (`/dashboard/orchestrator`):
1. Switch **Workload manager** from **Deterministic (built-in)** to **Agentic (pi-durable)**.
2. Choose your **ModelRelay-hosted model** (virtual, real, or grouped) from the dropdown or enter its exact ID.
3. Optionally tune the on-demand cooldown (default `15s`), thinking level, auto-bootstrap safeguard, and operator instructions.
4. Click **Save orchestrator settings**.

When running on a deployment with the hosted multi-account `modelrelay-agent` service (e.g., Kubernetes / `epsilon` or `docker compose --profile agent`), no per-account daemon setup or API keys are needed — the dashboard automatically detects `hosted_agent_online: true` and activates your account's PostgreSQL session immediately on save.

Or configure directly via the API:

```bash
curl -X PUT "$RELAY/v1/fleet/settings" \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "enabled": true,
    "max_instances": 8,
    "max_hourly_usd": 10.0,
    "max_instance_hourly_usd": 4.0,
    "orchestrator_mode": "agentic",
    "agentic": {
      "model_id": "my-orchestrator-model",
      "thinking_level": "low",
      "on_demand_cooldown_secs": 15,
      "auto_bootstrap_agent_model": true,
      "instructions": "Prefer RunPod over Vast when prices are within 20%."
    }
  }'
```

### 2. Run `modelrelay-agent`

#### Option A: Multi-account hosted mode (`serve` — Kubernetes / `epsilon` / Docker Compose)

Runs one stateless daemon alongside `modelrelay-server`, sharing `DATABASE_URL` and `MODELRELAY_INTERNAL_SECRET`. Automatically serves every account whose `orchestrator_mode` is `agentic`, multiplexes `/admin/workload/events?scope=all`, routes internal inference through `/admin/inference/{account_id}/v1/*`, and serves Kubernetes probes on `:4190` (`/healthz`, `/readyz`, `/status`).

With Docker Compose:

```bash
docker compose --profile agent up -d
```

Or standalone:

```bash
cd packages/modelrelay-agent
npm install && npm run build

MODELRELAY_URL="http://127.0.0.1:8080" \
MODELRELAY_INTERNAL_SECRET="$MODELRELAY_INTERNAL_SECRET" \
DATABASE_URL="postgres://modelrelay:password@127.0.0.1:5432/modelrelay_relay" \
node dist/cli.js serve
```

#### Option B: Single-account standalone mode (`run`)

Connect a single account over the public `/v1/*` API using an account API key and any PostgreSQL database:

```bash
cd packages/modelrelay-agent
npm install && npm run build

MODELRELAY_URL="https://relay.example.com" \
MODELRELAY_API_KEY="$MODELRELAY_API_KEY" \
DATABASE_URL="postgres://modelrelay:password@127.0.0.1:5432/modelrelay_agent" \
node dist/cli.js run
```

Useful CLI subcommands:

```bash
node dist/cli.js status                                    # Live agent status from relay
node dist/cli.js trigger --reason "Pre-warm for demo"      # Request an immediate turn
node dist/cli.js compact                                   # Compact everlasting session
node dist/cli.js transcript --database-url "$DATABASE_URL" --account-id default --limit 30
```

## HTTP & SSE endpoints

Per-account endpoints are mounted under `/v1/*` (authenticated by account API key) and `/admin/*?account_id=...` (authenticated by `Authorization: Bearer $MODELRELAY_INTERNAL_SECRET` for the dashboard proxy and hosted agent):

| Endpoint | Purpose |
|---|---|
| `GET /v1/workload/snapshot` | Full point-in-time `WorkloadSnapshot` (rolling stats, workers, instances, spend, history, routing) |
| `GET /v1/workload/events` | Real-time SSE stream (`demand`, `fleet`, `manual_trigger`, `compact_requested`, `settings_changed`) |
| `GET /v1/workload/agent/status` | Active orchestrator mode, `hosted_agent_online`, connection state, session metrics, notes, and recent turns |
| `POST /v1/workload/agent/report` | Heartbeat & turn summary posted by `modelrelay-agent` |
| `POST /v1/workload/agent/trigger` | Emit a `manual_trigger` SSE event to wake the agent immediately |
| `POST /v1/workload/agent/compact` | Emit a `compact_requested` SSE event to compact the everlasting session |
| `POST /v1/fleet/instances` | Imperatively spin up an instance for a virtual model (with optional cloud/GPU/offer pinning) |
| `GET /v1/fleet/instances/{id}` | Inspect one instance including boot `log_tail` |
| `POST /v1/fleet/instances/{id}/drain` | Gracefully drain an instance until idle, then terminate |
| `DELETE /v1/fleet/instances/{id}?reason=...` | Immediately terminate an instance with an audit reason |
| `POST /v1/fleet/models/clear-hold` | Clear failure backoff / configuration hold on a virtual model |

Additional admin-only endpoints used by the hosted multi-account `serve` daemon (all require `Authorization: Bearer $MODELRELAY_INTERNAL_SECRET`):

| Endpoint | Purpose |
|---|---|
| `GET /admin/workload/accounts` | List every account currently configured with `orchestrator_mode: "agentic"` |
| `POST /admin/workload/agent/daemon-heartbeat` | Report liveness of the cluster-hosted `modelrelay-agent` service (`hosted_agent_online`) |
| `GET /admin/workload/events?scope=all` | Multiplexed SSE wake stream across all accounts |
| `GET /admin/inference/{account_id}/v1/models` | List account-scoped models (virtual, real, grouped) for model synchronization |
| `ANY /admin/inference/{account_id}/v1/*` | Account-scoped inference proxy (unconditionally enforces `X-ModelRelay-Internal-Agent: 1`) |
