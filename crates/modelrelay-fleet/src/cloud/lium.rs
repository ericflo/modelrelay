//! Lium: GPUs rented from individual executors, started from a template.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use modelrelay_protocol::fleet_api::CloudKind;
use reqwest::Method;
use serde_json::{Value, json};

use super::http::{
    Api, PendingReads, Reply, Throttle, encode_script, num, text, to_u32, valid_price,
};
use super::{
    Account, BOOT_COMMAND, BOOT_ENV, Cloud, CloudCaps, CloudError, Launch, Need, Offer, Rental,
    RentalState, caps_of, short_gpu, throwaway_ssh_key,
};
use crate::secrets::random_hex;

/// Hours after which Lium ends the pod on its own (it allows 1 to 720). The
/// fleet ends pods long before this; it is a backstop for a relay that has
/// lost track, because a Lium pod cannot end itself.
const TERMINATION_HOURS: u32 = 24;

/// Lium allows three rent calls in five seconds.
const RENT_INTERVAL: Duration = Duration::from_secs(2);

/// The slowest download a host may have, in Mbps. Lium gives up on a pod
/// (`CREATION_FAILED`) that is slow to pull its image, and the runtimes'
/// images are 10 GB and more: two hosts at 330 Mbps were ended six minutes
/// into pulling vLLM's, while hosts at 900 and 1,500 Mbps were left to
/// finish. A host that does not say how fast it is gets the benefit of the
/// doubt.
const MIN_DOWNLOAD_MBPS: f64 = 800.0;

/// A Lium account.
#[derive(Debug)]
pub struct Lium {
    api: Arc<Api>,
    executor_reads: PendingReads<(), Result<Arc<[Value]>, CloudError>>,
    rent_gate: Throttle,
}

impl Lium {
    /// A client for the API at `base` with `key`.
    #[must_use]
    pub fn new(client: reqwest::Client, base: &str, key: &str) -> Self {
        Self {
            api: Arc::new(Api::new(
                client,
                CloudKind::Lium,
                base,
                "x-api-key",
                key.to_string(),
            )),
            executor_reads: PendingReads::new(),
            rent_gate: Throttle::new(RENT_INTERVAL),
        }
    }

    async fn find_by_name(&self, name: &str) -> Result<Option<Rental>, CloudError> {
        let mut matches = self
            .rentals()
            .await?
            .into_iter()
            .filter(|rental| {
                rental.name.as_deref() == Some(name)
                    && matches!(rental.state, RentalState::Starting | RentalState::Running)
            })
            .collect::<Vec<_>>();
        if matches.len() == 1 {
            Ok(matches.pop())
        } else {
            Ok(None)
        }
    }

    async fn delete_template(&self, template_id: &str) {
        if let Err(error) = self
            .api
            .delete_idempotent(&format!("/templates/{template_id}"))
            .await
        {
            // A pod on its way out still holds its template, and Lium
            // removes a one-time template along with the pod.
            if error.to_string().contains("used by a pod") {
                tracing::debug!(template_id, "Lium will remove the template with its pod");
            } else {
                tracing::warn!(template_id, error = %error, "could not delete Lium template");
            }
        }
    }

    /// Creates the one-time template a rental starts from. Lium takes the
    /// environment and the start command only through a template. Nothing is
    /// rented yet, so any failure here is safe to walk away from.
    async fn create_template(&self, launch: &Launch) -> Result<String, CloudError> {
        let (image, tag) = split_image(&launch.image);
        let mut environment = serde_json::Map::new();
        for (key, value) in &launch.env {
            environment.insert(key.clone(), Value::String(value.clone()));
        }
        environment.insert(
            BOOT_ENV.to_string(),
            Value::String(encode_script(&launch.script)),
        );
        let template = json!({
            "name": format!("{}-{}", launch.name, random_hex(4)),
            "docker_image": image,
            "docker_image_tag": tag,
            "category": "DOCKER",
            "volumes": ["/workspace"],
            "environment": environment,
            // Without `entrypoint`, Lium keeps the image's own ENTRYPOINT and
            // hands it the start command as arguments, so an image such as
            // vLLM's would run `vllm serve bash -c ...` and exit. Naming one
            // replaces the image's; `env` then runs the command as PID 1.
            "entrypoint": "/usr/bin/env",
            // Single-quoted on purpose: Lium refuses shell metacharacters
            // outside a quoted `bash -c` argument.
            "startup_commands": format!("bash -c '{BOOT_COMMAND}'"),
            "is_private": true,
            "one_time_template": true,
        });
        match self
            .api
            .send_once(Method::POST, "/templates", Some(&template), None)
            .await
        {
            Ok(reply) if reply.ok() => text(&reply.json, "id").ok_or_else(|| {
                CloudError::Rejected("Lium created a template without an ID".to_string())
            }),
            Ok(reply) if image_refused(&reply) => Err(CloudError::ImageRejected(reply.detail())),
            Ok(reply) if matches!(reply.status, 401 | 403) => Err(CloudError::Auth(reply.detail())),
            Ok(reply) => Err(CloudError::Rejected(reply.detail())),
            Err(failure) => Err(CloudError::Rejected(failure.detail)),
        }
    }
}

/// Lium reports registry and manifest refusals for the image before accepting a rent.
fn image_refused(reply: &Reply) -> bool {
    reply.status == 400
        && matches!(
            reply.json.pointer("/error/code").and_then(Value::as_str),
            Some(
                "image_reference_invalid"
                    | "image_not_found"
                    | "image_needs_registry_credentials"
                    | "image_registry_credentials_refused"
                    | "image_no_linux_amd64"
            )
        )
}

fn rent_error(reply: &Reply) -> CloudError {
    let detail = reply.detail();
    let code = reply.json.pointer("/error/code").and_then(Value::as_str);
    match (reply.status, code) {
        (408 | 500..=599, _)
        | (400, Some("own_rent_in_progress"))
        | (409, Some("idempotency_in_progress" | "idempotency_outcome_unknown")) => {
            CloudError::Ambiguous(detail)
        }
        (409, Some("price_changed")) => CloudError::PriceChanged {
            detail,
            usd_per_gpu_hour: reply
                .json
                .get("message")
                .and_then(|message| num(message, "price_per_gpu_hour"))
                .filter(|price| valid_price(*price))
                .and_then(serde_json::Number::from_f64),
        },
        (400, Some("gpu_count_invalid")) => CloudError::GpuCountUnavailable(detail),
        (400, Some("gpu_split_not_allowed")) => CloudError::WholeNodeOnly(detail),
        _ if image_refused(reply) => CloudError::ImageRejected(detail),
        (401 | 403, _) => CloudError::Auth(detail),
        (400 | 404 | 409 | 410, _) => CloudError::NoRoom(detail),
        _ => CloudError::Rejected(detail),
    }
}

/// Splits `repo/name:tag` into the image and its tag.
fn split_image(image: &str) -> (&str, &str) {
    match image.rsplit_once(':') {
        Some((name, tag)) if !tag.contains('/') && !name.is_empty() => (name, tag),
        _ => (image, "latest"),
    }
}

fn pod_state(status: &str) -> RentalState {
    match status.to_ascii_uppercase().as_str() {
        "RUNNING" => RentalState::Running,
        "PENDING" | "START_PENDING" | "REBOOT_PENDING" | "CREATING" | "STARTING" => {
            RentalState::Starting
        }
        "STOPPED" | "STOP_PENDING" | "FAILED" | "CREATION_FAILED" | "BROKEN" | "REBOOT_FAILED" => {
            RentalState::Stopped
        }
        "DELETING" | "DELETED" | "TERMINATED" => RentalState::Gone,
        _ => RentalState::Unknown,
    }
}

fn pod_to_rental(pod: &Value) -> Option<Rental> {
    let id = text(pod, "id").or_else(|| text(pod, "pod_id"))?;
    let status = text(pod, "status").unwrap_or_default();
    Some(Rental {
        id,
        name: text(pod, "pod_name"),
        state: pod_state(&status),
        status,
        hourly_usd: num(pod, "price").filter(|price| valid_price(*price)),
        // While a pod is being created Lium says how far along it is, or at
        // least names the step it is on.
        detail: pod
            .get("create_progress")
            .and_then(|progress| text(progress, "message"))
            .or_else(|| text(pod, "phase")),
        // A one-time template is deleted along with its pod.
        aux: None,
    })
}

fn offer_from(executor: &Value, need: &Need) -> Option<Offer> {
    let id = text(executor, "id")?;
    if need.excludes_reported_cuda(executor, "max_cuda_version") {
        return None;
    }
    // Spot nodes can be reclaimed; only the secure tier is rented.
    if text(executor, "tier").as_deref() != Some("secure") {
        return None;
    }
    if executor
        .get("frequent_rent_failures")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let download_mbps = num(executor, "effective_download_speed_mbps");
    if download_mbps.is_some_and(|mbps| mbps < MIN_DOWNLOAD_MBPS) {
        return None;
    }
    let host_gpu_count = num(executor, "gpu_count").map(to_u32).filter(|&n| n > 0);
    let total = host_gpu_count.unwrap_or(1);
    let available = to_u32(num(executor, "available_gpu_count").unwrap_or(0.0));
    if available < need.gpu_count {
        return None;
    }
    // A node with no minimum rents whole; one with a minimum rents at least
    // that many GPUs.
    match num(executor, "min_gpu_count_for_rental").map(to_u32) {
        Some(minimum) if minimum > need.gpu_count => return None,
        None if total != need.gpu_count => return None,
        _ => {}
    }
    let per_gpu = num(executor, "price_per_gpu").filter(|price| valid_price(*price))?;
    let specs = executor.get("specs")?;
    let gpu = specs.get("gpu")?.get("details")?.get(0)?;
    let share = f64::from(need.gpu_count) / f64::from(total);
    let cores = specs
        .get("cpu")
        .and_then(|cpu| num(cpu, "count"))
        .map(|count| to_u32((count * share).floor()));
    // Memory and disk are reported in kilobytes for the whole node.
    let ram = specs
        .get("ram")
        .and_then(|ram| num(ram, "total"))
        .map(|kilobytes| to_u32((kilobytes / 1e6 * share).floor()));
    let disk = specs
        .get("hard_disk")
        .and_then(|disk| num(disk, "free"))
        .map(|kilobytes| to_u32((kilobytes / 1e6 * share).floor()));
    if cores.is_some_and(|cores| cores < need.min_cpu_cores)
        || ram.is_some_and(|ram| ram < need.min_ram_gb)
        || disk.is_some_and(|disk| disk < need.disk_gb)
    {
        return None;
    }
    Some(Offer {
        cloud: CloudKind::Lium,
        gpu: short_gpu(
            &text(gpu, "name")
                .or_else(|| text(executor, "machine_name"))
                .unwrap_or_default(),
        ),
        gpu_count: need.gpu_count,
        host_gpu_count,
        vram_gb: to_u32(num(gpu, "capacity").unwrap_or(0.0) / 1024.0),
        cpu_cores: cores,
        ram_gb: ram,
        download_mbps: download_mbps.map(to_u32).filter(|&rate| rate > 0),
        hourly_usd: per_gpu * f64::from(need.gpu_count),
        fixed_usd: 0.0,
        region: executor
            .get("location")
            .and_then(|location| text(location, "country_code"))
            .map(|code| code.to_ascii_uppercase()),
        trust: Some("secure".to_string()),
        availability: Some(format!("{available} free")),
        host: Some(id.clone()),
        ask: Some(per_gpu),
        max_hours: None,
        id,
    })
}

#[async_trait]
impl Cloud for Lium {
    fn kind(&self) -> CloudKind {
        CloudKind::Lium
    }

    fn caps(&self) -> CloudCaps {
        caps_of(CloudKind::Lium)
    }

    fn discard_offer_reads_before(&self, since: tokio::time::Instant) {
        self.executor_reads.discard_before(since);
    }

    async fn offers(&self, need: &Need) -> Result<Vec<Offer>, CloudError> {
        let executors = self
            .executor_reads
            .get_or_start((), |()| {
                let api = Arc::clone(&self.api);
                async move {
                    match api
                        .get("/executors?view=summary&reliable_only=true")
                        .await?
                    {
                        Value::Array(rows) => Ok(rows.into()),
                        _ => Err(CloudError::Decode(
                            "Lium executors is not a list".to_string(),
                        )),
                    }
                }
            })
            .await?;
        Ok(executors
            .iter()
            .filter_map(|executor| offer_from(executor, need))
            .collect())
    }

    async fn rent(&self, offer: &Offer, launch: &Launch) -> Result<Rental, CloudError> {
        let ssh_key = throwaway_ssh_key()?;

        let template_id = self.create_template(launch).await?;

        let body = json!({
            "pod_name": launch.name,
            "template_id": template_id,
            "user_public_key": ssh_key,
            "gpu_count": launch.need.gpu_count,
            "termination_hours": TERMINATION_HOURS,
            "expected_price_per_gpu_hour": offer.ask.unwrap_or(offer.hourly_usd),
            "enable_backups": false,
            "enable_jupyter": false,
            "enable_volume_encryption": false,
        });
        self.rent_gate.wait().await;
        let idempotency_key = random_hex(16);
        let reply = self
            .api
            .send_once(
                Method::POST,
                &format!("/executors/{}/rent", offer.id),
                Some(&body),
                Some(("idempotency-key", &idempotency_key)),
            )
            .await;
        // A rent can change stock or reveal a stale price or allocation.
        self.executor_reads.clear();
        let error = match reply {
            Ok(reply) if reply.ok() && reply.json.get("success") != Some(&Value::Bool(false)) => {
                if let Some(pod_id) = text(&reply.json, "pod_id") {
                    return Ok(Rental {
                        id: pod_id,
                        name: Some(launch.name.clone()),
                        state: RentalState::Starting,
                        status: "PENDING".to_string(),
                        hourly_usd: Some(offer.hourly_usd),
                        detail: None,
                        aux: Some(template_id),
                    });
                }
                CloudError::Ambiguous("Lium accepted the rental but returned no pod".to_string())
            }
            Ok(reply) => rent_error(&reply),
            Err(failure) if failure.not_sent => CloudError::Rejected(failure.detail),
            Err(failure) => CloudError::Ambiguous(failure.detail),
        };
        if matches!(error, CloudError::Ambiguous(_)) {
            if let Ok(Some(rental)) = self.find_by_name(&launch.name).await {
                return Ok(Rental {
                    aux: Some(template_id),
                    ..rental
                });
            }
        } else {
            self.delete_template(&template_id).await;
        }
        Err(error)
    }

    async fn reimage(
        &self,
        rental_id: &str,
        aux: Option<&str>,
        launch: &Launch,
    ) -> Result<Rental, CloudError> {
        let template_id = self.create_template(launch).await?;
        let body = json!({
            "template_id": template_id,
        });
        let reply = self
            .api
            .send_once(
                Method::PUT,
                &format!("/pods/{rental_id}/switch-template"),
                Some(&body),
                None,
            )
            .await;
        let error = match reply {
            Ok(reply) if reply.ok() && reply.json.get("success") != Some(&Value::Bool(false)) => {
                if let Some(old_template) = aux
                    && old_template != template_id
                {
                    self.delete_template(old_template).await;
                }
                let rental = pod_to_rental(&reply.json).unwrap_or_else(|| Rental {
                    id: rental_id.to_string(),
                    name: Some(launch.name.clone()),
                    state: RentalState::Starting,
                    status: "REBOOT_PENDING".to_string(),
                    hourly_usd: None,
                    detail: None,
                    aux: Some(template_id.clone()),
                });
                return Ok(Rental {
                    id: rental_id.to_string(),
                    state: RentalState::Starting,
                    aux: Some(template_id),
                    ..rental
                });
            }
            Ok(reply) => {
                let detail = reply.detail();
                match reply.status {
                    401 | 403 => CloudError::Auth(detail),
                    404 => CloudError::NoRoom(detail),
                    408 | 500..=599 => CloudError::Ambiguous(detail),
                    _ => CloudError::Rejected(detail),
                }
            }
            Err(failure) if failure.not_sent => CloudError::Rejected(failure.detail),
            Err(failure) => CloudError::Ambiguous(failure.detail),
        };
        if !matches!(error, CloudError::Ambiguous(_)) {
            self.delete_template(&template_id).await;
        }
        Err(error)
    }

    async fn rentals(&self) -> Result<Vec<Rental>, CloudError> {
        let body = self.api.get("/pods").await?;
        let pods = body
            .as_array()
            .ok_or_else(|| CloudError::Decode("Lium pods is not a list".to_string()))?;
        Ok(pods.iter().filter_map(pod_to_rental).collect())
    }

    async fn end(&self, rental_id: &str, aux: Option<&str>) -> Result<(), CloudError> {
        let ended = self
            .api
            .delete_idempotent(&format!("/pods/{rental_id}"))
            .await;
        self.executor_reads.clear();
        ended?;
        if let Some(template_id) = aux {
            self.delete_template(template_id).await;
        }
        Ok(())
    }

    async fn check(&self) -> Result<Account, CloudError> {
        let body = self.api.get("/users/me").await?;
        let balance = num(&body, "balance");
        Ok(Account {
            balance_usd: balance,
            note: balance.map_or_else(
                || "Key accepted.".to_string(),
                |balance| format!("Key accepted. ${balance:.2} balance."),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn need(gpus: u32) -> Need {
        Need {
            gpu_count: gpus,
            min_vram_gb: 24,
            min_cpu_cores: 4,
            min_ram_gb: 16,
            disk_gb: 40,
            max_hourly_usd: 5.0,
            min_driver_cuda: None,
            min_cuda_version: None,
        }
    }

    fn executor(gpu_count: u32, available: u32, minimum: &Value) -> Value {
        json!({
            "id": "exec-1", "machine_name": "NVIDIA GeForce RTX 4090", "price_per_gpu": 0.5,
            "gpu_count": gpu_count, "available_gpu_count": available,
            "min_gpu_count_for_rental": minimum, "tier": "secure",
            "frequent_rent_failures": false,
            "specs": {
                "cpu": {"count": 64},
                "gpu": {"details": [{"name": "NVIDIA GeForce RTX 4090", "capacity": 24564}]},
                "ram": {"total": 256_000_000.0},
                "hard_disk": {"free": 800_000_000.0}
            },
            "location": {"country_code": "us"}
        })
    }

    #[test]
    fn whole_node_only_matches_exact_gpu_count() {
        assert!(offer_from(&executor(1, 1, &Value::Null), &need(1)).is_some());
        assert!(offer_from(&executor(4, 4, &Value::Null), &need(1)).is_none());
        assert!(offer_from(&executor(4, 4, &Value::Null), &need(4)).is_some());
    }

    #[test]
    fn executor_cuda_support_is_compared_only_with_a_learned_minimum() {
        let mut listing = executor(1, 1, &Value::Null);
        let required = Need {
            min_driver_cuda: Some(13),
            min_cuda_version: None,
            ..need(1)
        };
        for (reported, fits) in [
            (json!(12.9), false),
            (json!("12.10"), false),
            (json!(13.0), true),
            (json!(14), true),
            (Value::Null, true),
            (json!("unknown"), true),
            (json!(0), true),
        ] {
            listing["max_cuda_version"] = reported;
            assert!(offer_from(&listing, &need(1)).is_some());
            assert_eq!(offer_from(&listing, &required).is_some(), fits);
        }
    }

    #[test]
    fn hosts_too_slow_to_pull_an_image_in_time_are_not_offered() {
        let mut slow = executor(1, 1, &Value::Null);
        slow["effective_download_speed_mbps"] = json!(334.2);
        assert!(offer_from(&slow, &need(1)).is_none());
        let mut fast = executor(1, 1, &Value::Null);
        fast["effective_download_speed_mbps"] = json!(1503.0);
        assert_eq!(
            offer_from(&fast, &need(1)).unwrap().download_mbps,
            Some(1503)
        );
        // A host that does not say how fast it is stays on offer.
        let mut unknown = executor(1, 1, &Value::Null);
        unknown["effective_download_speed_mbps"] = Value::Null;
        assert_eq!(offer_from(&unknown, &need(1)).unwrap().download_mbps, None);
    }

    #[test]
    fn partial_node_shares_resources_per_gpu() {
        let offer = offer_from(&executor(4, 3, &json!(1)), &need(2)).expect("offer");
        assert_eq!(offer.gpu, "RTX 4090");
        assert_eq!(offer.gpu_count, 2);
        assert_eq!(offer.host_gpu_count, Some(4));
        assert_eq!(offer.cpu_cores, Some(32));
        assert_eq!(offer.ram_gb, Some(128));
        assert!((offer.hourly_usd - 1.0).abs() < 1e-9);
        assert_eq!(offer.region.as_deref(), Some("US"));
        assert!(offer_from(&executor(4, 1, &json!(1)), &need(2)).is_none());
    }

    #[test]
    fn distinguishes_gpu_count_and_whole_node_refusals_from_node_outages() {
        let error = |code| {
            rent_error(&Reply {
                status: 400,
                json: json!({"success": false, "error": {"code": code}}),
            })
        };
        assert!(matches!(
            error("gpu_count_invalid"),
            CloudError::GpuCountUnavailable(_)
        ));
        assert!(matches!(
            error("gpu_split_not_allowed"),
            CloudError::WholeNodeOnly(_)
        ));
        assert!(matches!(error("node_unavailable"), CloudError::NoRoom(_)));
    }

    #[test]
    fn price_conflicts_read_only_a_positive_structured_gpu_rate() {
        for (value, expected) in [
            (json!(0.21), Some(0.21)),
            (json!("0.22"), Some(0.22)),
            (Value::Null, None),
            (json!(-1), None),
            (json!("inf"), None),
        ] {
            let error = rent_error(&Reply {
                status: 409,
                json: json!({
                    "error": {"code":"price_changed"}, "message": {"price_per_gpu_hour": value}
                }),
            });
            let CloudError::PriceChanged {
                usd_per_gpu_hour, ..
            } = error
            else {
                panic!("expected a price conflict");
            };
            assert_eq!(usd_per_gpu_hour.and_then(|n| n.as_f64()), expected);
        }
    }

    #[test]
    fn image_refusals_and_node_stockouts_have_different_scopes() {
        for code in [
            "image_reference_invalid",
            "image_not_found",
            "image_needs_registry_credentials",
            "image_registry_credentials_refused",
            "image_no_linux_amd64",
        ] {
            let reply = Reply {
                status: 400,
                json: json!({"error":{"code":code}}),
            };
            assert!(
                matches!(rent_error(&reply), CloudError::ImageRejected(_)),
                "{code}"
            );
        }
        // Legacy refusals and a different renter taking the node still move to the next host.
        for body in [
            json!({"message":"taken"}),
            json!({"error":{"code":"node_rent_in_progress"}}),
        ] {
            assert!(matches!(
                rent_error(&Reply {
                    status: 400,
                    json: body
                }),
                CloudError::NoRoom(_)
            ));
        }
    }

    #[tokio::test]
    async fn uncertain_rent_checks_for_its_own_pod_and_keeps_the_template() {
        use axum::{
            Json, Router,
            http::StatusCode,
            routing::{get, post},
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        for (status, code, visible) in [
            (StatusCode::BAD_REQUEST, "own_rent_in_progress", false),
            (StatusCode::CONFLICT, "idempotency_in_progress", false),
            (StatusCode::CONFLICT, "idempotency_outcome_unknown", true),
        ] {
            let reads = Arc::new(AtomicUsize::new(0));
            let deletes = Arc::new(AtomicUsize::new(0));
            let pod_reads = Arc::clone(&reads);
            let template_deletes = Arc::clone(&deletes);
            let api = Router::new()
                .route("/templates", post(async || Json(json!({"id":"t"}))))
                .route(
                    "/executors/exec-1/rent",
                    post(async move || {
                        (status, Json(json!({"success":false,"error":{"code":code}})))
                    }),
                )
                .route(
                    "/pods",
                    get(move || {
                        pod_reads.fetch_add(1, Ordering::Relaxed);
                        async move {
                            let name = if visible { "wanted" } else { "other" };
                            Json(json!([{"pod_name":name,"id":"p","status":"PENDING"}]))
                        }
                    }),
                )
                .route(
                    "/templates/t",
                    axum::routing::delete(move || {
                        template_deletes.fetch_add(1, Ordering::Relaxed);
                        async { StatusCode::NO_CONTENT }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
            let client = Lium::new(reqwest::Client::new(), &base, "test");
            let launch = Launch {
                name: "wanted".into(),
                image: "org/image:test".into(),
                env: std::collections::BTreeMap::new(),
                script: "true".into(),
                need: need(1),
            };
            let offer = offer_from(&executor(1, 1, &Value::Null), &launch.need).unwrap();
            let result = client.rent(&offer, &launch).await;
            if visible {
                let pod = result.unwrap();
                assert_eq!(pod.id, "p");
                assert_eq!(pod.aux.as_deref(), Some("t"));
            } else {
                assert!(matches!(result, Err(CloudError::Ambiguous(_))));
            }
            assert_eq!(reads.load(Ordering::Relaxed), 1);
            assert_eq!(deletes.load(Ordering::Relaxed), 0);
            server.abort();
        }
    }

    #[test]
    fn image_tag_splits_only_after_the_last_slash() {
        assert_eq!(
            split_image("vllm/vllm-openai:latest"),
            ("vllm/vllm-openai", "latest")
        );
        assert_eq!(
            split_image("lmsysorg/sglang"),
            ("lmsysorg/sglang", "latest")
        );
        assert_eq!(
            split_image("registry.local:5000/team/image"),
            ("registry.local:5000/team/image", "latest")
        );
    }

    #[test]
    fn pod_states_cover_lium_words() {
        assert_eq!(pod_state("RUNNING"), RentalState::Running);
        assert_eq!(pod_state("PENDING"), RentalState::Starting);
        assert_eq!(pod_state("CREATION_FAILED"), RentalState::Stopped);
        assert_eq!(pod_state("DELETING"), RentalState::Gone);
    }

    #[test]
    fn a_pod_being_created_reports_its_progress() {
        let pulling = json!({
            "id": "p-1",
            "pod_name": "mr-abc-1",
            "status": "PENDING",
            "phase": "pulling image",
            "create_progress": {
                "stage": "pulling image",
                "message": "Pulling docker image vllm/vllm-openai:latest: 21 of 37 layers done",
            },
        });
        let rental = pod_to_rental(&pulling).expect("rental");
        assert_eq!(rental.state, RentalState::Starting);
        assert_eq!(
            rental.detail.as_deref(),
            Some("Pulling docker image vllm/vllm-openai:latest: 21 of 37 layers done")
        );

        // Without a progress message the step's name is all there is.
        let named = json!({"id": "p-2", "status": "PENDING", "phase": "pulling image", "create_progress": null});
        assert_eq!(
            pod_to_rental(&named).expect("rental").detail.as_deref(),
            Some("pulling image")
        );
    }

    #[tokio::test]
    async fn reimage_creates_new_template_switches_pod_and_deletes_old_template() {
        use axum::{
            Json, Router,
            http::StatusCode,
            routing::{delete, post, put},
        };
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};

        let switched = Arc::new(Mutex::new(None::<Value>));
        let deleted = Arc::new(Mutex::new(Vec::<String>::new()));
        let switched_clone = Arc::clone(&switched);
        let deleted_clone = Arc::clone(&deleted);

        let api = Router::new()
            .route("/templates", post(async || Json(json!({"id": "tpl-new"}))))
            .route(
                "/pods/pod-9/switch-template",
                put(move |Json(body): Json<Value>| {
                    *switched_clone.lock().unwrap() = Some(body);
                    async { Json(json!({"id": "pod-9", "status": "REBOOT_PENDING"})) }
                }),
            )
            .route(
                "/templates/{id}",
                delete(
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        deleted_clone.lock().unwrap().push(id);
                        async { StatusCode::NO_CONTENT }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });

        let client = Lium::new(reqwest::Client::new(), &base, "key");
        let launch = Launch {
            name: "mr-1".into(),
            image: "lmsysorg/sglang:v0.5".into(),
            script: "true".into(),
            env: BTreeMap::new(),
            need: need(1),
        };
        let rental = client
            .reimage("pod-9", Some("tpl-old"), &launch)
            .await
            .expect("reimage");
        assert_eq!(rental.id, "pod-9");
        assert_eq!(rental.aux.as_deref(), Some("tpl-new"));
        assert_eq!(
            switched.lock().unwrap().clone(),
            Some(json!({"template_id": "tpl-new"}))
        );
        assert_eq!(deleted.lock().unwrap().as_slice(), &["tpl-old"]);
        server.abort();
    }
}
