//! Pick a backup from observations made while a comparable primary was stalled.

use std::collections::{BTreeMap, HashMap, VecDeque};

use modelrelay_protocol::fleet_api::CloudKind;

use super::{Card, CardTimings, DAY, RecentTimings, StartupProfile};
use crate::cloud::Offer;
use crate::state::InstanceRecord;

pub(crate) struct HedgeHistory {
    now: u64,
    primary_cloud: CloudKind,
    primary_hourly: f64,
    stall_age: u64,
    cards: HashMap<Card, CardTimings>,
    last_cloud: HashMap<CloudKind, u64>,
}

struct BackupOffer<'a> {
    index: usize,
    vram: u32,
    // Last matching race on this cloud, card class and host, respectively.
    recency: (u64, u64, u64),
    timings: Option<&'a RecentTimings>,
    host_samples: usize,
}

impl HedgeHistory {
    pub(crate) fn read(
        instances: &BTreeMap<String, InstanceRecord>,
        primary: &InstanceRecord,
        profile: &StartupProfile<'_>,
        now: u64,
    ) -> Option<Self> {
        if primary.fingerprint != profile.fingerprint || !profile.matches_request(primary) {
            return None;
        }
        let age = now.checked_sub(primary.rented_at?)?;
        let mut history = Self {
            now,
            primary_cloud: primary.cloud?,
            primary_hourly: primary.hourly_usd,
            stall_age: age,
            cards: HashMap::new(),
            last_cloud: HashMap::new(),
        };
        let comparable = |r: &InstanceRecord| {
            r.repurposes == 0
                && r.owner == primary.owner
                && r.model_id == primary.model_id
                && r.fingerprint == primary.fingerprint
                && profile.matches_request(r)
        };
        for backup in instances.values().filter(|r| r.hedge_for.is_some()) {
            let Some(start) = backup.rent_requested_at.or(backup.rented_at) else {
                continue;
            };
            if !(now.saturating_sub(DAY)..=now).contains(&start) || !comparable(backup) {
                continue;
            }
            let Some(first) = backup.hedge_for.as_ref().and_then(|id| instances.get(id)) else {
                continue;
            };
            if first.id == backup.id
                || !comparable(first)
                || first.cloud != primary.cloud
                || first.gpu != primary.gpu
                || first.vram_gb != primary.vram_gb
                || first.offer_tier != primary.offer_tier
                || first.contact_at.is_some_and(|at| at <= start)
                || first
                    .rented_at
                    .and_then(|at| start.checked_sub(at))
                    .is_none_or(|wait| wait.abs_diff(age) > 30.max(age / 4))
            {
                continue;
            }
            let (Some(cloud), Some(gpu), Some(vram)) = (backup.cloud, &backup.gpu, backup.vram_gb)
            else {
                continue;
            };
            if let Some((completed, bound)) = race_timing(first, backup, start, now) {
                history
                    .last_cloud
                    .entry(cloud)
                    .and_modify(|at| *at = (*at).max(start))
                    .or_insert(start);
                history
                    .cards
                    .entry((cloud, gpu.clone(), vram, backup.offer_tier.clone()))
                    .or_default()
                    .record(backup.offer_key.as_ref(), start, completed, bound);
            }
        }
        for card in history.cards.values_mut() {
            card.sort();
        }
        Some(history)
    }

    pub(crate) fn take(
        &self,
        offers: &mut VecDeque<Offer>,
        aside: &[CloudKind],
        explore: bool,
    ) -> Option<(Offer, &'static str)> {
        let first = offers.front()?;
        // If changing which host wins could lock in a higher serving rate than
        // the original rental, keep the existing backup order.
        if offers.len() == 1 || first.hourly_usd > self.primary_hourly {
            return offers.pop_front().map(|o| (o, "backup_race"));
        }
        let peers: Vec<_> = offers
            .iter()
            .enumerate()
            .filter(|(_, o)| {
                o.hourly_usd.to_bits() == first.hourly_usd.to_bits()
                    && o.fixed_usd.to_bits() == first.fixed_usd.to_bits()
                    && (o.cloud == self.primary_cloud) == (first.cloud == self.primary_cloud)
                    && aside.contains(&o.cloud) == aside.contains(&first.cloud)
            })
            .map(|(index, o)| {
                let card = self
                    .cards
                    .get(&(o.cloud, o.gpu.clone(), o.vram_gb, o.trust.clone()));
                let host = o.cooldown_key();
                let recency = (
                    self.last_cloud.get(&o.cloud).copied().unwrap_or(0),
                    card.map_or(0, |c| c.all.last),
                    card.and_then(|c| c.hosts.get(&host)).map_or(0, |h| h.last),
                );
                BackupOffer {
                    index,
                    vram: o.vram_gb,
                    recency,
                    timings: card.and_then(|c| c.evidence(&host)),
                    host_samples: card
                        .and_then(|c| c.hosts.get(&host))
                        .map_or(0, |h| h.timings.bounds.len()),
                }
            })
            .collect();
        let reference = peers.first()?;
        let slow = reference
            .timings
            .and_then(|c| c.timings.lower_quartile())
            .is_some_and(|low| low >= self.stall_age.clamp(60, 120));
        let reference_upper = reference.timings.and_then(RecentTimings::upper);
        // Even at identical rates, a blind trial alongside an already fast
        // backup can lengthen the overlap billed on both machines.
        let chosen = peers
            .iter()
            .filter(|p| {
                p.index == reference.index
                    || slow
                    || p.timings
                        .and_then(RecentTimings::upper)
                        .zip(reference_upper)
                        .is_some_and(|(high, limit)| high <= limit)
            })
            .min_by_key(|p| (if explore { 0 } else { p.vram }, p.recency, p.vram))?;
        let improved = chosen.timings.and_then(|c| {
            // Pooled history from other hosts must not permanently exclude a new listing.
            if explore && chosen.host_samples < 5 {
                return None;
            }
            let low = c.timings.lower_quartile()?;
            let faster = || {
                peers.iter().filter_map(|p| {
                    let high = p.timings?.upper()?;
                    (high.saturating_add(30.max(low / 4)) <= low).then_some((p, high))
                })
            };
            let best = faster().map(|(_, high)| high).min()?;
            if c.recheck(low, best, self.now, explore) {
                return None;
            }
            faster()
                .filter(|(_, high)| *high <= best.saturating_add(5.max(best / 10)))
                .min_by_key(|(p, _)| (p.vram, p.recency))
                .map(|(p, _)| p.index)
        });
        let (index, reason) = improved.map_or_else(
            || {
                (
                    chosen.index,
                    if chosen.index == 0 {
                        "backup_race"
                    } else {
                        "equal_quote_backup"
                    },
                )
            },
            |index| (index, "observed_hedge_race"),
        );
        offers.remove(index).map(|o| (o, reason))
    }
}

/// A primary win or a stopped race proves only how long the backup had yet to serve.
/// Only a backup that beat the primary supplies an upper bound for a future backup.
fn race_timing(
    first: &InstanceRecord,
    backup: &InstanceRecord,
    start: u64,
    now: u64,
) -> Option<(Option<u64>, u64)> {
    let rented = backup.rented_at?;
    if !(start..=now).contains(&rented) || first.model_fault || backup.model_fault {
        return None;
    }
    let observed_until = |r: &InstanceRecord| {
        r.ending_at
            .or(r.ended_at)
            .or_else(|| r.state.is_capacity().then_some(now))
            .or(r.cold_ready_at())
            .map(|at| at.min(now))
    };
    let end = observed_until(first)?.min(observed_until(backup)?);
    if end < start
        || first.cold_ready_at().is_some_and(|at| at < start)
        || backup.cold_ready_at().is_some_and(|at| at < start)
    {
        return None;
    }
    let first_ready = first.cold_ready_at().filter(|at| *at <= end);
    let finish = first_ready.unwrap_or(end);
    let completed = backup
        .cold_ready_at()
        .filter(|at| *at <= finish)
        .map(|at| at - start);
    Some((completed, completed.unwrap_or(finish - start)))
}
