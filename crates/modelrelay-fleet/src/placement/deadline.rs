//! Readiness of comparable past rentals before a waiting request's deadline.

use super::{Card, Peer, PriceFit, StartupHistory};
use crate::planner::{BOOT_TIMEOUT, LOST_BOOT_REPORTS, NO_FIRST_CONTACT};
use crate::state::InstanceRecord;

#[derive(Default)]
pub(super) struct Outcomes {
    ready: Vec<u64>,
    interrupted: Vec<u64>,
    failed: usize,
}

impl Outcomes {
    pub(super) fn trials(&self) -> usize {
        self.ready.len() + self.interrupted.len() + self.failed
    }

    pub(super) fn sort(&mut self) {
        self.ready.sort_unstable();
        self.interrupted.sort_unstable();
    }

    fn confirmed(&self, secs: u64) -> usize {
        self.ready.partition_point(|&at| at < secs)
    }

    fn possible(&self, secs: u64) -> usize {
        self.confirmed(secs) + self.interrupted.partition_point(|&at| at < secs)
    }
}

impl StartupHistory {
    pub(crate) fn has_deadline_history(&self) -> bool {
        self.recent_boots.values().any(|c| c.all.trials() >= 5)
    }

    pub(super) fn record_recent_boot(
        &mut self,
        card: &Card,
        instance: &InstanceRecord,
        start: u64,
        rented: u64,
    ) {
        if rented < self.refresh_before
            || start > rented
            || instance.model_fault
            || instance.repurposes > 0
        {
            return;
        }
        let end = instance.ending_at.or(instance.ended_at);
        let cold_ready = instance.cold_ready_at();
        let Some(at) = cold_ready.or(end) else {
            return;
        };
        if !(rented..=self.now).contains(&at) || end.is_some_and(|end| at > end) {
            return;
        }
        // When the relay stopped waiting, a longer wait might have succeeded.
        // A terminal failure has no possible time to readiness on that rental.
        let interrupted = matches!(
            instance.end_reason.as_deref(),
            Some(
                "another machine was ready first"
                    | "no longer needed"
                    | NO_FIRST_CONTACT
                    | BOOT_TIMEOUT
                    | LOST_BOOT_REPORTS
            )
        );
        if cold_ready.is_none() && !interrupted && !instance.failed {
            return;
        }
        let elapsed = at - start;
        self.recent_boots.entry(card.clone()).or_default().observe(
            instance.offer_key.as_ref(),
            |s| {
                if cold_ready.is_some() {
                    s.ready.push(elapsed);
                } else if interrupted {
                    s.interrupted.push(elapsed);
                } else {
                    s.failed += 1;
                }
            },
        );
    }
}

// Wilson score interval, z = 1.96. The inputs are counts from one day of
// ordinary rentals. Small samples have wider intervals.
fn score(hits: usize, trials: usize) -> (f64, f64) {
    let n = f64::from(u32::try_from(trials).unwrap_or(u32::MAX));
    let p = f64::from(u32::try_from(hits).unwrap_or(u32::MAX)) / n;
    let z = 1.96;
    let z2 = z * z;
    let center = p + z2 / (2.0 * n);
    let margin = z * ((p * (1.0 - p) + z2 / (4.0 * n)) / n).sqrt();
    let scale = 1.0 + z2 / n;
    ((center - margin) / scale, (center + margin) / scale)
}

pub(super) fn prefer(
    chosen: &Peer<'_>,
    priced: &[(&Peer<'_>, PriceFit)],
    secs: u64,
) -> Option<usize> {
    let incumbent = chosen.deadline?;
    let n = incumbent.trials();
    let possible = incumbent.possible(secs);
    if possible > n / 2 {
        return None;
    }
    let (_, upper) = score(possible, n);
    priced
        .iter()
        .filter_map(|&(p, fit)| {
            if fit != PriceFit::SameQuote || p.frequently_failed || p.ready_secs > chosen.ready_secs
            {
                return None;
            }
            let trials = p.deadline?;
            let confirmed = trials.confirmed(secs);
            let n = trials.trials();
            (confirmed > n / 2 && score(confirmed, n).0 > upper).then_some(p)
        })
        .min_by_key(|p| (p.offer.vram_gb, p.last_cloud, p.last_card, p.last_host))
        .map(|p| p.index)
}
