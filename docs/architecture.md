# Architecture

This document describes the internal architecture of ModelRelay: how the components fit together, how data flows through the system, and why key design decisions were made. It is intended for contributors, operators, and anyone evaluating ModelRelay for their own infrastructure.

## Workspace Shape

- `crates/modelrelay-contract-tests`
  Black-box behavior tests and focused harnesses for registration, queueing, response streaming, cancellation, requeue, heartbeat, and graceful shutdown semantics.

- `crates/modelrelay-protocol`
  Shared Rust protocol types for the WebSocket bridge and for the interface between the relay and the dashboard: registration, dispatch, `ProviderRouting`, streaming chunks, cancellation, heartbeats, and operational control messages.

- `crates/modelrelay-server`
  Central HTTP proxy, the relay. Owns the client-facing OpenAI and Anthropic compatibility layers, API key auth for clients and workers, provider config, worker registry, queueing, smart prefix-aware routing (`routing.rs`, `prefix.rs`, `routing_store.rs`), cancellation, failover, and graceful drain.

- `crates/modelrelay-fleet`
  Virtual model orchestration. Holds the virtual models, GPU cloud keys and rentals, and runs one loop: observe the relay's queue and each cloud's listing, decide with a pure planner what should exist, then rent, drain or end. A rented machine boots a runtime (vLLM, SGLang, llama.cpp, NInfer, Basalt, TensorRT-LLM, or a replayed Dockerfile) and a `modelrelay-worker` that dials back with a per-instance token, so everything after boot is the ordinary worker path. The server reaches it through a small `Relay` trait and exposes it to API keys under `/v1/virtual-models` and `/v1/fleet/*`, and to the dashboard under the same paths on `/admin`. See [Virtual Models](virtual-models.md).

- `crates/modelrelay-worker`
  Remote worker process. Joins the server with an API key of the account it serves, advertises models and capacity, forwards requests to a local backend such as `llama-server`, streams chunks back, refreshes advertised models, reports live load in heartbeats, and honors cancellation plus graceful shutdown.

- `crates/modelrelay-cloud` / `crates/modelrelay-web` / `crates/modelrelay-desktop`
  The dashboard site (`modelrelay-cloud`), which runs beside every relay: accounts, sign-in, API keys, and each account's view of its own workers, routing and virtual models. Where subscriptions are sold it also handles billing. `modelrelay-web` is a library with the HTML the dashboard shares and has no program of its own. `modelrelay-desktop` is the Tauri v2 desktop tray wrapper around `modelrelay-worker`.

## Accounts and the Dashboard

A deployment is two programs and Postgres: the relay (`modelrelay-server`) and the dashboard (`modelrelay-cloud`). The hosted service and a relay you run yourself are the same in this.

Everything on a relay belongs to exactly one account: API keys, connected workers, the models those workers serve, routing settings, virtual models, GPU cloud keys and spending limits. A worker joins with an API key and serves that key's account. A request carries an API key and reaches only that account's workers and models. A request or worker without a valid key is refused. There is no shared scope and no account that belongs to the relay itself.

People make accounts, sign in, and make API keys on the dashboard. The first account made is the administrator, who decides who else gets one. The dashboard keeps accounts and sign-ins in its own Postgres database. The relay keeps API keys, routing settings and virtual model state in a separate one.

The two programs share one secret, `MODELRELAY_INTERNAL_SECRET`. With it the dashboard calls the relay's `/admin/*` routes to make and revoke keys and to show each account its own workers, models and settings, naming the account on every such call with `?account_id=`. The secret is a link between the two programs, not a login: it acts for no account, and no worker or request is accepted with it.

## Component Overview

```
                    ┌──────────────────────────────────────────────────────────┐
                    │                  modelrelay-server                       │
                    │                                                          │
  HTTP clients      │  ┌───────────┐    ┌──────────────┐    ┌───────────────┐  │  WebSocket
  ─────────────────►│  │ HTTP      │───►│ Queue        │───►│ Smart Router  │  │◄──────────
  /v1/chat/         │  │ Router &  │    │ Manager      │    │ & Dispatcher  │  │  workers
  completions,      │  │ Prefix    │    │ (per-provider│    │ (prefix-aware,│  │  connect in
  /v1/messages,     │  │ Hasher    │    │  FIFO +      │    │  priority,    │  │
  /v1/responses     │  │           │    │  lookahead)  │    │  load, RR)    │  │
                    │  └───────────┘    └──────────────┘    └───────┬───────┘  │
                    │        │                                      │          │
                    │        │          ┌──────────────┐            │          │
                    │        │          │ Worker       │◄───────────┘          │
                    │        │          │ Registry &   │                       │
                    │        │          │ Policy Store │                       │
                    │        │          │ (auth, models│                       │
                    │        │          │  load, drain)│                       │
                    │        │          └──────────────┘                       │
                    │        │                                                 │
                    │        ▼                                                 │
                    │  ┌───────────┐    ┌──────────────┐                       │
                    │  │ Cancel    │    │ WebSocket    │                       │
                    │  │ Guard     │    │ Hub          │                       │
                    │  │ (RAII     │    │ (per-worker  │                       │
                    │  │  drop)    │    │  message     │                       │
                    │  │           │    │  routing)    │                       │
                    │  └───────────┘    └──────────────┘                       │
                    └──────────────────────────────────────────────────────────┘
```

**HTTP Router & Prefix Hasher** (`http.rs`, `prefix.rs`) — axum-based handler for the client-facing OpenAI/Anthropic routes, the dashboard's internal `/admin/*` routes, and the worker WebSocket upgrade endpoint. Checks the request's API key first and takes the account from it. Parses the model name, streaming flag, `ProviderRouting` preferences, and canonical prompt prefix checkpoints / session affinity hints (`prefix.rs`) *before* acquiring the core lock, then submits to the core and bridges the response back as either a single body or an SSE stream.

**Queue Manager** (`lib.rs`) — per-provider FIFO queue with configurable max length and timeout. Requests land here when no compatible worker with capacity is immediately available. Whenever a worker finishes a request, registers, or disconnects, compatible queued requests are drained oldest-first; when `prefix_aware_queue` is enabled, the server inspects up to 8 compatible queued entries (`PREFIX_QUEUE_LOOKAHEAD`) to pull a prefix-warm match for the newly free worker, bounded by an anti-starvation cap (`QUEUE_ANTI_STARVATION_CAP`, 5 seconds or half the queue timeout) so older requests are never starved.

**Smart Router & Dispatcher** (`routing.rs`, `prefix.rs`, `routing_store.rs`) — selects the best eligible worker for a request after filtering by account ownership, provider/model compatibility (including unified model groups and `ProviderRouting`), capacity, drain state, and optional context-window headroom (`respect_context_window`). Supports four strategies:
- `PrefixAware` *(default)* — tracks warm prompt prefixes per `(account, model)` in a bounded LRU trie alongside explicit session (`x-session-affinity`, `session_id`, `x-session-id`, `prompt_cache_key`) and Responses-API (`previous_response_id`) affinity tables. Sticks sequential turns to warm idle workers, spills concurrent bursts according to `SpilloverMode` (`SpillOnBusy` default, `CostBalanced`, or `StrictSticky`), and spreads unrelated new sessions across least-recently-used workers.
- `PriorityFailover` — routes to ranked worker/provider priority tiers first and overflows to lower tiers when primary workers are busy or unavailable (optionally remaining sticky on a warm overflow worker).
- `LeastLoaded` — picks minimum normalized load (`selection_load / max_concurrent`), preferring loaded models and fastest EWMA TTFT on ties (falling back to round-robin).
- `RoundRobin` — deterministic round-robin across eligible healthy workers.

Each account's policies and exact model groups are saved on the dashboard or with an API key on `/v1/routing`, and persisted by `routing_store.rs` (backed by PostgreSQL, a JSON file, or in-memory state), and requests can override the strategy via `ProviderRouting.sort` when `allow_client_overrides` is enabled. Workers that return backend errors incur a 30-second soft penalty so healthy peers are preferred automatically.

**Worker Registry** (`lib.rs`) — tracks every connected worker's identity, provider, account, supported models and metadata (context window, loaded state), max concurrency, reported load, in-flight request set, and drain state. Updated by registration, heartbeat pongs, model refreshes, and disconnect events.

**WebSocket Hub** (`worker_socket.rs`) — manages the authenticated WebSocket connection for each worker. Routes server-to-worker messages (request dispatch, cancel signals, pings, graceful shutdown, model refresh) and worker-to-server messages (response chunks, completions, pongs, model updates, errors).

**Cancel Guard** (`http.rs`) — an RAII `HttpRequestCancellationGuard` that fires if the HTTP response future is dropped (client disconnect or timeout). On drop, it broadcasts a cancel signal through the core to the assigned worker.

## Worker Daemon Internals

```
  ┌─────────────────────────────────────────────────────────┐
  │                  modelrelay-worker                       │
  │                                                          │
  │  ┌──────────────┐          ┌─────────────────────────┐  │
  │  │ Connection   │          │ Request Tasks           │  │
  │  │ Manager      │          │                         │  │
  │  │              │  spawn   │  ┌───────┐ ┌───────┐    │  │
  │  │ • connect    │─────────►│  │ Req 1 │ │ Req 2 │... │  │
  │  │ • register   │          │  │       │ │       │    │  │
  │  │ • reconnect  │◄─────────│  │ POST  │ │ POST  │    │  │
  │  │   (exp.      │  events  │  │ to    │ │ to    │    │  │
  │  │   backoff)   │          │  │ local │ │ local │    │  │
  │  └──────┬───────┘          │  └───┬───┘ └───┬───┘    │  │
  │         │                  └──────┼─────────┼────────┘  │
  │         │                         │         │           │
  │         ▼                         ▼         ▼           │
  │  ┌──────────────┐          ┌─────────────────────┐      │
  │  │ Socket Loop  │          │ Local Backend       │      │
  │  │ (select!)    │          │ (llama-server,      │      │
  │  │              │          │  Ollama, vLLM, etc) │      │
  │  │ • read msgs  │          └─────────────────────┘      │
  │  │ • send msgs  │                                       │
  │  │ • heartbeat  │                                       │
  │  └──────────────┘                                       │
  └─────────────────────────────────────────────────────────┘
```

The worker daemon runs a single `select!` loop that multiplexes:

1. **Inbound WebSocket messages** — dispatched to `handle_server_message()` which routes each message type: spawns a task for `Request`, responds to `Ping`, applies `Cancel` to active tasks, triggers model refresh, or begins graceful drain.

2. **Outbound events from request tasks** — each spawned request task communicates back through an mpsc channel. `ResponseChunk` events are forwarded immediately over the WebSocket. `RequestFinished` and `RequestFailed` events trigger cleanup.

3. **Reconnection with exponential backoff** — on unexpected disconnect, the outer `run_with_reconnect()` loop retries with 1–30 second backoff plus up to 500ms jitter. Only a `GracefulShutdown` message causes a clean exit.

## Data Flow: Non-Streaming Request

```
  Client                    Server                     Worker              Backend
    │                         │                          │                    │
    │  POST /v1/chat/         │                          │                    │
    │  completions            │                          │                    │
    │────────────────────────►│                          │                    │
    │                         │  find_eligible_worker()  │                    │
    │                         │  assign_to_worker()      │                    │
    │                         │                          │                    │
    │                         │  WS: Request{id,body}    │                    │
    │                         │─────────────────────────►│                    │
    │                         │                          │  POST /v1/chat/    │
    │                         │                          │  completions       │
    │                         │                          │───────────────────►│
    │                         │                          │                    │
    │                         │                          │◄───────────────────│
    │                         │                          │  200 {response}    │
    │                         │  WS: ResponseComplete    │                    │
    │                         │  {id, 200, body}         │                    │
    │                         │◄─────────────────────────│                    │
    │                         │                          │                    │
    │  200 {response}         │  finish_request()        │                    │
    │◄────────────────────────│  dispatch_next_compat()  │                    │
    │                         │                          │                    │
```

## Data Flow: Streaming Request

```
  Client                    Server                     Worker              Backend
    │                         │                          │                    │
    │  POST /v1/chat/         │                          │                    │
    │  completions            │                          │                    │
    │  stream: true           │                          │                    │
    │────────────────────────►│                          │                    │
    │                         │  WS: Request{id,body,    │                    │
    │                         │    is_streaming: true}    │                    │
    │                         │─────────────────────────►│                    │
    │                         │                          │  POST to backend   │
    │                         │                          │───────────────────►│
    │                         │                          │                    │
    │  SSE: data: chunk1      │  WS: ResponseChunk       │◄── chunk 1 ───────│
    │◄────────────────────────│◄─────────────────────────│                    │
    │  SSE: data: chunk2      │  WS: ResponseChunk       │◄── chunk 2 ───────│
    │◄────────────────────────│◄─────────────────────────│                    │
    │  SSE: data: chunk3      │  WS: ResponseChunk       │◄── chunk 3 ───────│
    │◄────────────────────────│◄─────────────────────────│                    │
    │                         │                          │                    │
    │  SSE: [DONE]            │  WS: ResponseComplete    │◄── end ───────────│
    │◄────────────────────────│◄─────────────────────────│                    │
    │                         │  finish_request()        │                    │
```

Streaming chunks flow through three hops with minimal buffering: the worker reads chunks from the backend HTTP response body as they arrive, wraps each in a `ResponseChunk` WebSocket message, the server receives it and pushes it into an mpsc channel, and the HTTP handler yields it as an SSE event to the client.

## Data Flow: Client Cancellation

```
  Client                    Server                     Worker              Backend
    │                         │                          │                    │
    │  POST /v1/chat/...      │  WS: Request             │  POST to backend   │
    │────────────────────────►│─────────────────────────►│───────────────────►│
    │                         │                          │                    │
    │  [client disconnects]   │                          │  ◄── streaming ──  │
    │─ ─ ─ ─ ─X               │                          │                    │
    │                         │  CancellationGuard drop  │                    │
    │                         │  cancel_request(id)      │                    │
    │                         │                          │                    │
    │                         │  WS: Cancel{id}          │                    │
    │                         │─────────────────────────►│                    │
    │                         │                          │  [abort request    │
    │                         │                          │   task]            │
    │                         │                          │───── abort ───────►│
```

The RAII `HttpRequestCancellationGuard` is the key mechanism. When the HTTP response future is dropped — either because the client disconnected or a server-side timeout fired — the guard's `Drop` implementation spawns an async task that calls `cancel_request()`. If the request is still queued, it is removed immediately. If it is in-flight with a worker, a `Cancel` message is sent over the WebSocket, and the worker aborts the corresponding request task.

## Worker Lifecycle State Machine

```
                    ┌────────────┐
                    │ Connecting │
                    │            │
                    │ WS handshake
                    │ + auth     │
                    └─────┬──────┘
                          │ RegisterAck
                          ▼
                    ┌────────────┐
              ┌────►│    Idle    │◄───────────────┐
              │     │            │                 │
              │     │ capacity > 0                 │
              │     │ no in-flight                 │
              │     └─────┬──────┘                 │
              │           │ Request dispatched     │ request finished
              │           ▼                        │ (and more capacity)
              │     ┌────────────┐                 │
              │     │    Busy    │─────────────────┘
              │     │            │
              │     │ in-flight  │
              │     │ requests > 0                 ┌────────────┐
              │     └─────┬──────┘                 │    Gone    │
              │           │ GracefulShutdown        │            │
              │           ▼                        │ disconnected
              │     ┌────────────┐                 │ or shutdown │
              │     │  Draining  │────────────────►│ complete   │
              │     │            │  all in-flight   └────────────┘
              │     │ no new     │  finished or          ▲
              │     │ requests   │  drain timeout        │
              │     └────────────┘                       │
              │                                          │
              └──────────────────────────────────────────┘
                        unexpected disconnect
                        (triggers reconnect in worker daemon)
```

**Connecting** — WebSocket handshake in progress. The worker sends its API key as `Authorization: Bearer <key>` in the upgrade request and the provider name as a query parameter. An unknown or revoked key closes the socket with code 1008.

**Idle** — registered and waiting for work. The worker has capacity (reported load < max concurrency) and no in-flight requests. The server may dispatch requests to it.

**Busy** — processing one or more requests. The worker still accepts new requests up to its max concurrency. Each in-flight request is tracked independently.

**Draining** — the server sent `GracefulShutdown`. No new requests are dispatched. Existing in-flight requests are allowed to complete up to an optional drain timeout. Once all requests finish (or the timeout expires), the worker transitions to Gone.

**Gone** — the worker is removed from the registry. In-flight requests that have **not yet emitted a streaming chunk** (`!has_emitted_chunk`) are requeued under their requested provider (up to 3 attempts per request) or failed if already cancelled. Streaming requests that have **already emitted at least one chunk** fail immediately with `WorkerDisconnectedMidStream` (sending an SSE `error` event and closing the stream) rather than requeuing, preserving the single-stream-origin guarantee. The worker daemon's reconnect loop may bring it back as a new Connecting session.

## Request Lifecycle State Machine

```
  ┌────────────┐
  │  Received  │
  │ HTTP req   │
  │ parsed     │
  └─────┬──────┘
        │
        ├── eligible worker found ────────────┐
        │                                     │
        ▼                                     ▼
  ┌────────────┐                       ┌────────────────┐
  │   Queued   │◄── pre-chunk worker ──┤  Dispatched    │◄─┐ pre-stream
  │ in provider│    disconnect (≤3)    │ assigned to    │──┘ backend_error
  │ FIFO queue │──── worker becomes───►│ worker, WS msg │    failover (1x)
  └─┬──────┬───┘     available         └──┬────┬────┬───┘
    │      │                              │    │    │
    │      │ queue timeout /              │    │    │ first chunk emitted
    │      │ queue full                   │    │    ▼
    │      ▼                              │    │  ┌────────────┐
    │ ┌────────────┐                      │    │  │ Streaming  │
    │ │   Failed   │◄── pre-chunk error ──┘    │  │ chunks     │
    │ │ • QueueFull│    or requeue cap         │  │ forwarded  │
    │ │ • Timeout  │                           │  │ via mpsc   │
    │ │ • NoWorkers│◄── mid-stream disconnect ─┼──┤            │
    │ │ • MidStream│    or error (SSE error,   │  └──┬─────┬───┘
    │ │   Disconn. │    never requeued)        │     │     │
    │ └────────────┘                           │     │     │ ResponseComplete
    │                                          │     │     ▼
    │ cancel while queued                      │     │  ┌────────────┐
    ▼                                          │     │  │    Done    │
  ┌────────────┐                               │     │  │ final resp │
  │ Cancelled  │◄──── cancel signal ───────────┴─────┘  │ sent to    │
  │ propagated │      (client disconnect or timeout)    │ client     │
  │ to worker  │                                        └────────────┘
  └────────────┘
```

Non-streaming requests move directly from `Dispatched` to `Done` on `ResponseComplete`. A request can be cancelled at any point: if still queued, it is removed from the queue immediately; if dispatched or streaming, a `Cancel` message is sent to the worker. Before the first chunk is emitted, a worker disconnect requeues the request (up to 3 attempts) and a `backend_error` fails over once to an eligible healthy peer. Once a chunk has been emitted, any worker disconnect (`WorkerDisconnectedMidStream`) or backend error terminates the stream with an SSE `error` event (`STREAM_DISCONNECTED_ERROR_SSE` in `http.rs`) instead of requeuing or failing over — see [Verification](verification.md) for the `SingleStreamOrigin` invariant and negative controls (`UnsafeRequeueMidStream`, `UnsafeFailoverAfterChunk`). After a request finishes (Done, Failed, or Cancelled), the dispatcher checks whether the now-free worker can pick up the next compatible queued request.

## Protocol Messages

All messages are JSON over WebSocket. The protocol is defined in the `modelrelay-protocol` crate and uses serde's tagged enum representation (`"type": "message_type"`).

**Server → Worker:**

| Message | Purpose |
|---------|---------|
| `RegisterAck` | Confirms registration, assigns worker ID, echoes accepted models |
| `Request` | Dispatches an inference request (id, model, endpoint, body, headers, streaming flag) |
| `Cancel` | Cancels an in-flight request with a reason |
| `Ping` | Heartbeat probe with optional timestamp |
| `GracefulShutdown` | Initiates drain with optional reason and timeout |
| `ModelsRefresh` | Asks worker to re-query its backend for available models |

**Worker → Server:**

| Message | Purpose |
|---------|---------|
| `Register` | Initial registration with name, models, max concurrency, load |
| `ModelsUpdate` | Updated model list and current load (after refresh or change) |
| `ResponseChunk` | One chunk of a streaming response |
| `ResponseComplete` | Final response with status code, headers, and optional body |
| `Pong` | Heartbeat response echoing timestamp plus current load |
| `Error` | Error report, optionally scoped to a specific request |

## Key Design Decisions

### Why the queue lives at the center

Queueing at each worker would require clients to retry across workers or implement their own load balancing. Central queueing means one place manages fairness, timeout policy, and capacity-aware routing. When a worker finishes a request, the server immediately checks the queue for the next compatible request — no external coordination needed.

### Why WebSocket instead of gRPC

Workers connect *out* to the server. This is the fundamental topology: GPU boxes on home networks, behind NATs, with no inbound ports. WebSocket over HTTP works through every proxy and firewall. gRPC would add a proto compilation step, a heavier runtime dependency, and more complex connection management for no meaningful benefit in a system where the message vocabulary is small and the payload is mostly opaque passthrough.

### Why the protocol is flat JSON

The protocol has ~12 message types. Each is a small JSON object with a `"type"` tag. There is no binary framing, no schema negotiation, no version handshake beyond a simple `protocol_version` field. This makes debugging trivial (read the WebSocket frames), keeps the protocol crate minimal, and means any language can implement a worker in an afternoon. The heavy payload (inference request bodies and response chunks) is opaque text passed through without parsing.

### Why streaming is chunked SSE, not buffered

LLM inference can take seconds to minutes. Buffering the full response before sending it to the client would destroy the interactive experience. ModelRelay preserves streaming semantics end-to-end: the worker reads chunks from the backend as they arrive, wraps each in a `ResponseChunk` message, and the server yields each as an SSE event. The client sees tokens arrive in real time, identical to talking directly to the backend.

### Why cancellation is RAII-based

Client disconnects are the normal case, not an exception. When a user closes a tab or ctrl-C's a curl command, the HTTP response future is dropped. Rust's ownership model makes this the natural place to trigger cleanup: the `HttpRequestCancellationGuard` fires on drop, propagates the cancel through the server core to the worker, and the worker aborts the backend request. No polling, no timers, no forgotten cleanup paths.

### Why requeue has a cap of 3 (and never happens mid-stream)

When a worker disconnects **before the first chunk is emitted**, the server requeues the request under its requested provider so another worker can pick it up. If workers keep dying (bad model, OOM, hardware failure), infinite requeue would loop forever; three attempts (`MAX_REQUEUE_COUNT = 3`) are enough to survive transient worker restarts without masking systemic failures. Similarly, if a worker reports a pre-stream `backend_error` on the first attempt (`requeue_count == 0`), the server soft-penalizes that worker for 30 seconds and performs a single transparent failover to an eligible healthy peer while draining queued work onto the freed slot.

Once a streaming request has emitted any chunk (`has_emitted_chunk == true`), neither worker disconnect nor `backend_error` requeues or fails over. Re-running from scratch would splice two unrelated completions onto the same HTTP 200 SSE stream; instead, the server fails the request (`WorkerDisconnectedMidStream` on disconnect, emitting `STREAM_DISCONNECTED_ERROR_SSE` in `http.rs`, or a `backend_error` SSE event) and closes the stream.

## Capacity and Scaling

### What limits the server

The server is single-process, async (tokio). The practical limits are:

- **Connected workers**: bounded by memory for the worker registry and WebSocket connections. Thousands of workers are feasible.
- **Queue depth**: configurable per provider (`max_queue_len`). Memory cost is proportional to queued request bodies.
- **Concurrent in-flight requests**: bounded by the sum of all workers' `max_concurrent` values. Each in-flight request holds a small state record and channel handles.
- **Streaming throughput**: chunks flow through an mpsc channel per request. The server does minimal processing per chunk (no parsing, no transformation), so throughput scales with I/O.

### What limits a worker

Each worker is bounded by its local backend's capacity. The `max_concurrent` setting should match what the backend can handle (e.g., llama-server's `-np` parallel slots). The worker itself adds negligible overhead — it is a thin forwarding layer.

### Cross-provider routing and queue limitations

Requests can route and fall back across providers using OpenRouter-compatible `ProviderRouting` (`only`, `ignore`, `order`, `allow_fallbacks`, `sort` in `crates/modelrelay-protocol/src/lib.rs`) as well as unified model groups configured via `routing_store.rs`. Both immediate dispatch and cross-provider disconnect requeues enforce `ProviderRouting` (verified by the `Routing` TLC configuration in [Verification](verification.md)).

What the queue itself still does **not** provide:

- **Request priority**: queues are FIFO per provider (with bounded prefix-aware lookahead and an anti-starvation cap); there is no client-assigned request priority tier.
- **Queue-full spillover across provider queues**: when no compatible worker across any allowed provider has immediate capacity, the request is queued in its requested provider's queue (bounded by that provider's `max_queue_len`), though any compatible worker across allowed providers can drain it as soon as a slot opens.
- **Persistence**: the queue is in-memory. If the server restarts, queued requests are lost. In-flight requests fail and clients retry.

### Scaling patterns

- **Vertical**: increase `max_concurrent` on workers with more GPU memory or faster hardware.
- **Horizontal**: add more workers. The server's smart routing engine spreads sessions across workers automatically — keeping multi-turn conversations warm via `PrefixAware` routing by default, spilling concurrent bursts to idle peers, or using `PriorityFailover`, `LeastLoaded`, or `RoundRobin` policies.
- **Multi-server**: not built in. For HA, run multiple server instances behind a load balancer, but each server maintains its own worker pool and queue (no shared state). Workers can connect to multiple servers for redundancy.

## Design Constraints

- The HTTP boundary should look normal to clients; the worker protocol can stay private and purpose-built.
- Queueing belongs at the central server, not at each worker.
- Streaming and cancellation are first-class concerns, not add-ons.
- The Rust rewrite should preserve behavior, not Go package boundaries.
- The implementation should optimize for testability and explicit state transitions over abstraction depth.

## Current Status

The project is complete and ready for production use. The full behavior matrix is verified by a formal TLA+ protocol model (see [Verification](verification.md)) and an extensive automated test suite covering:

- OpenAI chat/completions and responses flows
- Anthropic messages flows
- Smart prefix-aware routing, spillover modes, cross-provider `ProviderRouting`, and persistent routing policies
- Queueing, prefix-aware lookahead, and timeout behavior
- Streaming pass-through with preserved ordering and single-stream-origin termination
- Client cancellation propagation through the WebSocket link
- Pre-stream worker disconnect requeue, pre-stream `backend_error` failover, and mid-stream error termination
- Heartbeat and live-load reporting
- Model refresh and auth cooldown recovery
- Graceful shutdown and drain semantics

A multi-stage Dockerfile and docker-compose example are provided for quick setup without a Rust toolchain.
