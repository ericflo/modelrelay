//! `RunPod`: pods rented by GPU type from the secure or community cloud.

use std::num::NonZeroU32;
use std::sync::Arc;

use async_trait::async_trait;
use modelrelay_protocol::fleet_api::CloudKind;
use reqwest::Method;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::http::{Api, PendingReads, SharedRead, encode_script, num, text, to_u32, valid_price};
use super::{
    Account, BOOT_COMMAND, BOOT_ENV, Cloud, CloudCaps, CloudError, Launch, Need, Offer, Rental,
    RentalState, caps_of, short_gpu,
};

const MAX_LIST_PAGES: usize = 50;

// RunPod filters stock and places pods using the same per-GPU requirements.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GpuRequirements {
    count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_ram_per_gpu: Option<NonZeroU32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_vcpu_count_per_gpu: Option<NonZeroU32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_cuda_version: Option<String>,
}

impl From<&Need> for GpuRequirements {
    fn from(need: &Need) -> Self {
        let count = need.gpu_count.max(1);
        let (cores, ram) = per_gpu_host_minima(count, need.min_cpu_cores, need.min_ram_gb);
        Self {
            count,
            min_ram_per_gpu: NonZeroU32::new(ram),
            min_vcpu_count_per_gpu: NonZeroU32::new(cores),
            min_cuda_version: need
                .effective_min_cuda()
                .map(|(major, minor)| format!("{major}.{minor}")),
        }
    }
}

pub(crate) fn per_gpu_host_minima(gpus: u32, cpu: u32, ram: u32) -> (u32, u32) {
    let count = gpus.max(1);
    (cpu.div_ceil(count), ram.div_ceil(count))
}

/// A `RunPod` account.
#[derive(Debug)]
pub struct RunPod {
    api: Arc<Api>,
    catalogs: PendingReads<String, Result<Arc<[Value]>, CloudError>>,
}

impl RunPod {
    /// A client for the API at `base` with `key`.
    #[must_use]
    pub fn new(client: reqwest::Client, base: &str, key: &str) -> Self {
        Self {
            api: Arc::new(Api::new(
                client,
                CloudKind::Runpod,
                base,
                "authorization",
                format!("Bearer {key}"),
            )),
            catalogs: PendingReads::new(),
        }
    }

    fn catalog(&self, cloud: &str, filters: &str) -> SharedRead<Result<Arc<[Value]>, CloudError>> {
        let path =
            format!("/catalog/gpus?include=AVAILABILITY&product=POD&cloud={cloud}&{filters}");
        self.catalogs.get_or_start(path, |path| {
            let api = Arc::clone(&self.api);
            async move {
                let mut body = api.get(&path).await?;
                body.get_mut("gpus")
                    .and_then(Value::as_array_mut)
                    .map(|rows| std::mem::take(rows).into())
                    .ok_or_else(|| {
                        CloudError::Decode("RunPod catalog has no `gpus` list".to_string())
                    })
            }
        })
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
}

fn pod_state(status: &str) -> RentalState {
    match status.to_ascii_uppercase().as_str() {
        "RUNNING" => RentalState::Running,
        "PROVISIONING" | "STARTING" | "CREATED" => RentalState::Starting,
        "EXITED" | "ERROR" | "STOPPED" | "FAILED" => RentalState::Stopped,
        "TERMINATED" => RentalState::Gone,
        _ => RentalState::Unknown,
    }
}

fn pod_to_rental(pod: &Value) -> Option<Rental> {
    let id = text(pod, "id")?;
    let status = text(pod, "status")
        .or_else(|| text(pod, "desiredStatus"))
        .unwrap_or_default();
    Some(Rental {
        id,
        name: text(pod, "name"),
        state: pod_state(&status),
        status,
        hourly_usd: num(pod, "cost").filter(|cost| valid_price(*cost)),
        detail: None,
        aux: None,
    })
}

fn sounds_like_no_capacity(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    ["no available", "out of stock", "capacity", "no instances"]
        .iter()
        .any(|needle| lower.contains(needle))
}

#[async_trait]
impl Cloud for RunPod {
    fn kind(&self) -> CloudKind {
        CloudKind::Runpod
    }

    fn caps(&self) -> CloudCaps {
        caps_of(CloudKind::Runpod)
    }

    fn discard_offer_reads_before(&self, since: tokio::time::Instant) {
        self.catalogs.discard_before(since);
    }

    async fn offers(&self, need: &Need) -> Result<Vec<Offer>, CloudError> {
        self.offers_for_model(need, &[]).await
    }

    async fn offers_for_model(
        &self,
        need: &Need,
        gpu_models: &[String],
    ) -> Result<Vec<Offer>, CloudError> {
        self.offers_until(
            need,
            gpu_models,
            Instant::now() + super::http::REQUEST_TIMEOUT,
        )
        .await
    }

    async fn offers_until(
        &self,
        need: &Need,
        gpu_models: &[String],
        deadline: Instant,
    ) -> Result<Vec<Offer>, CloudError> {
        let gpu_requirements = GpuRequirements::from(need);
        let filters = serde_urlencoded::to_string(&gpu_requirements)
            .map_err(|error| CloudError::Decode(format!("RunPod GPU requirements: {error}")))?;
        let (secure, community) = tokio::join!(
            super::by_quote_deadline(deadline, self.catalog("SECURE", &filters)),
            super::by_quote_deadline(deadline, self.catalog("COMMUNITY", &filters))
        );
        let (catalogs, partial) = match (secure, community) {
            (Ok(secure), Ok(community)) => ([secure, community], None),
            (Ok(secure), Err(error)) => ([secure, Arc::from([])], Some(("community", error))),
            (Err(error), Ok(community)) => ([Arc::from([]), community], Some(("secure", error))),
            (Err(_), Err(auth @ CloudError::Auth(_))) => return Err(auth),
            (Err(error), Err(_)) => return Err(error),
        };
        let mut offers = Vec::new();
        for (catalog, price_key) in catalogs.into_iter().zip(["secure", "community"]) {
            for gpu in catalog.iter() {
                let Some(id) = text(gpu, "id") else {
                    continue;
                };
                let availability = text(gpu, "availability").unwrap_or_default();
                if availability.is_empty() || availability.eq_ignore_ascii_case("NONE") {
                    continue;
                }
                let Some(price) = gpu
                    .get("price")
                    .and_then(|prices| num(prices, price_key))
                    .filter(|price| valid_price(*price))
                else {
                    continue;
                };
                let maker = text(gpu, "manufacturer").unwrap_or_default();
                if !maker.is_empty() && !maker.eq_ignore_ascii_case("nvidia") {
                    continue;
                }
                let name = text(gpu, "name").unwrap_or_else(|| id.clone());
                offers.push(Offer {
                    cloud: CloudKind::Runpod,
                    gpu: short_gpu(&name),
                    gpu_count: gpu_requirements.count,
                    host_gpu_count: None,
                    vram_gb: to_u32(num(gpu, "memory").unwrap_or(0.0)),
                    // The catalog checks the requested minima across hosts.
                    // The concrete allocation is known only after rental.
                    cpu_cores: None,
                    ram_gb: None,
                    download_mbps: None,
                    hourly_usd: price * f64::from(gpu_requirements.count),
                    fixed_usd: 0.0,
                    region: None,
                    trust: Some(price_key.to_string()),
                    availability: Some(availability.to_ascii_lowercase()),
                    host: Some(format!("{id}@{price_key}")),
                    ask: Some(price),
                    max_hours: None,
                    id,
                });
            }
        }
        if let Some((tier, error)) = partial {
            tracing::warn!(tier, %error, "RunPod GPU catalog lookup failed");
            if !offers
                .iter()
                .any(|offer| super::rank::unfit_reason(offer, need, gpu_models).is_none())
            {
                return Err(CloudError::IncompleteCatalog(format!("{tier}: {error}")));
            }
        }
        Ok(offers)
    }

    async fn rent(&self, offer: &Offer, launch: &Launch) -> Result<Rental, CloudError> {
        let mut gpu = json!(GpuRequirements::from(&launch.need));
        gpu["id"] = json!(offer.id);
        let mut env = serde_json::Map::new();
        for (key, value) in &launch.env {
            env.insert(key.clone(), Value::String(value.clone()));
        }
        env.insert(
            BOOT_ENV.to_string(),
            Value::String(encode_script(&launch.script)),
        );
        let body = json!({
            "name": launch.name,
            "image": launch.image,
            "cloud": offer.trust.as_deref().unwrap_or("secure").to_ascii_uppercase(),
            "gpu": gpu,
            "disk": launch.need.disk_gb.max(20),
            "env": env,
            "entrypoint": ["bash", "-c"],
            "cmd": [BOOT_COMMAND],
        });

        let reply = match self
            .api
            .send_once(Method::POST, "/pods", Some(&body), None)
            .await
        {
            Ok(reply) => reply,
            Err(failure) if failure.not_sent => {
                return Err(CloudError::Rejected(failure.detail));
            }
            Err(failure) => {
                return match self.find_by_name(&launch.name).await {
                    Ok(Some(rental)) => Ok(rental),
                    _ => Err(CloudError::Ambiguous(failure.detail)),
                };
            }
        };

        let detail = reply.detail();
        match reply.status {
            200..=299 => {
                if let Some(rental) = pod_to_rental(&reply.json) {
                    return Ok(Rental {
                        name: Some(launch.name.clone()),
                        state: RentalState::Starting,
                        ..rental
                    });
                }
                match self.find_by_name(&launch.name).await {
                    Ok(Some(rental)) => Ok(rental),
                    _ => Err(CloudError::Ambiguous(
                        "RunPod accepted the pod but returned no ID".to_string(),
                    )),
                }
            }
            401 => Err(CloudError::Auth(detail)),
            // 400: no machine fits. 403: this GPU type is not open to the
            // account. 404/409/422: the type or its stock moved.
            400 | 403 | 404 | 409 | 422 => Err(CloudError::NoRoom(detail)),
            408 | 500..=599 => {
                if sounds_like_no_capacity(&detail) {
                    return Err(CloudError::NoRoom(detail));
                }
                match self.find_by_name(&launch.name).await {
                    Ok(Some(rental)) => Ok(rental),
                    _ => Err(CloudError::Ambiguous(detail)),
                }
            }
            _ => Err(CloudError::Rejected(detail)),
        }
    }

    async fn reimage(
        &self,
        rental_id: &str,
        _aux: Option<&str>,
        launch: &Launch,
    ) -> Result<Rental, CloudError> {
        let mut env = serde_json::Map::new();
        for (key, value) in &launch.env {
            env.insert(key.clone(), Value::String(value.clone()));
        }
        env.insert(
            BOOT_ENV.to_string(),
            Value::String(encode_script(&launch.script)),
        );
        let body = json!({
            "image": launch.image,
            "env": env,
            "entrypoint": ["bash", "-c"],
            "cmd": [BOOT_COMMAND],
        });
        let reply = match self
            .api
            .send_once(
                Method::PATCH,
                &format!("/pods/{rental_id}"),
                Some(&body),
                None,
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
                let rental = pod_to_rental(&reply.json).unwrap_or_else(|| Rental {
                    id: rental_id.to_string(),
                    name: Some(launch.name.clone()),
                    state: RentalState::Starting,
                    status: "STARTING".to_string(),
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
        let mut rentals = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let path = match &cursor {
                Some(cursor) => format!("/pods?limit=1000&cursor={cursor}"),
                None => "/pods?limit=1000".to_string(),
            };
            let body = self.api.get(&path).await?;
            let pods = body
                .get("pods")
                .and_then(Value::as_array)
                .ok_or_else(|| CloudError::Decode("RunPod pod list has no `pods`".to_string()))?;
            rentals.extend(pods.iter().filter_map(pod_to_rental));
            let pagination = body.get("pagination");
            let has_next = pagination
                .and_then(|page| page.get("hasNextPage"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let next = pagination.and_then(|page| text(page, "nextCursor"));
            match next {
                Some(next) if has_next && cursor.as_deref() != Some(&next) => cursor = Some(next),
                _ => return Ok(rentals),
            }
        }
        Err(CloudError::Decode(
            "RunPod pod list did not end".to_string(),
        ))
    }

    async fn end(&self, rental_id: &str, _aux: Option<&str>) -> Result<(), CloudError> {
        self.api
            .delete_idempotent(&format!("/pods/{rental_id}"))
            .await
    }

    async fn check(&self) -> Result<Account, CloudError> {
        self.catalog("SECURE", "").await?;
        self.api.get("/pods?limit=1").await?;
        Ok(Account {
            balance_usd: None,
            note: "Key accepted. RunPod does not report a balance through this API.".to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pod_states_map_to_rental_states() {
        assert_eq!(pod_state("RUNNING"), RentalState::Running);
        assert_eq!(pod_state("provisioning"), RentalState::Starting);
        assert_eq!(pod_state("EXITED"), RentalState::Stopped);
        assert_eq!(pod_state("TERMINATED"), RentalState::Gone);
        assert_eq!(pod_state("SOMETHING_NEW"), RentalState::Unknown);
    }

    #[test]
    fn pod_without_id_is_not_a_rental() {
        assert!(pod_to_rental(&json!({"name": "x"})).is_none());
        let rental = pod_to_rental(&json!({
            "id": "abc", "name": "mr-1", "status": "RUNNING", "cost": 0.69
        }))
        .expect("rental");
        assert_eq!(rental.id, "abc");
        assert_eq!(rental.hourly_usd, Some(0.69));
    }

    #[tokio::test]
    async fn reimage_patches_pod_with_new_image_and_boot_payload() {
        use axum::{Json, Router, routing::patch};
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};

        let seen = Arc::new(Mutex::new(None::<Value>));
        let seen_clone = Arc::clone(&seen);
        let api = Router::new().route(
            "/pods/pod-42",
            patch(move |Json(body): Json<Value>| {
                *seen_clone.lock().unwrap() = Some(body);
                async {
                    Json(json!({
                        "id": "pod-42",
                        "name": "mr-1",
                        "status": "PROVISIONING",
                        "cost": 0.69
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });

        let client = RunPod::new(reqwest::Client::new(), &base, "key");
        let launch = Launch {
            name: "mr-1".into(),
            image: "lmsysorg/sglang:latest".into(),
            script: "echo hi".into(),
            env: BTreeMap::from([("FOO".into(), "bar".into())]),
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
            .reimage("pod-42", None, &launch)
            .await
            .expect("reimage");
        assert_eq!(rental.id, "pod-42");
        assert_eq!(rental.state, RentalState::Starting);
        let body = seen.lock().unwrap().clone().expect("request body");
        assert_eq!(body["image"], "lmsysorg/sglang:latest");
        assert_eq!(body["env"]["FOO"], "bar");
        assert!(body["env"][BOOT_ENV].as_str().is_some());
        assert_eq!(body["entrypoint"], json!(["bash", "-c"]));
        assert_eq!(body["cmd"], json!([BOOT_COMMAND]));
        server.abort();
    }

    #[test]
    fn gpu_requirements_preserves_minor_cuda_version() {
        let need = Need {
            gpu_count: 1,
            min_vram_gb: 16,
            min_cpu_cores: 4,
            min_ram_gb: 16,
            disk_gb: 25,
            max_hourly_usd: 1.4,
            min_driver_cuda: None,
            min_cuda_version: Some("12.8".into()),
        };
        let req = GpuRequirements::from(&need);
        assert_eq!(req.min_cuda_version.as_deref(), Some("12.8"));

        let higher_floor = Need {
            min_driver_cuda: Some(13),
            ..need
        };
        assert_eq!(
            GpuRequirements::from(&higher_floor)
                .min_cuda_version
                .as_deref(),
            Some("13.0")
        );
    }
}
