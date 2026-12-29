//! Deciding what the fleet should do next.
//!
//! [`plan`] is a pure function from what was observed to a list of actions.
//! It rents nothing and ends nothing itself, which is what makes the fleet's
//! behaviour testable: every way a GPU cloud can misbehave is a `World` that
//! can be written down, and the right response is an [`Action`] to assert.

use std::collections::{HashMap, HashSet};

use modelrelay_protocol::fleet_api::{
    CloudKind, FleetSettings, InstanceState, OrchestratorMode, ScaleDownStatus, ScaleUpStatus,
    VirtualModelState, VirtualModelStatus,
};
use modelrelay_protocol::workload_api::FleetWakeKind;

use crate::cloud::RentalState;
use crate::diagnose::diagnose;
use crate::reuse::{self, ReuseMode};
use crate::runtime::{self, fingerprint};
use crate::state::{DrainTarget, InstanceRecord, ModelKey, ModelNote, ModelRecord, Scope};

pub(crate) const NO_FIRST_CONTACT: &str =
    "the instance never contacted the relay; the image may have failed to pull or start";
pub(crate) const BOOT_TIMEOUT: &str = "the instance took longer than the boot timeout";
pub(crate) const LOST_BOOT_REPORTS: &str = "the instance stopped reporting while booting";

/// Minimum seconds a ready instance must serve before oversubscribed fair-share
/// rebalancing may preempt it for another model (prevents ping-pong thrashing).
pub const REBALANCE_HOLD_SECS: u64 = 120;

/// Minimum seconds a ready instance must have been ready before an unconstrained
/// surplus donor or constrained idle donor is reallocated to another model.
pub const SURPLUS_REALLOC_GRACE_SECS: u64 = 30;

/// Seconds of zero-demand idleness before an unconstrained surplus instance
/// may be repurposed to a waiting model instead of renting a fresh GPU.
pub const UNCONSTRAINED_IDLE_REALLOC_SECS: u64 = 60;

/// How patient the fleet is, in seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannerConfig {
    /// From rental to the instance's first call home. Covers the image pull.
    pub first_contact_secs: u64,
    /// Silence from a booting instance before it is given up on.
    pub report_lost_secs: u64,
    /// How long a serving instance may be without its worker.
    pub worker_lost_secs: u64,
    /// How long a draining instance may take to finish its requests.
    pub drain_secs: u64,
    /// How long a rental whose outcome is unknown is waited for.
    pub reconcile_secs: u64,
    /// Listings in a row that must omit a rental before it is taken as gone.
    pub missing_listings: u32,
    /// Seconds between attempts to end a rental that will not end.
    pub end_retry_secs: u64,
}

impl Default for PlannerConfig {
    fn default() -> Self {
        Self {
            first_contact_secs: 1200,
            report_lost_secs: 300,
            worker_lost_secs: 90,
            drain_secs: 330,
            reconcile_secs: 600,
            missing_listings: 2,
            end_retry_secs: 30,
        }
    }
}

/// Everything the planner is told.
#[derive(Debug, Clone)]
pub struct World<'a> {
    /// Unix seconds now.
    pub now: u64,
    /// Unix seconds when this process began observing. Nothing observed
    /// before then counts as silence.
    pub started_at: u64,
    /// The planner's patience.
    pub config: &'a PlannerConfig,
    /// A reason nothing can be rented at all, such as a relay with no public URL.
    pub halt: Option<&'a str>,
    /// Every registered model.
    pub models: &'a [ModelRecord],
    /// Every instance that has not ended, as last observed.
    pub instances: &'a [InstanceRecord],
    /// What is remembered about each model.
    pub notes: &'a HashMap<ModelKey, ModelNote>,
    /// Requests waiting in the relay's queue for each model.
    pub queued: &'a HashMap<ModelKey, u32>,
    /// Each account's limits. An account without an entry has the defaults.
    pub settings: &'a HashMap<Scope, FleetSettings>,
    /// The clouds each account has a usable key for.
    pub clouds: &'a HashMap<Scope, Vec<CloudKind>>,
    /// Dollars each account has spent since midnight UTC.
    pub spent_today: &'a HashMap<Scope, f64>,
    /// Learned minimum CUDA driver major version per model, when a server has
    /// previously hit an older driver.
    pub driver_floors: &'a HashMap<ModelKey, u32>,
    /// Effective minimum warm instances pinned by active client warm leases.
    pub leased_minimums: &'a HashMap<ModelKey, u32>,
}

/// Effective warm floor for `model`: max of its configured `min_instances` and
/// any active client warm lease floor, capped at `max_instances`.
fn effective_min_instances(world: &World<'_>, model: &ModelRecord) -> u32 {
    let leased = world
        .leased_minimums
        .get(&model.key())
        .copied()
        .unwrap_or(0);
    model
        .spec
        .scaling
        .min_instances
        .max(leased)
        .min(model.spec.scaling.max_instances)
}

/// Use the same target for launches, idle capacity and fair-share allocation.
/// A configured threshold of 3 asks for the second instance at 3 requests,
/// the third at 6, and so on. Zero demand only keeps the warm floor.
fn desired_instances(model: &ModelRecord, demand: u32, minimum: u32) -> u32 {
    let scaling = &model.spec.scaling;
    let needed = match scaling.scale_up_at_concurrency {
        Some(threshold) if demand > 0 => (demand / threshold.max(1)).saturating_add(1),
        _ => demand.div_ceil(runtime::max_concurrency(&model.spec).max(1)),
    };
    needed.clamp(minimum, scaling.max_instances)
}

/// Apply the same observation window to fair-share allocation, reuse and
/// fresh rentals. A dip or a change in the number of machines starts a new
/// window. Even a very large burst can qualify only one extra replica at once.
fn scale_target(
    world: &World<'_>,
    model: &ModelRecord,
    demand: u32,
    minimum: u32,
    have: u32,
) -> (u32, Option<ScaleUpStatus>) {
    let desired = desired_instances(model, demand, minimum);
    let scaling = &model.spec.scaling;
    let window = scaling.scale_up_sustain_secs;
    if window == 0 || have >= scaling.max_instances {
        return (desired, None);
    }
    if have < minimum.max(1) {
        return (desired.min(minimum.max(1)), None);
    }
    let required_demand = scaling.scale_up_at_concurrency.map_or_else(
        || {
            runtime::max_concurrency(&model.spec)
                .saturating_mul(have)
                .saturating_add(1)
        },
        |threshold| threshold.saturating_mul(have),
    );
    let eligible_at = (demand >= required_demand).then(|| {
        world
            .notes
            .get(&model.key())
            .and_then(|note| note.scale_up)
            .filter(|last| last.required_demand == required_demand)
            .and_then(|last| last.eligible_at)
            .unwrap_or_else(|| world.now.saturating_add(u64::from(window)))
    });
    let eligible = eligible_at.is_some_and(|due| world.now >= due);
    let status = ScaleUpStatus {
        demand,
        required_demand,
        eligible_at,
        eligible,
    };
    (desired.min(have + u32::from(eligible)), Some(status))
}

/// Track how long each additional ready replica has been unnecessary. For
/// example, if demand falls from three replicas to two and then to one, the
/// second replica must still get its own full timeout. Traffic that fits on
/// the first replica can move between workers without resetting either timer.
fn observe_ready_surplus(
    previous: &[Option<u64>],
    ready: u32,
    keep_ready: u32,
    now: u64,
    timeout: u64,
    matured: &mut Vec<usize>,
) -> (Vec<Option<u64>>, ScaleDownStatus) {
    let mut since = vec![None; ready as usize];
    let mut next_at = None;
    for (index, slot) in since.iter_mut().enumerate().skip(keep_ready as usize) {
        let start = previous.get(index).copied().flatten().unwrap_or(now);
        *slot = Some(start);
        let due = start.saturating_add(timeout);
        if due <= now {
            matured.push(index);
        } else {
            next_at = Some(next_at.unwrap_or(due).min(due));
        }
    }
    (
        since,
        ScaleDownStatus {
            keep_ready,
            eligible: u32::try_from(matured.len()).unwrap_or(u32::MAX),
            next_at,
        },
    )
}

/// Decision points that are currently actionable. Track the same ordinal
/// slots as the idle timers: a different spare can mature just as demand
/// reclaims another, leaving the total number eligible unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AgentAdvice {
    shortfall: u32,
    matured: Vec<usize>,
    signals: Vec<FleetWakeKind>,
}

impl AgentAdvice {
    pub(crate) fn wakes_since(&self, previous: &Self) -> Vec<FleetWakeKind> {
        let mut wakes = Vec::new();
        if self.shortfall > previous.shortfall {
            wakes.push(FleetWakeKind::MinimumShortfall);
        }
        if self
            .matured
            .iter()
            .any(|slot| previous.matured.binary_search(slot).is_err())
        {
            wakes.push(FleetWakeKind::SurplusReady);
        }
        for kind in &self.signals {
            if !previous.signals.contains(kind) {
                wakes.push(*kind);
            }
        }
        wakes
    }
}

/// One thing to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// The instance's worker is connected: it is serving.
    Ready {
        /// The instance.
        instance_id: String,
    },
    /// Stop sending the instance new requests, then end it.
    Drain {
        /// The instance.
        instance_id: String,
        /// Why.
        reason: String,
    },
    /// Stop sending the instance new requests (or retarget an already-draining
    /// instance), then park it in warm standby or repurpose it directly once
    /// in-flight requests finish.
    DrainForReuse {
        /// The instance.
        instance_id: String,
        /// What to do when draining completes.
        target: DrainTarget,
        /// Why.
        reason: String,
    },
    /// Unload the instance's model and hold the GPU warm in standby awaiting reuse.
    Standby {
        /// The instance.
        instance_id: String,
        /// Why.
        reason: String,
    },
    /// Repurpose an existing live GPU instance to serve `key`, either in-place
    /// inside its container or via an in-place cloud container image swap.
    Repurpose {
        /// The existing live instance to reuse.
        instance_id: String,
        /// The target virtual model.
        key: ModelKey,
        /// Whether to reload in-place or replace the container image on the cloud.
        mode: ReuseMode,
        /// Why.
        reason: String,
    },
    /// Ask the cloud to end the instance.
    End {
        /// The instance.
        instance_id: String,
        /// Why.
        reason: String,
        /// Whether this counts as a failure of the instance.
        failed: bool,
        /// Whether the failure is one only the model's owner can remove, so
        /// that nothing more is launched for the model until it changes.
        hold: bool,
    },
    /// Ask again for an instance the cloud has not ended yet.
    RetryEnd {
        /// The instance.
        instance_id: String,
    },
    /// The cloud confirms the instance is gone: close its record.
    Close {
        /// The instance.
        instance_id: String,
    },
    /// Rent one more instance for a model.
    Launch {
        /// The model.
        key: ModelKey,
        /// The most it may cost, in dollars an hour.
        price_cap: f64,
        /// The instance it is rented beside, when that one is slow to start:
        /// it goes on another host, and whichever serves first is kept.
        hedge_for: Option<String>,
        /// The instance it takes over from, when that one serves a
        /// configuration the model no longer has: that one serves on until
        /// this one does.
        replaces: Option<String>,
    },
}

/// How one model stands after planning.
#[derive(Debug, Clone, PartialEq)]
pub struct Outlook {
    /// The model.
    pub key: ModelKey,
    /// Its status, for the API.
    pub status: VirtualModelStatus,
    pub(crate) agent: AgentAdvice,
    /// Since when it has had more instances than it needs.
    pub surplus_since: Option<u64>,
    /// Per-replica surplus timers for the agent's next observation.
    pub ready_surplus_since: Vec<Option<u64>>,
    /// Why requests for it should be refused at once rather than queued.
    pub block: Option<String>,
}

/// The planner's answer.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    /// What to do, in order.
    pub actions: Vec<Action>,
    /// How each model stands.
    pub outlooks: Vec<Outlook>,
}

/// Decides what to do about the world as observed.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn plan(world: &World<'_>) -> Plan {
    let mut out = Plan::default();
    let models = world
        .models
        .iter()
        .map(|model| (model.key(), model))
        .collect::<HashMap<_, _>>();
    let plans = world
        .models
        .iter()
        .filter_map(|model| Some((model.key(), runtime::plan(&model.spec).ok()?)))
        .collect::<HashMap<_, _>>();

    // Instances the lifecycle rules have already dealt with this tick; the
    // scaling rules leave them alone.
    let mut settled = HashSet::new();
    // Models with an instance failing right now. Their replacement waits for
    // the next tick, by when the failure has set the pause before a retry.
    let mut failing = Vec::new();
    // Instances repurposed directly during lifecycle (e.g. finished draining for
    // reassignment) count toward their target model immediately this tick.
    let mut incoming_reassignments: HashMap<ModelKey, u32> = HashMap::new();
    for instance in world.instances {
        let model = models.get(&instance.model_key()).copied();
        if let Some(action) = judge(world, instance, model, &models, &plans) {
            if !matches!(action, Action::Ready { .. }) {
                settled.insert(instance.id.as_str());
            }
            if matches!(action, Action::End { failed: true, .. }) {
                failing.push(instance.model_key());
            }
            if let Action::Repurpose { ref key, .. } = action {
                *incoming_reassignments.entry(key.clone()).or_default() += 1;
            }
            out.actions.push(action);
        } else if instance.state == InstanceState::Draining
            && let Some(target_model) = instance.reassign_target()
        {
            *incoming_reassignments
                .entry((instance.owner.clone(), target_model.to_string()))
                .or_default() += 1;
        }
    }

    let mut scope_usage: HashMap<&Scope, (u32, f64)> = HashMap::new();
    for instance in world.instances {
        if instance.state != InstanceState::Terminating && !settled.contains(instance.id.as_str()) {
            let usage = scope_usage.entry(&instance.owner).or_default();
            usage.0 += 1;
            usage.1 += instance.hourly_usd;
        }
    }

    let mut enabled_models_by_scope: HashMap<&Scope, usize> = HashMap::new();
    let mut reserved: HashMap<&Scope, u64> = HashMap::new();
    for model in world.models.iter().filter(|m| m.spec.enabled) {
        *enabled_models_by_scope.entry(&model.owner).or_default() += 1;
        let floor = effective_min_instances(world, model);
        if floor > 0 {
            *reserved.entry(&model.owner).or_default() += u64::from(floor);
        }
    }

    // Track warm standby spares and already-draining reusable instances per scope.
    let mut available_standby: Vec<&InstanceRecord> = world
        .instances
        .iter()
        .filter(|i| i.state == InstanceState::Standby && !settled.contains(i.id.as_str()))
        .collect();
    let mut available_draining: Vec<&InstanceRecord> = world
        .instances
        .iter()
        .filter(|i| {
            i.state == InstanceState::Draining
                && !settled.contains(i.id.as_str())
                && i.reassign_target().is_none()
        })
        .collect();
    let mut standby_pool_count: HashMap<&Scope, u32> = HashMap::new();
    for instance in world.instances {
        if settled.contains(instance.id.as_str()) {
            continue;
        }
        if instance.state == InstanceState::Standby
            || (instance.state == InstanceState::Draining
                && matches!(instance.drain_target, Some(DrainTarget::Standby)))
        {
            *standby_pool_count.entry(&instance.owner).or_default() += 1;
        }
    }

    // Compute per-account fair-share GPU targets and donor budgets across all
    // enabled deterministic models so shifting demand dynamically reallocates GPUs.
    let (fair_targets, mut donor_pool) =
        compute_reallocation_state(world, &settled, &incoming_reassignments);
    let mut claimed: HashSet<String> = HashSet::new();

    // Order models so those with active demand claim warm spares and donors
    // before zero-demand models with only min_instances, keeping deterministic
    // ties by original registration order.
    let mut model_indices: Vec<usize> = (0..world.models.len()).collect();
    model_indices.sort_by_key(|&idx| {
        let m = &world.models[idx];
        let q = world.queued.get(&m.key()).copied().unwrap_or(0);
        (q == 0, idx)
    });

    let mut outlooks_by_index: Vec<Option<Outlook>> = vec![None; world.models.len()];
    for idx in model_indices {
        let model = &world.models[idx];
        let pause = failing.contains(&model.key());
        let other_minimums = reserved
            .get(&model.owner)
            .copied()
            .unwrap_or(0)
            .saturating_sub(u64::from(effective_min_instances(world, model)));
        let ctx = ScaleContext {
            settled: &settled,
            claimed: &mut claimed,
            plans: &plans,
            incoming_reassignments: &mut incoming_reassignments,
            available_standby: &mut available_standby,
            available_draining: &mut available_draining,
            standby_pool_count: &mut standby_pool_count,
            enabled_models_count: enabled_models_by_scope
                .get(&model.owner)
                .copied()
                .unwrap_or(0),
            fair_target: fair_targets.get(&model.key()).copied(),
            donor_pool: &mut donor_pool,
            pause,
            scope_usage: &mut scope_usage,
            other_minimums,
        };
        let outlook = scale(world, model, ctx, &mut out);
        outlooks_by_index[idx] = Some(outlook);
    }
    out.outlooks = outlooks_by_index.into_iter().flatten().collect();

    // Trim any excess warm spares beyond warm_spare_max_instances (oldest and
    // most expensive first).
    let mut standby_by_scope: HashMap<&Scope, Vec<&InstanceRecord>> = HashMap::new();
    for instance in &available_standby {
        if !claimed.contains(&instance.id) {
            standby_by_scope
                .entry(&instance.owner)
                .or_default()
                .push(*instance);
        }
    }
    let default_settings = FleetSettings::default();
    for (owner, mut spares) in standby_by_scope {
        let settings = world.settings.get(owner).unwrap_or(&default_settings);
        let limit = if settings.reuse_instances && settings.warm_spare_ttl_secs > 0 {
            settings.warm_spare_max_instances as usize
        } else {
            0
        };
        if spares.len() > limit {
            spares.sort_by(|a, b| {
                a.standby_since
                    .unwrap_or(0)
                    .cmp(&b.standby_since.unwrap_or(0))
                    .then_with(|| b.hourly_usd.total_cmp(&a.hourly_usd))
                    .then_with(|| a.id.cmp(&b.id))
            });
            let excess = spares.len() - limit;
            for spare in spares.into_iter().take(excess) {
                out.actions.push(Action::End {
                    instance_id: spare.id.clone(),
                    reason: "warm standby pool limit reached".to_string(),
                    failed: false,
                    hold: false,
                });
            }
        }
    }

    out
}

/// Active donor instances that can be gracefully reallocated from one model to
/// another without dropping the donor below its fair-share target or minimum.
#[derive(Debug, Default)]
struct DonorPool<'a> {
    /// Per donor model: `(can_donate_unconstrained, can_donate_constrained, ready_candidates)`.
    by_model: HashMap<ModelKey, ModelDonors<'a>>,
}

#[derive(Debug)]
struct ModelDonors<'a> {
    /// Surplus above current demand (idle/excess instances).
    surplus: u32,
    /// Surplus above fair-share target under account contention (includes `surplus`).
    over_fair_target: u32,
    /// Whether this donor model has been idle long enough for unconstrained reuse.
    idle_long_enough: bool,
    /// Donor's `Ready` capacity instances (candidate pool).
    instances: Vec<&'a InstanceRecord>,
}

/// Computes fair-share GPU targets per model under account `max_instances`
/// contention and identifies models with donate-able surplus or over-allocated
/// instances.
#[allow(clippy::too_many_lines)]
fn compute_reallocation_state<'a>(
    world: &World<'a>,
    settled: &HashSet<&str>,
    incoming: &HashMap<ModelKey, u32>,
) -> (HashMap<ModelKey, u32>, DonorPool<'a>) {
    struct ModelInfo<'a> {
        model: &'a ModelRecord,
        key: ModelKey,
        demand: u32,
        concurrency: u32,
        raw_desired: u32,
        min_instances: u32,
        have_total: u32,
        ready_instances: Vec<&'a InstanceRecord>,
        idle_long_enough: bool,
    }

    let default_settings = FleetSettings::default();

    let mut by_scope: HashMap<&Scope, Vec<&ModelRecord>> = HashMap::new();
    for model in world.models {
        by_scope.entry(&model.owner).or_default().push(model);
    }

    let mut targets: HashMap<ModelKey, u32> = HashMap::new();
    let mut donors = DonorPool::default();

    for (owner, scope_models) in by_scope {
        let settings = world.settings.get(owner).unwrap_or(&default_settings);
        if settings.orchestrator_mode != OrchestratorMode::Deterministic
            || !settings.enabled
            || !settings.reuse_instances
        {
            continue;
        }
        let enabled: Vec<&ModelRecord> = scope_models
            .into_iter()
            .filter(|m| m.spec.enabled)
            .collect();
        if enabled.len() < 2 {
            continue;
        }

        let mut infos = Vec::with_capacity(enabled.len());
        let mut raw_sum = 0_u64;
        for model in enabled {
            let key = model.key();
            let cap: Vec<&InstanceRecord> = world
                .instances
                .iter()
                .filter(|i| {
                    i.owner == model.owner
                        && i.model_id == model.spec.model_id
                        && i.state.is_capacity()
                        && !settled.contains(i.id.as_str())
                })
                .collect();
            let load: u32 = cap
                .iter()
                .filter_map(|i| i.worker.as_ref())
                .map(|w| w.in_flight)
                .sum();
            let queued = world.queued.get(&key).copied().unwrap_or(0);
            let demand = queued.saturating_add(load);
            // Weight contention by actual request capacity, even when a
            // model asks for extra headroom.
            let concurrency = runtime::max_concurrency(&model.spec).max(1);
            let effective_min = effective_min_instances(world, model);
            let have_total = u32::try_from(cap.len()).unwrap_or(u32::MAX)
                + incoming.get(&key).copied().unwrap_or(0);
            let (raw_desired, _) = scale_target(world, model, demand, effective_min, have_total);
            raw_sum += u64::from(raw_desired);

            let ready_instances: Vec<&InstanceRecord> = cap
                .iter()
                .copied()
                .filter(|i| i.state == InstanceState::Ready && i.worker.is_some())
                .collect();
            let note = world.notes.get(&key);
            let idle_threshold = model
                .spec
                .scaling
                .idle_timeout_secs
                .min(UNCONSTRAINED_IDLE_REALLOC_SECS);
            let idle_long_enough = demand == 0
                && effective_min == 0
                && note
                    .and_then(|n| n.surplus_since)
                    .is_some_and(|since| world.now.saturating_sub(since) >= idle_threshold);

            infos.push(ModelInfo {
                model,
                key,
                demand,
                concurrency,
                raw_desired,
                min_instances: effective_min,
                have_total,
                ready_instances,
                idle_long_enough,
            });
        }

        let budget = settings.max_instances;
        let mut alloc = vec![0_u32; infos.len()];
        if raw_sum <= u64::from(budget) {
            for (idx, info) in infos.iter().enumerate() {
                alloc[idx] = info.raw_desired;
            }
        } else {
            // 1. Honor min_instances floors first.
            let mut used = 0_u32;
            for (idx, info) in infos.iter().enumerate() {
                let floor = info.min_instances.min(budget.saturating_sub(used));
                alloc[idx] = floor;
                used += floor;
            }
            // 2. Anti-starvation: give at least 1 GPU to every active model with demand > 0.
            let mut starving: Vec<usize> = infos
                .iter()
                .enumerate()
                .filter(|(idx, info)| alloc[*idx] == 0 && info.raw_desired > 0)
                .map(|(idx, _)| idx)
                .collect();
            starving.sort_by(|&a, &b| {
                infos[b].demand.cmp(&infos[a].demand).then_with(|| {
                    infos[a]
                        .model
                        .spec
                        .model_id
                        .cmp(&infos[b].model.spec.model_id)
                })
            });
            for idx in starving {
                if used >= budget {
                    break;
                }
                alloc[idx] = 1;
                used += 1;
            }
            // 3. D'Hondt highest-averages proportional distribution for remaining slots.
            while used < budget {
                let best = infos
                    .iter()
                    .enumerate()
                    .filter(|(idx, info)| alloc[*idx] < info.raw_desired)
                    .max_by(|&(a, ia), &(b, ib)| {
                        // Compare demand_a / (conc_a * (alloc_a + 1)) vs demand_b / (conc_b * (alloc_b + 1))
                        let lhs = u128::from(ia.demand)
                            * u128::from(ib.concurrency)
                            * u128::from(alloc[b] + 1);
                        let rhs = u128::from(ib.demand)
                            * u128::from(ia.concurrency)
                            * u128::from(alloc[a] + 1);
                        lhs.cmp(&rhs)
                            .then_with(|| ia.demand.cmp(&ib.demand))
                            .then_with(|| ib.model.spec.model_id.cmp(&ia.model.spec.model_id))
                    })
                    .map(|(idx, _)| idx);
                let Some(idx) = best else { break };
                alloc[idx] += 1;
                used += 1;
            }
        }

        for (idx, info) in infos.into_iter().enumerate() {
            let target = alloc[idx];
            targets.insert(info.key.clone(), target);
            let floor = info.min_instances;
            let surplus = info.have_total.saturating_sub(info.raw_desired.max(floor));
            let over_fair_target = info.have_total.saturating_sub(target.max(floor));
            if over_fair_target > 0 && !info.ready_instances.is_empty() {
                donors.by_model.insert(
                    info.key,
                    ModelDonors {
                        surplus,
                        over_fair_target,
                        idle_long_enough: info.idle_long_enough,
                        instances: info.ready_instances,
                    },
                );
            }
        }
    }

    (targets, donors)
}

/// The lifecycle rules: what one instance's own state calls for.
#[allow(clippy::too_many_lines)]
fn judge(
    world: &World<'_>,
    instance: &InstanceRecord,
    model: Option<&ModelRecord>,
    all_models: &HashMap<ModelKey, &ModelRecord>,
    all_plans: &HashMap<ModelKey, runtime::RuntimePlan>,
) -> Option<Action> {
    let now = world.now;
    let config = world.config;
    let id = || instance.id.clone();
    let end = |reason: &str, failed: bool| {
        Some(Action::End {
            instance_id: instance.id.clone(),
            reason: reason.to_string(),
            failed,
            hold: false,
        })
    };
    let since = |at: Option<u64>| now.saturating_sub(at.unwrap_or(now).max(world.started_at));
    let default_settings = FleetSettings::default();
    let settings = world
        .settings
        .get(&instance.owner)
        .unwrap_or(&default_settings);
    let over_budget = settings.daily_budget_usd.is_some_and(|budget| {
        world
            .spent_today
            .get(&instance.owner)
            .copied()
            .unwrap_or(0.0)
            >= budget
    });

    match instance.state {
        InstanceState::Terminated => return None,
        InstanceState::Terminating => {
            let gone = instance.cloud_instance_id.is_none()
                || instance
                    .remote
                    .as_ref()
                    .is_some_and(|remote| remote.state == RentalState::Gone)
                || (instance.ended_at.is_some() && instance.missing >= 1);
            if gone {
                return Some(Action::Close { instance_id: id() });
            }
            let due = instance
                .end_tried_at
                .is_none_or(|at| now.saturating_sub(at) >= config.end_retry_secs);
            return due.then(|| Action::RetryEnd { instance_id: id() });
        }
        InstanceState::Requested => {
            // Either the rent call is in flight, or its outcome was unknown
            // and the rental is being looked for by name.
            if now.saturating_sub(instance.created_at.max(world.started_at)) > config.reconcile_secs
            {
                return end("the cloud never confirmed the rental", true);
            }
            return None;
        }
        _ => {}
    }

    // From here the instance is rented and has not been asked to end.
    let draining = instance.state == InstanceState::Draining;
    let standby = instance.state == InstanceState::Standby;
    if let Some(remote) = &instance.remote
        && matches!(remote.state, RentalState::Gone | RentalState::Stopped)
    {
        // While a rental is being set up, its detail is the cloud's own
        // account of the step it was on.
        let step = instance
            .detail
            .as_deref()
            .filter(|_| instance.state == InstanceState::Provisioning);
        let reason = match step {
            Some(step) => format!(
                "the cloud stopped the instance ({}; last step: {step})",
                remote.status
            ),
            None => format!("the cloud stopped the instance ({})", remote.status),
        };
        return end(&reason, !draining && !standby);
    }
    if instance.missing >= config.missing_listings {
        return end(
            "the instance disappeared from the cloud",
            !draining && !standby,
        );
    }
    if instance.phase.as_deref() == Some("failed") {
        let found = diagnose(
            model.map(|model| &model.spec),
            instance
                .detail
                .as_deref()
                .unwrap_or("the boot script failed"),
            instance.log_tail.as_deref().unwrap_or_default(),
        );
        return Some(Action::End {
            instance_id: id(),
            reason: found.reason,
            failed: !draining && !standby,
            hold: found.hold && !draining && !standby,
        });
    }

    if standby {
        if !settings.enabled {
            return end("renting is turned off for this account", false);
        }
        if over_budget {
            return end("today's spending budget is used up", false);
        }
        if !settings.reuse_instances
            || settings.warm_spare_max_instances == 0
            || settings.warm_spare_ttl_secs == 0
        {
            return end("warm standby is disabled", false);
        }
        let has_enabled_model = world
            .models
            .iter()
            .any(|m| m.owner == instance.owner && m.spec.enabled);
        if !has_enabled_model {
            return end("no virtual models are enabled", false);
        }
        if let Some(entered) = instance.standby_since
            && now.saturating_sub(entered) >= settings.warm_spare_ttl_secs
        {
            return end("warm standby TTL expired", false);
        }
        if reuse::remaining_rental_secs(instance, now)
            .is_some_and(|rem| rem < reuse::MIN_REMAINING_RENTAL_SECS)
        {
            return end("rental expires too soon to reuse", false);
        }
        if since(
            instance
                .last_report_at
                .or(instance.standby_since)
                .or(instance.contact_at),
        ) > config.report_lost_secs
        {
            return end("the warm spare stopped reporting", false);
        }
        return None;
    }

    let stale = model.is_some_and(|model| fingerprint(&model.spec) != instance.fingerprint);
    // A model that is gone or switched off has nothing to serve.
    let gone = match model {
        None => Some("the virtual model was deleted"),
        Some(model) if !model.spec.enabled => Some("the virtual model was disabled"),
        Some(_) => None,
    };
    // One still starting for a configuration the model no longer has would
    // come up wrong.
    let unwanted = gone.or_else(|| stale.then_some(CONFIGURATION_CHANGED));

    match instance.state {
        InstanceState::Provisioning => {
            if let Some(reason) = unwanted {
                return end(reason, false);
            }
            if since(instance.assignment_started_at()) > config.first_contact_secs {
                return end(NO_FIRST_CONTACT, true);
            }
        }
        InstanceState::Booting => {
            if let Some(reason) = unwanted {
                // If only the model's config changed and the container is already
                // up and supports reload, reload in place instead of throwing
                // away the GPU rental.
                if gone.is_none()
                    && stale
                    && settings.enabled
                    && !over_budget
                    && settings.reuse_instances
                    && let Some(target) = model
                    && let Some(target_plan) = all_plans.get(&target.key())
                    && let Ok(ReuseMode::InPlace) = reuse::check_reuse(
                        instance,
                        &target.spec,
                        target_plan,
                        settings,
                        world.driver_floors.get(&target.key()).copied(),
                        false,
                        now,
                    )
                {
                    return Some(Action::Repurpose {
                        instance_id: id(),
                        key: target.key(),
                        mode: ReuseMode::InPlace,
                        reason: CONFIGURATION_CHANGED.to_string(),
                    });
                }
                return end(reason, false);
            }
            if instance.worker.is_some() {
                return Some(Action::Ready { instance_id: id() });
            }
            let limit = model.map_or(0, |model| model.spec.scaling.boot_timeout_secs);
            if since(instance.assignment_started_at().or(instance.contact_at)) > limit {
                return end(BOOT_TIMEOUT, true);
            }
            if since(
                instance
                    .last_report_at
                    .or(instance.assigned_at)
                    .or(instance.contact_at),
            ) > config.report_lost_secs
            {
                return end(LOST_BOOT_REPORTS, true);
            }
        }
        InstanceState::Ready => {
            if instance.worker.is_none() {
                if since(instance.worker_lost_at) > config.worker_lost_secs {
                    return end("the instance's worker disconnected", true);
                }
                return None;
            }
            // One that serves a configuration the model no longer has is
            // not judged here: the scaling rules keep it serving until one
            // with the current configuration does.
            if let Some(reason) = gone {
                return Some(Action::Drain {
                    instance_id: id(),
                    reason: reason.to_string(),
                });
            }
        }
        InstanceState::Draining => {
            let idle = instance
                .worker
                .as_ref()
                .is_none_or(|worker| worker.in_flight == 0);
            if idle || since(instance.draining_at) > config.drain_secs {
                let reason = instance
                    .end_reason
                    .clone()
                    .unwrap_or_else(|| "no longer needed".to_string());
                let can_standby = settings.enabled
                    && !over_budget
                    && settings.reuse_instances
                    && settings.warm_spare_max_instances > 0
                    && settings.warm_spare_ttl_secs > 0
                    && instance.supports_reload
                    && instance.contact_at.is_some()
                    && reuse::remaining_rental_secs(instance, now)
                        .is_none_or(|rem| rem >= reuse::MIN_REMAINING_RENTAL_SECS);
                match &instance.drain_target {
                    None | Some(DrainTarget::Terminate) => return end(&reason, false),
                    Some(DrainTarget::Standby) => {
                        if can_standby {
                            return Some(Action::Standby {
                                instance_id: id(),
                                reason,
                            });
                        }
                        return end(&reason, false);
                    }
                    Some(DrainTarget::Reassign {
                        model_id,
                        allow_reimage,
                    }) => {
                        let target_key = (instance.owner.clone(), model_id.clone());
                        if settings.enabled
                            && !over_budget
                            && let Some(target) = all_models.get(&target_key).copied()
                            && target.spec.enabled
                            && let Some(target_plan) = all_plans.get(&target_key)
                            && let Ok(mode) = reuse::check_reuse(
                                instance,
                                &target.spec,
                                target_plan,
                                settings,
                                world.driver_floors.get(&target_key).copied(),
                                *allow_reimage,
                                now,
                            )
                        {
                            return Some(Action::Repurpose {
                                instance_id: id(),
                                key: target_key,
                                mode,
                                reason,
                            });
                        }
                        if can_standby {
                            return Some(Action::Standby {
                                instance_id: id(),
                                reason: "reassignment target unavailable; parked in warm standby"
                                    .to_string(),
                            });
                        }
                        return end(&reason, false);
                    }
                }
            }
        }
        _ => {}
    }
    None
}

/// Why an instance of a configuration the model no longer has is ended.
const CONFIGURATION_CHANGED: &str = "the virtual model's configuration changed";

/// Why the account's limits leave no room for one more instance that may
/// cost `floor` dollars an hour, given what the account `usage` already
/// runs: how many instances, and their dollars an hour together.
fn no_room(
    settings: &FleetSettings,
    per_instance: f64,
    usage: (u32, f64),
    floor: f64,
) -> Option<String> {
    if usage.0 >= settings.max_instances {
        Some("the scope's instance limit is reached".to_string())
    } else if per_instance.min(settings.max_hourly_usd - usage.1) < floor.max(0.01) {
        Some("the scope's hourly spending limit is reached".to_string())
    } else {
        None
    }
}

/// The two instances rented for one place, when both are still on their way:
/// the one that was slow to start, and the one rented beside it.
fn pair<'a>(capacity: &[&'a InstanceRecord]) -> Option<(&'a InstanceRecord, &'a InstanceRecord)> {
    capacity.iter().find_map(|second| {
        let first = capacity
            .iter()
            .find(|first| second.hedge_for.as_deref() == Some(first.id.as_str()))?;
        Some((*first, *second))
    })
}

struct ScaleContext<'a, 'b> {
    settled: &'b HashSet<&'a str>,
    claimed: &'b mut HashSet<String>,
    plans: &'b HashMap<ModelKey, runtime::RuntimePlan>,
    incoming_reassignments: &'b mut HashMap<ModelKey, u32>,
    available_standby: &'b mut Vec<&'a InstanceRecord>,
    available_draining: &'b mut Vec<&'a InstanceRecord>,
    standby_pool_count: &'b mut HashMap<&'a Scope, u32>,
    enabled_models_count: usize,
    fair_target: Option<u32>,
    donor_pool: &'b mut DonorPool<'a>,
    pause: bool,
    scope_usage: &'b mut HashMap<&'a Scope, (u32, f64)>,
    other_minimums: u64,
}

/// Picks the best reusable donor instance from another model in the same
/// account, respecting anti-thrash hold times and fair-share donor budgets.
fn take_donor<'a>(
    world: &World<'a>,
    target_model: &ModelRecord,
    target_plan: &runtime::RuntimePlan,
    settings: &FleetSettings,
    constrained: bool,
    claimed: &mut HashSet<String>,
    donor_pool: &mut DonorPool<'a>,
) -> Option<(&'a InstanceRecord, ReuseMode)> {
    let now = world.now;
    let target_key = target_model.key();
    let driver_floor = world.driver_floors.get(&target_key).copied();
    let mut eligible: Vec<&'a InstanceRecord> = Vec::new();
    for (donor_key, group) in &donor_pool.by_model {
        if *donor_key == target_key || donor_key.0 != target_model.owner {
            continue;
        }
        let allow_surplus = group.surplus > 0 && (constrained || group.idle_long_enough);
        let allow_rebalance = constrained && group.over_fair_target > 0;
        if !allow_surplus && !allow_rebalance {
            continue;
        }
        for inst in &group.instances {
            if claimed.contains(&inst.id) {
                continue;
            }
            let in_flight = inst.worker.as_ref().map_or(0, |w| w.in_flight);
            let ready_age = inst
                .ready_at
                .max(inst.assigned_at)
                .map_or(u64::MAX, |at| now.saturating_sub(at));
            let ok = if allow_surplus {
                // Surplus donors with 0 in-flight requests can be reallocated
                // once past the brief post-boot grace period.
                in_flight == 0 && ready_age >= SURPLUS_REALLOC_GRACE_SECS
            } else {
                // Active fair-share preemption requires the donor to have served
                // for REBALANCE_HOLD_SECS to prevent ping-ponging.
                ready_age >= REBALANCE_HOLD_SECS
            };
            if ok {
                eligible.push(*inst);
            }
        }
    }
    if eligible.is_empty() {
        return None;
    }
    let ranked = reuse::rank_reusable(
        eligible,
        &target_model.spec,
        target_plan,
        settings,
        driver_floor,
        true,
        now,
    );
    // Among equally-ranked mode/cache candidates, prefer idle (in_flight == 0) donors.
    let (picked, mode) = ranked.into_iter().min_by_key(|(inst, mode)| {
        let cache_hit = reuse::has_warm_cache(inst, &target_model.spec, *mode);
        let in_flight = inst.worker.as_ref().map_or(0, |w| w.in_flight);
        (*mode, !cache_hit, in_flight > 0, in_flight)
    })?;
    let donor_key = picked.model_key();
    if let Some(group) = donor_pool.by_model.get_mut(&donor_key) {
        group.surplus = group.surplus.saturating_sub(1);
        group.over_fair_target = group.over_fair_target.saturating_sub(1);
    }
    claimed.insert(picked.id.clone());
    Some((picked, mode))
}

/// A stall has the same meaning for deterministic hedging and agent advice.
fn stalled_start<'a>(
    world: &World<'_>,
    model: &ModelRecord,
    capacity: &[&'a InstanceRecord],
) -> Option<&'a InstanceRecord> {
    let spec = &model.spec;
    let now = world.now;
    let wait = spec.scaling.hedge_after_secs;
    let boot_wait = spec.scaling.boot_hedge_after_secs;
    let rented_for = |instance: &InstanceRecord| {
        instance
            .assignment_started_at()
            .map(|at| now.saturating_sub(at.max(world.started_at)))
    };
    let provisioning_stalled = wait > 0
        && capacity
            .iter()
            .filter(|instance| instance.state != InstanceState::Ready)
            .all(|instance| {
                instance.state == InstanceState::Provisioning
                    && instance.contact_at.is_none()
                    && rented_for(instance).is_some_and(|secs| secs >= wait)
            });
    let booting_stalled = boot_wait > 0
        && capacity
            .iter()
            .filter(|instance| instance.state != InstanceState::Ready)
            .all(|instance| {
                matches!(
                    instance.state,
                    InstanceState::Provisioning | InstanceState::Booting
                ) && rented_for(instance).is_some_and(|secs| secs >= boot_wait)
            });
    let slowest = capacity
        .iter()
        .filter(|instance| {
            if booting_stalled {
                matches!(
                    instance.state,
                    InstanceState::Provisioning | InstanceState::Booting
                )
            } else {
                instance.state == InstanceState::Provisioning
            }
        })
        .min_by_key(|instance| instance.assignment_started_at());
    slowest
        .copied()
        .filter(|_| provisioning_stalled || booting_stalled)
}

/// Match the last-replica wind-down policy in the agent briefing. Spare
/// replicas use their own (shorter) timers. A zero timeout still has the
/// one-hour dormant safeguard.
fn idle_deadline_secs(timeout: u64) -> u64 {
    if timeout == 0 {
        3600
    } else {
        timeout.saturating_mul(2).clamp(900, 1800)
    }
}

/// The scaling rules: how many instances one model should have.
#[allow(clippy::too_many_lines)]
fn scale<'a>(
    world: &World<'a>,
    model: &'a ModelRecord,
    ctx: ScaleContext<'a, '_>,
    out: &mut Plan,
) -> Outlook {
    let ScaleContext {
        settled,
        claimed,
        plans,
        incoming_reassignments,
        available_standby,
        available_draining,
        standby_pool_count,
        enabled_models_count,
        fair_target,
        donor_pool,
        pause,
        scope_usage,
        other_minimums,
    } = ctx;
    let now = world.now;
    let key = model.key();
    let spec = &model.spec;
    let default_note = ModelNote::default();
    let note = world.notes.get(&key).unwrap_or(&default_note);
    let default_settings = FleetSettings::default();
    let settings = world
        .settings
        .get(&model.owner)
        .unwrap_or(&default_settings);
    let target_plan = plans.get(&key);
    let driver_floor = world.driver_floors.get(&key).copied();

    let mine = world
        .instances
        .iter()
        .filter(|instance| instance.owner == model.owner && instance.model_id == spec.model_id)
        .collect::<Vec<_>>();
    let mut capacity = mine
        .iter()
        .filter(|instance| {
            instance.state.is_capacity()
                && !settled.contains(instance.id.as_str())
                && !claimed.contains(&instance.id)
        })
        .copied()
        .collect::<Vec<_>>();
    let ready = capacity
        .iter()
        .filter(|instance| instance.state == InstanceState::Ready && instance.worker.is_some())
        .count();
    let in_flight = mine
        .iter()
        .filter_map(|instance| instance.worker.as_ref())
        .map(|worker| worker.in_flight)
        .sum::<u32>();
    // Exclude draining instances and the agent's own inference from scaling
    // advice. Preserve actual load for dispatch, bootstrap and status.
    let agentic = settings.orchestrator_mode == OrchestratorMode::Agentic;
    let load = capacity
        .iter()
        .filter_map(|instance| instance.worker.as_ref())
        .map(|worker| worker.scaling_load(agentic))
        .sum::<u32>();
    let queued = world.queued.get(&key).copied().unwrap_or(0);
    let waiting = if agentic {
        queued.saturating_sub(note.agent_queued)
    } else {
        queued
    };
    let demand = waiting.saturating_add(load);
    // Switched off, by the model's own switch or the account's: nothing new
    // is rented, requests are refused, and what runs is wound down at once.
    let off = if !spec.enabled {
        Some("this virtual model is disabled")
    } else if !settings.enabled {
        Some("renting is turned off for this account")
    } else {
        None
    };
    let effective_min = effective_min_instances(world, model);
    let incoming = incoming_reassignments.get(&key).copied().unwrap_or(0);
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let (desired, scale_up) = if off.is_some() {
        (0, None)
    } else {
        scale_target(
            world,
            model,
            demand,
            effective_min,
            count(capacity.len()) + incoming,
        )
    };
    // When oversubscribed across multiple models with reuse enabled, cap new
    // acquisitions to this model's fair-share allocation target.
    let alloc_target = fair_target.map_or(desired, |t| t.min(desired));
    let mut added_starting = 0_u32;

    // Two instances rented for the one place, the second because the first
    // was slow to start: when either serves, the other is not waited for.
    if off.is_none() {
        let serves = |id: &str| {
            capacity.iter().any(|instance| {
                instance.id == id
                    && instance.state == InstanceState::Ready
                    && instance.worker.is_some()
            })
        };
        let beaten = capacity
            .iter()
            .filter(|instance| instance.state != InstanceState::Ready)
            .filter(|instance| {
                instance.hedge_for.as_deref().is_some_and(serves)
                    || capacity.iter().any(|other| {
                        other.hedge_for.as_deref() == Some(instance.id.as_str())
                            && serves(&other.id)
                    })
            })
            .map(|instance| instance.id.clone())
            .collect::<Vec<_>>();
        for id in beaten {
            if settings.orchestrator_mode == OrchestratorMode::Deterministic
                && capacity.len() <= desired as usize
            {
                break;
            }
            capacity.retain(|instance| instance.id != id);
            out.actions.push(Action::End {
                instance_id: id,
                reason: "another machine was ready first".to_string(),
                failed: false,
                hold: false,
            });
        }
    }
    let usable = world.clouds.get(&model.owner).is_some_and(|clouds| {
        clouds.iter().any(|cloud| {
            spec.constraints.clouds.is_empty() || spec.constraints.clouds.contains(cloud)
        })
    });
    let usage = scope_usage.entry(&model.owner).or_default();
    let per_instance = spec
        .constraints
        .max_hourly_usd
        .unwrap_or(settings.max_instance_hourly_usd);
    // An instance that serves a configuration the model no longer has
    // serves on until one with the current configuration does. Ending it at
    // the change would leave the model with nothing for a whole start, and
    // with nothing at all when the change is one no machine can start with.
    let print = fingerprint(spec);
    let old = |instance: &InstanceRecord| {
        instance.state == InstanceState::Ready && instance.fingerprint != print
    };
    let busy = |instance: &InstanceRecord| {
        instance
            .worker
            .as_ref()
            .map_or(0, |worker| worker.in_flight)
    };
    // Those of an old configuration, the least busy first.
    let mut outgoing = capacity
        .iter()
        .filter(|instance| old(instance))
        .copied()
        .collect::<Vec<_>>();
    outgoing.sort_by_key(|instance| (busy(instance), instance.created_at));
    let current_ready = count(
        capacity
            .iter()
            .filter(|instance| {
                !old(instance)
                    && instance.state == InstanceState::Ready
                    && instance.worker.is_some()
            })
            .count(),
    );
    // As each of the new serves, one of the old is let go.
    if off.is_none() && current_ready > 0 {
        if settings.orchestrator_mode == OrchestratorMode::Deterministic {
            let keep = desired.saturating_sub(current_ready) as usize;
            let spare = outgoing.len().saturating_sub(keep);
            for instance in outgoing.drain(..spare) {
                capacity.retain(|other| other.id != instance.id);
                usage.0 = usage.0.saturating_sub(1);
                usage.1 -= instance.hourly_usd;
                out.actions.push(Action::Drain {
                    instance_id: instance.id.clone(),
                    reason: CONFIGURATION_CHANGED.to_string(),
                });
            }
        } else {
            // In agentic mode, only auto-drain an outdated instance whose explicit
            // replacement is now ready and serving.
            let replaced_ids = capacity
                .iter()
                .filter(|instance| {
                    !old(instance)
                        && instance.state == InstanceState::Ready
                        && instance.worker.is_some()
                })
                .filter_map(|instance| instance.replaces.as_deref())
                .collect::<Vec<_>>();
            let to_drain = outgoing
                .iter()
                .filter(|instance| replaced_ids.contains(&instance.id.as_str()))
                .copied()
                .collect::<Vec<_>>();
            outgoing.retain(|instance| !replaced_ids.contains(&instance.id.as_str()));
            for instance in to_drain {
                capacity.retain(|other| other.id != instance.id);
                usage.0 = usage.0.saturating_sub(1);
                usage.1 -= instance.hourly_usd;
                out.actions.push(Action::Drain {
                    instance_id: instance.id.clone(),
                    reason: CONFIGURATION_CHANGED.to_string(),
                });
            }
        }
    }

    let mut have = count(capacity.len()) + incoming;
    let leaving = count(outgoing.len());
    // Instances of the current configuration, serving or on their way (including
    // incoming reassignments).
    let mut current = have - leaving;
    // A pair still racing is one place, not a surplus of one.
    let racing = u32::from(ready == 0 && pair(&capacity).is_some());
    // Of the old, as many are still wanted as the new cannot yet stand in
    // for; of the new, as many as are asked for.
    let standing_in = leaving.min(desired.saturating_sub(current_ready));
    let wanted = current.min(desired) + standing_in;

    let over_budget = settings.daily_budget_usd.is_some_and(|budget| {
        world.spent_today.get(&model.owner).copied().unwrap_or(0.0) >= budget
    });
    // A hard reason holds until the owner changes something; a limit holds
    // until an instance ends; a backoff holds until its time.
    let hard = if let Some(reason) = world.halt {
        Some(reason.to_string())
    } else if let Some(reason) = &note.hold {
        Some(reason.clone())
    } else if !usable {
        Some(
            if world
                .clouds
                .get(&model.owner)
                .is_some_and(|c| !c.is_empty())
            {
                "none of the clouds this model allows has a usable key".to_string()
            } else {
                "no GPU cloud key is configured".to_string()
            },
        )
    } else if over_budget {
        Some("today's spending budget is used up".to_string())
    } else {
        None
    };

    let mut block = off.map(str::to_string);
    let mut waiting_for_slot = false;
    let mut surplus_since = None;
    let mut ready_surplus_since = Vec::new();
    let mut scale_down = None;
    let mut agent = AgentAdvice::default();
    if agentic {
        // Only connected replicas of the current configuration can cover
        // demand. A boot or an incoming reassignment cannot yet take over.
        // The agent considers the last replica separately on model-wide idle.
        let keep_ready = desired.max(1);
        if off.is_none() && waiting == 0 && current_ready > keep_ready {
            let (since, advice) = observe_ready_surplus(
                &note.ready_surplus_since,
                current_ready,
                keep_ready,
                now,
                spec.scaling.idle_timeout_secs,
                &mut agent.matured,
            );
            ready_surplus_since = since;
            scale_down = Some(advice);
        }
        if off.is_none()
            && effective_min == 0
            && ready == 1
            && have == 1
            && waiting == 0
            && mine
                .iter()
                .filter_map(|i| i.worker.as_ref())
                .all(|w| w.scaling_load(agentic) == 0)
            && let Some(last) = capacity.first()
        {
            let since = last
                .ready_at
                .unwrap_or(last.created_at)
                .max(note.last_request_at.unwrap_or(0));
            if now.saturating_sub(since) >= idle_deadline_secs(spec.scaling.idle_timeout_secs) {
                agent.signals.push(FleetWakeKind::ModelIdle);
            }
        }
        if off.is_none() && hard.is_none() && !pause && now >= note.retry_at {
            if have < effective_min {
                agent.shortfall = effective_min - have;
            } else if scale_up.is_some_and(|up| up.eligible) {
                agent.signals.push(FleetWakeKind::SustainedDemand);
            } else if waiting > 0 && have < desired && note.failures > 0 {
                agent.signals.push(FleetWakeKind::RetryReady);
            }
            if ready == 0
                && incoming == 0
                && racing == 0
                && (waiting > 0 || world.leased_minimums.contains_key(&key))
                && no_room(settings, per_instance, *usage, 0.0).is_none()
                && stalled_start(world, model, &capacity).is_some()
            {
                agent.signals.push(FleetWakeKind::StalledStart);
            }
        }
        // In agentic mode, the external `pi-durable` orchestrator decides when
        // to spin up, hedge, or spin down instances. The relay still enforces
        // hard kill switches (`off`) and optionally bootstraps the agent's own
        // virtual model if it is cold so the agent can wake up without deadlock.
        if off.is_some() {
            for instance in &capacity {
                out.actions.push(if instance.state == InstanceState::Ready {
                    Action::Drain {
                        instance_id: instance.id.clone(),
                        reason: "switched off".to_string(),
                    }
                } else {
                    Action::End {
                        instance_id: instance.id.clone(),
                        reason: "no longer needed".to_string(),
                        failed: false,
                        hold: false,
                    }
                });
            }
        } else if let Some(reason) = &hard {
            if have == 0 {
                block = Some(reason.clone());
            }
        } else {
            let bootstrap_self = settings.agentic.as_ref().is_some_and(|cfg| {
                cfg.auto_bootstrap_agent_model
                    && cfg.model_id.as_deref() == Some(spec.model_id.as_str())
            });
            if bootstrap_self && have == 0 && queued > 0 && !pause && now >= note.retry_at {
                // Prefer claiming a compatible warm spare before cold-launching
                // the agent's own model.
                let claimed_spare = settings
                    .reuse_instances
                    .then_some(target_plan)
                    .flatten()
                    .and_then(|plan| {
                        let pool = available_standby
                            .iter()
                            .copied()
                            .filter(|i| i.owner == model.owner && !claimed.contains(&i.id));
                        reuse::rank_reusable(pool, spec, plan, settings, driver_floor, true, now)
                            .into_iter()
                            .next()
                    });
                if let Some((spare, mode)) = claimed_spare {
                    claimed.insert(spare.id.clone());
                    available_standby.retain(|i| i.id != spare.id);
                    let count_ref = standby_pool_count.entry(&model.owner).or_default();
                    *count_ref = count_ref.saturating_sub(1);
                    added_starting += 1;
                    out.actions.push(Action::Repurpose {
                        instance_id: spare.id.clone(),
                        key: key.clone(),
                        mode,
                        reason: format!("claimed warm standby instance ({})", mode.as_str()),
                    });
                } else if no_room(settings, per_instance, *usage, 0.0).is_none() {
                    let price_cap = per_instance.min(settings.max_hourly_usd - usage.1);
                    usage.0 += 1;
                    out.actions.push(Action::Launch {
                        key: key.clone(),
                        price_cap,
                        hedge_for: None,
                        replaces: None,
                    });
                }
            }
        }
    } else if current < desired {
        // First try to satisfy the shortfall (up to this model's fair-share
        // target) by reusing existing rented GPUs:
        // 1. Warm Standby spares
        // 2. Already-draining instances (retargeting their drain)
        // 3. Active surplus or fair-share donors from other models
        let mut reused_any = false;
        if hard.is_none()
            && !pause
            && now >= note.retry_at
            && settings.reuse_instances
            && let Some(plan) = target_plan
        {
            while current < alloc_target {
                // 1. Claim compatible warm Standby spare (costs zero new slots).
                let spare_pick = {
                    let pool = available_standby
                        .iter()
                        .copied()
                        .filter(|i| i.owner == model.owner && !claimed.contains(&i.id));
                    reuse::rank_reusable(pool, spec, plan, settings, driver_floor, true, now)
                        .into_iter()
                        .next()
                };
                if let Some((spare, mode)) = spare_pick {
                    claimed.insert(spare.id.clone());
                    available_standby.retain(|i| i.id != spare.id);
                    let count_ref = standby_pool_count.entry(&model.owner).or_default();
                    *count_ref = count_ref.saturating_sub(1);
                    added_starting += 1;
                    have += 1;
                    current += 1;
                    out.actions.push(Action::Repurpose {
                        instance_id: spare.id.clone(),
                        key: key.clone(),
                        mode,
                        reason: format!("claimed warm standby instance ({})", mode.as_str()),
                    });
                    reused_any = true;
                    continue;
                }
                // 2. Retarget an already-draining instance not promised elsewhere.
                let draining_pick = {
                    let pool = available_draining
                        .iter()
                        .copied()
                        .filter(|i| i.owner == model.owner && !claimed.contains(&i.id));
                    reuse::rank_reusable(pool, spec, plan, settings, driver_floor, true, now)
                        .into_iter()
                        .next()
                };
                if let Some((drainer, mode)) = draining_pick {
                    claimed.insert(drainer.id.clone());
                    available_draining.retain(|i| i.id != drainer.id);
                    if matches!(drainer.drain_target, Some(DrainTarget::Standby)) {
                        let count_ref = standby_pool_count.entry(&model.owner).or_default();
                        *count_ref = count_ref.saturating_sub(1);
                    }
                    *incoming_reassignments.entry(key.clone()).or_default() += 1;
                    added_starting += 1;
                    have += 1;
                    current += 1;
                    out.actions.push(Action::DrainForReuse {
                        instance_id: drainer.id.clone(),
                        target: DrainTarget::Reassign {
                            model_id: spec.model_id.clone(),
                            allow_reimage: true,
                        },
                        reason: format!(
                            "reassigned draining instance to {} ({})",
                            spec.model_id,
                            mode.as_str()
                        ),
                    });
                    reused_any = true;
                    continue;
                }
                // 3. Reallocate a surplus or fair-share donor from another model.
                let constrained = no_room(settings, per_instance, *usage, 0.0).is_some();
                if let Some((donor, mode)) = take_donor(
                    world,
                    model,
                    plan,
                    settings,
                    constrained,
                    claimed,
                    donor_pool,
                ) {
                    *incoming_reassignments.entry(key.clone()).or_default() += 1;
                    added_starting += 1;
                    have += 1;
                    current += 1;
                    out.actions.push(Action::DrainForReuse {
                        instance_id: donor.id.clone(),
                        target: DrainTarget::Reassign {
                            model_id: spec.model_id.clone(),
                            allow_reimage: true,
                        },
                        reason: format!(
                            "reallocated from {} to {} ({})",
                            donor.model_id,
                            spec.model_id,
                            mode.as_str()
                        ),
                    });
                    reused_any = true;
                    continue;
                }
                break;
            }
        }

        if !reused_any && current < desired {
            // The account's limits leave no room for a machine beside the one
            // it would take over from, and would with that one gone: prefer
            // reloading that outdated instance in place if compatible, else let
            // it go first and rent a new one.
            let mut reloaded_outdated = false;
            if hard.is_none()
                && !pause
                && now >= note.retry_at
                && let Some(first) = outgoing.first().copied()
                && no_room(settings, per_instance, *usage, first.hourly_usd).is_some()
                && no_room(
                    settings,
                    per_instance,
                    (usage.0.saturating_sub(1), usage.1 - first.hourly_usd),
                    0.0,
                )
                .is_none()
            {
                if settings.reuse_instances
                    && let Some(plan) = target_plan
                    && reuse::check_reuse(first, spec, plan, settings, driver_floor, true, now)
                        .is_ok()
                {
                    outgoing.remove(0);
                    capacity.retain(|other| other.id != first.id);
                    claimed.insert(first.id.clone());
                    *incoming_reassignments.entry(key.clone()).or_default() += 1;
                    added_starting += 1;
                    out.actions.push(Action::DrainForReuse {
                        instance_id: first.id.clone(),
                        target: DrainTarget::Reassign {
                            model_id: spec.model_id.clone(),
                            allow_reimage: true,
                        },
                        reason: CONFIGURATION_CHANGED.to_string(),
                    });
                    reloaded_outdated = true;
                } else {
                    outgoing.remove(0);
                    capacity.retain(|other| other.id != first.id);
                    usage.0 = usage.0.saturating_sub(1);
                    usage.1 -= first.hourly_usd;
                    have -= 1;
                    out.actions.push(Action::Drain {
                        instance_id: first.id.clone(),
                        reason: CONFIGURATION_CHANGED.to_string(),
                    });
                }
            }
            if !reloaded_outdated {
                // If blocked by instance/hourly limits solely because an
                // incompatible warm Standby spare is occupying a slot, evict
                // that spare to make room for a fresh launch.
                if hard.is_none()
                    && !pause
                    && now >= note.retry_at
                    && current < alloc_target
                    && no_room(settings, per_instance, *usage, 0.0).is_some()
                {
                    let mut evictable: Vec<&InstanceRecord> = available_standby
                        .iter()
                        .copied()
                        .filter(|i| i.owner == model.owner && !claimed.contains(&i.id))
                        .collect();
                    evictable.sort_by(|a, b| {
                        a.standby_since
                            .unwrap_or(0)
                            .cmp(&b.standby_since.unwrap_or(0))
                            .then_with(|| b.hourly_usd.total_cmp(&a.hourly_usd))
                    });
                    for spare in evictable {
                        if no_room(settings, per_instance, *usage, 0.0).is_none() {
                            break;
                        }
                        claimed.insert(spare.id.clone());
                        available_standby.retain(|i| i.id != spare.id);
                        let count_ref = standby_pool_count.entry(&model.owner).or_default();
                        *count_ref = count_ref.saturating_sub(1);
                        usage.0 = usage.0.saturating_sub(1);
                        usage.1 = (usage.1 - spare.hourly_usd).max(0.0);
                        out.actions.push(Action::End {
                            instance_id: spare.id.clone(),
                            reason: format!(
                                "evicted incompatible warm spare to free capacity for {}",
                                spec.model_id
                            ),
                            failed: false,
                            hold: false,
                        });
                    }
                    // If still blocked by limits and another model has an
                    // incompatible surplus/over-fair-share GPU, drain one to
                    // free a slot for this model on the next tick.
                    if settings.reuse_instances
                        && no_room(settings, per_instance, *usage, 0.0).is_some()
                    {
                        let mut candidate: Option<(&InstanceRecord, bool, u32)> = None;
                        for (donor_key, group) in &donor_pool.by_model {
                            if *donor_key == key
                                || donor_key.0 != model.owner
                                || group.over_fair_target == 0
                            {
                                continue;
                            }
                            let is_surplus = group.surplus > 0;
                            for inst in &group.instances {
                                if claimed.contains(&inst.id) || !inst.supports_reload {
                                    continue;
                                }
                                let in_flight = inst.worker.as_ref().map_or(0, |w| w.in_flight);
                                let ready_age = inst
                                    .ready_at
                                    .max(inst.assigned_at)
                                    .map_or(u64::MAX, |at| now.saturating_sub(at));
                                let eligible = if is_surplus {
                                    in_flight == 0 && ready_age >= SURPLUS_REALLOC_GRACE_SECS
                                } else {
                                    ready_age >= REBALANCE_HOLD_SECS
                                };
                                if !eligible {
                                    continue;
                                }
                                let better =
                                    candidate.is_none_or(|(_, prev_surplus, prev_busy)| {
                                        (!is_surplus, in_flight) < (!prev_surplus, prev_busy)
                                    });
                                if better {
                                    candidate = Some((*inst, is_surplus, in_flight));
                                }
                            }
                        }
                        if let Some((donor, _, _)) = candidate {
                            let donor_key = donor.model_key();
                            if let Some(group) = donor_pool.by_model.get_mut(&donor_key) {
                                group.surplus = group.surplus.saturating_sub(1);
                                group.over_fair_target = group.over_fair_target.saturating_sub(1);
                            }
                            claimed.insert(donor.id.clone());
                            out.actions.push(Action::Drain {
                                instance_id: donor.id.clone(),
                                reason: format!(
                                    "draining incompatible instance to free capacity for {}",
                                    spec.model_id
                                ),
                            });
                        }
                    }
                }
                let fair_capped = current >= alloc_target
                    && hard.is_none()
                    && no_room(settings, per_instance, *usage, 0.0).is_none();
                let barred = hard
                    .clone()
                    .or_else(|| no_room(settings, per_instance, *usage, 0.0))
                    .or_else(|| {
                        fair_capped.then(|| "the scope's instance limit is reached".to_string())
                    });
                if let Some(reason) = barred {
                    if have == 0 {
                        // An on-demand rental elsewhere in the account can end during the
                        // request's existing queue deadline. Only refuse immediately if
                        // the configured floors, a hard error or a limit rule out a slot.
                        let can_wait = hard.is_none()
                            && (usage.0 >= settings.max_instances || fair_capped)
                            && settings.max_instances > 0
                            && per_instance.min(settings.max_hourly_usd) >= 0.01
                            && note.blocked_until.is_none_or(|until| now >= until)
                            && other_minimums < u64::from(settings.max_instances);
                        if can_wait {
                            waiting_for_slot = queued > 0;
                        } else {
                            block = Some(reason);
                        }
                    }
                } else if pause {
                    // An instance of this model failed this very tick.
                } else if now >= note.retry_at {
                    let price_cap = per_instance.min(settings.max_hourly_usd - usage.1);
                    usage.0 += 1;
                    out.actions.push(Action::Launch {
                        key: key.clone(),
                        price_cap,
                        hedge_for: None,
                        // Each of the new still on its way is there for one of
                        // the old; this one is for the next of them, if any is left.
                        replaces: outgoing
                            .get((current - current_ready.min(current)) as usize)
                            .map(|instance| instance.id.clone()),
                    });
                } else if have == 0 && note.blocked_until.is_some_and(|until| now < until) {
                    block = Some(
                        note.last_error
                            .clone()
                            .unwrap_or_else(|| "no machine could be rented".to_string()),
                    );
                }
            }
        }
    } else if have == desired {
        // A request or warm lease waits, nothing serves, and the starting
        // instance has stalled past the provisioning hedge window (no contact)
        // or the opt-in post-contact `boot_hedge_after_secs` window (e.g. a
        // slow weight download). A second is rented on another host, and
        // whichever serves first is kept.
        let demand_waiting =
            queued > 0 || world.leased_minimums.get(&key).copied().unwrap_or(0) > 0;
        if off.is_none()
            && ready == 0
            && incoming == 0
            && demand_waiting
            && racing == 0
            && hard.is_none()
            && no_room(settings, per_instance, *usage, 0.0).is_none()
            && !pause
            && now >= note.retry_at
            && let Some(slow) = stalled_start(world, model, &capacity)
        {
            let price_cap = per_instance.min(settings.max_hourly_usd - usage.1);
            usage.0 += 1;
            out.actions.push(Action::Launch {
                key: key.clone(),
                price_cap,
                hedge_for: Some(slow.id.clone()),
                replaces: None,
            });
        }
    } else if have > wanted + racing {
        let since = note.surplus_since.unwrap_or(now);
        if off.is_some() || now.saturating_sub(since) >= spec.scaling.idle_timeout_secs {
            // Those that have not called home go first, then the others not
            // yet serving, newest first; then the least busy; then the most
            // expensive.
            capacity.sort_by(|a, b| {
                let rank = |instance: &InstanceRecord| {
                    (
                        instance.state == InstanceState::Ready,
                        instance.contact_at.is_some(),
                        busy(instance),
                    )
                };
                rank(a)
                    .cmp(&rank(b))
                    .then_with(|| b.hourly_usd.total_cmp(&a.hourly_usd))
                    .then_with(|| b.created_at.cmp(&a.created_at))
            });
            // Of an old configuration, those the new need no standing in
            // for; of the current one, those beyond what is asked for. One
            // on its way to take over from an old one is no surplus.
            let spare_old = (leaving - standing_in) as usize;
            let spare_current = (current - current.min(desired)).saturating_sub(racing) as usize;
            let mut spare = capacity
                .iter()
                .filter(|instance| old(instance))
                .take(spare_old)
                .chain(
                    capacity
                        .iter()
                        .filter(|instance| !old(instance))
                        .take(spare_current),
                )
                .copied()
                .collect::<Vec<_>>();
            // A model with nothing serving keeps the instance it is furthest
            // along with until that one serves. Starting is most of what a
            // cold model costs its caller, and one given up on is started
            // again from nothing at the next request. The time limits on
            // starting still hold, and so does the idle time once it serves.
            if off.is_none() && ready == 0 {
                spare.truncate(capacity.len().saturating_sub(1));
            }
            // One that has only just begun to serve has its idle time from
            // then: whoever waited for it and gave up is likely to ask again,
            // and it should be there when they do.
            let fresh = |instance: &InstanceRecord| {
                off.is_none()
                    && instance.state == InstanceState::Ready
                    && instance.ready_at.is_some_and(|ready_at| {
                        now.saturating_sub(ready_at) < spec.scaling.idle_timeout_secs
                    })
            };
            if spare.iter().any(|instance| fresh(instance)) {
                surplus_since = Some(since);
            }
            let standby_allowed = off.is_none()
                && !over_budget
                && settings.reuse_instances
                && settings.warm_spare_max_instances > 0
                && settings.warm_spare_ttl_secs > 0
                && enabled_models_count >= 2;
            for instance in spare.iter().filter(|instance| !fresh(instance)) {
                if instance.state == InstanceState::Ready {
                    let pool_used = standby_pool_count.entry(&model.owner).or_default();
                    let can_park = standby_allowed
                        && *pool_used < settings.warm_spare_max_instances
                        && instance.supports_reload
                        && instance.contact_at.is_some()
                        && reuse::remaining_rental_secs(instance, now)
                            .is_none_or(|rem| rem >= reuse::MIN_REMAINING_RENTAL_SECS);
                    if can_park {
                        *pool_used += 1;
                        out.actions.push(Action::DrainForReuse {
                            instance_id: instance.id.clone(),
                            target: DrainTarget::Standby,
                            reason: "idle; parking in warm standby".to_string(),
                        });
                    } else {
                        out.actions.push(Action::Drain {
                            instance_id: instance.id.clone(),
                            reason: off.map_or("idle", |_| "switched off").to_string(),
                        });
                    }
                } else {
                    out.actions.push(Action::End {
                        instance_id: instance.id.clone(),
                        reason: "no longer needed".to_string(),
                        failed: false,
                        hold: false,
                    });
                }
            }
        } else {
            surplus_since = Some(since);
        }
    }
    // A held model refuses requests at once, before one has to wait to find
    // out: none could be served.
    if have == 0
        && block.is_none()
        && let Some(reason) = &note.hold
    {
        block = Some(reason.clone());
    }

    let starting = u32::try_from(
        capacity
            .iter()
            .filter(|instance| instance.state != InstanceState::Ready)
            .count(),
    )
    .unwrap_or(u32::MAX)
        + incoming
        + added_starting;
    let state = if !spec.enabled {
        VirtualModelState::Disabled
    } else if off.is_some() {
        VirtualModelState::Blocked
    } else if ready > 0 {
        VirtualModelState::Ready
    } else if have > 0 || starting > 0 {
        VirtualModelState::Starting
    } else if block.is_some() || (!agentic && demand > 0 && now < note.retry_at) {
        VirtualModelState::Blocked
    } else {
        VirtualModelState::Cold
    };
    Outlook {
        status: VirtualModelStatus {
            state,
            instances_ready: u32::try_from(ready).unwrap_or(u32::MAX),
            instances_starting: starting,
            queued_requests: queued,
            waiting_for_slot,
            in_flight_requests: in_flight,
            scale_up,
            scale_down,
            last_error: block.clone().or_else(|| note.last_error.clone()),
            last_request_at: note.last_request_at,
        },
        key,
        agent,
        surplus_since,
        ready_surplus_since,
        block,
    }
}

#[cfg(test)]
mod tests {
    use modelrelay_protocol::fleet_api::RuntimeKind;

    use super::*;
    use crate::state::{RemoteView, WorkerLoad};

    const NOW: u64 = 1_000_000;

    /// The one account these plans are made for.
    fn acct() -> Scope {
        "acct".to_string()
    }

    fn model(id: &str) -> ModelRecord {
        ModelRecord {
            owner: acct(),
            spec: serde_json::from_value(serde_json::json!({
                "model_id": id,
                "runtime": RuntimeKind::Vllm,
                "source": "org/model",
            }))
            .expect("spec"),
            created_at: 0,
            updated_at: 0,
            reported: None,
        }
    }

    fn instance(id: &str, model: &ModelRecord, state: InstanceState) -> InstanceRecord {
        let mut record: InstanceRecord = serde_json::from_value(serde_json::json!({
            "id": id,
            "owner": model.owner,
            "model_id": model.spec.model_id,
            "runtime": model.spec.runtime,
            "fingerprint": fingerprint(&model.spec),
            "name": format!("mr-test-{id}"),
            "token_hash": "h",
            "state": state,
            "created_at": if state == InstanceState::Ready { NOW - 3700 } else { NOW - 100 },
            "cloud": "runpod",
            "cloud_instance_id": format!("pod-{id}"),
            "rented_at": if state == InstanceState::Ready { NOW - 3690 } else { NOW - 90 },
            "hourly_usd": 0.5,
        }))
        .expect("instance");
        if state == InstanceState::Ready {
            record.worker = Some(worker(0));
            record.contact_at = Some(NOW - 3500);
            record.ready_at = Some(NOW - 3000);
        }
        record
    }

    fn worker(in_flight: u32) -> WorkerLoad {
        WorkerLoad {
            worker_id: "worker-1".to_string(),
            in_flight,
            agent_in_flight: 0,
            last_client_at: None,
            draining: false,
            listing: None,
        }
    }

    #[derive(Default)]
    struct Fixture {
        models: Vec<ModelRecord>,
        instances: Vec<InstanceRecord>,
        notes: HashMap<ModelKey, ModelNote>,
        queued: HashMap<ModelKey, u32>,
        settings: HashMap<Scope, FleetSettings>,
        clouds: HashMap<Scope, Vec<CloudKind>>,
        spent: HashMap<Scope, f64>,
        driver_floors: HashMap<ModelKey, u32>,
        leased_minimums: HashMap<ModelKey, u32>,
        halt: Option<&'static str>,
    }

    impl Fixture {
        fn new(models: Vec<ModelRecord>) -> Self {
            Self {
                models,
                clouds: HashMap::from([(acct(), vec![CloudKind::Runpod])]),
                ..Self::default()
            }
        }

        fn queue(mut self, id: &str, count: u32) -> Self {
            self.queued.insert((acct(), id.to_string()), count);
            self
        }

        fn plan(&self) -> Plan {
            let config = PlannerConfig::default();
            plan(&World {
                now: NOW,
                started_at: 0,
                config: &config,
                halt: self.halt,
                models: &self.models,
                instances: &self.instances,
                notes: &self.notes,
                queued: &self.queued,
                settings: &self.settings,
                clouds: &self.clouds,
                spent_today: &self.spent,
                driver_floors: &self.driver_floors,
                leased_minimums: &self.leased_minimums,
            })
        }
    }

    fn launches(plan: &Plan) -> usize {
        plan.actions
            .iter()
            .filter(|action| matches!(action, Action::Launch { .. }))
            .count()
    }

    #[test]
    fn a_cold_model_with_no_demand_costs_nothing() {
        let plan = Fixture::new(vec![model("m")]).plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(plan.outlooks[0].status.state, VirtualModelState::Cold);
        assert_eq!(plan.outlooks[0].block, None);
    }

    #[test]
    fn a_waiting_request_launches_one_instance() {
        let plan = Fixture::new(vec![model("m")]).queue("m", 1).plan();
        assert_eq!(
            plan.actions,
            vec![Action::Launch {
                key: (acct(), "m".to_string()),
                price_cap: 4.0,
                hedge_for: None,
                replaces: None,
            }]
        );
    }

    #[test]
    fn an_instance_on_the_way_is_not_launched_twice() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]).queue("m", 3);
        fixture.instances = vec![instance("a", &m, InstanceState::Provisioning)];
        let plan = fixture.plan();
        assert_eq!(launches(&plan), 0);
        assert_eq!(plan.outlooks[0].status.state, VirtualModelState::Starting);
    }

    #[test]
    fn demand_beyond_one_instance_scales_up_to_the_limit() {
        let mut m = model("m");
        m.spec.scaling.max_instances = 2;
        m.spec.scaling.max_concurrency = Some(4);
        let mut fixture = Fixture::new(vec![m.clone()]).queue("m", 20);
        let mut busy = instance("a", &m, InstanceState::Ready);
        busy.worker = Some(worker(4));
        fixture.instances = vec![busy];
        assert_eq!(launches(&fixture.plan()), 1);

        fixture
            .instances
            .push(instance("b", &m, InstanceState::Booting));
        assert_eq!(launches(&fixture.plan()), 0, "max_instances is 2");
    }

    #[test]
    fn early_scaling_counts_busy_and_starting_instances_across_fair_share_targets() {
        let mut m = model("m");
        m.spec.scaling.max_instances = 3;
        m.spec.scaling.max_concurrency = Some(4);
        m.spec.scaling.scale_up_at_concurrency = Some(3);
        // A second registered model makes the fleet compute fair-share targets.
        let mut fixture = Fixture::new(vec![m.clone(), model("other")]);
        assert_eq!(launches(&fixture.plan()), 0);
        let mut first = instance("a", &m, InstanceState::Ready);
        first.worker = Some(worker(2));
        fixture.instances.push(first);
        assert_eq!(launches(&fixture.plan()), 0);

        fixture.instances[0].worker = Some(worker(3));
        assert_eq!(launches(&fixture.plan()), 1, "no queue needed");
        fixture
            .instances
            .push(instance("b", &m, InstanceState::Booting));
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(plan.outlooks[0].surplus_since, None);

        fixture.instances[0].worker = Some(worker(4));
        fixture.instances[1] = instance("b", &m, InstanceState::Ready);
        fixture.instances[1].worker = Some(worker(1));
        assert_eq!(launches(&fixture.plan()), 0, "5 total is below 2 × 3");
        fixture.instances[1].worker = Some(worker(2));
        assert_eq!(launches(&fixture.plan()), 1, "6 total starts the third");
        fixture
            .instances
            .push(instance("c", &m, InstanceState::Booting));
        fixture = fixture.queue("m", 3);
        assert_eq!(launches(&fixture.plan()), 0, "max_instances is 3");
    }

    #[test]
    fn scale_up_threshold_is_opt_in_and_uses_queued_plus_active_demand() {
        let mut m = model("m");
        m.spec.scaling.max_instances = 2;
        let mut fixture = Fixture::new(vec![m.clone()]);
        let mut first = instance("a", &m, InstanceState::Ready);
        first.worker = Some(worker(16));
        fixture.instances.push(first);
        assert_eq!(launches(&fixture.plan()), 0, "default waits for overflow");
        fixture = fixture.queue("m", 1);
        assert_eq!(launches(&fixture.plan()), 1);

        fixture.models[0].spec.scaling.scale_up_at_concurrency = Some(12);
        fixture.instances[0].worker = Some(worker(11));
        let plan = fixture.plan();
        assert!(matches!(
            plan.actions.as_slice(),
            [Action::Launch { replaces: None, .. }]
        ));
        fixture.settings.insert(
            acct(),
            FleetSettings {
                max_instances: 1,
                ..FleetSettings::default()
            },
        );
        assert_eq!(launches(&fixture.plan()), 0, "account limit still applies");
    }

    #[test]
    fn min_instances_keeps_a_model_warm() {
        let mut m = model("m");
        m.spec.scaling.min_instances = 1;
        assert_eq!(launches(&Fixture::new(vec![m]).plan()), 1);
    }

    #[test]
    fn hard_blocks_refuse_requests_instead_of_queueing_them() {
        let mut fixture = Fixture::new(vec![model("m")]).queue("m", 1);
        fixture.clouds.clear();
        let plan = fixture.plan();
        assert_eq!(launches(&plan), 0);
        assert_eq!(
            plan.outlooks[0].block.as_deref(),
            Some("no GPU cloud key is configured")
        );
        assert_eq!(plan.outlooks[0].status.state, VirtualModelState::Blocked);

        let mut fixture = Fixture::new(vec![model("m")]).queue("m", 1);
        fixture.halt = Some("set MODELRELAY_PUBLIC_URL");
        assert_eq!(
            fixture.plan().outlooks[0].block.as_deref(),
            Some("set MODELRELAY_PUBLIC_URL")
        );

        let mut fixture = Fixture::new(vec![model("m")]).queue("m", 1);
        fixture.settings.insert(
            acct(),
            FleetSettings {
                daily_budget_usd: Some(5.0),
                ..FleetSettings::default()
            },
        );
        fixture.spent.insert(acct(), 5.01);
        assert_eq!(launches(&fixture.plan()), 0);
    }

    #[test]
    fn a_model_restricted_to_clouds_without_keys_is_blocked() {
        let mut m = model("m");
        m.spec.constraints.clouds = vec![CloudKind::Lium];
        let plan = Fixture::new(vec![m]).queue("m", 1).plan();
        assert_eq!(
            plan.outlooks[0].block.as_deref(),
            Some("none of the clouds this model allows has a usable key")
        );
    }

    #[test]
    fn scope_limits_cap_launches_across_models() {
        let (a, b) = (model("a"), model("b"));
        let mut fixture = Fixture::new(vec![a.clone(), b]).queue("a", 1).queue("b", 1);
        fixture.settings.insert(
            acct(),
            FleetSettings {
                max_instances: 1,
                ..FleetSettings::default()
            },
        );
        let plan = fixture.plan();
        assert_eq!(launches(&plan), 1, "only one fits under the limit");
        assert!(plan.outlooks[1].block.is_none());
        assert!(plan.outlooks[1].status.waiting_for_slot);

        fixture.models[0].spec.scaling.min_instances = 1;
        let pinned = fixture.plan();
        assert_eq!(
            pinned.outlooks[1].block.as_deref(),
            Some("the scope's instance limit is reached")
        );
        assert!(!pinned.outlooks[1].status.waiting_for_slot);
        fixture.models[0].spec.scaling.min_instances = 0;
        fixture.settings.get_mut(&acct()).unwrap().max_instances = 0;
        assert!(fixture.plan().outlooks[1].block.is_some());

        fixture.settings.get_mut(&acct()).unwrap().max_instances = 1;
        fixture.queued.remove(&(acct(), "a".into()));
        let released = fixture.plan();
        assert_eq!(launches(&released), 1);
        assert!(
            released
                .actions
                .iter()
                .any(|a| matches!(a, Action::Launch { key, .. } if key.1 == "b"))
        );
        assert!(!released.outlooks[1].status.waiting_for_slot);

        // The hourly limit leaves less room than the model would pay.
        let mut fixture = Fixture::new(vec![a.clone(), model("b")]).queue("b", 1);
        fixture.settings.insert(
            acct(),
            FleetSettings {
                max_hourly_usd: 1.25,
                ..FleetSettings::default()
            },
        );
        fixture.instances = vec![instance("x", &a, InstanceState::Ready)];
        let plan = fixture.plan();
        assert!(plan.actions.contains(&Action::Launch {
            key: (acct(), "b".to_string()),
            price_cap: 0.75,
            hedge_for: None,
            replaces: None,
        }));
    }

    #[test]
    fn a_failed_launch_backs_off_and_then_blocks() {
        let mut fixture = Fixture::new(vec![model("m")]).queue("m", 1);
        fixture.notes.insert(
            (acct(), "m".to_string()),
            ModelNote {
                retry_at: NOW + 60,
                failures: 1,
                last_error: Some("no cloud has a matching machine".to_string()),
                ..ModelNote::default()
            },
        );
        let plan = fixture.plan();
        assert_eq!(launches(&plan), 0);
        assert_eq!(plan.outlooks[0].block, None, "requests keep waiting");
        assert_eq!(plan.outlooks[0].status.state, VirtualModelState::Blocked);

        fixture
            .notes
            .get_mut(&(acct(), "m".to_string()))
            .expect("note")
            .blocked_until = Some(NOW + 60);
        assert_eq!(
            fixture.plan().outlooks[0].block.as_deref(),
            Some("no cloud has a matching machine")
        );
    }

    #[test]
    fn an_idle_instance_is_drained_only_after_the_idle_timeout() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]);
        fixture.instances = vec![instance("a", &m, InstanceState::Ready)];
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(plan.outlooks[0].surplus_since, Some(NOW));

        fixture.notes.insert(
            (acct(), "m".to_string()),
            ModelNote {
                surplus_since: Some(NOW - 600),
                ..ModelNote::default()
            },
        );
        assert_eq!(
            fixture.plan().actions,
            vec![Action::Drain {
                instance_id: "a".to_string(),
                reason: "idle".to_string(),
            }]
        );
    }

    #[test]
    fn a_model_with_nothing_serving_keeps_the_instance_it_is_furthest_along_with() {
        let m = model("m");
        let idle_for_long = |fixture: &mut Fixture| {
            fixture.notes.insert(
                (acct(), "m".to_string()),
                ModelNote {
                    surplus_since: Some(NOW - 600),
                    ..ModelNote::default()
                },
            );
        };

        // Whoever asked has given up, and the only instance is still
        // starting: it goes on starting.
        let mut fixture = Fixture::new(vec![m.clone()]);
        fixture.instances = vec![instance("pulling", &m, InstanceState::Provisioning)];
        idle_for_long(&mut fixture);
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(plan.outlooks[0].status.state, VirtualModelState::Starting);

        // Of two, the one that has called home is the one kept.
        let mut booting = instance("booting", &m, InstanceState::Booting);
        booting.contact_at = Some(NOW - 60);
        booting.last_report_at = Some(NOW);
        fixture.instances = vec![
            booting,
            instance("pulling", &m, InstanceState::Provisioning),
        ];
        assert_eq!(
            fixture.plan().actions,
            vec![Action::End {
                instance_id: "pulling".to_string(),
                reason: "no longer needed".to_string(),
                failed: false,
                hold: false,
            }]
        );

        // A model that was switched off keeps nothing.
        let mut off = m.clone();
        off.spec.enabled = false;
        let mut fixture = Fixture::new(vec![off.clone()]);
        fixture.instances = vec![instance("pulling", &off, InstanceState::Provisioning)];
        assert_eq!(
            fixture.plan().actions,
            vec![Action::End {
                instance_id: "pulling".to_string(),
                reason: "the virtual model was disabled".to_string(),
                failed: false,
                hold: false,
            }]
        );
    }

    #[test]
    fn an_instance_that_has_only_just_begun_to_serve_has_its_idle_time_from_then() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]);
        // Nothing has waited for ten minutes, and the instance began to
        // serve ten seconds ago.
        let mut fresh = instance("a", &m, InstanceState::Ready);
        fresh.ready_at = Some(NOW - 10);
        fixture.instances = vec![fresh];
        fixture.notes.insert(
            (acct(), "m".to_string()),
            ModelNote {
                surplus_since: Some(NOW - 600),
                ..ModelNote::default()
            },
        );
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(
            plan.outlooks[0].surplus_since,
            Some(NOW - 600),
            "the wait is not started again: it ends with the idle time"
        );

        fixture.instances[0].ready_at = Some(NOW - 600);
        assert_eq!(
            fixture.plan().actions,
            vec![Action::Drain {
                instance_id: "a".to_string(),
                reason: "idle".to_string(),
            }]
        );
    }

    /// An instance rented `ago` seconds before [`NOW`] that has not called home.
    fn pulling(id: &str, model: &ModelRecord, ago: u64) -> InstanceRecord {
        let mut record = instance(id, model, InstanceState::Provisioning);
        record.created_at = NOW - ago - 5;
        record.rented_at = Some(NOW - ago);
        record
    }

    fn hedges(plan: &Plan) -> Vec<Option<String>> {
        plan.actions
            .iter()
            .filter_map(|action| match action {
                Action::Launch { hedge_for, .. } => Some(hedge_for.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_second_instance_is_rented_beside_one_that_has_not_called_home() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]).queue("m", 1);

        // Six minutes in, a healthy host may still be pulling the image.
        fixture.instances = vec![pulling("slow", &m, 360)];
        assert_eq!(fixture.plan().actions, Vec::<Action>::new());

        // Seven minutes in it has had its time.
        fixture.instances = vec![pulling("slow", &m, 420)];
        assert_eq!(
            fixture.plan().actions,
            vec![Action::Launch {
                key: (acct(), "m".to_string()),
                price_cap: 4.0,
                hedge_for: Some("slow".to_string()),
                replaces: None,
            }]
        );

        // One that has called home is working: it is waited for.
        let mut booting = pulling("slow", &m, 900);
        booting.state = InstanceState::Booting;
        booting.contact_at = Some(NOW - 600);
        booting.last_report_at = Some(NOW);
        fixture.instances = vec![booting];
        assert_eq!(fixture.plan().actions, Vec::<Action>::new());

        // With nobody waiting, nothing more is spent on it.
        let mut idle = Fixture::new(vec![m.clone()]);
        idle.instances = vec![pulling("slow", &m, 420)];
        assert_eq!(idle.plan().actions, Vec::<Action>::new());

        // A model can ask never to have a second.
        let mut never = m.clone();
        never.spec.scaling.hedge_after_secs = 0;
        let mut fixture = Fixture::new(vec![never.clone()]).queue("m", 1);
        fixture.instances = vec![pulling("slow", &never, 900)];
        assert_eq!(fixture.plan().actions, Vec::<Action>::new());
    }

    #[test]
    fn a_pair_is_two_at_most_and_is_not_trimmed_as_surplus() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]).queue("m", 1);
        let mut second = pulling("second", &m, 500);
        second.hedge_for = Some("slow".to_string());
        fixture.instances = vec![pulling("slow", &m, 1000), second];
        // Both are slow now, and long past the idle timeout as a surplus
        // would count it: there is still no third, and neither is ended.
        fixture.notes.insert(
            (acct(), "m".to_string()),
            ModelNote {
                surplus_since: Some(NOW - 5000),
                ..ModelNote::default()
            },
        );
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(plan.outlooks[0].status.instances_starting, 2);

        // The first is given up on. The second is alone and slow, and gets
        // one beside it in turn.
        let mut second = pulling("second", &m, 500);
        second.hedge_for = Some("slow".to_string());
        fixture.instances = vec![second];
        assert_eq!(hedges(&fixture.plan()), vec![Some("second".to_string())]);
    }

    #[test]
    fn whichever_of_a_pair_serves_first_is_kept_and_the_other_ended_at_once() {
        let m = model("m");
        let ended = |id: &str| Action::End {
            instance_id: id.to_string(),
            reason: "another machine was ready first".to_string(),
            failed: false,
            hold: false,
        };

        // The second serves: the slow first is ended.
        let mut fixture = Fixture::new(vec![m.clone()]).queue("m", 1);
        let mut second = instance("second", &m, InstanceState::Ready);
        second.hedge_for = Some("slow".to_string());
        second.ready_at = Some(NOW - 5);
        fixture.instances = vec![pulling("slow", &m, 900), second];
        assert_eq!(fixture.plan().actions, vec![ended("slow")]);

        // The first serves after all: the second is ended.
        let mut second = pulling("second", &m, 200);
        second.hedge_for = Some("first".to_string());
        let mut first = instance("first", &m, InstanceState::Ready);
        first.ready_at = Some(NOW - 5);
        fixture.instances = vec![first, second];
        assert_eq!(fixture.plan().actions, vec![ended("second")]);

        // Demand for two keeps both.
        let mut busy = instance("first", &m, InstanceState::Ready);
        busy.worker = Some(worker(16));
        let mut second = pulling("second", &m, 200);
        second.hedge_for = Some("first".to_string());
        let mut two = m.clone();
        two.spec.scaling.max_instances = 2;
        let mut fixture = Fixture::new(vec![two]).queue("m", 16);
        fixture.instances = vec![busy, second];
        assert_eq!(fixture.plan().actions, Vec::<Action>::new());
    }

    #[test]
    fn a_second_instance_respects_every_limit_a_first_does() {
        let m = model("m");
        let slow = || vec![pulling("slow", &m, 900)];

        let mut capped = Fixture::new(vec![m.clone()]).queue("m", 1);
        capped.instances = slow();
        capped.settings.insert(
            acct(),
            FleetSettings {
                max_instances: 1,
                ..FleetSettings::default()
            },
        );
        assert_eq!(launches(&capped.plan()), 0, "the account's instance limit");

        let mut spent = Fixture::new(vec![m.clone()]).queue("m", 1);
        spent.instances = slow();
        spent.settings.insert(
            acct(),
            FleetSettings {
                daily_budget_usd: Some(1.0),
                ..FleetSettings::default()
            },
        );
        spent.spent.insert(acct(), 1.5);
        assert_eq!(launches(&spent.plan()), 0, "the day's budget");

        let mut halted = Fixture::new(vec![m.clone()]).queue("m", 1);
        halted.instances = slow();
        halted.halt = Some("the relay has no public URL");
        assert_eq!(launches(&halted.plan()), 0, "a relay that cannot rent");

        let mut backing_off = Fixture::new(vec![m.clone()]).queue("m", 1);
        backing_off.instances = slow();
        backing_off.notes.insert(
            (acct(), "m".to_string()),
            ModelNote {
                retry_at: NOW + 60,
                ..ModelNote::default()
            },
        );
        assert_eq!(
            launches(&backing_off.plan()),
            0,
            "the pause after a failure"
        );

        let mut free = Fixture::new(vec![m.clone()]).queue("m", 1);
        free.instances = slow();
        assert_eq!(launches(&free.plan()), 1);
    }

    #[test]
    fn demand_resets_the_idle_clock() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]);
        let mut busy = instance("a", &m, InstanceState::Ready);
        busy.worker = Some(worker(1));
        fixture.instances = vec![busy];
        fixture.notes.insert(
            (acct(), "m".to_string()),
            ModelNote {
                surplus_since: Some(NOW - 9999),
                ..ModelNote::default()
            },
        );
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(plan.outlooks[0].surplus_since, None);
    }

    #[test]
    fn surplus_ends_what_is_not_serving_before_what_is() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]);
        let mut busy = instance("busy", &m, InstanceState::Ready);
        busy.worker = Some(worker(1));
        fixture.instances = vec![
            busy,
            instance("idle", &m, InstanceState::Ready),
            instance("booting", &m, InstanceState::Booting),
        ];
        fixture.instances[2].last_report_at = Some(NOW);
        fixture.notes.insert(
            (acct(), "m".to_string()),
            ModelNote {
                surplus_since: Some(NOW - 600),
                ..ModelNote::default()
            },
        );
        // Demand is one request in flight: one instance is enough.
        assert_eq!(
            fixture.plan().actions,
            vec![
                Action::End {
                    instance_id: "booting".to_string(),
                    reason: "no longer needed".to_string(),
                    failed: false,
                    hold: false,
                },
                Action::Drain {
                    instance_id: "idle".to_string(),
                    reason: "idle".to_string(),
                },
            ]
        );
    }

    #[test]
    fn a_booting_instance_becomes_ready_when_its_worker_connects() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]).queue("m", 1);
        let mut booting = instance("a", &m, InstanceState::Booting);
        booting.worker = Some(worker(0));
        fixture.instances = vec![booting];
        assert_eq!(
            fixture.plan().actions,
            vec![Action::Ready {
                instance_id: "a".to_string()
            }]
        );
    }

    #[test]
    fn a_held_model_launches_nothing_and_refuses_requests_whether_or_not_any_wait() {
        let reason = "the model did not fit in the GPU's memory";
        let mut fixture = Fixture::new(vec![model("m")]).queue("m", 1);
        fixture.notes.insert(
            (acct(), "m".to_string()),
            ModelNote {
                failures: 1,
                last_error: Some(reason.to_string()),
                hold: Some(reason.to_string()),
                ..ModelNote::default()
            },
        );
        let plan = fixture.plan();
        assert_eq!(launches(&plan), 0);
        assert_eq!(plan.outlooks[0].block.as_deref(), Some(reason));
        assert_eq!(plan.outlooks[0].status.state, VirtualModelState::Blocked);

        let idle = fixture.queue("m", 0).plan();
        assert_eq!(launches(&idle), 0);
        assert_eq!(idle.outlooks[0].block.as_deref(), Some(reason));
        assert_eq!(idle.outlooks[0].status.state, VirtualModelState::Blocked);
    }

    #[test]
    fn a_failure_the_log_explains_holds_the_model_and_any_other_is_retried() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]).queue("m", 1);
        let mut failed = instance("a", &m, InstanceState::Booting);
        failed.phase = Some("failed".to_string());
        failed.detail = Some(crate::diagnose::SERVER_EXITED.to_string());
        failed.log_tail = Some("OSError: [Errno 28] No space left on device".to_string());
        fixture.instances = vec![failed.clone()];
        assert!(matches!(
            &fixture.plan().actions[0],
            Action::End { failed: true, hold: true, reason, .. } if reason.contains("disk")
        ));

        failed.log_tail = Some("Segmentation fault (core dumped)".to_string());
        fixture.instances = vec![failed];
        assert!(matches!(
            &fixture.plan().actions[0],
            Action::End { failed: true, hold: false, reason, .. }
                if reason.ends_with("its log says: Segmentation fault (core dumped)")
        ));
    }

    #[test]
    fn instances_that_never_call_home_or_go_quiet_are_ended_as_failures() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]).queue("m", 1);
        let mut silent = instance("a", &m, InstanceState::Provisioning);
        silent.rented_at = Some(NOW - 1201);
        fixture.instances = vec![silent];
        let plan = fixture.plan();
        assert!(matches!(
            &plan.actions[0],
            Action::End { instance_id, failed: true, .. } if instance_id == "a"
        ));
        // Its replacement waits a tick, for the failure to set a pause.
        assert_eq!(launches(&plan), 0);

        let mut quiet = instance("b", &m, InstanceState::Booting);
        quiet.last_report_at = Some(NOW - 301);
        fixture.instances = vec![quiet];
        assert!(matches!(
            &fixture.plan().actions[0],
            Action::End { failed: true, reason, .. } if reason.contains("stopped reporting")
        ));

        let mut slow = instance("c", &m, InstanceState::Booting);
        slow.rented_at = Some(NOW - 2401);
        slow.last_report_at = Some(NOW);
        fixture.instances = vec![slow];
        assert!(matches!(
            &fixture.plan().actions[0],
            Action::End { failed: true, reason, .. } if reason.contains("boot timeout")
        ));
    }

    #[test]
    fn a_restart_does_not_count_as_silence() {
        let m = model("m");
        let mut booting = instance("a", &m, InstanceState::Booting);
        booting.rented_at = Some(NOW - 500);
        booting.contact_at = Some(NOW - 400);
        let config = PlannerConfig::default();
        let models = [m];
        let instances = [booting];
        let empty_notes = HashMap::new();
        let queued = HashMap::from([((acct(), "m".to_string()), 1)]);
        let settings = HashMap::new();
        let clouds = HashMap::from([(acct(), vec![CloudKind::Runpod])]);
        let spent = HashMap::new();
        let driver_floors = HashMap::new();
        let leased_minimums = HashMap::new();
        let plan = plan(&World {
            now: NOW,
            started_at: NOW - 30,
            config: &config,
            halt: None,
            models: &models,
            instances: &instances,
            notes: &empty_notes,
            queued: &queued,
            settings: &settings,
            clouds: &clouds,
            spent_today: &spent,
            driver_floors: &driver_floors,
            leased_minimums: &leased_minimums,
        });
        assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    }

    #[test]
    fn what_the_cloud_takes_away_is_noticed() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]);
        let mut reclaimed = instance("a", &m, InstanceState::Ready);
        reclaimed.remote = Some(RemoteView {
            state: RentalState::Stopped,
            status: "EXITED".to_string(),
        });
        let mut vanished = instance("b", &m, InstanceState::Booting);
        vanished.last_report_at = Some(NOW);
        vanished.missing = 2;
        let mut blip = instance("c", &m, InstanceState::Booting);
        blip.last_report_at = Some(NOW);
        blip.missing = 1;
        fixture.instances = vec![reclaimed, vanished, blip];
        let plan = fixture.plan();
        let ended = plan
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::End {
                    instance_id,
                    failed: true,
                    ..
                } => Some(instance_id.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(ended, vec!["a", "b"], "one missed listing is not enough");
    }

    #[test]
    fn a_rental_the_cloud_gives_up_on_says_which_step_it_was_on() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]);
        let mut refused = instance("a", &m, InstanceState::Provisioning);
        refused.detail = Some("Pulling docker image: 21 of 37 layers done".to_string());
        refused.remote = Some(RemoteView {
            state: RentalState::Stopped,
            status: "CREATION_FAILED".to_string(),
        });
        // What a booting instance says of itself is not the cloud's step.
        let mut reclaimed = instance("b", &m, InstanceState::Booting);
        reclaimed.detail = Some("downloading the model".to_string());
        reclaimed.remote = refused.remote.clone();
        fixture.instances = vec![refused, reclaimed];
        let reasons = fixture
            .plan()
            .actions
            .into_iter()
            .filter_map(|action| match action {
                Action::End { reason, .. } => Some(reason),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reasons,
            vec![
                "the cloud stopped the instance (CREATION_FAILED; last step: Pulling docker \
                 image: 21 of 37 layers done)",
                "the cloud stopped the instance (CREATION_FAILED)",
            ]
        );
    }

    #[test]
    fn a_lost_worker_gets_a_grace_period() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]);
        let mut lost = instance("a", &m, InstanceState::Ready);
        lost.worker = None;
        lost.worker_lost_at = Some(NOW - 30);
        fixture.instances = vec![lost];
        assert_eq!(fixture.plan().actions, Vec::<Action>::new());

        fixture.instances[0].worker_lost_at = Some(NOW - 91);
        assert!(matches!(
            &fixture.plan().actions[0],
            Action::End { failed: true, reason, .. } if reason.contains("worker disconnected")
        ));
    }

    /// The same model with another source: a configuration its instances
    /// were not started with.
    fn changed(model: &ModelRecord) -> ModelRecord {
        let mut changed = model.clone();
        changed.spec.source = "org/model@v2".to_string();
        changed
    }

    fn drains(plan: &Plan) -> Vec<(String, String)> {
        plan.actions
            .iter()
            .filter_map(|action| match action {
                Action::Drain {
                    instance_id,
                    reason,
                } => Some((instance_id.clone(), reason.clone())),
                _ => None,
            })
            .collect()
    }

    fn replaced(plan: &Plan) -> Vec<Option<String>> {
        plan.actions
            .iter()
            .filter_map(|action| match action {
                Action::Launch { replaces, .. } => Some(replaces.clone()),
                _ => None,
            })
            .collect()
    }

    const CHANGED: &str = "the virtual model's configuration changed";

    #[test]
    fn a_changed_model_keeps_what_serves_until_its_replacement_does() {
        let m = model("m");
        let ready = instance("ready", &m, InstanceState::Ready);
        let mut booting = instance("booting", &m, InstanceState::Booting);
        booting.last_report_at = Some(NOW);

        // The model changes while one instance serves and another starts.
        // The one starting would come up as the model was: it is ended. The
        // one serving serves on, and its replacement is rented.
        let now = changed(&m);
        let mut fixture = Fixture::new(vec![now.clone()]).queue("m", 1);
        fixture.instances = vec![ready.clone(), booting.clone()];
        let plan = fixture.plan();
        assert_eq!(
            plan.actions,
            vec![
                Action::End {
                    instance_id: "booting".to_string(),
                    reason: CHANGED.to_string(),
                    failed: false,
                    hold: false,
                },
                Action::Launch {
                    key: (acct(), "m".to_string()),
                    price_cap: 4.0,
                    hedge_for: None,
                    replaces: Some("ready".to_string()),
                },
            ]
        );
        let status = &plan.outlooks[0].status;
        assert_eq!(status.state, VirtualModelState::Ready);
        assert_eq!(status.instances_ready, 1);
        assert_eq!(plan.outlooks[0].block, None);

        // While the replacement starts, nothing more is rented and the old
        // one is left alone, however long the model has had "too many".
        let mut coming = instance("new", &now, InstanceState::Booting);
        coming.last_report_at = Some(NOW);
        fixture.instances = vec![ready.clone(), coming.clone()];
        assert_eq!(
            fixture.plan().outlooks[0].surplus_since,
            None,
            "the two are not one too many: the idle clock does not start"
        );
        fixture.notes.insert(
            (acct(), "m".to_string()),
            ModelNote {
                surplus_since: Some(NOW - 100_000),
                ..ModelNote::default()
            },
        );
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(plan.outlooks[0].status.instances_ready, 1);
        assert_eq!(plan.outlooks[0].status.instances_starting, 1);

        // The replacement serves: the old one is let go at once.
        coming.state = InstanceState::Ready;
        coming.worker = Some(worker(0));
        coming.ready_at = Some(NOW);
        fixture.instances = vec![ready.clone(), coming];
        let plan = fixture.plan();
        assert_eq!(
            plan.actions,
            vec![Action::Drain {
                instance_id: "ready".to_string(),
                reason: CHANGED.to_string(),
            }]
        );

        // A model that is removed has nothing to serve: all of it goes now.
        let mut fixture = Fixture::new(vec![]);
        fixture.instances = vec![ready, booting];
        let plan = fixture.plan();
        assert_eq!(plan.actions.len(), 2);
        assert_eq!(drains(&plan).len(), 1);
        assert_eq!(plan.outlooks, Vec::<Outlook>::new());
    }

    #[test]
    fn an_old_instance_nobody_is_asking_of_is_not_replaced_and_goes_when_idle() {
        let m = model("m");
        let now = changed(&m);
        let mut fixture = Fixture::new(vec![now]);
        fixture.instances = vec![instance("old", &m, InstanceState::Ready)];

        // Nothing waits and nothing runs: no machine is rented for nobody.
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(plan.outlooks[0].surplus_since, Some(NOW));

        // A request it is serving is reason enough.
        fixture.instances[0].worker = Some(worker(1));
        let plan = fixture.plan();
        assert_eq!(replaced(&plan), vec![Some("old".to_string())]);
        assert_eq!(drains(&plan), vec![]);

        // Idle for the idle timeout, it goes as any idle instance does.
        fixture.instances[0].worker = Some(worker(0));
        fixture.notes.insert(
            (acct(), "m".to_string()),
            ModelNote {
                surplus_since: Some(NOW - 600),
                ..ModelNote::default()
            },
        );
        let plan = fixture.plan();
        assert_eq!(drains(&plan), vec![("old".to_string(), "idle".to_string())]);
        assert_eq!(launches(&plan), 0);
    }

    #[test]
    fn a_model_gone_idle_ends_the_replacement_and_then_the_old_instance() {
        let m = model("m");
        let now = changed(&m);
        let mut fixture = Fixture::new(vec![now.clone()]);
        let mut coming = instance("new", &now, InstanceState::Booting);
        coming.last_report_at = Some(NOW);
        fixture.instances = vec![instance("old", &m, InstanceState::Ready), coming];
        fixture.notes.insert(
            (acct(), "m".to_string()),
            ModelNote {
                surplus_since: Some(NOW - 600),
                ..ModelNote::default()
            },
        );
        let plan = fixture.plan();
        assert_eq!(
            plan.actions,
            vec![
                Action::Drain {
                    instance_id: "old".to_string(),
                    reason: "idle".to_string(),
                },
                Action::End {
                    instance_id: "new".to_string(),
                    reason: "no longer needed".to_string(),
                    failed: false,
                    hold: false,
                },
            ]
        );
    }

    #[test]
    fn with_no_room_beside_it_the_old_instance_goes_first() {
        let m = model("m");
        let now = changed(&m);
        let mut old = instance("old", &m, InstanceState::Ready);
        old.worker = Some(worker(1));
        let limits = |max_instances: u32, max_hourly_usd: f64| FleetSettings {
            max_instances,
            max_hourly_usd,
            ..FleetSettings::default()
        };
        let key = (acct(), "m".to_string());

        // One instance is all the account allows: the old one makes room,
        // and the new is rented in the same breath.
        let mut fixture = Fixture::new(vec![now.clone()]);
        fixture.instances = vec![old.clone()];
        fixture.settings.insert(acct(), limits(1, 10.0));
        let plan = fixture.plan();
        assert_eq!(
            plan.actions,
            vec![
                Action::Drain {
                    instance_id: "old".to_string(),
                    reason: CHANGED.to_string(),
                },
                Action::Launch {
                    key: key.clone(),
                    price_cap: 4.0,
                    hedge_for: None,
                    replaces: None,
                },
            ]
        );

        // The hourly limit leaves 30 cents beside a machine that costs 50:
        // no room for another like it.
        fixture.settings.insert(acct(), limits(8, 0.8));
        let plan = fixture.plan();
        assert_eq!(
            drains(&plan),
            vec![("old".to_string(), CHANGED.to_string())]
        );
        assert_eq!(
            plan.actions.last(),
            Some(&Action::Launch {
                key: key.clone(),
                price_cap: 0.8,
                hedge_for: None,
                replaces: None,
            })
        );

        // With 70 cents left there is room, and the old one serves on.
        fixture.settings.insert(acct(), limits(8, 1.2));
        let plan = fixture.plan();
        assert_eq!(
            plan.actions,
            vec![Action::Launch {
                key: key.clone(),
                price_cap: 0.7,
                hedge_for: None,
                replaces: Some("old".to_string()),
            }]
        );

        // Room is not made for a rental that is not due: the last try
        // failed, and the next is a while off.
        fixture.settings.insert(acct(), limits(1, 10.0));
        fixture.notes.insert(
            key,
            ModelNote {
                retry_at: NOW + 60,
                ..ModelNote::default()
            },
        );
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(plan.outlooks[0].block, None);
        fixture.notes.clear();

        // Nor when its going would make none: another model's instance
        // already fills the account.
        let other = model("n");
        fixture.models.push(other.clone());
        fixture
            .instances
            .push(instance("theirs", &other, InstanceState::Ready));
        fixture.instances[1].worker = Some(worker(1));
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
    }

    #[test]
    fn a_change_no_machine_can_start_with_leaves_the_old_instance_serving() {
        let m = model("m");
        let now = changed(&m);
        let mut old = instance("old", &m, InstanceState::Ready);
        old.worker = Some(worker(2));
        let mut fixture = Fixture::new(vec![now]).queue("m", 3);
        fixture.instances = vec![old];
        // Its replacement failed in a way only the owner can put right.
        let fault = "the model did not fit in the GPU's memory";
        fixture.notes.insert(
            (acct(), "m".to_string()),
            ModelNote {
                failures: 1,
                last_error: Some(fault.to_string()),
                hold: Some(fault.to_string()),
                ..ModelNote::default()
            },
        );
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        let outlook = &plan.outlooks[0];
        assert_eq!(outlook.block, None, "requests are still served");
        assert_eq!(outlook.status.state, VirtualModelState::Ready);
        assert_eq!(outlook.status.last_error.as_deref(), Some(fault));

        // And when the account has room for one instance only: making room
        // would be for a machine that cannot be rented.
        fixture.settings.insert(
            acct(),
            FleetSettings {
                max_instances: 1,
                ..FleetSettings::default()
            },
        );
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(plan.outlooks[0].block, None);

        // The same when nothing can be rented at all.
        fixture.notes.clear();
        fixture.halt = Some("the relay has no public URL");
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(plan.outlooks[0].block, None);
    }

    #[test]
    fn the_old_are_let_go_one_for_one_as_the_new_serve() {
        let mut m = model("m");
        m.spec.scaling.max_instances = 3;
        m.spec.scaling.max_concurrency = Some(4);
        let now = changed(&m);
        let old = |id: &str, in_flight: u32| {
            let mut record = instance(id, &m, InstanceState::Ready);
            record.worker = Some(worker(in_flight));
            record
        };
        let mut first = instance("new-1", &now, InstanceState::Ready);
        first.worker = Some(worker(0));
        let mut second = instance("new-2", &now, InstanceState::Booting);
        second.last_report_at = Some(NOW);

        // Three of the old carry nine requests between them: three machines'
        // worth. One of the new serves and one is on its way.
        let mut fixture = Fixture::new(vec![now]);
        fixture.instances = vec![old("a", 4), old("b", 1), old("c", 4), first, second];
        let plan = fixture.plan();
        // One of the old goes for the one that serves: the least busy.
        assert_eq!(drains(&plan), vec![("b".to_string(), CHANGED.to_string())]);
        // A third of the new is rented, for the old one no new one is yet
        // on its way for.
        assert_eq!(replaced(&plan).len(), 1);
        assert!(
            matches!(replaced(&plan)[0].as_deref(), Some("a" | "c")),
            "{:?}",
            replaced(&plan)
        );
    }

    #[test]
    fn more_demand_while_a_model_is_being_replaced_is_met_with_the_new() {
        let mut m = model("m");
        m.spec.scaling.max_instances = 2;
        m.spec.scaling.max_concurrency = Some(4);
        let now = changed(&m);
        let mut old = instance("old", &m, InstanceState::Ready);
        old.worker = Some(worker(4));
        let mut coming = instance("new", &now, InstanceState::Booting);
        coming.last_report_at = Some(NOW);
        let mut fixture = Fixture::new(vec![now]).queue("m", 4);
        fixture.instances = vec![old, coming];
        let plan = fixture.plan();
        // Eight requests want two machines. One of the new is on its way
        // for the old one; the second is rented for the demand.
        assert_eq!(replaced(&plan), vec![None]);
        assert_eq!(drains(&plan), vec![]);
    }

    #[test]
    fn a_disabled_model_is_drained_and_refuses_requests() {
        let mut m = model("m");
        let ready = instance("a", &m, InstanceState::Ready);
        m.spec.enabled = false;
        let mut fixture = Fixture::new(vec![m]).queue("m", 2);
        fixture.instances = vec![ready];
        let plan = fixture.plan();
        assert!(matches!(&plan.actions[0], Action::Drain { .. }));
        assert_eq!(launches(&plan), 0);
        assert_eq!(plan.outlooks[0].status.state, VirtualModelState::Disabled);
        assert!(plan.outlooks[0].block.is_some());
    }

    #[test]
    fn draining_ends_when_the_last_request_finishes_or_time_runs_out() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]);
        let mut draining = instance("a", &m, InstanceState::Draining);
        draining.worker = Some(worker(2));
        draining.draining_at = Some(NOW - 10);
        draining.end_reason = Some("idle".to_string());
        fixture.instances = vec![draining];
        assert_eq!(fixture.plan().actions, Vec::<Action>::new());

        fixture.instances[0].worker = Some(worker(0));
        assert_eq!(
            fixture.plan().actions,
            vec![Action::End {
                instance_id: "a".to_string(),
                reason: "idle".to_string(),
                failed: false,
                hold: false,
            }]
        );

        fixture.instances[0].worker = Some(worker(2));
        fixture.instances[0].draining_at = Some(NOW - 331);
        assert_eq!(fixture.plan().actions.len(), 1);
    }

    #[test]
    fn ending_is_retried_until_the_cloud_confirms() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]);
        let mut ending = instance("a", &m, InstanceState::Terminating);
        ending.end_tried_at = Some(NOW - 5);
        fixture.instances = vec![ending];
        assert!(fixture.plan().actions.is_empty(), "too soon to ask again");

        fixture.instances[0].end_tried_at = Some(NOW - 31);
        assert_eq!(
            fixture.plan().actions,
            vec![Action::RetryEnd {
                instance_id: "a".to_string()
            }]
        );

        fixture.instances[0].ended_at = Some(NOW - 20);
        fixture.instances[0].missing = 1;
        assert_eq!(
            fixture.plan().actions,
            vec![Action::Close {
                instance_id: "a".to_string()
            }]
        );
    }

    #[test]
    fn a_rental_the_cloud_never_confirmed_is_given_up_on() {
        let m = model("m");
        let mut fixture = Fixture::new(vec![m.clone()]);
        let mut unknown = instance("a", &m, InstanceState::Requested);
        unknown.cloud_instance_id = None;
        unknown.rented_at = None;
        unknown.created_at = NOW - 60;
        fixture.instances = vec![unknown];
        assert_eq!(fixture.plan().actions, Vec::<Action>::new());

        fixture.instances[0].created_at = NOW - 601;
        assert!(matches!(
            &fixture.plan().actions[0],
            Action::End { failed: true, .. }
        ));
    }

    #[test]
    fn a_new_spare_can_mature_without_changing_the_eligible_count() {
        // UnsafeAgentCountOnly: #2 matures first. Then demand needs #2
        // again just as #3 completes its own observation period.
        let mut second = AgentAdvice::default();
        let (since, before) =
            observe_ready_surplus(&[None, Some(0)], 3, 1, 600, 600, &mut second.matured);
        let mut third = AgentAdvice::default();
        let (_, after) = observe_ready_surplus(&since, 3, 2, 1200, 600, &mut third.matured);
        assert_eq!((before.eligible, after.eligible), (1, 1));
        assert_eq!(third.wakes_since(&second), [FleetWakeKind::SurplusReady]);
        assert_eq!(third.wakes_since(&third), []);
    }

    #[test]
    fn agent_tracks_spare_capacity_through_light_traffic_and_staged_scale_down() {
        let mut m = model("chat");
        m.spec.scaling.max_instances = 3;
        m.spec.scaling.scale_up_at_concurrency = Some(6);
        let mut fixture = Fixture::new(vec![m.clone()]);
        fixture
            .settings
            .entry(acct())
            .or_default()
            .orchestrator_mode = OrchestratorMode::Agentic;
        fixture.leased_minimums.insert(m.key(), 1);
        fixture.instances = ["a", "b", "c"]
            .map(|id| instance(id, &m, InstanceState::Ready))
            .into();
        // The third copy has been spare for ten minutes. The second was
        // needed right up to this tick, even though demand has now fallen.
        fixture
            .notes
            .entry(m.key())
            .or_default()
            .ready_surplus_since = vec![None, None, Some(NOW - 600)];
        fixture.instances[0].worker = Some(worker(4));
        let plan = fixture.plan();
        assert_eq!(plan.actions, Vec::<Action>::new());
        assert_eq!(
            plan.outlooks[0].status.scale_down,
            Some(ScaleDownStatus {
                keep_ready: 1,
                eligible: 1,
                next_at: Some(NOW + 600),
            })
        );

        // Six requests or a higher lease floor require the second copy.
        fixture.instances[0].worker = Some(worker(6));
        let plan = fixture.plan();
        let advice = plan.outlooks[0].status.scale_down.as_ref().unwrap();
        assert_eq!(
            (advice.keep_ready, advice.eligible, advice.next_at),
            (2, 1, None)
        );
        fixture.instances[0].worker = Some(worker(1));
        fixture.leased_minimums.insert(m.key(), 2);
        assert_eq!(
            fixture.plan().outlooks[0].status.scale_down.as_ref(),
            Some(advice)
        );

        // A boot cannot stand in for a ready machine. A queue or a return
        // to peak load clears the accumulated time.
        fixture.instances[2] = instance("c", &m, InstanceState::Booting);
        assert!(fixture.plan().outlooks[0].status.scale_down.is_none());
        fixture.instances[2] = instance("c", &m, InstanceState::Ready);
        fixture.queued.insert(m.key(), 1);
        assert_eq!(fixture.plan().outlooks[0].ready_surplus_since, vec![]);
        fixture.queued.clear();
        fixture.instances[0].worker = Some(worker(12));
        assert_eq!(fixture.plan().outlooks[0].ready_surplus_since, vec![]);
    }

    #[test]
    fn agentic_mode_defers_scaling_and_idle_drain_but_enforces_kill_switch_and_bootstrap() {
        use modelrelay_protocol::fleet_api::AgenticOrchestratorConfig;

        let chat = model("acme/chat");
        let brain = model("acme/brain");
        let mut fixture = Fixture::new(vec![chat.clone(), brain.clone()]);
        fixture.settings.insert(
            acct(),
            FleetSettings {
                orchestrator_mode: OrchestratorMode::Agentic,
                agentic: Some(AgenticOrchestratorConfig {
                    model_id: Some("acme/brain".to_string()),
                    auto_bootstrap_agent_model: true,
                    ..AgenticOrchestratorConfig::default()
                }),
                ..FleetSettings::default()
            },
        );

        // Queued demand on an ordinary virtual model in agentic mode does NOT
        // auto-launch, and leaves the model unblocked so requests wait for the agent.
        fixture.queued.insert((acct(), "acme/chat".to_string()), 3);
        let plan = fixture.plan();
        assert!(
            plan.actions.is_empty(),
            "expected no deterministic launch: {:?}",
            plan.actions
        );
        let chat_outlook = plan
            .outlooks
            .iter()
            .find(|o| o.key.1 == "acme/chat")
            .expect("chat outlook");
        assert_eq!(chat_outlook.block, None);
        assert_eq!(chat_outlook.status.state, VirtualModelState::Cold);

        // An idle ready instance is NOT auto-drained in agentic mode.
        let mut idle = instance("idle-1", &chat, InstanceState::Ready);
        idle.ready_at = Some(NOW - 3600);
        idle.worker = Some(worker(0));
        fixture.queued.clear();
        fixture.instances = vec![idle];
        fixture.notes.insert(
            chat.key(),
            ModelNote {
                surplus_since: Some(NOW - 3600),
                ..ModelNote::default()
            },
        );
        assert_eq!(fixture.plan().actions, Vec::<Action>::new());

        // Self-bootstrap safeguard: queued demand on the agent's own cold
        // virtual model DOES launch one instance so the agent can wake up.
        fixture.queued.insert((acct(), "acme/brain".to_string()), 1);
        let boot_plan = fixture.plan();
        assert_eq!(boot_plan.actions.len(), 1);
        assert!(matches!(
            &boot_plan.actions[0],
            Action::Launch { key, .. } if key.1 == "acme/brain"
        ));

        // Master kill switch still drains running instances immediately.
        fixture.settings.get_mut(&acct()).expect("settings").enabled = false;
        let stop_plan = fixture.plan();
        assert!(matches!(
            stop_plan.actions.as_slice(),
            [Action::Drain { instance_id, reason }]
                if instance_id == "idle-1" && reason == "switched off"
        ));
    }

    fn reusable_instance(id: &str, m: &ModelRecord, state: InstanceState) -> InstanceRecord {
        let mut record = instance(id, m, state);
        record.supports_reload = true;
        record.boot_token_sealed = Some("sealed-boot-token".to_string());
        record.generation = 1;
        record.gpu = Some("RTX 4090".to_string());
        record.gpu_count = 1;
        record.vram_gb = Some(24);
        record.cpu_cores = Some(8);
        record.ram_gb = Some(32);
        record.disk_gb = Some(80);
        record.image_request = Some(crate::state::ImageRequest {
            image: "vllm/vllm-openai:latest".to_string(),
            min_cpu_cores: 8,
            min_ram_gb: 32,
            disk_gb: 80,
        });
        record.assigned_at = Some(NOW - 600);
        if !matches!(
            state,
            InstanceState::Requested | InstanceState::Provisioning
        ) {
            record.contact_at = Some(NOW - 3500);
        }
        if state == InstanceState::Ready {
            record.initial_ready_at = record.ready_at;
        }
        record
    }

    fn standby_instance(id: &str, last_model_id: &str, since: u64) -> InstanceRecord {
        let mut m = model(last_model_id);
        m.spec.constraints.min_vram_gb = 24;
        let mut record = reusable_instance(id, &m, InstanceState::Standby);
        record.model_id.clear();
        record.last_model_id = Some(last_model_id.to_string());
        record.standby_since = Some(since);
        record.assigned_at = Some(since);
        record.worker = None;
        record.contact_at = Some(NOW - 5);
        record
    }

    #[test]
    fn multi_model_idle_parks_in_standby_while_single_model_terminates() {
        let a = model("a");
        let b = model("b");

        // Single-model account still drains for termination.
        let mut single = Fixture::new(vec![a.clone()]);
        single.instances = vec![reusable_instance("i1", &a, InstanceState::Ready)];
        single.notes.insert(
            a.key(),
            ModelNote {
                surplus_since: Some(NOW - 601),
                ..ModelNote::default()
            },
        );
        assert!(matches!(
            single.plan().actions.as_slice(),
            [Action::Drain { instance_id, reason }] if instance_id == "i1" && reason == "idle"
        ));

        // Multi-model account drains idle GPU into warm standby.
        let mut multi = Fixture::new(vec![a.clone(), b]);
        multi.instances = vec![reusable_instance("i1", &a, InstanceState::Ready)];
        multi.notes.insert(
            a.key(),
            ModelNote {
                surplus_since: Some(NOW - 601),
                ..ModelNote::default()
            },
        );
        assert!(matches!(
            multi.plan().actions.as_slice(),
            [Action::DrainForReuse { instance_id, target: DrainTarget::Standby, .. }]
                if instance_id == "i1"
        ));

        // Once draining for Standby has 0 in-flight requests, transition to Standby.
        let mut draining = reusable_instance("i1", &a, InstanceState::Draining);
        draining.drain_target = Some(DrainTarget::Standby);
        draining.worker = Some(worker(0));
        multi.instances = vec![draining];
        assert!(matches!(
            multi.plan().actions.as_slice(),
            [Action::Standby { instance_id, .. }] if instance_id == "i1"
        ));
    }

    #[test]
    fn claiming_compatible_standby_emits_repurpose_even_at_max_instances() {
        let a = model("a");
        let b = model("b");
        let mut fixture = Fixture::new(vec![a, b]).queue("b", 1);
        fixture.settings.insert(
            acct(),
            FleetSettings {
                max_instances: 1,
                ..FleetSettings::default()
            },
        );
        fixture.instances = vec![standby_instance("spare-1", "a", NOW - 30)];

        let plan = fixture.plan();
        assert_eq!(
            launches(&plan),
            0,
            "must reuse spare instead of cold launch"
        );
        assert!(matches!(
            plan.actions.as_slice(),
            [Action::Repurpose { instance_id, key, mode: ReuseMode::InPlace, .. }]
                if instance_id == "spare-1" && key.1 == "b"
        ));
    }

    #[test]
    fn standby_ttl_expiry_and_excess_standby_trimming_emit_end() {
        let a = model("a");
        let b = model("b");
        let mut fixture = Fixture::new(vec![a, b]);
        fixture.settings.insert(
            acct(),
            FleetSettings {
                warm_spare_max_instances: 1,
                warm_spare_ttl_secs: 300,
                ..FleetSettings::default()
            },
        );

        // Expired standby is ended.
        fixture.instances = vec![standby_instance("old-spare", "a", NOW - 301)];
        assert!(matches!(
            fixture.plan().actions.as_slice(),
            [Action::End { instance_id, reason, failed: false, .. }]
                if instance_id == "old-spare" && reason.contains("standby")
        ));

        // Two fresh standbys when max is 1 -> older standby is trimmed.
        fixture.instances = vec![
            standby_instance("older", "a", NOW - 120),
            standby_instance("newer", "b", NOW - 20),
        ];
        assert!(matches!(
            fixture.plan().actions.as_slice(),
            [Action::End { instance_id, failed: false, .. }] if instance_id == "older"
        ));
    }

    #[test]
    fn incompatible_standby_is_evicted_when_slot_blocked() {
        let a = model("a");
        let mut big = model("big");
        big.spec.constraints.min_vram_gb = 80;
        let mut fixture = Fixture::new(vec![a, big]).queue("big", 1);
        fixture.settings.insert(
            acct(),
            FleetSettings {
                max_instances: 1,
                ..FleetSettings::default()
            },
        );
        // 24GB standby cannot run 80GB model `big`, and blocks the sole slot.
        fixture.instances = vec![standby_instance("small-spare", "a", NOW - 30)];

        let plan = fixture.plan();
        assert!(
            matches!(
                plan.actions.as_slice(),
                [
                    Action::End { instance_id, failed: false, .. },
                    Action::Launch { key, .. }
                ] if instance_id == "small-spare" && key.1 == "big"
            ),
            "expected evict small-spare + launch big, got {:?}",
            plan.actions
        );
    }

    #[test]
    fn draining_instance_is_retargeted_and_counts_as_starting_for_target() {
        let a = model("a");
        let b = model("b");
        let mut fixture = Fixture::new(vec![a.clone(), b]).queue("b", 1);

        // An instance draining for termination with 1 in-flight request gets retargeted to b.
        let mut draining = reusable_instance("i1", &a, InstanceState::Draining);
        draining.drain_target = Some(DrainTarget::Terminate);
        draining.worker = Some(worker(1));
        fixture.instances = vec![draining];

        let plan = fixture.plan();
        assert_eq!(launches(&plan), 0);
        assert!(matches!(
            plan.actions.as_slice(),
            [Action::DrainForReuse { instance_id, target: DrainTarget::Reassign { model_id, .. }, .. }]
                if instance_id == "i1" && model_id == "b"
        ));

        // Once it is targeting b and finishes its last request, it transitions to Repurpose
        // and b is reported as Starting (not launching another box).
        fixture.instances[0].drain_target = Some(DrainTarget::Reassign {
            model_id: "b".to_string(),
            allow_reimage: true,
        });
        fixture.instances[0].worker = Some(worker(0));
        let next = fixture.plan();
        assert_eq!(launches(&next), 0);
        assert!(matches!(
            next.actions.as_slice(),
            [Action::Repurpose { instance_id, key, mode: ReuseMode::InPlace, .. }]
                if instance_id == "i1" && key.1 == "b"
        ));
        let b_outlook = next
            .outlooks
            .iter()
            .find(|o| o.key.1 == "b")
            .expect("b outlook");
        assert_eq!(b_outlook.status.state, VirtualModelState::Starting);
        assert_eq!(b_outlook.status.instances_starting, 1);
    }

    #[test]
    fn dynamic_fair_share_rebalances_gpus_as_demand_shifts_and_respects_hold_time() {
        let mut a = model("a");
        a.spec.scaling.max_instances = 4;
        a.spec.scaling.max_concurrency = Some(4);
        let mut b = model("b");
        b.spec.scaling.max_instances = 4;
        b.spec.scaling.max_concurrency = Some(4);

        let mut fixture = Fixture::new(vec![a.clone(), b]).queue("b", 16);
        fixture.settings.insert(
            acct(),
            FleetSettings {
                max_instances: 4,
                ..FleetSettings::default()
            },
        );
        fixture.instances = (1..=4)
            .map(|n| {
                let mut inst = reusable_instance(&format!("a-{n}"), &a, InstanceState::Ready);
                inst.worker = Some(worker(4));
                inst.assigned_at = Some(NOW - 300);
                inst
            })
            .collect();

        // A has 4 busy GPUs past hold time; B has equal heavy demand -> shift 2 GPUs from A to B.
        let plan = fixture.plan();
        assert_eq!(launches(&plan), 0);
        let reassigned: Vec<&str> = plan
            .actions
            .iter()
            .filter_map(|act| match act {
                Action::DrainForReuse {
                    instance_id,
                    target: DrainTarget::Reassign { model_id, .. },
                    ..
                } if model_id == "b" => Some(instance_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            reassigned.len(),
            2,
            "expected 2 GPUs shifted to b: {:?}",
            plan.actions
        );

        // Anti-thrash hold: if A's GPUs were assigned only 30s ago and are busy, do not shift yet.
        for inst in &mut fixture.instances {
            inst.assigned_at = Some(NOW - 30);
        }
        let held_plan = fixture.plan();
        assert!(
            held_plan.actions.is_empty(),
            "busy instances within REBALANCE_HOLD_SECS should not be thrashed: {:?}",
            held_plan.actions
        );
    }

    #[test]
    fn unconstrained_idle_donor_is_reallocated_after_grace_period() {
        let a = model("a");
        let b = model("b");
        let mut fixture = Fixture::new(vec![a.clone(), b]).queue("b", 1);
        fixture.instances = vec![reusable_instance("a-idle", &a, InstanceState::Ready)];
        fixture.notes.insert(
            a.key(),
            ModelNote {
                surplus_since: Some(NOW - 90),
                ..ModelNote::default()
            },
        );

        let plan = fixture.plan();
        assert_eq!(
            launches(&plan),
            0,
            "should reuse A's idle GPU instead of cold launching"
        );
        assert!(matches!(
            plan.actions.as_slice(),
            [Action::DrainForReuse { instance_id, target: DrainTarget::Reassign { model_id, .. }, .. }]
                if instance_id == "a-idle" && model_id == "b"
        ));
    }

    #[test]
    fn outdated_config_reloads_in_place_when_slot_constrained() {
        let a = model("a");
        let mut fixture = Fixture::new(vec![a.clone()]).queue("a", 1);
        fixture.settings.insert(
            acct(),
            FleetSettings {
                max_instances: 1,
                ..FleetSettings::default()
            },
        );
        let mut outdated = reusable_instance("i1", &a, InstanceState::Ready);
        outdated.fingerprint = "old-config-hash".to_string();
        fixture.instances = vec![outdated];

        let plan = fixture.plan();
        assert_eq!(launches(&plan), 0);
        assert!(matches!(
            plan.actions.as_slice(),
            [Action::DrainForReuse {
                instance_id,
                target: DrainTarget::Reassign { model_id, allow_reimage: true },
                ..
            }] if instance_id == "i1" && model_id == "a"
        ));
    }

    #[test]
    fn warm_lease_prewarms_cold_models_and_blocks_idle_eviction_and_donor_stealing() {
        let a = model("a");
        let b = model("b");

        // 1. Cold leased models launch immediately with zero queued requests.
        let mut cold_fixture = Fixture::new(vec![a.clone(), b.clone()]);
        cold_fixture.leased_minimums.insert(a.key(), 1);
        cold_fixture.leased_minimums.insert(b.key(), 1);
        let cold_plan = cold_fixture.plan();
        assert_eq!(
            launches(&cold_plan),
            2,
            "both leased cold models should pre-warm in parallel: {:?}",
            cold_plan.actions
        );

        // 2. A ready leased model past idle_timeout_secs AND past
        // UNCONSTRAINED_IDLE_REALLOC_SECS is neither drained nor stolen as a donor.
        let mut pinned_fixture = Fixture::new(vec![a.clone(), b.clone()]).queue("b", 1);
        pinned_fixture.leased_minimums.insert(a.key(), 1);
        pinned_fixture.instances = vec![reusable_instance("a-pinned", &a, InstanceState::Ready)];
        pinned_fixture.notes.insert(
            a.key(),
            ModelNote {
                surplus_since: Some(NOW - 3600),
                ..ModelNote::default()
            },
        );
        let pinned_plan = pinned_fixture.plan();
        assert!(
            !pinned_plan.actions.iter().any(|act| matches!(
                act,
                Action::Drain { instance_id, .. }
                    | Action::DrainForReuse { instance_id, .. }
                    | Action::End { instance_id, .. }
                    if instance_id == "a-pinned"
            )),
            "warm-leased instance must not be drained or stolen as a donor: {:?}",
            pinned_plan.actions
        );
        assert_eq!(
            launches(&pinned_plan),
            1,
            "waiting model b should rent its own GPU instead of stealing pinned a: {:?}",
            pinned_plan.actions
        );

        // 3. Once the lease expires, idle scale-down resumes normally.
        pinned_fixture.leased_minimums.clear();
        pinned_fixture.queued.clear();
        let unpinned_plan = pinned_fixture.plan();
        assert!(
            unpinned_plan.actions.iter().any(|act| matches!(
                act,
                Action::Drain { instance_id, .. } | Action::DrainForReuse { instance_id, .. }
                    if instance_id == "a-pinned"
            )),
            "expired lease should allow normal idle wind-down: {:?}",
            unpinned_plan.actions
        );
    }

    #[test]
    fn boot_hedge_after_secs_races_slow_booting_downloads_and_warm_leases() {
        let mut m = model("voice");
        m.spec.scaling.hedge_after_secs = 90;
        m.spec.scaling.boot_hedge_after_secs = 210;

        // 1. Healthy boot (150s < 210s) does not hedge.
        let mut healthy = pulling("slow-dl", &m, 150);
        healthy.state = InstanceState::Booting;
        healthy.contact_at = Some(NOW - 135);
        healthy.last_report_at = Some(NOW);
        let mut fixture = Fixture::new(vec![m.clone()]).queue("voice", 1);
        fixture.instances = vec![healthy];
        assert_eq!(hedges(&fixture.plan()), Vec::<Option<String>>::new());

        // 2. Slow download past boot_hedge_after_secs (220s >= 210s) hedges!
        let mut slow_dl = pulling("slow-dl", &m, 220);
        slow_dl.state = InstanceState::Booting;
        slow_dl.contact_at = Some(NOW - 205);
        slow_dl.last_report_at = Some(NOW);
        fixture.instances = vec![slow_dl.clone()];
        assert_eq!(
            hedges(&fixture.plan()),
            vec![Some("slow-dl".to_string())],
            "slow Booting download should trigger opt-in boot hedge"
        );

        // 3. Active warm lease (even with queued=0) also hedges slow Booting downloads.
        let mut lease_fixture = Fixture::new(vec![m.clone()]);
        lease_fixture.leased_minimums.insert(m.key(), 1);
        lease_fixture.instances = vec![slow_dl];
        assert_eq!(
            hedges(&lease_fixture.plan()),
            vec![Some("slow-dl".to_string())],
            "active warm lease should also hedge slow Booting instance"
        );
    }
}
