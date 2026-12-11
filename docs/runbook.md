# Operational Runbook

This guide covers day-to-day operations for running ModelRelay in
production.  It assumes you have the relay (`modelrelay-server`), the
dashboard (`modelrelay-cloud`), Postgres, and one or more
`modelrelay-worker` processes.  The examples call the relay `proxy:8080`
and the dashboard `dashboard:8081`.

Everything on a relay belongs to an account.  Commands below that send an
API key use `$MODELRELAY_API_KEY`: a key from the dashboard's **API Keys**
tab.  They show what that key's account has, and nothing of any other.

---

## Health Checks

### Proxy Server

The proxy server exposes a dedicated `/health` endpoint:

```bash
# Primary health check — returns JSON with version, worker count, queue depth, and uptime.
curl -sf http://proxy:8080/health | jq .
```

Example response:

```json
{
  "status": "ok",
  "version": "0.1.6",
  "workers_connected": 2,
  "queue_depth": 0,
  "uptime_secs": 3621.5,
  "models_provider": "local"
}
```

Use `/health` for liveness probes, Kubernetes readiness checks, and
monitoring.  It needs no API key.  `workers_connected` and `queue_depth`
count the whole relay, across accounts; `/health` names no worker and no
model.  A `workers_connected` of 0 means the proxy is running but no
workers are registered.

To list the models an account can route to, ask with one of its keys:

```bash
curl -s -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  http://proxy:8080/v1/models | jq '.data[].id'
```

### Dashboard

The dashboard has its own `/health`.  It answers `200` when it can reach
its database and `503` when it cannot:

```bash
curl -sf http://dashboard:8081/health | jq .
```

### Worker Daemon

The worker daemon does not expose its own HTTP port — it connects
*outward* to the proxy.  Health is observable from the proxy side:

```bash
# Check if workers are registered by listing models, with a key of the
# account the worker joined.
curl -s -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  http://proxy:8080/v1/models | jq '.data[].id'
```

If expected models are missing, the worker is either down, failed to
register, or joined a different account.  Check worker logs for
connection errors or authentication failures.  The dashboard's
**Machines** page lists the account's connected workers with their load.

---

## Accounts, API Keys & Monitoring

Accounts, API keys, and each account's view of its workers are on the
dashboard.  There is no operator's API on the relay.

### Accounts

On a new install nobody has an account.  The first account made on the
dashboard's `/signup` is the administrator.  After that registration is
closed.  On the **Accounts** page an administrator can:

- open registration, so that anyone who reaches the site can sign up, or
  close it again
- make an account for someone, with an email and a first password
- make another account an administrator
- set an account's password

Accounts differ only in being an administrator or not.  Every account can
change its own password on the **Settings** page.  `ADMIN_EMAILS` on the
dashboard makes the accounts with those emails administrators at start.

### API Keys

Each account makes its own keys on the **API Keys** page and can revoke any
of them.  One kind of key does everything for its account: clients send
it, and workers join with it.

```bash
curl -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model": "llama3.2:3b", "messages": [{"role": "user", "content": "Hi"}]}' \
  http://proxy:8080/v1/chat/completions
```

Revoking a key cuts off every client that sends it.  A worker already
connected with it stays connected, and is refused the next time it
connects.

### Watching Workers and Queues

The dashboard's **Machines** page shows the signed-in account's connected
workers with their load, and **Models** shows each model's queue and routing.  For scripts,
use the account's API key on the relay:

```bash
# The models the account's workers serve
curl -s -H "Authorization: Bearer $MODELRELAY_API_KEY" http://proxy:8080/v1/models | jq .

# The account's routing settings, live models and connected workers
curl -s -H "Authorization: Bearer $MODELRELAY_API_KEY" http://proxy:8080/v1/routing | jq .
```

### The Internal Secret

The relay and the dashboard share `MODELRELAY_INTERNAL_SECRET`.  With it
the dashboard calls the relay's `/admin/*` routes for its accounts.  It is
a link between the two programs, not a login: nobody types it anywhere, it
acts for no account, and no worker or request is accepted with it.  Keep
`/admin/*` off the public internet where you can; only the dashboard needs
to reach it.

### Setup Wizard

The dashboard's `/setup` page walks through connecting a new worker:
installing `modelrelay-worker`, writing its config file with your key
filled in, starting it on boot, and verifying the connection.  Use it
whenever you add another GPU box.

### Troubleshooting Accounts and Keys

**Requests return 401:**
The client sent no API key, or the key is unknown or revoked.  Every
request needs one.  Make a key on the dashboard's **API Keys** page and
send it as `Authorization: Bearer <key>` or `x-api-key: <key>`.

**A valid API key gets `503` while workers are connected:**
The key and the workers are in different accounts.  A key reaches only
the workers of its own account.  Start the worker with a key of the same
account the client's key belongs to.

**The dashboard cannot make API keys, or shows no workers:**
It cannot reach the relay.  Check that `MODELRELAY_RELAY_URL` on the
dashboard is the relay's address and that `MODELRELAY_INTERNAL_SECRET` is
the same on both.  The relay logs a warning at start when it has no
internal secret.

**API keys stop working after the relay restarts:**
The relay has no `DATABASE_URL`, so it kept its keys in memory and lost
them, while the dashboard still lists them.  Give the relay a database.

---

## Checking Worker Registration

After starting a new worker, confirm it registered:

```bash
# Should include the worker's advertised models.
curl -s -H "Authorization: Bearer $MODELRELAY_API_KEY" http://proxy:8080/v1/models | jq .
```

If a worker's models don't appear within ~10 seconds:

1. **Check the worker's API key** — is `MODELRELAY_API_KEY` on the worker
   a key that has not been revoked, of the same account as the key you
   are listing models with?  A refused key shows in the worker log as
   close code 1008.
2. **Check connectivity** — can the worker reach `PROXY_URL`?
   ```bash
   curl -v http://proxy:8080/v1/worker/connect
   # Should get 400 or upgrade-required, not a connection error
   ```
3. **Check worker logs** — look for `register` / `register_ack` messages
   or error lines.

---

## Draining a Worker Gracefully

To remove a worker from rotation without dropping in-flight requests:

1. **Send SIGTERM** to the modelrelay-worker process.  The daemon initiates a
   graceful disconnect — the proxy sends a `GracefulShutdown` message and
   stops routing new requests to that worker.

2. **In-flight requests finish normally.**  The proxy waits up to
   `drain_timeout_secs` (from the shutdown message) for active requests
   to complete.

3. **Once idle, the WebSocket closes.**  The worker process exits.

```bash
# Graceful stop via systemd
systemctl stop modelrelay-worker@gpu-box-1

# Or with Docker
docker stop --time 60 worker-gpu-box-1
```

**Monitoring drain progress:** The worker logs
`local shutdown signal received; draining in-flight requests` when the
drain starts.  It exits once its in-flight requests have finished.

---

## Restarting the Relay

Send the relay `SIGTERM` (`systemctl restart`, `docker stop`, a Kubernetes
rollout) and it is gone within seconds, so that the relay taking its place
can start:

1. **Requests waiting in a queue are answered `503` with `Retry-After: 10`**
   and the text `The relay is restarting, retry shortly`. So is every request
   that arrives from then on, and every worker that asks to join. A queued
   request is waiting for a worker, for minutes when its virtual model is
   still starting, and a relay that is stopping will have none to give it.

2. **Connected workers get 15 seconds** to finish the requests they have and
   leave. A request still unfinished then fails as it does when its worker is
   lost. Workers rejoin by themselves once a relay answers again.

3. **Connections still open get 5 more seconds**, and then the relay exits.

With no request in flight that is about a second, and never more than about
21. The relay logs `told to stop: queued requests are told to retry` with the
number it answered, then `all workers drained cleanly`.

A client should treat the `503` as it treats any `Retry-After`: wait and send
the request again. On a relay that keeps its fleet records in Postgres or in
a file, a virtual model that was starting keeps starting: the new relay finds
the machine in those records, and the retry waits for it like the first
request did.

Where a new relay only starts once the old one has gone (one replica with a
`Recreate` rollout, or a restarted service), that is the whole of the time
nobody is served, plus the new relay's start. A termination grace period
longer than half a minute is never used.

---

## Scaling Workers

### Adding a worker

Start a new `modelrelay-worker` instance pointing at the same proxy:

```bash
PROXY_URL=http://proxy:8080 \
MODELRELAY_API_KEY=mr_live_... \
WORKER_NAME=gpu-box-4 \
BACKEND_URL=http://localhost:8000 \
  modelrelay-worker --models llama3-8b
```

The proxy discovers it within seconds via the WebSocket registration
handshake.  No proxy restart or config change needed.  The worker serves
the account its key belongs to.

### Removing a worker

Use the graceful drain procedure above.  The proxy automatically routes
around disconnected workers.

### Scaling the proxy

The proxy is a single-process server.  To scale:

- **Vertical:** increase `MAX_QUEUE_LEN` and system file descriptor limits.
- **Horizontal:** run multiple proxy instances behind a load balancer,
  but note that each worker connects to one proxy.  Workers must be
  distributed across proxy instances manually or via DNS round-robin.

---

## Log Interpretation

### Proxy Server

| Log pattern | Meaning |
|-------------|---------|
| `worker registered` | Worker connected and authenticated |
| `rejecting worker websocket authentication` | A worker presented no API key, or one that is unknown or revoked |
| `request queued` (debug) | No worker is free yet; the request waits |
| `request dispatched` (debug) | Request sent to a worker |
| `worker heartbeat pong timed out; disconnecting` | Worker missed a ping — WebSocket closed |
| `requeueing in-flight request after worker disconnect` | Worker died mid-request, retrying on another worker |
| `request exhausted max requeue attempts` | Request failed after `MAX_REQUEUE_COUNT` (3) retries |
| `request rejected` | Rejected request, with the reason — such as a queue at `MAX_QUEUE_LEN` capacity |
| `initiated graceful worker shutdown` | Worker drain initiated |
| `closing worker websocket after graceful shutdown` | A drained worker's connection is closed |

### Worker Daemon

| Log pattern | Meaning |
|-------------|---------|
| `connected to proxy and received RegisterAck` | Connected and registration acknowledged by proxy |
| `the relay refused this worker (close 1008)` | The API key is missing, unknown or revoked |
| `received request from proxy` (debug) | Proxying a request to the local backend |
| `backend request failed; reporting request error to proxy` | Local backend returned an error or is unreachable |
| `cancelling in-flight request` (debug) | Proxy sent a cancel for an in-flight request |
| `received GracefulShutdown from proxy` | The proxy asked the worker to drain |
| `local shutdown signal received; draining in-flight requests` | Drain in progress, finishing active requests |

### Adjusting log verbosity

Set `LOG_LEVEL` environment variable on either component:

```bash
LOG_LEVEL=debug modelrelay-server   # trace, debug, info (default), warn, error
LOG_LEVEL=debug modelrelay-worker
```

---

## Common Failure Modes

### Worker can't connect to proxy

**Symptoms:** Worker logs show connection refused or timeouts.

**Checklist:**
1. Is the proxy running?  `curl http://proxy:8080/health`
2. Is `PROXY_URL` correct?  The worker connects to
   `{PROXY_URL}/v1/worker/connect` via WebSocket.
3. Firewall / network: the worker makes an *outbound* connection to the
   proxy — no inbound ports needed on the worker machine.
4. If using TLS (nginx/reverse proxy in front), ensure WebSocket upgrade
   headers are forwarded.  See the [TLS Setup guide](tls.md).

### Worker registers but requests fail

**Symptoms:** `/v1/models` shows the model, but requests return 502 or
timeout.

**Checklist:**
1. Is the local backend running?  `curl http://localhost:8000/v1/models`
   (or whatever `BACKEND_URL` is set to)
2. Does the backend support the requested endpoint?
   (`/v1/chat/completions`, `/v1/messages`, `/v1/responses`)
3. Check worker logs for `backend error` messages.
4. Try a direct request to the backend to isolate the issue.

### Requests queue but never complete

**Symptoms:** Clients hang, then get a timeout error after
`QUEUE_TIMEOUT_SECS`.

**Causes:**
- No workers of the key's account are connected (check `/v1/models`)
- Workers are at capacity (`max_concurrent` reached on all workers)
- Workers are connected but not advertising the requested model

**Fix:** Add more workers, increase `max_concurrent` if the hardware
allows, or reduce `QUEUE_TIMEOUT_SECS` to fail faster.

### Streaming responses arrive corrupted

**Symptoms:** SSE chunks arrive garbled or out of order.

**Checklist:**
1. Ensure no intermediate proxy is buffering.  Disable response
   buffering in nginx:
   ```
   proxy_buffering off;
   ```
2. If using a CDN or reverse proxy, ensure it supports chunked transfer
   encoding and doesn't aggregate small writes.

### High memory usage on the proxy

**Symptoms:** Proxy RSS grows over time.

**Causes:**
- Large queue of pending requests (each holds the full request body)
- Many concurrent streaming responses with large chunk buffers

**Fix:** Lower `MAX_QUEUE_LEN`, set `QUEUE_TIMEOUT_SECS` to a shorter
value, or add workers to drain the queue faster.

### Worker keeps reconnecting

**Symptoms:** Worker logs show repeated connect/disconnect cycles.

**Causes:**
- Heartbeat timeout — the worker or network is too slow to answer the
  proxy's ping (sent every 30 seconds) within 10 seconds
- A missing, unknown or revoked API key — the worker connects, is
  refused with close code 1008, and retries

**Fix:** Give the worker a current API key from the dashboard, check
network latency between worker and proxy.

---

## Configuration Quick Reference

### Proxy Server

| Env Var | Default | Description |
|---------|---------|-------------|
| `LISTEN_ADDR` | `127.0.0.1:8080` | HTTP listen address |
| `PROVIDER_NAME` | `local` | Provider name for routing |
| `MAX_QUEUE_LEN` | `100` | Max queued requests before rejecting (0 = unlimited) |
| `QUEUE_TIMEOUT_SECS` | `30` | How long a request can wait in queue (0 = no timeout) |
| `REQUEST_TIMEOUT_SECS` | `300` | How long an in-flight request, or a gap between streaming chunks, may last (0 = no timeout) |
| `MAX_BODY_MB` | `64` | Maximum HTTP request body size in MiB (returns `413` above limit) |
| `MAX_WS_MESSAGE_MB` | `2 * MAX_BODY_MB + 1` (`129`) | Maximum WebSocket frame/message size in MiB (accounts for JSON envelope/escaping overhead) |
| `LOG_LEVEL` | `info` | Log verbosity. Overridden by `RUST_LOG` if set. |
| `MODELRELAY_INTERNAL_SECRET` | *(none)* | The secret shared with the dashboard. Without it `/admin/*` answers nothing and no API key can be made. |
| `DATABASE_URL` | *(none)* | PostgreSQL URL for API keys, routing settings and virtual model state. Without it keys live in memory and are lost at restart. |
| `ROUTING_CONFIG_PATH` | *(none)* | JSON file for routing settings when `DATABASE_URL` is not set |
| `CORS_ALLOWED_ORIGINS` | *(any origin)* | Comma-separated origins that may call `/v1/*` and `/health` from a browser, `*` for any, `none` for no other origin |
| `TRUST_PROXY_HEADERS` | `false` | Trust `X-Forwarded-For` / `Forwarded` when rate-limiting failed worker sign-ins; only behind a trusted reverse proxy |
| `MODELRELAY_PUBLIC_URL` | *(none)* | URL rented GPU machines use to reach the relay; [virtual models](virtual-models.md) rent nothing without it |
| `MODELRELAY_FLEET_STATE` | *(none)* | JSON file for virtual model state when `DATABASE_URL` is not set |
| `MODELRELAY_SECRETS_KEY` | *(none)* | Passphrase that encrypts stored GPU cloud keys |
| `MODELRELAY_FLEET_WORKER_URL` | *(none)* | Where rented machines download `modelrelay-worker`, tried before the GitHub release |
| `MODELRELAY_FLEET_WORKER_BINARY` | *(none)* | A Linux x86-64 `modelrelay-worker` this relay serves to its rented machines |

### Worker Daemon

| Env Var | Default | Description |
|---------|---------|-------------|
| `PROXY_URL` | `http://127.0.0.1:8080` | Proxy server URL |
| `MODELRELAY_API_KEY` | *(required)* | An API key of the account the worker serves |
| `WORKER_NAME` | `worker` | Human-readable worker name |
| `BACKEND_URL` | `http://127.0.0.1:8000` | Local model server URL |
| `MODELS` | `default` | Comma-separated model names; `*` advertises what the backend's `/v1/models` lists |
| `PROVIDER_NAME` | `local` | Provider name to register with |
| `MAX_CONCURRENCY` | `1` | Concurrent requests this worker handles |
| `ENDPOINT_PREFIXES` | *(any)* | Comma-separated endpoint path prefixes this worker supports |
| `MODELS_POLL_INTERVAL_SECS` | `30` | Seconds between `/v1/models` polls of the backend when `MODELS` contains `*` (0 = disabled) |
| `MAX_BODY_MB` | `64` | Maximum HTTP request body size in MiB (derives `2 * MAX_BODY_MB + 1` MiB WS limit) |
| `MAX_WS_MESSAGE_MB` | `2 * MAX_BODY_MB + 1` (`129`) | Explicit maximum WebSocket frame/message size in MiB |
| `LOG_LEVEL` | `info` | Log verbosity. Overridden by `RUST_LOG` if set. |

### Dashboard

| Env Var | Default | Description |
|---------|---------|-------------|
| `DATABASE_URL` | *(none)* | PostgreSQL URL of the dashboard's own database, separate from the relay's |
| `MODELRELAY_RELAY_URL` | *(none)* | Where the dashboard reaches the relay, e.g. `http://relay:8080` |
| `MODELRELAY_INTERNAL_SECRET` | *(none)* | The secret shared with the relay |
| `PUBLIC_RELAY_URL` | `https://api.modelrelay.io` | The relay address people and their machines use |
| `PUBLIC_SITE_URL` | `https://modelrelay.io` | The dashboard address people use. The sign-in cookie is marked `Secure` only when this is `https://`. A site left at the default takes itself for the hosted one, and shows the project's front page at `/` where yours leads to the dashboard. |
| `PORT` | `8000` | Port to listen on |
| `ADMIN_EMAILS` | *(none)* | Comma-separated emails of accounts made administrators at start |

---

## Windows Service

### Checking Service Status

```powershell
Get-Service ModelRelayServer
Get-Service ModelRelayWorker
```

### Starting and Stopping

```powershell
Start-Service ModelRelayServer
Stop-Service ModelRelayServer

Start-Service ModelRelayWorker
Stop-Service ModelRelayWorker
```

`Stop-Service` sends a stop control signal and waits for the process to
exit.  ModelRelay handles this as a graceful shutdown — in-flight
requests finish before the process terminates.  To set an explicit
timeout:

```powershell
# Stop with a 60-second timeout (kills the process if it doesn't exit in time)
Stop-Service ModelRelayServer -NoWait
Start-Sleep -Seconds 60
(Get-Service ModelRelayServer).WaitForStatus("Stopped", "00:00:05")
```

### Logs

Both programs log to standard output, which a Windows Service does not
show anywhere by default.  The install scripts in `extras/` run the
programs under NSSM, which can write that output to a file:

```powershell
nssm set ModelRelayServer AppStdout C:\ModelRelay\server.log
nssm set ModelRelayServer AppStderr C:\ModelRelay\server.log
Restart-Service ModelRelayServer
```

Set the verbosity with `LOG_LEVEL` (or `RUST_LOG`) as a system
environment variable:

```powershell
[Environment]::SetEnvironmentVariable("LOG_LEVEL", "info", "Machine")
```

### Draining a Worker

To drain a worker gracefully before maintenance:

```powershell
# Stop the service — this triggers graceful shutdown.
Stop-Service ModelRelayWorker

# Verify it has stopped.
Get-Service ModelRelayWorker
```

The worker completes in-flight requests before exiting, identical to the
`systemctl stop` behavior on Linux.

---

## Monitoring Checklist

For production deployments, monitor these signals:

- [ ] **Proxy process is up** — HTTP health check on `/health`
- [ ] **Dashboard is up** — HTTP health check on the dashboard's `/health`
- [ ] **At least one worker registered** — `/health` returns `workers_connected > 0`
- [ ] **Queue depth** — `/health` returns `queue_depth`; watch for sustained growth
- [ ] **Request latency** — track time from client request to first byte
- [ ] **Worker reconnect rate** — frequent reconnects indicate network or auth issues
- [ ] **Error rates** — 4xx (client errors) vs 5xx (backend/proxy errors)
- [ ] **Backend health** — each worker's local model server should be independently monitored
