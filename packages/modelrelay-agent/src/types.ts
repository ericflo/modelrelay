/**
 * Wire types matching `modelrelay-protocol` (`workload_api.rs`, `fleet_api.rs`, `admin_api.rs`)
 * plus local orchestration types for the `pi-durable` agentic workload manager.
 */

export type CloudKind = "runpod" | "vast" | "lium" | "salad" | "clore";

export type CredentialProvider = CloudKind | "huggingface";

export type RuntimeKind = "vllm" | "sglang" | "llama_cpp" | "ninfer" | "basalt" | "tensorrt_llm" | "dockerfile";

export type OrchestratorMode = "deterministic" | "agentic";

export type VirtualModelState = "cold" | "starting" | "ready" | "blocked" | "disabled";

export type InstanceState =
  | "requested"
  | "provisioning"
  | "booting"
  | "ready"
  | "standby"
  | "draining"
  | "terminating"
  | "terminated";

export type DemandEventKind =
  | "scale_up_threshold"
  | "cold_virtual_model"
  | "slots_full"
  | "no_compatible_workers"
  | "queue_full"
  | "context_too_large";

export type WorkloadModelKind = "virtual" | "real" | "grouped";

export type AgentStateKind = "starting" | "idle" | "thinking" | "paused" | "error";

export interface DistributionStats {
  count: number;
  current?: number;
  min?: number;
  avg?: number;
  max?: number;
  stdev?: number;
  p50?: number;
  p95?: number;
}

export interface WindowedQueueStats {
  window_secs: number;
  queue_depth: DistributionStats;
  wait_time_ms: DistributionStats;
  arrived: number;
  dispatched_immediately: number;
  queued: number;
  completed: number;
  timed_out: number;
  failed: number;
  cancelled: number;
  rejected_no_workers: number;
  rejected_queue_full: number;
  requests_per_min: number;
}

export interface ModelQueueSnapshot {
  model_id: string;
  queued_now: number;
  oldest_wait_ms?: number;
  soonest_deadline_remaining_ms?: number;
  in_flight: number;
  total_slots: number;
  ready_workers: number;
  last_request_at?: number;
  windows: WindowedQueueStats[];
}

export interface DemandEvent {
  seq: number;
  at: number;
  at_ms: number;
  account_id: string;
  model_id: string;
  request_id: string;
  kind: DemandEventKind;
  is_virtual_model: boolean;
  is_unified_pool: boolean;
  pool_member_models?: string[];
  queue_depth_for_model: number;
  total_account_queue_depth: number;
  ready_workers_for_model: number;
  total_slots_for_model: number;
  busy_slots_for_model: number;
  queue_timeout_secs?: number;
}

export interface FleetWake {
  type: "fleet";
  seq: number;
  at: number;
  account_id: string;
  model_id: string;
  kind: "sustained_demand" | "minimum_shortfall" | "surplus_ready" | "model_idle"
    | "stalled_start" | "retry_ready" | "queued_demand";
}

export type WakeEvent = DemandEvent | FleetWake;

export type WorkloadStreamEvent =
  | FleetWake
  | ({ type: "demand" } & DemandEvent)
  | {
      type: "manual_trigger";
      seq: number;
      at: number;
      account_id: string;
      reason: string;
    }
  | {
      type: "compact_requested";
      seq: number;
      at: number;
      account_id: string;
      instructions?: string;
    }
  | {
      type: "settings_changed";
      seq: number;
      at: number;
      account_id: string;
      orchestrator_mode: OrchestratorMode;
    };

export interface ResourceConstraints {
  gpu_count: number;
  min_vram_gb: number;
  gpu_models?: string[];
  min_cpu_cores: number;
  min_ram_gb: number;
  disk_gb: number;
  max_hourly_usd?: number;
  clouds?: CloudKind[];
  regions?: string[];
  min_cuda_version?: string;
}

export interface ScalingPolicy {
  min_instances: number;
  max_instances: number;
  idle_timeout_secs: number;
  max_concurrency?: number;
  scale_up_at_concurrency?: number;
  scale_up_sustain_secs?: number;
  cold_start_timeout_secs: number;
  boot_timeout_secs: number;
  hedge_after_secs: number;
}

export interface VirtualModelSpec {
  model_id: string;
  runtime: RuntimeKind;
  source: string;
  dockerfile?: string;
  image?: string;
  args?: string[];
  env?: Record<string, string>;
  files?: Record<string, string>;
  port?: number;
  health_path?: string;
  context_length?: number;
  metadata?: Record<string, unknown>;
  additional_models?: string[];
  lora_modules?: Record<string, string>;
  constraints: ResourceConstraints;
  scaling: ScalingPolicy;
  enabled: boolean;
}

export interface VirtualModelStatus {
  state: VirtualModelState;
  instances_ready: number;
  instances_starting: number;
  queued_requests: number;
  waiting_for_slot?: boolean;
  in_flight_requests: number;
  scale_up?: {
    demand: number;
    required_demand: number;
    eligible_at?: number;
    eligible: boolean;
  };
  scale_down?: {
    keep_ready: number;
    eligible: number;
    next_at?: number;
  };
  last_error?: string;
  last_request_at?: number;
}

export interface VirtualModelView extends VirtualModelSpec {
  account_id: string;
  created_at: number;
  updated_at: number;
  status: VirtualModelStatus;
  warnings?: string[];
  command?: string;
}

export interface FleetHealth {
  enabled: boolean;
  reason?: string;
}

export interface AgenticOrchestratorConfig {
  model_id?: string;
  thinking_level?: string;
  on_demand_cooldown_secs: number;
  instructions?: string;
  auto_bootstrap_agent_model: boolean;
}

export interface FleetSettings {
  enabled: boolean;
  max_instances: number;
  max_hourly_usd: number;
  max_instance_hourly_usd: number;
  daily_budget_usd?: number;
  reuse_instances?: boolean;
  warm_spare_max_instances?: number;
  warm_spare_ttl_secs?: number;
  orchestrator_mode: OrchestratorMode;
  agentic?: AgenticOrchestratorConfig;
}

export interface LaunchInstanceRequest {
  model_id: string;
  cloud?: CloudKind;
  gpu_models?: string[];
  max_hourly_usd?: number;
  offer_id?: string;
  reason?: string;
  hedge_for?: string;
  replaces?: string;
  reuse_standby?: boolean;
}

export interface ReallocateInstanceRequest {
  model_id: string;
  allow_reimage?: boolean;
  reason?: string;
}

export interface InstanceActionRequest {
  reason?: string;
}

export interface InstanceView {
  id: string;
  account_id: string;
  model_id: string;
  runtime: RuntimeKind;
  cloud?: CloudKind;
  cloud_instance_id?: string;
  name: string;
  state: InstanceState;
  phase?: string;
  detail?: string;
  gpu?: string;
  gpu_count: number;
  vram_gb?: number;
  region?: string;
  hourly_usd: number;
  fixed_usd: number;
  cost_usd: number;
  created_at: number;
  rented_at?: number;
  ready_at?: number;
  ended_at?: number;
  end_reason?: string;
  failed: boolean;
  worker_id?: string;
  in_flight: number;
  outdated?: boolean;
  image?: string;
  last_model_id?: string;
  reassign_to?: string;
  standby_since?: number;
  repurposes?: number;
  cached_models?: string[];
  log_tail?: string;
}

export interface InstancesResponse {
  data: InstanceView[];
}

export interface FleetEventView {
  id: number;
  at: number;
  account_id: string;
  kind: string;
  model_id?: string;
  instance_id?: string;
  cloud?: CloudKind;
  message: string;
}

export interface FleetEventsResponse {
  data: FleetEventView[];
}

export interface SpendBucket {
  key: string;
  usd: number;
  instance_hours: number;
  launches: number;
}

export interface SpendSummary {
  today_usd: number;
  last_7d_usd: number;
  last_30d_usd: number;
  total_usd: number;
  current_hourly_usd: number;
  active_instances: number;
  total_launches: number;
  failed_launches: number;
  by_cloud: SpendBucket[];
  by_model: SpendBucket[];
  daily: SpendBucket[];
}

export interface CredentialCheck {
  ok: boolean;
  message: string;
  balance_usd?: number;
  checked_at: number;
}

export interface CredentialView {
  provider: CredentialProvider;
  title: string;
  configured: boolean;
  enabled: boolean;
  key_hint?: string;
  organization?: string;
  project?: string;
  updated_at?: number;
  last_check?: CredentialCheck;
  note?: string;
}

export interface OfferView {
  offer_id?: string;
  cloud: CloudKind;
  gpu: string;
  gpu_count: number;
  vram_gb: number;
  cpu_cores?: number;
  ram_gb?: number;
  hourly_usd: number;
  fixed_usd: number;
  region?: string;
  trust?: string;
  availability?: string;
}

export interface SkippedCloud {
  cloud: CloudKind;
  reason: string;
}

export interface OffersResponse {
  data: OfferView[];
  skipped: SkippedCloud[];
}

export interface HostCooldownView {
  offer_key: string;
  strikes: number;
  set_aside_until: number;
  remaining_secs: number;
}

export interface CloudStrikeView {
  model_id: string;
  cloud: CloudKind;
  strikes: number;
  set_aside_until: number;
  remaining_secs: number;
}

export interface ModelNoteView {
  model_id: string;
  last_request_at?: number;
  failures: number;
  retry_at: number;
  last_error?: string;
  blocked_until?: number;
  hold?: string;
  min_driver_cuda?: number;
}

export interface WorkloadModelCatalogEntry {
  model_id: string;
  kind: WorkloadModelKind;
  state: string;
  ready_workers: number;
  total_slots: number;
  in_flight: number;
  pool_targets?: string[];
  context_window?: number;
  reasoning?: boolean;
}

export interface WorkloadWorkerView {
  worker_id: string;
  worker_name: string;
  provider: string;
  models: string[];
  in_flight: number;
  max_concurrent: number;
  is_draining: boolean;
  managed_instance_id?: string;
  avg_ttft_ms?: number;
  warm_prefix_count: number;
  consecutive_errors: number;
}

export type RoutingStrategy =
  | "prefix_aware"
  | "least_loaded"
  | "round_robin"
  | "priority_failover";

export type SpilloverMode = "spill_on_busy" | "cost_balanced" | "strict_sticky";

export interface RoutingPolicyConfig {
  strategy: RoutingStrategy;
  spillover_mode: SpilloverMode;
  min_prefix_bytes: number;
  prefix_ttl_secs: number;
  prefix_aware_queue: boolean;
  respect_context_window: boolean;
  prefer_loaded_models: boolean;
  allow_client_overrides: boolean;
  worker_priority: string[];
  sticky_after_overflow: boolean;
}

export type ModelGroupMode = "shared_policy" | "unified_pool";

export interface ModelGroupTarget {
  worker_name?: string;
  model_id: string;
}

export interface ModelRoutingGroupConfig {
  id: string;
  name: string;
  mode: ModelGroupMode;
  pool_model_id?: string;
  targets: ModelGroupTarget[];
  policy: RoutingPolicyConfig;
}

export interface TenantRoutingConfig {
  default_policy: RoutingPolicyConfig;
  model_overrides: Record<string, RoutingPolicyConfig>;
  groups: ModelRoutingGroupConfig[];
  expose_debug_headers: boolean;
}

export interface LiveModelWorkerInfo {
  worker_id: string;
  worker_name: string;
  provider: string;
  native_model_id: string;
  in_flight: number;
  max_concurrent: number;
  is_draining: boolean;
  loaded_state: string;
  context_window?: number;
  ewma_ttft_ms?: number;
  consecutive_errors: number;
  total_dispatches: number;
  cached_prompt_tokens_total?: number;
  prompt_tokens_total?: number;
}

export interface LiveModelGroupView {
  model_id: string;
  is_unified_pool: boolean;
  group_id?: string;
  group_name?: string;
  has_custom_override: boolean;
  effective_policy: RoutingPolicyConfig;
  workers: LiveModelWorkerInfo[];
}

export interface RoutingWorkerSummary {
  worker_id: string;
  worker_name: string;
  provider: string;
  models: string[];
  in_flight_count: number;
  max_concurrent: number;
  is_draining: boolean;
  avg_ttft_ms?: number;
  warm_prefix_count: number;
}

export interface RoutingTelemetryDto {
  total_routed: number;
  prefix_hits: number;
  session_hits: number;
  concurrent_spillovers: number;
  warm_busy_stickies: number;
  cold_spreads: number;
  priority_primaries: number;
  priority_overflows: number;
  least_loaded_routes: number;
  round_robin_routes: number;
  queued_prefix_matches: number;
  queued_fifo_dispatches: number;
  context_guard_skips: number;
  total_matched_prefix_bytes: number;
  tracked_prefix_nodes: number;
  verified_cached_prompt_tokens?: number;
  verified_prompt_tokens?: number;
}

export interface RoutingStateResponse {
  config: TenantRoutingConfig;
  live_models: LiveModelGroupView[];
  workers: RoutingWorkerSummary[];
  telemetry: RoutingTelemetryDto;
}

export interface WarmLeaseView {
  lease_id: string;
  account_id: string;
  requested_models?: string[];
  models: string[];
  unresolved_models?: string[];
  min_instances: number;
  ttl_secs: number;
  created_at: number;
  updated_at: number;
  expires_at: number;
  remaining_secs: number;
  reason?: string;
}

export interface WorkloadSnapshot {
  account_id: string;
  timestamp_unix: number;
  timestamp_ms: number;
  uptime_secs: number;
  fleet_health: FleetHealth;
  fleet_settings: FleetSettings;
  /** Absent on relays predating fleet events. */
  fleet_wakes?: Record<string, FleetWake["kind"][]>;
  system_windows: WindowedQueueStats[];
  model_queues: ModelQueueSnapshot[];
  model_catalog: WorkloadModelCatalogEntry[];
  workers: WorkloadWorkerView[];
  virtual_models: VirtualModelView[];
  live_instances: InstanceView[];
  recent_instances: InstanceView[];
  spend: SpendSummary;
  credentials: CredentialView[];
  recent_events: FleetEventView[];
  host_cooldowns: HostCooldownView[];
  cloud_strikes: CloudStrikeView[];
  model_notes: ModelNoteView[];
  warm_leases?: WarmLeaseView[];
  routing: RoutingStateResponse;
}

export type AgentToolCallSummary = {
  name: string;
  args_summary: string;
  ok: boolean;
  result_summary: string;
  duration_ms: number;
};

export type AgentTurnSummary = {
  turn_id: string;
  started_at: number;
  finished_at: number;
  trigger_kind: string;
  trigger_summary: string;
  model_id: string;
  tool_calls: AgentToolCallSummary[];
  decision_summary: string;
  thinking_summary?: string;
  error?: string;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  reasoning_tokens?: number;
};

export interface AgentUsageSummary {
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  total_cost_usd: number;
}

export interface AgentStatusReport {
  agent_instance_id: string;
  state: AgentStateKind;
  model_id?: string;
  thinking_level?: string;
  session_id?: string;
  total_turns: number;
  compactions: number;
  last_heartbeat_at: number;
  last_error?: string;
  usage: AgentUsageSummary;
  notes: string[];
  recent_turns: AgentTurnSummary[];
}

export interface AgentStatusView {
  account_id: string;
  orchestrator_mode: OrchestratorMode;
  config: AgenticOrchestratorConfig;
  connected: boolean;
  hosted_agent_online?: boolean;
  report?: AgentStatusReport;
}

export interface AgenticAccountEntry {
  account_id: string;
  orchestrator_mode: OrchestratorMode;
  model_id?: string;
}

export interface AgenticAccountsResponse {
  data: AgenticAccountEntry[];
}

/** Cached market snapshot for one constraint profile / virtual model. */
export interface MarketOfferSnapshot {
  model_ids: string[];
  constraints: ResourceConstraints;
  fetched_at_ms: number;
  age_secs: number;
  offers: OfferView[];
  skipped: SkippedCloud[];
  error?: string;
}

/** What woke the agentic workload manager for this turn. */
export type TriggerContext =
  | {
      kind: "on_demand";
      events: WakeEvent[];
      manualReason?: string;
    }
  | {
      kind: "manual";
      reason: string;
    };
