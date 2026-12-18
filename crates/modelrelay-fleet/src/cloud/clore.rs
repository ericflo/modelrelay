//! Clore.ai: whole servers rented by the day from a marketplace.
//!
//! Four things set it apart. Every answer is HTTP 200 with a `code` field,
//! and only `code: 0` is success. Creating an order returns no order ID, so
//! the new order is found by listing before and after. Orders carry no name,
//! so the fleet can only know its own by the IDs it wrote down. And the
//! order's `command` never replaces the image's `ENTRYPOINT`: Clore runs it
//! as a second process inside the container once that is up.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use modelrelay_protocol::fleet_api::CloudKind;
use reqwest::Method;
use serde_json::{Value, json};

use super::http::{
    Api, PendingReads, Reply, Throttle, encode_script, num, text, to_u32, valid_price,
};
use super::{
    Account, BOOT_ENV, Cloud, CloudCaps, CloudError, Launch, Need, Offer, Rental, RentalState,
    caps_of, short_gpu, throwaway_ssh_key,
};

const CURRENCY: &str = "USD-Blockchain";
/// Clore's fee on top of the host's price.
const RENTER_FEE: f64 = 0.05;
/// Charged once for every order.
const ORDER_FEE_USD: f64 = 0.10;
/// Hours after which Clore ends the order on its own: a backstop.
const RENTAL_HOURS: u32 = 24;
/// One environment value may hold this many characters.
const ENV_VALUE_LIMIT: usize = 1536;
/// Clore limits authenticated API requests to one per second per account.
const REQUEST_INTERVAL: Duration = Duration::from_millis(1100);
/// Hosts Clore scores below this are not rented.
const MIN_RELIABILITY: f64 = 0.95;
/// One order every five seconds.
const ORDER_INTERVAL: Duration = Duration::from_secs(5);

/// A Clore.ai account.
#[derive(Debug)]
pub struct Clore {
    api: Arc<Api>,
    market_read: PendingReads<(), Result<Arc<Value>, CloudError>>,
    order_gate: Throttle,
}

impl Clore {
    /// A client for the API at `base` with `key`.
    #[must_use]
    pub fn new(client: reqwest::Client, base: &str, key: &str) -> Self {
        Self {
            // The header is literally named `auth`.
            api: Arc::new(
                Api::new(client, CloudKind::Clore, base, "auth", key.to_string())
                    .with_min_interval(REQUEST_INTERVAL),
            ),
            market_read: PendingReads::new(),
            order_gate: Throttle::new(ORDER_INTERVAL),
        }
    }

    async fn orders(&self) -> Result<Vec<Value>, CloudError> {
        let body = unwrap_code(self.api.read_raw(Method::GET, "/my_orders", None).await?)?;
        body.get("orders")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| CloudError::Decode("Clore orders has no `orders`".to_string()))
    }

    /// Finds the order a `create_order` call just made: the one on `server_id`
    /// that was not there before. Clore does not return its ID.
    async fn find_new_order(
        &self,
        server_id: i64,
        known: &HashSet<String>,
        asked_at: f64,
        hourly_usd: f64,
    ) -> Result<Rental, CloudError> {
        #[allow(clippy::cast_precision_loss)]
        let wanted = server_id as f64;
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let Ok(orders) = self.orders().await else {
                continue;
            };
            let fresh = orders
                .iter()
                .filter(|order| {
                    text(order, "id").is_some_and(|id| !known.contains(&id))
                        && num(order, "si").is_some_and(|si| (si - wanted).abs() < 0.5)
                        && num(order, "ct").is_some_and(|created| created >= asked_at - 60.0)
                        && !order
                            .get("expired")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                })
                .collect::<Vec<_>>();
            match fresh.as_slice() {
                [] => {}
                [order] => {
                    let mut rental = order_to_rental(order).ok_or_else(|| {
                        CloudError::Ambiguous("Clore listed an order without an ID".to_string())
                    })?;
                    rental.state = RentalState::Starting;
                    rental.hourly_usd = Some(hourly_usd);
                    return Ok(rental);
                }
                _ => {
                    return Err(CloudError::Ambiguous(format!(
                        "more than one new order appeared on Clore server {server_id}"
                    )));
                }
            }
        }
        Err(CloudError::Ambiguous(format!(
            "Clore accepted an order on server {server_id} but it was not listed"
        )))
    }
}

/// Clore's application-level result: `code: 0` or an error.
fn unwrap_code(reply: Reply) -> Result<Value, CloudError> {
    if !reply.ok() {
        return Err(reply.into_error());
    }
    match num(&reply.json, "code") {
        Some(0.0) => Ok(reply.json),
        Some(code) if (code - 3.0).abs() < f64::EPSILON => Err(CloudError::Auth(
            "Clore.ai did not accept the key".to_string(),
        )),
        code => Err(CloudError::Api {
            status: 200,
            detail: format!(
                "code {}: {}",
                code.map_or_else(|| "missing".to_string(), |code| format!("{code:.0}")),
                reply.detail()
            ),
        }),
    }
}

/// Splits `"2x NVIDIA GeForce RTX 3090"` into the count and the card.
fn parse_gpu(spec: &str) -> Option<(u32, String)> {
    let (count, card) = spec.trim().split_once('x')?;
    Some((count.trim().parse().ok()?, short_gpu(card)))
}

/// Reads the size from `"Samsung SSD 970 247.3GB"`.
fn parse_disk_gb(spec: &str) -> Option<f64> {
    let digits_end = spec.trim().strip_suffix("GB")?.trim_end();
    let start = digits_end
        .rfind(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map_or(0, |index| index + 1);
    digits_end[start..].parse().ok()
}

/// Reads the thread count from `"16/32"` (cores/threads).
fn parse_threads(spec: &str) -> Option<u32> {
    spec.rsplit('/').next()?.trim().parse().ok()
}

fn offer_from(server: &Value, need: &Need) -> Option<Offer> {
    let id = text(server, "id")?;
    if need.excludes_reported_cuda(server, "cuda_version") {
        return None;
    }
    if server
        .get("rented")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    // `mrl` is the longest the host allows a rental to run, in hours.
    if num(server, "mrl").unwrap_or(0.0) < 2.0 {
        return None;
    }
    // Clore scores each host from 0 to 1 on how often its rentals work.
    if num(server, "reliability").is_some_and(|score| score < MIN_RELIABILITY) {
        return None;
    }
    let accepts_currency = server
        .get("allowed_coins")
        .and_then(Value::as_array)
        .is_none_or(|coins| coins.iter().any(|coin| coin.as_str() == Some(CURRENCY)));
    if !accepts_currency {
        return None;
    }
    let per_day = server
        .get("price")
        .and_then(|price| price.get("on_demand"))
        .and_then(|prices| num(prices, CURRENCY))
        .filter(|price| valid_price(*price))?;
    let specs = server.get("specs")?;
    let (gpu_count, gpu) = parse_gpu(&text(specs, "gpu")?)?;
    if gpu_count != need.gpu_count {
        return None;
    }
    let threads = text(specs, "cpus").and_then(|cpus| parse_threads(&cpus));
    let ram = num(specs, "ram");
    let disk = text(specs, "disk").and_then(|disk| parse_disk_gb(&disk));
    let net = specs.get("net");
    let down = net.and_then(|net| num(net, "down")).unwrap_or(0.0);
    if threads.is_some_and(|threads| threads < need.min_cpu_cores)
        || ram.is_some_and(|ram| ram < f64::from(need.min_ram_gb) - 0.5)
        || disk.is_some_and(|disk| disk < f64::from(need.disk_gb))
        || down < 100.0
    {
        return None;
    }
    Some(Offer {
        cloud: CloudKind::Clore,
        gpu,
        gpu_count,
        // `gpuram` is the memory of one card.
        host_gpu_count: None,
        vram_gb: to_u32(num(specs, "gpuram").unwrap_or(0.0)),
        cpu_cores: threads,
        ram_gb: ram.map(to_u32),
        download_mbps: down.is_finite().then(|| to_u32(down)),
        hourly_usd: per_day / 24.0 * (1.0 + RENTER_FEE),
        fixed_usd: ORDER_FEE_USD,
        region: net
            .and_then(|net| text(net, "cc"))
            .map(|code| code.to_ascii_uppercase()),
        trust: Some("community".to_string()),
        availability: None,
        host: Some(id.clone()),
        ask: Some(per_day),
        max_hours: num(server, "mrl").map(to_u32),
        id,
    })
}

fn order_to_rental(order: &Value) -> Option<Rental> {
    let id = text(order, "id")?;
    let expired = order
        .get("expired")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let per_day = num(order, "price").filter(|price| valid_price(*price));
    let in_dollars = text(order, "currency").as_deref() == Some(CURRENCY);
    Some(Rental {
        id,
        // Clore orders have no name.
        name: None,
        // Clore does not say whether the container is up, only whether the
        // order is still open.
        state: if expired {
            RentalState::Gone
        } else {
            RentalState::Running
        },
        status: if expired { "expired" } else { "active" }.to_string(),
        hourly_usd: per_day
            .filter(|_| in_dollars)
            .map(|price| price / 24.0 * (1.0 + RENTER_FEE)),
        detail: None,
        aux: None,
    })
}

/// Splits the encoded script across `MR_BOOT_0..N`, each within Clore's
/// per-value limit, and returns the command that joins them back together.
fn chunked_boot(script: &str) -> (Vec<(String, String)>, String) {
    let encoded = encode_script(script);
    let chunks = encoded
        .as_bytes()
        .chunks(ENV_VALUE_LIMIT)
        .enumerate()
        .map(|(index, chunk)| {
            (
                format!("{BOOT_ENV}_{index}"),
                String::from_utf8_lossy(chunk).into_owned(),
            )
        })
        .collect::<Vec<_>>();
    let joined = chunks.iter().fold(String::new(), |mut all, (name, _)| {
        all.push('$');
        all.push_str(name);
        all
    });
    let command = format!(
        "bash -c \"echo {joined} | base64 -d > /tmp/mr-boot.sh && exec bash /tmp/mr-boot.sh\""
    );
    (chunks, command)
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

#[async_trait]
impl Cloud for Clore {
    fn kind(&self) -> CloudKind {
        CloudKind::Clore
    }

    fn caps(&self) -> CloudCaps {
        caps_of(CloudKind::Clore)
    }

    fn discard_offer_reads_before(&self, since: tokio::time::Instant) {
        self.market_read.discard_before(since);
    }

    async fn offers(&self, need: &Need) -> Result<Vec<Offer>, CloudError> {
        let body = self
            .market_read
            .get_or_start((), |()| {
                let api = Arc::clone(&self.api);
                async move {
                    unwrap_code(api.read_raw(Method::GET, "/marketplace", None).await?)
                        .map(Arc::new)
                }
            })
            .await?;
        let servers = body
            .get("servers")
            .and_then(Value::as_array)
            .ok_or_else(|| CloudError::Decode("Clore marketplace has no `servers`".to_string()))?;
        Ok(servers
            .iter()
            .filter_map(|server| offer_from(server, need))
            .collect())
    }

    async fn rent(&self, offer: &Offer, launch: &Launch) -> Result<Rental, CloudError> {
        let server_id: i64 = offer
            .id
            .parse()
            .map_err(|_| CloudError::Rejected(format!("`{}` is not a Clore server", offer.id)))?;

        // The order ID is not returned, so remember what was there before.
        let known: HashSet<String> = self
            .orders()
            .await?
            .iter()
            .filter_map(|order| text(order, "id"))
            .collect();

        let (chunks, command) = chunked_boot(&launch.script);
        let mut env = serde_json::Map::new();
        for (key, value) in &launch.env {
            env.insert(key.clone(), Value::String(value.clone()));
        }
        for (name, value) in chunks {
            env.insert(name, Value::String(value));
        }
        let body = json!({
            "currency": CURRENCY,
            "image": launch.image,
            "renting_server": server_id,
            "type": "on-demand",
            "env": env,
            "command": command,
            // Left alone, the image's own ENTRYPOINT runs as PID 1 next to
            // the command (for vLLM, a second server holding the GPU). This
            // makes Clore start the container with its own entrypoint
            // instead, which only keeps it alive and serves SSH.
            "autossh_entrypoint": true,
            "ports": {"22": "tcp"},
            "ssh_key": throwaway_ssh_key()?,
            // A request above the host's limit is refused.
            "rental_hours": offer.max_hours.map_or(RENTAL_HOURS, |limit| limit.clamp(1, RENTAL_HOURS)),
            "required_price": offer.ask.unwrap_or(offer.hourly_usd * 24.0),
        });

        self.order_gate.wait().await;
        let asked_at = now_secs();
        let reply = self
            .api
            .send_once(Method::POST, "/create_order", Some(&body), None)
            .await;
        // A pending preview can still carry the stock and price from before this order.
        self.market_read.clear();
        let reply = match reply {
            Ok(reply) => reply,
            Err(failure) if failure.not_sent => {
                return Err(CloudError::Rejected(failure.detail));
            }
            Err(failure) => return Err(CloudError::Ambiguous(failure.detail)),
        };
        if !reply.ok() {
            let detail = reply.detail();
            return Err(match reply.status {
                401 | 403 => CloudError::Auth(detail),
                408 | 500..=599 => CloudError::Ambiguous(detail),
                _ => CloudError::Rejected(detail),
            });
        }
        let code = num(&reply.json, "code");
        if code != Some(0.0) {
            let detail = reply.detail();
            // The marketplace quotes whole servers per day. Read the new ask
            // before comparing its fee-inclusive hourly price with other rentals.
            if code == Some(6.0) && reply.json["error"].as_str() == Some("price_not_matching") {
                return Err(CloudError::PriceChanged {
                    detail,
                    usd_per_gpu_hour: None,
                });
            }
            // Other code 6 refusals, except balance failures, may be lost stock.
            let taken = code.is_some_and(|code| (code - 6.0).abs() < f64::EPSILON)
                && !detail.to_ascii_lowercase().contains("balance");
            return Err(if taken {
                CloudError::NoRoom(detail)
            } else {
                CloudError::Rejected(format!(
                    "code {}: {detail}",
                    code.map_or_else(|| "missing".to_string(), |code| format!("{code:.0}"))
                ))
            });
        }

        self.find_new_order(server_id, &known, asked_at, offer.hourly_usd)
            .await
    }

    async fn rentals(&self) -> Result<Vec<Rental>, CloudError> {
        Ok(self
            .orders()
            .await?
            .iter()
            .filter_map(order_to_rental)
            .collect())
    }

    async fn end(&self, rental_id: &str, _aux: Option<&str>) -> Result<(), CloudError> {
        let id: i64 = rental_id
            .parse()
            .map_err(|_| CloudError::Rejected(format!("`{rental_id}` is not a Clore order")))?;
        let cancelled = match self
            .api
            .send_once(
                Method::POST,
                "/cancel_order",
                Some(&json!({"id": id})),
                None,
            )
            .await
        {
            Ok(reply) => unwrap_code(reply),
            Err(failure) => Err(CloudError::Transport(failure.detail)),
        };
        let Err(error) = cancelled else {
            return Ok(());
        };
        // A failed cancel is fine only if Clore itself lists the order as over.
        let over = self.orders().await.is_ok_and(|orders| {
            orders.iter().any(|order| {
                text(order, "id").as_deref() == Some(rental_id)
                    && order
                        .get("expired")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
            })
        });
        if over { Ok(()) } else { Err(error) }
    }

    async fn check(&self) -> Result<Account, CloudError> {
        let body = unwrap_code(self.api.read_raw(Method::GET, "/wallets", None).await?)?;
        let balance = body
            .get("wallets")
            .and_then(Value::as_array)
            .and_then(|wallets| {
                wallets
                    .iter()
                    .find(|wallet| text(wallet, "name").as_deref() == Some(CURRENCY))
            })
            .and_then(|wallet| num(wallet, "balance"));
        Ok(Account {
            balance_usd: balance,
            note: balance.map_or_else(
                || "Key accepted.".to_string(),
                |balance| format!("Key accepted. ${balance:.2} in the {CURRENCY} wallet."),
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
            min_cpu_cores: 8,
            min_ram_gb: 32,
            disk_gb: 100,
            max_hourly_usd: 3.0,
            min_driver_cuda: None,
            min_cuda_version: None,
        }
    }

    fn server() -> Value {
        json!({
            "id": 4242, "rented": false, "mrl": 72, "allowed_coins": ["USD-Blockchain", "CLORE"],
            "price": {"on_demand": {"USD-Blockchain": 4.8}},
            "specs": {
                "gpu": "1x NVIDIA GeForce RTX 4090", "gpuram": 24, "cpus": "16/32",
                "ram": 63.8, "disk": "Samsung SSD 990 PRO 931.5GB",
                "net": {"cc": "de", "down": 940.0}
            }
        })
    }

    #[test]
    fn offer_converts_daily_price_and_adds_fees() {
        let offer = offer_from(&server(), &need()).expect("offer");
        assert_eq!(offer.id, "4242");
        assert_eq!(offer.gpu, "RTX 4090");
        assert_eq!(offer.cpu_cores, Some(32));
        assert_eq!(offer.download_mbps, Some(940));
        assert_eq!(offer.region.as_deref(), Some("DE"));
        // 4.8 a day is 0.20 an hour; with the 5% fee, 0.21.
        assert!((offer.hourly_usd - 0.21).abs() < 1e-9);
        assert!((offer.fixed_usd - 0.10).abs() < 1e-9);
        assert_eq!(offer.ask, Some(4.8));
    }

    #[test]
    fn marketplace_cuda_version_filters_only_hosts_reporting_an_incompatible_driver() {
        let mut listing = server();
        let required = Need {
            min_driver_cuda: Some(13),
            min_cuda_version: None,
            ..need()
        };
        assert!(offer_from(&listing, &required).is_some());
        for (reported, fits) in [
            (json!("12.9"), false),
            (json!("13.0"), true),
            (json!(13.1), true),
            (json!("N/A"), true),
            (json!("0.0"), true),
        ] {
            listing["cuda_version"] = reported;
            assert!(offer_from(&listing, &need()).is_some());
            assert_eq!(offer_from(&listing, &required).is_some(), fits);
        }
    }

    #[test]
    fn offer_filters_rented_slow_and_wrong_shape() {
        let mut rented = server();
        rented["rented"] = json!(true);
        assert!(offer_from(&rented, &need()).is_none());

        let mut flaky = server();
        flaky["reliability"] = json!(0.41);
        assert!(offer_from(&flaky, &need()).is_none());

        let mut slow = server();
        slow["specs"]["net"]["down"] = json!(20.0);
        assert!(offer_from(&slow, &need()).is_none());

        let mut two = server();
        two["specs"]["gpu"] = json!("2x NVIDIA GeForce RTX 4090");
        assert!(offer_from(&two, &need()).is_none());

        let mut small_disk = server();
        small_disk["specs"]["disk"] = json!("NVMe 64.0GB");
        assert!(offer_from(&small_disk, &need()).is_none());
    }

    #[test]
    fn spec_strings_parse() {
        assert_eq!(
            parse_gpu("2x NVIDIA GeForce RTX 3090"),
            Some((2, "RTX 3090".to_string()))
        );
        assert_eq!(parse_disk_gb("Samsung SSD 970 247.3GB"), Some(247.3));
        assert_eq!(parse_disk_gb("512 GB"), Some(512.0));
        assert_eq!(parse_threads("16/32"), Some(32));
    }

    #[test]
    fn code_zero_is_the_only_success() {
        let ok = Reply {
            status: 200,
            json: json!({"code": 0, "orders": []}),
        };
        assert!(unwrap_code(ok).is_ok());
        let bad_key = Reply {
            status: 200,
            json: json!({"code": 3}),
        };
        assert!(matches!(unwrap_code(bad_key), Err(CloudError::Auth(_))));
        let missing = Reply {
            status: 200,
            json: json!({}),
        };
        assert!(matches!(
            unwrap_code(missing),
            Err(CloudError::Api { status: 200, .. })
        ));
    }

    #[test]
    fn long_scripts_are_chunked_within_the_env_limit() {
        let script = "x".repeat(4000);
        let (chunks, command) = chunked_boot(&script);
        assert!(chunks.len() > 1);
        assert!(
            chunks
                .iter()
                .all(|(_, value)| value.len() <= ENV_VALUE_LIMIT)
        );
        assert!(command.contains("$MR_BOOT_0$MR_BOOT_1"));
        let joined: String = chunks.into_iter().map(|(_, value)| value).collect();
        assert_eq!(joined, encode_script(&script));
    }

    #[test]
    fn expired_orders_are_gone() {
        let rental = order_to_rental(&json!({
            "id": 9, "expired": true, "price": 4.8, "currency": "USD-Blockchain"
        }))
        .expect("rental");
        assert_eq!(rental.state, RentalState::Gone);
        assert!(rental.name.is_none());
    }
}
