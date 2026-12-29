//! Wire types for workload telemetry, demand wake events, and the optional
//! `pi-durable` agentic workload manager.

use serde::{Deserialize, Serialize};

use crate::admin_api::RoutingStateResponse;
use crate::fleet_api::{
    AgenticOrchestratorConfig, CloudKind, CredentialView, FleetEventView, FleetHealth,
    FleetSettings, InstanceView, OrchestratorMode, SpendSummary, VirtualModelView, WarmLeaseView,
};

/// Rolling distribution summary for a metric (queue depth, wait time, etc.).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DistributionStats {
    /// Number of samples in the rolling window.
    pub count: u64,
    /// Most recent instantaneous value observed, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<f64>,
    /// Minimum sample in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    /// Arithmetic mean of samples in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg: Option<f64>,
    /// Maximum sample in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// Population standard deviation of samples in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdev: Option<f64>,
    /// 50th percentile (median) of samples in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50: Option<f64>,
    /// 95th percentile of samples in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95: Option<f64>,
}

/// Queue depth, wait time, and throughput statistics over one rolling window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowedQueueStats {
    /// Length of this rolling window in seconds (e.g. `150`, `900`, `3600`).
    pub window_secs: u64,
    /// Time-sampled queue depth distribution over the window.
    pub queue_depth: DistributionStats,
    /// Queue wait duration distribution (milliseconds) over the window.
    pub wait_time_ms: DistributionStats,
    /// Total requests received in the window.
    pub arrived: u64,
    /// Requests dispatched immediately without waiting in a queue.
    pub dispatched_immediately: u64,
    /// Requests that entered a queue because no eligible slot was free.
    pub queued: u64,
    /// Requests that completed successfully.
    pub completed: u64,
    /// Requests that expired in the queue before a worker took them.
    pub timed_out: u64,
    /// Requests that failed due to worker/backend/system errors.
    pub failed: u64,
    /// Requests cancelled by client disconnect or request timeout.
    pub cancelled: u64,
    /// Requests rejected immediately because no compatible worker existed.
    pub rejected_no_workers: u64,
    /// Requests rejected immediately because the queue was full.
    pub rejected_queue_full: u64,
    /// Observed request arrival rate over this window in requests per minute.
    pub requests_per_min: f64,
}

/// Live queue state and rolling statistics for a single model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelQueueSnapshot {
    /// Requested model ID (virtual, real, or unified pool).
    pub model_id: String,
    /// Number of requests currently waiting in the queue for this model.
    pub queued_now: u32,
    /// Wait duration in milliseconds of the oldest currently queued request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_wait_ms: Option<u64>,
    /// Remaining deadline in milliseconds before the earliest queued request times out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soonest_deadline_remaining_ms: Option<u64>,
    /// Requests currently in flight across connected workers serving this model.
    pub in_flight: u32,
    /// Combined concurrent slot capacity across non-draining workers serving this model.
    pub total_slots: u32,
    /// Number of connected non-draining workers currently serving this model.
    pub ready_workers: u32,
    /// Unix seconds of the most recent request seen for this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_request_at: Option<u64>,
    /// Rolling statistics across standard windows (2.5m, 15m, 60m).
    pub windows: Vec<WindowedQueueStats>,
}

/// Why an incoming inference request signalled demand for capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DemandEventKind {
    /// A dispatched request reached the virtual model's early scale-up threshold.
    ScaleUpThreshold,
    /// Request targets a registered virtual model with no ready worker.
    ColdVirtualModel,
    /// Compatible workers exist, but every slot is currently busy or draining.
    SlotsFull,
    /// No compatible worker is connected for the requested model.
    NoCompatibleWorkers,
    /// Queue was full and the request was rejected.
    QueueFull,
    /// Connected workers could not fit the prompt context window.
    ContextTooLarge,
}

/// Real-time notification of a scale-up threshold or a request that could not fit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DemandEvent {
    /// Monotonic event sequence number within this relay process.
    pub seq: u64,
    /// Unix seconds when the request arrived.
    pub at: u64,
    /// Unix milliseconds when the request arrived.
    pub at_ms: u64,
    /// Owning account ID.
    pub account_id: String,
    /// Requested model ID, or the primary virtual model ID for a scale-up threshold.
    pub model_id: String,
    /// Relay request ID.
    pub request_id: String,
    /// What triggered this event.
    pub kind: DemandEventKind,
    /// Whether `model_id` is a registered virtual model.
    pub is_virtual_model: bool,
    /// Whether `model_id` is a configured `UnifiedPool` model group.
    pub is_unified_pool: bool,
    /// Target model IDs when `model_id` is a `UnifiedPool`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pool_member_models: Vec<String>,
    /// Number of requests currently queued for `model_id` after this arrival.
    pub queue_depth_for_model: usize,
    /// Total number of requests currently queued across the entire account.
    pub total_account_queue_depth: usize,
    /// Number of connected non-draining workers serving `model_id`.
    pub ready_workers_for_model: usize,
    /// Total concurrent slot capacity across ready workers serving `model_id`.
    pub total_slots_for_model: usize,
    /// Busy slots across ready workers serving `model_id`.
    pub busy_slots_for_model: usize,
    /// Queue timeout applied to this request in seconds, if bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_timeout_secs: Option<u64>,
}

/// A change in the fleet that needs an orchestration decision. No synthetic
/// request ID or client queue metadata is attached to these events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetWakeKind {
    /// A scale-up sustain period completed.
    SustainedDemand,
    /// Configured or leased minimum exceeds present and incoming capacity.
    MinimumShortfall,
    /// Another spare replica completed its idle period.
    SurplusReady,
    /// The final unpinned replica reached the idle wind-down threshold.
    ModelIdle,
    /// A waiting request or lease has a start eligible for hedging.
    StalledStart,
    /// A failed start can be retried while demand is still waiting.
    RetryReady,
    /// A client is waiting after a disconnect or change of orchestrator.
    QueuedDemand,
}

/// Event pushed over the SSE stream (`GET …/workload/events`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkloadStreamEvent {
    /// An incoming request signalled demand for capacity.
    Demand(DemandEvent),
    /// A fleet decision became due independently of a new client arrival.
    Fleet {
        /// Monotonic stream sequence number.
        seq: u64,
        /// Unix seconds.
        at: u64,
        /// Owning account ID.
        account_id: String,
        /// Primary virtual model ID, or the requested ID for a waiting client.
        model_id: String,
        /// What has changed.
        kind: FleetWakeKind,
    },
    /// An operator or dashboard manually requested an immediate agent check.
    ManualTrigger {
        /// Monotonic stream sequence number.
        seq: u64,
        /// Unix seconds.
        at: u64,
        /// Owning account ID.
        account_id: String,
        /// Human-readable trigger reason.
        reason: String,
    },
    /// An operator or dashboard requested manual session compaction.
    CompactRequested {
        /// Monotonic stream sequence number.
        seq: u64,
        /// Unix seconds.
        at: u64,
        /// Owning account ID.
        account_id: String,
        /// Optional compaction focus instructions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    /// Fleet orchestration settings were updated for the account.
    SettingsChanged {
        /// Monotonic stream sequence number.
        seq: u64,
        /// Unix seconds.
        at: u64,
        /// Owning account ID.
        account_id: String,
        /// Active orchestrator mode after the change.
        orchestrator_mode: OrchestratorMode,
    },
}

/// A host or GPU class currently set aside due to recent failed starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCooldownView {
    /// Provider host or GPU class cooldown key.
    pub offer_key: String,
    /// Consecutive failure count.
    pub strikes: u32,
    /// Unix seconds when the cooldown expires.
    pub set_aside_until: u64,
    /// Seconds remaining until the cooldown expires.
    pub remaining_secs: u64,
}

/// A cloud set aside for a specific model after consecutive pre-contact failures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudStrikeView {
    /// Virtual model ID.
    pub model_id: String,
    /// Cloud provider.
    pub cloud: CloudKind,
    /// Consecutive pre-contact failures counted so far.
    pub strikes: u32,
    /// Unix seconds until which the cloud is deprioritized (0 if not set aside).
    pub set_aside_until: u64,
    /// Seconds remaining until expiry.
    pub remaining_secs: u64,
}

/// Per-model transient fleet note (backoff, errors, configuration hold, driver floor).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelNoteView {
    /// Virtual model ID.
    pub model_id: String,
    /// Unix seconds when a request was last seen on this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_request_at: Option<u64>,
    /// Consecutive launch/boot failures.
    pub failures: u32,
    /// Unix seconds before which the deterministic planner waits to retry.
    pub retry_at: u64,
    /// Most recent error message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Unix seconds until which requests are fast-failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_until: Option<u64>,
    /// Configuration fault hold message requiring a change or manual clear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<String>,
    /// Learned minimum CUDA major version for this model's current configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_driver_cuda: Option<u32>,
}

/// Category of a model visible to an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadModelKind {
    /// Registered cloud-backed virtual model.
    Virtual,
    /// Model advertised directly by one or more self-hosted workers.
    Real,
    /// Unified pool routing group combining multiple worker/model targets.
    Grouped,
}

/// One model available to the account (virtual, real, or grouped), usable both
/// for workload analysis and as a selectable brain for the agentic manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadModelCatalogEntry {
    /// Model ID clients send in `"model"`.
    pub model_id: String,
    /// Whether this model is virtual, real, or grouped.
    pub kind: WorkloadModelKind,
    /// Current readiness summary (`"ready"`, `"starting"`, `"cold"`, `"blocked"`, `"disabled"`).
    pub state: String,
    /// Connected non-draining workers currently serving this model.
    pub ready_workers: u32,
    /// Combined concurrent slots across ready workers.
    pub total_slots: u32,
    /// Requests currently in flight on this model.
    pub in_flight: u32,
    /// Target model IDs for a grouped (`UnifiedPool`) model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pool_targets: Vec<String>,
    /// Known context window length in tokens, if reported or configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Whether reasoning/thinking metadata was advertised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
}

/// Summary of one connected worker (self-hosted or fleet-managed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadWorkerView {
    /// Relay worker ID.
    pub worker_id: String,
    /// Worker display name.
    pub worker_name: String,
    /// Provider namespace.
    pub provider: String,
    /// Models advertised by this worker.
    pub models: Vec<String>,
    /// Active in-flight request count.
    pub in_flight: usize,
    /// Maximum concurrent request slots.
    pub max_concurrent: usize,
    /// Whether the worker is currently draining.
    pub is_draining: bool,
    /// Fleet instance ID if this worker runs on a rented GPU cloud machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_instance_id: Option<String>,
    /// Average EWMA TTFT in milliseconds across this worker's models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_ttft_ms: Option<f64>,
    /// Number of active warm prefix trie entries on this worker.
    pub warm_prefix_count: usize,
    /// Recent consecutive backend errors on this worker.
    pub consecutive_errors: u32,
}

/// Comprehensive account-scoped state snapshot fed to the agentic workload manager.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadSnapshot {
    /// Owning account ID.
    pub account_id: String,
    /// Current Unix timestamp in seconds.
    pub timestamp_unix: u64,
    /// Current Unix timestamp in milliseconds.
    pub timestamp_ms: u64,
    /// Seconds the relay server process has been up.
    pub uptime_secs: u64,
    /// Whether the fleet can rent GPUs right now.
    pub fleet_health: FleetHealth,
    /// Account spending limits and orchestrator configuration.
    pub fleet_settings: FleetSettings,
    /// Current decision points by model, used to discard stale fleet events
    /// before inference. Includes unserved client queues.
    #[serde(default)]
    pub fleet_wakes: std::collections::BTreeMap<String, Vec<FleetWakeKind>>,
    /// Account-wide queue depth, wait time, and throughput windows (2.5m, 15m, 60m).
    pub system_windows: Vec<WindowedQueueStats>,
    /// Per-model live queues and rolling windows.
    pub model_queues: Vec<ModelQueueSnapshot>,
    /// Complete selectable catalog of virtual, real, and grouped models for this account.
    pub model_catalog: Vec<WorkloadModelCatalogEntry>,
    /// Connected workers (both self-hosted and fleet-managed).
    pub workers: Vec<WorkloadWorkerView>,
    /// Registered virtual models with specs and live status.
    pub virtual_models: Vec<VirtualModelView>,
    /// Currently live (non-terminated) rented cloud instances.
    pub live_instances: Vec<InstanceView>,
    /// Recently terminated/expired/failed cloud instances.
    pub recent_instances: Vec<InstanceView>,
    /// Account GPU spend summary.
    pub spend: SpendSummary,
    /// Configured GPU cloud credentials and verification status.
    pub credentials: Vec<CredentialView>,
    /// Recent fleet audit events.
    pub recent_events: Vec<FleetEventView>,
    /// Active host/class cooldowns from recent failed boots.
    pub host_cooldowns: Vec<HostCooldownView>,
    /// Active per-model cloud strikes and cooldowns.
    pub cloud_strikes: Vec<CloudStrikeView>,
    /// Per-model backoffs, holds, and driver floors.
    pub model_notes: Vec<ModelNoteView>,
    /// Active TTL-bounded client warm leases pinning models warm.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warm_leases: Vec<WarmLeaseView>,
    /// Smart routing configuration, live groups, and prefix-cache telemetry.
    pub routing: RoutingStateResponse,
}

/// Runtime state reported by the external `pi-durable` agent process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStateKind {
    /// Agent daemon is starting or opening durable storage.
    #[default]
    Starting,
    /// Waiting for demand, a fleet event or an operator trigger.
    Idle,
    /// Actively running a model turn / executing orchestration tools.
    Thinking,
    /// Waiting because orchestrator mode is deterministic or paused.
    Paused,
    /// Last turn or connection encountered an error.
    Error,
}

/// Compact summary of one tool call executed during an agent turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentToolCallSummary {
    /// Tool name (e.g. `spin_up_instance`, `drain_instance`, `search_cloud_offers`).
    pub name: String,
    /// Compact human-readable summary of tool arguments.
    pub args_summary: String,
    /// Whether the tool succeeded.
    pub ok: bool,
    /// Compact summary of the tool result.
    pub result_summary: String,
    /// Execution duration in milliseconds.
    #[serde(default)]
    pub duration_ms: u64,
}

/// Summary of one completed (or failed) agent orchestration turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTurnSummary {
    /// Unique identifier for this turn / submission.
    pub turn_id: String,
    /// Unix seconds when the turn began.
    pub started_at: u64,
    /// Unix seconds when the turn finished.
    pub finished_at: u64,
    /// What triggered this turn (`"on_demand"`, `"manual"`, legacy `"poll"`, `"resume"`).
    pub trigger_kind: String,
    /// Concise description of the trigger (e.g. model ID and reason on demand).
    pub trigger_summary: String,
    /// `ModelRelay` model ID used for this turn.
    pub model_id: String,
    /// Tool calls made during this turn.
    #[serde(default)]
    pub tool_calls: Vec<AgentToolCallSummary>,
    /// Final decision / reasoning summary from the agent's response.
    pub decision_summary: String,
    /// Excerpt of the agent's thinking/reasoning trace for this turn, if emitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_summary: Option<String>,
    /// Error message if the turn failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Prompt tokens consumed in this turn.
    #[serde(default)]
    pub input_tokens: u64,
    /// Completion tokens generated in this turn.
    #[serde(default)]
    pub output_tokens: u64,
    /// Cached prompt tokens hit in this turn.
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Reasoning/thinking tokens generated in this turn, if reported.
    #[serde(default)]
    pub reasoning_tokens: u64,
}

/// Cumulative token and cost usage of the everlasting `pi-durable` session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentUsageSummary {
    /// Total input tokens processed across the session.
    pub input_tokens: u64,
    /// Total output tokens generated across the session.
    pub output_tokens: u64,
    /// Total prompt tokens served from cache.
    pub cache_read_tokens: u64,
    /// Total prompt tokens written into cache.
    pub cache_write_tokens: u64,
    /// Estimated total USD cost reported by `pi-durable`, if any.
    pub total_cost_usd: f64,
}

/// Heartbeat and activity report posted by `modelrelay-agent` to `POST …/workload/agent/report`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentStatusReport {
    /// Unique ID of the running agent daemon process.
    pub agent_instance_id: String,
    /// Current runtime state.
    pub state: AgentStateKind,
    /// Currently configured model ID used by the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Currently configured thinking level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    /// Durable `pi-durable` conversation/session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Total orchestration turns completed in the everlasting session.
    #[serde(default)]
    pub total_turns: u64,
    /// Number of compactions completed in the everlasting session.
    #[serde(default)]
    pub compactions: u64,
    /// Unix seconds when this report was produced.
    #[serde(default)]
    pub last_heartbeat_at: u64,
    /// Most recent error encountered by the agent daemon, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Cumulative token/cost usage for the everlasting session.
    #[serde(default)]
    pub usage: AgentUsageSummary,
    /// Durable operational memory notes saved by the agent.
    #[serde(default)]
    pub notes: Vec<String>,
    /// Recent orchestration turns, newest first.
    #[serde(default)]
    pub recent_turns: Vec<AgentTurnSummary>,
}

/// Response body for `GET …/workload/agent/status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentStatusView {
    /// Owning account ID.
    pub account_id: String,
    /// Active orchestrator mode for this account.
    pub orchestrator_mode: OrchestratorMode,
    /// Account's agentic orchestrator configuration.
    pub config: AgenticOrchestratorConfig,
    /// Whether an agent daemon has reported a heartbeat recently for this account.
    pub connected: bool,
    /// Whether the relay's multi-account hosted agent service is online and ready
    /// to orchestrate this account immediately when `Agentic` mode is toggled on.
    #[serde(default)]
    pub hosted_agent_online: bool,
    /// Latest heartbeat/activity report from the agent daemon, if ever seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<AgentStatusReport>,
}

/// Summary of an account configured to use the agentic workload manager,
/// returned by `GET /admin/workload/accounts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgenticAccountEntry {
    /// Account identifier.
    pub account_id: String,
    /// Active orchestrator mode for this account.
    pub orchestrator_mode: OrchestratorMode,
    /// Selected `ModelRelay`-hosted model ID, if configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
}

/// Response body for `GET /admin/workload/accounts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgenticAccountsResponse {
    /// Accounts currently configured with agentic orchestration enabled.
    pub data: Vec<AgenticAccountEntry>,
}

/// Request body for `POST …/workload/agent/trigger`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTriggerRequest {
    /// Optional human-readable reason for the manual trigger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Request body for `POST …/workload/agent/compact`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCompactRequest {
    /// Optional guidance for what to preserve during compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// Aggregate prefix-cache & token metrics across the agent's recorded history.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentCacheSummary {
    /// Total assistant LLM calls observed in the scanned history.
    pub total_calls: u64,
    /// Total non-cached input tokens prefilled across observed calls.
    pub total_input_tokens: u64,
    /// Total cached prompt tokens hit across observed calls.
    pub total_cache_read_tokens: u64,
    /// Total output tokens generated across observed calls.
    pub total_output_tokens: u64,
    /// Total reasoning/thinking tokens generated across observed calls.
    pub total_reasoning_tokens: u64,
    /// Overall prefix-cache hit percentage (`cache_read / (input + cache_read) * 100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overall_cache_hit_pct: Option<f64>,
    /// Number of mid-session `pi.system` mutations (excluding initial baseline and
    /// post-compaction baselines). Should stay `0` for optimal KV prefix caching.
    pub system_prompt_mutations: u64,
}

/// One tool invocation inside an assistant step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentHistoryToolCall {
    /// Provider tool call ID.
    #[serde(default)]
    pub id: String,
    /// Tool name.
    pub name: String,
    /// Formatted JSON arguments passed to the tool.
    pub arguments_json: String,
}

/// One chronological step inside an orchestration turn (`assistant`, `tool_result`, or `system`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentHistoryStep {
    /// Durable entry ID in `mr_agent_durable_entries`.
    pub entry_id: i64,
    /// Step role: `"assistant"`, `"tool_result"`, or `"system"`.
    pub role: String,
    /// Unix timestamp in milliseconds, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<u64>,
    /// Model ID used for this step (`assistant` steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Full thinking/reasoning trace for this step (when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// Total character length of this step's thinking text.
    #[serde(default)]
    pub thinking_chars: usize,
    /// Assistant response text or tool result payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Tool calls invoked during this assistant step.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<AgentHistoryToolCall>,
    /// Tool call ID referenced by a `tool_result` step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Tool name for a `tool_result` step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Whether a `tool_result` step reported an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// Non-cached prompt tokens prefilled in this step.
    #[serde(default)]
    pub input_tokens: u64,
    /// Cached prompt tokens hit in this step.
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Output tokens generated in this step.
    #[serde(default)]
    pub output_tokens: u64,
    /// Reasoning/thinking tokens generated in this step.
    #[serde(default)]
    pub reasoning_tokens: u64,
    /// Prefix cache hit percentage for this step (`cache_read / (input + cache_read) * 100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_pct: Option<f64>,
}

/// One grouped item in the everlasting orchestrator timeline (`"turn"` or `"compaction"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentHistoryItem {
    /// Entry ID anchoring this item (`pi.user` or `pi.compaction` entry ID).
    pub id: i64,
    /// Last durable entry ID belonging to this item.
    pub end_entry_id: i64,
    /// Item kind: `"turn"` or `"compaction"`.
    pub kind: String,
    /// Unix timestamp in milliseconds when the item began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<u64>,
    /// Unix timestamp in milliseconds when the last step finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    /// Trigger category (`"on_demand"`, `"manual"`, legacy `"poll"`, or `"compaction"`).
    pub trigger_kind: String,
    /// Human-readable trigger summary.
    pub trigger_summary: String,
    /// Model ID used for this turn, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Full or omitted input briefing text (always populated on single-item detail requests).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub briefing_text: Option<String>,
    /// Size of the input briefing in bytes.
    #[serde(default)]
    pub briefing_bytes: usize,
    /// Thinking preview (in list view) or full concatenated thinking (in detail view).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_preview: Option<String>,
    /// Total character length of all thinking text across steps in this turn.
    #[serde(default)]
    pub thinking_chars: usize,
    /// Final assistant decision text (or compaction summary text).
    pub response_text: String,
    /// Tool names executed in this turn (in call order).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_names: Vec<String>,
    /// Number of tool calls executed in this turn.
    #[serde(default)]
    pub tool_call_count: usize,
    /// Number of LLM calls (`pi.assistant` entries) in this turn.
    #[serde(default)]
    pub llm_call_count: usize,
    /// Whether any tool call or assistant step errored.
    #[serde(default)]
    pub has_error: bool,
    /// Whether this turn is still actively running (no final assistant text yet).
    #[serde(default)]
    pub in_progress: bool,
    /// Whether a mid-turn `pi.system` mutation occurred inside this turn.
    #[serde(default)]
    pub system_mutated: bool,
    /// Non-cached input tokens prefilled across all steps in this turn.
    #[serde(default)]
    pub input_tokens: u64,
    /// Cached prompt tokens hit across all steps in this turn.
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Output tokens generated across all steps in this turn.
    #[serde(default)]
    pub output_tokens: u64,
    /// Reasoning tokens generated across all steps in this turn.
    #[serde(default)]
    pub reasoning_tokens: u64,
    /// Weighted prefix-cache hit percentage across all LLM calls in this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_pct: Option<f64>,
    /// Detailed chronological steps (populated on single-item detail fetch, or summary in list).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<AgentHistoryStep>,
    /// For `"compaction"` items: durable entry ID that became the new context head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_entry_id: Option<i64>,
}

/// Paginated response for `GET …/workload/agent/history`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentHistoryResponse {
    /// Owning account ID.
    pub account_id: String,
    /// Storage backing this response (`"postgres"` or `"memory"`).
    pub source: String,
    /// Total durable entries stored for this account's everlasting session.
    pub total_entries: u64,
    /// Whether older items exist beyond `next_before_id`.
    pub has_more: bool,
    /// Pass as `?before_id=...` to fetch the next page of older items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_id: Option<i64>,
    /// Aggregate prefix-cache & token metrics across scanned history.
    pub cache_summary: AgentCacheSummary,
    /// Timeline items, newest first.
    pub items: Vec<AgentHistoryItem>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workload_stream_events_round_trip() {
        let demand = WorkloadStreamEvent::Demand(DemandEvent {
            seq: 7,
            at: 1_700_000_000,
            at_ms: 1_700_000_000_250,
            account_id: "acct-1".to_string(),
            model_id: "acme/chat".to_string(),
            request_id: "request-42".to_string(),
            kind: DemandEventKind::ColdVirtualModel,
            is_virtual_model: true,
            is_unified_pool: false,
            pool_member_models: Vec::new(),
            queue_depth_for_model: 1,
            total_account_queue_depth: 1,
            ready_workers_for_model: 0,
            total_slots_for_model: 0,
            busy_slots_for_model: 0,
            queue_timeout_secs: Some(900),
        });
        let json = serde_json::to_string(&demand).expect("serialize");
        let parsed: WorkloadStreamEvent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, demand);
    }

    #[test]
    fn legacy_poll_settings_are_accepted_and_retired() {
        let config: AgenticOrchestratorConfig = serde_json::from_value(serde_json::json!({
            "poll_interval_secs": 0, "on_demand_cooldown_secs": 8
        }))
        .unwrap();
        assert_eq!(config.on_demand_cooldown_secs, 8);
        assert!(
            serde_json::to_value(config)
                .unwrap()
                .get("poll_interval_secs")
                .is_none()
        );
    }

    #[test]
    fn fleet_settings_defaults_to_deterministic_mode() {
        let legacy: FleetSettings = serde_json::from_str(
            r#"{"enabled":true,"max_instances":4,"max_hourly_usd":8.0,"max_instance_hourly_usd":2.5}"#,
        )
        .expect("parse legacy settings");
        assert_eq!(legacy.orchestrator_mode, OrchestratorMode::Deterministic);
        assert!(legacy.agentic.is_none());
    }
}
