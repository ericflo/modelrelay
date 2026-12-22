/**
 * Formats the comprehensive system state briefing sent as the user message
 * on every periodic poll (every 2m 30s) and every on-demand wake.
 */

import type { OrchestratorNote } from "./extension.js";
import type {
  DistributionStats,
  InstanceView,
  MarketOfferSnapshot,
  ModelQueueSnapshot,
  TriggerContext,
  VirtualModelView,
  WindowedQueueStats,
  WorkloadSnapshot,
} from "./types.js";

/**
 * Append-only policy & memory anchors injected into the user briefing ONLY when
 * needed (session start, immediately after compaction, or when operator
 * instructions / notes changed out-of-band). Keeping these out of `pi.system`
 * keeps `messages[0]` 100% static so KV prefix cache is never invalidated.
 */
export interface BriefingAnchorContext {
  reason: "initial" | "post_compaction" | "updated";
  operatorInstructions?: string;
  includeOperatorInstructions?: boolean;
  notes?: readonly OrchestratorNote[];
  includeNotes?: boolean;
  /** Optional one-time notice when stale hold-forever policy notes were pruned. */
  pruneNotice?: string;
}

const DAY_NAMES = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"] as const;

function fmtNum(v: number | undefined, digits = 1): string {
  if (v === undefined || !Number.isFinite(v)) return "-";
  return Number.isInteger(v) && digits === 0 ? String(v) : v.toFixed(digits);
}

function fmtUsd(v: number | undefined): string {
  if (v === undefined || !Number.isFinite(v)) return "-";
  return `$${v.toFixed(2)}`;
}

function fmtDuration(secs: number | undefined): string {
  if (secs === undefined || !Number.isFinite(secs) || secs < 0) return "-";
  const s = Math.round(secs);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  const remS = s % 60;
  if (m < 60) return remS > 0 ? `${m}m${remS}s` : `${m}m`;
  const h = Math.floor(m / 60);
  const remM = m % 60;
  if (h < 24) return remM > 0 ? `${h}h${remM}m` : `${h}h`;
  const d = Math.floor(h / 24);
  const remH = h % 24;
  return remH > 0 ? `${d}d${remH}h` : `${d}d`;
}

function fmtAge(nowUnix: number, thenUnix: number | undefined): string {
  if (!thenUnix || thenUnix <= 0) return "never";
  return `${fmtDuration(Math.max(0, nowUnix - thenUnix))} ago`;
}

function fmtDist(dist: DistributionStats, digits = 1, unit = ""): string {
  if (!dist || dist.count === 0) {
    return `n=0 (no samples)`;
  }
  const u = unit;
  const parts = [
    ...(dist.current !== undefined ? [`cur=${fmtNum(dist.current, digits)}${u}`] : []),
    `min=${fmtNum(dist.min, digits)}${u}`,
    `avg=${fmtNum(dist.avg, digits)}${u}`,
    `max=${fmtNum(dist.max, digits)}${u}`,
    `stdev=${fmtNum(dist.stdev, digits)}${u}`,
    `p50=${fmtNum(dist.p50, digits)}${u}`,
    `p95=${fmtNum(dist.p95, digits)}${u}`,
    `n=${dist.count}`,
  ];
  return parts.join(" ");
}

function fmtWindowLabel(secs: number): string {
  if (secs === 150) return "2.5m (150s)";
  if (secs % 3600 === 0) return `${secs / 3600}h (${secs}s)`;
  if (secs % 60 === 0) return `${secs / 60}m (${secs}s)`;
  return `${secs}s`;
}

function formatWindowLine(w: WindowedQueueStats): string {
  return [
    `  - ${fmtWindowLabel(w.window_secs)}:`,
    `arrived=${w.arrived} (${fmtNum(w.requests_per_min, 2)} req/min),`,
    `imm=${w.dispatched_immediately}, queued=${w.queued}, done=${w.completed},`,
    `timeout=${w.timed_out}, err=${w.failed}, cancel=${w.cancelled},`,
    `rej_noworker=${w.rejected_no_workers}, rej_qfull=${w.rejected_queue_full}`,
    `\n      queue_depth: ${fmtDist(w.queue_depth, 2)}`,
  ].join(" ");
}

function truncateText(text: string, maxLen: number): string {
  const clean = text.replace(/\s+/g, " ").trim();
  return clean.length > maxLen ? `${clean.slice(0, maxLen - 1)}…` : clean;
}

/** Keep per-ID percentiles separate. A percentile of pooled samples cannot
 * be inferred from the individual percentiles. */
function queueLatency(queues: ModelQueueSnapshot[]): string {
  const waits: string[] = [];
  for (const q of queues) {
    const w = q.windows.find((window) => window.window_secs === 150)?.wait_time_ms;
    if (w?.count && w.p95 !== undefined) waits.push(`${q.model_id}=${fmtNum(w.p95, 0)}ms`);
  }
  return `queue_wait_p95_150s[${waits.join(", ") || "no samples"}]`;
}

function scaleUpCue(vm: VirtualModelView, queues: ModelQueueSnapshot[], now: number): string {
  const { instances_ready, instances_starting, scale_up: up } = vm.status;
  const have = instances_ready + instances_starting;
  if (!vm.enabled || !vm.scaling.scale_up_sustain_secs || !have || have >= vm.scaling.max_instances) return "";
  if (have < vm.scaling.min_instances) return "";
  if (!up) return " [WAIT for scale-up observation]";
  const load = `demand=${up.demand}/${up.required_demand}`;
  if (up.eligible) {
    // Each served ID reports the same worker slots, but its own queue.
    const busy = Math.max(0, ...queues.map((q) => q.in_flight));
    const queued = queues.reduce((total, q) => total + q.queued_now, 0);
    if (queues.length && busy + queued < up.required_demand) return " [WAIT for scale-up — demand fell]";
    return ` [SCALE UP ONE — ${load} sustained for ${fmtDuration(vm.scaling.scale_up_sustain_secs)}]`;
  }
  const remaining = up.eligible_at === undefined
    ? "below threshold"
    : `recheck in ${fmtDuration(Math.max(0, up.eligible_at - now))}`;
  return ` [WAIT for scale-up — ${load}, ${remaining}]`;
}

/** Give one recommendation per model. The same in-flight slots appear under
 * every served ID, so summing across aliases would overstate demand. */
function scaleDownCue(
  vm: VirtualModelView,
  queues: ModelQueueSnapshot[],
  leaseFloor: number,
  now: number,
): string {
  const { scale_down: advice, instances_ready: ready } = vm.status;
  if (!advice || !vm.enabled || vm.status.queued_requests || queues.some((q) => q.queued_now)) {
    return "";
  }
  // A queue snapshot or renewed lease may be newer than the last fleet tick.
  const busy = Math.max(vm.status.in_flight_requests, ...queues.map((q) => q.in_flight));
  const floor = Math.max(1, vm.scaling.min_instances, leaseFloor);
  if (floor >= ready || queues.some((q) => q.ready_workers < ready)) return "";
  const keep = Math.max(floor, advice.keep_ready, ready - advice.eligible);
  const threshold = vm.scaling.scale_up_at_concurrency;
  if (threshold ? busy >= threshold * keep : busy > vm.status.in_flight_requests) return "";

  const next = advice.next_at === undefined
    ? ""
    : ` next surplus check in ${fmtDuration(Math.max(0, advice.next_at - now))}`;
  if (keep >= ready) return next;
  return ` [SCALE DOWN ${ready - keep} of ${ready} ready — surplus for at least ${fmtDuration(vm.scaling.idle_timeout_secs)}, keep at least ${keep}, prefer idle then least busy, graceful drain]${next}`;
}

function formatInstanceLine(
  inst: InstanceView,
  nowUnix: number,
  historical: boolean,
  idleAudit?: string,
): string {
  const gpuDesc = inst.gpu
    ? `${inst.gpu_count}x ${inst.gpu}${inst.vram_gb ? ` (${inst.vram_gb}GB)` : ""}`
    : `${inst.gpu_count}x GPU`;
  const bootSecs =
    inst.ready_at && inst.created_at ? Math.max(0, inst.ready_at - inst.created_at) : undefined;
  const endRef = historical ? inst.ended_at ?? nowUnix : nowUnix;
  const lifetimeSecs = Math.max(0, endRef - inst.created_at);
  const servingSecs =
    inst.ready_at && endRef >= inst.ready_at ? endRef - inst.ready_at : undefined;

  const parts = [
    `  - ${inst.id} [${inst.state}${inst.failed ? ", FAILED" : ""}${inst.outdated ? ", outdated" : ""}]`,
    `model=${inst.model_id || "(warm standby)"}`,
    `cloud=${inst.cloud ?? "unassigned"}${inst.region ? `/${inst.region}` : ""}`,
    `gpu="${gpuDesc}"`,
    `rate=${fmtUsd(inst.hourly_usd)}/hr (cost=${fmtUsd(inst.cost_usd)})`,
  ];
  if (!inst.model_id && inst.last_model_id) parts.push(`last_model=${inst.last_model_id}`);
  if (inst.reassign_to) parts.push(`reassign_to=${inst.reassign_to}`);
  if (inst.image) parts.push(`image=${inst.image}`);
  if (inst.repurposes && inst.repurposes > 0) parts.push(`repurposes=${inst.repurposes}`);
  if (inst.cached_models && inst.cached_models.length > 0) {
    parts.push(`cached=[${inst.cached_models.join(",")}]`);
  }
  if (!historical) {
    parts.push(`in_flight=${inst.in_flight}`);
    parts.push(`age=${fmtDuration(lifetimeSecs)}`);
    if (bootSecs !== undefined) parts.push(`boot=${fmtDuration(bootSecs)}`);
    if (idleAudit) parts.push(idleAudit);
    if (inst.phase) parts.push(`phase=${inst.phase}${inst.detail ? ` (${inst.detail})` : ""}`);
  } else {
    parts.push(`ended=${fmtAge(nowUnix, inst.ended_at)}`);
    parts.push(`total_life=${fmtDuration(lifetimeSecs)}`);
    if (bootSecs !== undefined) parts.push(`boot=${fmtDuration(bootSecs)}`);
    if (servingSecs !== undefined) parts.push(`served=${fmtDuration(servingSecs)}`);
    if (inst.end_reason) parts.push(`reason="${truncateText(inst.end_reason, 140)}"`);
  }
  return parts.join(" | ");
}

/**
 * Render the complete briefing message for a single orchestration turn.
 * Both periodic polls (every 2m 30s) and immediate on-demand
 * wakes use this exact comprehensive structure.
 */
export function formatWorkloadBriefing(
  snapshot: WorkloadSnapshot,
  market: readonly MarketOfferSnapshot[],
  trigger: TriggerContext,
  anchors?: BriefingAnchorContext,
): string {
  const nowMs = snapshot.timestamp_ms || snapshot.timestamp_unix * 1000;
  const nowDate = new Date(nowMs);
  const dow = DAY_NAMES[nowDate.getUTCDay()];
  const nowUnix = snapshot.timestamp_unix;
  const lines: string[] = [];

  // 1. Trigger + Time Header
  if (trigger.kind === "on_demand") {
    const models = [...new Set(trigger.events.map((e) => e.model_id))];
    const reason = trigger.events.some((e) => e.kind === "scale_up_threshold")
      ? "SCALE-UP" : "UNFIT REQUEST";
    lines.push(
      `=== MODELRELAY WORKLOAD BRIEFING [ON-DEMAND ${reason}: ${models.join(", ")}] ===`,
    );
  } else if (trigger.kind === "manual") {
    lines.push(`=== MODELRELAY WORKLOAD BRIEFING [MANUAL TRIGGER: ${trigger.reason}] ===`);
  } else {
    lines.push(
      `=== MODELRELAY WORKLOAD BRIEFING [PERIODIC POLL (${fmtDuration(trigger.intervalSecs)})] ===`,
    );
  }

  lines.push(
    `Current Time: ${nowDate.toISOString()} (${dow}, UTC hour ${String(nowDate.getUTCHours()).padStart(2, "0")}:${String(nowDate.getUTCMinutes()).padStart(2, "0")}, unix=${nowUnix}) | Relay Uptime: ${fmtDuration(snapshot.uptime_secs)} | Account: ${snapshot.account_id}`,
  );

  // 0. Append-only Operator Policy & Durable Memory anchor (only when needed)
  if (anchors) {
    const showPolicy = Boolean(anchors.includeOperatorInstructions);
    const showNotes = Boolean(anchors.includeNotes && anchors.notes && anchors.notes.length > 0);
    const showPruneNotice = Boolean(anchors.pruneNotice?.trim());
    if (showPolicy || showNotes || showPruneNotice) {
      const reasonTag =
        anchors.reason === "post_compaction"
          ? "Restored After Compaction"
          : anchors.reason === "updated"
            ? "Updated"
            : "Session Baseline";
      lines.push("");
      lines.push(`## 0. Operator Policy & Durable Memory (${reasonTag})`);
      if (showPruneNotice) {
        lines.push(`  Policy Hygiene Notice: ${anchors.pruneNotice!.trim()}`);
      }
      if (showPolicy) {
        const policyText = anchors.operatorInstructions?.trim();
        if (policyText) {
          lines.push("  Operator Policy (always honor alongside hard server guardrails):");
          for (const line of policyText.split("\n")) {
            lines.push(`    ${line}`);
          }
        } else {
          lines.push("  Operator Policy: (cleared — default guardrails and judgment apply)");
        }
      }
      if (showNotes && anchors.notes) {
        lines.push("  Durable Operational Memory (factual notes persisted in PostgreSQL across compactions):");
        for (const n of anchors.notes) {
          lines.push(`    - [${n.category}] (${n.id}): ${n.text}`);
        }
      }
    }
  }

  // Track enabled virtual models (including aliases & LoRA modules), active
  // warm leases, and active/starting instance counts for cold-demand cues.
  const ownerByServedModel = new Map<string, string>();
  const servedModelsByOwner = new Map<string, string[]>();
  const mqByModel = new Map(snapshot.model_queues.map((m) => [m.model_id, m]));
  const queuesFor = (owner: string) => (servedModelsByOwner.get(owner) ?? [owner])
    .map((id) => mqByModel.get(id))
    .filter((mq): mq is ModelQueueSnapshot => Boolean(mq));
  const enabledVirtualModels = new Set<string>();
  for (const vm of snapshot.virtual_models) {
    const served: string[] = [vm.model_id];
    for (const alias of vm.additional_models ?? []) {
      if (alias && !served.includes(alias)) served.push(alias);
    }
    for (const lora of Object.keys(vm.lora_modules ?? {})) {
      if (lora && !served.includes(lora)) served.push(lora);
    }
    servedModelsByOwner.set(vm.model_id, served);
    for (const id of served) {
      ownerByServedModel.set(id, vm.model_id);
      if (vm.enabled) enabledVirtualModels.add(id);
    }
  }
  const activeLeases = (snapshot.warm_leases ?? []).filter((l) => l.remaining_secs > 0);
  const leaseInfoByOwner = new Map<
    string,
    { minInstances: number; maxRemainingSecs: number; reasons: string[] }
  >();
  for (const lease of activeLeases) {
    for (const modelId of lease.models) {
      const ownerId = ownerByServedModel.get(modelId) ?? modelId;
      const cur = leaseInfoByOwner.get(ownerId) ?? {
        minInstances: 0,
        maxRemainingSecs: 0,
        reasons: [],
      };
      cur.minInstances = Math.max(cur.minInstances, lease.min_instances);
      cur.maxRemainingSecs = Math.max(cur.maxRemainingSecs, lease.remaining_secs);
      if (lease.reason && !cur.reasons.includes(lease.reason)) {
        cur.reasons.push(lease.reason);
      }
      leaseInfoByOwner.set(ownerId, cur);
    }
  }
  const readyByModel = new Map<string, number>();
  const liveOrStartingByModel = new Map<string, number>();
  let standbyCount = 0;
  for (const inst of snapshot.live_instances) {
    if (inst.state === "standby") {
      standbyCount += 1;
    } else if (inst.state === "draining" && inst.reassign_to) {
      const ownerId = ownerByServedModel.get(inst.reassign_to) ?? inst.reassign_to;
      liveOrStartingByModel.set(
        ownerId,
        (liveOrStartingByModel.get(ownerId) ?? 0) + 1,
      );
    } else if (
      inst.model_id &&
      (inst.state === "ready" || inst.state === "provisioning" || inst.state === "booting")
    ) {
      const ownerId = ownerByServedModel.get(inst.model_id) ?? inst.model_id;
      liveOrStartingByModel.set(ownerId, (liveOrStartingByModel.get(ownerId) ?? 0) + 1);
      if (inst.state === "ready" && inst.worker_id) {
        readyByModel.set(ownerId, (readyByModel.get(ownerId) ?? 0) + 1);
      }
    }
  }
  const standbyCue = standbyCount > 0 ? " [REUSABLE WARM SPARE AVAILABLE]" : "";

  // Trigger specifics for on-demand wakes
  if (trigger.kind === "on_demand") {
    lines.push("");
    lines.push(`## 1. Demand events (${trigger.events.length})`);
    for (const ev of trigger.events.slice(0, 15)) {
      const ownerId = ownerByServedModel.get(ev.model_id) ?? ev.model_id;
      const viaOwner = ownerId !== ev.model_id ? ` (served by virtual model ${ownerId})` : "";
      const kindTag = ev.is_virtual_model
        ? "virtual"
        : ev.is_unified_pool
          ? `grouped(${(ev.pool_member_models ?? []).join(",")})`
          : "real";
      const coldCue =
        ev.kind !== "scale_up_threshold" &&
        ev.is_virtual_model &&
        enabledVirtualModels.has(ev.model_id) &&
        (liveOrStartingByModel.get(ownerId) ?? 0) === 0
          ? ` [COLD WITH QUEUED DEMAND — LAUNCH NOW]${standbyCue}`
          : "";
      lines.push(
        `  - model=${ev.model_id}${viaOwner} [${kindTag}] reason=${ev.kind} req=${ev.request_id} | model_queue=${ev.queue_depth_for_model}, account_queue=${ev.total_account_queue_depth} | ready_workers=${ev.ready_workers_for_model}, slots=${ev.busy_slots_for_model}/${ev.total_slots_for_model}${ev.queue_timeout_secs ? `, queue_timeout=${ev.queue_timeout_secs}s` : ""}${coldCue}`,
      );
    }
    if (trigger.events.length > 15) {
      lines.push(`  ... (${trigger.events.length - 15} more demand events coalesced)`);
    }
  } else if (trigger.kind === "manual") {
    lines.push("");
    lines.push("## 1. Trigger Details");
    lines.push(`  Operator/API requested an immediate orchestration check: ${trigger.reason}`);
  } else {
    lines.push("");
    lines.push("## 1. Trigger Details");
    lines.push(
      `  Scheduled periodic check (cadence ${fmtDuration(trigger.intervalSecs)}). Review queue waves, linger/idle instances, stalled boots, cloud price shifts, and pre-emptive scaling opportunities.`,
    );
  }

  // 2. Fleet Guardrails, Health & Budget
  const s = snapshot.fleet_settings;
  const sp = snapshot.spend;
  const activeCount = snapshot.live_instances.length;
  const hourlyRemaining = Math.max(0, s.max_hourly_usd - sp.current_hourly_usd);
  lines.push("");
  lines.push("## 2. Fleet Guardrails, Health & Spend");
  lines.push(
    `  Fleet Health: ${snapshot.fleet_health.enabled ? "ENABLED" : `DISABLED (${snapshot.fleet_health.reason ?? "unknown"})`} | Account Rentals: ${s.enabled ? "ON" : "OFF (kill switch active)"} | Mode: ${s.orchestrator_mode}`,
  );
  lines.push(
    `  Capacity Caps: instances=${activeCount}/${s.max_instances} | hourly=${fmtUsd(sp.current_hourly_usd)}/${fmtUsd(s.max_hourly_usd)}/hr (headroom=${fmtUsd(hourlyRemaining)}/hr) | per_instance_cap=${fmtUsd(s.max_instance_hourly_usd)}/hr`,
  );
  const reuseOn = s.reuse_instances !== false;
  const maxSpares = s.warm_spare_max_instances ?? 1;
  const spareTtl = s.warm_spare_ttl_secs ?? 300;
  lines.push(
    `  GPU Reuse & Warm Spares: reuse=${reuseOn ? "ON" : "OFF"} | standby=${standbyCount}/${maxSpares} | standby_ttl=${fmtDuration(spareTtl)}`,
  );
  lines.push(
    `  Spend: today=${fmtUsd(sp.today_usd)}${s.daily_budget_usd !== undefined ? `/${fmtUsd(s.daily_budget_usd)} daily cap` : " (no daily cap)"} | 7d=${fmtUsd(sp.last_7d_usd)} | 30d=${fmtUsd(sp.last_30d_usd)} | launches=${sp.total_launches} (failed=${sp.failed_launches})`,
  );
  const configuredClouds = snapshot.credentials.filter((c) => c.configured);
  if (configuredClouds.length > 0) {
    const credBits = configuredClouds.map((c) => {
      const bal =
        c.last_check?.balance_usd !== undefined ? ` bal=${fmtUsd(c.last_check.balance_usd)}` : "";
      const status = !c.enabled
        ? "disabled"
        : c.last_check
          ? c.last_check.ok
            ? "ok"
            : `err:${c.last_check.message}`
          : "unchecked";
      return `${c.provider}(${status}${bal})`;
    });
    lines.push(`  Credentials: ${credBits.join(", ")}`);
  } else {
    lines.push("  Credentials: none configured");
  }

  // 3. Keep latency exclusively in the model-specific sections below.
  lines.push("");
  lines.push("## 3. System-Wide Queue Depth & Throughput (account totals only)");
  if (snapshot.system_windows.length === 0) {
    lines.push("  (no telemetry windows yet)");
  } else {
    for (const w of snapshot.system_windows) {
      lines.push(formatWindowLine(w));
    }
  }

  // 4. Per-Model Queues & Distributions
  lines.push("");
  lines.push("## 4. Per-Model Live Queue & Rolling Stats");
  lines.push("Use only the target model and its served IDs for queue waits. Each wait distribution belongs to the named ID.");
  if (snapshot.model_queues.length === 0) {
    lines.push("  (no model traffic recorded yet)");
  } else {
    const dormantModels: string[] = [];
    for (const mq of snapshot.model_queues) {
      const hasWindowActivity = mq.windows.some(
        (w) =>
          w.arrived > 0 ||
          w.completed > 0 ||
          w.timed_out > 0 ||
          w.failed > 0 ||
          (w.queue_depth.max ?? 0) > 0 ||
          w.wait_time_ms.count > 0,
      );
      if (
        !hasWindowActivity &&
        mq.queued_now === 0 &&
        mq.in_flight === 0 &&
        mq.ready_workers === 0
      ) {
        dormantModels.push(mq.model_id);
        continue;
      }
      const deadlinePart =
        mq.soonest_deadline_remaining_ms !== undefined
          ? ` | soonest_deadline=${fmtDuration(mq.soonest_deadline_remaining_ms / 1000)}`
          : "";
      const oldestPart =
        mq.oldest_wait_ms !== undefined
          ? ` | oldest_wait=${fmtDuration(mq.oldest_wait_ms / 1000)}`
          : "";
      const ownerId = ownerByServedModel.get(mq.model_id) ?? mq.model_id;
      const coldQueuedCue =
        mq.queued_now > 0 &&
        mq.ready_workers === 0 &&
        enabledVirtualModels.has(mq.model_id) &&
        (liveOrStartingByModel.get(ownerId) ?? 0) === 0
          ? ` [COLD WITH QUEUED DEMAND — LAUNCH NOW]${standbyCue}`
          : "";
      lines.push(
        `  * ${mq.model_id}: queued_now=${mq.queued_now}${oldestPart}${deadlinePart} | in_flight=${mq.in_flight}/${mq.total_slots} slots | ready_workers=${mq.ready_workers} | last_req=${fmtAge(nowUnix, mq.last_request_at)}${coldQueuedCue}`,
      );
      for (const w of mq.windows) {
        if (
          w.arrived === 0 &&
          w.completed === 0 &&
          (w.queue_depth.max ?? 0) === 0 &&
          w.wait_time_ms.count === 0 &&
          mq.queued_now === 0
        ) {
          continue;
        }
        lines.push(
          `      [${fmtWindowLabel(w.window_secs)}] rpm=${fmtNum(w.requests_per_min, 2)} arr=${w.arrived} q=${w.queued} done=${w.completed} to=${w.timed_out} err=${w.failed} | q_depth(${fmtDist(w.queue_depth, 1)}) | wait(${fmtDist(w.wait_time_ms, 0, "ms")})`,
        );
      }
    }
    if (dormantModels.length > 0) {
      lines.push(`  Dormant models (0 traffic in 1h, 0 workers, 0 queued): ${dormantModels.join(", ")}`);
    }
  }

  // 5. Virtual Models & Unified Pools / Model Catalog
  lines.push("");
  lines.push("## 5. Virtual Models & Selectable Model Catalog");
  if (snapshot.virtual_models.length === 0) {
    lines.push("  Virtual Models: none registered");
  } else {
    lines.push("  Virtual Models:");
    const notesByModel = new Map(snapshot.model_notes.map((n) => [n.model_id, n]));
    for (const vm of snapshot.virtual_models) {
      const note = notesByModel.get(vm.model_id);
      const gpuSpec = `${vm.constraints.gpu_count}x>=${vm.constraints.min_vram_gb}GB${
        vm.constraints.gpu_models && vm.constraints.gpu_models.length > 0
          ? ` [${vm.constraints.gpu_models.join(",")}]`
          : ""
      }`;
      const cloudsSpec =
        vm.constraints.clouds && vm.constraints.clouds.length > 0
          ? vm.constraints.clouds.join(",")
          : "any";
      const capSpec =
        vm.constraints.max_hourly_usd !== undefined
          ? fmtUsd(vm.constraints.max_hourly_usd)
          : fmtUsd(s.max_instance_hourly_usd);
      const noteBits: string[] = [];
      if (vm.constraints.regions?.length) noteBits.push(`regions=[${vm.constraints.regions.join(",")}]`);
      if (note?.hold) noteBits.push(`HOLD="${note.hold}"`);
      if (note?.failures) noteBits.push(`failures=${note.failures}`);
      if (note?.min_driver_cuda) noteBits.push(`min_cuda=${note.min_driver_cuda}`);
      if (vm.status.last_error) noteBits.push(`last_err="${vm.status.last_error}"`);

      const fromMatch = vm.dockerfile?.match(/^\s*FROM\s+(\S+)/im);
      const imageSpec = vm.image ?? fromMatch?.[1];
      const imageBit = imageSpec ? ` image=${imageSpec}` : "";
      const served = servedModelsByOwner.get(vm.model_id) ?? [vm.model_id];
      const servesBit = served.length > 1 ? ` serves=[${served.slice(1).join(",")}]` : "";
      const scaleUp = vm.scaling.scale_up_at_concurrency;
      const scaleUpBit = (scaleUp ? `, scale_up_at_concurrency=${scaleUp}` : "")
        + (vm.scaling.scale_up_sustain_secs ? `, scale_up_sustain_secs=${vm.scaling.scale_up_sustain_secs}` : "");
      const leaseInfo = leaseInfoByOwner.get(vm.model_id);
      const liveOrStarting = liveOrStartingByModel.get(vm.model_id) ?? 0;
      const leaseFloor = leaseInfo ? Math.min(leaseInfo.minInstances, vm.scaling.max_instances) : 0;
      const leaseCue =
        vm.enabled && leaseInfo
          ? liveOrStarting < leaseFloor
            ? ` [ACTIVE WARM LEASE (min=${leaseFloor}, ${fmtDuration(leaseInfo.maxRemainingSecs)} left) — PRE-WARM NOW]${standbyCue}`
            : ` [WARM LEASE ACTIVE (min=${leaseFloor}, ${fmtDuration(leaseInfo.maxRemainingSecs)} left)]`
          : "";
      const queues = queuesFor(vm.model_id);
      const latency = liveOrStarting || vm.status.queued_requests ? ` | ${queueLatency(queues)}` : "";
      const upCue = liveOrStarting >= leaseFloor ? scaleUpCue(vm, queues, nowUnix) : "";
      const downCue = vm.status.scale_down && readyByModel.get(vm.model_id) === vm.status.instances_ready
        ? scaleDownCue(vm, queues, leaseFloor, nowUnix)
        : "";
      lines.push(
        `  - ${vm.model_id} [${vm.enabled ? vm.status.state : "disabled"}] runtime=${vm.runtime}${imageBit}${servesBit} | ready=${vm.status.instances_ready} starting=${vm.status.instances_starting} queued=${vm.status.queued_requests} in_flight=${vm.status.in_flight_requests} | last_req=${fmtAge(nowUnix, vm.status.last_request_at)} | reqs=(${gpuSpec}, ram=${vm.constraints.min_ram_gb}GB, disk=${vm.constraints.disk_gb}GB, clouds=${cloudsSpec}, cap=${capSpec}/hr) | policy=(min=${vm.scaling.min_instances}, max=${vm.scaling.max_instances}, idle=${vm.scaling.idle_timeout_secs}s, conc=${vm.scaling.max_concurrency ?? "default"}${scaleUpBit})${noteBits.length > 0 ? ` | ${noteBits.join(" ")}` : ""}${latency}${leaseCue}${upCue}${downCue}`,
      );
    }
  }
  if (activeLeases.length > 0) {
    lines.push("  Active Client Warm Leases (protect the minimum per model, surplus replicas may scale down)");
    for (const lease of activeLeases) {
      const why = lease.reason ? ` reason="${truncateText(lease.reason, 100)}"` : "";
      lines.push(
        `  - lease=${lease.lease_id} | models=[${lease.models.join(", ")}] | min=${lease.min_instances} | remaining=${fmtDuration(lease.remaining_secs)}${why}`,
      );
    }
  }

  const nonVirtual = snapshot.model_catalog.filter((m) => m.kind !== "virtual");
  if (nonVirtual.length > 0) {
    lines.push("  Real & Grouped Models:");
    for (const m of nonVirtual) {
      const targets =
        m.pool_targets && m.pool_targets.length > 0 ? ` targets=[${m.pool_targets.join(", ")}]` : "";
      lines.push(
        `  - ${m.model_id} [${m.kind}, ${m.state}] workers=${m.ready_workers} slots=${m.in_flight}/${m.total_slots}${targets}${m.context_window ? ` ctx=${m.context_window}` : ""}`,
      );
    }
  }

  // 6. Connected Workers (Self-Hosted & Managed)
  lines.push("");
  lines.push("## 6. Connected Workers");
  if (snapshot.workers.length === 0) {
    lines.push("  (no workers currently connected)");
  } else {
    for (const w of snapshot.workers) {
      const role = w.managed_instance_id ? `managed:${w.managed_instance_id}` : "self-hosted";
      const ttft = w.avg_ttft_ms !== undefined ? ` ttft=${Math.round(w.avg_ttft_ms)}ms` : "";
      lines.push(
        `  - ${w.worker_name} (${w.worker_id}, ${role}${w.is_draining ? ", DRAINING" : ""}) | slots=${w.in_flight}/${w.max_concurrent}${ttft} | prefixes=${w.warm_prefix_count} | errs=${w.consecutive_errors} | models=[${w.models.join(", ")}]`,
      );
    }
  }

  // 7. Live Rented Cloud Instances
  lines.push("");
  lines.push("## 7. Live Rented Cloud Instances");
  if (snapshot.live_instances.length === 0) {
    lines.push("  (no live rented instances)");
  } else {
    const vmByModel = new Map(snapshot.virtual_models.map((v) => [v.model_id, v]));
    for (const inst of snapshot.live_instances) {
      let idleAudit: string | undefined;
      if (inst.state === "standby") {
        const since = inst.standby_since ?? inst.ready_at ?? inst.created_at;
        const standbySecs = Math.max(0, nowUnix - since);
        const ttl = s.warm_spare_ttl_secs ?? 300;
        const ttlTag =
          ttl > 0 && standbySecs >= ttl
            ? " [STANDBY TTL EXPIRED — TERMINATE]"
            : " [WARM SPARE — READY TO REALLOCATE]";
        idleAudit = `standby=${fmtDuration(standbySecs)}/ttl=${fmtDuration(ttl)}${ttlTag}`;
      } else if (inst.state === "draining" && inst.reassign_to) {
        idleAudit = `draining to switch -> ${inst.reassign_to}`;
      } else if (inst.state === "ready") {
        const vm = vmByModel.get(inst.model_id);
        const memberQueues = queuesFor(inst.model_id);
        const idleTarget = vm?.scaling.idle_timeout_secs ?? 0;
        let lastActivity = Math.max(inst.ready_at ?? inst.created_at, vm?.status.last_request_at ?? 0);
        let arr15m = 0;
        let arr1h = 0;
        let active = inst.in_flight > 0 || (vm?.status.in_flight_requests ?? 0) > 0 ||
          (vm?.status.queued_requests ?? 0) > 0;
        for (const mq of memberQueues) {
          if (mq.last_request_at && mq.last_request_at > lastActivity) {
            lastActivity = mq.last_request_at;
          }
          arr15m += mq.windows.find((w) => w.window_secs === 900)?.arrived ?? 0;
          arr1h += mq.windows.find((w) => w.window_secs === 3600)?.arrived ?? 0;
          active ||= mq.queued_now > 0 || mq.in_flight > 0;
        }
        const idleSecs = active ? 0 : Math.max(0, nowUnix - lastActivity);
        const readyCopies = readyByModel.get(inst.model_id) ?? 0;
        const minimum = vm?.scaling.min_instances ?? 0;
        const leaseInfo = leaseInfoByOwner.get(inst.model_id);
        const leaseFloor = leaseInfo
          ? Math.min(leaseInfo.minInstances, vm?.scaling.max_instances ?? leaseInfo.minInstances)
          : 0;
        const base = `model_idle=${fmtDuration(idleSecs)}${idleTarget > 0 ? `/target=${fmtDuration(idleTarget)}` : ""} (15m_arr=${arr15m}, 1h_arr=${arr1h})`;
        if (leaseInfo && readyCopies <= leaseFloor) {
          idleAudit = `${base} [PINNED BY WARM LEASE (${fmtDuration(leaseInfo.maxRemainingSecs)} left) — DO NOT DRAIN/REALLOCATE]`;
        } else if (minimum > 0 && readyCopies <= minimum) {
          idleAudit = `${base} [PINNED BY MIN_INSTANCES — DO NOT DRAIN/REALLOCATE]`;
        } else if (vm?.status.scale_down || active) {
          // Only the sustained surplus in Section 5 can justify a trim
          // while the model is serving traffic.
          idleAudit = base;
        } else if (readyCopies > Math.max(1, minimum, leaseFloor) && idleTarget > 0 && idleSecs >= idleTarget) {
          idleAudit = `${base} [EXCESS SPARE: ${readyCopies} live boxes idle past target — scale down]`;
        } else if (!leaseInfo && idleSecs >= 3600 && arr1h === 0) {
          idleAudit = `${base} [DORMANT >=1h, 0 req/1h — WIND DOWN]`;
        } else if (
          !leaseInfo &&
          idleTarget > 0 &&
          arr15m === 0 &&
          (idleSecs >= Math.max(idleTarget * 2, 900) || idleSecs >= 1800)
        ) {
          const mult = (idleSecs / idleTarget).toFixed(1);
          idleAudit = `${base} [IDLE ${mult}x OVER TARGET, 0 req/15m — WIND DOWN]`;
        } else if (!leaseInfo && idleTarget > 0 && idleSecs >= idleTarget) {
          idleAudit = `${base} [past idle target]`;
        } else {
          idleAudit = base;
        }
      }
      lines.push(formatInstanceLine(inst, nowUnix, false, idleAudit));
    }
  }

  // 8. Cloud Costs & Availability (Recently Refreshed)
  lines.push("");
  lines.push("## 8. Cloud Costs & Availability (Recent Market Quotes)");
  if (market.length === 0) {
    lines.push("  (no enabled virtual models / no cloud market quotes)");
  } else {
    const activeModelIds = new Set<string>();
    for (const inst of snapshot.live_instances) {
      if (inst.model_id) activeModelIds.add(inst.model_id);
      if (inst.reassign_to) activeModelIds.add(inst.reassign_to);
    }
    for (const mq of snapshot.model_queues) {
      if (mq.queued_now > 0 || mq.in_flight > 0 || mq.windows.some((w) => w.arrived > 0)) {
        activeModelIds.add(mq.model_id);
        const ownerId = ownerByServedModel.get(mq.model_id);
        if (ownerId) activeModelIds.add(ownerId);
      }
    }
    for (const ownerId of leaseInfoByOwner.keys()) {
      activeModelIds.add(ownerId);
    }
    if (trigger.kind === "on_demand") {
      for (const ev of trigger.events) {
        activeModelIds.add(ev.model_id);
        const ownerId = ownerByServedModel.get(ev.model_id);
        if (ownerId) activeModelIds.add(ownerId);
      }
    }

    for (const m of market) {
      const ageLabel = m.age_secs >= 0 ? `refreshed ${fmtDuration(m.age_secs)} ago` : "uncached";
      const gpuFilter =
        m.constraints.gpu_models && m.constraints.gpu_models.length > 0
          ? ` gpus=[${m.constraints.gpu_models.join(",")}]`
          : "";
      const regionFilter = m.constraints.regions?.length ? `, regions=[${m.constraints.regions.join(",")}]` : "";
      const cloudsFilter =
        m.constraints.clouds && m.constraints.clouds.length > 0
          ? `, clouds=[${m.constraints.clouds.join(",")}]`
          : "";
      lines.push(
        `  * For [${m.model_ids.join(", ")}] (${m.constraints.gpu_count}x>=${m.constraints.min_vram_gb}GB${gpuFilter}, disk=${m.constraints.disk_gb}GB${cloudsFilter}${regionFilter}) — ${ageLabel}:`,
      );
      if (m.error) {
        lines.push(`      warning: ${m.error}`);
      }
      const isHotTier = m.model_ids.some((id) => activeModelIds.has(id));
      const offerCap = isHotTier ? 5 : 3;
      if (m.offers.length === 0) {
        lines.push("      (no matching offers currently available)");
      } else {
        for (const o of m.offers.slice(0, offerCap)) {
          const offerIdPart = o.offer_id ? ` offer_id=${o.offer_id}` : "";
          const fixedPart = o.fixed_usd > 0 ? ` +${fmtUsd(o.fixed_usd)} fixed` : "";
          const extras = [o.region, o.trust, o.availability ? `avail=${o.availability}` : undefined]
            .filter(Boolean)
            .join(", ");
          lines.push(
            `      - ${o.cloud}: ${o.gpu_count}x ${o.gpu} (${o.vram_gb}GB) @ ${fmtUsd(o.hourly_usd)}/hr${fixedPart}${extras ? ` [${extras}]` : ""}${offerIdPart}`,
          );
        }
        if (m.offers.length > offerCap) {
          lines.push(`      ... (+${m.offers.length - offerCap} more offers; use search_cloud_offers to inspect)`);
        }
      }
      // Omit redundant "not among the clouds these constraints allow" boilerplate
      // because allowed clouds are already declared on the tier header.
      const notableSkipped = m.skipped.filter(
        (sk) => !sk.reason.toLowerCase().includes("not among the clouds these constraints allow"),
      );
      if (notableSkipped.length > 0) {
        lines.push(
          `      skipped clouds: ${notableSkipped.map((sk) => `${sk.cloud}(${sk.reason})`).join(", ")}`,
        );
      }
    }
  }

  // 9. Recent History of Machine Rental, Expiry, Cooldowns & Events
  lines.push("");
  lines.push("## 9. Recent Rental & Expiry History, Cooldowns & Fleet Events");
  if (snapshot.recent_instances.length === 0) {
    lines.push("  Recent Terminated/Expired Instances: none");
  } else {
    lines.push("  Recent Terminated/Expired Instances (newest first):");
    for (const inst of snapshot.recent_instances.slice(0, 8)) {
      lines.push(formatInstanceLine(inst, nowUnix, true));
    }
    if (snapshot.recent_instances.length > 8) {
      lines.push(`  ... (+${snapshot.recent_instances.length - 8} older; use list_instance_history to inspect)`);
    }
  }
  if (snapshot.host_cooldowns.length > 0) {
    lines.push(
      `  Active Host/Class Cooldowns: ${snapshot.host_cooldowns
        .map((c) => `${c.offer_key}(strikes=${c.strikes}, ${fmtDuration(c.remaining_secs)} left)`)
        .join("; ")}`,
    );
  }
  if (snapshot.cloud_strikes.length > 0) {
    lines.push(
      `  Cloud Strikes: ${snapshot.cloud_strikes
        .map(
          (c) =>
            `${c.model_id}@${c.cloud}(strikes=${c.strikes}${
              c.remaining_secs > 0 ? `, set_aside=${fmtDuration(c.remaining_secs)}` : ""
            })`,
        )
        .join("; ")}`,
    );
  }
  if (snapshot.recent_events.length > 0) {
    const endedInstanceIds = new Set(
      snapshot.recent_events
        .filter((ev) => ev.kind === "ended" && ev.instance_id)
        .map((ev) => ev.instance_id!),
    );
    const dedupedEvents = snapshot.recent_events.filter(
      (ev) => !(ev.kind === "ending" && ev.instance_id && endedInstanceIds.has(ev.instance_id)),
    );
    lines.push("  Recent Fleet Events (newest first):");
    for (const ev of dedupedEvents.slice(0, 8)) {
      const target = [ev.model_id, ev.instance_id, ev.cloud].filter(Boolean).join("/");
      lines.push(
        `  - ${fmtAge(nowUnix, ev.at)} [${ev.kind}]${target ? ` (${target})` : ""}: ${truncateText(ev.message, 180)}`,
      );
    }
  }

  // 10. Smart Routing Telemetry
  const rt = snapshot.routing.telemetry;
  const cacheHitRate =
    rt.verified_prompt_tokens && rt.verified_prompt_tokens > 0
      ? `${(((rt.verified_cached_prompt_tokens ?? 0) / rt.verified_prompt_tokens) * 100).toFixed(1)}%`
      : "n/a";
  lines.push("");
  lines.push("## 10. Routing & Cache Telemetry");
  lines.push(
    `  Default Strategy: ${snapshot.routing.config.default_policy.strategy} (spillover=${snapshot.routing.config.default_policy.spillover_mode}) | Groups: ${snapshot.routing.config.groups.length} | Model Overrides: ${Object.keys(snapshot.routing.config.model_overrides).length}`,
  );
  lines.push(
    `  Totals: routed=${rt.total_routed}, prefix_hits=${rt.prefix_hits}, session_hits=${rt.session_hits}, spillovers=${rt.concurrent_spillovers}, cold_spreads=${rt.cold_spreads}, verified_prompt_cache_hit=${cacheHitRate}`,
  );

  lines.push("");
  lines.push(
    "Analyze the situation and take any warranted tool actions (or no actions if capacity and spend are already optimal). End with a concise 1–3 sentence summary of your assessment and actions taken.",
  );

  return lines.join("\n");
}
