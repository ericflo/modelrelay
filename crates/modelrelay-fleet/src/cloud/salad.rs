//! `SaladCloud`: container groups on consumer GPUs, rented by GPU class.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream::{FuturesUnordered, StreamExt};
use modelrelay_protocol::fleet_api::CloudKind;
use reqwest::Method;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use super::http::{Api, PendingReads, SharedRead, encode_script, num, text, valid_price};
use super::{
    Account, BOOT_COMMAND, BOOT_ENV, Cloud, CloudCaps, CloudError, Launch, Need, Offer,
    RankCandidates, Rental, RentalState, caps_of, short_gpu,
};

/// The most a Salad container may ask for.
const MAX_CPU: u32 = 16;
const MAX_RAM_GB: u32 = 60;
const MAX_DISK_GB: u32 = 250;

/// Check this many cheap candidates individually before widening the search.
const STOCK_BATCH: usize = 6;
const STOCK_CONCURRENCY: usize = 3;

#[derive(Clone, Copy)]
struct StockDeadlines {
    required: Option<Instant>,
    pricier: Option<Instant>,
}

impl StockDeadlines {
    fn full(deadline: Option<Instant>) -> Self {
        Self {
            required: deadline,
            pricier: deadline,
        }
    }
}

async fn stock_before<F: Future>(
    deadline: Option<Instant>,
    read: F,
) -> Result<F::Output, CloudError> {
    match deadline {
        Some(until) => tokio::time::timeout_at(until, read).await.map_err(|_| {
            CloudError::IncompleteCatalog("Salad GPU availability did not answer in time".into())
        }),
        None => Ok(read.await),
    }
}

/// A `SaladCloud` organization and project.
#[derive(Debug)]
pub struct Salad {
    api: Arc<Api>,
    organization: String,
    project: String,
    class_catalog: PendingReads<(), Result<Arc<[Value]>, CloudError>>,
    stock_slots: Arc<Semaphore>,
    stock_reads: PendingReads<Arc<Value>, Option<u32>>,
}

impl Salad {
    /// A client for the API at `base` with `key`, renting into `project` of
    /// `organization`.
    #[must_use]
    pub fn new(
        client: reqwest::Client,
        base: &str,
        key: &str,
        organization: &str,
        project: &str,
    ) -> Self {
        Self {
            api: Arc::new(Api::new(
                client,
                CloudKind::Salad,
                base,
                "salad-api-key",
                key.to_string(),
            )),
            organization: organization.to_string(),
            project: project.to_string(),
            class_catalog: PendingReads::new(),
            stock_slots: Arc::new(Semaphore::new(STOCK_CONCURRENCY)),
            stock_reads: PendingReads::new(),
        }
    }

    fn containers_path(&self) -> String {
        format!(
            "/organizations/{}/projects/{}/containers",
            self.organization, self.project
        )
    }

    /// All requests using this client read the same organization's class prices.
    /// Each caller filters those rows and checks stock for its own resources.
    fn classes(&self) -> SharedRead<Result<Arc<[Value]>, CloudError>> {
        self.class_catalog.get_or_start((), |()| {
            let api = Arc::clone(&self.api);
            let path = format!("/organizations/{}/gpu-classes", self.organization);
            async move {
                let mut body = api.get(&path).await?;
                body.get_mut("items")
                    .and_then(Value::as_array_mut)
                    .map(|items| std::mem::take(items).into())
                    .ok_or_else(|| CloudError::Decode("Salad GPU classes has no `items`".into()))
            }
        })
    }

    /// How many machines could take this request with any of the listed classes.
    fn stock(&self, classes: &[Offer], need: &Need) -> SharedRead<Option<u32>> {
        let body = Arc::new(json!({
            "gpu_classes": classes.iter().map(|offer| &offer.id).collect::<Vec<_>>(),
            "cpu": need.min_cpu_cores.clamp(1, MAX_CPU),
            "memory": need.min_ram_gb.clamp(1, MAX_RAM_GB) * 1024,
            "storage_amount": u64::from(need.disk_gb.clamp(1, MAX_DISK_GB)) << 30,
        }));
        self.stock_reads.get_or_start(body, |request| {
            let api = Arc::clone(&self.api);
            let slots = Arc::clone(&self.stock_slots);
            let path = format!(
                "/organizations/{}/availability/sce-gpu-availability",
                self.organization
            );
            async move {
                let _slot = slots.acquire().await.ok()?;
                let reply = api.read(Method::POST, &path, Some(&request)).await.ok()?;
                num(&reply, "available_gpu_high")
                    .filter(|count| {
                        (0.0..=f64::from(u32::MAX)).contains(count) && count.fract() == 0.0
                    })
                    .map(super::http::to_u32)
            }
        })
    }

    /// Group counts can save individual reads. Reserve at least half the
    /// caller's remaining time for checking the classes if the count stalls.
    async fn group_stock(
        &self,
        classes: &[Offer],
        need: &Need,
        deadlines: StockDeadlines,
        budget: Duration,
    ) -> Option<u32> {
        let now = Instant::now();
        let mut until = now + budget.min(super::OPTIONAL_QUOTE_WAIT);
        if let Some(required) = deadlines.required {
            until = until.min(now + required.saturating_duration_since(now) / 2);
        }
        if let Some(optional) = deadlines.pricier {
            until = until.min(optional);
        }
        if until <= now {
            return None;
        }
        tokio::time::timeout_at(until, self.stock(classes, need))
            .await
            .ok()
            .flatten()
    }

    async fn check_classes(
        &self,
        classes: &[Offer],
        need: &Need,
        deadlines: StockDeadlines,
        offers: &mut Vec<Offer>,
    ) -> Result<(), CloudError> {
        let have_fallback = !offers.is_empty();
        let mut checks: FuturesUnordered<_> =
            classes
                .iter()
                .enumerate()
                .map(|(i, offer)| async move {
                    (i, self.stock(std::slice::from_ref(offer), need).await)
                })
                .collect();
        let mut replies = BTreeMap::new();
        let mut cheapest_confirmed = f64::INFINITY;
        while !checks.is_empty() {
            // Keep comparing every unresolved class that can match or beat
            // the cheapest confirmed price. Give pricier alternatives time
            // to join the comparison, including ones with fast boot history.
            let only_pricier = classes.iter().enumerate().all(|(i, offer)| {
                replies.contains_key(&i) || offer.hourly_usd > cheapest_confirmed
            });
            let until = if only_pricier {
                deadlines.pricier
            } else {
                deadlines.required
            };
            match stock_before(until, checks.select_next_some()).await {
                Ok((i, stock)) => {
                    if stock.is_some_and(|count| count > 0) {
                        cheapest_confirmed = cheapest_confirmed.min(classes[i].hourly_usd);
                    }
                    replies.insert(i, stock);
                }
                Err(_) if have_fallback || cheapest_confirmed.is_finite() => {
                    tracing::debug!(
                        confirmed_hourly_usd =
                            cheapest_confirmed.is_finite().then_some(cheapest_confirmed),
                        completed = replies.len(),
                        pending = checks.len(),
                        only_pricier,
                        "returning partial Salad stock results"
                    );
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        offers.extend(replies.into_iter().filter_map(|(i, stock)| {
            let availability = match stock {
                Some(0) => return None,
                Some(free) => format!("{free} free"),
                None if have_fallback => return None,
                None => "unknown".to_string(),
            };
            Some(Offer {
                availability: Some(availability),
                ..classes[i].clone()
            })
        }));
        Ok(())
    }

    async fn find_stock(
        &self,
        sorted: &[Offer],
        mut last_stocked_end: Option<usize>,
        need: &Need,
        deadlines: StockDeadlines,
    ) -> Result<Vec<Offer>, CloudError> {
        let first_end = sorted.len().min(STOCK_BATCH);
        let mut ranges = vec![first_end..sorted.len(), 0..first_end];
        let mut offers = Vec::new();
        let mut batch_time = super::OPTIONAL_QUOTE_WAIT;
        while let Some(range) = ranges.pop() {
            if range.len() > STOCK_BATCH && last_stocked_end != Some(range.end) {
                // Wait at most the observed cost of scanning this range in full.
                // It still contains the cheapest candidates, so individual checks
                // get the request deadline even after the premium quote window.
                let batches = u32::try_from(range.len().div_ceil(STOCK_BATCH)).unwrap_or(u32::MAX);
                let budget = batch_time.saturating_mul(batches);
                match self
                    .group_stock(
                        &sorted[range.clone()],
                        need,
                        StockDeadlines::full(deadlines.required),
                        budget,
                    )
                    .await
                {
                    Some(0) => continue,
                    Some(_) => last_stocked_end = Some(range.end),
                    None => {} // Fall back to individual checks.
                }
            }
            // Each range starts at the cheapest unchecked class. If it ends at the
            // last positive group's boundary, search its halves directly. Individual
            // replies still determine which classes enter the ranking.
            if range.len() > STOCK_BATCH && last_stocked_end == Some(range.end) {
                let mid = range.start + range.len().div_ceil(2);
                ranges.extend([mid..range.end, range.start..mid]);
                continue;
            }
            for start in (range.start..range.end).step_by(STOCK_BATCH) {
                let end = (start + STOCK_BATCH).min(range.end);
                let started = Instant::now();
                self.check_classes(&sorted[start..end], need, deadlines, &mut offers)
                    .await?;
                if let Some(cheapest) = offers.first() {
                    // A batch or bisection may split a price tier. Give placement the
                    // individually confirmed peers of its cheapest remaining quote.
                    let rest = &sorted[end..];
                    let tied = rest.partition_point(|o| o.hourly_usd <= cheapest.hourly_usd);
                    let until = deadlines
                        .pricier
                        .unwrap_or_else(|| Instant::now() + super::OPTIONAL_QUOTE_WAIT);
                    if tied > 0 && Instant::now() < until {
                        self.check_classes(
                            &rest[..tied],
                            need,
                            StockDeadlines::full(Some(until)),
                            &mut offers,
                        )
                        .await?;
                    }
                    return Ok(offers);
                }
                if end - start == STOCK_BATCH {
                    batch_time = started.elapsed();
                }
            }
        }
        Ok(offers)
    }
}

/// Splits `"RTX 4090 (24 GB)"` into the card and its memory.
fn parse_class_name(name: &str) -> Option<(String, u32)> {
    let (card, rest) = name.trim().rsplit_once('(')?;
    let gigabytes = rest
        .trim_end_matches(')')
        .trim()
        .strip_suffix("GB")?
        .trim()
        .parse()
        .ok()?;
    Some((card.trim().to_string(), gigabytes))
}

fn high_priority_price(class: &Value) -> Option<f64> {
    class
        .get("prices")?
        .as_array()?
        .iter()
        .find(|price| text(price, "priority").as_deref() == Some("high"))
        .and_then(|price| num(price, "price"))
        .filter(|price| valid_price(*price))
}

/// A catalog limit is a hint about where to check stock. The availability
/// request uses these same units and can still confirm a class above its limit.
fn exceeds_class_limits(class: &Value, need: &Need) -> bool {
    [
        ("max_vcpu", u64::from(need.min_cpu_cores.max(1))),
        ("max_ram", u64::from(need.min_ram_gb.max(1)) * 1024),
        ("max_storage", u64::from(need.disk_gb.max(1)) << 30),
    ]
    .into_iter()
    .any(|(key, requested)| {
        class[key]
            .as_u64()
            .is_some_and(|max| max > 0 && max < requested)
    })
}

fn group_state(group: &Value) -> (RentalState, String) {
    let current = group.get("current_state");
    let status = current
        .and_then(|state| text(state, "status"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let running = current
        .and_then(|state| state.get("instance_status_counts"))
        .and_then(|counts| num(counts, "running_count"))
        .unwrap_or(0.0);
    let state = match status.as_str() {
        "running" => RentalState::Running,
        "pending" | "deploying" | "preparing" => RentalState::Starting,
        "stopped" | "succeeded" | "failed" => RentalState::Stopped,
        _ if running > 0.0 => RentalState::Running,
        _ => RentalState::Unknown,
    };
    (state, status)
}

fn group_to_rental(group: &Value) -> Option<Rental> {
    // The group's `name` is what the API addresses it by, so it is the ID.
    let id = text(group, "name")?;
    let (state, status) = group_state(group);
    Some(Rental {
        name: text(group, "display_name").or_else(|| Some(id.clone())),
        id,
        state,
        status,
        hourly_usd: None,
        detail: group
            .get("current_state")
            .and_then(|state| text(state, "description")),
        aux: None,
    })
}

impl Salad {
    async fn available_offers(
        &self,
        need: &Need,
        gpu_models: Option<&[String]>,
        rank: Option<&RankCandidates<'_>>,
        deadlines: StockDeadlines,
    ) -> Result<Vec<Offer>, CloudError> {
        let read = self.candidates(need, gpu_models, rank);
        let (candidates, limited_prefix) = match deadlines.required {
            Some(until) => super::by_quote_deadline(until, read).await?,
            None => read.await?,
        };
        // More than one wave of cheap individual checks can be replaced by a
        // single live zero. Reserve time for the normal search if the group
        // check stalls, and never skip a class on the catalog hint alone.
        let mut remaining = candidates.as_slice();
        let mut last_stocked_end = None;
        if limited_prefix > STOCK_CONCURRENCY {
            let (limited, rest) = remaining.split_at(limited_prefix);
            match self
                .group_stock(limited, need, deadlines, super::OPTIONAL_QUOTE_WAIT)
                .await
            {
                Some(0) => remaining = rest,
                Some(_) => last_stocked_end = Some(limited_prefix),
                None => {}
            }
        }
        self.find_stock(remaining, last_stocked_end, need, deadlines)
            .await
    }

    async fn candidates(
        &self,
        need: &Need,
        gpu_models: Option<&[String]>,
        rank: Option<&RankCandidates<'_>>,
    ) -> Result<(Vec<Offer>, usize), CloudError> {
        // A Salad container holds one GPU and has fixed ceilings.
        if need.gpu_count != 1
            || need.min_cpu_cores > MAX_CPU
            || need.min_ram_gb > MAX_RAM_GB
            || need.disk_gb > MAX_DISK_GB
        {
            return Ok((Vec::new(), 0));
        }
        let classes = self.classes().await?;

        let mut limited_classes = HashSet::new();
        let mut candidates = classes
            .iter()
            .filter_map(|class| {
                let id = text(class, "id")?;
                let (card, vram_gb) = parse_class_name(&text(class, "name")?)?;
                if card.to_ascii_uppercase().starts_with("AMD") || vram_gb < need.min_vram_gb {
                    return None;
                }
                let price = high_priority_price(class)?;
                if exceeds_class_limits(class, need) {
                    limited_classes.insert(id.clone());
                }
                (price <= need.max_hourly_usd).then(|| Offer {
                    cloud: CloudKind::Salad,
                    gpu: short_gpu(&card),
                    gpu_count: 1,
                    host_gpu_count: None,
                    vram_gb,
                    cpu_cores: Some(need.min_cpu_cores.clamp(1, MAX_CPU)),
                    ram_gb: Some(need.min_ram_gb.clamp(1, MAX_RAM_GB)),
                    download_mbps: None,
                    hourly_usd: price,
                    fixed_usd: 0.0,
                    region: None,
                    trust: text(class, "gpu_class_type").or_else(|| Some("community".to_string())),
                    availability: None,
                    host: Some(id.clone()),
                    ask: Some(price),
                    max_hours: None,
                    id,
                })
            })
            .filter(|offer| {
                gpu_models
                    .is_none_or(|models| super::rank::unfit_reason(offer, need, models).is_none())
            })
            .collect::<Vec<_>>();
        if let Some(rank) = rank {
            candidates = rank(candidates).await;
        } else {
            candidates.sort_by(|a, b| a.hourly_usd.total_cmp(&b.hourly_usd));
        }
        let limited_prefix = candidates
            .iter()
            .take_while(|offer| limited_classes.contains(&offer.id))
            .count();
        Ok((candidates, limited_prefix))
    }
}

#[async_trait]
impl Cloud for Salad {
    fn kind(&self) -> CloudKind {
        CloudKind::Salad
    }

    fn caps(&self) -> CloudCaps {
        caps_of(CloudKind::Salad)
    }

    fn discard_offer_reads_before(&self, since: tokio::time::Instant) {
        self.class_catalog.discard_before(since);
        self.stock_reads.discard_before(since);
    }

    async fn offers(&self, need: &Need) -> Result<Vec<Offer>, CloudError> {
        self.available_offers(need, None, None, StockDeadlines::full(None))
            .await
    }

    async fn offers_for_model(
        &self,
        need: &Need,
        gpu_models: &[String],
    ) -> Result<Vec<Offer>, CloudError> {
        self.available_offers(need, Some(gpu_models), None, StockDeadlines::full(None))
            .await
    }

    async fn offers_until(
        &self,
        need: &Need,
        gpu_models: &[String],
        deadline: Instant,
    ) -> Result<Vec<Offer>, CloudError> {
        self.available_offers(
            need,
            Some(gpu_models),
            None,
            StockDeadlines::full(Some(deadline)),
        )
        .await
    }

    async fn placement_offers(
        &self,
        need: &Need,
        gpu_models: &[String],
        deadline: Instant,
        rank: &RankCandidates<'_>,
    ) -> Result<Vec<Offer>, CloudError> {
        self.available_offers(
            need,
            Some(gpu_models),
            Some(rank),
            StockDeadlines::full(Some(deadline)),
        )
        .await
    }

    async fn launch_offers(
        &self,
        need: &Need,
        gpu_models: &[String],
        deadline: Instant,
        rank: &RankCandidates<'_>,
    ) -> Result<Vec<Offer>, CloudError> {
        let deadlines = StockDeadlines {
            required: Some(deadline),
            pricier: Some(deadline.min(Instant::now() + super::OPTIONAL_QUOTE_WAIT)),
        };
        self.available_offers(need, Some(gpu_models), Some(rank), deadlines)
            .await
    }

    async fn rent(&self, offer: &Offer, launch: &Launch) -> Result<Rental, CloudError> {
        let mut environment = serde_json::Map::new();
        for (key, value) in &launch.env {
            environment.insert(key.clone(), Value::String(value.clone()));
        }
        environment.insert(
            BOOT_ENV.to_string(),
            Value::String(encode_script(&launch.script)),
        );
        let body = json!({
            "name": launch.name,
            "display_name": launch.name,
            "replicas": 1,
            "autostart_policy": true,
            "restart_policy": "never",
            "container": {
                "image": launch.image,
                // Overrides both ENTRYPOINT and CMD of the image.
                "command": ["bash", "-c", BOOT_COMMAND],
                "environment_variables": environment,
                "priority": "high",
                "resources": {
                    "cpu": launch.need.min_cpu_cores.clamp(1, MAX_CPU),
                    "memory": launch.need.min_ram_gb.clamp(1, MAX_RAM_GB) * 1024,
                    "gpu_classes": [offer.id],
                    "storage_amount": u64::from(launch.need.disk_gb.clamp(1, MAX_DISK_GB)) << 30,
                },
            },
        });
        let started = |status: &str| Rental {
            id: launch.name.clone(),
            name: Some(launch.name.clone()),
            state: RentalState::Starting,
            status: status.to_string(),
            hourly_usd: Some(offer.hourly_usd),
            detail: None,
            aux: None,
        };
        let lookup = format!("{}/{}", self.containers_path(), launch.name);
        let result = self
            .api
            .send_once(Method::POST, &self.containers_path(), Some(&body), None)
            .await;
        self.class_catalog.clear();
        self.stock_reads.clear();
        let reply = match result {
            Ok(reply) => reply,
            Err(failure) if failure.not_sent => {
                return Err(CloudError::Rejected(failure.detail));
            }
            Err(failure) => {
                return match self.api.read_raw(Method::GET, &lookup, None).await {
                    Ok(found) if found.ok() => Ok(started("pending")),
                    Ok(found) if found.status == 404 => Err(CloudError::Rejected(failure.detail)),
                    _ => Err(CloudError::Ambiguous(failure.detail)),
                };
            }
        };

        let detail = reply.detail();
        match reply.status {
            200..=299 => Ok(started("pending")),
            401 | 403 => Err(CloudError::Auth(detail)),
            408 | 500..=599 => match self.api.read_raw(Method::GET, &lookup, None).await {
                Ok(found) if found.ok() => Ok(started("pending")),
                Ok(found) if found.status == 404 => Err(CloudError::Rejected(detail)),
                _ => Err(CloudError::Ambiguous(detail)),
            },
            _ => Err(CloudError::Rejected(detail)),
        }
    }

    async fn reimage(
        &self,
        rental_id: &str,
        _aux: Option<&str>,
        launch: &Launch,
    ) -> Result<Rental, CloudError> {
        let mut environment = serde_json::Map::new();
        for (key, value) in &launch.env {
            environment.insert(key.clone(), Value::String(value.clone()));
        }
        environment.insert(
            BOOT_ENV.to_string(),
            Value::String(encode_script(&launch.script)),
        );
        let body = json!({
            "container": {
                "image": launch.image,
                "command": ["bash", "-c", BOOT_COMMAND],
                "environment_variables": environment,
            },
        });
        let path = format!("{}/{rental_id}", self.containers_path());
        let reply = match self
            .api
            .send_once(
                Method::PATCH,
                &path,
                Some(&body),
                Some(("content-type", "application/merge-patch+json")),
            )
            .await
        {
            Ok(reply) => reply,
            Err(failure) if failure.not_sent => return Err(CloudError::Rejected(failure.detail)),
            Err(failure) => return Err(CloudError::Ambiguous(failure.detail)),
        };
        let detail = reply.detail();
        match reply.status {
            200..=299 => {
                let rental = group_to_rental(&reply.json).unwrap_or_else(|| Rental {
                    id: rental_id.to_string(),
                    name: Some(launch.name.clone()),
                    state: RentalState::Starting,
                    status: "deploying".to_string(),
                    hourly_usd: None,
                    detail: None,
                    aux: None,
                });
                Ok(Rental {
                    id: rental_id.to_string(),
                    state: RentalState::Starting,
                    ..rental
                })
            }
            401 | 403 => Err(CloudError::Auth(detail)),
            404 => Err(CloudError::NoRoom(detail)),
            408 | 500..=599 => Err(CloudError::Ambiguous(detail)),
            _ => Err(CloudError::Rejected(detail)),
        }
    }

    async fn rentals(&self) -> Result<Vec<Rental>, CloudError> {
        let body = self.api.get(&self.containers_path()).await?;
        let groups = body
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| CloudError::Decode("Salad containers has no `items`".to_string()))?;
        Ok(groups.iter().filter_map(group_to_rental).collect())
    }

    async fn end(&self, rental_id: &str, _aux: Option<&str>) -> Result<(), CloudError> {
        let result = self
            .api
            .delete_idempotent(&format!("{}/{rental_id}", self.containers_path()))
            .await;
        self.class_catalog.clear();
        self.stock_reads.clear();
        result
    }

    async fn check(&self) -> Result<Account, CloudError> {
        let quotas = self
            .api
            .read_raw(
                Method::GET,
                &format!("/organizations/{}/quotas", self.organization),
                None,
            )
            .await?;
        if quotas.status == 404 {
            return Err(CloudError::Rejected(format!(
                "organization `{}` was not found",
                self.organization
            )));
        }
        if !quotas.ok() {
            return Err(quotas.into_error());
        }
        // There is no "get project" call; listing its containers is the check.
        let listing = self
            .api
            .read_raw(Method::GET, &self.containers_path(), None)
            .await?;
        if listing.status == 404 {
            return Err(CloudError::Rejected(format!(
                "project `{}` was not found in `{}`",
                self.project, self.organization
            )));
        }
        if !listing.ok() {
            return Err(listing.into_error());
        }
        Ok(Account {
            balance_usd: None,
            note: "Key, organization and project accepted. SaladCloud does not report a balance."
                .to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_names_split_into_card_and_memory() {
        assert_eq!(
            parse_class_name("RTX 4090 (24 GB)"),
            Some(("RTX 4090".to_string(), 24))
        );
        assert_eq!(
            parse_class_name("RTX A5000 (24GB)"),
            Some(("RTX A5000".to_string(), 24))
        );
        assert_eq!(parse_class_name("Mystery card"), None);
    }

    #[test]
    fn price_is_read_from_the_high_priority_string() {
        let class = json!({"prices": [
            {"priority": "batch", "price": "0.10"},
            {"priority": "high", "price": "0.45"}
        ]});
        assert_eq!(high_priority_price(&class), Some(0.45));
        assert_eq!(high_priority_price(&json!({"prices": []})), None);
    }

    #[test]
    fn group_states_cover_salad_words() {
        let state = |json: Value| group_state(&json).0;
        assert_eq!(
            state(json!({"current_state": {"status": "running"}})),
            RentalState::Running
        );
        assert_eq!(
            state(json!({"current_state": {"status": "deploying"}})),
            RentalState::Starting
        );
        assert_eq!(
            state(json!({"current_state": {"status": "failed"}})),
            RentalState::Stopped
        );
        assert_eq!(state(json!({})), RentalState::Unknown);
    }

    #[tokio::test]
    async fn reimage_sends_merge_patch_to_container_group() {
        use axum::{Json, Router, http::HeaderMap, routing::patch};
        use std::sync::{Arc, Mutex};

        let captured = Arc::new(Mutex::new(None::<(Vec<String>, Value)>));
        let captured_clone = Arc::clone(&captured);
        let api = Router::new().route(
            "/organizations/acme/projects/prod/containers/mr-1",
            patch(move |headers: HeaderMap, body: axum::body::Bytes| {
                let content_types = headers
                    .get_all("content-type")
                    .iter()
                    .filter_map(|v| v.to_str().ok().map(str::to_string))
                    .collect::<Vec<_>>();
                let parsed: Value = serde_json::from_slice(&body).expect("json");
                *captured_clone.lock().unwrap() = Some((content_types, parsed));
                async {
                    Json(json!({
                        "name": "mr-1",
                        "display_name": "mr-1",
                        "current_state": { "status": "deploying" }
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });

        let client = Salad::new(reqwest::Client::new(), &base, "key", "acme", "prod");
        let launch = Launch {
            name: "mr-1".into(),
            image: "ghcr.io/ggml-org/llama.cpp:server-cuda".into(),
            script: "echo hi".into(),
            env: BTreeMap::new(),
            need: Need {
                gpu_count: 1,
                min_vram_gb: 24,
                min_cpu_cores: 4,
                min_ram_gb: 16,
                disk_gb: 80,
                max_hourly_usd: 2.0,
                min_driver_cuda: None,
                min_cuda_version: None,
            },
        };
        let rental = client
            .reimage("mr-1", None, &launch)
            .await
            .expect("reimage");
        assert_eq!(rental.id, "mr-1");
        assert_eq!(rental.state, RentalState::Starting);
        let (content_types, body) = captured.lock().unwrap().clone().expect("captured");
        assert_eq!(content_types, vec!["application/merge-patch+json"]);
        assert_eq!(
            body["container"]["image"],
            "ghcr.io/ggml-org/llama.cpp:server-cuda"
        );
        assert_eq!(
            body["container"]["command"],
            json!(["bash", "-c", BOOT_COMMAND])
        );
        assert!(
            body["container"]["environment_variables"][BOOT_ENV]
                .as_str()
                .is_some()
        );
        server.abort();
    }
}
