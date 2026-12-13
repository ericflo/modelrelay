/**
 * Multi-account hosted orchestrator service (`modelrelay-agent serve`) designed
 * to run as a stateless pod inside `epsilon` (`namespace: modelrelay`) alongside
 * `modelrelay-server` and PostgreSQL (`readOnlyRootFilesystem: true`, zero SQLite).
 *
 * Responsibilities:
 *   - Opens ONE shared `pg.Pool` (`DATABASE_URL`) and ensures the 8 namespace-partitioned
 *     `pi-durable` Postgres tables exist.
 *   - Authenticates to `modelrelay-server` via `MODELRELAY_INTERNAL_SECRET` (no user API keys).
 *   - Posts a hosted daemon heartbeat every 30s (`POST /admin/workload/agent/daemon-heartbeat`)
 *     so every account's `/dashboard/orchestrator` immediately reflects live availability.
 *   - Discovers every account in `Agentic` mode (`GET /admin/workload/accounts`) and keeps
 *     a shared global SSE stream (`GET /admin/workload/events?scope=all`) dispatching demand,
 *     settings-change, manual-trigger, and compaction events to per-account Postgres-backed
 *     `AgenticWorkloadManager` instances.
 *   - Exposes `/healthz`, `/readyz`, and `/status` HTTP probes for Kubernetes.
 */

import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import { Pool } from "pg";
import {
  AgenticWorkloadManager,
  defaultLogger,
  sleepAbortable,
  type Logger,
} from "./manager.js";
import {
  ensurePostgresDurableSchema,
  pgPoolAdapter,
  type PgPoolLike,
} from "./postgres-storage.js";
import { RelayClient } from "./relay-client.js";
import type { WorkloadStreamEvent } from "./types.js";

const DEFAULT_RECONCILE_INTERVAL_MS = 60_000;
const DEFAULT_DAEMON_HEARTBEAT_MS = 30_000;

export interface MultiAccountWorkloadManagerOptions {
  /** Internal cluster URL of `modelrelay-server` (e.g. `http://server:80`). */
  baseUrl: string;
  /** Shared secret matching `modelrelay-server`'s `MODELRELAY_INTERNAL_SECRET`. */
  internalSecret: string;
  /** PostgreSQL `DATABASE_URL` (ignored if `pgPool` is injected). */
  databaseUrl?: string;
  /** Optional injected `PgPoolLike` (e.g. `PGlite` adapter for integration tests). */
  pgPool?: PgPoolLike;
  /** Postgres table prefix (default `"mr_agent_durable_"`). */
  pgTablePrefix?: string;
  /** Probe & status HTTP listen host (default `"0.0.0.0"`). */
  listenHost?: string;
  /** Probe & status HTTP listen port (default `4190`, set `undefined` to disable). */
  listenPort?: number;
  /** Reconcile cadence for checking `GET /admin/workload/accounts` in ms (default 60_000). */
  reconcileIntervalMs?: number;
  /** Hosted daemon heartbeat cadence in ms (default 30_000). */
  daemonHeartbeatIntervalMs?: number;
  /** Coalesce window for per-account on-demand bursts in ms (default 400). */
  burstCoalesceMs?: number;
  /** Whether newly hydrated accounts run an immediate initial poll turn (default true). */
  pollOnStart?: boolean;
  /** Custom `fetch` implementation for tests. */
  fetchImpl?: typeof globalThis.fetch;
  /** Optional custom logger. */
  logger?: Logger;
  /** Optional custom clock. */
  now?: () => number;
}

export class MultiAccountWorkloadManager {
  private readonly options: MultiAccountWorkloadManagerOptions;
  private readonly logger: Logger;
  private readonly adminRelay: RelayClient;
  private readonly accounts = new Map<string, AgenticWorkloadManager>();
  private readonly startingAccounts = new Map<string, Promise<AgenticWorkloadManager>>();

  private pgPool: PgPoolLike | undefined;
  private ownsPool = false;
  private ready = false;
  private stopController: AbortController | undefined;
  private sseLoopPromise: Promise<void> | undefined;
  private reconcileTimer: ReturnType<typeof setInterval> | undefined;
  private heartbeatTimer: ReturnType<typeof setInterval> | undefined;
  private httpServer: Server | undefined;
  private listenAddress: { host: string; port: number } | undefined;

  constructor(options: MultiAccountWorkloadManagerOptions) {
    this.options = options;
    this.logger = options.logger ?? defaultLogger;
    this.adminRelay = new RelayClient({
      baseUrl: options.baseUrl,
      internalSecret: options.internalSecret,
      fetchImpl: options.fetchImpl,
    });
  }

  getListenAddress(): { host: string; port: number } | undefined {
    return this.listenAddress;
  }

  getActiveAccountIds(): string[] {
    return [...this.accounts.keys()].sort();
  }

  getAccountManager(accountId: string): AgenticWorkloadManager | undefined {
    return this.accounts.get(accountId);
  }

  async start(): Promise<void> {
    if (this.stopController) {
      throw new Error("MultiAccountWorkloadManager is already started");
    }
    this.stopController = new AbortController();

    if (this.options.pgPool) {
      this.pgPool = this.options.pgPool;
      this.ownsPool = false;
    } else if (this.options.databaseUrl) {
      const pool = new Pool({
        connectionString: this.options.databaseUrl,
        max: 16,
        idleTimeoutMillis: 30_000,
        connectionTimeoutMillis: 10_000,
      });
      this.pgPool = pgPoolAdapter(pool, { ownsPool: true });
      this.ownsPool = true;
    } else {
      throw new Error("MultiAccountWorkloadManager requires `databaseUrl` (DATABASE_URL) or `pgPool`.");
    }

    await ensurePostgresDurableSchema(this.pgPool, this.options.pgTablePrefix);
    this.logger.info("Verified PostgreSQL pi-durable schema", {
      relay: this.adminRelay.originUrl,
    });

    if (this.options.listenPort !== undefined) {
      await this.startHttpServer(this.options.listenHost ?? "0.0.0.0", this.options.listenPort);
    }

    // Start global all-accounts SSE stream before reconciling so no toggle is missed.
    this.sseLoopPromise = this.runGlobalSseLoop(this.stopController.signal);

    await this.reconcileAccounts();
    await this.sendDaemonHeartbeat();
    this.ready = true;

    const reconcileMs = Math.max(5_000, this.options.reconcileIntervalMs ?? DEFAULT_RECONCILE_INTERVAL_MS);
    this.reconcileTimer = setInterval(() => {
      void this.reconcileAccounts();
    }, reconcileMs);
    this.reconcileTimer.unref?.();

    const hbMs = Math.max(5_000, this.options.daemonHeartbeatIntervalMs ?? DEFAULT_DAEMON_HEARTBEAT_MS);
    this.heartbeatTimer = setInterval(() => {
      void this.sendDaemonHeartbeat();
    }, hbMs);
    this.heartbeatTimer.unref?.();
  }

  async stop(): Promise<void> {
    this.ready = false;
    if (this.reconcileTimer) {
      clearInterval(this.reconcileTimer);
      this.reconcileTimer = undefined;
    }
    if (this.heartbeatTimer) {
      clearInterval(this.heartbeatTimer);
      this.heartbeatTimer = undefined;
    }

    this.stopController?.abort();

    if (this.httpServer) {
      await new Promise<void>((resolve) => {
        this.httpServer?.close(() => resolve());
      });
      this.httpServer = undefined;
      this.listenAddress = undefined;
    }

    if (this.sseLoopPromise) {
      await this.sseLoopPromise.catch(() => {});
      this.sseLoopPromise = undefined;
    }

    // Drain any in-flight starts and stop all per-account orchestrators cleanly.
    await Promise.allSettled([...this.startingAccounts.values()]);
    const running = [...this.accounts.values()];
    this.accounts.clear();
    await Promise.allSettled(running.map((m) => m.stop()));

    if (this.ownsPool && this.pgPool?.close) {
      await this.pgPool.close().catch(() => {});
    }
    this.pgPool = undefined;
    this.ownsPool = false;
    this.stopController = undefined;
  }

  /** Sync active per-account orchestrators with `GET /admin/workload/accounts`. */
  async reconcileAccounts(): Promise<void> {
    if (this.stopController?.signal.aborted) return;
    try {
      const entries = await this.adminRelay.listAgenticAccounts(this.stopController?.signal);
      const activeSet = new Set(entries.map((e) => e.account_id));

      for (const entry of entries) {
        if (!this.accounts.has(entry.account_id) && !this.startingAccounts.has(entry.account_id)) {
          await this.ensureAccountRunning(entry.account_id, this.options.pollOnStart ?? true);
        }
      }

      // Hibernate any account that was switched back to deterministic mode.
      for (const accountId of [...this.accounts.keys()]) {
        if (!activeSet.has(accountId)) {
          await this.stopAccount(accountId);
        }
      }
    } catch (err) {
      if (!this.stopController?.signal.aborted) {
        this.logger.warn("Failed to reconcile agentic accounts from relay", {
          error: err instanceof Error ? err.message : String(err),
        });
      }
    }
  }

  private async ensureAccountRunning(
    accountId: string,
    pollOnStart: boolean,
  ): Promise<AgenticWorkloadManager> {
    const existing = this.accounts.get(accountId);
    if (existing) return existing;

    const inflight = this.startingAccounts.get(accountId);
    if (inflight) return inflight;

    const startPromise = (async () => {
      if (!this.pgPool) {
        throw new Error("PostgreSQL pool is not open");
      }
      const manager = new AgenticWorkloadManager({
        baseUrl: this.options.baseUrl,
        internalSecret: this.options.internalSecret,
        accountId,
        pgPool: this.pgPool,
        pgNamespace: accountId,
        pgTablePrefix: this.options.pgTablePrefix,
        manageSse: false,
        pollOnStart,
        burstCoalesceMs: this.options.burstCoalesceMs,
        fetchImpl: this.options.fetchImpl,
        logger: this.logger,
        now: this.options.now,
      });
      await manager.start();
      if (this.stopController?.signal.aborted) {
        await manager.stop();
        return manager;
      }
      this.accounts.set(accountId, manager);
      this.logger.info("Activated Postgres-backed agentic orchestrator for account", { accountId });
      return manager;
    })();

    this.startingAccounts.set(accountId, startPromise);
    try {
      return await startPromise;
    } finally {
      this.startingAccounts.delete(accountId);
    }
  }

  private async stopAccount(accountId: string): Promise<void> {
    const mgr = this.accounts.get(accountId);
    if (!mgr) return;
    this.accounts.delete(accountId);
    await mgr.stop();
    this.logger.info("Hibernated account orchestrator (switched to deterministic mode)", {
      accountId,
    });
  }

  private async handleGlobalEvent(event: WorkloadStreamEvent): Promise<void> {
    const accountId = event.account_id;
    if (!accountId) return;

    if (event.type === "settings_changed") {
      if (event.orchestrator_mode === "agentic") {
        const existing = this.accounts.get(accountId);
        if (existing) {
          existing.handleIncomingEvent(event);
        } else {
          // Immediately spin up and run an initial check for this newly enabled account!
          await this.ensureAccountRunning(accountId, true);
        }
      } else {
        // Switched back to deterministic: hibernate in-memory Harness (Postgres session preserved).
        await this.stopAccount(accountId);
      }
      return;
    }

    const mgr = this.accounts.get(accountId);
    if (mgr) {
      mgr.handleIncomingEvent(event);
    } else if (event.type === "manual_trigger" || event.type === "compact_requested") {
      // Check if account is agentic and lazily activate it.
      try {
        const settings = await this.adminRelay
          .forAccount(accountId)
          .getFleetSettings(this.stopController?.signal);
        if (settings.orchestrator_mode === "agentic") {
          const started = await this.ensureAccountRunning(accountId, false);
          started.handleIncomingEvent(event);
        }
      } catch {
        // Ignore transient lookup errors.
      }
    }
  }

  private async runGlobalSseLoop(signal: AbortSignal): Promise<void> {
    let backoffMs = 1_000;
    while (!signal.aborted) {
      try {
        for await (const event of this.adminRelay.streamAllWorkloadEvents(signal)) {
          backoffMs = 1_000;
          void this.handleGlobalEvent(event).catch((err) => {
            this.logger.warn("Error handling workload stream event", {
              eventType: event.type,
              accountId: event.account_id,
              error: err instanceof Error ? err.message : String(err),
            });
          });
        }
      } catch (err) {
        if (signal.aborted) break;
        this.logger.warn("Global workload SSE stream disconnected; reconnecting", {
          backoffMs,
          error: err instanceof Error ? err.message : String(err),
        });
      }
      if (signal.aborted) break;
      await sleepAbortable(backoffMs, signal);
      backoffMs = Math.min(30_000, backoffMs * 2);
    }
  }

  private async sendDaemonHeartbeat(): Promise<void> {
    if (this.stopController?.signal.aborted) return;
    try {
      await this.adminRelay.postHostedDaemonHeartbeat(this.stopController?.signal);
    } catch (err) {
      if (!this.stopController?.signal.aborted) {
        this.logger.warn("Failed to post hosted daemon heartbeat", {
          error: err instanceof Error ? err.message : String(err),
        });
      }
    }
  }

  private async startHttpServer(host: string, port: number): Promise<void> {
    const server = createServer((req, res) => {
      void this.handleHttpRequest(req, res);
    });
    await new Promise<void>((resolve, reject) => {
      server.once("error", reject);
      server.listen(port, host, () => {
        server.off("error", reject);
        resolve();
      });
    });
    const addr = server.address();
    if (addr && typeof addr === "object") {
      this.listenAddress = { host: addr.address, port: addr.port };
      this.logger.info("Hosted multi-account agent HTTP probe server listening", this.listenAddress);
    }
    this.httpServer = server;
  }

  private async handleHttpRequest(req: IncomingMessage, res: ServerResponse): Promise<void> {
    const method = req.method ?? "GET";
    const parsedUrl = new URL(req.url ?? "/", "http://127.0.0.1");
    const pathname = parsedUrl.pathname;

    const sendJson = (status: number, body: unknown) => {
      res.writeHead(status, { "Content-Type": "application/json" });
      res.end(JSON.stringify(body));
    };

    try {
      if (method === "GET" && (pathname === "/health" || pathname === "/healthz")) {
        sendJson(200, { ok: true, active_accounts: this.accounts.size });
        return;
      }
      if (method === "GET" && pathname === "/readyz") {
        if (!this.ready || !this.pgPool) {
          sendJson(503, { ok: false, reason: "starting" });
          return;
        }
        await this.pgPool.query("SELECT 1");
        sendJson(200, { ok: true, active_accounts: this.accounts.size });
        return;
      }
      if (method === "GET" && pathname === "/status") {
        const statuses = await Promise.all(
          [...this.accounts.entries()].map(async ([accountId, mgr]) => ({
            account_id: accountId,
            report: await mgr.buildStatusReport(),
          })),
        );
        sendJson(200, {
          ok: true,
          ready: this.ready,
          active_accounts: statuses.length,
          accounts: statuses,
        });
        return;
      }
      sendJson(404, { error: "not_found" });
    } catch (err) {
      sendJson(503, { ok: false, error: err instanceof Error ? err.message : String(err) });
    }
  }
}
