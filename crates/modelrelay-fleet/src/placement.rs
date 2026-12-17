//! Compare eligible rentals using observed cold starts and the quoted bill.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use modelrelay_protocol::fleet_api::{CloudKind, RuntimeKind};

use crate::cloud::Offer;
use crate::cloud::rank::effective_price;
use crate::state::{ImageRequest, InstanceRecord, ModelKey};

const DAY: u64 = 24 * 3600;
const WEEK: u64 = 7 * DAY;

mod deadline;
mod hedge;
pub(crate) use hedge::HedgeHistory;

pub(crate) struct StartupProfile<'a> {
    pub fingerprint: &'a str,
    pub runtime: RuntimeKind,
    pub image_request: ImageRequest,
    pub gpu_count: u32,
    pub min_driver_cuda: Option<u32>,
}

impl StartupProfile<'_> {
    fn matches_request(&self, instance: &InstanceRecord) -> bool {
        instance.runtime == self.runtime
            && instance.matches_launch_request(
                &self.image_request,
                self.gpu_count,
                self.min_driver_cuda,
            )
    }
}

#[derive(Default)]
struct Timings {
    seconds: Vec<u64>,
    // Unfinished attempts are lower bounds on the time needed to finish.
    bounds: Vec<u64>,
}

impl Timings {
    fn record(&mut self, completed: Option<u64>, bound: u64) {
        if let Some(seconds) = completed {
            self.seconds.push(seconds);
        }
        self.bounds.push(bound);
    }

    fn sort(&mut self) {
        self.seconds.sort_unstable();
        self.bounds.sort_unstable();
    }

    fn lower_quartile(&self) -> Option<u64> {
        (self.bounds.len() >= 5).then(|| self.bounds[(self.bounds.len() - 1) / 4])
    }

    /// If over a quarter of the observations are censored there is no upper
    /// quartile. Treat censored observations as infinitely slow for this bound.
    fn upper_quartile(&self) -> Option<u64> {
        let n = self.bounds.len();
        if n < 5 {
            return None;
        }
        self.seconds.get(n - 1 - n / 4).copied()
    }
}

#[derive(Default)]
struct Starts {
    last: u64,
    last_success: u64,
    last_observation: u64,
    timings: Timings,
    billed_bounds: Vec<u64>,
    failures: u64,
}

impl Starts {
    /// Stable machines and infrequently rented machines keep their week.
    fn include_older(&mut self, mut earlier: Self) {
        if self.timings.bounds.len() >= 5 {
            if earlier.timings.bounds.len() < 5 {
                return;
            }
            self.sort();
            earlier.sort();
            if self.differs_from(&earlier) {
                return;
            }
        }
        earlier.last = earlier.last.max(self.last);
        earlier.last_success = earlier.last_success.max(self.last_success);
        earlier.last_observation = earlier.last_observation.max(self.last_observation);
        earlier.failures += self.failures;
        earlier.timings.seconds.append(&mut self.timings.seconds);
        earlier.timings.bounds.append(&mut self.timings.bounds);
        earlier.billed_bounds.append(&mut self.billed_bounds);
        *self = earlier;
    }

    fn sort(&mut self) {
        self.timings.sort();
        self.billed_bounds.sort_unstable();
    }

    fn billed_quartiles(&self) -> (u64, u64) {
        let n = self.billed_bounds.len();
        (
            self.billed_bounds[(n - 1) / 4],
            self.billed_bounds[n - 1 - n / 4],
        )
    }

    fn frequently_failed(&self) -> bool {
        let n = self.timings.bounds.len();
        n >= 5 && self.failures * 2 >= n as u64
    }

    // Both windows are sorted and have at least five recorded outcomes.
    fn differs_from(&self, other: &Self) -> bool {
        let faster = |a: &Self, b: &Self| {
            let (_, paid_high) = a.billed_quartiles();
            let (paid_low, _) = b.billed_quartiles();
            a.timings
                .upper_quartile()
                .zip(b.timings.lower_quartile())
                .is_some_and(|(high, low)| low > comparable_startup(high))
                || paid_low > comparable_startup(paid_high)
        };
        faster(self, other)
            || faster(other, self)
            || self.timings.upper_quartile().is_some() != other.timings.upper_quartile().is_some()
            || self.frequently_failed() != other.frequently_failed()
    }

    fn record(
        &mut self,
        at: u64,
        elapsed: Option<u64>,
        stopped_after: Option<u64>,
        before_running: Option<u64>,
        hard_failure: bool,
    ) {
        self.last = self.last.max(at);
        if elapsed.is_some() {
            self.last_success = self.last_success.max(at);
        }
        if let Some(bound) = elapsed.or(stopped_after) {
            self.last_observation = self.last_observation.max(at);
            self.timings.record(elapsed, bound);
            self.failures += u64::from(hard_failure && elapsed.is_none());
            self.billed_bounds
                .push(before_running.map_or(0, |s| bound.saturating_sub(s)));
        }
    }

    fn median(&self) -> Option<u64> {
        let n = self.timings.seconds.len();
        (n >= 3).then(|| self.timings.seconds[(n - 1) / 2].midpoint(self.timings.seconds[n / 2]))
    }

    fn estimate(&self, retry_secs: u64) -> Option<u64> {
        let median = self.median();
        if self.timings.bounds.len() < 5 {
            return median;
        }
        let tail =
            self.timings.bounds[self.timings.bounds.len() - 1 - self.timings.bounds.len() / 4];
        // A quick infrastructure failure still leaves another boot between the
        // caller and a token. A cancelled race only establishes a lower bound.
        let startup = median.map_or(tail, |m| m.midpoint(m.max(tail)));
        let retry = retry_secs.saturating_mul(self.failures) / self.timings.bounds.len() as u64;
        let wait = startup.saturating_add(retry);
        Some(if median.is_some() {
            wait
        } else {
            wait.max(retry_secs)
        })
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct CloudUse {
    model: u64,
    account: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PriceFit {
    SameQuote,
    RepaidByStartup,
    Probe,
}

struct Peer<'a> {
    offer: &'a Offer,
    index: usize,
    ready_secs: u64,
    evidence: Option<&'a Starts>,
    contact: Option<&'a RecentTimings>,
    host_contact: Option<&'a RecentTimings>,
    deadline: Option<&'a deadline::Outcomes>,
    recent_measurement: bool,
    frequently_failed: bool,
    last_cloud: CloudUse,
    last_card: u64,
    last_host: u64,
}

fn same_hardware(a: &Offer, b: &Offer) -> bool {
    a.cloud == b.cloud
        && a.gpu == b.gpu
        && a.gpu_count == b.gpu_count
        && a.vram_gb == b.vram_gb
        && a.trust == b.trust
}

// With no boot or image-contact observations for either host, prefer a
// materially faster advertised link over breaking the tie by listing ID.
fn faster_untried_host(chosen: &Peer<'_>, priced: &[(&Peer<'_>, PriceFit)]) -> Option<usize> {
    let untried =
        |p: &Peer<'_>| p.last_host == 0 && p.host_contact.is_none() && p.offer.host.is_some();
    if !untried(chosen) || !crate::cloud::rents_hosts(chosen.offer.cloud) {
        return None;
    }
    let baseline = chosen.offer.download_mbps.filter(|&rate| rate > 0)?;
    priced
        .iter()
        .filter_map(|&(p, fit)| {
            if fit != PriceFit::SameQuote
                || !untried(p)
                || !same_hardware(chosen.offer, p.offer)
                || p.offer.host == chosen.offer.host
            {
                return None;
            }
            let rate = p.offer.download_mbps?;
            (rate / 2 >= baseline).then_some((std::cmp::Reverse(rate), p.index))
        })
        .min()
        .map(|(_, i)| i)
}

#[derive(Default)]
struct RecentTimings {
    timings: Timings,
    previous: Option<u64>,
    last: u64,
    last_bound: u64,
    last_completed: Option<u64>,
}

impl RecentTimings {
    fn recent_host_upper(&self, now: u64) -> Option<u64> {
        if now.saturating_sub(self.previous?) <= 3600
            && self.timings.seconds.len() == self.timings.bounds.len()
        {
            self.timings.seconds.last().copied()
        } else {
            None
        }
    }

    fn upper(&self) -> Option<u64> {
        Some(self.timings.upper_quartile()?.max(self.last_bound))
    }

    fn recheck(&self, lower: u64, best: u64, now: u64, explore: bool) -> bool {
        // Recheck after roughly one hour per minute of avoidable wait.
        let interval = lower
            .saturating_sub(best)
            .saturating_mul(60)
            .clamp(3600, 6 * 3600);
        (explore && now.saturating_sub(self.last) >= interval)
            || self
                .last_completed
                .is_some_and(|s| s <= best.saturating_add(30.max(best / 4)))
    }
}

#[derive(Default)]
struct ByHost<T> {
    all: T,
    hosts: HashMap<String, T>,
}

impl<T: Default> ByHost<T> {
    fn observe(&mut self, host: Option<&String>, mut record: impl FnMut(&mut T)) {
        record(&mut self.all);
        if let Some(host) = host {
            record(self.hosts.entry(host.clone()).or_default());
        }
    }

    fn groups_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.hosts.values_mut().chain([&mut self.all])
    }

    fn host_or_group(&self, host: &str, sufficient: impl Fn(&T) -> bool) -> Option<&T> {
        self.hosts
            .get(host)
            .filter(|s| sufficient(s))
            .or_else(|| sufficient(&self.all).then_some(&self.all))
    }
}

type CardTimings = ByHost<RecentTimings>;

impl CardTimings {
    fn record(&mut self, host: Option<&String>, rented: u64, completed: Option<u64>, bound: u64) {
        self.observe(host, |c| {
            if rented != c.last && !c.timings.bounds.is_empty() {
                let earlier = rented.min(c.last);
                c.previous = Some(c.previous.map_or(earlier, |at| at.max(earlier)));
            }
            // Reads from the instance table can arrive in any order. For starts
            // in the same second, retain the less optimistic latest observation.
            if c.timings.bounds.is_empty() || rented > c.last {
                c.last = rented;
                c.last_bound = bound;
                c.last_completed = completed;
            } else if rented == c.last {
                c.last_bound = c.last_bound.max(bound);
                c.last_completed = c.last_completed.zip(completed).map(|(a, b)| a.max(b));
            }
            c.timings.record(completed, bound);
        });
    }

    fn sort(&mut self) {
        for c in self.groups_mut() {
            c.timings.sort();
        }
    }

    fn evidence(&self, host: &str) -> Option<&RecentTimings> {
        self.host_or_group(host, |c| c.timings.bounds.len() >= 5)
    }
}

type Card = (CloudKind, String, u32, Option<String>);

fn comparable_startup(seconds: u64) -> u64 {
    seconds.saturating_add((seconds / 10).max(5))
}

type MachineStarts = HashMap<Card, ByHost<Starts>>;

#[derive(Default)]
pub(crate) struct StartupHistory {
    machines: MachineStarts,
    clouds: HashMap<CloudKind, CloudUse>,
    all: Starts,
    refresh_before: u64,
    // None for a constraint-only preview or a model kept rented indefinitely.
    service_secs: Option<u64>,
    contacts: HashMap<Card, CardTimings>,
    recent_boots: HashMap<Card, ByHost<deadline::Outcomes>>,
    now: u64,
}

impl StartupHistory {
    pub(crate) fn read<'a>(
        instances: impl Iterator<Item = &'a InstanceRecord>,
        key: &ModelKey,
        profile: &StartupProfile<'_>,
        now: u64,
        service_floor: Option<u64>,
    ) -> Self {
        let mut history = Self {
            refresh_before: now.saturating_sub(DAY),
            now,
            service_secs: service_floor.map(|secs| secs.max(3600)),
            ..Self::default()
        };
        let mut older = MachineStarts::default();
        for instance in instances {
            history.record_instance(instance, key, profile, &mut older);
        }
        for (card, earlier) in older {
            let current = history.machines.entry(card).or_default();
            current.all.include_older(earlier.all);
            for (host, samples) in earlier.hosts {
                current
                    .hosts
                    .entry(host)
                    .or_default()
                    .include_older(samples);
            }
        }
        for starts in history
            .machines
            .values_mut()
            .flat_map(ByHost::groups_mut)
            .chain([&mut history.all])
        {
            starts.sort();
        }
        for card in history.contacts.values_mut() {
            card.sort();
        }
        for outcomes in history
            .recent_boots
            .values_mut()
            .flat_map(ByHost::groups_mut)
        {
            outcomes.sort();
        }
        history
    }

    #[allow(clippy::too_many_lines)]
    fn record_instance(
        &mut self,
        instance: &InstanceRecord,
        key: &ModelKey,
        profile: &StartupProfile<'_>,
        older: &mut MachineStarts,
    ) {
        let now = self.now;
        let (Some(cloud), Some(rented)) = (instance.cloud, instance.rented_at) else {
            return;
        };
        if instance.owner != key.0 || rented > now {
            return;
        }
        let same = instance.repurposes == 0
            && instance.model_id == key.1
            && instance.fingerprint == profile.fingerprint;
        let cold_ready = instance.cold_ready_at();
        let since = now.saturating_sub(WEEK);
        if same
            && let Some(ready) = cold_ready
            && let Some(horizon) = &mut self.service_secs
        {
            let end = instance.ended_at.unwrap_or(now).min(now);
            if end >= since {
                *horizon = (*horizon).max(end.saturating_sub(ready));
            }
        }
        if rented < since {
            return;
        }
        let last = self.clouds.entry(cloud).or_default();
        last.account = last.account.max(rented);
        if same {
            last.model = last.model.max(rented);
        }
        // Service duration and provider rotation describe the model's use.
        // Boot time and startup cost depend on the capacity actually requested.
        if !profile.matches_request(instance) {
            return;
        }
        let recent = rented >= self.refresh_before;
        if !same && !recent {
            return;
        }
        let (Some(gpu), Some(vram)) = (&instance.gpu, instance.vram_gb) else {
            return;
        };
        let card = (cloud, gpu.clone(), vram, instance.offer_tier.clone());
        let start = instance.rent_requested_at.unwrap_or(rented);
        let elapsed = cold_ready
            .filter(|at| *at <= now)
            .and_then(|ready| ready.checked_sub(start));
        let stopped_after = if !instance.model_fault
            && (instance.failed
                || instance.end_reason.as_deref() == Some("another machine was ready first")
                || crate::hosts::was_slow_to_start(instance))
        {
            instance
                .ending_at
                .or(instance.ended_at)
                .filter(|at| *at <= now)
                .and_then(|at| at.checked_sub(start))
        } else {
            None
        };
        if recent && start <= rented {
            let contact = instance
                .contact_at
                .filter(|at| {
                    *at <= now
                        && cold_ready.is_none_or(|ready| *at <= ready)
                        && instance
                            .ending_at
                            .or(instance.ended_at)
                            .is_none_or(|end| *at <= end)
                })
                .and_then(|at| at.checked_sub(start));
            // A malformed or absent timestamp on a successful boot says nothing about contact speed.
            if let Some(bound) = contact
                .or(stopped_after.filter(|_| instance.contact_at.is_none() && cold_ready.is_none()))
            {
                self.contacts.entry(card.clone()).or_default().record(
                    instance.offer_key.as_ref(),
                    rented,
                    contact,
                    bound,
                );
            }
        }
        if !same {
            return;
        }
        self.record_recent_boot(&card, instance, start, rented);
        // The container has demonstrated it is running at first contact. A cloud
        // can accept a rental well before it begins charging for compute.
        let before_running = instance
            .contact_at
            .map(|at| at.max(rented).saturating_sub(start));
        let observe = |samples: &mut Starts| {
            samples.record(
                rented,
                elapsed,
                stopped_after,
                before_running,
                instance.failed,
            );
        };
        observe(&mut self.all);
        let machines = if recent { &mut self.machines } else { older };
        machines
            .entry(card)
            .or_default()
            .observe(instance.offer_key.as_ref(), observe);
    }

    pub(crate) fn take(
        &self,
        offers: &mut VecDeque<Offer>,
        aside: &[CloudKind],
        explore: bool,
        remaining: Option<u64>,
    ) -> Option<(Offer, &'static str)> {
        if offers.len() < 2 {
            return offers.pop_front().map(|o| (o, "only_offer"));
        }
        // Removing the choice leaves the cheapest remaining offer at the front on a retry.
        let (i, reason) = self.choice(offers, aside, explore, remaining);
        offers.remove(i).map(|o| (o, reason))
    }

    fn prediction<'a>(&'a self, index: usize, offer: &'a Offer) -> Peer<'a> {
        let host_id = offer.cooldown_key();
        let card_key = (
            offer.cloud,
            offer.gpu.clone(),
            offer.vram_gb,
            offer.trust.clone(),
        );
        let group = self.machines.get(&card_key);
        let card = group.map(|g| &g.all);
        let host = group.and_then(|g| g.hosts.get(&host_id));
        let contacts = self.contacts.get(&card_key);
        let retry_secs = self
            .all
            .timings
            .seconds
            .get(self.all.timings.seconds.len() / 2)
            .copied()
            .unwrap_or(0);
        let estimate = |s: &Starts| s.estimate(retry_secs);
        let measured = [host, card]
            .into_iter()
            .flatten()
            .find_map(|s| Some((s, estimate(s)?)));
        let evidence = measured.map(|(s, _)| s).or(card).or(host);
        Peer {
            index,
            offer,
            contact: contacts.and_then(|c| c.evidence(&host_id)),
            host_contact: contacts.and_then(|c| c.hosts.get(&host_id)),
            deadline: self
                .recent_boots
                .get(&card_key)
                .and_then(|c| c.host_or_group(&host_id, |s| s.trials() >= 5)),
            evidence,
            ready_secs: measured
                .map(|(_, secs)| secs)
                .or_else(|| estimate(&self.all))
                .unwrap_or(0),
            recent_measurement: measured
                .is_some_and(|(s, _)| s.last_observation >= self.refresh_before),
            frequently_failed: evidence.is_some_and(|s| {
                s.last_observation >= self.refresh_before && s.frequently_failed()
            }),
            last_cloud: self.clouds.get(&offer.cloud).copied().unwrap_or_default(),
            last_card: card.map_or(0, |s| s.last),
            last_host: host.map_or(0, |s| s.last),
        }
    }

    fn price_fit(&self, base: &Peer<'_>, candidate: &Peer<'_>) -> Option<PriceFit> {
        let a = base.offer;
        let b = candidate.offer;
        if b.hourly_usd.to_bits() == a.hourly_usd.to_bits()
            && b.fixed_usd.to_bits() == a.fixed_usd.to_bits()
        {
            return Some(PriceFit::SameQuote);
        }
        let horizon = self.service_secs?;
        let reference = base
            .evidence
            .filter(|s| s.last_observation >= self.refresh_before)?;
        let low = reference.timings.lower_quartile()?;
        let (billed_low, _) = reference.billed_quartiles();
        let hours = |s| Duration::from_secs(s).as_secs_f64() / 3600.0;
        // Only observed container runtime on the cheap machine can finance a higher quote.
        // Require savings for a short rental as well as for a full serving window.
        // A lower hourly rate cannot erase an entry fee before any tokens are served.
        let premium =
            (b.hourly_usd - a.hourly_usd).max(0.0) * hours(horizon) + (b.fixed_usd - a.fixed_usd);
        if let Some(high) = candidate
            .evidence
            .filter(|s| s.last_success >= self.refresh_before)
            .and_then(|s| s.timings.upper_quartile())
        {
            return (high.saturating_add(60.max(low / 4)) <= low
                && premium + b.hourly_usd * hours(high) <= a.hourly_usd * hours(billed_low))
            .then_some(PriceFit::RepaidByStartup);
        }
        // Two consistently poor probes are enough to pause this lane for a day.
        let needs_sample = candidate.evidence.is_none_or(|s| {
            s.last_observation < self.refresh_before
                || (s.timings.bounds.len() < 5
                    && (s.timings.bounds.len() < 2 || s.timings.bounds[0] < low)
                    && (s.failures < 2 || !s.timings.seconds.is_empty()))
        });
        (low >= 120
            && needs_sample
            && b.fixed_usd <= a.fixed_usd
            && b.hourly_usd <= a.hourly_usd * 1.10
            && premium <= a.hourly_usd * hours((billed_low / 4).min(120)))
        .then_some(PriceFit::Probe)
    }

    fn choice(
        &self,
        offers: &VecDeque<Offer>,
        aside: &[CloudKind],
        explore: bool,
        remaining: Option<u64>,
    ) -> (usize, &'static str) {
        let first = &offers[0];
        let peers: Vec<_> = offers
            .iter()
            .enumerate()
            .filter(|(_, o)| aside.contains(&o.cloud) == aside.contains(&first.cloud))
            .map(|(i, o)| self.prediction(i, o))
            .collect();
        let base = peers
            .iter()
            .filter(|p| {
                p.offer.hourly_usd.to_bits() == first.hourly_usd.to_bits()
                    && p.offer.fixed_usd.to_bits() == first.fixed_usd.to_bits()
            })
            .min_by_key(|p| (p.ready_secs, p.frequently_failed))
            .expect("front offer is eligible");
        let mut priced: Vec<_> = peers
            .iter()
            .filter_map(|p| Some((p, self.price_fit(base, p)?)))
            .collect();
        // If even the cheap cohort's lower quartile is five minutes, ordinary
        // demand can validate affordable alternatives before a winner is known.
        let recovering = base
            .evidence
            .and_then(|s| s.timings.lower_quartile())
            .is_some_and(|low| low >= 300)
            && priced.iter().any(|(_, fit)| *fit == PriceFit::Probe)
            && priced.iter().all(|(p, fit)| {
                *fit != PriceFit::RepaidByStartup
                    && (*fit != PriceFit::SameQuote || p.recent_measurement)
            });
        priced.retain(|(_, fit)| {
            if recovering {
                *fit == PriceFit::Probe
            } else {
                explore || *fit != PriceFit::Probe
            }
        });
        let fastest = priced.iter().map(|(p, _)| p.ready_secs).min().unwrap_or(0);
        let close = comparable_startup(fastest);
        let chosen = if explore || recovering {
            priced
                .iter()
                .filter(|(p, _)| !p.recent_measurement || p.ready_secs <= close)
                .min_by_key(|(p, _)| {
                    (
                        p.frequently_failed,
                        p.last_cloud,
                        p.last_card,
                        p.offer.vram_gb,
                        p.last_host,
                    )
                })
        } else {
            let tie = |p: &Peer<'_>| {
                (
                    p.frequently_failed,
                    p.offer.vram_gb,
                    p.last_cloud,
                    p.last_card,
                    p.last_host,
                )
            };
            priced
                .iter()
                .filter(|(p, _)| p.ready_secs <= close)
                .min_by(|(a, _), (b, _)| {
                    effective_price(a.offer)
                        .total_cmp(&effective_price(b.offer))
                        .then_with(|| tie(a).cmp(&tie(b)))
                })
        };
        let Some((chosen, fit)) = chosen else {
            return (0, "quoted_price");
        };
        if *fit == PriceFit::SameQuote {
            if !explore
                && let Some(index) =
                    remaining.and_then(|secs| deadline::prefer(chosen, &priced, secs))
            {
                return (index, "observed_deadline_readiness");
            }
            if let Some(index) = self.faster_image_contact(chosen, &priced, close, explore) {
                return (index, "observed_image_contact");
            }
            if !explore && let Some(index) = self.faster_equivalent_host(chosen, &priced, close) {
                return (index, "observed_host_contact");
            }
            if let Some(index) = faster_untried_host(chosen, &priced) {
                return (index, "reported_host_download");
            }
        }
        let reason = match fit {
            PriceFit::RepaidByStartup => "observed_startup_savings",
            PriceFit::Probe if recovering => "repeated_slow_starts",
            PriceFit::Probe => "price_exploration",
            PriceFit::SameQuote if explore => "equal_quote_exploration",
            PriceFit::SameQuote => "quoted_price",
        };
        (chosen.index, reason)
    }

    // Within the selected hardware and provider, a relisted physical machine
    // can have useful evidence before its own quartiles are available.
    fn faster_equivalent_host(
        &self,
        chosen: &Peer<'_>,
        priced: &[(&Peer<'_>, PriceFit)],
        close: u64,
    ) -> Option<usize> {
        let offer = chosen.offer;
        if chosen.recent_measurement || !crate::cloud::rents_hosts(offer.cloud) {
            return None;
        }
        let lower = chosen.contact?.timings.lower_quartile()?;
        priced
            .iter()
            .filter_map(|&(p, fit)| {
                if fit != PriceFit::SameQuote
                    || p.index == chosen.index
                    || p.frequently_failed
                    || p.ready_secs > close
                    || p.offer.host.is_none()
                    || !same_hardware(offer, p.offer)
                {
                    return None;
                }
                let high = p.host_contact?.recent_host_upper(self.now)?;
                (high.saturating_add(30.max(lower / 4)) <= lower
                    && chosen
                        .host_contact
                        .is_none_or(|c| !c.recheck(lower, high, self.now, false)))
                .then_some((high, p.last_host, p.index))
            })
            .min()
            .map(|(_, _, i)| i)
    }

    // Use only the part of another model's boot that precedes checkpoint preparation.
    // The existing policy decides the quote and which full-model estimates can compete.
    fn faster_image_contact(
        &self,
        chosen: &Peer<'_>,
        priced: &[(&Peer<'_>, PriceFit)],
        close: u64,
        explore: bool,
    ) -> Option<usize> {
        let contact = chosen.contact?;
        // Once this model has served a few times, exploratory launches can
        // measure its own loading time on an under-sampled alternative.
        if chosen.recent_measurement
            || (explore
                && self.all.median().is_some()
                && chosen.evidence.is_none_or(|s| s.timings.bounds.len() < 3))
        {
            return None;
        }
        let lower = contact.timings.lower_quartile()?;
        let faster = || {
            priced.iter().filter_map(|&(p, fit)| {
                if fit != PriceFit::SameQuote
                    || p.frequently_failed
                    || (p.ready_secs > close && (!explore || p.recent_measurement))
                {
                    return None;
                }
                let c = p.contact?;
                let high = c.upper()?;
                (high.saturating_add(30.max(lower / 4)) <= lower).then_some((p, high))
            })
        };
        let best = faster().map(|(_, high)| high).min()?;
        if contact.recheck(lower, best, self.now, explore) {
            return None;
        }
        faster()
            .filter(|(_, high)| *high <= best.saturating_add(5.max(best / 10)))
            .min_by_key(|(p, _)| (p.offer.vram_gb, p.last_cloud, p.last_card, p.last_host))
            .map(|(p, _)| p.index)
    }
}

#[cfg(test)]
mod tests;
