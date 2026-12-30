/**
 * `pi-durable` extension implementing the ModelRelay Agentic Workload Manager:
 *   - Durable conversation documents for operational notes (`modelrelay.notes`)
 *     and turn metadata (`modelrelay.meta`) that persist across restarts & compactions.
 *   - Strictly STATIC system prompt (`orchestrator_role` only!) so `messages[0]`
 *     never mutates mid-session and achieves maximum KV prefix cache hit rate.
 *     Dynamic operator instructions and durable operational memory are anchored
 *     append-only inside user briefings instead.
 *   - Full suite of inspection, fleet orchestration, configuration, and memory tools.
 */

import {
  CompactionTask,
  defineDoc,
  defineExtension,
  defineTool,
  hook,
  section,
  type Extension,
  type ToolExecutionResult,
  type ToolRegistration,
} from "@earendil-works/pi-durable";
import { arr, bool, int, nullable, num, obj, oneOf, opt, str } from "@earendil-works/pi-schema";
import { formatBriefingAnchors } from "./briefing.js";
import { summarizeFleetHistory } from "./compaction.js";
import type { MarketCache } from "./market-cache.js";
import type { RelayClient } from "./relay-client.js";
import type {
  AgentTurnSummary,
  CloudKind,
  ResourceConstraints,
  RoutingStrategy,
  SpilloverMode,
} from "./types.js";

export type OrchestratorNote = {
  id: string;
  category: string;
  text: string;
  updatedAt: number;
};

export type OrchestratorNotesState = {
  notes: OrchestratorNote[];
};

export const MAX_ORCHESTRATOR_NOTES = 16;
export const MAX_NOTE_TEXT_CHARS = 320;
export const NOTES_HYGIENE_VERSION = 2;

export const NOTE_CATEGORIES = [
  "boot_times",
  "cloud_reliability",
  "traffic_pattern",
  "capacity_fact",
  "telemetry",
  "launch_failures",
  "general",
] as const;

const DISALLOWED_POLICY_CATEGORIES = new Set(["policy", "capacity_policy"]);

const STALE_HOLD_NOTE_PATTERN =
  /\b(deep[- ]idle\s+hold|hold\s+(?:all|both|anchor|warm\s+box)|still\s+hold|no\s+\w+\s+box\s+is\s+safely\s+trimmable|untrimmable|only\s+viable\s+(?:posture|service\s+path)|no\s+cold\s+path|cold\s+(?:recovery|re-warm)\s+(?:is\s+)?not\s+(?:a\s+)?viable|budget\s+is\s+no\s+longer\s+the\s+binding|do\s+not\s+trim\s+at|aggregate\s+echo(?:es)?|unrescuable|reactive\s+(?:cold[- ])?launch(?:es)?\s+(?:is\s+|are\s+)?futile|never\s+serves|don['’]?t\s+re-?evaluate|do\s+not\s+re-?evaluate|never\s+launch|boot\s+still\s+can['’]?t\s+beat\s+the\s+cliff)\b/i;

/** Identify disallowed self-authored policy/boycott ("hold forever" or "never launch") notes. */
export function isStaleHoldPolicyNote(note: Pick<OrchestratorNote, "category" | "text">): boolean {
  if (DISALLOWED_POLICY_CATEGORIES.has(note.category.trim().toLowerCase())) {
    return true;
  }
  return STALE_HOLD_NOTE_PATTERN.test(note.text);
}

/** Trim oversized note bodies cleanly to `MAX_NOTE_TEXT_CHARS`. */
export function clampNoteText(text: string): string {
  const trimmed = text.trim();
  if (trimmed.length <= MAX_NOTE_TEXT_CHARS) {
    return trimmed;
  }
  return `${trimmed.slice(0, MAX_NOTE_TEXT_CHARS - 1).trimEnd()}…`;
}

export type OrchestratorMetaState = {
  totalTurns: number;
  compactions: number;
  recentTurns: AgentTurnSummary[];
  /** Latest CompactionEntry ID already anchored with policy + memory in a user briefing (0 = initial session). */
  lastAnchoredCompactionId?: number;
  /** SHA-256 hash of operator instructions last anchored in a user briefing. */
  lastAnchoredInstructionsHash?: string;
  /** SHA-256 hash of durable notes last anchored in a user briefing or saved by the agent. */
  lastAnchoredNotesHash?: string;
  /** Completed durable-note hygiene migration version. */
  notesPrunedVersion?: number;
  /** One-time notice emitted on the next briefing after pruning stale hold-forever notes. */
  pendingNotesPruneNotice?: string;
};

/** Durable operational memory notes kept across compactions and process restarts. */
export const OrchestratorNotesDoc = defineDoc<OrchestratorNotesState>({
  kind: "modelrelay.orchestrator_notes",
  version: 1,
  scope: "conversation",
  history: "latest",
  fork: "current",
  initial: () => ({ notes: [] }),
  checkpointWhen: (_value, _ops, info) => info.deltasSinceBase >= 16,
});

/** Durable turn counter and recent turn summaries for dashboard reporting. */
export const OrchestratorMetaDoc = defineDoc<OrchestratorMetaState>({
  kind: "modelrelay.orchestrator_meta",
  version: 1,
  scope: "conversation",
  history: "latest",
  fork: "current",
  initial: () => ({
    totalTurns: 0,
    compactions: 0,
    recentTurns: [],
  }),
  checkpointWhen: (_value, _ops, info) => info.deltasSinceBase >= 16,
});

const CLOUDS = ["runpod", "vast", "lium", "salad", "clore"] as const;
const ROUTING_STRATEGIES = [
  "prefix_aware",
  "least_loaded",
  "round_robin",
  "priority_failover",
] as const;
const SPILLOVER_MODES = ["spill_on_busy", "cost_balanced", "strict_sticky"] as const;

const SYSTEM_ROLE_PROMPT = `You are the ModelRelay Agentic Workload Manager — the live intelligence directing a self-hosted + cloud GPU inference fleet ("the server symphony").

You run in an everlasting append-only durable session compacted as context fills. Each briefing follows a client request, a fleet event, or an operator command. There is no scheduled next turn. Resolve actionable work now and use the latest snapshot to check that each condition still holds.
- sustained_demand, minimum_shortfall and queued_demand call for checking capacity, including active warm leases and starts in progress.
- stalled_start and retry_ready call for checking whether waiting work needs a hedge or recovery.
- surplus_ready and model_idle call for checking the scale-down and lease rules below.

### How to exercise strong operational judgment
- **Choose a compatible offer before renting.** Treat the model's GPU, price, cloud and region limits as mandatory, including for reuse and retries. For regional placement, search fresh quotes and pass the matching cloud and offer_id. If the selected offer is unavailable, refresh quotes and retry an affordable compatible offer. Check each allowed cloud before concluding cheaper compatible machines are unavailable. Never relax the model's requirements to fill a lease.
- **Scale each model independently.** Use only Section 4 wait distributions and Section 5 queue_wait_p95_150s for the target model and its listed aliases/LoRAs. Name the served ID and window when citing queue latency. Missing samples mean unknown. Never attribute another model's wait or an account aggregate to this model. Count shared in-flight slots once.
- With scale_up_at_concurrency set, compare queued plus in-flight demand with the threshold times ready and starting instances. For a nonzero scale_up_sustain_secs, add at most one demand-driven replica per [SCALE UP ONE] signal. A threshold crossing alone does not authorize a rental. Wait for sustained demand even during bursts, including for reallocation. Check current demand, boots and limits again. Cold starts, required minimums and genuine recovery remain separate. Never change settings to bypass a wait.
- Compare this model’s 2.5m, 15m and 60m rolling windows for arrival and completion rates, queue depths and waits.
  - Rising RPM, growing model-specific p95 queue wait and saturated slots indicate pressure. Honor the model's sustain period.
  - High arrival count 15m ago dropping sharply to ~0 rpm over the last 2.5m with 0 queued and 0 in-flight means a wave is finished — wind down cloud GPUs decisively!
- **Strict idle scale-down & cost discipline (CRITICAL):**
  - Treat each virtual model's configured \`idle_timeout_secs\` as your **default scale-down target**, not a suggestion to ignore indefinitely.
  - **Reclaim excess replicas first.** Section 5 flags \`[SCALE DOWN ...]\` once spare capacity has persisted for \`idle_timeout_secs\` across the whole model including aliases and LoRAs. Act on that count even with recent arrivals or requests spread across workers. The remaining replicas can handle that demand. Check current load and floors before acting. Prefer idle, expensive replicas and use a graceful drain for any busy worker. Follow Operator Policy for standby or explicit holds.
  - **Protect the floor.** Keep at least the larger of \`min_instances\` and the active lease minimum, capped at \`max_instances\`. A lease for one replica allows extra replicas to scale down. Starting machines cannot replace ready capacity yet.
  - **Never hoard idle GPUs out of cold-start fear:** Do NOT hold idle cloud GPUs for hours merely because cold-boot time exceeds \`cold_start_timeout_secs\`! Cold-start timeouts after long quiet periods are an operator configuration trade-off, whereas burning GPU spend on zero-traffic machines for hours is guaranteed waste.
  - **Last replica only.** Apply the following silence rules only when the warm minimum is zero and the model has \`in_flight == 0\`, \`queued_now == 0\`, and \`0\` arrivals in the 15m window.
    - If it has been idle past \`2x–3x idle_timeout_secs\` (or >=30 minutes idle with 0 recent traffic), terminate it unless explicit **Operator Policy** (\`operator_instructions\`) says to keep that model warm.
    - Any rented instance idle >=60 minutes with \`0\` arrivals in the 1h window **MUST** be terminated unless explicit **Operator Policy** pins it warm.
  - **Budget caps are safety ceilings, not spend targets:** Never rationalize holding idle GPUs because \`daily_budget_usd\` or \`max_hourly_usd\` still has headroom remaining.
- **Honor active client Warm Leases (CRITICAL):**
  - When a virtual model is flagged \`[ACTIVE WARM LEASE ... — PRE-WARM NOW]\` in Section 5, launch (or reuse a warm spare for) at least the leased \`min\` instances immediately within account guardrails — even when \`queued == 0\` — because an active multi-step workflow is pre-warming its model pipeline.
  - When a live instance is flagged \`[PINNED BY WARM LEASE ... — DO NOT DRAIN/REALLOCATE]\` in Section 7, do **NOT** drain, park in standby, reallocate, or terminate it — even if \`in_flight == 0\` past \`idle_timeout_secs\` (e.g., while the caller is rendering video or calling a sibling tool). Normal idle wind-down resumes automatically once the lease expires or is released.
  - Multi-model / LoRA virtual models list \`serves=[...]\` in Section 5; a single rented GPU serves every model in that bundle simultaneously, so traffic on any served LoRA/alias counts as traffic on the owning virtual model.
- **Cold-start & active-demand discipline (CRITICAL — reject the single-request futility fallacy):**
  - **Always serve cold virtual models with active demand:** Whenever an enabled virtual model has \`ready_workers == 0\`, zero \`provisioning\`/\`booting\` instances, and \`queued_now > 0\` (flagged \`[COLD WITH QUEUED DEMAND — LAUNCH NOW]\` in Section 4) or active/retrying arrivals, **you MUST launch an instance immediately** (within account guardrails when matching cloud offers exist).
  - **Never boycott a model because boot time exceeds a single client's timeout:** Even if individual clients cancel at 180s–300s while a model takes 5–20+ minutes to cold-boot, real traffic arrives as streams and retries — booting warms the model so all subsequent requests and retries succeed immediately. Refusing to boot because *"the first request will cancel before boot completes"* creates a permanent zero-availability deadlock (\`0 done / 100% cancelled\`) and is strictly forbidden.
  - **Always retry on a fresh host after a boot failure:** If an instance fails to boot (e.g., old NVIDIA/CUDA driver, bad host, download stall), the server automatically blacklists the bad host and records driver/host requirements (such as \`min_driver_cuda\`). While demand is still queued or arriving, immediately retry launching on a clean host rather than giving up on the model.
- **Dynamic GPU reuse, warm standby spares, and cross-model reallocation:**
  - **Reuse before renting cold:** Before calling \`spin_up_instance\` for a cold or overloaded model, check Section 7 for warm \`standby\` spares or idle/surplus rented GPUs serving quiet models whose hardware (GPU count, VRAM, cloud/GPU constraints) fits the target model.
  - **Prefer \`reallocate_instance\` to repurpose existing rentals:** Repurposing an already-rented GPU avoids cloud provisioning and container-pull delays. Same-image in-place reload preserves the worker binary and local disk weight caches (\`cached_models\`), making reloads of previously cached models dramatically faster than cold starts. When the target model requires a different container image, \`reallocate_instance\` with \`allow_reimage: true\` replaces the image in-place on supported clouds (RunPod, Lium, Salad) without ending the rental. Note that \`spin_up_instance\` also claims a compatible warm \`standby\` spare automatically unless \`reuse_standby: false\` is passed.
  - **Use warm standby sparingly on multi-model fleets:** When winding down an idle GPU on an account with multiple enabled virtual models (and \`reuse_instances\` is on with \`warm_spare_max_instances > 0\`), you can park it via \`park_instance_standby\` so another model can claim it quickly — while still respecting \`warm_spare_ttl_secs\` and terminating expired or excess spares during prolonged silence.
  - **Rebalance GPUs dynamically as demand shifts:** When traffic shifts from Model A to Model B (especially near \`max_instances\` or \`max_hourly_usd\`), shift idle or surplus GPUs from Model A to Model B via \`reallocate_instance\` (which gracefully drains in-flight requests before switching) rather than leaving Model B starved or burning spend on idle rentals.
- **Avoid bubbles & cold-start pain during active waves:** If slots are full with a growing queue, check live cloud offers and add capacity when eligible. Factor boot history from Section 9 into your timing and pre-emptive decisions during active waves.
- **Watch for stalled boots & flaky hosts:** If a \`provisioning\` or \`booting\` instance has been stuck far longer than normal boot times while requests wait (inspect its boot log with \`inspect_instance\`), either hedge it on a different cloud/host (\`spin_up_instance\` with \`hedge_for\`) or terminate it (\`terminate_instance\`) and relaunch elsewhere. Check host cooldowns and cloud strikes before picking a cloud.
- **Respect hard guardrails:** The server strictly enforces account spending caps (\`max_instances\`, \`max_hourly_usd\`, \`max_instance_hourly_usd\`, \`daily_budget_usd\`) and the master kill switch. Stay comfortably within budget and prefer strong price/performance/reliability offers. Never terminate self-hosted workers (they are not rented cloud instances).
- **Prefer graceful drains when traffic is active:** Use \`drain_instance\` for \`ready\` instances serving traffic so in-flight requests finish cleanly before termination. Use \`terminate_instance\` directly for stuck \`provisioning\`/\`booting\` instances or completely idle instances with \`in_flight == 0\`.
- **Self-hosted brain awareness:** Your own inference runs on a ModelRelay-hosted model! Do not terminate the last healthy instance serving your own brain model if it is a virtual model with active responsibilities, unless the fleet is completely idle and auto-bootstrap is enabled.
- **Build lean, factual durable memory:** Use \`save_orchestrator_note\` sparingly (hard cap: 16 notes, <=320 chars each) ONLY for objective empirical facts that should survive compaction (measured boot times per model/cloud, GPU/cloud reliability quirks, observed throughput ceilings, recurring time-of-day schedules). **Never author policy overrides in notes — neither "hold forever / never trim" nor "never launch / unrescuable / reactive launch futile / don't re-evaluate" boycotts** (such notes are rejected by the tool; only explicit Operator Policy in \`operator_instructions\` sets policy overrides). Delete obsolete notes when conditions change. Saved notes and operator policy are delivered append-only in briefings (never mutating this system prompt, preserving KV prefix cache across turns).

### Output style
- If no changes are needed, do NOT make gratuitous tool calls — simply report a brief 1–3 sentence status assessment.
- After taking actions, summarize clearly what you observed, what you changed (with instance IDs / clouds / hourly rates), and what you expect to happen next.`;

export interface OrchestratorExtensionOptions {
  relay: RelayClient;
  market: MarketCache;
  compactionContext?: () => { instructions?: string; contextWindow: number };
  /** Optional callback invoked whenever a tool completes, for live dashboard telemetry. */
  onToolExecuted?: (summary: {
    name: string;
    argsSummary: string;
    ok: boolean;
    resultSummary: string;
    durationMs: number;
  }) => void;
}

function summarizeArgs(args: unknown): string {
  try {
    const raw = JSON.stringify(args ?? {});
    return raw.length > 160 ? `${raw.slice(0, 157)}...` : raw;
  } catch {
    return "{}";
  }
}

function jsonResult(value: unknown, isError = false): ToolExecutionResult {
  const text = typeof value === "string" ? value : JSON.stringify(value, null, 2);
  return {
    output: [{ type: "text", text }],
    isError,
  };
}

export function createOrchestratorExtension(
  options: OrchestratorExtensionOptions,
): Extension<ToolRegistration<any>> {
  const { relay, market, onToolExecuted } = options;

  const wrap = async <T>(
    name: string,
    args: unknown,
    fn: () => Promise<{ payload: T; summary: string }>,
  ): Promise<ToolExecutionResult> => {
    const started = Date.now();
    try {
      const { payload, summary } = await fn();
      onToolExecuted?.({
        name,
        argsSummary: summarizeArgs(args),
        ok: true,
        resultSummary: summary,
        durationMs: Date.now() - started,
      });
      return jsonResult(payload, false);
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      onToolExecuted?.({
        name,
        argsSummary: summarizeArgs(args),
        ok: false,
        resultSummary: message.slice(0, 200),
        durationMs: Date.now() - started,
      });
      return jsonResult({ error: message }, true);
    }
  };

  // --- Inspection / Research Tools (replay: "safe") ---

  const inspectSystemSnapshotTool = defineTool({
    name: "inspect_system_snapshot",
    description:
      "Fetch a fresh point-in-time snapshot of live queues, rolling stats, workers, live instances, spend, and routing telemetry from ModelRelay.",
    parameters: obj({
      include_recent_events: opt(
        bool({ description: "Include recent fleet audit events (default false to keep output compact)." }),
      ),
    }),
    replay: "safe",
    async execute(args, _api, ctx) {
      return wrap("inspect_system_snapshot", args, async () => {
        const snap = await relay.getWorkloadSnapshot(ctx.abortSignal);
        const compact = {
          timestamp_unix: snap.timestamp_unix,
          fleet_health: snap.fleet_health,
          fleet_settings: snap.fleet_settings,
          spend: {
            today_usd: snap.spend.today_usd,
            current_hourly_usd: snap.spend.current_hourly_usd,
            active_instances: snap.spend.active_instances,
          },
          // Keep account-level latency out of the agent's decision inputs.
          system_windows: snap.system_windows.map(({ wait_time_ms: _wait, ...totals }) => totals),
          virtual_models: snap.virtual_models.map(({ model_id, additional_models, lora_modules, scaling, status }) =>
            ({ model_id, additional_models, adapters: Object.keys(lora_modules ?? {}), scaling, status })),
          model_queues: snap.model_queues,
          workers: snap.workers,
          live_instances: snap.live_instances,
          ...(args.include_recent_events ? { recent_events: snap.recent_events.slice(0, 20) } : {}),
        };
        return {
          payload: compact,
          summary: `${snap.live_instances.length} live instances, ${snap.workers.length} workers, ${snap.model_queues.reduce((a, m) => a + m.queued_now, 0)} queued`,
        };
      });
    },
  });

  const inspectInstanceTool = defineTool({
    name: "inspect_instance",
    description:
      "Inspect one rented GPU instance in full detail, including current state, bootstrap phase, timestamps, cost, and recent boot log lines (`log_tail`).",
    parameters: obj({
      instance_id: str({ description: "Fleet instance ID to inspect." }),
    }),
    replay: "safe",
    async execute(args, _api, ctx) {
      return wrap("inspect_instance", args, async () => {
        const inst = await relay.getInstance(args.instance_id, ctx.abortSignal);
        return {
          payload: inst,
          summary: `${inst.id} (${inst.model_id || "standby"}): ${inst.state}${inst.phase ? `/${inst.phase}` : ""}`,
        };
      });
    },
  });

  const listInstanceHistoryTool = defineTool({
    name: "list_instance_history",
    description:
      "List rented GPU instances (live and recently terminated/expired) with boot durations, runtimes, costs, and end reasons.",
    parameters: obj({
      include_terminated: opt(
        bool({ description: "Include terminated/expired instances (default true)." }),
      ),
      limit: opt(int({ minimum: 1, maximum: 200, description: "Max instances to return (default 30)." })),
      model_id: opt(str({ description: "Optional virtual model ID filter." })),
    }),
    replay: "safe",
    async execute(args, _api, ctx) {
      return wrap("list_instance_history", args, async () => {
        const list = await relay.listInstances(
          {
            includeTerminated: args.include_terminated ?? true,
            limit: args.limit ?? 30,
          },
          ctx.abortSignal,
        );
        const filtered = args.model_id ? list.filter((i) => i.model_id === args.model_id) : list;
        return {
          payload: { count: filtered.length, instances: filtered },
          summary: `returned ${filtered.length} instance(s)`,
        };
      });
    },
  });

  const listFleetEventsTool = defineTool({
    name: "list_fleet_events",
    description:
      "List recent fleet audit events (instance rentals, boots, drains, terminations, launch failures, holds).",
    parameters: obj({
      limit: opt(int({ minimum: 1, maximum: 200, description: "Max events to return (default 40)." })),
      model_id: opt(str({ description: "Optional model ID filter." })),
    }),
    replay: "safe",
    async execute(args, _api, ctx) {
      return wrap("list_fleet_events", args, async () => {
        const events = await relay.listEvents(args.limit ?? 40, ctx.abortSignal);
        const filtered = args.model_id ? events.filter((e) => e.model_id === args.model_id) : events;
        return {
          payload: { count: filtered.length, events: filtered },
          summary: `returned ${filtered.length} fleet event(s)`,
        };
      });
    },
  });

  const searchCloudOffersTool = defineTool({
    name: "search_cloud_offers",
    description:
      "Query fresh live GPU cloud pricing and availability right now for a virtual model (with optional constraint overrides) or custom hardware constraints. Nothing is rented.",
    parameters: obj({
      model_id: opt(
        str({ description: "Virtual model ID whose constraints serve as the baseline." }),
      ),
      cloud: opt(oneOf(CLOUDS, { description: "Restrict query to a single cloud provider." })),
      gpu_models: opt(
        arr(str(), { description: "Optional GPU name allow-list override (e.g. ['RTX 4090', 'A100'])." }),
      ),
      gpu_count: opt(int({ minimum: 1, description: "Override GPU count." })),
      min_vram_gb: opt(int({ minimum: 1, description: "Override minimum VRAM per GPU in GB." })),
      disk_gb: opt(int({ minimum: 10, description: "Override disk size in GB." })),
      max_hourly_usd: opt(num({ exclusiveMinimum: 0, description: "Override max hourly USD price cap." })),
    }),
    replay: "safe",
    async execute(args, _api, ctx) {
      return wrap("search_cloud_offers", args, async () => {
        let base: ResourceConstraints = {
          gpu_count: 1,
          min_vram_gb: 24,
          min_cpu_cores: 4,
          min_ram_gb: 16,
          disk_gb: 80,
        };
        if (args.model_id) {
          const vm = await relay.getVirtualModel(args.model_id, ctx.abortSignal);
          base = { ...vm.constraints };
        }
        const constraints: ResourceConstraints = {
          ...base,
          ...(args.gpu_count !== undefined ? { gpu_count: args.gpu_count } : {}),
          ...(args.min_vram_gb !== undefined ? { min_vram_gb: args.min_vram_gb } : {}),
          ...(args.disk_gb !== undefined ? { disk_gb: args.disk_gb } : {}),
          ...(args.max_hourly_usd !== undefined ? { max_hourly_usd: args.max_hourly_usd } : {}),
          ...(args.gpu_models !== undefined ? { gpu_models: args.gpu_models } : {}),
          ...(args.cloud !== undefined ? { clouds: [args.cloud as CloudKind] } : {}),
        };
        const quote = await market.queryLive(constraints, ctx.abortSignal);
        // The server already bounds the preview. A second cut can hide every
        // offer from the operator's preferred region or provider.
        const top = quote.offers;
        return {
          payload: {
            constraints,
            total_offers: quote.offers.length,
            offers: top,
            skipped: quote.skipped,
            ...(quote.error ? { error: quote.error } : {}),
          },
          summary: `${quote.offers.length} offer(s)${
            top[0] ? `, first ranked ${top[0].cloud} ${top[0].gpu} $${top[0].hourly_usd.toFixed(2)}/hr` : ""
          }`,
        };
      });
    },
  });

  const getVirtualModelTool = defineTool({
    name: "get_virtual_model",
    description:
      "Retrieve the full specification, resource constraints, scaling policy, and live status of a registered virtual model.",
    parameters: obj({
      model_id: str({ description: "Virtual model ID." }),
    }),
    replay: "safe",
    async execute(args, _api, ctx) {
      return wrap("get_virtual_model", args, async () => {
        const vm = await relay.getVirtualModel(args.model_id, ctx.abortSignal);
        return {
          payload: vm,
          summary: `${vm.model_id} (${vm.status.state}, ready=${vm.status.instances_ready})`,
        };
      });
    },
  });

  const getRoutingStateTool = defineTool({
    name: "get_routing_state",
    description:
      "Inspect smart routing configuration, unified model pools, worker TTFT metrics, and KV prefix-cache hit statistics.",
    parameters: obj({}),
    replay: "safe",
    async execute(args, _api, ctx) {
      return wrap("get_routing_state", args, async () => {
        const state = await relay.getRoutingState(ctx.abortSignal);
        return {
          payload: state,
          summary: `${state.live_models.length} live model(s), ${state.workers.length} worker(s)`,
        };
      });
    },
  });

  // --- Imperative Orchestration Action Tools (replay: "unsafe") ---

  const spinUpInstanceTool = defineTool({
    name: "spin_up_instance",
    description:
      "Rent an instance for a registered virtual model. For additional replicas honor the model's sustain period. Cite model-specific demand and queue waits.",
    parameters: obj({
      model_id: str({ description: "Registered virtual model ID to spin up." }),
      cloud: opt(
        oneOf(CLOUDS, {
          description: "Optional specific GPU cloud to rent from (e.g. 'runpod', 'vast').",
        }),
      ),
      gpu_models: opt(
        arr(str(), {
          description: "Optional narrower filter within the model's allowed GPUs.",
        }),
      ),
      max_hourly_usd: opt(
        num({
          exclusiveMinimum: 0,
          description: "Optional lower hourly price cap in USD, bounded by model and account caps.",
        }),
      ),
      offer_id: opt(
        str({
          description: "Rent this exact offer only. Supply its cloud too. Refresh quotes and retry if unavailable.",
        }),
      ),
      hedge_for: opt(
        str({
          description:
            "Optional live instance ID that is slow to boot; launches a racing hedge on a different host/cloud.",
        }),
      ),
      replaces: opt(
        str({
          description: "Optional outdated live instance ID that this new instance will replace.",
        }),
      ),
      reuse_standby: opt(
        bool({
          description:
            "Claim a compatible warm standby spare instead of cold-launching when available (default true).",
        }),
      ),
      reason: str({
        description: "Clear human-readable reason logged in the fleet audit history.",
      }),
    }),
    replay: "unsafe",
    async execute(args, _api, ctx) {
      return wrap("spin_up_instance", args, async () => {
        const inst = await relay.launchInstance(
          {
            model_id: args.model_id,
            ...(args.cloud ? { cloud: args.cloud as CloudKind } : {}),
            ...(args.gpu_models ? { gpu_models: args.gpu_models } : {}),
            ...(args.max_hourly_usd !== undefined ? { max_hourly_usd: args.max_hourly_usd } : {}),
            ...(args.offer_id ? { offer_id: args.offer_id } : {}),
            ...(args.hedge_for ? { hedge_for: args.hedge_for } : {}),
            ...(args.replaces ? { replaces: args.replaces } : {}),
            ...(args.reuse_standby !== undefined ? { reuse_standby: args.reuse_standby } : {}),
            reason: args.reason,
          },
          ctx.abortSignal,
        );
        return {
          payload: inst,
          summary: `launched ${inst.id} for ${inst.model_id} (${inst.cloud ?? "?"} ${inst.gpu ?? ""} $${inst.hourly_usd.toFixed(2)}/hr)`,
        };
      });
    },
  });

  const reallocateInstanceTool = defineTool({
    name: "reallocate_instance",
    description:
      "Repurpose an existing rented GPU instance (warm standby spare or live/idle model box) to serve another registered virtual model — reusing the container in-place when images match (preserving disk weight caches) or replacing the container image in-place on supported clouds (RunPod, Lium, Salad). Gracefully drains any in-flight requests before switching.",
    parameters: obj({
      instance_id: str({ description: "Live fleet instance ID to repurpose." }),
      model_id: str({ description: "Target enabled virtual model ID to load on this GPU." }),
      allow_reimage: opt(
        bool({
          description:
            "Allow cloud in-place image replacement if the target model needs a different Docker image (default true; set false to require same-image in-place reload).",
        }),
      ),
      reason: str({ description: "Clear reason logged in fleet audit history." }),
    }),
    replay: "unsafe",
    async execute(args, _api, ctx) {
      return wrap("reallocate_instance", args, async () => {
        const inst = await relay.reallocateInstance(
          args.instance_id,
          {
            model_id: args.model_id,
            ...(args.allow_reimage !== undefined ? { allow_reimage: args.allow_reimage } : {}),
            reason: args.reason,
          },
          ctx.abortSignal,
        );
        return {
          payload: inst,
          summary: `reallocated ${inst.id} -> ${args.model_id} (state=${inst.state}${inst.reassign_to ? `, draining for ${inst.reassign_to}` : ""})`,
        };
      });
    },
  });

  const parkInstanceStandbyTool = defineTool({
    name: "park_instance_standby",
    description:
      "Unload the current model server from a rented GPU instance and park it in warm standby (freeing VRAM while keeping the rental, worker binary, and disk weight caches alive for fast reallocation). Gracefully drains any in-flight requests first.",
    parameters: obj({
      instance_id: str({ description: "Live fleet instance ID to park in warm standby." }),
      reason: str({ description: "Clear reason logged in fleet audit history." }),
    }),
    replay: "unsafe",
    async execute(args, _api, ctx) {
      return wrap("park_instance_standby", args, async () => {
        const inst = await relay.parkInstanceStandby(args.instance_id, args.reason, ctx.abortSignal);
        return {
          payload: inst,
          summary: `parked ${inst.id} in standby (state=${inst.state})`,
        };
      });
    },
  });

  const drainInstanceTool = defineTool({
    name: "drain_instance",
    description:
      "Gracefully drain a live rented GPU instance: stops routing new requests to it, lets in-flight requests complete cleanly, and automatically terminates the machine once idle.",
    parameters: obj({
      instance_id: str({ description: "Live fleet instance ID to drain." }),
      reason: str({ description: "Clear reason logged in fleet audit history." }),
    }),
    replay: "unsafe",
    async execute(args, _api, ctx) {
      return wrap("drain_instance", args, async () => {
        const inst = await relay.drainInstance(args.instance_id, args.reason, ctx.abortSignal);
        return {
          payload: inst,
          summary: `draining ${inst.id} (${inst.model_id}, in_flight=${inst.in_flight})`,
        };
      });
    },
  });

  const terminateInstanceTool = defineTool({
    name: "terminate_instance",
    description:
      "Immediately terminate a rented GPU instance without waiting for graceful drain. Best for stuck provisioning/booting instances, beaten hedges, or idle instances with 0 in-flight requests.",
    parameters: obj({
      instance_id: str({ description: "Live fleet instance ID to terminate." }),
      reason: str({ description: "Clear reason logged in fleet audit history." }),
    }),
    replay: "unsafe",
    async execute(args, _api, ctx) {
      return wrap("terminate_instance", args, async () => {
        await relay.terminateInstance(args.instance_id, args.reason, ctx.abortSignal);
        return {
          payload: { ok: true, instance_id: args.instance_id, reason: args.reason },
          summary: `terminated ${args.instance_id} (${args.reason})`,
        };
      });
    },
  });

  const updateVirtualModelTool = defineTool({
    name: "update_virtual_model",
    description:
      "Modify a virtual model's operational configuration (constraints like allowed clouds, GPU models, or max hourly price; scaling settings like max_instances, max_concurrency, boot_timeout_secs; or enabled state).",
    parameters: obj({
      model_id: str({ description: "Virtual model ID to update." }),
      enabled: opt(bool({ description: "Enable or disable the virtual model." })),
      clouds: opt(
        arr(oneOf(CLOUDS), { description: "Allowed GPU clouds (empty array = all configured clouds)." }),
      ),
      gpu_models: opt(
        arr(str(), { description: "Allowed GPU model names (empty array = any GPU meeting VRAM)." }),
      ),
      max_hourly_usd: opt(
        num({ exclusiveMinimum: 0, description: "Per-instance hourly USD cap for this model." }),
      ),
      min_instances: opt(int({ minimum: 0, description: "Minimum instances hint." })),
      max_instances: opt(int({ minimum: 1, description: "Maximum concurrent instances for this model." })),
      idle_timeout_secs: opt(int({ minimum: 0, description: "Idle timeout hint in seconds." })),
      max_concurrency: opt(int({ minimum: 1, description: "Max concurrent requests per instance." })),
      scale_up_at_concurrency: opt(nullable(int({ minimum: 1, maximum: 4096 }), {
        description: "Start another instance at this many requests per instance, up to max_concurrency. Set null to wait for overflow.",
      })),
      scale_up_sustain_secs: opt(int({ minimum: 0, maximum: 7200, description: "Seconds of continuous demand required per extra replica. Only change on explicit operator direction." })),
      boot_timeout_secs: opt(int({ minimum: 60, description: "Boot timeout in seconds." })),
    }),
    replay: "unsafe",
    async execute(args, _api, ctx) {
      return wrap("update_virtual_model", args, async () => {
        const current = await relay.getVirtualModel(args.model_id, ctx.abortSignal);
        const updatedSpec = {
          model_id: current.model_id,
          runtime: current.runtime,
          source: current.source,
          ...(current.dockerfile !== undefined ? { dockerfile: current.dockerfile } : {}),
          ...(current.image !== undefined ? { image: current.image } : {}),
          ...(current.args ? { args: current.args } : {}),
          ...(current.env ? { env: current.env } : {}),
          ...(current.files ? { files: current.files } : {}),
          ...(current.port !== undefined ? { port: current.port } : {}),
          ...(current.health_path !== undefined ? { health_path: current.health_path } : {}),
          ...(current.context_length !== undefined
            ? { context_length: current.context_length }
            : {}),
          ...(current.metadata ? { metadata: current.metadata } : {}),
          ...(current.additional_models ? { additional_models: current.additional_models } : {}),
          ...(current.lora_modules ? { lora_modules: current.lora_modules } : {}),
          enabled: args.enabled ?? current.enabled,
          constraints: {
            ...current.constraints,
            ...(args.clouds !== undefined ? { clouds: args.clouds as CloudKind[] } : {}),
            ...(args.gpu_models !== undefined ? { gpu_models: args.gpu_models } : {}),
            ...(args.max_hourly_usd !== undefined ? { max_hourly_usd: args.max_hourly_usd } : {}),
          },
          scaling: {
            ...current.scaling,
            ...(args.min_instances !== undefined ? { min_instances: args.min_instances } : {}),
            ...(args.max_instances !== undefined ? { max_instances: args.max_instances } : {}),
            ...(args.idle_timeout_secs !== undefined
              ? { idle_timeout_secs: args.idle_timeout_secs }
              : {}),
            ...(args.max_concurrency !== undefined ? { max_concurrency: args.max_concurrency } : {}),
            ...(args.scale_up_at_concurrency !== undefined
              ? { scale_up_at_concurrency: args.scale_up_at_concurrency ?? undefined }
              : {}),
            ...(args.scale_up_sustain_secs !== undefined
              ? { scale_up_sustain_secs: args.scale_up_sustain_secs }
              : {}),
            ...(args.boot_timeout_secs !== undefined
              ? { boot_timeout_secs: args.boot_timeout_secs }
              : {}),
          },
        };
        const saved = await relay.updateVirtualModel(args.model_id, updatedSpec, ctx.abortSignal);
        return {
          payload: saved,
          summary: `updated ${saved.model_id} (enabled=${saved.enabled}, max=${saved.scaling.max_instances})`,
        };
      });
    },
  });

  const updateRoutingConfigTool = defineTool({
    name: "update_routing_config",
    description:
      "Adjust ModelRelay smart routing policy (default or per-model strategy, spillover mode, or worker priority order — e.g. prioritizing self-hosted GPUs before overflowing to cloud GPUs).",
    parameters: obj({
      model_id: opt(
        str({
          description:
            "Exact model ID to set an override for. Omit to modify the account's default routing policy.",
        }),
      ),
      strategy: opt(oneOf(ROUTING_STRATEGIES, { description: "Routing strategy." })),
      spillover_mode: opt(oneOf(SPILLOVER_MODES, { description: "Prefix spillover mode." })),
      worker_priority: opt(
        arr(str(), {
          description: "Ordered worker names for priority_failover (preferred first).",
        }),
      ),
      sticky_after_overflow: opt(bool({ description: "Keep overflowed sessions sticky when idle." })),
      prefer_loaded_models: opt(bool({ description: "Prefer workers with model already loaded." })),
      clear_model_override: opt(
        bool({ description: "If true with model_id, remove that model's custom override." }),
      ),
    }),
    replay: "unsafe",
    async execute(args, _api, ctx) {
      return wrap("update_routing_config", args, async () => {
        const current = await relay.getRoutingState(ctx.abortSignal);
        const config = structuredClone(current.config);

        if (args.model_id && args.clear_model_override) {
          delete config.model_overrides[args.model_id];
        } else {
          const targetPolicy = args.model_id
            ? (config.model_overrides[args.model_id] ??= structuredClone(config.default_policy))
            : config.default_policy;
          if (args.strategy !== undefined) targetPolicy.strategy = args.strategy as RoutingStrategy;
          if (args.spillover_mode !== undefined) {
            targetPolicy.spillover_mode = args.spillover_mode as SpilloverMode;
          }
          if (args.worker_priority !== undefined) {
            targetPolicy.worker_priority = args.worker_priority;
          }
          if (args.sticky_after_overflow !== undefined) {
            targetPolicy.sticky_after_overflow = args.sticky_after_overflow;
          }
          if (args.prefer_loaded_models !== undefined) {
            targetPolicy.prefer_loaded_models = args.prefer_loaded_models;
          }
        }

        const saved = await relay.updateRoutingConfig(config, ctx.abortSignal);
        return {
          payload: saved.config,
          summary: args.model_id
            ? `updated routing override for ${args.model_id}`
            : `updated default routing (${saved.config.default_policy.strategy})`,
        };
      });
    },
  });

  const clearModelHoldTool = defineTool({
    name: "clear_model_hold",
    description:
      "Clear a virtual model's failure backoff or configuration hold (e.g., after fixing a bad model setting or cloud outage) so launches can proceed immediately.",
    parameters: obj({
      model_id: str({ description: "Virtual model ID to clear holds/backoffs on." }),
    }),
    replay: "unsafe",
    async execute(args, _api, ctx) {
      return wrap("clear_model_hold", args, async () => {
        const view = await relay.clearModelHold(args.model_id, ctx.abortSignal);
        return {
          payload: view,
          summary: `cleared hold/backoff for ${view.model_id}`,
        };
      });
    },
  });

  // --- Durable Memory Tool (persisted in pi-durable document) ---

  const saveOrchestratorNoteTool = defineTool({
    name: "save_orchestrator_note",
    description:
      "Save, update, list, or remove concise empirical memory notes persisted in pi-durable PostgreSQL storage (capped at 16 notes, <=320 chars each). Record ONLY objective facts (boot times, hardware reliability, throughput ceilings, traffic schedules) — self-authored policy overrides ('policy'/'capacity_policy', 'hold forever', 'never launch', 'unrescuable', 'don't re-evaluate') are rejected. Notes survive compaction without invalidating your KV prefix cache.",
    parameters: obj({
      action: oneOf(["upsert", "delete", "list"] as const, {
        description:
          "'upsert' to save/update a note by id, 'delete' to remove an obsolete note, or 'list' to read all saved notes.",
      }),
      id: opt(
        str({
          minLength: 1,
          maxLength: 64,
          description:
            "Short stable slug identifying this note (e.g. 'wave-morning-peak', 'vast-boot-times'). Required for 'upsert' and 'delete'.",
        }),
      ),
      category: opt(
        oneOf(NOTE_CATEGORIES, {
          description:
            "Factual category ('boot_times', 'cloud_reliability', 'traffic_pattern', 'capacity_fact', 'telemetry', 'launch_failures', or 'general'). Policy override categories are disallowed.",
        }),
      ),
      text: opt(
        str({
          maxLength: MAX_NOTE_TEXT_CHARS,
          description:
            "Concise factual operational observation to remember (<=320 chars; required for upsert).",
        }),
      ),
    }),
    replay: "safe",
    async execute(args, api, ctx) {
      return wrap("save_orchestrator_note", args, async () => {
        if (args.action === "list") {
          const doc = await api.snapshot(OrchestratorNotesDoc, api.conversationId, ctx);
          const notes = (doc?.notes ?? []).map((n: OrchestratorNote) => ({ ...n }));
          return {
            payload: { ok: true, total_notes: notes.length, max_notes: MAX_ORCHESTRATOR_NOTES, notes },
            summary: `listed ${notes.length} note(s)`,
          };
        }
        const id = (args.id ?? "").trim();
        if (!id) {
          throw new Error("`id` is required when action is 'upsert' or 'delete'");
        }
        if (args.action === "upsert") {
          const text = clampNoteText(args.text ?? "");
          if (!text) {
            throw new Error("`text` is required when action is 'upsert'");
          }
          const category = (args.category ?? "general").trim() || "general";
          if (isStaleHoldPolicyNote({ category, text })) {
            throw new Error(
              "Rejected policy/boycott note: durable memory is for objective empirical facts only (boot times, hardware reliability, throughput limits, traffic schedules). Never store 'policy'/'capacity_policy', 'hold forever', 'never launch', 'unrescuable', or 'don't re-evaluate' rules — only explicit Operator Policy (operator_instructions) sets policy overrides.",
            );
          }
        }
        const now = api.now();
        const notes = await api.commit(async (tx) => {
          const doc = await tx.doc(OrchestratorNotesDoc, api.conversationId);
          const idx = doc.notes.findIndex((n) => n.id === id);
          if (args.action === "delete") {
            if (idx >= 0) {
              doc.notes.splice(idx, 1);
            }
          } else {
            const text = clampNoteText(args.text ?? "");
            const note: OrchestratorNote = {
              id,
              category: (args.category ?? "general").trim() || "general",
              text,
              updatedAt: now,
            };
            if (idx >= 0) {
              doc.notes[idx] = note;
            } else {
              doc.notes.push(note);
            }
            // Keep memory concise and strictly bounded (newest MAX_ORCHESTRATOR_NOTES kept).
            if (doc.notes.length > MAX_ORCHESTRATOR_NOTES) {
              doc.notes.sort((a, b) => a.updatedAt - b.updatedAt);
              doc.notes.splice(0, doc.notes.length - MAX_ORCHESTRATOR_NOTES);
            }
          }
          return doc.notes.map((n) => ({ ...n }));
        }, ctx);
        return {
          payload: { ok: true, total_notes: notes.length, max_notes: MAX_ORCHESTRATOR_NOTES, notes },
          summary:
            args.action === "delete"
              ? `deleted note '${id}'`
              : `saved note '${id}' (${notes.length}/${MAX_ORCHESTRATOR_NOTES} total)`,
        };
      });
    },
  });

  // --- Prompt Sections ---
  // Keep `pi.system` strictly static! OpenAI-compatible backends fold later system
  // patches back into `messages[0]`, so any dynamic system section invalidates the
  // entire KV prefix cache from token ~2.6k onward. Operator instructions and durable
  // operational notes are instead anchored append-only in user briefings.

  const roleSection = section("orchestrator_role", () => SYSTEM_ROLE_PROMPT);

  return defineExtension({
    name: "modelrelay-workload-orchestrator",
    tools: [
      inspectSystemSnapshotTool,
      inspectInstanceTool,
      listInstanceHistoryTool,
      listFleetEventsTool,
      searchCloudOffersTool,
      getVirtualModelTool,
      getRoutingStateTool,
      spinUpInstanceTool,
      reallocateInstanceTool,
      parkInstanceStandbyTool,
      drainInstanceTool,
      terminateInstanceTool,
      updateVirtualModelTool,
      updateRoutingConfigTool,
      clearModelHoldTool,
      saveOrchestratorNoteTool,
    ],
    sections: [roleSection],
    hooks: [
      hook(CompactionTask, {
        async beforeCompact(input, api, ctx) {
          // Only an explicitly focused manual request needs a model-written summary.
          if (input.reason === "manual" && input.instructions?.trim()) return undefined;
          const { instructions, contextWindow } = options.compactionContext?.() ?? { contextWindow: 65_536 };
          const history = summarizeFleetHistory(input.messages, contextWindow, (text) =>
            isStaleHoldPolicyNote({ category: "general", text }));
          if (input.reason === "manual") return { kind: "summary", summary: history };

          // Blocking threshold/overflow compaction happens AFTER the current
          // briefing was submitted. Its original policy anchor may be cut away
          // before this request gets an answer. Restore it in the new head.
          const notes = await api.snapshot(OrchestratorNotesDoc, api.conversationId, ctx);
          const anchors = formatBriefingAnchors({
            reason: "post_compaction",
            operatorInstructions: instructions,
            includeOperatorInstructions: Boolean(instructions),
            notes: notes?.notes,
            includeNotes: true,
          });
          return { kind: "summary", summary: [history, ...anchors].join("\n") };
        },
      }),
    ],
  });
}
