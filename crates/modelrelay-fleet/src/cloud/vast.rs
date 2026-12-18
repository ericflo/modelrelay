//! Vast.ai: a marketplace of individual machines, each rented by its ask.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::time::{Instant, timeout_at};

use async_trait::async_trait;
use modelrelay_protocol::fleet_api::CloudKind;
use reqwest::Method;
use serde_json::{Value, json};

use super::http::{Api, PendingReads, SharedRead, encode_query, num, text, to_u32, valid_price};
use super::rank::{BLOCKED_REGIONS, gpu_name_reason, unfit_reason};
use super::{
    Account, Cloud, CloudCaps, CloudError, Launch, Need, Offer, RankCandidates, Rental,
    RentalState, caps_of, short_gpu,
};

/// Vast caps the `onstart` script at 4048 characters.
const ONSTART_LIMIT: usize = 4048;

/// Gigabytes of download priced into an offer's one-time cost: the image and
/// the weights, roughly.
const ESTIMATED_DOWNLOAD_GB: f64 = 20.0;

/// Number of price-sorted asks requested in a market search.
const SEARCH_LIMIT: usize = 200;

/// Vast lists instances a page at a time, and never more than this many.
const LIST_PAGE: usize = 25;

/// More pages than a listing should ever take. A listing that runs past it
/// is refused, not taken as complete.
const MAX_LIST_PAGES: usize = 80;

/// The columns a rental is read from; the rest of an instance is not sent.
const LIST_COLUMNS: &str =
    r#"["id","label","actual_status","intended_status","cur_state","status_msg","dph_total"]"#;

/// A Vast.ai account.
#[derive(Debug)]
pub struct Vast {
    api: Arc<Api>,
    pages: PendingReads<Arc<Value>, Result<Arc<[Value]>, CloudError>>,
    // Only GPU names survive a completed search.
    gpu_names: Arc<Mutex<BTreeSet<String>>>,
}

impl Vast {
    /// A client for the console at `base` with `key`.
    #[must_use]
    pub fn new(client: reqwest::Client, base: &str, key: &str) -> Self {
        Self {
            api: Arc::new(Api::new(
                client,
                CloudKind::Vast,
                base,
                "authorization",
                format!("Bearer {key}"),
            )),
            pages: PendingReads::new(),
            gpu_names: Arc::default(),
        }
    }

    fn excluded_names(&self, wanted: &[String]) -> Vec<String> {
        self.gpu_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|name| gpu_name_reason(&short_gpu(name), wanted).is_some())
            .cloned()
            .collect()
    }

    fn search(
        &self,
        need: &Need,
        excluded: &[String],
        skip_asks: Option<(&str, &[u64])>,
        limit: usize,
        filter_regions: bool,
    ) -> SharedRead<Result<Arc<[Value]>, CloudError>> {
        let mut filters = query(need);
        filters["limit"] = json!(limit);
        if filter_regions {
            filters["geolocation"] = json!({"notin": BLOCKED_REGIONS});
        }
        if !excluded.is_empty() {
            filters["gpu_name"] = json!({"notin": excluded});
        }
        if let Some((field, ids)) = skip_asks {
            filters[field] = json!({"notin": ids});
        }
        self.pages.get_or_start(Arc::new(filters), |request| {
            let api = Arc::clone(&self.api);
            let gpu_names = Arc::clone(&self.gpu_names);
            async move {
                let mut body = api
                    .read(Method::POST, "/api/v0/bundles/", Some(&request))
                    .await?;
                if let Some(error) = envelope_error(&body) {
                    return Err(CloudError::Api {
                        status: 200,
                        detail: error,
                    });
                }
                let asks = body
                    .get_mut("offers")
                    .and_then(Value::as_array_mut)
                    .ok_or_else(|| {
                        CloudError::Decode("Vast.ai search has no `offers`".to_string())
                    })?;
                let mut names = gpu_names
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for name in asks.iter().filter_map(|ask| ask["gpu_name"].as_str()) {
                    if !name.is_empty() && !names.contains(name) {
                        names.insert(name.to_owned());
                    }
                }
                Ok(std::mem::take(asks).into())
            }
        })
    }

    async fn first_page(
        &self,
        need: &Need,
        excluded: &[String],
        filter_regions: &mut bool,
    ) -> Result<Arc<[Value]>, CloudError> {
        match self
            .search(need, excluded, None, SEARCH_LIMIT, *filter_regions)
            .await
        {
            Err(error) if *filter_regions && refused_region_filter(&error, excluded.is_empty()) => {
                // Keep a supported GPU-name filter if only the region predicate was refused.
                *filter_regions = false;
                self.search(need, excluded, None, SEARCH_LIMIT, false).await
            }
            result => result,
        }
    }

    async fn model_offers(
        &self,
        need: &Need,
        wanted: &[String],
        rank: Option<&RankCandidates<'_>>,
        optional_until: Instant,
    ) -> Result<Vec<Offer>, CloudError> {
        let matching = |rows: &[Value]| {
            rows.iter()
                .filter_map(|ask| offer_from(ask, need))
                .filter(|offer| unfit_reason(offer, need, wanted).is_none())
                .collect::<Vec<_>>()
        };
        let excluded = self.excluded_names(wanted);
        let mut filter_regions = true;
        let (first, expanded) = match self.first_page(need, &excluded, &mut filter_regions).await {
            Err(error) if !excluded.is_empty() && refused_filter(&error) => (
                self.first_page(need, &[], &mut filter_regions).await?,
                Vec::new(),
            ),
            result => (result?, self.excluded_names(wanted)),
        };
        let mut offers = matching(&first);
        let full = first.len() >= SEARCH_LIMIT;
        let matching_count = offers.len();
        if !offers.is_empty()
            && let Some(rank) = rank
        {
            offers = rank(offers).await;
        }
        // A short sample can still hide stock. Probe when local exclusions
        // removed every option or consumed a full rental attempt budget.
        let removed = matching_count.saturating_sub(offers.len());
        let depleted = removed > 0 && (offers.is_empty() || removed >= super::RENT_ATTEMPTS);
        let check_asks = full || depleted;
        let new_names: HashSet<_> = expanded
            .iter()
            .filter(|name| excluded.binary_search(name).is_err())
            .map(String::as_str)
            .collect();
        if !check_asks && new_names.is_empty() {
            return Ok(offers);
        }
        let representatives = representative_asks(&offers, &first);
        let sparse = representatives.len() < super::RENT_ATTEMPTS;
        if !offers.is_empty()
            && (!sparse || (!check_asks && wanted.is_empty()) || Instant::now() >= optional_until)
        {
            return Ok(offers);
        }

        // Keep one live ask per eligible host in the query so it can be repriced.
        // Skip only observed listing IDs. New asks on those machines can still fit.
        let skip_asks: Vec<u64> = if check_asks {
            first
                .iter()
                .filter(|row| !new_names.contains(row["gpu_name"].as_str().unwrap_or_default()))
                .filter_map(|row| text(row, "id"))
                .filter(|id| !representatives.contains(id.as_str()))
                .filter_map(|id| id.parse().ok())
                .collect()
        } else {
            Vec::new()
        };
        if new_names.is_empty() && skip_asks.is_empty() {
            return Ok(offers);
        }
        tracing::debug!(
            page_size = first.len(),
            removed_by_placement = removed,
            eligible_hosts = representatives.len(),
            skipped_asks = skip_asks.len(),
            "refining Vast offer search"
        );
        let refine = self.refined_page(need, &expanded, &first, &skip_asks, filter_regions);
        // A speculative second read on a short page gets the optional lookup
        // budget even if this provider has no surviving quote.
        let optional_probe = !full && depleted && new_names.is_empty();
        let next = if offers.is_empty() && !optional_probe {
            refine.await
        } else if let Ok(result) = timeout_at(optional_until, refine).await {
            result
        } else {
            return Ok(offers);
        };
        match next {
            Ok(more) => {
                let refreshed: HashSet<_> = more.iter().filter_map(|ask| text(ask, "id")).collect();
                offers.retain(|o| !refreshed.contains(&o.id));
                offers.extend(matching(&more));
                if let Some(rank) = rank {
                    offers = rank(offers).await;
                }
            }
            Err(error @ CloudError::Auth(_)) => return Err(error),
            Err(error) if offers.is_empty() && !optional_probe && !refused_filter(&error) => {
                return Err(error);
            }
            Err(_) => {}
        }
        Ok(offers)
    }

    async fn refined_page(
        &self,
        need: &Need,
        excluded: &[String],
        rows: &[Value],
        skip_asks: &[u64],
        filter_regions: bool,
    ) -> Result<Arc<[Value]>, CloudError> {
        let read = |field: Option<&str>, limit| {
            self.search(
                need,
                excluded,
                field.map(|key| (key, skip_asks)),
                limit,
                filter_regions,
            )
        };
        if skip_asks.is_empty() {
            return read(None, SEARCH_LIMIT).await;
        }

        // Vast can accept an id filter and still return the same asks. Use
        // the contract field when the inventory confirms it names those asks.
        let contract_ids_match = rows.iter().all(|row| {
            row.get("ask_contract_id")
                .is_some_and(|id| !id.is_null() && Some(id) == row.get("id"))
        });
        if contract_ids_match {
            let result = read(Some("ask_contract_id"), SEARCH_LIMIT).await;
            if !result.as_ref().is_err_and(refused_filter) {
                return result;
            }
        }
        let result = read(Some("id"), SEARCH_LIMIT).await;
        if result.as_ref().is_err_and(refused_filter) {
            return read(None, 2 * SEARCH_LIMIT).await;
        }
        result
    }

    async fn find_by_label(&self, label: &str) -> Result<Option<Rental>, CloudError> {
        let mut matches = self
            .rentals()
            .await?
            .into_iter()
            .filter(|rental| {
                rental.name.as_deref() == Some(label)
                    && matches!(rental.state, RentalState::Starting | RentalState::Running)
            })
            .collect::<Vec<_>>();
        if matches.len() == 1 {
            Ok(matches.pop())
        } else {
            Ok(None)
        }
    }
}

// Keep the first ranked ask per machine. For an ask without a machine ID,
// its seller can establish diversity on a crowded page, but cannot identify
// which machine was rented. Several asks from one seller may be one machine.
fn representative_asks<'a>(offers: &'a [Offer], rows: &[Value]) -> HashSet<&'a str> {
    let mut machines = HashSet::new();
    let mut representatives = HashSet::new();
    for offer in offers {
        if offer.host.as_ref().is_some_and(|id| machines.insert(id)) {
            representatives.insert(offer.id.as_str());
        }
    }
    if offers.iter().all(|offer| offer.host.is_some()) {
        return representatives;
    }
    let sellers: HashMap<_, _> = rows
        .iter()
        .filter_map(|row| Some((text(row, "id")?, text(row, "host_id")?)))
        .collect();
    let mut represented: HashSet<_> = offers
        .iter()
        .filter(|o| o.host.is_some())
        .filter_map(|o| sellers.get(&o.id))
        .collect();
    for offer in offers.iter().filter(|o| o.host.is_none()) {
        // With neither identity, retain the independent ask for repricing.
        if sellers
            .get(&offer.id)
            .is_none_or(|id| represented.insert(id))
        {
            representatives.insert(offer.id.as_str());
        }
    }
    representatives
}

/// One page of the account's instances, after the cursor `after` if any.
/// (`/api/v0/instances/` answers 410 and names this as its replacement.)
/// The trailing slash is required; without it Vast answers 301.
fn list_path(after: Option<&str>) -> String {
    let mut path = format!(
        "/api/v1/instances/?limit={LIST_PAGE}&select_cols={}",
        encode_query(LIST_COLUMNS)
    );
    if let Some(cursor) = after {
        path.push_str("&after_token=");
        path.push_str(&encode_query(cursor));
    }
    path
}

/// Vast answers some failures with HTTP 200 and `success: false`.
fn envelope_error(json: &Value) -> Option<String> {
    if json.get("success").and_then(Value::as_bool) == Some(false) {
        return Some(
            text(json, "msg")
                .or_else(|| text(json, "error"))
                .unwrap_or_else(|| "Vast.ai reported failure".to_string()),
        );
    }
    match json.get("error") {
        Some(Value::String(error)) if !error.is_empty() => {
            Some(text(json, "msg").map_or_else(|| error.clone(), |msg| format!("{error}: {msg}")))
        }
        _ => None,
    }
}

fn refused_filter(error: &CloudError) -> bool {
    match error {
        CloudError::Api {
            status: 400 | 422, ..
        } => true,
        CloudError::Api {
            status: 200,
            detail,
        } => {
            let detail = detail.to_ascii_lowercase();
            detail.contains("gpu_name")
                || detail.contains("notin")
                || detail.contains("id filter")
                || detail.contains("ask_contract_id")
                || detail.contains("geolocation")
        }
        _ => false,
    }
}

fn refused_region_filter(error: &CloudError, regions_only: bool) -> bool {
    // With multiple optional filters, a generic refusal first falls back to the
    // existing lookup without GPU-name exclusions.
    let CloudError::Api { detail, .. } = error else {
        return false;
    };
    refused_filter(error) && (regions_only || detail.to_ascii_lowercase().contains("geolocation"))
}

/// The CPU the fleet's machines have, in Vast.ai's word for x86-64.
/// Everything the fleet sends to a machine is built for it: the worker
/// binary, and the servers its runtimes start. Vast.ai also lists ARM
/// machines (the GB10), and an image built for both starts there, only to
/// find no worker it can run.
const CPU_ARCH: &str = "amd64";

/// The newest CUDA a host's NVIDIA driver supports, as Vast.ai lists it for
/// every machine: a number such as `12.6` or `13.2`.
const DRIVER_CUDA: &str = "cuda_max_good";

fn query(need: &Need) -> Value {
    let mut query = json!({
        "type": "ondemand",
        "order": [["dph_total", "asc"]],
        "verified": {"eq": true},
        "rentable": {"eq": true},
        "rented": {"eq": false},
        "external": {"eq": false},
        "num_gpus": {"eq": need.gpu_count},
        "gpu_arch": {"eq": "nvidia"},
        "cpu_arch": {"eq": CPU_ARCH},
        "reliability": {"gte": 0.97},
        "inet_down": {"gte": 100},
        "duration": {"gte": 3 * 3600},
        "gpu_ram": {"gte": u64::from(need.min_vram_gb) * 1000},
        "cpu_cores_effective": {"gte": need.min_cpu_cores},
        "cpu_ram": {"gte": u64::from(need.min_ram_gb) * 1000},
        "disk_space": {"gte": need.disk_gb},
        "allocated_storage": need.disk_gb,
    });
    if need.max_hourly_usd.is_finite()
        && let Some(map) = query.as_object_mut()
    {
        map.insert("dph_total".to_string(), json!({"lte": need.max_hourly_usd}));
    }
    if let Some((major, minor)) = need.effective_min_cuda()
        && let Some(map) = query.as_object_mut()
    {
        let floor = f64::from(major) + f64::from(minor) / 10.0;
        map.insert(DRIVER_CUDA.to_string(), json!({"gte": floor}));
    }
    query
}

fn offer_from(ask: &Value, need: &Need) -> Option<Offer> {
    let id = text(ask, "id")?;
    // The search asks for this CPU already. A listing that names another is
    // not one to rent, whatever the search let through.
    if text(ask, "cpu_arch").is_some_and(|arch| !arch.eq_ignore_ascii_case(CPU_ARCH)) {
        return None;
    }
    // Likewise the driver, where the model's server needs a newer one than
    // some hosts have.
    if let Some((major, minor)) = need.effective_min_cuda() {
        let floor = f64::from(major) + f64::from(minor) / 10.0;
        if num(ask, DRIVER_CUDA).is_some_and(|cuda| cuda + 1e-6 < floor) {
            return None;
        }
    }
    let hourly = num(ask, "dph_total").filter(|price| valid_price(*price))?;
    // `storage_cost` is dollars a GB a month. `dph_total` already counts the
    // disk asked for; the floor guards against listings that leave it out.
    let with_disk = num(ask, "dph_base").unwrap_or(0.0)
        + f64::from(need.disk_gb) * num(ask, "storage_cost").unwrap_or(0.0) / 720.0;
    let country = text(ask, "geolocation").and_then(|place| {
        place
            .rsplit(',')
            .next()
            .map(|code| code.trim().to_ascii_uppercase())
            .filter(|code| !code.is_empty())
    });
    let datacenter = num(ask, "hosting_type").is_some_and(|kind| (kind - 1.0).abs() < 0.5);
    Some(Offer {
        cloud: CloudKind::Vast,
        gpu: short_gpu(&text(ask, "gpu_name").unwrap_or_default()),
        gpu_count: to_u32(num(ask, "num_gpus").unwrap_or(1.0)).max(1),
        host_gpu_count: None,
        vram_gb: to_u32(num(ask, "gpu_ram").unwrap_or(0.0) / 1024.0),
        cpu_cores: num(ask, "cpu_cores_effective").map(to_u32),
        ram_gb: num(ask, "cpu_ram").map(|megabytes| to_u32(megabytes / 1024.0)),
        download_mbps: num(ask, "inet_down").map(to_u32).filter(|&rate| rate > 0),
        hourly_usd: hourly.max(with_disk),
        fixed_usd: ESTIMATED_DOWNLOAD_GB * num(ask, "inet_down_cost").unwrap_or(0.0).max(0.0),
        region: country,
        trust: Some(if datacenter { "datacenter" } else { "verified" }.to_string()),
        availability: None,
        host: text(ask, "machine_id"),
        ask: Some(hourly),
        max_hours: None,
        id,
    })
}

fn instance_state(instance: &Value) -> (RentalState, String) {
    let actual = text(instance, "actual_status")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let intended = text(instance, "intended_status")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let current = text(instance, "cur_state")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let state = match actual.as_str() {
        "running" => RentalState::Running,
        "destroyed" | "deleted" => RentalState::Gone,
        "exited" | "offline" | "stopped" => RentalState::Stopped,
        _ if intended == "stopped" || current == "stopped" => RentalState::Stopped,
        "" | "loading" | "created" | "creating" | "scheduling" | "starting" => {
            RentalState::Starting
        }
        _ => RentalState::Unknown,
    };
    (state, actual)
}

fn instance_to_rental(instance: &Value) -> Option<Rental> {
    let id = text(instance, "id")?;
    let (state, status) = instance_state(instance);
    Some(Rental {
        id,
        name: text(instance, "label"),
        state,
        status,
        hourly_usd: num(instance, "dph_total").filter(|price| valid_price(*price)),
        detail: text(instance, "status_msg"),
        aux: None,
    })
}

#[async_trait]
impl Cloud for Vast {
    fn kind(&self) -> CloudKind {
        CloudKind::Vast
    }

    fn caps(&self) -> CloudCaps {
        caps_of(CloudKind::Vast)
    }

    fn discard_offer_reads_before(&self, since: tokio::time::Instant) {
        self.pages.discard_before(since);
    }

    async fn offers(&self, need: &Need) -> Result<Vec<Offer>, CloudError> {
        let mut filter_regions = true;
        let rows = self.first_page(need, &[], &mut filter_regions).await?;
        Ok(rows
            .iter()
            .filter_map(|ask| offer_from(ask, need))
            .collect())
    }

    async fn offers_for_model(
        &self,
        need: &Need,
        wanted: &[String],
    ) -> Result<Vec<Offer>, CloudError> {
        self.model_offers(
            need,
            wanted,
            None,
            Instant::now() + super::OPTIONAL_QUOTE_WAIT,
        )
        .await
    }

    async fn placement_offers(
        &self,
        need: &Need,
        wanted: &[String],
        deadline: Instant,
        rank: &RankCandidates<'_>,
    ) -> Result<Vec<Offer>, CloudError> {
        let optional_until = deadline.min(Instant::now() + super::OPTIONAL_QUOTE_WAIT);
        super::by_quote_deadline(
            deadline,
            self.model_offers(need, wanted, Some(rank), optional_until),
        )
        .await
    }

    async fn rent(&self, offer: &Offer, launch: &Launch) -> Result<Rental, CloudError> {
        if launch.script.len() > ONSTART_LIMIT {
            return Err(CloudError::Rejected(format!(
                "start script is {} characters; Vast.ai allows {ONSTART_LIMIT}",
                launch.script.len()
            )));
        }
        // `runtype: ssh` makes Vast replace the image's ENTRYPOINT with its
        // own init and then run `onstart`, so the script runs whatever the
        // image would have started. The script is self-contained; it does not
        // rely on `env` reaching it.
        let body = json!({
            "client_id": "me",
            "image": launch.image,
            "label": launch.name,
            "disk": launch.need.disk_gb,
            "env": launch.env,
            "runtype": "ssh",
            "onstart": launch.script,
            "cancel_unavail": true,
            "target_state": "running",
        });
        let path = format!("/api/v0/asks/{}/", offer.id);
        let result = self
            .api
            .send_once(Method::PUT, &path, Some(&body), None)
            .await;
        // Subsequent searches need the stock after this rent or refusal.
        self.pages.clear();
        let reply = match result {
            Ok(reply) => reply,
            Err(failure) if failure.not_sent => {
                return Err(CloudError::Rejected(failure.detail));
            }
            Err(failure) => {
                return match self.find_by_label(&launch.name).await {
                    Ok(Some(rental)) => Ok(rental),
                    _ => Err(CloudError::Ambiguous(failure.detail)),
                };
            }
        };

        let detail = reply.detail();
        match reply.status {
            200..=299 => {
                if let Some(error) = envelope_error(&reply.json) {
                    return Err(CloudError::Rejected(error));
                }
                let contract = num(&reply.json, "new_contract").filter(|id| *id > 0.0);
                if let Some(contract) = contract {
                    return Ok(Rental {
                        id: format!("{contract:.0}"),
                        name: Some(launch.name.clone()),
                        state: RentalState::Starting,
                        status: "created".to_string(),
                        hourly_usd: Some(offer.hourly_usd),
                        detail: None,
                        aux: None,
                    });
                }
                match self.find_by_label(&launch.name).await {
                    Ok(Some(rental)) => Ok(rental),
                    _ => Err(CloudError::Ambiguous(
                        "Vast.ai accepted the rental but returned no contract".to_string(),
                    )),
                }
            }
            401 | 403 => Err(CloudError::Auth(detail)),
            // The ask disappears between search and rental often enough that
            // Vast has a name for it.
            404 | 410 => Err(CloudError::NoRoom(detail)),
            400 if reply.json.to_string().contains("no_such_ask") => {
                Err(CloudError::NoRoom(detail))
            }
            408 | 500..=599 => match self.find_by_label(&launch.name).await {
                Ok(Some(rental)) => Ok(rental),
                _ => Err(CloudError::Ambiguous(detail)),
            },
            _ => Err(CloudError::Rejected(detail)),
        }
    }

    async fn rentals(&self) -> Result<Vec<Rental>, CloudError> {
        let mut rentals = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let body = self.api.get(&list_path(after.as_deref())).await?;
            if let Some(error) = envelope_error(&body) {
                return Err(CloudError::Api {
                    status: 200,
                    detail: error,
                });
            }
            let instances = body
                .get("instances")
                .and_then(Value::as_array)
                .ok_or_else(|| CloudError::Decode("Vast.ai list has no `instances`".to_string()))?;
            rentals.extend(instances.iter().filter_map(instance_to_rental));
            // `next_token` is null on the last page.
            match text(&body, "next_token") {
                None => return Ok(rentals),
                // The same cursor again would never end.
                Some(cursor) if after.as_deref() == Some(cursor.as_str()) => break,
                Some(cursor) => after = Some(cursor),
            }
        }
        // Part of a listing would make the instances it left out look gone.
        Err(CloudError::Decode(
            "Vast.ai list did not come to an end".to_string(),
        ))
    }

    async fn end(&self, rental_id: &str, _aux: Option<&str>) -> Result<(), CloudError> {
        // Destroy, never stop: a stopped instance keeps billing for its disk.
        let result = self
            .api
            .delete_idempotent(&format!("/api/v0/instances/{rental_id}/"))
            .await;
        self.pages.clear();
        result
    }

    async fn check(&self) -> Result<Account, CloudError> {
        let body = self.api.get("/api/v0/users/current/").await?;
        let balance = num(&body, "credit");
        Ok(Account {
            balance_usd: balance,
            note: balance.map_or_else(
                || "Key accepted.".to_string(),
                |credit| format!("Key accepted. ${credit:.2} of credit."),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn need() -> Need {
        Need {
            gpu_count: 1,
            min_vram_gb: 24,
            min_cpu_cores: 4,
            min_ram_gb: 16,
            disk_gb: 80,
            max_hourly_usd: 2.0,
            min_driver_cuda: None,
            min_cuda_version: None,
        }
    }

    #[test]
    fn a_seller_can_supply_multiple_machines_and_asks() {
        let rows = vec![
            json!({"id":1,"machine_id":77,"host_id":9,"dph_total":0.20}),
            json!({"id":2,"machine_id":77,"host_id":9,"dph_total":0.20}),
            json!({"id":3,"machine_id":85,"host_id":9,"dph_total":0.20}),
            json!({"id":4,"host_id":9,"dph_total":0.20}),
            json!({"id":77,"host_id":77,"dph_total":0.20}),
            json!({"id":78,"host_id":77,"dph_total":0.20}),
            json!({"id":79,"dph_total":0.20}),
        ];
        let offers: Vec<_> = rows
            .iter()
            .map(|r| offer_from(r, &need()).unwrap())
            .collect();
        assert_eq!(offers[0].cooldown_key(), "vast:77"); // Historical physical machine key.
        assert_eq!(offers[0].cooldown_key(), offers[1].cooldown_key());
        assert_ne!(offers[0].cooldown_key(), offers[2].cooldown_key());
        assert!(offers[3..].iter().all(|o| o.host.is_none()));
        assert_eq!(offers[4].cooldown_key(), "vast:ask:77");
        assert_ne!(offers[4].cooldown_key(), offers[5].cooldown_key());
        assert_eq!(
            representative_asks(&offers, &rows),
            HashSet::from(["1", "3", "77", "79"])
        );
        assert_eq!(
            representative_asks(&offers[6..], &rows[6..]),
            HashSet::from(["79"])
        );
    }

    #[test]
    fn offer_prices_disk_and_reads_country() {
        let ask = json!({
            "id": 123, "gpu_name": "RTX 4090", "num_gpus": 1, "gpu_ram": 24564,
            "cpu_cores_effective": 16.0, "cpu_ram": 64000, "dph_total": 0.40,
            "dph_base": 0.39, "storage_cost": 0.18, "inet_down_cost": 0.002,
            "geolocation": "Stockholm, SE", "hosting_type": 1, "machine_id": 77
        });
        let offer = offer_from(&ask, &need()).expect("offer");
        assert_eq!(offer.id, "123");
        assert_eq!(offer.vram_gb, 24);
        assert_eq!(offer.region.as_deref(), Some("SE"));
        assert_eq!(offer.trust.as_deref(), Some("datacenter"));
        // 0.39 + 80 * 0.18 / 720 = 0.41, above the listed 0.40.
        assert!((offer.hourly_usd - 0.41).abs() < 1e-9);
        assert!((offer.fixed_usd - 0.04).abs() < 1e-9);
    }

    #[test]
    fn only_x86_machines_are_asked_for_and_offered() {
        assert_eq!(query(&need())["cpu_arch"], json!({"eq": "amd64"}));
        // A GB10 as Vast.ai lists one: an ARM machine with an NVIDIA GPU.
        let listing = |cpu_arch: Value| {
            let mut ask = json!({
                "id": 65_049_184, "gpu_name": "GB10", "num_gpus": 1, "gpu_ram": 121_856,
                "cpu_cores_effective": 20.0, "cpu_ram": 121_000, "dph_total": 0.36,
                "gpu_arch": "nvidia", "cpu_name": "Cortex-A725"
            });
            ask["cpu_arch"] = cpu_arch;
            offer_from(&ask, &need())
        };
        assert_eq!(listing(json!("arm64")), None);
        assert!(listing(json!("amd64")).is_some());
        // A listing that leaves the CPU out is one the search matched.
        assert!(listing(Value::Null).is_some());
    }

    #[test]
    fn a_newer_driver_is_asked_for_and_offered_once_a_server_needed_one() {
        // An RTX A6000 as Vast.ai lists one whose driver stops at CUDA 12.6.
        let listing = |need: &Need, cuda: Value| {
            let mut ask = json!({
                "id": 31_337_042, "gpu_name": "RTX A6000", "num_gpus": 1, "gpu_ram": 49_140,
                "cpu_cores_effective": 16.0, "cpu_ram": 64_000, "dph_total": 0.43,
                "cpu_arch": "amd64", "driver_version": "560.35.03"
            });
            ask["cuda_max_good"] = cuda;
            offer_from(&ask, need)
        };

        // Nothing has been learned of the model's server: any driver will do.
        assert_eq!(query(&need()).get("cuda_max_good"), None);
        assert!(listing(&need(), json!(12.6)).is_some());

        let newer = Need {
            min_driver_cuda: Some(13),
            min_cuda_version: None,
            ..need()
        };
        assert_eq!(query(&newer)["cuda_max_good"], json!({"gte": 13.0}));
        // The rest of the search is as it was.
        let mut rest = query(&newer);
        rest.as_object_mut()
            .expect("object")
            .remove("cuda_max_good");
        assert_eq!(rest, query(&need()));
        assert_eq!(listing(&newer, json!(12.6)), None);
        assert_eq!(listing(&newer, json!(12.9)), None);
        assert!(listing(&newer, json!(13.0)).is_some());
        assert!(listing(&newer, json!(13.2)).is_some());
        // A listing that leaves the driver out is one the search matched.
        assert!(listing(&newer, Value::Null).is_some());
    }

    #[test]
    fn instance_states_cover_vast_words() {
        let state = |json: Value| instance_state(&json).0;
        assert_eq!(
            state(json!({"actual_status": "running"})),
            RentalState::Running
        );
        assert_eq!(
            state(json!({"actual_status": "loading"})),
            RentalState::Starting
        );
        assert_eq!(state(json!({"actual_status": null})), RentalState::Starting);
        assert_eq!(
            state(json!({"actual_status": "exited"})),
            RentalState::Stopped
        );
        assert_eq!(
            state(json!({"actual_status": "loading", "intended_status": "stopped"})),
            RentalState::Stopped
        );
        assert_eq!(
            state(json!({"actual_status": "weird"})),
            RentalState::Unknown
        );
    }

    #[test]
    fn envelope_errors_are_found_in_200_bodies() {
        assert!(envelope_error(&json!({"success": false, "msg": "nope"})).is_some());
        assert!(envelope_error(&json!({"error": "bad", "msg": "why"})).is_some());
        assert!(envelope_error(&json!({"success": true, "new_contract": 5})).is_none());
    }

    /// A console that answers the instance listing with `pages`, keyed by
    /// the cursor asked for ("" for the first page).
    async fn console(pages: Vec<(&'static str, Value)>) -> Vast {
        use std::collections::HashMap;

        use axum::extract::Query;
        use axum::http::StatusCode;
        use axum::routing::get;
        use axum::{Json, Router};

        let listing = move |Query(query): Query<HashMap<String, String>>| async move {
            let cursor = query.get("after_token").map_or("", String::as_str);
            let page = pages.iter().find(|(asked, _)| *asked == cursor);
            match (query.get("limit").map(String::as_str), page) {
                (Some("25"), Some((_, body))) => (StatusCode::OK, Json(body.clone())),
                _ => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"success": false, "msg": "unexpected query"})),
                ),
            }
        };
        let gone = || async {
            (
                StatusCode::GONE,
                Json(json!({"success": false, "error": "deprecated_endpoint"})),
            )
        };
        let app = Router::new()
            .route("/api/v1/instances/", get(listing))
            .route("/api/v0/instances/", get(gone));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        Vast::new(reqwest::Client::new(), &base, "key")
    }

    #[test]
    fn listing_asks_for_a_page_of_the_columns_it_reads() {
        let first = list_path(None);
        assert!(first.starts_with("/api/v1/instances/?limit=25&select_cols=%5B%22id%22%2C"));
        assert!(!first.contains("after_token"));
        assert!(list_path(Some("a+b/c d")).ends_with("&after_token=a%2Bb%2Fc%20d"));
    }

    #[tokio::test]
    async fn listing_follows_pages_to_the_end() {
        let vast = console(vec![
            (
                "",
                json!({
                    "success": true,
                    "instances": [{
                        "id": 11, "label": "mr-abc-1", "actual_status": "running",
                        "dph_total": 0.42
                    }],
                    "next_token": "page 2/+"
                }),
            ),
            (
                "page 2/+",
                json!({
                    "success": true,
                    "instances": [{"id": 12, "label": null, "actual_status": "loading"}],
                    "next_token": null
                }),
            ),
        ])
        .await;
        let rentals = vast.rentals().await.expect("listing");
        let seen = rentals
            .iter()
            .map(|rental| (rental.id.as_str(), rental.name.as_deref(), rental.state))
            .collect::<Vec<_>>();
        assert_eq!(
            seen,
            [
                ("11", Some("mr-abc-1"), RentalState::Running),
                ("12", None, RentalState::Starting),
            ]
        );
        assert_eq!(rentals[0].hourly_usd, Some(0.42));
    }

    #[tokio::test]
    async fn a_listing_that_never_ends_is_refused_not_cut_short() {
        let vast = console(vec![
            (
                "",
                json!({"instances": [{"id": 1, "actual_status": "running"}], "next_token": "again"}),
            ),
            (
                "again",
                json!({"instances": [{"id": 2, "actual_status": "running"}], "next_token": "again"}),
            ),
        ])
        .await;
        assert!(matches!(vast.rentals().await, Err(CloudError::Decode(_))));
    }

    #[tokio::test]
    async fn a_refused_listing_is_an_error() {
        let vast = console(vec![(
            "",
            json!({"success": false, "msg": "account suspended"}),
        )])
        .await;
        assert!(matches!(
            vast.rentals().await,
            Err(CloudError::Api { status: 200, .. })
        ));
    }

    #[test]
    fn query_caps_price_only_when_finite() {
        assert!(query(&need()).get("dph_total").is_some());
        let mut open = need();
        open.max_hourly_usd = f64::INFINITY;
        assert!(query(&open).get("dph_total").is_none());
    }
}
