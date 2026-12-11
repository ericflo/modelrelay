//! Exercise the offer adapters over HTTP, including how many independent
//! requests are in flight while a cold caller waits for a price comparison.
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::extract::Query;
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::routing::{get, post};
use axum::{Json, Router};
use modelrelay_fleet::cloud::{Cloud, CloudError, Need, RunPod, Salad};
use serde_json::{Value, json};

#[derive(Default)]
struct Requests {
    count: AtomicUsize,
    active: AtomicUsize,
    peak: AtomicUsize,
}

async fn serve(app: Router) -> (String, Arc<Requests>) {
    let requests = Arc::new(Requests::default());
    let log = Arc::clone(&requests);
    let app = app.layer(middleware::from_fn(move |request, next: Next| {
        let log = Arc::clone(&log);
        async move {
            log.count.fetch_add(1, Ordering::Relaxed);
            let active = log.active.fetch_add(1, Ordering::Relaxed) + 1;
            log.peak.fetch_max(active, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(75)).await;
            let response = next.run(request).await;
            log.active.fetch_sub(1, Ordering::Relaxed);
            response
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, requests)
}

fn need() -> Need {
    Need {
        gpu_count: 1,
        min_vram_gb: 16,
        min_cpu_cores: 4,
        min_ram_gb: 16,
        disk_gb: 80,
        max_hourly_usd: 1.0,
        min_driver_cuda: None,
    }
}

#[tokio::test]
async fn runpod_reads_both_catalogs_and_preserves_their_quotes() {
    let app = Router::new().route(
        "/catalog/gpus",
        get(async |Query(query): Query<HashMap<String, String>>| {
            let tier = &query["cloud"];
            Json(json!({"gpus": [{
                "id": tier, "name": "RTX 4090", "memory": 24, "availability": "HIGH",
                "price": {"secure": 0.32, "community": 0.22}
            }]}))
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = RunPod::new(reqwest::Client::new(), &base, "test");
    let start = Instant::now();
    let offers = cloud.offers(&need()).await.unwrap();
    eprintln!("RunPod offer lookup {:?}", start.elapsed());
    assert_eq!(
        offers
            .iter()
            .map(|o| (o.id.as_str(), o.hourly_usd))
            .collect::<Vec<_>>(),
        [("SECURE", 0.32), ("COMMUNITY", 0.22)]
    );
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);
    assert_eq!(requests.peak.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn runpod_keeps_a_catalog_failure_visible_to_placement() {
    let app = Router::new().route(
        "/catalog/gpus",
        get(async |Query(query): Query<HashMap<String, String>>| {
            if query["cloud"] == "COMMUNITY" {
                (StatusCode::UNAUTHORIZED, Json(json!({"message":"denied"})))
            } else {
                (StatusCode::OK, Json(json!({"gpus":[]})))
            }
        }),
    );
    let (base, _) = serve(app).await;
    let cloud = RunPod::new(reqwest::Client::new(), &base, "test");
    assert!(matches!(
        cloud.offers(&need()).await,
        Err(CloudError::Auth(_))
    ));
}

fn salad_catalog() -> Router {
    let classes = (0..8)
        .map(|i| {
            json!({
                "id": format!("card-{i}"),
                "name": if i == 7 { "RTX 5090 (32 GB)" } else { "RTX 4090 (24 GB)" },
                "prices": [{"priority":"high","price": f64::from(i + 1) / 10.0}]
            })
        })
        .collect::<Vec<_>>();
    Router::new()
        .route(
            "/organizations/org/gpu-classes",
            get(async move || Json(json!({"items": classes}))),
        )
        .route(
            "/organizations/org/availability/sce-gpu-availability",
            post(async |Json(body): Json<Value>| {
                let available = match body["gpu_classes"][0].as_str().unwrap() {
                    "card-1" => json!({"available_gpu_high": 0}),
                    "card-2" => json!({}),
                    _ => json!({"available_gpu_high": 3}),
                };
                Json(available)
            }),
        )
}

#[tokio::test]
async fn salad_checks_six_classes_and_keeps_unknown_stock() {
    let (base, requests) = serve(salad_catalog()).await;
    let cloud = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
    let start = Instant::now();
    let offers = cloud.offers_for_model(&need(), &[]).await.unwrap();
    eprintln!("Salad offer lookup {:?}", start.elapsed());
    assert_eq!(
        offers
            .iter()
            .map(|o| (o.id.as_str(), o.availability.as_deref()))
            .collect::<Vec<_>>(),
        [
            ("card-0", Some("3 free")),
            ("card-2", Some("unknown")),
            ("card-3", Some("3 free")),
            ("card-4", Some("3 free")),
            ("card-5", Some("3 free"))
        ]
    );
    assert_eq!(requests.count.load(Ordering::Relaxed), 7);
    assert_eq!(requests.peak.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn salad_uses_its_stock_checks_on_requested_gpu_models() {
    let (base, requests) = serve(salad_catalog()).await;
    let cloud = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
    let offers = cloud
        .offers_for_model(&need(), &["rtx5090".into()])
        .await
        .unwrap();
    assert_eq!(offers.len(), 1);
    assert_eq!(offers[0].id, "card-7");
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);
    let missing = cloud
        .offers_for_model(&need(), &["H100".into()])
        .await
        .unwrap();
    assert_eq!(missing.len(), 0);
    assert_eq!(requests.count.load(Ordering::Relaxed), 3);
}
