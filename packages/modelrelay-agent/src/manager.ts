/**
 * Everlasting `pi-durable` Agentic Workload Manager ("ghost in the machine").
 *
 * Maintains one append-only durable conversation in PostgreSQL (`PostgresStorage`,
 * compacted automatically or on request, never reset). Wakes on:
 *   1. Periodic polling cadence (default every 2 minutes 30 seconds = 150s)
 *   2. Real-time SSE `Demand` events for scale-up thresholds and requests
 *      that cannot fit on a rented or routed worker.
 *   3. Manual trigger / compaction / settings-change events over SSE or HTTP control API.
 */

import { createHash, randomUUID } from "node:crypto";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import { BACKGROUND_CONTEXT, withAbortSignal, type Context } from "@earendil-works/chord/context";
import type { AssistantMessage, ModelThinkingLevel } from "@earendil-works/pi-ai";
import {
  AssistantEntry,
  CompactionEntry,
  createRegistry,
  Harness,
  ProviderDoc,
  type CompactionPolicy,
  type Conversation,
  type EntryRecord,
  type Report,
  type Storage,
  type UsageState,
} from "@earendil-works/pi-durable";
import { formatWorkloadBriefing, type BriefingAnchorContext } from "./briefing.js";
import {
  clampNoteText,
  createOrchestratorExtension,
  isStaleHoldPolicyNote,
  MAX_ORCHESTRATOR_NOTES,
  NOTES_HYGIENE_VERSION,
  OrchestratorMetaDoc,
  OrchestratorNotesDoc,
  type OrchestratorNote,
} from "./extension.js";
import { MarketCache } from "./market-cache.js";
import {
  openPostgresStorage,
  PostgresStorage,
  type PgPoolLike,
} from "./postgres-storage.js";
import {
  createModelRelayModels,
  MODELRELAY_PROVIDER_ID,
  type ModelRelayModelsController,
} from "./provider.js";
import { RelayClient } from "./relay-client.js";
import type {
  AgentStateKind,
  AgentStatusReport,
  AgentToolCallSummary,
  AgentTurnSummary,
  AgentUsageSummary,
  DemandEvent,
  FleetSettings,
  TriggerContext,
  WorkloadSnapshot,
  WorkloadStreamEvent,
} from "./types.js";

const VALID_THINKING_LEVELS = new Set<ModelThinkingLevel>([
  "off",
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
]);

const DEFAULT_POLL_INTERVAL_SECS = 150;
const DEFAULT_ON_DEMAND_COOLDOWN_SECS = 15;
const DEFAULT_BURST_COALESCE_MS = 400;
const DEFAULT_HEARTBEAT_INTERVAL_MS = 30_000;
const DEFAULT_MAX_TOOL_ROUNDS = 12;
const MAX_RECENT_TURNS = 25;
const INFERENCE_TIMEOUT_MS = 180_000;

// The relay queues a cold agent request while it rents and starts its worker.
// Keep that request alive for the queue budget plus normal inference time.
export function agentStreamPolicy(modelId: string | undefined, snapshot: WorkloadSnapshot) {
  const model = snapshot.virtual_models.find((entry) => entry.model_id === modelId);
  if (model?.enabled && (model.status.state === "cold" || model.status.state === "starting")) {
    const waitSeconds = model.scaling.cold_start_timeout_secs;
    if (Number.isFinite(waitSeconds) && waitSeconds > 0) {
      // Durable retries still handle failures. Avoid multiplying a long
      // queue wait by another layer of HTTP retries inside each attempt.
      return { timeoutMs: INFERENCE_TIMEOUT_MS + Math.min(waitSeconds, 7200) * 1000, maxRetries: 0 };
    }
  }
  return { timeoutMs: INFERENCE_TIMEOUT_MS, maxRetries: 2 };
}

const DEFAULT_COMPACTION_GUIDANCE = [
  "Summarize earlier workload orchestration turns while preserving:",
  "1. Observed traffic patterns, recurring wave schedules (with UTC times), and typical queue/wait baselines.",
  "2. Hardware/cloud reliability facts: boot durations per model and cloud, flaky hosts or regions, and price sweet spots.",
  "3. Currently live rented instances, why they were launched, and any pending scale-up or drain intentions.",
  "4. Operator configuration changes made (virtual model updates, routing policy changes, cleared holds).",
  "Do NOT carry forward self-authored policy overrides — neither 'never trim / hold idle GPUs forever' nor 'never launch / unrescuable / reactive launch futile / don't re-evaluate' boycotts. Cold virtual models with queued demand MUST be launched, and idle scale-down follows idle_timeout_secs and explicit Operator Policy.",
  "Drop verbatim historical polling tables once their trends are captured.",
].join("\n");

export interface Logger {
  info(msg: string, meta?: Record<string, unknown>): void;
  warn(msg: string, meta?: Record<string, unknown>): void;
  error(msg: string, meta?: Record<string, unknown>): void;
}

export const defaultLogger: Logger = {
  info(msg, meta) {
    const extra = meta ? ` ${JSON.stringify(meta)}` : "";
    console.log(`[modelrelay-agent] ${new Date().toISOString()} INFO  ${msg}${extra}`);
  },
  warn(msg, meta) {
    const extra = meta ? ` ${JSON.stringify(meta)}` : "";
    console.warn(`[modelrelay-agent] ${new Date().toISOString()} WARN  ${msg}${extra}`);
  },
  error(msg, meta) {
    const extra = meta ? ` ${JSON.stringify(meta)}` : "";
    console.error(`[modelrelay-agent] ${new Date().toISOString()} ERROR ${msg}${extra}`);
  },
};

export interface AgenticWorkloadManagerOptions {
  /** ModelRelay base URL (e.g. `http://server:80` or `https://api.modelrelay.io/v1`). */
  baseUrl: string;
  /** Account API key (single-account mode). */
  apiKey?: string;
  /** Shared internal secret + accountId (hosted multi-account mode). */
  internalSecret?: string;
  accountId?: string;
  /** PostgreSQL connection string (`DATABASE_URL`) for durable `pi-durable` persistence. */
  databaseUrl?: string;
  /** Shared `PgPoolLike` (used by `MultiAccountWorkloadManager` and Postgres tests). */
  pgPool?: PgPoolLike;
  /** Logical Postgres namespace isolating this account's durable session (defaults to `accountId ?? "default"`). */
  pgNamespace?: string;
  /** Postgres table prefix (default `"mr_agent_durable_"`). */
  pgTablePrefix?: string;
  /** Optional pre-built `pi-durable` Storage (e.g. `PostgresStorage` or `MemoryStorage` for tests). */
  storage?: Storage;
  /** Whether this manager owns its own SSE subscription (default `true`; `false` under `MultiAccountWorkloadManager`). */
  manageSse?: boolean;
  /** Optional model ID override (falls back to `FleetSettings.agentic.model_id` from server). */
  modelIdOverride?: string;
  /** Optional thinking level override (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`). */
  thinkingLevelOverride?: string;
  /** Optional poll interval override in seconds (falls back to `FleetSettings.agentic.poll_interval_secs`, default 150s). */
  pollIntervalSecsOverride?: number;
  /** Optional on-demand per-model cooldown override in seconds (default 15s). */
  onDemandCooldownSecsOverride?: number;
  /** Optional operator instructions override/addendum. */
  instructionsOverride?: string;
  /** Coalesce window for bursts of demand events in ms (default 400ms). */
  burstCoalesceMs?: number;
  /** Heartbeat posting cadence in ms (default 30_000ms). */
  heartbeatIntervalMs?: number;
  /** Market quote cache TTL in ms (default 90_000ms). */
  marketCacheTtlMs?: number;
  /** Max tool-call rounds per orchestration turn (default 12). */
  maxTurnsPerRun?: number;
  /** Optional override for `pi-durable` compaction thresholds. */
  compactionOverride?: Partial<CompactionPolicy>;
  /** Run an immediate initial poll turn on start when in agentic mode (default true). */
  pollOnStart?: boolean;
  /** Force active orchestration even if server settings still say `deterministic` (default false). */
  forceActive?: boolean;
  /** Optional local HTTP control/status server port (`0` for ephemeral port, omit to disable). */
  controlPort?: number;
  /** Local HTTP control bind host (default `127.0.0.1`). */
  controlHost?: string;
  /** Optional custom `fetch` implementation for relay HTTP + SSE + model listing. */
  fetchImpl?: typeof globalThis.fetch;
  /** Optional custom `pi-ai` `Models` controller override for tests. */
  modelsController?: ModelRelayModelsController;
  /** Optional custom logger. */
  logger?: Logger;
  /** Optional custom clock (epoch ms). */
  now?: () => number;
}

/**
 * Compute safe `pi-durable` automatic compaction thresholds scaled to the active
 * model's context window so small (8k) and large (200k+) self-hosted models both
 * compact reliably without overflowing.
 */
export function computeCompactionPolicy(contextWindow: number): CompactionPolicy {
  const ctx = Math.max(4_096, Math.floor(contextWindow));
  const reserveTokens = Math.min(20_000, Math.max(1_024, Math.floor(ctx * 0.2)));
  const keepRecentTokens = Math.min(12_000, Math.max(1_024, Math.floor(ctx * 0.2)));
  const usableBeforeBlock = Math.max(1_024, ctx - reserveTokens);
  const backgroundTokens = Math.min(
    12_000,
    Math.max(512, Math.min(Math.floor(ctx * 0.12), Math.floor(usableBeforeBlock * 0.25))),
  );
  return {
    enabled: true,
    reserveTokens,
    keepRecentTokens,
    backgroundTokens,
  };
}

function normalizeThinkingLevel(raw: string | undefined): ModelThinkingLevel {
  if (!raw) return "off";
  const lower = raw.trim().toLowerCase() as ModelThinkingLevel;
  return VALID_THINKING_LEVELS.has(lower) ? lower : "off";
}

function sumUsageState(usage: UsageState | undefined): AgentUsageSummary {
  const out: AgentUsageSummary = {
    input_tokens: 0,
    output_tokens: 0,
    cache_read_tokens: 0,
    cache_write_tokens: 0,
    total_cost_usd: 0,
  };
  if (!usage) return out;
  for (const bucket of [usage.models, usage.tools]) {
    if (!bucket) continue;
    for (const u of Object.values(bucket)) {
      if (!u) continue;
      out.input_tokens += Number(u.input ?? 0);
      out.output_tokens += Number(u.output ?? 0);
      out.cache_read_tokens += Number(u.cacheRead ?? 0);
      out.cache_write_tokens += Number(u.cacheWrite ?? 0);
      out.total_cost_usd += Number(u.cost?.total ?? 0);
    }
  }
  return out;
}

function sha256Hex(value: string): string {
  return createHash("sha256").update(value).digest("hex");
}

function hashOperatorInstructions(instructions: string | undefined): string {
  return sha256Hex((instructions ?? "").trim());
}

function hashNotes(notes: readonly OrchestratorNote[]): string {
  const canonical = notes.map((n) => `${n.id}\0${n.category}\0${n.text}`).join("\n");
  return sha256Hex(canonical);
}

function extractTurnAssistantDetails(entries: readonly EntryRecord[]): {
  decisionText: string;
  thinkingText: string;
  reasoningTokens: number;
} {
  let decisionText = "";
  const thinkingChunks: string[] = [];
  let reasoningTokens = 0;

  for (const entry of entries) {
    if (!AssistantEntry.is(entry) || !entry.model) continue;
    const textParts: string[] = [];
    for (const msg of entry.model) {
      if (msg.role !== "assistant") continue;
      const assistant = msg as AssistantMessage & {
        usage?: { reasoning?: number };
      };
      const rTok = Number(assistant.usage?.reasoning ?? 0);
      if (Number.isFinite(rTok) && rTok > 0) {
        reasoningTokens += rTok;
      }
      for (const part of assistant.content) {
        if (part.type === "thinking" && part.thinking.trim()) {
          thinkingChunks.push(part.thinking.trim());
        } else if (part.type === "text" && part.text.trim()) {
          textParts.push(part.text.trim());
        }
      }
    }
    if (textParts.length > 0) {
      decisionText = textParts.join("\n").trim();
    }
  }

  return {
    decisionText,
    thinkingText: thinkingChunks.join("\n\n---\n\n").trim(),
    reasoningTokens,
  };
}

export interface TranscriptSummaryItem {
  id: number;
  kind: string;
  role?: string;
  preview: string;
  head?: number;
}

export class AgenticWorkloadManager {
  readonly agentInstanceId: string;
  readonly accountId: string | undefined;
  readonly relay: RelayClient;
  readonly market: MarketCache;
  private readonly options: AgenticWorkloadManagerOptions;
  private readonly logger: Logger;
  private readonly now: () => number;
  private readonly modelsController: ModelRelayModelsController;

  private storage: Storage | undefined;
  private harness: Harness | undefined;
  private root: Conversation | undefined;
  private controlServer: Server | undefined;
  private controlAddress: { host: string; port: number } | undefined;

  private stopController: AbortController | undefined;
  private sseLoopPromise: Promise<void> | undefined;
  private pollTimer: ReturnType<typeof setTimeout> | undefined;
  private heartbeatTimer: ReturnType<typeof setInterval> | undefined;
  private burstTimer: ReturnType<typeof setTimeout> | undefined;

  private state: AgentStateKind = "starting";
  private lastError: string | undefined;
  private activeModelId: string | undefined;
  private streamPolicy = { timeoutMs: INFERENCE_TIMEOUT_MS, maxRetries: 2 };
  private activeThinkingLevel: ModelThinkingLevel = "off";
  private activeInstructions: string | undefined;
  private activePollIntervalSecs: number = DEFAULT_POLL_INTERVAL_SECS;
  private activeOnDemandCooldownSecs: number = DEFAULT_ON_DEMAND_COOLDOWN_SECS;
  private lastAppliedAgentConfigKey = "";
  private nextPollAtMs: number | undefined;
  private sessionId: string | undefined;

  private turnInFlight = false;
  private currentTurnTools: AgentToolCallSummary[] = [];
  private bufferedDemandEvents: DemandEvent[] = [];
  private pendingDemandWhileBusy: DemandEvent[] = [];
  private lastDemandWakeByModel = new Map<string, { atMs: number; queueDepth: number }>();

  constructor(options: AgenticWorkloadManagerOptions) {
    this.options = options;
    this.accountId = options.accountId;
    this.agentInstanceId = `mr-agent-${randomUUID().slice(0, 8)}`;
    this.logger = options.logger ?? defaultLogger;
    this.now = options.now ?? Date.now;
    this.relay = new RelayClient({
      baseUrl: options.baseUrl,
      apiKey: options.apiKey,
      internalSecret: options.internalSecret,
      accountId: options.accountId,
      fetchImpl: options.fetchImpl,
    });
    this.market = new MarketCache(this.relay, {
      ttlMs: options.marketCacheTtlMs ?? 90_000,
      now: this.now,
    });
    this.modelsController =
      options.modelsController ??
      createModelRelayModels({
        baseUrl: options.baseUrl,
        apiKey: options.apiKey,
        internalSecret: options.internalSecret,
        accountId: options.accountId,
        initialModelId: options.modelIdOverride,
        fetchImpl: options.fetchImpl,
      });
  }

  private get ctx(): Context {
    return this.stopController
      ? withAbortSignal(this.stopController.signal, BACKGROUND_CONTEXT)
      : BACKGROUND_CONTEXT;
  }

  getState(): AgentStateKind {
    return this.state;
  }

  /** Local control server address when `controlPort` was enabled. */
  getControlAddress(): { host: string; port: number } | undefined {
    return this.controlAddress;
  }

  /** Expose the underlying `pi-durable` `Harness` for advanced inspection/tests. */
  getHarness(): Harness | undefined {
    return this.harness;
  }

  /** Expose the everlasting root `Conversation` for tests/CLI. */
  getRootConversation(): Conversation | undefined {
    return this.root;
  }

  /** Deliver a `WorkloadStreamEvent` from an external multiplexed SSE loop (`MultiAccountWorkloadManager`). */
  handleIncomingEvent(event: WorkloadStreamEvent): void {
    this.handleStreamEvent(event);
  }

  /**
   * Open durable PostgreSQL storage, resume the everlasting `pi-durable` session, start SSE
   * demand streaming (if `manageSse !== false`), periodic 2.5m polling, heartbeat reporting,
   * and optional HTTP control server.
   */
  async start(): Promise<void> {
    if (this.harness) {
      throw new Error("AgenticWorkloadManager is already started");
    }

    this.stopController = new AbortController();
    this.state = "starting";

    if (this.options.storage) {
      this.storage = this.options.storage;
    } else if (this.options.pgPool) {
      this.storage = await PostgresStorage.open(this.options.pgPool, {
        namespace: this.options.pgNamespace ?? this.options.accountId ?? "default",
        tablePrefix: this.options.pgTablePrefix,
        ownsPool: false,
      });
    } else if (this.options.databaseUrl) {
      this.storage = await openPostgresStorage(this.options.databaseUrl, {
        namespace: this.options.pgNamespace ?? this.options.accountId ?? "default",
        tablePrefix: this.options.pgTablePrefix,
        ownsPool: true,
      });
    } else {
      throw new Error(
        "PostgreSQL storage requires `databaseUrl` (DATABASE_URL), `pgPool`, or an injected `storage`.",
      );
    }

    const extension = createOrchestratorExtension({
      relay: this.relay,
      market: this.market,
      onToolExecuted: (summary) => {
        this.currentTurnTools.push({
          name: summary.name,
          args_summary: summary.argsSummary,
          ok: summary.ok,
          result_summary: summary.resultSummary,
          duration_ms: summary.durationMs,
        });
      },
    });

    const registry = createRegistry();
    registry.install(extension);

    this.harness = await Harness.open(
      this.storage,
      {
        models: () => this.modelsController.models,
        registry,
        now: this.now,
        settings: () => ({
          extensions: [extension],
          toolExecution: "sequential",
          afterFailedRun: "withdraw",
          stream: {
            ...this.streamPolicy,
            headers: {
              "X-ModelRelay-Internal-Agent": "1",
            },
          },
          retry: {
            enabled: true,
            maxRetries: 2,
            baseDelayMs: 2_000,
          },
        }),
        onReport: (report: Report) => {
          this.logger.warn(`pi-durable report (${report.kind})`, {
            ...(this.accountId ? { accountId: this.accountId } : {}),
            error: report.error instanceof Error ? report.error.message : String(report.error),
          });
        },
      },
      BACKGROUND_CONTEXT,
    );

    this.root = await this.harness.root(BACKGROUND_CONTEXT);
    this.harness.resume();
    await this.pruneLegacyAndExcessNotes();

    const providerState = await this.harness.snapshot(
      ProviderDoc,
      this.root.id,
      BACKGROUND_CONTEXT,
    );
    this.sessionId = providerState?.sessionId ?? `root-${this.root.id}`;

    this.logger.info("Opened everlasting pi-durable session (PostgreSQL)", {
      agentInstanceId: this.agentInstanceId,
      ...(this.accountId ? { accountId: this.accountId } : {}),
      conversationId: this.root.id,
      sessionId: this.sessionId,
      relay: this.relay.originUrl,
    });

    if (this.options.controlPort !== undefined) {
      await this.startControlServer(this.options.controlHost ?? "127.0.0.1", this.options.controlPort);
    }

    if (this.options.manageSse ?? true) {
      this.sseLoopPromise = this.runSseLoop(this.stopController.signal);
    }

    const initialSnap = await this.safeFetchSnapshot();
    if (initialSnap) {
      await this.syncSettingsFromSnapshot(initialSnap);
      if (this.isOrchestrationEnabled(initialSnap.fleet_settings)) {
        if (this.options.pollOnStart ?? true) {
          void this.runTurn({
            kind: "poll",
            intervalSecs: this.activePollIntervalSecs,
            scheduledAtMs: this.now(),
          });
        } else {
          this.state = "idle";
          this.scheduleNextPoll();
        }
      } else {
        this.state = "paused";
        this.nextPollAtMs = undefined;
      }
    } else {
      this.state = "error";
      this.scheduleNextPoll(15);
    }

    await this.postHeartbeat().catch(() => {});

    const hbMs = Math.max(5_000, this.options.heartbeatIntervalMs ?? DEFAULT_HEARTBEAT_INTERVAL_MS);
    this.heartbeatTimer = setInterval(() => {
      void this.postHeartbeat().catch(() => {});
    }, hbMs);
    this.heartbeatTimer.unref?.();
  }

  /** Gracefully stop timers, SSE stream, control HTTP server, and close `pi-durable` Harness. */
  async stop(): Promise<void> {
    if (this.pollTimer) {
      clearTimeout(this.pollTimer);
      this.pollTimer = undefined;
    }
    if (this.burstTimer) {
      clearTimeout(this.burstTimer);
      this.burstTimer = undefined;
    }
    if (this.heartbeatTimer) {
      clearInterval(this.heartbeatTimer);
      this.heartbeatTimer = undefined;
    }

    this.stopController?.abort();

    if (this.controlServer) {
      await new Promise<void>((resolve) => {
        this.controlServer?.close(() => resolve());
      });
      this.controlServer = undefined;
      this.controlAddress = undefined;
    }

    if (this.sseLoopPromise) {
      await this.sseLoopPromise.catch(() => {});
      this.sseLoopPromise = undefined;
    }

    if (this.harness) {
      try {
        await this.harness.close(BACKGROUND_CONTEXT);
      } catch (err) {
        this.logger.warn("Error closing pi-durable harness", {
          ...(this.accountId ? { accountId: this.accountId } : {}),
          error: err instanceof Error ? err.message : String(err),
        });
      }
      this.harness = undefined;
      this.root = undefined;
    }

    this.storage = undefined;
    this.stopController = undefined;
  }

  /** Build the current status report (also posted to `POST .../workload/agent/report`). */
  async buildStatusReport(): Promise<AgentStatusReport> {
    let totalTurns = 0;
    let compactions = 0;
    let recentTurns: AgentTurnSummary[] = [];
    let notes: string[] = [];
    let usage: AgentUsageSummary = {
      input_tokens: 0,
      output_tokens: 0,
      cache_read_tokens: 0,
      cache_write_tokens: 0,
      total_cost_usd: 0,
    };

    if (this.harness && this.root) {
      const [meta, notesDoc, usageState, compactionCount] = await Promise.all([
        this.harness.snapshot(OrchestratorMetaDoc, this.root.id, BACKGROUND_CONTEXT),
        this.harness.snapshot(OrchestratorNotesDoc, this.root.id, BACKGROUND_CONTEXT),
        this.harness.usage(BACKGROUND_CONTEXT),
        this.countCompactionEntries(),
      ]);
      if (meta) {
        totalTurns = meta.totalTurns;
        compactions = Math.max(meta.compactions, compactionCount);
        recentTurns = meta.recentTurns.map((t) => ({ ...t }));
      } else {
        compactions = compactionCount;
      }
      if (notesDoc) {
        notes = notesDoc.notes.map((n) => `[${n.category}] ${n.id}: ${n.text}`);
      }
      usage = sumUsageState(usageState);
    }

    return {
      agent_instance_id: this.agentInstanceId,
      state: this.state,
      ...(this.activeModelId ? { model_id: this.activeModelId } : {}),
      thinking_level: this.activeThinkingLevel,
      ...(this.sessionId ? { session_id: this.sessionId } : {}),
      total_turns: totalTurns,
      compactions,
      ...(this.nextPollAtMs ? { next_poll_at: Math.floor(this.nextPollAtMs / 1000) } : {}),
      last_heartbeat_at: Math.floor(this.now() / 1000),
      ...(this.lastError ? { last_error: this.lastError } : {}),
      usage,
      notes,
      recent_turns: recentTurns,
    };
  }

  /** Read a compact view of the everlasting append-only transcript (newest first). */
  async readTranscript(limit = 40): Promise<{
    session_id?: string;
    active_context_messages: number;
    entries: TranscriptSummaryItem[];
  }> {
    if (!this.root) {
      return { session_id: this.sessionId, active_context_messages: 0, entries: [] };
    }
    const [page, contextView] = await Promise.all([
      this.root.entries(
        { order: "descending" },
        Math.max(1, Math.min(200, limit)),
        undefined,
        BACKGROUND_CONTEXT,
      ),
      this.root.context(BACKGROUND_CONTEXT),
    ]);
    const entries: TranscriptSummaryItem[] = page.items.map((e) => {
      let role: string | undefined;
      let preview = "";
      if (e.model && e.model.length > 0) {
        const first = e.model[0];
        if (first) {
          role = first.role;
          if (typeof first.content === "string") {
            preview = first.content;
          } else if (Array.isArray(first.content)) {
            preview = first.content
              .map((part) => {
                if (part.type === "text") return part.text;
                if (part.type === "toolCall") return `[toolCall:${part.name}]`;
                if (part.type === "thinking") return `[thinking:${part.thinking.slice(0, 60)}]`;
                return `[${part.type}]`;
              })
              .join(" ");
          }
        }
      }
      if (!preview && e.data !== undefined) {
        preview = JSON.stringify(e.data);
      }
      return {
        id: e.id,
        kind: e.kind,
        ...(role ? { role } : {}),
        preview: preview.replace(/\s+/g, " ").trim().slice(0, 280),
        ...(e.head !== undefined ? { head: e.head } : {}),
      };
    });
    return {
      session_id: this.sessionId,
      active_context_messages: contextView.messages.length,
      entries,
    };
  }

  /** Run an immediate orchestration turn (used by periodic timer, on-demand SSE, manual trigger, and tests). */
  async runTurn(trigger: TriggerContext): Promise<AgentTurnSummary | undefined> {
    if (!this.harness || !this.root) {
      throw new Error("AgenticWorkloadManager is not started");
    }
    if (this.turnInFlight) {
      if (trigger.kind === "on_demand") {
        this.pendingDemandWhileBusy.push(...trigger.events);
      }
      return undefined;
    }

    this.turnInFlight = true;
    this.currentTurnTools = [];
    const startedAt = Math.floor(this.now() / 1000);
    const turnId = `turn-${randomUUID().slice(0, 8)}`;

    if (this.pollTimer) {
      clearTimeout(this.pollTimer);
      this.pollTimer = undefined;
    }

    let summary: AgentTurnSummary | undefined;

    try {
      const snapshot = await this.relay.getWorkloadSnapshot(this.ctx.abortSignal);
      await this.syncSettingsFromSnapshot(snapshot);

      if (!this.isOrchestrationEnabled(snapshot.fleet_settings) && trigger.kind !== "manual") {
        this.state = "paused";
        this.nextPollAtMs = undefined;
        this.lastError = undefined;
        await this.postHeartbeat().catch(() => {});
        return undefined;
      }

      if (!this.activeModelId) {
        this.state = "paused";
        this.lastError =
          "No ModelRelay model selected for the agentic workload manager. Pick a model in Dashboard -> Orchestrator.";
        this.logger.warn(this.lastError, this.accountId ? { accountId: this.accountId } : undefined);
        this.scheduleNextPoll();
        await this.postHeartbeat().catch(() => {});
        return undefined;
      }

      this.state = "thinking";
      this.lastError = undefined;
      await this.postHeartbeat().catch(() => {});

      const focusModels =
        trigger.kind === "on_demand"
          ? [...new Set(trigger.events.map((e) => e.model_id))]
          : undefined;
      const marketQuotes = await this.market.getSnapshotsForModels(snapshot.virtual_models, {
        focusModelIds: focusModels,
        refreshOnlyFocus: trigger.kind === "on_demand",
        signal: this.ctx.abortSignal,
      });

      const [metaBefore, notesBeforeDoc, ledgerBefore] = await Promise.all([
        this.harness.snapshot(OrchestratorMetaDoc, this.root.id, BACKGROUND_CONTEXT),
        this.harness.snapshot(OrchestratorNotesDoc, this.root.id, BACKGROUND_CONTEXT),
        this.inspectEntryLedger(),
      ]);
      const notesBefore = notesBeforeDoc?.notes ?? [];
      const instructionsHash = hashOperatorInstructions(this.activeInstructions);
      const notesBeforeHash = hashNotes(notesBefore);

      let anchors: BriefingAnchorContext | undefined;
      const prevCompactionId = metaBefore?.lastAnchoredCompactionId;
      const pendingPruneNotice = metaBefore?.pendingNotesPruneNotice;
      const isInitialOrMigration = prevCompactionId === undefined;
      const isPostCompaction =
        !isInitialOrMigration && ledgerBefore.latestCompactionId !== prevCompactionId;
      if (isInitialOrMigration || isPostCompaction) {
        const hasInstructions = Boolean(this.activeInstructions?.trim());
        const hasNotes = notesBefore.length > 0;
        if (hasInstructions || hasNotes || pendingPruneNotice) {
          anchors = {
            reason: isPostCompaction ? "post_compaction" : "initial",
            operatorInstructions: this.activeInstructions,
            includeOperatorInstructions: hasInstructions,
            notes: notesBefore,
            includeNotes: hasNotes,
            ...(pendingPruneNotice ? { pruneNotice: pendingPruneNotice } : {}),
          };
        }
      } else {
        const instructionsChanged =
          instructionsHash !== (metaBefore?.lastAnchoredInstructionsHash ?? "");
        const notesChanged = notesBeforeHash !== (metaBefore?.lastAnchoredNotesHash ?? "");
        if (instructionsChanged || notesChanged || pendingPruneNotice) {
          anchors = {
            reason: "updated",
            operatorInstructions: this.activeInstructions,
            includeOperatorInstructions: instructionsChanged,
            notes: notesBefore,
            includeNotes: (notesChanged || Boolean(pendingPruneNotice)) && notesBefore.length > 0,
            ...(pendingPruneNotice ? { pruneNotice: pendingPruneNotice } : {}),
          };
        }
      }

      const briefing = formatWorkloadBriefing(snapshot, marketQuotes, trigger, anchors);
      const usageBefore = sumUsageState(await this.harness.usage(BACKGROUND_CONTEXT));

      this.logger.info("Starting orchestration turn", {
        ...(this.accountId ? { accountId: this.accountId } : {}),
        turnId,
        trigger: trigger.kind,
        model: this.activeModelId,
        thinking: this.activeThinkingLevel,
        briefingBytes: briefing.length,
        ...(anchors ? { anchorReason: anchors.reason } : {}),
      });

      const submission = await this.root.submit(
        {
          type: "input",
          content: briefing,
          requestId: turnId,
          whenBusy: "followUp",
        },
        this.ctx,
      );

      const settled = await submission.wait(this.ctx);
      const usageAfter = sumUsageState(await this.harness.usage(BACKGROUND_CONTEXT));
      const finishedAt = Math.floor(this.now() / 1000);

      let decisionSummary = "";
      let thinkingSummary: string | undefined;
      let reasoningTokens = 0;
      let errorText: string | undefined;

      if (settled.status === "done") {
        const page = await this.root.entries(
          {
            minEntryId: (ledgerBefore.latestEntryId + 1) as typeof settled.answer,
            maxEntryId: settled.answer,
            order: "ascending",
          },
          100,
          undefined,
          BACKGROUND_CONTEXT,
        );
        const extracted = extractTurnAssistantDetails(page.items);
        decisionSummary = extracted.decisionText;
        if (extracted.thinkingText) {
          thinkingSummary = extracted.thinkingText.slice(0, 1200);
        }
        reasoningTokens = extracted.reasoningTokens;
        if (!decisionSummary) {
          decisionSummary =
            this.currentTurnTools.length > 0
              ? `Executed ${this.currentTurnTools.length} tool call(s).`
              : "No changes required.";
        }
      } else {
        errorText = `Turn ended unanswered (${settled.reason})${
          settled.detail ? `: ${JSON.stringify(settled.detail)}` : ""
        }`;
        decisionSummary = errorText;
        this.lastError = errorText;
      }

      const providerState = await this.harness.snapshot(
        ProviderDoc,
        this.root.id,
        BACKGROUND_CONTEXT,
      );
      if (providerState?.sessionId) {
        this.sessionId = providerState.sessionId;
      }

      const triggerSummary =
        trigger.kind === "on_demand"
          ? `Demand for ${[...new Set(trigger.events.map((e) => e.model_id))].join(", ")} (${trigger.events[0]?.kind ?? "demand"})`
          : trigger.kind === "manual"
            ? trigger.reason
            : `Periodic ${this.activePollIntervalSecs}s check`;

      summary = {
        turn_id: turnId,
        started_at: startedAt,
        finished_at: finishedAt,
        trigger_kind: trigger.kind,
        trigger_summary: triggerSummary,
        model_id: this.activeModelId,
        tool_calls: [...this.currentTurnTools],
        decision_summary: decisionSummary.slice(0, 1200),
        ...(thinkingSummary ? { thinking_summary: thinkingSummary } : {}),
        ...(errorText ? { error: errorText } : {}),
        input_tokens: Math.max(0, usageAfter.input_tokens - usageBefore.input_tokens),
        output_tokens: Math.max(0, usageAfter.output_tokens - usageBefore.output_tokens),
        cache_read_tokens: Math.max(0, usageAfter.cache_read_tokens - usageBefore.cache_read_tokens),
        ...(reasoningTokens > 0 ? { reasoning_tokens: reasoningTokens } : {}),
      };

      const [notesAfterDoc, ledgerAfter] = await Promise.all([
        this.harness.snapshot(OrchestratorNotesDoc, this.root.id, BACKGROUND_CONTEXT),
        this.inspectEntryLedger(),
      ]);
      const notesAfterHash = hashNotes(notesAfterDoc?.notes ?? []);
      await this.root.commit(async (tx) => {
        const meta = await tx.doc(OrchestratorMetaDoc, this.root!.id);
        meta.totalTurns += 1;
        meta.compactions = Math.max(meta.compactions, ledgerAfter.compactionCount);
        meta.lastAnchoredCompactionId = ledgerBefore.latestCompactionId;
        meta.lastAnchoredInstructionsHash = instructionsHash;
        meta.lastAnchoredNotesHash = notesAfterHash;
        if (meta.pendingNotesPruneNotice) {
          delete meta.pendingNotesPruneNotice;
        }
        meta.recentTurns.unshift(summary!);
        if (meta.recentTurns.length > MAX_RECENT_TURNS) {
          meta.recentTurns.length = MAX_RECENT_TURNS;
        }
      }, BACKGROUND_CONTEXT);

      this.state = errorText ? "error" : "idle";
      this.logger.info("Finished orchestration turn", {
        ...(this.accountId ? { accountId: this.accountId } : {}),
        turnId,
        trigger: trigger.kind,
        tools: summary.tool_calls.length,
        inTokens: summary.input_tokens,
        outTokens: summary.output_tokens,
        cacheRead: summary.cache_read_tokens,
        error: errorText,
      });
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      this.lastError = message;
      this.state = "error";
      this.logger.error("Orchestration turn failed", {
        ...(this.accountId ? { accountId: this.accountId } : {}),
        turnId,
        error: message,
      });
    } finally {
      this.turnInFlight = false;
      this.currentTurnTools = [];

      if (this.pendingDemandWhileBusy.length > 0 && !this.stopController?.signal.aborted) {
        const queued = this.pendingDemandWhileBusy.splice(0);
        void this.runTurn({ kind: "on_demand", events: queued });
      } else if (!this.stopController?.signal.aborted) {
        if (this.state !== "paused") {
          this.scheduleNextPoll();
        }
        await this.postHeartbeat().catch(() => {});
      }
    }

    return summary;
  }

  /** Manually compact the everlasting `pi-durable` session (append-only summary entry). */
  async compactSession(instructions?: string): Promise<{ compacted: boolean; entryId?: number }> {
    if (!this.harness || !this.root) {
      throw new Error("AgenticWorkloadManager is not started");
    }
    const notesDoc = await this.harness.snapshot(
      OrchestratorNotesDoc,
      this.root.id,
      BACKGROUND_CONTEXT,
    );
    const parts = [DEFAULT_COMPACTION_GUIDANCE];
    if (this.activeInstructions?.trim()) {
      parts.push(`\nActive operator policy to preserve:\n${this.activeInstructions.trim()}`);
    }
    if (notesDoc && notesDoc.notes.length > 0) {
      const renderedNotes = notesDoc.notes
        .map((n) => `- [${n.category}] (${n.id}): ${n.text}`)
        .join("\n");
      parts.push(`\nDurable operational notes already saved in PostgreSQL:\n${renderedNotes}`);
    }
    if (instructions?.trim()) {
      parts.push(`\nAdditional operator compaction focus:\n${instructions.trim()}`);
    }
    const mergedInstructions = parts.join("\n");

    const taskId = await this.root.compact(mergedInstructions, this.ctx);
    const settled = await this.harness.waitForTask(taskId, this.ctx);
    const ledger = await this.inspectEntryLedger();
    await this.root.commit(async (tx) => {
      const meta = await tx.doc(OrchestratorMetaDoc, this.root!.id);
      meta.compactions = Math.max(meta.compactions, ledger.compactionCount);
    }, BACKGROUND_CONTEXT);

    await this.postHeartbeat().catch(() => {});

    if (settled.state.outcome.status === "completed") {
      const res = settled.state.outcome.result;
      return {
        compacted: Boolean(res.entryId || res.submissionId),
        ...(res.entryId !== undefined ? { entryId: res.entryId } : {}),
      };
    }
    if (settled.state.outcome.status === "failed") {
      throw new Error(`Compaction failed: ${settled.state.outcome.error.message}`);
    }
    return { compacted: false };
  }

  /**
   * One-time durable-note hygiene pass (and startup cap enforcement):
   * prunes self-authored "hold idle GPUs forever / never trim" policy notes,
   * clamps oversized note text to `MAX_NOTE_TEXT_CHARS`, and enforces
   * `MAX_ORCHESTRATOR_NOTES` atomically via `pi-durable` `root.commit`.
   */
  private async pruneLegacyAndExcessNotes(): Promise<void> {
    if (!this.harness || !this.root) return;
    const [metaSnap, notesSnap] = await Promise.all([
      this.harness.snapshot(OrchestratorMetaDoc, this.root.id, BACKGROUND_CONTEXT),
      this.harness.snapshot(OrchestratorNotesDoc, this.root.id, BACKGROUND_CONTEXT),
    ]);
    const currentNotes = notesSnap?.notes ?? [];
    const needsMigration = (metaSnap?.notesPrunedVersion ?? 0) < NOTES_HYGIENE_VERSION;
    const exceedsCap =
      currentNotes.length > MAX_ORCHESTRATOR_NOTES ||
      currentNotes.some((n) => n.text.trim().length > 320);
    if (!needsMigration && !exceedsCap) {
      return;
    }

    const result = await this.root.commit(async (tx) => {
      const notesDoc = await tx.doc(OrchestratorNotesDoc, this.root!.id);
      const metaDoc = await tx.doc(OrchestratorMetaDoc, this.root!.id);
      const beforeCount = notesDoc.notes.length;

      const removedPolicyIds: string[] = [];
      let kept: OrchestratorNote[] = [];
      for (const n of notesDoc.notes) {
        if (needsMigration && isStaleHoldPolicyNote(n)) {
          removedPolicyIds.push(n.id);
          continue;
        }
        kept.push({
          ...n,
          text: clampNoteText(n.text),
        });
      }

      if (kept.length > MAX_ORCHESTRATOR_NOTES) {
        kept.sort((a, b) => a.updatedAt - b.updatedAt);
        kept = kept.slice(kept.length - MAX_ORCHESTRATOR_NOTES);
      }

      notesDoc.notes.splice(0, notesDoc.notes.length, ...kept);
      metaDoc.notesPrunedVersion = NOTES_HYGIENE_VERSION;
      if (removedPolicyIds.length > 0) {
        metaDoc.pendingNotesPruneNotice =
          `Pruned ${removedPolicyIds.length} disallowed policy/boycott note(s) and capped durable memory to ${MAX_ORCHESTRATOR_NOTES} factual notes (${kept.length} kept). Always launch cold virtual models with queued/arriving demand (and retry on a fresh host after boot failures) — never boycott a model because boot time exceeds a single client's timeout; and continue winding down idle instances/spares per idle_timeout_secs.`;
      }
      return { beforeCount, afterCount: kept.length, removedPolicyIds };
    }, BACKGROUND_CONTEXT);

    if (result.removedPolicyIds.length > 0 || result.beforeCount !== result.afterCount) {
      this.logger.info("Pruned stale/excess orchestrator durable notes", {
        ...(this.accountId ? { accountId: this.accountId } : {}),
        beforeCount: result.beforeCount,
        afterCount: result.afterCount,
        removedPolicyCount: result.removedPolicyIds.length,
        removedPolicyIds: result.removedPolicyIds,
      });
    }
  }

  private async inspectEntryLedger(): Promise<{
    latestEntryId: number;
    latestCompactionId: number;
    compactionCount: number;
  }> {
    if (!this.root) {
      return { latestEntryId: 0, latestCompactionId: 0, compactionCount: 0 };
    }
    let latestEntryId = 0;
    let latestCompactionId = 0;
    let compactionCount = 0;
    let cursor: Record<string, any> | undefined;
    for (let pages = 0; pages < 20; pages++) {
      const page = await this.root.entries({ order: "descending" }, 100, cursor, BACKGROUND_CONTEXT);
      for (const entry of page.items) {
        if (latestEntryId === 0) {
          latestEntryId = entry.id;
        }
        if (CompactionEntry.is(entry)) {
          compactionCount += 1;
          if (latestCompactionId === 0) {
            latestCompactionId = entry.id;
          }
        }
      }
      if (!page.next) break;
      cursor = page.next as Record<string, any>;
    }
    return { latestEntryId, latestCompactionId, compactionCount };
  }

  private async countCompactionEntries(): Promise<number> {
    return (await this.inspectEntryLedger()).compactionCount;
  }

  private isOrchestrationEnabled(settings: FleetSettings): boolean {
    if (this.options.forceActive) return true;
    return settings.orchestrator_mode === "agentic";
  }

  private async safeFetchSnapshot(): Promise<WorkloadSnapshot | undefined> {
    try {
      return await this.relay.getWorkloadSnapshot(this.ctx.abortSignal);
    } catch (err) {
      this.lastError = err instanceof Error ? err.message : String(err);
      this.logger.warn("Failed to fetch workload snapshot from ModelRelay", {
        ...(this.accountId ? { accountId: this.accountId } : {}),
        error: this.lastError,
      });
      return undefined;
    }
  }

  private async syncSettingsFromSnapshot(snapshot: WorkloadSnapshot): Promise<void> {
    const cfg = snapshot.fleet_settings.agentic;
    this.activePollIntervalSecs = Math.max(
      15,
      this.options.pollIntervalSecsOverride ?? cfg?.poll_interval_secs ?? DEFAULT_POLL_INTERVAL_SECS,
    );
    this.activeOnDemandCooldownSecs = Math.max(
      1,
      this.options.onDemandCooldownSecsOverride ??
        cfg?.on_demand_cooldown_secs ??
        DEFAULT_ON_DEMAND_COOLDOWN_SECS,
    );

    const serverInstructions = cfg?.instructions?.trim();
    const overrideInstructions = this.options.instructionsOverride?.trim();
    this.activeInstructions =
      [serverInstructions, overrideInstructions].filter(Boolean).join("\n\n") || undefined;

    const desiredModelId =
      this.options.modelIdOverride?.trim() || cfg?.model_id?.trim() || undefined;
    const desiredThinking = normalizeThinkingLevel(
      this.options.thinkingLevelOverride ?? cfg?.thinking_level,
    );

    let relayModels = undefined;
    try {
      relayModels = await this.relay.getModels(this.ctx.abortSignal);
    } catch {
      // Fall back to snapshot catalog + existing provider descriptors.
    }

    const resolvedModel = this.modelsController.syncModels({
      pinnedModelId: desiredModelId,
      relayModels,
      catalogEntries: snapshot.model_catalog,
    });

    this.activeModelId = desiredModelId;
    this.streamPolicy = agentStreamPolicy(desiredModelId, snapshot);
    this.activeThinkingLevel = desiredThinking;

    if (!this.root || !desiredModelId) {
      return;
    }

    const compactionPolicy: CompactionPolicy = {
      ...computeCompactionPolicy(resolvedModel?.contextWindow ?? 65_536),
      ...this.options.compactionOverride,
    };
    const maxTurns = this.options.maxTurnsPerRun ?? DEFAULT_MAX_TOOL_ROUNDS;
    const configKey = JSON.stringify({
      modelId: desiredModelId,
      thinking: desiredThinking,
      compaction: compactionPolicy,
      maxTurns,
    });

    if (configKey !== this.lastAppliedAgentConfigKey) {
      await this.root.configure(
        {
          model: { provider: MODELRELAY_PROVIDER_ID, modelId: desiredModelId },
          thinkingLevel: desiredThinking,
          maxTurns,
          compaction: compactionPolicy,
        },
        BACKGROUND_CONTEXT,
      );
      this.lastAppliedAgentConfigKey = configKey;
      this.logger.info("Configured everlasting pi-durable conversation", {
        ...(this.accountId ? { accountId: this.accountId } : {}),
        model: desiredModelId,
        thinkingLevel: desiredThinking,
        contextWindow: resolvedModel?.contextWindow,
        compaction: compactionPolicy,
      });
    }
  }

  private scheduleNextPoll(delaySecsOverride?: number): void {
    if (this.pollTimer) {
      clearTimeout(this.pollTimer);
      this.pollTimer = undefined;
    }
    if (this.stopController?.signal.aborted) {
      this.nextPollAtMs = undefined;
      return;
    }
    const delaySecs = delaySecsOverride ?? this.activePollIntervalSecs;
    const delayMs = Math.max(1_000, delaySecs * 1_000);
    this.nextPollAtMs = this.now() + delayMs;
    this.pollTimer = setTimeout(() => {
      this.pollTimer = undefined;
      void this.runTurn({
        kind: "poll",
        intervalSecs: this.activePollIntervalSecs,
        scheduledAtMs: this.now(),
      });
    }, delayMs);
    this.pollTimer.unref?.();
  }

  private handleStreamEvent(event: WorkloadStreamEvent): void {
    if (event.type === "demand") {
      this.enqueueDemandEvent(event);
    } else if (event.type === "manual_trigger") {
      this.logger.info("Received manual trigger from ModelRelay", {
        ...(this.accountId ? { accountId: this.accountId } : {}),
        reason: event.reason,
      });
      void this.runTurn({ kind: "manual", reason: event.reason });
    } else if (event.type === "compact_requested") {
      this.logger.info("Received manual compaction request from ModelRelay", {
        ...(this.accountId ? { accountId: this.accountId } : {}),
      });
      void this.compactSession(event.instructions).catch((err) => {
        this.logger.error("Manual compaction failed", {
          ...(this.accountId ? { accountId: this.accountId } : {}),
          error: err instanceof Error ? err.message : String(err),
        });
      });
    } else if (event.type === "settings_changed") {
      this.logger.info("Orchestrator settings changed on server", {
        ...(this.accountId ? { accountId: this.accountId } : {}),
        mode: event.orchestrator_mode,
      });
      void this.handleSettingsChanged();
    }
  }

  private async handleSettingsChanged(): Promise<void> {
    const snap = await this.safeFetchSnapshot();
    if (!snap) return;
    const prevPollSecs = this.activePollIntervalSecs;
    await this.syncSettingsFromSnapshot(snap);
    if (this.isOrchestrationEnabled(snap.fleet_settings)) {
      if (this.state === "paused") {
        this.state = "idle";
        void this.runTurn({
          kind: "manual",
          reason: "Orchestrator switched to agentic mode / settings updated",
        });
      } else {
        if (this.activePollIntervalSecs !== prevPollSecs && !this.turnInFlight) {
          this.scheduleNextPoll();
        }
        await this.postHeartbeat().catch(() => {});
      }
    } else {
      if (this.pollTimer) {
        clearTimeout(this.pollTimer);
        this.pollTimer = undefined;
      }
      this.nextPollAtMs = undefined;
      this.state = "paused";
      this.lastError = undefined;
      await this.postHeartbeat().catch(() => {});
    }
  }

  private enqueueDemandEvent(event: DemandEvent): void {
    if (this.state === "paused" && !this.options.forceActive) {
      return;
    }

    const nowMs = this.now();
    const cooldownMs = this.activeOnDemandCooldownSecs * 1_000;
    const prev = this.lastDemandWakeByModel.get(event.model_id);
    if (
      prev &&
      nowMs - prev.atMs < cooldownMs &&
      event.queue_depth_for_model < Math.max(2, prev.queueDepth * 2)
    ) {
      return;
    }

    this.bufferedDemandEvents.push(event);

    if (this.turnInFlight) {
      this.pendingDemandWhileBusy.push(...this.bufferedDemandEvents.splice(0));
      return;
    }

    if (!this.burstTimer) {
      const coalesceMs = Math.max(0, this.options.burstCoalesceMs ?? DEFAULT_BURST_COALESCE_MS);
      this.burstTimer = setTimeout(() => {
        this.burstTimer = undefined;
        const events = this.bufferedDemandEvents.splice(0);
        if (events.length === 0) return;
        const wakeMs = this.now();
        for (const ev of events) {
          this.lastDemandWakeByModel.set(ev.model_id, {
            atMs: wakeMs,
            queueDepth: ev.queue_depth_for_model,
          });
        }
        void this.runTurn({ kind: "on_demand", events });
      }, coalesceMs);
      this.burstTimer.unref?.();
    }
  }

  private async runSseLoop(signal: AbortSignal): Promise<void> {
    let backoffMs = 1_000;
    while (!signal.aborted) {
      try {
        for await (const event of this.relay.streamWorkloadEvents(signal)) {
          backoffMs = 1_000;
          this.handleStreamEvent(event);
        }
      } catch (err) {
        if (signal.aborted) break;
        this.logger.warn("Workload SSE stream disconnected; reconnecting", {
          backoffMs,
          error: err instanceof Error ? err.message : String(err),
        });
      }
      if (signal.aborted) break;
      await sleepAbortable(backoffMs, signal);
      backoffMs = Math.min(30_000, backoffMs * 2);
    }
  }

  private async postHeartbeat(): Promise<void> {
    const report = await this.buildStatusReport();
    await this.relay.postAgentReport(report, this.ctx.abortSignal);
  }

  private async startControlServer(host: string, port: number): Promise<void> {
    const server = createServer((req, res) => {
      void this.handleControlRequest(req, res);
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
      this.controlAddress = { host: addr.address, port: addr.port };
      this.logger.info("Local control HTTP server listening", this.controlAddress);
    }
    this.controlServer = server;
  }

  private async handleControlRequest(req: IncomingMessage, res: ServerResponse): Promise<void> {
    const method = req.method ?? "GET";
    const parsedUrl = new URL(req.url ?? "/", "http://127.0.0.1");
    const pathname = parsedUrl.pathname;

    const sendJson = (status: number, body: unknown) => {
      res.writeHead(status, { "Content-Type": "application/json" });
      res.end(JSON.stringify(body));
    };

    try {
      if (method === "GET" && (pathname === "/health" || pathname === "/healthz")) {
        sendJson(200, { ok: true, agent_instance_id: this.agentInstanceId, state: this.state });
        return;
      }
      if (method === "GET" && pathname === "/status") {
        sendJson(200, await this.buildStatusReport());
        return;
      }
      if (method === "GET" && pathname === "/transcript") {
        const limit = Number(parsedUrl.searchParams.get("limit") ?? 40);
        sendJson(200, await this.readTranscript(Number.isFinite(limit) ? limit : 40));
        return;
      }
      if (method === "POST" && pathname === "/trigger") {
        const body = await readJsonBody(req);
        const reason =
          typeof body?.reason === "string" && body.reason.trim()
            ? body.reason.trim()
            : "local control API trigger";
        const result = await this.runTurn({ kind: "manual", reason });
        sendJson(200, { ok: true, turn: result ?? null });
        return;
      }
      if (method === "POST" && pathname === "/compact") {
        const body = await readJsonBody(req);
        const instructions =
          typeof body?.instructions === "string" ? body.instructions : undefined;
        const result = await this.compactSession(instructions);
        sendJson(200, { ok: true, ...result });
        return;
      }
      sendJson(404, { error: "not_found" });
    } catch (err) {
      sendJson(500, { error: err instanceof Error ? err.message : String(err) });
    }
  }
}

async function readJsonBody(req: IncomingMessage): Promise<Record<string, unknown> | undefined> {
  const chunks: Buffer[] = [];
  for await (const chunk of req) {
    chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : chunk);
  }
  const raw = Buffer.concat(chunks).toString("utf8").trim();
  if (!raw) return undefined;
  return JSON.parse(raw) as Record<string, unknown>;
}

export function sleepAbortable(ms: number, signal: AbortSignal): Promise<void> {
  if (signal.aborted) return Promise.resolve();
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    const onAbort = () => {
      clearTimeout(timer);
      resolve();
    };
    signal.addEventListener("abort", onAbort, { once: true });
  });
}
