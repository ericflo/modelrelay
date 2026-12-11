//! What the fleet has learned about the machines it has rented.
//!
//! A listing says what a host claims: a fast link, a card, a price. What the
//! host did the last time the fleet rented it says more. A host that took
//! twenty minutes to pull an image will take twenty minutes again, however
//! cheap it is, and it stays the cheapest, so a fleet that forgets rents it
//! again and again.
//!
//! Nothing here is stored on its own. It is read off the instances the fleet
//! keeps as history, so it is the same after a restart as before one.

use std::collections::HashMap;

use modelrelay_protocol::fleet_api::{CloudKind, InstanceState};

use crate::cloud::{per_gpu_host_minima, rents_hosts};
use crate::state::{ImageRequest, InstanceRecord};

/// How long an instance may go from its rental without calling home before
/// its host counts as slow, when the instance is then let go for any reason.
/// A host with a working link has pulled a large image well within this.
pub const SLOW_START_SECS: u64 = 600;

/// How far back the fleet looks.
const MEMORY_SECS: u64 = 7 * 24 * 3600;

/// How long a host is set aside after its first bad start, its second in a
/// row, and so on. Something that serves in between starts the count again.
const SET_ASIDE_SECS: [u64; 4] = [3600, 6 * 3600, 24 * 3600, 72 * 3600];

/// What one host, or one class of machine where the cloud names no host, has
/// done for the fleet lately.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostRecord {
    /// Starts in a row that failed or were slow, since it last served.
    pub strikes: u32,
    /// Unix seconds of the last of them.
    pub last_strike_at: Option<u64>,
    /// Unix seconds until which nothing is rented from it.
    pub set_aside_until: Option<u64>,
    /// Unix seconds when an instance on it last began serving.
    pub served_at: Option<u64>,
    /// How long that instance took from rental to serving, in seconds.
    pub ready_secs: Option<u64>,
}

impl HostRecord {
    /// Whether nothing should be rented from it at `now`.
    #[must_use]
    pub fn set_aside(&self, now: u64) -> bool {
        self.set_aside_until.is_some_and(|until| now < until)
    }

    /// Whether it has served since it last failed or was slow.
    #[must_use]
    pub const fn proven(&self) -> bool {
        self.strikes == 0 && self.served_at.is_some()
    }
}

/// What an instance says about its host, and when.
enum Mark {
    Served { ready_secs: Option<u64> },
    Strike,
}

/// What the instances on one host say about it.
struct Seen {
    /// Whether the key names one physical machine.
    physical: bool,
    marks: Vec<(u64, Mark)>,
}

/// A pool chooses the physical machine. Its boot history applies to the
/// workload and scheduler requirements that selected those machines.
pub(crate) struct PoolWorkload<'a> {
    pub owner: &'a str,
    pub model: &'a str,
    pub fingerprint: &'a str,
    pub gpu_count: u32,
    pub resources: &'a ImageRequest,
    pub min_driver_cuda: Option<u32>,
}

impl<'a> PoolWorkload<'a> {
    pub(crate) fn from_instance(instance: &'a InstanceRecord) -> Option<Self> {
        Some(Self {
            owner: &instance.owner,
            model: &instance.model_id,
            fingerprint: &instance.fingerprint,
            gpu_count: instance.gpu_count,
            resources: instance.image_request.as_ref()?,
            min_driver_cuda: instance.min_driver_cuda,
        })
    }

    fn matches(&self, instance: &InstanceRecord) -> bool {
        if instance.owner != self.owner
            || instance.model_id != self.model
            || instance.fingerprint != self.fingerprint
            || instance.gpu_count != self.gpu_count
        {
            return false;
        }
        let Some(previous) = instance.image_request.as_ref() else {
            return false;
        };
        if instance.cloud == Some(CloudKind::Runpod) {
            let per_gpu = |r: &ImageRequest| {
                per_gpu_host_minima(self.gpu_count, r.min_cpu_cores, r.min_ram_gb)
            };
            previous.image == self.resources.image
                && previous.disk_gb.max(20) == self.resources.disk_gb.max(20)
                && per_gpu(previous) == per_gpu(self.resources)
                && instance.min_driver_cuda == self.min_driver_cuda
        } else {
            previous == self.resources
        }
    }
}

pub(crate) fn track_for<'a>(
    instances: impl Iterator<Item = &'a InstanceRecord>,
    workload: Option<&PoolWorkload<'_>>,
    now: u64,
) -> HashMap<String, HostRecord> {
    track(
        instances.filter(|instance| {
            instance.cloud.is_some_and(rents_hosts)
                || workload.is_some_and(|request| request.matches(instance))
        }),
        now,
    )
}

/// Whether the instance was let go before it ever called home, after long
/// enough that a host with a working link would have.
#[must_use]
pub fn was_slow_to_start(instance: &InstanceRecord) -> bool {
    let ended = matches!(
        instance.state,
        InstanceState::Terminating | InstanceState::Terminated
    );
    let (Some(rented), Some(let_go)) =
        (instance.rented_at, instance.ending_at.or(instance.ended_at))
    else {
        return false;
    };
    ended && instance.contact_at.is_none() && let_go.saturating_sub(rented) >= SLOW_START_SECS
}

/// Reads each host's record off the fleet's instances, live and ended.
#[must_use]
pub fn track<'a>(
    instances: impl IntoIterator<Item = &'a InstanceRecord>,
    now: u64,
) -> HashMap<String, HostRecord> {
    let mut hosts: HashMap<&str, Seen> = HashMap::new();
    for instance in instances {
        let (Some(host), Some(cloud), Some(rented)) = (
            instance.offer_key.as_deref(),
            instance.cloud,
            instance.rented_at,
        ) else {
            continue;
        };
        let seen = hosts.entry(host).or_insert_with(|| Seen {
            physical: rents_hosts(cloud),
            marks: Vec::new(),
        });
        if let Some(ready) = instance.ready_at {
            seen.marks.push((
                ready,
                Mark::Served {
                    ready_secs: Some(ready.saturating_sub(rented)),
                },
            ));
        }
        let let_go = instance.ending_at.or(instance.ended_at);
        // A failure of the model's own making says nothing against the host
        // it happened on.
        let host_failed = instance.failed && !instance.model_fault;
        if let Some(at) = let_go
            && (host_failed || was_slow_to_start(instance))
        {
            seen.marks.push((at, Mark::Strike));
        }
    }

    let horizon = now.saturating_sub(MEMORY_SECS);
    hosts
        .into_iter()
        .map(
            |(
                host,
                Seen {
                    physical,
                    mut marks,
                },
            )| {
                marks.sort_by_key(|(at, _)| *at);
                let mut record = HostRecord::default();
                for (at, mark) in marks {
                    match mark {
                        Mark::Served { ready_secs } => {
                            record.strikes = 0;
                            record.last_strike_at = None;
                            record.served_at = Some(at);
                            record.ready_secs = ready_secs;
                        }
                        Mark::Strike if at >= horizon => {
                            record.strikes += 1;
                            record.last_strike_at = Some(at);
                        }
                        Mark::Strike => {}
                    }
                }
                // Where the cloud names no host, the key is a kind of machine
                // and its next one may be fine: it is only ever set aside for
                // the shortest time.
                let step = if physical {
                    (record.strikes as usize).min(SET_ASIDE_SECS.len())
                } else {
                    (record.strikes as usize).min(1)
                };
                record.set_aside_until = record
                    .last_strike_at
                    .filter(|_| step > 0)
                    .map(|at| at + SET_ASIDE_SECS[step.saturating_sub(1)]);
                (host.to_string(), record)
            },
        )
        .collect()
}

/// How long a wait is, in the words an event uses.
#[must_use]
pub fn span(secs: u64) -> String {
    if secs >= 3600 {
        let hours = secs.div_ceil(3600);
        format!("{hours} hour{}", if hours == 1 { "" } else { "s" })
    } else {
        let minutes = secs.div_ceil(60).max(1);
        format!("{minutes} minute{}", if minutes == 1 { "" } else { "s" })
    }
}

/// `2` as `2nd`.
#[must_use]
pub fn ordinal(n: u32) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

#[cfg(test)]
mod tests {
    use modelrelay_protocol::fleet_api::CloudKind;

    use super::*;

    const NOW: u64 = 2_000_000;
    const HOST: &str = "lium:exec-1";

    /// An instance rented `ago` seconds before [`NOW`] on [`HOST`].
    fn rented(ago: u64) -> InstanceRecord {
        let mut record: InstanceRecord = serde_json::from_value(serde_json::json!({
            "id": format!("i-{ago}"),
            "owner": "acct",
            "model_id": "m",
            "runtime": "vllm",
            "fingerprint": "f",
            "name": "mr-test",
            "token_hash": "h",
            "state": "provisioning",
            "created_at": NOW - ago,
            "rented_at": NOW - ago,
        }))
        .expect("instance");
        record.cloud = Some(CloudKind::Lium);
        record.offer_key = Some(HOST.to_string());
        record
    }

    /// One that ended `lasted` seconds after it was rented.
    fn ended(ago: u64, lasted: u64, failed: bool) -> InstanceRecord {
        let mut record = rented(ago);
        record.state = InstanceState::Terminated;
        record.ending_at = Some(NOW - ago + lasted);
        record.ended_at = record.ending_at;
        record.failed = failed;
        record
    }

    fn host(instances: &[InstanceRecord]) -> HostRecord {
        track(instances, NOW).remove(HOST).unwrap_or_default()
    }

    #[test]
    fn a_host_nothing_went_wrong_on_is_not_set_aside() {
        let mut served = ended(5000, 4000, false);
        served.contact_at = served.rented_at.map(|at| at + 60);
        served.ready_at = served.rented_at.map(|at| at + 400);
        let record = host(&[served, rented(30)]);
        assert_eq!(record.strikes, 0);
        assert!(!record.set_aside(NOW));
        assert!(record.proven());
        assert_eq!(record.ready_secs, Some(400));
    }

    #[test]
    fn a_failed_start_sets_the_host_aside_for_an_hour() {
        let record = host(&[ended(1300, 1200, true)]);
        assert_eq!(record.strikes, 1);
        assert_eq!(record.set_aside_until, Some(NOW - 100 + 3600));
        assert!(record.set_aside(NOW));
        assert!(!record.set_aside(NOW + 3600));
    }

    #[test]
    fn a_failure_of_the_models_own_making_is_not_held_against_the_host() {
        let mut own = ended(1300, 400, true);
        own.contact_at = own.rented_at.map(|at| at + 60);
        own.model_fault = true;
        assert_eq!(host(&[own]).strikes, 0);
    }

    #[test]
    fn an_instance_let_go_before_it_called_home_counts_when_it_had_long_enough() {
        // Let go for want of demand, not as a failure, a quarter of an hour
        // in and still pulling its image.
        let slow = ended(1000, 900, false);
        assert!(was_slow_to_start(&slow));
        assert_eq!(host(&[slow]).strikes, 1);

        // Let go after two minutes, it had no chance to show anything.
        let brief = ended(1000, 120, false);
        assert!(!was_slow_to_start(&brief));
        assert_eq!(host(&[brief]).strikes, 0);

        // One that called home was not slow to start, whatever came after.
        let mut called = ended(1000, 900, false);
        called.contact_at = called.rented_at.map(|at| at + 200);
        assert_eq!(host(&[called]).strikes, 0);
    }

    #[test]
    fn each_bad_start_in_a_row_sets_the_host_aside_for_longer() {
        let two = host(&[ended(9000, 1200, true), ended(4000, 900, false)]);
        assert_eq!(two.strikes, 2);
        assert_eq!(two.set_aside_until, Some(NOW - 4000 + 900 + 6 * 3600));

        let many = host(&[
            ended(90_000, 1200, true),
            ended(60_000, 1200, true),
            ended(30_000, 1200, true),
            ended(9000, 1200, true),
            ended(4000, 1200, true),
        ]);
        assert_eq!(many.strikes, 5);
        assert_eq!(many.set_aside_until, Some(NOW - 4000 + 1200 + 72 * 3600));
    }

    #[test]
    fn serving_in_between_starts_the_count_again() {
        let mut served = ended(6000, 3000, false);
        served.contact_at = served.rented_at.map(|at| at + 60);
        served.ready_at = served.rented_at.map(|at| at + 300);
        let record = host(&[ended(9000, 1200, true), served, ended(2000, 1200, true)]);
        assert_eq!(record.strikes, 1);
        assert_eq!(record.set_aside_until, Some(NOW - 2000 + 1200 + 3600));
        assert!(!record.proven());
    }

    #[test]
    fn what_happened_more_than_a_week_ago_is_forgotten() {
        let old = ended(8 * 24 * 3600, 1200, true);
        assert_eq!(host(&[old]).strikes, 0);
    }

    #[test]
    fn a_kind_of_machine_is_only_ever_set_aside_for_the_hour() {
        let class = |ago| {
            let mut record = ended(ago, 1200, true);
            record.cloud = Some(CloudKind::Runpod);
            record.offer_key = Some("runpod:NVIDIA A40@secure".to_string());
            record
        };
        let record = track(&[class(9000), class(6000), class(3000)], NOW)
            .remove("runpod:NVIDIA A40@secure")
            .expect("record");
        assert_eq!(record.strikes, 3);
        assert_eq!(record.set_aside_until, Some(NOW - 3000 + 1200 + 3600));
    }

    fn pool_failure(cloud: CloudKind) -> InstanceRecord {
        let mut failed = ended(1300, 1200, true);
        failed.cloud = Some(cloud);
        failed.offer_key = Some(format!("{cloud}:class"));
        failed.gpu_count = if cloud == CloudKind::Runpod { 4 } else { 1 };
        failed.image_request = Some(ImageRequest {
            image: "image-a".into(),
            min_cpu_cores: 7,
            min_ram_gb: 63,
            disk_gb: 80,
        });
        failed
    }

    #[test]
    fn pool_boots_apply_to_the_placement_request_the_provider_received() {
        for cloud in [CloudKind::Runpod, CloudKind::Salad] {
            let failed = pool_failure(cloud);
            let request = PoolWorkload::from_instance(&failed).unwrap();
            assert!(request.matches(&failed));
            let mut previous = failed.clone();
            previous.min_driver_cuda = Some(13);
            assert_eq!(request.matches(&previous), cloud == CloudKind::Salad);
            let mut previous = failed.clone();
            let resources = previous.image_request.as_mut().unwrap();
            resources.min_cpu_cores = 8;
            resources.min_ram_gb = 64;
            assert_eq!(request.matches(&previous), cloud == CloudKind::Runpod);
            previous.image_request.as_mut().unwrap().min_cpu_cores = 9;
            assert!(!request.matches(&previous));
            let mut previous = failed.clone();
            previous.image_request.as_mut().unwrap().disk_gb = 100;
            assert!(!request.matches(&previous));
            let mut previous = failed.clone();
            previous.image_request.as_mut().unwrap().image = "image-b".into();
            assert!(!request.matches(&previous));
            assert!(
                !PoolWorkload {
                    owner: "other",
                    ..request
                }
                .matches(&failed)
            );
            assert!(
                !PoolWorkload {
                    model: "other",
                    ..request
                }
                .matches(&failed)
            );
            assert!(
                !PoolWorkload {
                    fingerprint: "other",
                    ..request
                }
                .matches(&failed)
            );
            assert!(
                !PoolWorkload {
                    gpu_count: 2,
                    ..request
                }
                .matches(&failed)
            );
            previous.image_request = None;
            assert!(!request.matches(&previous));
        }
    }

    #[test]
    fn a_pooled_recovery_clears_only_the_matching_failure() {
        let failed = pool_failure(CloudKind::Runpod);
        let request = PoolWorkload::from_instance(&failed).unwrap();
        let key = failed.offer_key.as_deref().unwrap();
        let mut served = failed.clone();
        served.failed = false;
        served.rented_at = Some(NOW - 60);
        served.contact_at = Some(NOW - 30);
        served.ready_at = Some(NOW - 10);
        served.state = InstanceState::Ready;
        served.ending_at = None;
        served.ended_at = None;
        served.owner = "other".into();
        let physical = ended(1300, 1200, true);
        let preview = track_for([&failed, &physical].into_iter(), None, NOW);
        assert!(preview[HOST].set_aside(NOW));
        assert!(!preview.contains_key(key));
        let history = track_for([&failed, &served].into_iter(), Some(&request), NOW);
        assert!(history[key].set_aside(NOW));
        served.owner.clone_from(&failed.owner);
        let history = track_for([&failed, &served].into_iter(), Some(&request), NOW);
        assert!(history[key].proven());
    }

    #[test]
    fn a_launch_that_rented_nothing_says_nothing_about_a_host() {
        let mut never = ended(500, 0, true);
        never.rented_at = None;
        assert_eq!(track(&[never], NOW), HashMap::new());
    }

    #[test]
    fn spans_read_as_words() {
        assert_eq!(span(3600), "1 hour");
        assert_eq!(span(6 * 3600), "6 hours");
        assert_eq!(span(600), "10 minutes");
        assert_eq!(
            [1, 2, 3, 4, 11, 12, 13, 21, 22].map(ordinal),
            [
                "1st", "2nd", "3rd", "4th", "11th", "12th", "13th", "21st", "22nd"
            ]
        );
    }
}
