//! Rolling workload telemetry, demand event fan-out, and agent status tracking
//! for the optional `pi-durable` agentic workload manager.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use modelrelay_protocol::fleet_api::{FleetSettings, OrchestratorMode};
use modelrelay_protocol::workload_api::{
    AgentStatusReport, AgentStatusView, DemandEvent, DistributionStats, FleetWakeKind,
    WindowedQueueStats, WorkloadStreamEvent,
};
use tokio::sync::broadcast;

/// HTTP header set by the internal `pi-durable` agentic workload manager on its
/// own inference calls so they never recursively trigger on-demand demand events.
pub const INTERNAL_AGENT_HEADER: &str = "x-modelrelay-internal-agent";

/// Rolling aggregation windows exposed in every workload snapshot:
/// 2.5 minutes, 15 minutes, and 60 minutes.
pub const ROLLING_WINDOWS_SECS: [u64; 3] = [150, 900, 3600];

const MAX_RETENTION_MS: u64 = 3_600_000;
const MAX_DEPTH_SAMPLES: usize = 4_096;
const MAX_WAIT_SAMPLES: usize = 8_192;
const MAX_OUTCOME_EVENTS: usize = 16_384;
const STREAM_CHANNEL_CAPACITY: usize = 512;
/// How recent an agent heartbeat must be to show as connected in the dashboard.
const AGENT_HEARTBEAT_TTL_SECS: u64 = 90;

/// Current wall-clock time in Unix milliseconds.
#[must_use]
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Current wall-clock time in Unix seconds.
#[must_use]
pub fn now_unix_secs() -> u64 {
    now_unix_ms() / 1000
}

/// Request lifecycle event recorded for windowed throughput counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeKind {
    DispatchedImmediately,
    Queued,
    Completed,
    TimedOut,
    Failed,
    Cancelled,
    RejectedNoWorkers,
    RejectedQueueFull,
}

#[derive(Debug, Default)]
struct SeriesStore {
    depths: VecDeque<(u64, u32)>,
    waits: VecDeque<(u64, u64)>,
    outcomes: VecDeque<(u64, OutcomeKind)>,
    last_request_at_ms: Option<u64>,
}

impl SeriesStore {
    fn push_depth(&mut self, ts_ms: u64, depth: u32) {
        self.depths.push_back((ts_ms, depth));
        while self.depths.len() > MAX_DEPTH_SAMPLES {
            self.depths.pop_front();
        }
        self.prune_before(ts_ms.saturating_sub(MAX_RETENTION_MS));
    }

    fn push_wait(&mut self, ts_ms: u64, wait_ms: u64) {
        self.waits.push_back((ts_ms, wait_ms));
        while self.waits.len() > MAX_WAIT_SAMPLES {
            self.waits.pop_front();
        }
        self.prune_before(ts_ms.saturating_sub(MAX_RETENTION_MS));
    }

    fn push_outcome(&mut self, ts_ms: u64, outcome: OutcomeKind) {
        if matches!(
            outcome,
            OutcomeKind::DispatchedImmediately
                | OutcomeKind::Queued
                | OutcomeKind::RejectedNoWorkers
                | OutcomeKind::RejectedQueueFull
        ) {
            self.last_request_at_ms = Some(ts_ms);
        }
        self.outcomes.push_back((ts_ms, outcome));
        while self.outcomes.len() > MAX_OUTCOME_EVENTS {
            self.outcomes.pop_front();
        }
        self.prune_before(ts_ms.saturating_sub(MAX_RETENTION_MS));
    }

    fn prune_before(&mut self, cutoff_ms: u64) {
        while self.depths.front().is_some_and(|(ts, _)| *ts < cutoff_ms) {
            self.depths.pop_front();
        }
        while self.waits.front().is_some_and(|(ts, _)| *ts < cutoff_ms) {
            self.waits.pop_front();
        }
        while self.outcomes.front().is_some_and(|(ts, _)| *ts < cutoff_ms) {
            self.outcomes.pop_front();
        }
    }

    fn is_stale(&self, cutoff_ms: u64) -> bool {
        self.depths.back().is_none_or(|(ts, _)| *ts < cutoff_ms)
            && self.waits.back().is_none_or(|(ts, _)| *ts < cutoff_ms)
            && self.outcomes.back().is_none_or(|(ts, _)| *ts < cutoff_ms)
            && self.last_request_at_ms.is_none_or(|ts| ts < cutoff_ms)
    }

    fn summarize(&self, current_depth: u32, now_ms: u64) -> Vec<WindowedQueueStats> {
        ROLLING_WINDOWS_SECS
            .iter()
            .map(|&window_secs| {
                let cutoff = now_ms.saturating_sub(window_secs.saturating_mul(1000));
                let depth_values = self
                    .depths
                    .iter()
                    .filter(|(ts, _)| *ts >= cutoff)
                    .map(|(_, d)| f64::from(*d))
                    .collect::<Vec<_>>();
                #[allow(clippy::cast_precision_loss)]
                let wait_values = self
                    .waits
                    .iter()
                    .filter(|(ts, _)| *ts >= cutoff)
                    .map(|(_, w)| *w as f64)
                    .collect::<Vec<_>>();

                let mut dispatched_immediately = 0_u64;
                let mut queued = 0_u64;
                let mut completed = 0_u64;
                let mut timed_out = 0_u64;
                let mut failed = 0_u64;
                let mut cancelled = 0_u64;
                let mut rejected_no_workers = 0_u64;
                let mut rejected_queue_full = 0_u64;

                for (_, outcome) in self.outcomes.iter().filter(|(ts, _)| *ts >= cutoff) {
                    match outcome {
                        OutcomeKind::DispatchedImmediately => dispatched_immediately += 1,
                        OutcomeKind::Queued => queued += 1,
                        OutcomeKind::Completed => completed += 1,
                        OutcomeKind::TimedOut => timed_out += 1,
                        OutcomeKind::Failed => failed += 1,
                        OutcomeKind::Cancelled => cancelled += 1,
                        OutcomeKind::RejectedNoWorkers => rejected_no_workers += 1,
                        OutcomeKind::RejectedQueueFull => rejected_queue_full += 1,
                    }
                }
                let arrived =
                    dispatched_immediately + queued + rejected_no_workers + rejected_queue_full;
                #[allow(clippy::cast_precision_loss)]
                let requests_per_min = if window_secs > 0 {
                    (arrived as f64) * 60.0 / (window_secs as f64)
                } else {
                    0.0
                };

                WindowedQueueStats {
                    window_secs,
                    queue_depth: compute_distribution(
                        &depth_values,
                        Some(f64::from(current_depth)),
                    ),
                    wait_time_ms: compute_distribution(&wait_values, None),
                    arrived,
                    dispatched_immediately,
                    queued,
                    completed,
                    timed_out,
                    failed,
                    cancelled,
                    rejected_no_workers,
                    rejected_queue_full,
                    requests_per_min,
                }
            })
            .collect()
    }
}

#[derive(Debug, Default)]
struct AccountTelemetry {
    system: SeriesStore,
    models: HashMap<String, SeriesStore>,
}

/// Account-scoped rolling queue-depth, wait-time, and throughput recorder.
#[derive(Debug, Default)]
pub struct WorkloadTelemetry {
    accounts: HashMap<String, AccountTelemetry>,
}

impl WorkloadTelemetry {
    /// Record a request that was immediately dispatched with zero queue wait.
    pub fn record_immediate_dispatch(&mut self, account: &str, model: &str, now_ms: u64) {
        let acct = self.accounts.entry(account.to_string()).or_default();
        acct.system
            .push_outcome(now_ms, OutcomeKind::DispatchedImmediately);
        acct.system.push_wait(now_ms, 0);
        let entry = acct.models.entry(model.to_string()).or_default();
        entry.push_outcome(now_ms, OutcomeKind::DispatchedImmediately);
        entry.push_wait(now_ms, 0);
    }

    /// Record a request entering the queue and the new queue depth.
    pub fn record_queued(
        &mut self,
        account: &str,
        model: &str,
        model_depth: u32,
        account_depth: u32,
        now_ms: u64,
    ) {
        let acct = self.accounts.entry(account.to_string()).or_default();
        acct.system.push_outcome(now_ms, OutcomeKind::Queued);
        acct.system.push_depth(now_ms, account_depth);
        let entry = acct.models.entry(model.to_string()).or_default();
        entry.push_outcome(now_ms, OutcomeKind::Queued);
        entry.push_depth(now_ms, model_depth);
    }

    /// Record a queued request being dispatched to a worker after `wait_ms`.
    pub fn record_dequeued(
        &mut self,
        account: &str,
        model: &str,
        wait_ms: u64,
        model_depth: u32,
        account_depth: u32,
        now_ms: u64,
    ) {
        let acct = self.accounts.entry(account.to_string()).or_default();
        acct.system.push_wait(now_ms, wait_ms);
        acct.system.push_depth(now_ms, account_depth);
        let entry = acct.models.entry(model.to_string()).or_default();
        entry.push_wait(now_ms, wait_ms);
        entry.push_depth(now_ms, model_depth);
    }

    /// Record a request completion, failure, timeout, cancellation, or rejection.
    pub fn record_outcome(
        &mut self,
        account: &str,
        model: &str,
        outcome: OutcomeKind,
        wait_ms: Option<u64>,
        now_ms: u64,
    ) {
        let acct = self.accounts.entry(account.to_string()).or_default();
        acct.system.push_outcome(now_ms, outcome);
        if let Some(ms) = wait_ms {
            acct.system.push_wait(now_ms, ms);
        }
        let entry = acct.models.entry(model.to_string()).or_default();
        entry.push_outcome(now_ms, outcome);
        if let Some(ms) = wait_ms {
            entry.push_wait(now_ms, ms);
        }
    }

    /// Periodic 1-second queue-depth sampling across active accounts and models,
    /// ensuring idle zero-depth periods are faithfully reflected in `min/avg/stdev`.
    pub fn sample_depths(
        &mut self,
        account_depths: &HashMap<String, u32>,
        model_depths: &HashMap<(String, String), u32>,
        active_accounts: &HashSet<String>,
        now_ms: u64,
    ) {
        let cutoff = now_ms.saturating_sub(MAX_RETENTION_MS);
        for account in active_accounts {
            let acct = self.accounts.entry(account.clone()).or_default();
            let sys_depth = account_depths.get(account).copied().unwrap_or(0);
            acct.system.push_depth(now_ms, sys_depth);
        }
        for ((account, model), &depth) in model_depths {
            let acct = self.accounts.entry(account.clone()).or_default();
            acct.models
                .entry(model.clone())
                .or_default()
                .push_depth(now_ms, depth);
        }
        for (account, acct) in &mut self.accounts {
            if !active_accounts.contains(account) {
                let sys_depth = account_depths.get(account).copied().unwrap_or(0);
                acct.system.push_depth(now_ms, sys_depth);
            }
            for (model, series) in &mut acct.models {
                if !model_depths.contains_key(&(account.clone(), model.clone())) {
                    series.push_depth(now_ms, 0);
                }
            }
            acct.models.retain(|_, series| !series.is_stale(cutoff));
        }
        self.accounts.retain(|account, acct| {
            active_accounts.contains(account) || !acct.system.is_stale(cutoff)
        });
    }

    /// Rolling account-wide windows (`150s`, `900s`, `3600s`).
    #[must_use]
    pub fn system_windows(
        &self,
        account: &str,
        current_depth: u32,
        now_ms: u64,
    ) -> Vec<WindowedQueueStats> {
        self.accounts.get(account).map_or_else(
            || SeriesStore::default().summarize(current_depth, now_ms),
            |acct| acct.system.summarize(current_depth, now_ms),
        )
    }

    /// Rolling windows for a single model (`150s`, `900s`, `3600s`).
    #[must_use]
    pub fn model_windows(
        &self,
        account: &str,
        model: &str,
        current_depth: u32,
        now_ms: u64,
    ) -> Vec<WindowedQueueStats> {
        self.accounts
            .get(account)
            .and_then(|acct| acct.models.get(model))
            .map_or_else(
                || SeriesStore::default().summarize(current_depth, now_ms),
                |series| series.summarize(current_depth, now_ms),
            )
    }

    /// Every model ID with recent telemetry for `account`.
    #[must_use]
    pub fn known_models(&self, account: &str) -> Vec<String> {
        self.accounts
            .get(account)
            .map(|acct| acct.models.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Unix seconds when `model` last received a request in `account`.
    #[must_use]
    pub fn last_request_at(&self, account: &str, model: &str) -> Option<u64> {
        self.accounts
            .get(account)
            .and_then(|acct| acct.models.get(model))
            .and_then(|series| series.last_request_at_ms.map(|ms| ms / 1000))
    }
}

/// Computes `count`, `min`, `avg`, `max`, population `stdev`, `p50`, and `p95`.
#[must_use]
pub fn compute_distribution(samples: &[f64], current: Option<f64>) -> DistributionStats {
    if samples.is_empty() {
        return DistributionStats {
            count: 0,
            current,
            min: None,
            avg: None,
            max: None,
            stdev: None,
            p50: None,
            p95: None,
        };
    }
    let mut sorted = samples
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .collect::<Vec<_>>();
    if sorted.is_empty() {
        return DistributionStats {
            count: 0,
            current,
            min: None,
            avg: None,
            max: None,
            stdev: None,
            p50: None,
            p95: None,
        };
    }
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    #[allow(clippy::cast_precision_loss)]
    let n_f64 = n as f64;
    let sum: f64 = sorted.iter().sum();
    let avg = sum / n_f64;
    let variance: f64 = sorted.iter().map(|v| (v - avg).powi(2)).sum::<f64>() / n_f64;
    let stdev = variance.sqrt();

    DistributionStats {
        count: u64::try_from(n).unwrap_or(u64::MAX),
        current,
        min: Some(sorted[0]),
        avg: Some(avg),
        max: Some(sorted[n - 1]),
        stdev: Some(stdev),
        p50: Some(percentile(&sorted, 0.50)),
        p95: Some(percentile(&sorted, 0.95)),
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.len() == 1 {
        return sorted[0];
    }
    #[allow(clippy::cast_precision_loss)]
    let rank = p.clamp(0.0, 1.0) * ((sorted.len() - 1) as f64);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let lower = rank.floor() as usize;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let upper = rank.ceil() as usize;
    if lower == upper {
        sorted[lower]
    } else {
        #[allow(clippy::cast_precision_loss)]
        let frac = rank - (lower as f64);
        sorted[lower] + frac * (sorted[upper] - sorted[lower])
    }
}

#[derive(Debug, Clone)]
struct StoredAgentStatus {
    report: AgentStatusReport,
    received_at: u64,
}

/// Real-time demand event broadcaster and per-account agent status store.
#[derive(Debug)]
pub struct WorkloadHub {
    sender: broadcast::Sender<WorkloadStreamEvent>,
    seq: AtomicU64,
    agent_statuses: Mutex<HashMap<String, StoredAgentStatus>>,
    hosted_daemon_heartbeat_at: Mutex<Option<u64>>,
}

impl Default for WorkloadHub {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkloadHub {
    #[must_use]
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(STREAM_CHANNEL_CAPACITY);
        Self {
            sender,
            seq: AtomicU64::new(1),
            agent_statuses: Mutex::new(HashMap::new()),
            hosted_daemon_heartbeat_at: Mutex::new(None),
        }
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Subscribe to real-time demand and control events across accounts.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<WorkloadStreamEvent> {
        self.sender.subscribe()
    }

    /// Broadcast a demand event.
    pub fn emit_demand(&self, mut event: DemandEvent) {
        event.seq = self.next_seq();
        let _ = self.sender.send(WorkloadStreamEvent::Demand(event));
    }

    pub(crate) fn fleet_event(
        &self,
        (account_id, model_id): modelrelay_fleet::ModelKey,
        kind: FleetWakeKind,
    ) -> WorkloadStreamEvent {
        WorkloadStreamEvent::Fleet {
            seq: self.next_seq(),
            at: now_unix_secs(),
            account_id,
            model_id,
            kind,
        }
    }

    pub(crate) fn emit_fleet(&self, key: modelrelay_fleet::ModelKey, kind: FleetWakeKind) {
        let _ = self.sender.send(self.fleet_event(key, kind));
    }

    /// Broadcast a manual operator trigger to wake the agent immediately.
    pub fn emit_manual_trigger(&self, account_id: String, reason: String) {
        let _ = self.sender.send(WorkloadStreamEvent::ManualTrigger {
            seq: self.next_seq(),
            at: now_unix_secs(),
            account_id,
            reason,
        });
    }

    /// Broadcast a manual compaction request to the agent.
    pub fn emit_compact_requested(&self, account_id: String, instructions: Option<String>) {
        let _ = self.sender.send(WorkloadStreamEvent::CompactRequested {
            seq: self.next_seq(),
            at: now_unix_secs(),
            account_id,
            instructions,
        });
    }

    /// Broadcast an orchestrator settings update to the agent.
    pub fn emit_settings_changed(&self, account_id: String, orchestrator_mode: OrchestratorMode) {
        let _ = self.sender.send(WorkloadStreamEvent::SettingsChanged {
            seq: self.next_seq(),
            at: now_unix_secs(),
            account_id,
            orchestrator_mode,
        });
    }

    /// Store the latest heartbeat and recent turn log posted by the agent daemon.
    pub fn update_agent_report(&self, account_id: &str, mut report: AgentStatusReport) {
        let now = now_unix_secs();
        if report.last_heartbeat_at == 0 {
            report.last_heartbeat_at = now;
        }
        if report.recent_turns.len() > 50 {
            report.recent_turns.truncate(50);
        }
        if report.notes.len() > 100 {
            report.notes.truncate(100);
        }
        let mut guard = self
            .agent_statuses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(
            account_id.to_string(),
            StoredAgentStatus {
                report,
                received_at: now,
            },
        );
    }

    /// Record a liveness heartbeat from the hosted multi-account agent daemon.
    pub fn record_hosted_daemon_heartbeat(&self) {
        let mut guard = self
            .hosted_daemon_heartbeat_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(now_unix_secs());
    }

    /// Whether the hosted multi-account agent daemon has heartbeated recently.
    #[must_use]
    pub fn is_hosted_daemon_online(&self) -> bool {
        let now = now_unix_secs();
        self.hosted_daemon_heartbeat_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some_and(|at| now.saturating_sub(at) <= AGENT_HEARTBEAT_TTL_SECS)
    }

    /// Read the account's live agent status view.
    #[must_use]
    pub fn agent_status(&self, account_id: &str, settings: &FleetSettings) -> AgentStatusView {
        let now = now_unix_secs();
        let stored = self
            .agent_statuses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(account_id)
            .cloned();
        let connected = stored
            .as_ref()
            .is_some_and(|s| now.saturating_sub(s.received_at) <= AGENT_HEARTBEAT_TTL_SECS);
        let hosted_agent_online = self.is_hosted_daemon_online();
        AgentStatusView {
            account_id: account_id.to_string(),
            orchestrator_mode: settings.orchestrator_mode,
            config: settings.agentic.clone().unwrap_or_default(),
            connected,
            hosted_agent_online,
            report: stored.map(|s| s.report),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_distribution_calculates_exact_stats() {
        let stats = compute_distribution(&[2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0], Some(3.0));
        assert_eq!(stats.count, 8);
        assert_eq!(stats.current, Some(3.0));
        assert_eq!(stats.min, Some(2.0));
        assert_eq!(stats.max, Some(9.0));
        assert!((stats.avg.unwrap() - 5.0).abs() < 1e-9);
        assert!((stats.stdev.unwrap() - 2.0).abs() < 1e-9);
        assert!((stats.p50.unwrap() - 4.5).abs() < 1e-9);
        assert!(stats.p95.unwrap() > 8.0);
    }

    #[test]
    fn rolling_windows_separate_short_and_long_activity() {
        let mut telemetry = WorkloadTelemetry::default();
        let t0 = 10_000_000_u64;
        // Older activity 10 minutes ago (inside 15m and 60m, outside 2.5m)
        telemetry.record_queued("acct", "m1", 4, 4, t0 - 600_000);
        telemetry.record_dequeued("acct", "m1", 1200, 3, 3, t0 - 598_800);

        // Recent activity 30 seconds ago (inside all 3 windows)
        telemetry.record_queued("acct", "m1", 1, 1, t0 - 30_000);
        telemetry.record_dequeued("acct", "m1", 250, 0, 0, t0 - 29_750);

        let windows = telemetry.model_windows("acct", "m1", 0, t0);
        assert_eq!(windows.len(), 3);
        // 150s window sees only the recent request
        assert_eq!(windows[0].window_secs, 150);
        assert_eq!(windows[0].queued, 1);
        assert_eq!(windows[0].wait_time_ms.max, Some(250.0));
        assert_eq!(windows[0].queue_depth.max, Some(1.0));

        // 900s window sees both requests
        assert_eq!(windows[1].window_secs, 900);
        assert_eq!(windows[1].queued, 2);
        assert_eq!(windows[1].wait_time_ms.max, Some(1200.0));
        assert_eq!(windows[1].queue_depth.max, Some(4.0));
    }
}
