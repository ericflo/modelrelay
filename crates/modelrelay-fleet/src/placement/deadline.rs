//! Readiness of comparable past rentals before a waiting request's deadline.

use super::{Card, Peer, PriceFit, StartupHistory};
use crate::state::InstanceRecord;
use modelrelay_protocol::fleet_api::RuntimeKind;

impl StartupHistory {
    pub(crate) fn has_deadline_history(&self) -> bool {
        self.recent_boots
            .values()
            .any(|c| c.all.timings.bounds.len() >= 5)
    }

    pub(super) fn record_recent_boot(
        &mut self,
        card: &Card,
        instance: &InstanceRecord,
        start: u64,
        rented: u64,
        runtime: RuntimeKind,
    ) {
        if rented < self.refresh_before
            || start > rented
            || instance.model_fault
            || instance.runtime != runtime
        {
            return;
        }
        let end = instance.ending_at.or(instance.ended_at);
        let observed_to = if let Some(ready) = instance.ready_at {
            if end.is_some_and(|end| ready > end) {
                return;
            }
            Some(ready)
        } else if instance.failed
            || matches!(
                instance.end_reason.as_deref(),
                Some("another machine was ready first" | "no longer needed")
            )
        {
            // Once demand expires, scale-down can end a boot even after
            // contact. It supplies a lower bound until cancellation.
            end
        } else {
            None
        };
        if let Some(at) = observed_to.filter(|at| (rented..=self.now).contains(at)) {
            let bound = at - start;
            self.recent_boots.entry(card.clone()).or_default().record(
                instance.offer_key.as_ref(),
                rented,
                instance.ready_at.map(|_| bound),
                bound,
            );
        }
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
    let n = incumbent.bounds.len();
    // Credit the incumbent with every early cancellation as a possible hit.
    let possible = incumbent.bounds.partition_point(|&bound| bound < secs);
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
            let confirmed = trials.seconds.partition_point(|&ready| ready < secs);
            let n = trials.bounds.len();
            (confirmed > n / 2 && score(confirmed, n).0 > upper).then_some(p)
        })
        .min_by_key(|p| (p.offer.vram_gb, p.last_cloud, p.last_card, p.last_host))
        .map(|p| p.index)
}
