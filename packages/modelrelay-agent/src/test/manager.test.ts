import assert from "node:assert/strict";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import { afterEach, describe, it } from "node:test";
import { PGlite } from "@electric-sql/pglite";
import { AgenticWorkloadManager, agentStreamPolicy } from "../manager.js";
import { MultiAccountWorkloadManager } from "../multi-manager.js";
import { INTERNAL_AGENT_HEADER } from "../relay-client.js";
import type {
  AgentStatusReport,
  DemandEvent,
  FleetSettings,
  InstanceView,
  LaunchInstanceRequest,
  WorkloadSnapshot,
  WorkloadStreamEvent,
} from "../types.js";
import { pgliteAdapter } from "./pglite-helper.js";

interface ChatRequestLog {
  path: string;
  headers: Record<string, string | string[] | undefined>;
  body: {
    model: string;
    messages: Array<{ role: string; content: unknown; tool_calls?: unknown[] }>;
    tools?: unknown[];
  };
}

interface MockTurnScript {
  thinking?: string;
  toolCalls?: Array<{ id: string; name: string; arguments: Record<string, unknown> }>;
  text?: string;
}

class MockRelayServer {
  private server: Server | undefined;
  private sseClients = new Set<ServerResponse>();
  baseUrl = "";
  readonly internalSecret = "test-internal-secret";
  settingsByAccount = new Map<string, FleetSettings>();
  liveInstances: InstanceView[] = [];
  launchedRequests: Array<{ accountId: string; body: LaunchInstanceRequest }> = [];
  drainedInstances: Array<{ id: string; reason?: string }> = [];
  reallocatedInstances: Array<{ id: string; model_id: string; allow_reimage?: boolean; reason?: string }> = [];
  parkedInstances: Array<{ id: string; reason?: string }> = [];
  statusReports: Array<{ accountId: string; report: AgentStatusReport }> = [];
  daemonHeartbeats = 0;
  chatRequests: ChatRequestLog[] = [];
  chatScript: MockTurnScript[] = [];
  offerCount = 1;

  constructor(defaultSettings?: Partial<FleetSettings>) {
    this.settingsByAccount.set("acct-test", {
      enabled: true,
      max_instances: 4,
      max_hourly_usd: 10.0,
      max_instance_hourly_usd: 4.0,
      orchestrator_mode: "agentic",
      agentic: {
        model_id: "local-brain",
        thinking_level: "off",
        poll_interval_secs: 150,
        on_demand_cooldown_secs: 15,
        instructions: "Prefer RunPod over Vast when prices are within 20%.",
        auto_bootstrap_agent_model: true,
      },
      ...defaultSettings,
    });
  }

  get settings(): FleetSettings {
    return this.settingsByAccount.get("acct-test")!;
  }

  set settings(next: FleetSettings) {
    this.settingsByAccount.set("acct-test", next);
  }

  async start(): Promise<void> {
    this.server = createServer((req, res) => {
      void this.handle(req, res);
    });
    await new Promise<void>((resolve, reject) => {
      this.server!.once("error", reject);
      this.server!.listen(0, "127.0.0.1", () => {
        this.server!.off("error", reject);
        resolve();
      });
    });
    const addr = this.server.address();
    assert.ok(addr && typeof addr === "object");
    this.baseUrl = `http://127.0.0.1:${addr.port}`;
  }

  async stop(): Promise<void> {
    for (const res of this.sseClients) {
      res.end();
    }
    this.sseClients.clear();
    if (this.server) {
      await new Promise<void>((resolve) => this.server!.close(() => resolve()));
      this.server = undefined;
    }
  }

  emitEvent(event: WorkloadStreamEvent): void {
    const payload = `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`;
    for (const res of this.sseClients) {
      res.write(payload);
    }
  }

  buildSnapshot(accountId: string): WorkloadSnapshot {
    const nowUnix = Math.floor(Date.now() / 1000);
    const settings = this.settingsByAccount.get(accountId) ?? this.settings;
    return {
      account_id: accountId,
      timestamp_unix: nowUnix,
      timestamp_ms: nowUnix * 1000,
      uptime_secs: 600,
      fleet_health: { enabled: true },
      fleet_settings: settings,
      system_windows: [
        {
          window_secs: 150,
          queue_depth: {
            count: 150,
            current: 1,
            min: 0,
            avg: 0.4,
            max: 2,
            stdev: 0.6,
            p50: 0,
            p95: 2,
          },
          wait_time_ms: {
            count: 2,
            current: 1500,
            min: 500,
            avg: 1000,
            max: 1500,
            stdev: 500,
            p50: 1000,
            p95: 1500,
          },
          arrived: 4,
          dispatched_immediately: 2,
          queued: 2,
          completed: 3,
          timed_out: 0,
          failed: 0,
          cancelled: 0,
          rejected_no_workers: 0,
          rejected_queue_full: 0,
          requests_per_min: 1.6,
        },
      ],
      model_queues: [
        {
          model_id: "acme/chat",
          queued_now: 1,
          oldest_wait_ms: 1500,
          soonest_deadline_remaining_ms: 898_500,
          in_flight: 0,
          total_slots: 0,
          ready_workers: 0,
          last_request_at: nowUnix - 1,
          windows: [],
        },
      ],
      model_catalog: [
        {
          model_id: "local-brain",
          kind: "real",
          state: "ready",
          ready_workers: 1,
          total_slots: 4,
          in_flight: 0,
          context_window: 32768,
          reasoning: false,
        },
        {
          model_id: "acme/chat",
          kind: "virtual",
          state: this.liveInstances.length > 0 ? "starting" : "cold",
          ready_workers: 0,
          total_slots: 0,
          in_flight: 0,
          context_window: 32768,
        },
        {
          model_id: "unified-smart-pool",
          kind: "grouped",
          state: "ready",
          ready_workers: 1,
          total_slots: 4,
          in_flight: 0,
          pool_targets: ["local-brain", "acme/chat"],
          context_window: 32768,
        },
      ],
      workers: [
        {
          worker_id: "w-local",
          worker_name: "mac-studio",
          provider: "llama_cpp",
          models: ["local-brain"],
          in_flight: 0,
          max_concurrent: 4,
          is_draining: false,
          avg_ttft_ms: 85,
          warm_prefix_count: 5,
          consecutive_errors: 0,
        },
      ],
      virtual_models: [
        {
          model_id: "acme/chat",
          runtime: "vllm",
          source: "Qwen/Qwen2.5-7B-Instruct",
          constraints: {
            gpu_count: 1,
            min_vram_gb: 24,
            min_cpu_cores: 4,
            min_ram_gb: 16,
            disk_gb: 80,
            max_hourly_usd: 1.5,
            clouds: ["runpod", "vast"],
          },
          scaling: {
            min_instances: 0,
            max_instances: 3,
            idle_timeout_secs: 600,
            max_concurrency: 4,
            cold_start_timeout_secs: 900,
            boot_timeout_secs: 2400,
            hedge_after_secs: 420,
          },
          enabled: true,
          account_id: accountId,
          created_at: nowUnix - 3600,
          updated_at: nowUnix - 3600,
          status: {
            state: this.liveInstances.length > 0 ? "starting" : "cold",
            instances_ready: 0,
            instances_starting: this.liveInstances.length,
            queued_requests: 1,
            in_flight_requests: 0,
          },
        },
      ],
      live_instances: this.liveInstances,
      recent_instances: [],
      spend: {
        today_usd: 0.5,
        last_7d_usd: 2.0,
        last_30d_usd: 5.0,
        total_usd: 5.0,
        current_hourly_usd: this.liveInstances.reduce((a, i) => a + i.hourly_usd, 0),
        active_instances: this.liveInstances.length,
        total_launches: this.launchedRequests.length,
        failed_launches: 0,
        by_cloud: [],
        by_model: [],
        daily: [],
      },
      credentials: [
        { provider: "runpod", title: "RunPod", configured: true, enabled: true },
        { provider: "vast", title: "Vast.ai", configured: true, enabled: true },
      ],
      recent_events: [],
      host_cooldowns: [],
      cloud_strikes: [],
      model_notes: [],
      routing: {
        config: {
          default_policy: {
            strategy: "prefix_aware",
            spillover_mode: "spill_on_busy",
            min_prefix_bytes: 512,
            prefix_ttl_secs: 1800,
            prefix_aware_queue: true,
            respect_context_window: true,
            prefer_loaded_models: true,
            allow_client_overrides: true,
            worker_priority: [],
            sticky_after_overflow: true,
          },
          model_overrides: {},
          groups: [],
          expose_debug_headers: false,
        },
        live_models: [],
        workers: [],
        telemetry: {
          total_routed: 10,
          prefix_hits: 7,
          session_hits: 3,
          concurrent_spillovers: 0,
          warm_busy_stickies: 0,
          cold_spreads: 0,
          priority_primaries: 0,
          priority_overflows: 0,
          least_loaded_routes: 0,
          round_robin_routes: 0,
          queued_prefix_matches: 0,
          queued_fifo_dispatches: 0,
          context_guard_skips: 0,
          total_matched_prefix_bytes: 10000,
          tracked_prefix_nodes: 3,
        },
      },
    };
  }

  private async handle(req: IncomingMessage, res: ServerResponse): Promise<void> {
    const method = req.method ?? "GET";
    const url = new URL(req.url ?? "/", this.baseUrl);
    const path = url.pathname;
    const isAdmin = path.startsWith("/admin/");
    const accountId = url.searchParams.get("account_id") ?? "acct-test";

    if (isAdmin && req.headers.authorization !== `Bearer ${this.internalSecret}`) {
      res.writeHead(403);
      res.end();
      return;
    }

    if (
      method === "GET" &&
      (path === "/v1/workload/events" || path === "/admin/workload/events")
    ) {
      res.writeHead(200, {
        "Content-Type": "text/event-stream",
        "Cache-Control": "no-cache",
        Connection: "keep-alive",
      });
      res.write(": connected\n\n");
      this.sseClients.add(res);
      req.on("close", () => this.sseClients.delete(res));
      return;
    }

    const chunks: Buffer[] = [];
    for await (const c of req) {
      chunks.push(typeof c === "string" ? Buffer.from(c) : c);
    }
    const rawBody = Buffer.concat(chunks).toString("utf8");
    const jsonBody = rawBody.trim() ? JSON.parse(rawBody) : undefined;

    const sendJson = (status: number, body: unknown) => {
      res.writeHead(status, { "Content-Type": "application/json" });
      res.end(JSON.stringify(body));
    };

    if (method === "GET" && path === "/admin/workload/accounts") {
      const data = [...this.settingsByAccount.entries()]
        .filter(([, s]) => s.orchestrator_mode === "agentic")
        .map(([id, s]) => ({
          account_id: id,
          orchestrator_mode: s.orchestrator_mode,
          model_id: s.agentic?.model_id,
        }));
      sendJson(200, { data });
      return;
    }

    if (method === "POST" && path === "/admin/workload/agent/daemon-heartbeat") {
      this.daemonHeartbeats += 1;
      res.writeHead(204);
      res.end();
      return;
    }

    if (
      method === "GET" &&
      (path === "/v1/workload/snapshot" || path === "/admin/workload/snapshot")
    ) {
      sendJson(200, this.buildSnapshot(accountId));
      return;
    }

    if (
      method === "GET" &&
      (path === "/v1/fleet/settings" || path === "/admin/fleet/settings")
    ) {
      sendJson(200, this.settingsByAccount.get(accountId) ?? this.settings);
      return;
    }

    if (
      method === "GET" &&
      (path === "/v1/models" || /^\/admin\/inference\/[^/]+\/v1\/models$/.test(path))
    ) {
      sendJson(200, {
        object: "list",
        data: [
          { id: "local-brain", object: "model", context_window: 32768 },
          { id: "acme/chat", object: "model", context_window: 32768 },
          { id: "unified-smart-pool", object: "model", context_window: 32768 },
        ],
      });
      return;
    }

    if (
      method === "POST" &&
      (path === "/v1/fleet/offers" || path === "/admin/fleet/offers")
    ) {
      sendJson(200, {
        data: Array.from({ length: this.offerCount }, (_, i) => ({
          offer_id: `rp-4090-${i + 1}`,
          cloud: "runpod",
          gpu: "RTX 4090",
          gpu_count: 1,
          vram_gb: 24,
          hourly_usd: 0.59,
          fixed_usd: 0,
          region: i + 1 === this.offerCount ? "US-TX" : "CA",
          trust: "secure",
          availability: "high",
        })),
        skipped: [],
      });
      return;
    }

    if (
      method === "POST" &&
      (path === "/v1/fleet/instances" || path === "/admin/fleet/instances")
    ) {
      const body = jsonBody as LaunchInstanceRequest;
      this.launchedRequests.push({ accountId, body });
      const inst: InstanceView = {
        id: `inst-${this.launchedRequests.length}`,
        account_id: accountId,
        model_id: body.model_id,
        runtime: "vllm",
        cloud: body.cloud ?? "runpod",
        name: `mr-${body.model_id}-${this.launchedRequests.length}`,
        state: "provisioning",
        gpu: "RTX 4090",
        gpu_count: 1,
        vram_gb: 24,
        hourly_usd: 0.59,
        fixed_usd: 0,
        cost_usd: 0,
        created_at: Math.floor(Date.now() / 1000),
        failed: false,
        in_flight: 0,
      };
      this.liveInstances.push(inst);
      sendJson(201, inst);
      return;
    }

    const drainMatch = path.match(/^\/(?:v1|admin)\/fleet\/instances\/([^/]+)\/drain$/);
    if (method === "POST" && drainMatch) {
      const id = decodeURIComponent(drainMatch[1]!);
      const reason = (jsonBody as { reason?: string } | undefined)?.reason;
      this.drainedInstances.push({ id, reason });
      const inst = this.liveInstances.find((i) => i.id === id);
      if (!inst) {
        sendJson(404, { error: { message: "not found" } });
        return;
      }
      inst.state = "draining";
      sendJson(202, inst);
      return;
    }

    const reallocateMatch = path.match(/^\/(?:v1|admin)\/fleet\/instances\/([^/]+)\/reallocate$/);
    if (method === "POST" && reallocateMatch) {
      const id = decodeURIComponent(reallocateMatch[1]!);
      const body = (jsonBody ?? {}) as { model_id: string; allow_reimage?: boolean; reason?: string };
      this.reallocatedInstances.push({ id, ...body });
      const inst = this.liveInstances.find((i) => i.id === id);
      if (!inst) {
        sendJson(404, { error: { message: "not found" } });
        return;
      }
      inst.model_id = body.model_id;
      inst.state = "booting";
      inst.repurposes = (inst.repurposes ?? 0) + 1;
      sendJson(202, inst);
      return;
    }

    const standbyMatch = path.match(/^\/(?:v1|admin)\/fleet\/instances\/([^/]+)\/standby$/);
    if (method === "POST" && standbyMatch) {
      const id = decodeURIComponent(standbyMatch[1]!);
      const reason = (jsonBody as { reason?: string } | undefined)?.reason;
      this.parkedInstances.push({ id, reason });
      const inst = this.liveInstances.find((i) => i.id === id);
      if (!inst) {
        sendJson(404, { error: { message: "not found" } });
        return;
      }
      inst.last_model_id = inst.model_id || inst.last_model_id;
      inst.model_id = "";
      inst.state = "standby";
      inst.standby_since = Math.floor(Date.now() / 1000);
      sendJson(202, inst);
      return;
    }

    if (
      method === "POST" &&
      (path === "/v1/workload/agent/report" || path === "/admin/workload/agent/report")
    ) {
      this.statusReports.push({ accountId, report: jsonBody as AgentStatusReport });
      res.writeHead(204);
      res.end();
      return;
    }

    if (
      method === "POST" &&
      (path === "/v1/chat/completions" ||
        /^\/admin\/inference\/[^/]+\/v1\/chat\/completions$/.test(path))
    ) {
      this.chatRequests.push({
        path,
        headers: req.headers,
        body: jsonBody as ChatRequestLog["body"],
      });
      const next = this.chatScript.shift() ?? { text: "All queues healthy; no action required." };
      this.streamOpenAiResponse(res, jsonBody.model ?? "local-brain", next);
      return;
    }

    sendJson(404, { error: { message: `Unhandled mock route: ${method} ${path}` } });
  }

  private streamOpenAiResponse(res: ServerResponse, model: string, script: MockTurnScript): void {
    res.writeHead(200, {
      "Content-Type": "text/event-stream",
      "Cache-Control": "no-cache",
      Connection: "keep-alive",
    });

    const id = `chatcmpl-${Date.now()}`;
    const created = Math.floor(Date.now() / 1000);
    const writeChunk = (delta: Record<string, unknown>, finishReason: string | null = null) => {
      res.write(
        `data: ${JSON.stringify({
          id,
          object: "chat.completion.chunk",
          created,
          model,
          choices: [{ index: 0, delta, finish_reason: finishReason }],
        })}\n\n`,
      );
    };

    if (script.thinking) {
      writeChunk({ role: "assistant", reasoning_content: script.thinking });
    }
    if (script.toolCalls && script.toolCalls.length > 0) {
      script.toolCalls.forEach((tc, idx) => {
        writeChunk({
          role: "assistant",
          tool_calls: [
            {
              index: idx,
              id: tc.id,
              type: "function",
              function: {
                name: tc.name,
                arguments: JSON.stringify(tc.arguments),
              },
            },
          ],
        });
      });
      writeChunk({}, "tool_calls");
    } else {
      writeChunk({ role: "assistant", content: script.text ?? "No action needed." });
      writeChunk({}, "stop");
    }

    res.write(
      `data: ${JSON.stringify({
        id,
        object: "chat.completion.chunk",
        created,
        model,
        choices: [],
        usage: {
          prompt_tokens: 420,
          completion_tokens: 48,
          total_tokens: 468,
          prompt_tokens_details: { cached_tokens: 300 },
          ...(script.thinking
            ? { completion_tokens_details: { reasoning_tokens: 30 } }
            : {}),
        },
      })}\n\n`,
    );
    res.write("data: [DONE]\n\n");
    res.end();
  }
}

async function waitFor(predicate: () => boolean | Promise<boolean>, timeoutMs = 8_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (await predicate()) return;
    await new Promise((r) => setTimeout(r, 40));
  }
  throw new Error(`Condition not met within ${timeoutMs}ms`);
}

describe("AgenticWorkloadManager & MultiAccountWorkloadManager (pi-durable + PostgreSQL)", () => {
  const managers: Array<{ stop(): Promise<void> }> = [];
  const relays: MockRelayServer[] = [];
  const dbs: PGlite[] = [];

  afterEach(async () => {
    for (const m of managers.splice(0)) {
      await m.stop();
    }
    for (const r of relays.splice(0)) {
      await r.stop();
    }
    for (const db of dbs.splice(0)) {
      await db.close();
    }
  });

  it("adds the selected virtual model's queue allowance only while it is cold or starting", () => {
    const snapshot = new MockRelayServer().buildSnapshot("acct-test");
    const model = snapshot.virtual_models[0]!;
    const normal = { timeoutMs: 180_000, maxRetries: 2 };
    assert.deepEqual(agentStreamPolicy("local-brain", snapshot), normal);
    assert.deepEqual(agentStreamPolicy(model.model_id, snapshot), {
      timeoutMs: 1_080_000, maxRetries: 0,
    });
    model.status.state = "starting";
    model.scaling.cold_start_timeout_secs = 2700;
    assert.equal(agentStreamPolicy(model.model_id, snapshot).timeoutMs, 2_880_000);
    model.status.state = "ready";
    assert.deepEqual(agentStreamPolicy(model.model_id, snapshot), normal);
  });

  it("executes tools on poll, reacts immediately to SSE on-demand unfitted requests, persists across restarts in Postgres, compacts, and hot-swaps models", async () => {
    const db = new PGlite();
    dbs.push(db);
    const pgPool = pgliteAdapter(db, { ownsDb: false });

    const relay = new MockRelayServer();
    relays.push(relay);
    await relay.start();

    relay.chatScript.push(
      {
        toolCalls: [
          {
            id: "call_spin_1",
            name: "spin_up_instance",
            arguments: {
              model_id: "acme/chat",
              cloud: "runpod",
              offer_id: "rp-4090-1",
              reason: "Cold virtual model has queued request",
            },
          },
          {
            id: "call_note_1",
            name: "save_orchestrator_note",
            arguments: {
              action: "upsert",
              id: "runpod-preference",
              category: "cloud_reliability",
              text: "RunPod RTX 4090 boots reliably for acme/chat at $0.59/hr.",
            },
          },
        ],
      },
      {
        text: "Spun up RunPod RTX 4090 (inst-1) for acme/chat and recorded cloud reliability note.",
      },
    );

    const silentLogger = { info() {}, warn() {}, error() {} };
    const manager = new AgenticWorkloadManager({
      baseUrl: relay.baseUrl,
      apiKey: "mr_live_integration",
      pgPool,
      pgNamespace: "acct-test",
      pollOnStart: false,
      burstCoalesceMs: 50,
      controlPort: 0,
      logger: silentLogger,
    });
    managers.push(manager);
    await manager.start();

    // 1. Run periodic poll turn and verify tools + internal agent header + report.
    const turn1 = await manager.runTurn({
      kind: "poll",
      intervalSecs: 150,
      scheduledAtMs: Date.now(),
    });
    assert.ok(turn1);
    assert.equal(turn1.error, undefined);
    assert.equal(turn1.tool_calls.length, 2);
    assert.equal(turn1.tool_calls[0]?.name, "spin_up_instance");
    assert.equal(turn1.tool_calls[1]?.name, "save_orchestrator_note");
    assert.match(turn1.decision_summary, /inst-1/);

    assert.equal(relay.launchedRequests.length, 1);
    assert.equal(relay.launchedRequests[0]?.body.model_id, "acme/chat");
    assert.equal(relay.launchedRequests[0]?.body.cloud, "runpod");
    assert.equal(relay.launchedRequests[0]?.body.offer_id, "rp-4090-1");

    assert.ok(relay.chatRequests.length >= 2);
    assert.equal(relay.chatRequests[0]?.headers[INTERNAL_AGENT_HEADER.toLowerCase()], "1");
    assert.equal(relay.chatRequests[0]?.body.model, "local-brain");

    const status1 = await manager.buildStatusReport();
    assert.equal(status1.total_turns, 1);
    assert.equal(status1.notes.length, 1);
    assert.match(status1.notes[0]!, /runpod-preference/);
    assert.ok(status1.session_id);
    const originalSessionId = status1.session_id;

    // 2. Emit immediate on-demand unfitted-request SSE burst and verify coalescing + wake.
    relay.chatScript.push(
      {
        toolCalls: [
          {
            id: "call_drain_1",
            name: "drain_instance",
            arguments: {
              instance_id: "inst-1",
              reason: "Replacing with better node",
            },
          },
        ],
      },
      { text: "Handled on-demand burst for acme/chat; draining inst-1." },
    );

    const demandBase: DemandEvent = {
      seq: 1,
      at: Math.floor(Date.now() / 1000),
      at_ms: Date.now(),
      account_id: "acct-test",
      model_id: "acme/chat",
      request_id: "req-burst-1",
      kind: "slots_full",
      is_virtual_model: true,
      is_unified_pool: false,
      queue_depth_for_model: 2,
      total_account_queue_depth: 2,
      ready_workers_for_model: 1,
      total_slots_for_model: 4,
      busy_slots_for_model: 4,
      queue_timeout_secs: 900,
    };
    relay.emitEvent({ type: "demand", ...demandBase });
    relay.emitEvent({
      type: "demand",
      ...demandBase,
      seq: 2,
      request_id: "req-burst-2",
      queue_depth_for_model: 3,
    });

    await waitFor(() => relay.drainedInstances.length === 1);
    await waitFor(async () => (await manager.buildStatusReport()).total_turns === 2);

    // 3. Stop manager and reopen against the SAME Postgres database — verify everlasting durability!
    await manager.stop();
    managers.pop();

    relay.settings = {
      ...relay.settings,
      agentic: {
        ...relay.settings.agentic!,
        model_id: "unified-smart-pool",
      },
    };

    const reopened = new AgenticWorkloadManager({
      baseUrl: relay.baseUrl,
      apiKey: "mr_live_integration",
      pgPool,
      pgNamespace: "acct-test",
      pollOnStart: false,
      compactionOverride: { keepRecentTokens: 200 },
      logger: silentLogger,
    });
    managers.push(reopened);
    await reopened.start();

    const statusAfterReopen = await reopened.buildStatusReport();
    assert.equal(statusAfterReopen.session_id, originalSessionId);
    assert.equal(statusAfterReopen.total_turns, 2);
    assert.equal(statusAfterReopen.notes.length, 1);

    // Update operator instructions live and ensure messages[0] STILL stays 100% static!
    relay.settings.agentic!.instructions = "Updated policy: prefer Vast when RunPod is over $0.80/hr.";
    relay.chatScript.push({
      thinking: "Reviewing updated policy and confirming session state is optimal.",
      text: "Running on unified-smart-pool with updated policy.",
    });

    const turn3 = await reopened.runTurn({
      kind: "poll",
      intervalSecs: 150,
      scheduledAtMs: Date.now(),
    });
    assert.ok(turn3);
    assert.equal(turn3.model_id, "unified-smart-pool");
    assert.match(turn3.thinking_summary ?? "", /Reviewing updated policy/);
    assert.equal(turn3.reasoning_tokens, 30);

    // PREFIX CACHE INVARIANT: messages[0] (system prompt) and tools MUST be 100%
    // byte-identical across every single LLM call — even after save_orchestrator_note
    // AND live operator_instructions updates!
    const firstChat = relay.chatRequests[0]!;
    const baselineSystem = JSON.stringify(firstChat.body.messages[0]);
    const baselineTools = JSON.stringify(firstChat.body.tools);
    for (const req of relay.chatRequests) {
      assert.equal(
        JSON.stringify(req.body.messages[0]),
        baselineSystem,
        "messages[0] system prompt mutated mid-session (would wipe KV prefix cache!)",
      );
      assert.equal(
        JSON.stringify(req.body.tools),
        baselineTools,
        "tools changed mid-session (would wipe KV prefix cache!)",
      );
    }

    const resumedChat = relay.chatRequests.at(-1)!;
    assert.equal(resumedChat.body.model, "unified-smart-pool");
    // Updated operator policy was delivered append-only in the latest user briefing (never in system prompt!).
    const latestUserMsg = [...resumedChat.body.messages].reverse().find((m) => m.role === "user");
    assert.match(String(latestUserMsg?.content ?? ""), /Updated policy: prefer Vast/);

    // 4. Compact everlasting session in Postgres and verify append-only compaction
    //    AND automatic post-compaction memory/policy re-anchoring!
    const beforeTranscript = await reopened.readTranscript(100);
    relay.chatScript.push({
      text: "Compacted summary: RunPod RTX 4090 launched and later drained for acme/chat; fleet balanced.",
    });
    const compactRes = await reopened.compactSession("Preserve boot-time notes.");
    assert.equal(compactRes.compacted, true);

    const afterTranscript = await reopened.readTranscript(100);
    assert.ok(afterTranscript.entries.length > beforeTranscript.entries.length);
    assert.ok(afterTranscript.entries.some((e) => e.kind === "pi.compaction"));
    assert.ok(afterTranscript.active_context_messages <= beforeTranscript.active_context_messages);

    // Next turn after compaction must automatically re-anchor saved notes & operator policy
    // in the user briefing while keeping messages[0] completely unchanged!
    relay.chatScript.push({ text: "Post-compaction turn confirmed." });
    const turn4 = await reopened.runTurn({
      kind: "poll",
      intervalSecs: 150,
      scheduledAtMs: Date.now(),
    });
    assert.ok(turn4);
    const postCompactChat = relay.chatRequests.at(-1)!;
    assert.equal(JSON.stringify(postCompactChat.body.messages[0]), baselineSystem);
    const postCompactUser = [...postCompactChat.body.messages]
      .reverse()
      .find((m) => m.role === "user");
    assert.match(String(postCompactUser?.content ?? ""), /Restored After Compaction/);
    assert.match(String(postCompactUser?.content ?? ""), /runpod-preference/);
    assert.match(String(postCompactUser?.content ?? ""), /Updated policy: prefer Vast/);

    // Inspect the deadline that reached the HTTP client after a live
    // switch from a warm pool to an agent that needs its own rental.
    assert.equal(postCompactChat.headers["x-stainless-timeout"], "180");
    relay.settings.agentic!.model_id = "acme/chat";
    relay.chatScript.push({ text: "Cold agent online." });
    const coldTurn = await reopened.runTurn({
      kind: "poll",
      intervalSecs: 150,
      scheduledAtMs: Date.now(),
    });
    assert.ok(coldTurn);
    assert.equal(coldTurn.error, undefined);
    assert.equal(relay.chatRequests.at(-1)?.body.model, "acme/chat");
    assert.equal(relay.chatRequests.at(-1)?.headers["x-stainless-timeout"], "1080");
  });

  it("runs multi-account hosted mode over /admin/* + shared Postgres with dynamic live toggles and K8s probes", async () => {
    const db = new PGlite();
    dbs.push(db);
    const pgPool = pgliteAdapter(db, { ownsDb: false });

    const relay = new MockRelayServer({ orchestrator_mode: "deterministic" });
    relay.settingsByAccount.set("acct-beta", {
      enabled: true,
      max_instances: 4,
      max_hourly_usd: 10.0,
      max_instance_hourly_usd: 4.0,
      orchestrator_mode: "agentic",
      agentic: {
        model_id: "local-brain",
        thinking_level: "off",
        poll_interval_secs: 150,
        on_demand_cooldown_secs: 15,
        auto_bootstrap_agent_model: true,
      },
    });
    relays.push(relay);
    await relay.start();

    relay.chatScript.push({ text: "acct-beta hydrated on startup via admin inference." });

    const silentLogger = { info() {}, warn() {}, error() {} };
    const multi = new MultiAccountWorkloadManager({
      baseUrl: relay.baseUrl,
      internalSecret: relay.internalSecret,
      pgPool,
      listenHost: "127.0.0.1",
      listenPort: 0,
      pollOnStart: true,
      burstCoalesceMs: 50,
      logger: silentLogger,
    });
    managers.push(multi);
    await multi.start();

    // 1. Daemon heartbeat posted & K8s probes healthy.
    assert.ok(relay.daemonHeartbeats >= 1);
    const addr = multi.getListenAddress()!;
    const readyRes = await fetch(`http://${addr.host}:${addr.port}/readyz`);
    assert.equal(readyRes.status, 200);

    // 2. Only acct-beta is active initially; acct-test is still deterministic!
    assert.deepEqual(multi.getActiveAccountIds(), ["acct-beta"]);
    await waitFor(() => relay.chatRequests.length === 1);
    assert.equal(relay.chatRequests[0]?.path, "/admin/inference/acct-beta/v1/chat/completions");

    // 3. Dynamically toggle acct-test to agentic live via SSE settings_changed!
    relay.settings = { ...relay.settings, orchestrator_mode: "agentic" };
    relay.chatScript.push({ text: "acct-test activated live with zero restart." });
    relay.emitEvent({
      type: "settings_changed",
      seq: 10,
      at: Math.floor(Date.now() / 1000),
      account_id: "acct-test",
      orchestrator_mode: "agentic",
    });

    await waitFor(() => multi.getActiveAccountIds().includes("acct-test"));
    await waitFor(() => relay.chatRequests.length === 2);
    assert.equal(relay.chatRequests[1]?.path, "/admin/inference/acct-test/v1/chat/completions");

    // 4. Dynamically toggle acct-beta back to deterministic -> hibernates cleanly while Postgres keeps history!
    relay.settingsByAccount.set("acct-beta", {
      ...relay.settingsByAccount.get("acct-beta")!,
      orchestrator_mode: "deterministic",
    });
    relay.emitEvent({
      type: "settings_changed",
      seq: 11,
      at: Math.floor(Date.now() / 1000),
      account_id: "acct-beta",
      orchestrator_mode: "deterministic",
    });
    await waitFor(() => !multi.getActiveAccountIds().includes("acct-beta"));
    assert.deepEqual(multi.getActiveAccountIds(), ["acct-test"]);
  });

  it("returns the entire bounded offer preview when a regional match ranks after 15", async () => {
    const db = new PGlite();
    dbs.push(db);
    const relay = new MockRelayServer();
    relay.offerCount = 30;
    relays.push(relay);
    await relay.start();
    relay.chatScript.push(
      { toolCalls: [{ id: "offers", name: "search_cloud_offers", arguments: { cloud: "runpod" } }] },
      { text: "Checked regional offers." },
    );
    const manager = new AgenticWorkloadManager({
      baseUrl: relay.baseUrl, apiKey: "mr_live_integration",
      pgPool: pgliteAdapter(db, { ownsDb: false }), pgNamespace: "acct-test",
      pollOnStart: false, controlPort: 0, logger: { info() {}, warn() {}, error() {} },
    });
    managers.push(manager);
    await manager.start();
    const turn = await manager.runTurn({ kind: "manual", reason: "inspect quotes" });
    assert.equal(turn?.tool_calls[0]?.ok, true);
    const result = relay.chatRequests[1]?.body.messages.find((m) => m.role === "tool");
    assert.ok(result);
    assert.match(JSON.stringify(result.content), /rp-4090-30/);
    assert.equal(relay.launchedRequests.length, 0);
  });

  it("supports park_instance_standby and reallocate_instance tools end to end", async () => {
    const db = new PGlite();
    dbs.push(db);
    const pgPool = pgliteAdapter(db, { ownsDb: false });

    const relay = new MockRelayServer();
    relay.liveInstances.push({
      id: "inst-reuse-1",
      account_id: "acct-test",
      model_id: "acme/chat",
      runtime: "vllm",
      cloud: "runpod",
      name: "mr-chat-1",
      state: "ready",
      gpu: "RTX 4090",
      gpu_count: 1,
      vram_gb: 24,
      hourly_usd: 0.44,
      fixed_usd: 0,
      cost_usd: 0.12,
      created_at: Math.floor(Date.now() / 1000) - 600,
      failed: false,
      in_flight: 0,
    });
    relays.push(relay);
    await relay.start();

    relay.chatScript.push(
      {
        toolCalls: [
          {
            id: "call-standby-1",
            name: "park_instance_standby",
            arguments: {
              instance_id: "inst-reuse-1",
              reason: "park idle GPU as warm spare",
            },
          },
          {
            id: "call-realloc-1",
            name: "reallocate_instance",
            arguments: {
              instance_id: "inst-reuse-1",
              model_id: "acme/coder",
              allow_reimage: true,
              reason: "shift GPU to queued coder workload",
            },
          },
        ],
      },
      { text: "Parked and reallocated inst-reuse-1 to acme/coder." },
    );

    const mgr = new AgenticWorkloadManager({
      baseUrl: relay.baseUrl,
      apiKey: "test-key",
      pgPool,
      pgNamespace: "acct-test",
      pollOnStart: false,
      burstCoalesceMs: 50,
      controlPort: 0,
      logger: { info() {}, warn() {}, error() {} },
    });
    managers.push(mgr);
    await mgr.start();
    const turn = await mgr.runTurn({ kind: "manual", reason: "test gpu reuse tools" });
    assert.ok(turn);
    assert.equal(relay.parkedInstances.length, 1);
    assert.equal(relay.parkedInstances[0]?.id, "inst-reuse-1");
    assert.equal(relay.reallocatedInstances.length, 1);
    assert.deepEqual(relay.reallocatedInstances[0], {
      id: "inst-reuse-1",
      model_id: "acme/coder",
      allow_reimage: true,
      reason: "shift GPU to queued coder workload",
    });
  });
});
