//! Deciding what the fleet should do next.
//!
//! [`plan`] is a pure function from what was observed to a list of actions.
//! It rents nothing and ends nothing itself, which is what makes the fleet's
//! behaviour testable: every way a GPU cloud can misbehave is a `World` that
//! can be written down, and the right response is an [`Action`] to assert.

use std::collections::HashMap;

use modelrelay_protocol::fleet_api::{
    CloudKind, FleetSettings, InstanceState, OrchestratorMode, VirtualModelState,
    VirtualModelStatus,
};

use crate::cloud::RentalState;
use crate::diagnose::diagnose;
use crate::runtime::{default_concurrency, fingerprint};
use crate::state::{InstanceRecord, ModelKey, ModelNote, ModelRecord, Scope};

pub(crate) const NO_FIRST_CONTACT: &str =
    "the instance never contacted the relay; the image may have failed to pull or start";
pub(crate) const BOOT_TIMEOUT: &str = "the instance took longer than the boot timeout";
pub(crate) const LOST_BOOT_REPORTS: &str = "the instance stopped reporting while booting";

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
    /// Since when it has had more instances than it needs.
    pub surplus_since: Option<u64>,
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
pub fn plan(world: &World<'_>) -> Plan {
    let mut out = Plan::default();
    let models = world
        .models
        .iter()
        .map(|model| (model.key(), model))
        .collect::<HashMap<_, _>>();

    // Instances the lifecycle rules have already dealt with this tick; the
    // scaling rules leave them alone.
    let mut settled = Vec::new();
    // Models with an instance failing right now. Their replacement waits for
    // the next tick, by when the failure has set the pause before a retry.
    let mut failing = Vec::new();
    for instance in world.instances {
        let model = models.get(&instance.model_key()).copied();
        if let Some(action) = judge(world, instance, model) {
            if !matches!(action, Action::Ready { .. }) {
                settled.push(instance.id.as_str());
            }
            if matches!(action, Action::End { failed: true, .. }) {
                failing.push(instance.model_key());
            }
            out.actions.push(action);
        }
    }

    let mut scope_usage: HashMap<&Scope, (u32, f64)> = HashMap::new();
    for instance in world.instances {
        if instance.state != InstanceState::Terminating && !settled.contains(&instance.id.as_str())
        {
            let usage = scope_usage.entry(&instance.owner).or_default();
            usage.0 += 1;
            usage.1 += instance.hourly_usd;
        }
    }

    let mut reserved: HashMap<&Scope, u64> = HashMap::new();
    for model in world
        .models
        .iter()
        .filter(|m| m.spec.enabled && m.spec.scaling.min_instances > 0)
    {
        *reserved.entry(&model.owner).or_default() += u64::from(model.spec.scaling.min_instances);
    }
    for model in world.models {
        let pause = failing.contains(&model.key());
        let other_minimums = reserved
            .get(&model.owner)
            .copied()
            .unwrap_or(0)
            .saturating_sub(u64::from(model.spec.scaling.min_instances));
        scale(
            world,
            model,
            &settled,
            pause,
            &mut scope_usage,
            other_minimums,
            &mut out,
        );
    }
    out
}

/// The lifecycle rules: what one instance's own state calls for.
#[allow(clippy::too_many_lines)]
fn judge(
    world: &World<'_>,
    instance: &InstanceRecord,
    model: Option<&ModelRecord>,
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
        return end(&reason, !draining);
    }
    if instance.missing >= config.missing_listings {
        return end("the instance disappeared from the cloud", !draining);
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
            failed: !draining,
            hold: found.hold && !draining,
        });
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
            if since(instance.rented_at) > config.first_contact_secs {
                return end(NO_FIRST_CONTACT, true);
            }
        }
        InstanceState::Booting => {
            if let Some(reason) = unwanted {
                return end(reason, false);
            }
            if instance.worker.is_some() {
                return Some(Action::Ready { instance_id: id() });
            }
            let limit = model.map_or(0, |model| model.spec.scaling.boot_timeout_secs);
            if since(instance.rented_at.or(instance.contact_at)) > limit {
                return end(BOOT_TIMEOUT, true);
            }
            if since(instance.last_report_at.or(instance.contact_at)) > config.report_lost_secs {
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
                return end(&reason, false);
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

/// The scaling rules: how many instances one model should have.
#[allow(clippy::too_many_lines)]
fn scale<'a>(
    world: &World<'a>,
    model: &'a ModelRecord,
    settled: &[&str],
    pause: bool,
    scope_usage: &mut HashMap<&'a Scope, (u32, f64)>,
    other_minimums: u64,
    out: &mut Plan,
) {
    let now = world.now;
    let key = model.key();
    let spec = &model.spec;
    let note = world.notes.get(&key).cloned().unwrap_or_default();
    let default_settings = FleetSettings::default();
    let settings = world
        .settings
        .get(&model.owner)
        .unwrap_or(&default_settings);

    let mine = world
        .instances
        .iter()
        .filter(|instance| instance.owner == model.owner && instance.model_id == spec.model_id)
        .collect::<Vec<_>>();
    let mut capacity = mine
        .iter()
        .filter(|instance| instance.state.is_capacity() && !settled.contains(&instance.id.as_str()))
        .copied()
        .collect::<Vec<_>>();
    let ready = mine
        .iter()
        .filter(|instance| instance.state == InstanceState::Ready && instance.worker.is_some())
        .count();
    let in_flight = mine
        .iter()
        .filter_map(|instance| instance.worker.as_ref())
        .map(|worker| worker.in_flight)
        .sum::<u32>();
    // Requests on an instance that is draining are already being seen to.
    let load = capacity
        .iter()
        .filter_map(|instance| instance.worker.as_ref())
        .map(|worker| worker.in_flight)
        .sum::<u32>();
    let queued = world.queued.get(&key).copied().unwrap_or(0);
    let demand = queued + load;
    let concurrency = spec
        .scaling
        .max_concurrency
        .unwrap_or_else(|| default_concurrency(spec.runtime))
        .max(1);
    // Switched off, by the model's own switch or the account's: nothing new
    // is rented, requests are refused, and what runs is wound down at once.
    let off = if !spec.enabled {
        Some("this virtual model is disabled")
    } else if !settings.enabled {
        Some("renting is turned off for this account")
    } else {
        None
    };
    let desired = if off.is_some() {
        0
    } else {
        demand
            .div_ceil(concurrency)
            .clamp(spec.scaling.min_instances, spec.scaling.max_instances)
    };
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
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);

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

    let mut have = count(capacity.len());
    let leaving = count(outgoing.len());
    // Instances of the current configuration, serving or on their way.
    let current = have - leaving;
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
    let agentic = settings.orchestrator_mode == OrchestratorMode::Agentic;
    if agentic {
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
            if bootstrap_self
                && have == 0
                && queued > 0
                && !pause
                && now >= note.retry_at
                && no_room(settings, per_instance, *usage, 0.0).is_none()
            {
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
    } else if current < desired {
        // The account's limits leave no room for a machine beside the one
        // it would take over from, and would with that one gone: it goes
        // first, and the model is without until the new one serves.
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
        let barred = hard
            .clone()
            .or_else(|| no_room(settings, per_instance, *usage, 0.0));
        if let Some(reason) = barred {
            if have == 0 {
                // An on-demand rental elsewhere in the account can end during the
                // request's existing queue deadline. Only refuse immediately if
                // the configured floors, a hard error or a limit rule out a slot.
                let can_wait = hard.is_none()
                    && usage.0 >= settings.max_instances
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
    } else if have == desired {
        // A request waits, nothing serves, and the one instance on its way
        // has not called home in the time a healthy host takes to pull the
        // image. Waiting it out costs the caller its whole time limit, and
        // its host is as likely as not to be the trouble. A second is
        // rented on another host, and whichever serves first is kept.
        let wait = spec.scaling.hedge_after_secs;
        let rented_for = |instance: &InstanceRecord| {
            instance
                .rented_at
                .map(|at| now.saturating_sub(at.max(world.started_at)))
        };
        let stalled = capacity
            .iter()
            .filter(|instance| instance.state != InstanceState::Ready)
            .all(|instance| {
                instance.state == InstanceState::Provisioning
                    && instance.contact_at.is_none()
                    && rented_for(instance).is_some_and(|secs| secs >= wait)
            });
        let slowest = capacity
            .iter()
            .filter(|instance| instance.state == InstanceState::Provisioning)
            .min_by_key(|instance| instance.rented_at);
        if wait > 0
            && off.is_none()
            && ready == 0
            && queued > 0
            && racing == 0
            && stalled
            && hard.is_none()
            && no_room(settings, per_instance, *usage, 0.0).is_none()
            && !pause
            && now >= note.retry_at
            && let Some(slow) = slowest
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
            for instance in spare.iter().filter(|instance| !fresh(instance)) {
                out.actions.push(if instance.state == InstanceState::Ready {
                    Action::Drain {
                        instance_id: instance.id.clone(),
                        reason: off.map_or("idle", |_| "switched off").to_string(),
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
    .unwrap_or(u32::MAX);
    let state = if !spec.enabled {
        VirtualModelState::Disabled
    } else if off.is_some() {
        VirtualModelState::Blocked
    } else if ready > 0 {
        VirtualModelState::Ready
    } else if have > 0 {
        VirtualModelState::Starting
    } else if block.is_some() || (!agentic && demand > 0 && now < note.retry_at) {
        VirtualModelState::Blocked
    } else {
        VirtualModelState::Cold
    };
    out.outlooks.push(Outlook {
        status: VirtualModelStatus {
            state,
            instances_ready: u32::try_from(ready).unwrap_or(u32::MAX),
            instances_starting: starting,
            queued_requests: queued,
            waiting_for_slot,
            in_flight_requests: in_flight,
            last_error: block.clone().or_else(|| note.last_error.clone()),
            last_request_at: note.last_request_at,
        },
        key,
        surplus_since,
        block,
    });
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
}
