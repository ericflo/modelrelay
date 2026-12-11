//! `SaladCloud`: container groups on consumer GPUs, rented by GPU class.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::future::{BoxFuture, FutureExt, Shared, WeakShared};
use futures_util::stream::{FuturesUnordered, StreamExt};
use modelrelay_protocol::fleet_api::CloudKind;
use reqwest::Method;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use super::http::{Api, encode_script, num, text, valid_price};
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

type StockRead = BoxFuture<'static, Option<u32>>;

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
    stock_slots: Arc<Semaphore>,
    stock_reads: Mutex<HashMap<Arc<Value>, WeakShared<StockRead>>>,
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
            stock_slots: Arc::new(Semaphore::new(STOCK_CONCURRENCY)),
            stock_reads: Mutex::default(),
        }
    }

    fn containers_path(&self) -> String {
        format!(
            "/organizations/{}/projects/{}/containers",
            self.organization, self.project
        )
    }

    /// How many machines could take this request with any of the listed classes.
    fn stock(&self, classes: &[Offer], need: &Need) -> Shared<StockRead> {
        let body = Arc::new(json!({
            "gpu_classes": classes.iter().map(|offer| &offer.id).collect::<Vec<_>>(),
            "cpu": need.min_cpu_cores.clamp(1, MAX_CPU),
            "memory": need.min_ram_gb.clamp(1, MAX_RAM_GB) * 1024,
            "storage_amount": u64::from(need.disk_gb.clamp(1, MAX_DISK_GB)) << 30,
        }));
        // Join a matching read even while it waits for a permit. Only its
        // callers own the future, so the last cancellation also frees its slot.
        let mut pending = self
            .stock_reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(read) = pending.get(&body).and_then(WeakShared::upgrade)
            && read.peek().is_none()
        {
            return read;
        }
        pending.retain(|_, entry| entry.upgrade().is_some_and(|read| read.peek().is_none()));
        let api = Arc::clone(&self.api);
        let slots = Arc::clone(&self.stock_slots);
        let request = Arc::clone(&body);
        let path = format!(
            "/organizations/{}/availability/sce-gpu-availability",
            self.organization
        );
        let read = async move {
            let _slot = slots.acquire().await.ok()?;
            let reply = api.read(Method::POST, &path, Some(&request)).await.ok()?;
            num(&reply, "available_gpu_high")
                .filter(|count| (0.0..=f64::from(u32::MAX)).contains(count) && count.fract() == 0.0)
                .map(super::http::to_u32)
        }
        .boxed()
        .shared();
        if let Some(weak) = read.downgrade() {
            pending.insert(body, weak);
        }
        read
    }

    async fn check_classes(
        &self,
        classes: &[Offer],
        need: &Need,
        deadlines: StockDeadlines,
    ) -> Result<Vec<Offer>, CloudError> {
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
                Err(_) if cheapest_confirmed.is_finite() => {
                    tracing::debug!(
                        confirmed_hourly_usd = cheapest_confirmed,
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
        Ok(replies
            .into_iter()
            .filter_map(|(i, stock)| {
                let availability = match stock {
                    Some(0) => return None,
                    Some(free) => format!("{free} free"),
                    None => "unknown".to_string(),
                };
                Some(Offer {
                    availability: Some(availability),
                    ..classes[i].clone()
                })
            })
            .collect())
    }

    async fn find_stock(
        &self,
        sorted: &[Offer],
        need: &Need,
        deadlines: StockDeadlines,
    ) -> Result<Vec<Offer>, CloudError> {
        let (cheapest, rest) = sorted.split_at(sorted.len().min(STOCK_BATCH));
        let offers = self.check_classes(cheapest, need, deadlines).await?;
        if !offers.is_empty() || rest.is_empty() {
            return Ok(offers);
        }

        let mut ranges = vec![rest];
        while let Some(range) = ranges.pop() {
            if range.len() > STOCK_BATCH {
                match stock_before(deadlines.required, self.stock(range, need)).await? {
                    Some(0) => continue,
                    Some(_) => {
                        // The aggregate identifies no particular card. Inspect
                        // cheaper halves first and confirm individual quotes.
                        let (lower, higher) = range.split_at(range.len().div_ceil(2));
                        ranges.extend([higher, lower]);
                        continue;
                    }
                    // If a group lookup fails, use ordinary per-class checks.
                    None => {}
                }
            }
            for batch in range.chunks(STOCK_BATCH) {
                let offers = self.check_classes(batch, need, deadlines).await?;
                if !offers.is_empty() {
                    return Ok(offers);
                }
            }
        }
        Ok(Vec::new())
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
        let candidates = match deadlines.required {
            Some(until) => super::by_quote_deadline(until, read).await?,
            None => read.await?,
        };
        self.find_stock(&candidates, need, deadlines).await
    }

    async fn candidates(
        &self,
        need: &Need,
        gpu_models: Option<&[String]>,
        rank: Option<&RankCandidates<'_>>,
    ) -> Result<Vec<Offer>, CloudError> {
        // A Salad container holds one GPU and has fixed ceilings.
        if need.gpu_count != 1
            || need.min_cpu_cores > MAX_CPU
            || need.min_ram_gb > MAX_RAM_GB
            || need.disk_gb > MAX_DISK_GB
        {
            return Ok(Vec::new());
        }
        let body = self
            .api
            .get(&format!("/organizations/{}/gpu-classes", self.organization))
            .await?;
        let classes = body
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| CloudError::Decode("Salad GPU classes has no `items`".to_string()))?;

        let mut candidates = classes
            .iter()
            .filter_map(|class| {
                let id = text(class, "id")?;
                let (card, vram_gb) = parse_class_name(&text(class, "name")?)?;
                if card.to_ascii_uppercase().starts_with("AMD") || vram_gb < need.min_vram_gb {
                    return None;
                }
                let price = high_priority_price(class)?;
                (price <= need.max_hourly_usd).then(|| Offer {
                    cloud: CloudKind::Salad,
                    gpu: short_gpu(&card),
                    gpu_count: 1,
                    vram_gb,
                    cpu_cores: Some(need.min_cpu_cores.clamp(1, MAX_CPU)),
                    ram_gb: Some(need.min_ram_gb.clamp(1, MAX_RAM_GB)),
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
        Ok(candidates)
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
        let reply = match self
            .api
            .send_once(Method::POST, &self.containers_path(), Some(&body), None)
            .await
        {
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

    async fn rentals(&self) -> Result<Vec<Rental>, CloudError> {
        let body = self.api.get(&self.containers_path()).await?;
        let groups = body
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| CloudError::Decode("Salad containers has no `items`".to_string()))?;
        Ok(groups.iter().filter_map(group_to_rental).collect())
    }

    async fn end(&self, rental_id: &str, _aux: Option<&str>) -> Result<(), CloudError> {
        self.api
            .delete_idempotent(&format!("{}/{rental_id}", self.containers_path()))
            .await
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
}
