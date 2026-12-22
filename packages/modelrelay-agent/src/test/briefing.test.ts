import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { formatWorkloadBriefing } from "../briefing.js";
import { constraintProfileKey } from "../market-cache.js";
import { clampNoteText, isStaleHoldPolicyNote, MAX_NOTE_TEXT_CHARS } from "../extension.js";
import type { MarketOfferSnapshot, WorkloadSnapshot } from "../types.js";

function sampleSnapshot(): WorkloadSnapshot {
  return {
    account_id: "acct-demo",
    timestamp_unix: 1_760_000_000,
    timestamp_ms: 1_760_000_000_000,
    uptime_secs: 7_200,
    fleet_health: { enabled: true },
    fleet_settings: {
      enabled: true,
      max_instances: 6,
      max_hourly_usd: 15.0,
      max_instance_hourly_usd: 3.5,
      daily_budget_usd: 100.0,
      orchestrator_mode: "agentic",
      agentic: {
        model_id: "brain-group",
        thinking_level: "low",
        poll_interval_secs: 150,
        on_demand_cooldown_secs: 15,
        auto_bootstrap_agent_model: true,
      },
    },
    system_windows: [
      {
        window_secs: 150,
        queue_depth: {
          count: 150,
          current: 3,
          min: 0,
          avg: 1.4,
          max: 5,
          stdev: 1.25,
          p50: 1,
          p95: 4,
        },
        wait_time_ms: {
          count: 18,
          current: 4200,
          min: 120,
          avg: 1850,
          max: 6400,
          stdev: 1410,
          p50: 1500,
          p95: 5900,
        },
        arrived: 25,
        dispatched_immediately: 7,
        queued: 18,
        completed: 22,
        timed_out: 0,
        failed: 1,
        cancelled: 0,
        rejected_no_workers: 0,
        rejected_queue_full: 0,
        requests_per_min: 10.0,
      },
    ],
    model_queues: [
      {
        model_id: "acme/qwen-72b",
        queued_now: 3,
        oldest_wait_ms: 8500,
        soonest_deadline_remaining_ms: 891_500,
        in_flight: 4,
        total_slots: 4,
        ready_workers: 1,
        last_request_at: 1_759_999_995,
        windows: [
          {
            window_secs: 150,
            queue_depth: {
              count: 150,
              current: 3,
              min: 0,
              avg: 1.4,
              max: 5,
              stdev: 1.25,
              p50: 1,
              p95: 4,
            },
            wait_time_ms: {
              count: 18,
              current: 4200,
              min: 120,
              avg: 1850,
              max: 6400,
              stdev: 1410,
              p50: 1500,
              p95: 5900,
            },
            arrived: 25,
            dispatched_immediately: 7,
            queued: 18,
            completed: 22,
            timed_out: 0,
            failed: 1,
            cancelled: 0,
            rejected_no_workers: 0,
            rejected_queue_full: 0,
            requests_per_min: 10.0,
          },
        ],
      },
    ],
    model_catalog: [
      {
        model_id: "acme/qwen-72b",
        kind: "virtual",
        state: "ready",
        ready_workers: 1,
        total_slots: 4,
        in_flight: 4,
        context_window: 32768,
        reasoning: true,
      },
      {
        model_id: "local-llama-8b",
        kind: "real",
        state: "ready",
        ready_workers: 1,
        total_slots: 2,
        in_flight: 0,
        context_window: 65536,
      },
      {
        model_id: "brain-group",
        kind: "grouped",
        state: "ready",
        ready_workers: 2,
        total_slots: 6,
        in_flight: 4,
        pool_targets: ["local-llama-8b", "acme/qwen-72b"],
      },
    ],
    workers: [
      {
        worker_id: "w-1",
        worker_name: "runpod-a100-1",
        provider: "vllm",
        models: ["acme/qwen-72b"],
        in_flight: 4,
        max_concurrent: 4,
        is_draining: false,
        managed_instance_id: "inst-live-1",
        avg_ttft_ms: 412,
        warm_prefix_count: 12,
        consecutive_errors: 0,
      },
    ],
    virtual_models: [
      {
        model_id: "acme/qwen-72b",
        runtime: "vllm",
        source: "Qwen/Qwen2.5-72B-Instruct",
        constraints: {
          gpu_count: 1,
          min_vram_gb: 80,
          gpu_models: ["A100", "H100"],
          min_cpu_cores: 8,
          min_ram_gb: 64,
          disk_gb: 150,
          max_hourly_usd: 2.5,
          clouds: ["runpod", "vast"],
        },
        scaling: {
          min_instances: 0,
          max_instances: 4,
          idle_timeout_secs: 600,
          max_concurrency: 4,
          cold_start_timeout_secs: 900,
          boot_timeout_secs: 2400,
          hedge_after_secs: 420,
        },
        enabled: true,
        account_id: "acct-demo",
        created_at: 1_759_900_000,
        updated_at: 1_759_900_000,
        status: {
          state: "ready",
          instances_ready: 1,
          instances_starting: 0,
          queued_requests: 3,
          in_flight_requests: 4,
          last_request_at: 1_759_999_995,
        },
      },
    ],
    live_instances: [
      {
        id: "inst-live-1",
        account_id: "acct-demo",
        model_id: "acme/qwen-72b",
        runtime: "vllm",
        cloud: "runpod",
        name: "mr-qwen-1",
        state: "ready",
        gpu: "A100 80GB",
        gpu_count: 1,
        vram_gb: 80,
        region: "US-TX",
        hourly_usd: 1.69,
        fixed_usd: 0,
        cost_usd: 0.85,
        created_at: 1_759_998_000,
        rented_at: 1_759_998_005,
        ready_at: 1_759_998_140,
        failed: false,
        worker_id: "w-1",
        in_flight: 4,
      },
    ],
    recent_instances: [
      {
        id: "inst-old-9",
        account_id: "acct-demo",
        model_id: "acme/qwen-72b",
        runtime: "vllm",
        cloud: "vast",
        name: "mr-qwen-old",
        state: "terminated",
        gpu: "A100 80GB",
        gpu_count: 1,
        vram_gb: 80,
        region: "EU-DE",
        hourly_usd: 1.45,
        fixed_usd: 0,
        cost_usd: 0.42,
        created_at: 1_759_990_000,
        rented_at: 1_759_990_010,
        ready_at: 1_759_990_200,
        ended_at: 1_759_991_040,
        end_reason: "wave finished — drained by agent",
        failed: false,
        in_flight: 0,
      },
    ],
    spend: {
      today_usd: 4.12,
      last_7d_usd: 18.5,
      last_30d_usd: 64.0,
      total_usd: 120.0,
      current_hourly_usd: 1.69,
      active_instances: 1,
      total_launches: 12,
      failed_launches: 1,
      by_cloud: [],
      by_model: [],
      daily: [],
    },
    credentials: [
      {
        provider: "runpod",
        title: "RunPod",
        configured: true,
        enabled: true,
        last_check: { ok: true, message: "ok", balance_usd: 42.5, checked_at: 1_759_999_000 },
      },
    ],
    recent_events: [
      {
        id: 55,
        at: 1_759_998_140,
        account_id: "acct-demo",
        kind: "instance_ready",
        model_id: "acme/qwen-72b",
        instance_id: "inst-live-1",
        cloud: "runpod",
        message: "worker connected after 140s",
      },
    ],
    host_cooldowns: [
      {
        offer_key: "vast:host-999",
        strikes: 2,
        set_aside_until: 1_760_000_600,
        remaining_secs: 600,
      },
    ],
    cloud_strikes: [
      {
        model_id: "acme/qwen-72b",
        cloud: "vast",
        strikes: 1,
        set_aside_until: 0,
        remaining_secs: 0,
      },
    ],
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
        total_routed: 200,
        prefix_hits: 140,
        session_hits: 25,
        concurrent_spillovers: 12,
        warm_busy_stickies: 8,
        cold_spreads: 15,
        priority_primaries: 0,
        priority_overflows: 0,
        least_loaded_routes: 0,
        round_robin_routes: 0,
        queued_prefix_matches: 10,
        queued_fifo_dispatches: 5,
        context_guard_skips: 0,
        total_matched_prefix_bytes: 500_000,
        tracked_prefix_nodes: 32,
        verified_cached_prompt_tokens: 80_000,
        verified_prompt_tokens: 100_000,
      },
    },
  };
}

function sampleMarket(): MarketOfferSnapshot[] {
  return [
    {
      model_ids: ["acme/qwen-72b"],
      constraints: {
        gpu_count: 1,
        min_vram_gb: 80,
        gpu_models: ["A100", "H100"],
        min_cpu_cores: 8,
        min_ram_gb: 64,
        disk_gb: 150,
        max_hourly_usd: 2.5,
        clouds: ["runpod", "vast"],
      },
      fetched_at_ms: 1_759_999_970_000,
      age_secs: 30,
      offers: [
        {
          offer_id: "vast-offer-42",
          cloud: "vast",
          gpu: "A100 SXM4",
          gpu_count: 1,
          vram_gb: 80,
          hourly_usd: 1.39,
          fixed_usd: 0,
          region: "US-CA",
          trust: "verified",
          availability: "high",
        },
        {
          offer_id: "rp-offer-7",
          cloud: "runpod",
          gpu: "A100 80GB",
          gpu_count: 1,
          vram_gb: 80,
          hourly_usd: 1.69,
          fixed_usd: 0,
          region: "US-TX",
          trust: "secure",
          availability: "medium",
        },
      ],
      skipped: [{ cloud: "lium", reason: "no credential" }],
    },
  ];
}

describe("formatWorkloadBriefing", () => {
  it("separates regional market quotes and shows the placement limits", () => {
    const snap = sampleSnapshot();
    const market = sampleMarket();
    const constraints = market[0]!.constraints;
    const us = { ...constraints, regions: ["US"] };
    assert.notEqual(constraintProfileKey(us), constraintProfileKey(constraints));
    assert.notEqual(constraintProfileKey(us), constraintProfileKey({ ...us, regions: ["CA"] }));
    assert.notEqual(constraintProfileKey(us), constraintProfileKey({ ...us, min_cuda_version: "12.8" }));
    assert.equal(constraintProfileKey(us), constraintProfileKey({ ...us, regions: [" us "] }));
    market[0]!.constraints = us;
    snap.virtual_models[0]!.constraints = us;
    const text = formatWorkloadBriefing(snap, market, {
      kind: "poll", intervalSecs: 150, scheduledAtMs: snap.timestamp_ms,
    });
    assert.equal(text.match(/regions=\[US\]/g)?.length, 2);
  });

  it("formats periodic 2.5m poll with full distribution stats, market freshness, and rental history", () => {
    const text = formatWorkloadBriefing(sampleSnapshot(), sampleMarket(), {
      kind: "poll",
      intervalSecs: 150,
      scheduledAtMs: 1_760_000_000_000,
    });

    assert.match(text, /PERIODIC POLL \(2m30s\)/);
    assert.match(text, /Current Time: 2025-10-09T/);
    assert.match(text, /min=0\.00 avg=1\.40 max=5\.00 stdev=1\.25 p50=1\.00 p95=4\.00/);
    assert.match(text, /wait\(cur=4200ms min=120ms avg=1850ms max=6400ms stdev=1410ms/);
    assert.match(text, /refreshed 30s ago/);
    assert.match(text, /offer_id=vast-offer-42/);
    assert.match(text, /inst-old-9 \[terminated\]/);
    assert.match(text, /wave finished — drained by agent/);
    assert.match(text, /vast:host-999\(strikes=2, 10m left\)/);
    assert.match(text, /brain-group \[grouped, ready\]/);
    assert.match(text, /verified_prompt_cache_hit=80\.0%/);
  });

  it("formats on-demand unfitted request wake with exact request and queue details", () => {
    const text = formatWorkloadBriefing(sampleSnapshot(), sampleMarket(), {
      kind: "on_demand",
      events: [
        {
          seq: 12,
          at: 1_760_000_000,
          at_ms: 1_760_000_000_120,
          account_id: "acct-demo",
          model_id: "acme/qwen-72b",
          request_id: "req-999",
          kind: "slots_full",
          is_virtual_model: true,
          is_unified_pool: false,
          queue_depth_for_model: 4,
          total_account_queue_depth: 4,
          ready_workers_for_model: 1,
          total_slots_for_model: 4,
          busy_slots_for_model: 4,
          queue_timeout_secs: 900,
        },
      ],
    });

    assert.match(text, /ON-DEMAND UNFIT REQUEST: acme\/qwen-72b/);
    assert.match(text, /reason=slots_full req=req-999/);
    assert.match(text, /model_queue=4, account_queue=4/);
    assert.match(text, /slots=4\/4, queue_timeout=900s/);
    // Still includes all comprehensive sections on demand!
    assert.match(text, /## 3\. System-Wide Queue Depth/);
    assert.match(text, /## 8\. Cloud Costs & Availability/);
    assert.match(text, /## 9\. Recent Rental & Expiry History/);
  });

  it("separates one model's queue latency from unrelated delays and honors the fleet timer", () => {
    const snap = sampleSnapshot();
    const vm = snap.virtual_models[0]!;
    const primary = snap.model_queues[0]!;
    const render = () => formatWorkloadBriefing(snap, sampleMarket(), {
      kind: "poll", intervalSecs: 150, scheduledAtMs: snap.timestamp_ms,
    });
    vm.scaling.scale_up_at_concurrency = 3;
    vm.scaling.scale_up_sustain_secs = 60;
    vm.status.instances_ready = 1;
    vm.status.instances_starting = 0;
    vm.status.queued_requests = 0;
    vm.status.in_flight_requests = 3;
    vm.lora_modules = { scenes: "org/adapter" };
    vm.additional_models = ["alias"];
    primary.in_flight = 3;
    primary.queued_now = 0;
    primary.windows[0]!.wait_time_ms = { count: 0 };
    const scenes = structuredClone(primary);
    scenes.model_id = "scenes";
    scenes.windows[0]!.wait_time_ms = { count: 22, p95: 0 };
    const alias = structuredClone(primary);
    alias.model_id = "alias";
    alias.windows[0]!.wait_time_ms = { count: 2, p95: 85 };
    const other = structuredClone(primary);
    other.model_id = "unrelated";
    other.windows[0]!.wait_time_ms = { count: 6, p95: 40932 };
    snap.model_queues.push(other, alias, scenes);
    snap.system_windows[0]!.wait_time_ms = { count: 30, p95: 33750 };
    vm.status.scale_up = { demand: 3, required_demand: 3, eligible_at: snap.timestamp_unix + 30, eligible: false };
    const text = render();
    assert.doesNotMatch(text, /33750ms/);
    assert.match(text, /40932ms/);
    assert.match(text, /queue_wait_p95_150s\[alias=85ms, scenes=0ms\] \[WAIT .*demand=3\/3, recheck in 30s/);
    assert.doesNotMatch(text, /SCALE UP ONE/);
    vm.status.scale_up.eligible = true;
    vm.status.scale_up.eligible_at = snap.timestamp_unix;
    assert.match(render(), /SCALE UP ONE .*demand=3\/3 sustained for 1m/);
    for (const q of [primary, alias, scenes]) q.in_flight = 1;
    assert.match(render(), /WAIT .*demand fell/);
    assert.doesNotMatch(render(), /SCALE UP ONE/);
    alias.windows = [];
    scenes.windows = [];
    assert.match(render(), /queue_wait_p95_150s\[no samples\]/);
  });

  it("reports early scaling at three of four slots with no waiting request", () => {
    const snapshot = sampleSnapshot();
    const model = snapshot.virtual_models[0]!;
    model.scaling.scale_up_at_concurrency = 3;
    model.status.queued_requests = 0;
    model.status.in_flight_requests = 3;
    const text = formatWorkloadBriefing(snapshot, sampleMarket(), {
      kind: "on_demand",
      events: [{
        seq: 13,
        at: snapshot.timestamp_unix,
        at_ms: snapshot.timestamp_ms,
        account_id: snapshot.account_id,
        model_id: model.model_id,
        request_id: "req-3",
        kind: "scale_up_threshold",
        is_virtual_model: true,
        is_unified_pool: false,
        queue_depth_for_model: 0,
        total_account_queue_depth: 0,
        ready_workers_for_model: 1,
        total_slots_for_model: 4,
        busy_slots_for_model: 3,
      }],
    });
    assert.match(text, /ON-DEMAND SCALE-UP/);
    assert.match(text, /reason=scale_up_threshold.*model_queue=0.*slots=3\/4/);
    assert.match(text, /conc=4, scale_up_at_concurrency=3/);
  });

  it("anchors operator policy and durable memory append-only and collapses dormant models", () => {
    const snap = sampleSnapshot();
    snap.model_queues.push({
      model_id: "acme/dormant-model",
      queued_now: 0,
      in_flight: 0,
      total_slots: 0,
      ready_workers: 0,
      windows: [
        {
          window_secs: 150,
          queue_depth: { count: 0 },
          wait_time_ms: { count: 0 },
          arrived: 0,
          dispatched_immediately: 0,
          queued: 0,
          completed: 0,
          timed_out: 0,
          failed: 0,
          cancelled: 0,
          rejected_no_workers: 0,
          rejected_queue_full: 0,
          requests_per_min: 0,
        },
      ],
    });

    const text = formatWorkloadBriefing(
      snap,
      sampleMarket(),
      { kind: "poll", intervalSecs: 150, scheduledAtMs: 1_760_000_000_000 },
      {
        reason: "post_compaction",
        operatorInstructions: "Prefer RunPod within 20%.",
        includeOperatorInstructions: true,
        notes: [
          {
            id: "boot-times",
            category: "cloud_reliability",
            text: "A100X on Vast boots in 11m",
            updatedAt: 1_760_000_000_000,
          },
        ],
        includeNotes: true,
      },
    );

    assert.match(text, /## 0\. Operator Policy & Durable Memory \(Restored After Compaction\)/);
    assert.match(text, /Prefer RunPod within 20%\./);
    assert.match(text, /\[cloud_reliability\] \(boot-times\): A100X on Vast boots in 11m/);
    assert.match(text, /Dormant models \(0 traffic in 1h, 0 workers, 0 queued\): acme\/dormant-model/);
    assert.doesNotMatch(text, /\* acme\/dormant-model:/);
  });

  it("flags dormant instances, excess spares, and prune notices clearly for idle scale-down", () => {
    const snap = sampleSnapshot();
    const now = snap.timestamp_unix;
    const baseVm = snap.virtual_models[0]!;
    const baseQueue = snap.model_queues[0]!;
    const baseInst = snap.live_instances[0]!;
    baseVm.status = {
      state: "ready", instances_ready: 2, instances_starting: 0, queued_requests: 0,
      in_flight_requests: 0, last_request_at: now - 1_200,
    };
    // Dormant image model: idle 5 hours, 0 traffic in 1h, 120s idle target
    snap.virtual_models.push({
      ...baseVm,
      model_id: "acme/dormant-img",
      status: { ...baseVm.status, instances_ready: 1, last_request_at: now - 18_000 },
      scaling: { ...baseVm.scaling, idle_timeout_secs: 120 },
    });
    snap.model_queues.push({
      model_id: "acme/dormant-img",
      queued_now: 0,
      in_flight: 0,
      total_slots: 1,
      ready_workers: 1,
      last_request_at: now - 18_000,
      windows: [
        {
          window_secs: 150,
          queue_depth: { count: 150, max: 0 },
          wait_time_ms: { count: 0 },
          arrived: 0,
          dispatched_immediately: 0,
          queued: 0,
          completed: 0,
          timed_out: 0,
          failed: 0,
          cancelled: 0,
          rejected_no_workers: 0,
          rejected_queue_full: 0,
          requests_per_min: 0,
        },
        {
          window_secs: 900,
          queue_depth: { count: 900, max: 0 },
          wait_time_ms: { count: 0 },
          arrived: 0,
          dispatched_immediately: 0,
          queued: 0,
          completed: 0,
          timed_out: 0,
          failed: 0,
          cancelled: 0,
          rejected_no_workers: 0,
          rejected_queue_full: 0,
          requests_per_min: 0,
        },
        {
          window_secs: 3600,
          queue_depth: { count: 3600, max: 0 },
          wait_time_ms: { count: 0 },
          arrived: 0,
          dispatched_immediately: 0,
          queued: 0,
          completed: 0,
          timed_out: 0,
          failed: 0,
          cancelled: 0,
          rejected_no_workers: 0,
          rejected_queue_full: 0,
          requests_per_min: 0,
        },
      ],
    });
    // Excess spares on acme/qwen-72b: 2 idle boxes past 600s idle target
    baseQueue.queued_now = 0;
    baseQueue.in_flight = 0;
    baseQueue.last_request_at = now - 1_200;
    snap.live_instances = [
      { ...baseInst, id: "inst-qwen-1", in_flight: 0 },
      { ...baseInst, id: "inst-qwen-2", in_flight: 0 },
      {
        ...baseInst,
        id: "inst-img-1",
        model_id: "acme/dormant-img",
        in_flight: 0,
        ready_at: now - 19_000,
        created_at: now - 19_100,
      },
    ];

    const text = formatWorkloadBriefing(
      snap,
      sampleMarket(),
      { kind: "poll", intervalSecs: 150, scheduledAtMs: now * 1000 },
      {
        reason: "updated",
        pruneNotice: "Pruned 12 stale hold-forever policy notes.",
      },
    );

    assert.match(text, /Policy Hygiene Notice: Pruned 12 stale hold-forever policy notes\./);
    assert.match(text, /inst-qwen-1.*\[EXCESS SPARE: 2 live boxes idle past target — scale down\]/);
    assert.match(text, /inst-img-1.*\[DORMANT >=1h, 0 req\/1h — WIND DOWN\]/);
  });

  it("distinguishes sustained spare capacity from model silence and protects the remaining replicas", () => {
    const snap = sampleSnapshot();
    const vm = snap.virtual_models[0]!;
    const now = snap.timestamp_unix;
    vm.additional_models = ["chat"];
    vm.scaling.scale_up_at_concurrency = 3;
    vm.status.instances_ready = 2;
    vm.status.queued_requests = 0;
    vm.status.in_flight_requests = 2;
    vm.status.scale_down = { keep_ready: 1, eligible: 0, next_at: now + 30 };
    const mq = snap.model_queues[0]!;
    mq.queued_now = 0;
    mq.ready_workers = 2;
    mq.in_flight = 2;
    snap.model_queues.push({ ...mq, model_id: "chat", last_request_at: now });
    snap.live_instances[0]!.in_flight = 1;
    snap.live_instances.push({ ...snap.live_instances[0]!, id: "inst-live-2", worker_id: "w-2" });
    snap.workers[0]!.in_flight = 1;
    snap.workers.push({ ...snap.workers[0]!, worker_id: "w-2", managed_instance_id: "inst-live-2" });
    snap.warm_leases = [{
      lease_id: "session", account_id: snap.account_id, models: ["chat"], min_instances: 1,
      ttl_secs: 900, created_at: now, updated_at: now, expires_at: now + 900, remaining_secs: 900,
    }];
    const render = () => formatWorkloadBriefing(snap, [], {
      kind: "poll", intervalSecs: 150, scheduledAtMs: snap.timestamp_ms,
    });
    assert.match(render(), /next surplus check in 30s/);
    assert.doesNotMatch(render(), /SCALE DOWN/);

    vm.status.scale_down = { keep_ready: 1, eligible: 1 };
    assert.match(render(), /WARM LEASE ACTIVE.*\[SCALE DOWN 1 of 2 ready.*keep at least 1.*graceful drain/);
    // The snapshot can be newer than the last fleet tick. An alias queue,
    // a demand rebound or a raised floor must invalidate the recommendation.
    snap.model_queues[1]!.queued_now = 1;
    assert.doesNotMatch(render(), /SCALE DOWN/);
    snap.model_queues[1]!.queued_now = 0;
    snap.model_queues[1]!.in_flight = 3;
    assert.doesNotMatch(render(), /SCALE DOWN/);
    snap.model_queues[1]!.in_flight = 2;
    snap.live_instances[1]!.state = "draining";
    assert.doesNotMatch(render(), /SCALE DOWN/);
    snap.live_instances[1]!.state = "ready";
    snap.warm_leases[0]!.min_instances = 2;
    assert.doesNotMatch(render(), /SCALE DOWN/);
    snap.warm_leases = [];
    vm.scaling.min_instances = 2;
    assert.doesNotMatch(render(), /SCALE DOWN|WIND DOWN/);
    assert.match(render(), /PINNED BY MIN_INSTANCES/);
  });

  it("identifies stale hold-forever policy notes while preserving factual notes and clamping length", () => {
    assert.equal(
      isStaleHoldPolicyNote({ category: "policy", text: "HOLD all 3 voice boxes past 2h idle" }),
      true,
    );
    assert.equal(
      isStaleHoldPolicyNote({
        category: "cloud_reliability",
        text: "Keep it warm: cold re-warm is not viable inside 180s TTL",
      }),
      true,
    );
    assert.equal(
      isStaleHoldPolicyNote({
        category: "telemetry",
        text: "180s-TTL models have NO cold path — a warm box is the ONLY service path",
      }),
      true,
    );
    assert.equal(
      isStaleHoldPolicyNote({
        category: "capacity_policy",
        text: "inkling-v5 NEVER SERVES: boot 12m vs 300s cliff => unrescuable. Don't re-evaluate.",
      }),
      true,
    );
    assert.equal(
      isStaleHoldPolicyNote({
        category: "general",
        text: "Reactive launch futile for nemotron because clients cancel at 180s",
      }),
      true,
    );
    assert.equal(
      isStaleHoldPolicyNote({
        category: "boot_times",
        text: "RunPod A40 boots flux in 1m14s; Vast A100 boots gemma in 10m30s",
      }),
      false,
    );
    const longText = "x".repeat(MAX_NOTE_TEXT_CHARS + 50);
    assert.equal(clampNoteText(longText).length, MAX_NOTE_TEXT_CHARS);
    assert.ok(clampNoteText(longText).endsWith("…"));
  });

  it("flags cold virtual models with queued demand as LAUNCH NOW in Section 1 and Section 4", () => {
    const snap = sampleSnapshot();
    snap.live_instances = [];
    snap.model_queues[0]!.ready_workers = 0;
    snap.model_queues[0]!.queued_now = 5;

    const text = formatWorkloadBriefing(snap, sampleMarket(), {
      kind: "on_demand",
      events: [
        {
          seq: 1,
          at: snap.timestamp_unix,
          at_ms: snap.timestamp_ms,
          account_id: snap.account_id,
          model_id: "acme/qwen-72b",
          request_id: "req-cold-1",
          kind: "cold_virtual_model",
          is_virtual_model: true,
          is_unified_pool: false,
          pool_member_models: [],
          queue_depth_for_model: 5,
          total_account_queue_depth: 5,
          ready_workers_for_model: 0,
          total_slots_for_model: 0,
          busy_slots_for_model: 0,
          queue_timeout_secs: 900,
        },
      ],
    });

    assert.match(text, /reason=cold_virtual_model.*\[COLD WITH QUEUED DEMAND — LAUNCH NOW\]/);
    assert.match(text, /\* acme\/qwen-72b: queued_now=5.*\[COLD WITH QUEUED DEMAND — LAUNCH NOW\]/);
  });

  it("shows warm standby spares, cached models, draining reassignments, and reusable-spare cue", () => {
    const snap = sampleSnapshot();
    const now = snap.timestamp_unix;
    snap.fleet_settings.reuse_instances = true;
    snap.fleet_settings.warm_spare_max_instances = 2;
    snap.fleet_settings.warm_spare_ttl_secs = 300;
    snap.model_queues[0]!.ready_workers = 0;
    snap.model_queues[0]!.queued_now = 2;
    snap.live_instances = [
      {
        ...snap.live_instances[0]!,
        id: "inst-spare-1",
        model_id: "",
        last_model_id: "acme/qwen-72b",
        state: "standby",
        in_flight: 0,
        standby_since: now - 45,
        repurposes: 2,
        image: "vllm/vllm-openai:latest",
        cached_models: ["acme/qwen-72b", "acme/llama-70b"],
      },
      {
        ...snap.live_instances[0]!,
        id: "inst-spare-expired",
        model_id: "",
        last_model_id: "acme/old",
        state: "standby",
        in_flight: 0,
        standby_since: now - 400,
      },
    ];

    const text = formatWorkloadBriefing(snap, sampleMarket(), {
      kind: "poll",
      intervalSecs: 150,
      scheduledAtMs: now * 1000,
    });

    assert.match(text, /GPU Reuse & Warm Spares: reuse=ON \| standby=2\/2 \| standby_ttl=5m/);
    assert.match(text, /\[COLD WITH QUEUED DEMAND — LAUNCH NOW\] \[REUSABLE WARM SPARE AVAILABLE\]/);
    assert.match(
      text,
      /inst-spare-1 \[standby\] \| model=\(warm standby\).*last_model=acme\/qwen-72b.*image=vllm\/vllm-openai:latest.*repurposes=2.*cached=\[acme\/qwen-72b,acme\/llama-70b\].*standby=45s\/ttl=5m \[WARM SPARE — READY TO REALLOCATE\]/,
    );
    assert.match(text, /inst-spare-expired \[standby\].*\[STANDBY TTL EXPIRED — TERMINATE\]/);
  });

  it("shows multi-LoRA served models, aggregates LoRA traffic for idle audits, and honors active warm leases", () => {
    const snap = sampleSnapshot();
    const now = snap.timestamp_unix;
    const baseVm = snap.virtual_models[0]!;
    const baseInst = snap.live_instances[0]!;
    const baseQueue = snap.model_queues[0]!;

    // Multi-LoRA Inkling bundle with a live GPU that has traffic on a LoRA member
    // AND an active warm lease pinning it warm.
    snap.virtual_models = [
      {
        ...baseVm,
        model_id: "aex-studio-inkling",
        status: { ...baseVm.status, queued_requests: 0, in_flight_requests: 0, last_request_at: now - 60 },
        lora_modules: {
          "aex-director-v3": "https://cdn.example.com/director/",
          "aex-scene-craft-v5": "https://cdn.example.com/scene/",
        },
        scaling: { ...baseVm.scaling, idle_timeout_secs: 300 },
      },
      {
        ...baseVm,
        model_id: "aex-music-acestep",
        status: {
          ...baseVm.status,
          state: "cold",
          instances_ready: 0,
          instances_starting: 0,
          queued_requests: 0,
          in_flight_requests: 0,
        },
      },
    ];
    snap.live_instances = [
      {
        ...baseInst,
        id: "inst-inkling-1",
        model_id: "aex-studio-inkling",
        in_flight: 0,
        ready_at: now - 2400,
      },
    ];
    snap.model_queues = [
      {
        ...baseQueue,
        model_id: "aex-director-v3",
        queued_now: 0,
        in_flight: 0,
        last_request_at: now - 45,
      },
    ];
    snap.warm_leases = [
      {
        lease_id: "aex-session-9",
        account_id: snap.account_id,
        models: ["aex-studio-inkling", "aex-music-acestep"],
        min_instances: 1,
        ttl_secs: 900,
        created_at: now - 60,
        updated_at: now - 60,
        expires_at: now + 840,
        remaining_secs: 840,
        reason: "film production s-9",
      },
    ];

    const text = formatWorkloadBriefing(snap, sampleMarket(), {
      kind: "poll",
      intervalSecs: 150,
      scheduledAtMs: now * 1000,
    });

    assert.match(text, /aex-studio-inkling.*serves=\[aex-director-v3,aex-scene-craft-v5\]/);
    assert.match(text, /aex-music-acestep \[cold\].*\[ACTIVE WARM LEASE \(min=1, 14m left\) — PRE-WARM NOW\]/);
    assert.match(text, /Active Client Warm Leases/);
    assert.match(text, /lease=aex-session-9 \| models=\[aex-studio-inkling, aex-music-acestep\]/);
    assert.match(
      text,
      /inst-inkling-1 \[ready\].*idle=45s\/target=5m.*\[PINNED BY WARM LEASE \(14m left\) — DO NOT DRAIN\/REALLOCATE\]/,
    );
    assert.doesNotMatch(text, /WIND DOWN/);
  });
});
