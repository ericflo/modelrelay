//! Exercise the offer adapters over HTTP, including how many independent
//! requests are in flight while a cold caller waits for a price comparison.
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::extract::Query;
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::routing::{get, post};
use axum::{Json, Router};
use modelrelay_fleet::cloud::rank::rank;
use modelrelay_fleet::cloud::{
    Clore, Cloud, CloudError, Launch, Lium, Need, Offer, RunPod, Salad, Vast,
};
use modelrelay_protocol::fleet_api::CloudKind;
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
        min_cuda_version: None,
    }
}

#[tokio::test]
async fn clore_shares_only_in_flight_inventory_and_filters_for_each_reader() {
    let revision = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route("/marketplace", get(move || {
        let revision = revision.fetch_add(1, Ordering::Relaxed);
        async move {
            let servers: Vec<_> = [1, 2].into_iter().map(|count| json!({
                "id": format!("{count}-{revision}"), "mrl": 24,
                "price": {"on_demand": {"USD-Blockchain": 4.8}},
                "specs": {"gpu": format!("{count}x NVIDIA RTX 4090"), "gpuram":24, "net":{"down":200}}
            })).collect();
            Json(json!({"code":0, "servers":servers}))
        }
    }));
    let (base, requests) = serve(app).await;
    let cloud = Clore::new(reqwest::Client::new(), &base, "test");
    let one = need();
    let two = Need {
        gpu_count: 2,
        ..need()
    };
    let mut cancelled = Box::pin(cloud.offers(&one));
    let mut single = Box::pin(cloud.offers(&one));
    let mut double = Box::pin(cloud.offers(&two));
    assert!(futures_util::poll!(&mut cancelled).is_pending());
    assert!(futures_util::poll!(&mut single).is_pending());
    assert!(futures_util::poll!(&mut double).is_pending());
    drop(cancelled);
    let (single, double) = tokio::join!(single, double);
    assert_eq!(single.unwrap()[0].id, "1-0");
    assert_eq!(double.unwrap()[0].id, "2-0");
    assert_eq!(requests.count.load(Ordering::Relaxed), 1);
    assert_eq!(cloud.offers(&one).await.unwrap()[0].id, "1-1");
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);
}

fn lium_executor(available: u32, rate: f64) -> Value {
    json!([{"id":"host", "tier":"secure", "price_per_gpu":rate, "gpu_count":2,
        "min_gpu_count_for_rental":1, "available_gpu_count":available,
        "specs":{"gpu":{"details":[{"name":"RTX 3090","capacity":24576}]}}}])
}

#[tokio::test]
async fn lium_overlapping_searches_share_inventory_but_keep_their_needs_and_deadlines() {
    let revision = Arc::new(AtomicUsize::new(0));
    let (base, requests) = serve(Router::new().route(
        "/executors",
        get(move || {
            let first = revision.fetch_add(1, Ordering::Relaxed) == 0;
            async move {
                Json(if first {
                    lium_executor(2, 0.20)
                } else {
                    lium_executor(1, 0.25)
                })
            }
        }),
    ))
    .await;
    let cloud = Lium::new(reqwest::Client::new(), &base, "test");
    let one = need();
    let two = Need {
        gpu_count: 2,
        ..need()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_millis(10);
    let (expired, single, double) = tokio::join!(
        cloud.offers_until(&one, &[], deadline),
        cloud.offers(&one),
        cloud.offers(&two),
    );
    assert!(matches!(expired, Err(CloudError::Transport(_))));
    assert_eq!(single.unwrap()[0].hourly_usd.to_bits(), 0.20_f64.to_bits());
    assert_eq!(double.unwrap()[0].hourly_usd.to_bits(), 0.40_f64.to_bits());
    assert_eq!(requests.count.load(Ordering::Relaxed), 1);
    let (single, double) = tokio::join!(cloud.offers(&one), cloud.offers(&two));
    assert_eq!(single.unwrap()[0].hourly_usd.to_bits(), 0.25_f64.to_bits());
    assert_eq!(double.unwrap(), []);
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn lium_refreshes_after_a_rent_refusal_even_with_an_older_preview_in_flight() {
    refresh_inventory_after_refusal(CloudKind::Lium).await;
}

#[tokio::test]
async fn clore_refreshes_the_daily_ask_after_a_price_refusal_during_a_preview() {
    refresh_inventory_after_refusal(CloudKind::Clore).await;
}

#[tokio::test]
async fn vast_refreshes_after_an_ask_disappears_even_with_an_older_preview_in_flight() {
    refresh_inventory_after_refusal(CloudKind::Vast).await;
}

async fn refresh_inventory_after_refusal(kind: CloudKind) {
    let revision = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let preview_started = Arc::clone(&started);
    let resume_preview = Arc::clone(&resume);
    let inventory = move || {
        let version = revision.fetch_add(1, Ordering::Relaxed);
        let started = Arc::clone(&preview_started);
        let resume = Arc::clone(&resume_preview);
        async move {
            if version == 1 {
                started.notify_one();
                resume.notified().await;
            }
            let price = if version < 2 { 0.20 } else { 0.25 };
            Json(match kind {
                CloudKind::Clore => json!({"code":0, "servers":[{
                    "id":101, "mrl":24, "price":{"on_demand":{"USD-Blockchain":price * 24.0 / 1.05}},
                    "specs":{"gpu":"1x NVIDIA RTX 3090","gpuram":24,"net":{"down":800}}
                }]}),
                CloudKind::Lium => lium_executor(1, price),
                CloudKind::Vast => json!({"offers":[{
                    "id": if version < 2 { 101 } else { 102 },
                    "gpu_name":"RTX 3090", "dph_total":price
                }]}),
                _ => unreachable!(),
            })
        }
    };
    let api = Router::new()
        .route("/executors", get(inventory.clone()))
        .route("/marketplace", get(inventory.clone()))
        .route(
            "/my_orders",
            get(async || Json(json!({"code":0,"orders":[]}))),
        )
        .route(
            "/create_order",
            post(async || Json(json!({"code":6,"error":"price_not_matching"}))),
        )
        .route("/api/v0/bundles/", post(inventory))
        .route(
            "/api/v0/asks/{id}/",
            axum::routing::put(async || StatusCode::GONE),
        )
        .route("/templates", post(async || Json(json!({"id":"template"}))))
        .route(
            "/templates/{id}",
            axum::routing::delete(async || StatusCode::NO_CONTENT),
        )
        .route(
            "/executors/{id}/rent",
            post(async || {
                (
                    StatusCode::CONFLICT,
                    Json(json!({"error":{"code":"price_changed"}})),
                )
            }),
        );
    let (base, _) = serve(api).await;
    let cloud: Box<dyn Cloud> = match kind {
        CloudKind::Clore => Box::new(Clore::new(reqwest::Client::new(), &base, "test")),
        CloudKind::Lium => Box::new(Lium::new(reqwest::Client::new(), &base, "test")),
        CloudKind::Vast => Box::new(Vast::new(reqwest::Client::new(), &base, "test")),
        _ => unreachable!(),
    };
    let launch = Launch {
        name: "cold".into(),
        image: "runtime".into(),
        script: "true".into(),
        env: BTreeMap::new(),
        need: need(),
    };
    let offers = cloud.offers(&launch.need).await.unwrap();
    let rerent_lookup = async {
        started.notified().await;
        assert!(matches!(
            (kind, cloud.rent(&offers[0], &launch).await),
            (
                CloudKind::Clore | CloudKind::Lium,
                Err(CloudError::PriceChanged {
                    usd_per_gpu_hour: None,
                    ..
                })
            ) | (CloudKind::Vast, Err(CloudError::NoRoom(_)))
        ));
        let fresh = cloud.offers(&launch.need).await.unwrap();
        resume.notify_one();
        assert!((fresh[0].hourly_usd - 0.25).abs() < 1e-9);
    };
    tokio::time::timeout(Duration::from_secs(8), async {
        let (old, ()) = tokio::join!(cloud.offers(&launch.need), rerent_lookup);
        assert!((old.unwrap()[0].hourly_usd - 0.20).abs() < 1e-9);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn vast_shares_the_first_page_but_refines_for_each_callers_eligible_hosts() {
    use futures_util::FutureExt as _;
    let app = Router::new().route(
        "/api/v0/bundles/",
        post(async |Json(q): Json<Value>| {
            let ask = |id| {
                json!({"id":id, "machine_id":id, "gpu_name":"RTX 4060 Ti",
            "gpu_ram":16384, "dph_total":0.19})
            };
            let rows: Vec<_> = if let Some(skip) = q["id"]["notin"].as_array() {
                assert_eq!(skip.len(), 199);
                let kept = if skip.contains(&json!(1)) { 2 } else { 1 };
                assert!(!skip.contains(&json!(kept)));
                vec![ask(200 + kept)]
            } else {
                (1..=200).map(ask).collect()
            };
            Json(json!({"offers":rows}))
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = Vast::new(reqwest::Client::new(), &base, "test");
    let wanted = need();
    let keep = |ids: [&'static str; 2]| {
        move |mut offers: Vec<Offer>| {
            offers.retain(|offer| ids.contains(&offer.id.as_str()));
            std::future::ready(offers).boxed()
        }
    };
    let a = keep(["1", "201"]);
    let b = keep(["2", "202"]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let (a, b) = tokio::join!(
        cloud.placement_offers(&wanted, &[], deadline, &a),
        cloud.placement_offers(&wanted, &[], deadline, &b),
    );
    let ids = |rows: Vec<Offer>| rows.into_iter().map(|offer| offer.id).collect::<Vec<_>>();
    assert_eq!(ids(a.unwrap()), ["1", "201"]);
    assert_eq!(ids(b.unwrap()), ["2", "202"]);
    assert_eq!(requests.count.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn vast_shares_only_matching_search_caps_and_fetches_new_prices_after_completion() {
    let revision = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/api/v0/bundles/",
        post(move |Json(q): Json<Value>| {
            let read = revision.fetch_add(1, Ordering::Relaxed);
            async move {
                let price = if q["dph_total"]["lte"] == 0.30 {
                    0.18
                } else if read < 2 {
                    0.21
                } else {
                    0.25
                };
                Json(json!({"offers":[{"id":1,"gpu_name":"RTX 3090","dph_total":price}]}))
            }
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = Vast::new(reqwest::Client::new(), &base, "test");
    let broad = need();
    let capped = Need {
        max_hourly_usd: 0.30,
        ..need()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_millis(10);
    let (expired, normal, cheap) = tokio::join!(
        cloud.offers_until(&broad, &[], deadline),
        cloud.offers(&broad),
        cloud.offers(&capped),
    );
    assert!(matches!(expired, Err(CloudError::Transport(_))));
    assert_eq!(normal.unwrap()[0].hourly_usd.to_bits(), 0.21_f64.to_bits());
    assert_eq!(cheap.unwrap()[0].hourly_usd.to_bits(), 0.18_f64.to_bits());
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);
    assert_eq!(
        cloud.offers(&broad).await.unwrap()[0].hourly_usd.to_bits(),
        0.25_f64.to_bits()
    );
    assert_eq!(requests.count.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn vast_finds_hidden_gpu_families_and_reuses_only_their_names() {
    let lookups = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/api/v0/bundles/",
        post(move |Json(q): Json<Value>| {
            let n = lookups.fetch_add(1, Ordering::Relaxed);
            async move {
                assert_eq!(q["num_gpus"], json!({"eq":1}));
                assert_eq!(q["dph_total"], json!({"lte":1.0}));
                let excluded = q["gpu_name"]["notin"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let ask = |id: u64, name: &str, price: f64, location: &str| {
                    json!({
                        "id": id, "gpu_name":name, "gpu_ram":24576, "num_gpus":1,
                        "dph_total":price, "geolocation":location, "machine_id":id
                    })
                };
                let rows = match n {
                    0 => {
                        assert_eq!(excluded, Vec::<Value>::new());
                        vec![
                            ask(1, "RTX 3090", 0.1, "US"),
                            ask(2, "Q RTX 8000", 0.12, "US"),
                            ask(3, "RTX A6000", 0.25, "CN"),
                        ]
                    }
                    1 | 2 => {
                        // The GPU in the wrong region is still eligible on another host.
                        assert_eq!(excluded, [json!("Q RTX 8000"), json!("RTX 3090")]);
                        vec![
                            ask(4, "RTX A6000", if n == 1 { 0.35 } else { 0.29 }, "DE"),
                            ask(5, "RTX A6000 Ada", 0.40, "US"),
                        ]
                    }
                    3 => {
                        assert_eq!(
                            excluded,
                            [
                                json!("RTX 3090"),
                                json!("RTX A6000"),
                                json!("RTX A6000 Ada")
                            ]
                        );
                        vec![ask(2, "Q RTX 8000", 0.12, "US")]
                    }
                    _ => {
                        assert_eq!(excluded, [json!("Q RTX 8000")]);
                        vec![ask(6, "previously unseen GPU", 0.15, "US")]
                    }
                };
                Json(json!({"offers":rows}))
            }
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = Vast::new(reqwest::Client::new(), &base, "test");
    let wanted = ["a-6000".to_string()];
    let first = cloud.offers_for_model(&need(), &wanted).await.unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);
    let second = cloud.offers_for_model(&need(), &wanted).await.unwrap();
    assert_eq!(second[0].hourly_usd.to_bits(), 0.29_f64.to_bits());
    assert_eq!(requests.count.load(Ordering::Relaxed), 3);
    let explicit = cloud
        .offers_for_model(&need(), &["q_rtx8000".into()])
        .await
        .unwrap();
    assert_eq!(explicit[0].id, "2");
    let any = cloud.offers_for_model(&need(), &[]).await.unwrap();
    assert_eq!(any[0].id, "6");
}

#[tokio::test]
async fn vast_keeps_local_region_checks_when_the_search_filter_is_ignored_or_refused() {
    for refuses in [false, true] {
        let completed = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route("/api/v0/bundles/", post(async move |Json(q): Json<Value>| {
            assert_eq!(q["dph_total"]["lte"], 1.0);
            assert_eq!(q["order"], json!([["dph_total","asc"]]));
            if completed.load(Ordering::Relaxed) > 0 {
                assert_eq!(q["gpu_name"]["notin"], json!(["Tesla V100"]));
            }
            if let Some(regions) = q["geolocation"]["notin"].as_array() {
                assert!(regions.contains(&json!("CN")));
                if refuses {
                    return Json(json!({"success":false, "msg":"Unsupported filter: geolocation"}));
                }
            } else {
                assert!(refuses);
            }
            completed.fetch_add(1, Ordering::Relaxed);
            Json(json!({"offers":[
                {"id":1,"gpu_name":"RTX 3090","dph_total":0.15,"gpu_ram":24576,"geolocation":"City, cn"},
                {"id":2,"gpu_name":"RTX 3090","dph_total":0.19,"gpu_ram":24576,"geolocation":"DE"},
                {"id":3,"gpu_name":"RTX 3090","dph_total":0.18,"gpu_ram":24576},
                {"id":4,"gpu_name":"Tesla V100","dph_total":0.11,"gpu_ram":32768}
            ]}))
        }));
        let (base, requests) = serve(app).await;
        let cloud = Vast::new(reqwest::Client::new(), &base, "test");
        for _ in 0..2 {
            let offers = cloud.offers_for_model(&need(), &[]).await.unwrap();
            assert_eq!(
                offers.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
                ["2", "3"]
            );
        }
        assert_eq!(
            requests.count.load(Ordering::Relaxed),
            2 * (1 + usize::from(refuses))
        );
    }
}

#[tokio::test]
async fn vast_stops_after_a_usable_offer_or_one_unsuccessful_refinement() {
    let app = Router::new().route(
        "/api/v0/bundles/",
        post(async || {
            Json(json!({"offers":[
                {"id":1,"gpu_name":"RTX 4090","gpu_ram":24576,"dph_total":0.35},
                {"id":2,"gpu_name":"Tesla V100","gpu_ram":32768,"dph_total":0.1}
            ]}))
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = Vast::new(reqwest::Client::new(), &base, "test");
    assert_eq!(cloud.offers_for_model(&need(), &[]).await.unwrap().len(), 1);
    assert_eq!(requests.count.load(Ordering::Relaxed), 1);
    let fresh = Vast::new(reqwest::Client::new(), &base, "test");
    assert_eq!(
        fresh
            .offers_for_model(&need(), &["A100".into()])
            .await
            .unwrap(),
        vec![]
    );
    assert_eq!(requests.count.load(Ordering::Relaxed), 3);
    assert_eq!(
        fresh
            .offers_for_model(&need(), &["A100".into()])
            .await
            .unwrap(),
        vec![]
    );
    assert_eq!(requests.count.load(Ordering::Relaxed), 4);
}

#[tokio::test]
async fn vast_recovers_another_host_when_cooldowns_empty_a_short_page() {
    use futures_util::FutureExt as _;

    for (contract_id, refuses_contract) in [(11, false), (11, true), (911, false)] {
        let app = Router::new().route(
            "/api/v0/bundles/",
            post(async move |Json(q): Json<Value>| {
                assert_eq!(q["dph_total"]["lte"], 1.0);
                assert_eq!(q["limit"], 200);
                let cooled = json!({"id":11,"ask_contract_id":contract_id,"machine_id":1,
                "gpu_name":"RTX 3090","gpu_ram":24576,"dph_total":0.18});
                let fresh = json!({"id":12,"ask_contract_id":12,"machine_id":2,
                "gpu_name":"RTX 3090","gpu_ram":24576,"dph_total":0.19});
                if let Some(skip) = q.get("ask_contract_id") {
                    assert_eq!(contract_id, 11);
                    assert_eq!(skip["notin"], json!([11]));
                    if refuses_contract {
                        return Json(json!({"success":false,"msg":"unknown ask_contract_id"}));
                    }
                } else if let Some(skip) = q.get("id") {
                    assert!(refuses_contract || contract_id != 11);
                    assert_eq!(skip["notin"], json!([11]));
                } else {
                    return Json(json!({"offers":[cooled],"truncated":false}));
                }
                Json(json!({"offers":[cooled,fresh],"truncated":false}))
            }),
        );
        let (base, requests) = serve(app).await;
        let cloud = Vast::new(reqwest::Client::new(), &base, "test");
        let wanted = need();
        let eligible =
            |offers| std::future::ready(rank(offers, &wanted, &[], &|o| o.id == "11")).boxed();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let quotes = cloud
            .placement_offers(&wanted, &[], deadline, &eligible)
            .await
            .unwrap();
        assert_eq!(
            quotes.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
            ["12"]
        );
        assert_eq!(
            requests.count.load(Ordering::Relaxed),
            2 + usize::from(refuses_contract)
        );
        // A request that can use the first host needs only the original read.
        let open = |offers| std::future::ready(offers).boxed();
        let quotes = cloud
            .placement_offers(&wanted, &[], deadline, &open)
            .await
            .unwrap();
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].id, "11");
        assert_eq!(
            requests.count.load(Ordering::Relaxed),
            3 + usize::from(refuses_contract)
        );
    }
}

#[tokio::test]
async fn vast_bounds_speculative_reads_when_another_cloud_could_serve() {
    use futures_util::FutureExt as _;

    let app = Router::new().route(
        "/api/v0/bundles/",
        post(async |Json(q): Json<Value>| {
            if q.get("ask_contract_id").is_some() {
                std::future::pending::<()>().await;
            }
            Json(
                json!({"offers":[{"id":11,"ask_contract_id":11,"machine_id":1,
            "gpu_name":"RTX 3090","gpu_ram":24576,"dph_total":0.18}]}),
            )
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = Vast::new(reqwest::Client::new(), &base, "test");
    let wanted = need();
    let cooled = |_| std::future::ready(Vec::new()).boxed();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let result = tokio::time::timeout(
        Duration::from_secs(4),
        cloud.placement_offers(&wanted, &[], deadline, &cooled),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result, Vec::<Offer>::new());
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn vast_refines_a_crowded_page_by_ask_and_refreshes_the_retained_quotes() {
    use futures_util::FutureExt as _;

    let app = Router::new().route("/api/v0/bundles/", post(async |Json(q): Json<Value>| {
        let ask = |id: u64, machine: u64, price: f64| json!({
            "id":id,"machine_id":machine,"gpu_name":"RTX 4060 Ti","gpu_ram":16384,"dph_total":price
        });
        assert_eq!(q["limit"], 200);
        assert_eq!(q["dph_total"]["lte"], 1.0);
        assert_eq!(q["order"], json!([["dph_total","asc"]]));
        let rows = if let Some(skip) = q["id"]["notin"].as_array() {
            assert_eq!(skip.len(), 199);
            assert!(!skip.contains(&json!(1)), "keep one live quote on machine 10 for repricing");
            assert!(skip.contains(&json!(2)), "another ask on machine 10");
            assert!(skip.contains(&json!(200)), "only this ask was rejected on machine 20");
            assert!(q.get("machine_id").is_none());
            vec![ask(1, 10, 1.20), ask(201, 20, 0.16), ask(202, 22, 0.70)]
        } else {
            (1..=200).map(|id| match id {
                1 | 2 => ask(id, 10, 0.19),
                200 => ask(id, 20, 0.18),
                _ => ask(id, 700 + id, 0.17),
            }).collect()
        };
        Json(json!({"offers":rows}))
    }));
    let (base, requests) = serve(app).await;
    let cloud = Vast::new(reqwest::Client::new(), &base, "test");
    let need = need();
    let scoped = |candidates| {
        std::future::ready(rank(candidates, &need, &[], &|o| {
            o.id == "200"
                || o.host
                    .as_ref()
                    .is_some_and(|id| id.parse::<u64>().unwrap() >= 700)
        }))
        .boxed()
    };
    let deadline = || tokio::time::Instant::now() + Duration::from_secs(5);
    let offers = cloud
        .placement_offers(&need, &[], deadline(), &scoped)
        .await
        .unwrap();
    assert_eq!(
        offers.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
        ["201", "2", "202"]
    );
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);

    // A request without those cooldowns has ample eligible hosts on the original page.
    let open = |candidates| std::future::ready(rank(candidates, &need, &[], &|_| false)).boxed();
    let offers = cloud
        .placement_offers(&need, &[], deadline(), &open)
        .await
        .unwrap();
    assert_eq!(offers.len(), 200);
    assert_eq!(requests.count.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn vast_uses_a_wider_price_sorted_page_when_the_ask_filter_is_refused() {
    let app = Router::new().route(
        "/api/v0/bundles/",
        post(async |Json(q): Json<Value>| {
            if q.get("id").is_some() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"msg":"unsupported filter"})),
                );
            }
            let rows = (1..=201)
                .take(q["limit"].as_u64().unwrap().try_into().unwrap())
                .map(|id| {
                    json!({
                        "id":id, "gpu_name":"RTX 4060 Ti","gpu_ram":16384,"dph_total":0.19,
                        "geolocation": if id<=200 { "CN" } else { "DE" }
                    })
                })
                .collect::<Vec<_>>();
            (StatusCode::OK, Json(json!({"offers":rows})))
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = Vast::new(reqwest::Client::new(), &base, "test");
    let offers = cloud.offers_for_model(&need(), &[]).await.unwrap();
    assert_eq!(offers.len(), 1);
    assert_eq!(offers[0].id, "201");
    assert_eq!(requests.count.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn vast_keeps_the_affordable_quote_at_the_callers_deadline() {
    use futures_util::FutureExt as _;
    let app = Router::new().route(
        "/api/v0/bundles/",
        post(async |Json(q): Json<Value>| {
            if q.get("id").is_some() {
                std::future::pending::<()>().await;
            }
            let rows = (1..=200)
                .map(|id| {
                    json!({
                        "id":id, "gpu_name":"RTX 4060 Ti","gpu_ram":16384,"dph_total":0.19,
                        "geolocation": if id == 5 { "US" } else { "CN" }
                    })
                })
                .collect::<Vec<_>>();
            Json(json!({"offers":rows}))
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = Vast::new(reqwest::Client::new(), &base, "test");
    let wanted = need();
    let eligible = |offers| std::future::ready(rank(offers, &wanted, &[], &|_| false)).boxed();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(900);
    let offers = cloud
        .placement_offers(&wanted, &[], deadline, &eligible)
        .await
        .unwrap();
    assert_eq!(offers.len(), 1);
    assert_eq!(offers[0].id, "5");
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn vast_merges_sparse_results_and_rechecks_changed_asks() {
    let app = Router::new().route(
        "/api/v0/bundles/",
        post(async |Json(q): Json<Value>| {
            let ask =
                |id, gpu, price| json!({"id":id,"gpu_name":gpu,"dph_total":price,"gpu_ram":16384});
            let rows = if q.get("gpu_name").is_none() {
                vec![
                    ask(1, "RTX 4060 Ti", 0.15),
                    ask(2, "RTX 4060 Ti", 0.16),
                    ask(3, "RTX 4060 Ti", 0.20),
                    ask(4, "RTX 4090", 0.23),
                ]
            } else {
                vec![
                    ask(2, "RTX 4060 Ti", 0.14),
                    ask(3, "RTX 4060 Ti", 1.01),
                    ask(5, "RTX 4060 Ti", 0.11),
                ]
            };
            Json(json!({"offers": rows}))
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = Vast::new(reqwest::Client::new(), &base, "test");
    let offers = cloud
        .offers_for_model(&need(), &["4060".into()])
        .await
        .unwrap();
    assert_eq!(
        offers
            .iter()
            .map(|o| (o.id.as_str(), o.hourly_usd))
            .collect::<Vec<_>>(),
        [("1", 0.15), ("2", 0.14), ("5", 0.11)]
    );
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn vast_returns_a_usable_quote_if_the_optional_search_stalls() {
    let app = Router::new().route(
        "/api/v0/bundles/",
        post(async |Json(q): Json<Value>| {
            if q.get("gpu_name").is_some() {
                std::future::pending::<()>().await;
            }
            Json(json!({"offers":[
                {"id":1,"gpu_name":"RTX A4000","gpu_ram":16384,"dph_total":0.18},
                {"id":2,"gpu_name":"RTX 4090","gpu_ram":24576,"dph_total":0.30}
            ]}))
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = Vast::new(reqwest::Client::new(), &base, "test");
    let wanted = ["A4000".into()];
    let need = need();
    let offers = tokio::time::timeout(
        Duration::from_secs(6),
        cloud.offers_for_model(&need, &wanted),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(offers[0].id, "1");
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn vast_keeps_broad_search_available_when_a_filter_is_refused() {
    let refusals = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/api/v0/bundles/",
        post(async move |Json(q): Json<Value>| {
            if q.get("gpu_name").is_some() {
                if refusals.fetch_add(1, Ordering::Relaxed) > 0 {
                    return (
                        StatusCode::OK,
                        Json(json!({"success":false,"msg":"invalid gpu_name filter"})),
                    );
                }
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"msg":"invalid filter"})),
                );
            }
            (
                StatusCode::OK,
                Json(json!({"offers":[
                    {"id":1,"gpu_name":"RTX A4000","gpu_ram":16384,"dph_total":0.18},
                    {"id":2,"gpu_name":"Tesla V100","gpu_ram":32768,"dph_total":0.10}
                ]})),
            )
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = Vast::new(reqwest::Client::new(), &base, "test");
    for _ in 0..3 {
        let offers = cloud.offers_for_model(&need(), &[]).await.unwrap();
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].id, "1");
    }
    assert_eq!(requests.count.load(Ordering::Relaxed), 5);
}

#[tokio::test]
async fn runpod_reads_both_catalogs_and_preserves_their_quotes() {
    let app = Router::new().route(
        "/catalog/gpus",
        get(async |Query(query): Query<HashMap<String, String>>| {
            assert_eq!(query["count"], "1");
            assert_eq!(query["minRamPerGpu"], "16");
            assert_eq!(query["minVcpuCountPerGpu"], "4");
            assert!(!query.contains_key("minCudaVersion"));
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
async fn runpod_shares_live_reads_across_deadlines_and_reprices_the_next_lookup() {
    let price_cents = Arc::new(AtomicUsize::new(19));
    let price = Arc::clone(&price_cents);
    let app = Router::new().route(
        "/catalog/gpus",
        get(move || {
            let cents = price.load(Ordering::Relaxed);
            async move {
                Json(json!({"gpus": [{
                    "id": "3090", "memory": 24, "availability": "HIGH",
                    "price": {"secure": 0.30, "community": format!("0.{cents}")}
                }]}))
            }
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = RunPod::new(reqwest::Client::new(), &base, "test");
    let wanted = need();
    let mut cancelled = Box::pin(cloud.offers(&wanted));
    let mut live = Box::pin(cloud.offers(&wanted));
    assert!(futures_util::poll!(&mut cancelled).is_pending());
    assert!(futures_util::poll!(&mut live).is_pending());
    drop(cancelled);
    assert!(
        cloud
            .offers_until(&wanted, &[], tokio::time::Instant::now())
            .await
            .is_err()
    );
    let offers = live.await.unwrap();
    assert_eq!(offers[1].hourly_usd.to_bits(), 0.19_f64.to_bits());
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);
    price_cents.store(15, Ordering::Relaxed);
    assert_eq!(
        cloud.offers(&wanted).await.unwrap()[1].hourly_usd.to_bits(),
        0.15_f64.to_bits()
    );
    assert_eq!(requests.count.load(Ordering::Relaxed), 4);
}

#[tokio::test]
async fn runpod_separates_accounts_and_each_stock_requirement() {
    let app = Router::new().route(
        "/catalog/gpus",
        get(
            async |headers: axum::http::HeaderMap, Query(q): Query<HashMap<String, String>>| {
                let id = format!(
                    "{}-{}-{}-{}-{}",
                    headers["authorization"].to_str().unwrap(),
                    q["count"],
                    q["minVcpuCountPerGpu"],
                    q["minRamPerGpu"],
                    q.get("minCudaVersion").map_or("any", String::as_str)
                );
                Json(json!({"gpus": [{
                    "id": id, "memory": 24, "availability": "HIGH",
                    "price": {"secure": 0.30, "community": 0.19}
                }]}))
            },
        ),
    );
    let (base, requests) = serve(app).await;
    let first = RunPod::new(reqwest::Client::new(), &base, "one");
    let second = RunPod::new(reqwest::Client::new(), &base, "two");
    let variants = [
        (&first, need(), "Bearer one-1-4-16-any"),
        (
            &first,
            Need {
                gpu_count: 2,
                min_cpu_cores: 8,
                min_ram_gb: 32,
                ..need()
            },
            "Bearer one-2-4-16-any",
        ),
        (
            &first,
            Need {
                min_cpu_cores: 5,
                ..need()
            },
            "Bearer one-1-5-16-any",
        ),
        (
            &first,
            Need {
                min_ram_gb: 32,
                ..need()
            },
            "Bearer one-1-4-32-any",
        ),
        (
            &first,
            Need {
                min_driver_cuda: Some(13),
                min_cuda_version: None,
                ..need()
            },
            "Bearer one-1-4-16-13.0",
        ),
        (&second, need(), "Bearer two-1-4-16-any"),
    ];
    futures_util::future::join_all(variants.iter().map(|(cloud, wanted, id)| async move {
        let offers = cloud.offers(wanted).await.unwrap();
        assert_eq!(offers.len(), 2);
        assert!(offers.iter().all(|o| o.id == *id));
    }))
    .await;
    assert_eq!(requests.count.load(Ordering::Relaxed), 2 * variants.len());
}

#[tokio::test]
async fn runpod_ranks_stock_for_the_pod_it_will_create() {
    let app = Router::new()
        .route(
            "/catalog/gpus",
            get(async |Query(q): Query<HashMap<String, String>>| {
                let requested = q.get("count").map(String::as_str) == Some("4")
                    && q.get("minVcpuCountPerGpu").map(String::as_str) == Some("3")
                    && q.get("minRamPerGpu").map(String::as_str) == Some("17")
                    && q.get("minCudaVersion").map(String::as_str) == Some("13.0");
                // The cheaper type has individual cards free, spread across hosts.
                Json(json!({"gpus":[
                    {"id":"singletons", "name":"RTX 4060 Ti", "memory":16,
                     "availability": if requested { "NONE" } else { "HIGH" },
                     "price":{"secure":0.12,"community":0.10}},
                    {"id":"together", "name":"RTX A4000", "memory":16,
                     "availability":"LOW", "price":{"secure":0.23,"community":0.16}}
                ]}))
            }),
        )
        .route(
            "/pods",
            post(async |Json(body): Json<Value>| {
                assert_eq!(body["cloud"], "COMMUNITY");
                assert_eq!(
                    body["gpu"],
                    json!({
                        "id": "together", "count": 4, "minRamPerGpu": 17,
                        "minVcpuCountPerGpu": 3, "minCudaVersion": "13.0"
                    })
                );
                Json(json!({"id":"pod"}))
            }),
        );
    let (base, requests) = serve(app).await;
    let cloud = RunPod::new(reqwest::Client::new(), &base, "test");
    let launch = Launch {
        name: "cold-test".into(),
        image: "runtime".into(),
        script: "true".into(),
        env: BTreeMap::new(),
        need: Need {
            gpu_count: 4,
            min_cpu_cores: 10,
            min_ram_gb: 65,
            min_driver_cuda: Some(13),
            min_cuda_version: None,
            ..need()
        },
    };
    let offers = rank(
        cloud.offers(&launch.need).await.unwrap(),
        &launch.need,
        &[],
        &|_| false,
    );
    assert_eq!(offers.len(), 2);
    assert_eq!(offers[0].hourly_usd, 0.64);
    assert_eq!(cloud.rent(&offers[0], &launch).await.unwrap().id, "pod");
    assert_eq!(requests.count.load(Ordering::Relaxed), 3);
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
        Err(CloudError::IncompleteCatalog(reason)) if reason.contains("community") && reason.contains("denied")
    ));
}

#[tokio::test]
async fn runpod_keeps_fitting_quotes_when_either_tier_misses_the_deadline() {
    for missing in ["SECURE", "COMMUNITY"] {
        let app = Router::new().route(
            "/catalog/gpus",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                if q["cloud"] == missing {
                    return std::future::pending().await;
                }
                Json(json!({"gpus": [{
                    "id": "fit", "name": "RTX 4060 Ti", "memory": 16,
                    "price": {"secure": 0.20, "community": 0.12}, "availability": "HIGH"
                }]}))
            }),
        );
        let (base, requests) = serve(app).await;
        let cloud = RunPod::new(reqwest::Client::new(), &base, "test");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let offers = cloud
            .offers_until(&need(), &["4060".into()], deadline)
            .await
            .unwrap();
        let (tier, price) = if missing == "SECURE" {
            ("community", 0.12)
        } else {
            ("secure", 0.20)
        };
        assert_eq!(offers.len(), 1);
        assert_eq!(
            (offers[0].trust.as_deref(), offers[0].hourly_usd),
            (Some(tier), price)
        );
        assert_eq!(requests.count.load(Ordering::Relaxed), 2);
    }
}

#[tokio::test]
async fn runpod_keeps_the_error_if_the_other_tier_cannot_serve_the_model() {
    let app = Router::new().route(
        "/catalog/gpus",
        get(async |Query(q): Query<HashMap<String, String>>| {
            if q["cloud"] == "COMMUNITY" {
                return (StatusCode::UNAUTHORIZED, Json(json!({"message":"denied"})));
            }
            (
                StatusCode::OK,
                Json(json!({"gpus": [{
                    "id": "a100", "name": "A100", "memory": 80,
                    "price": {"secure": 0.9}, "availability": "HIGH"
                }]})),
            )
        }),
    );
    let (base, requests) = serve(app).await;
    let cloud = RunPod::new(reqwest::Client::new(), &base, "test");
    let wanted = need();
    let gpu_names = ["3090".into()];
    let capped = Need {
        max_hourly_usd: 0.3,
        ..need()
    };
    let (by_name, by_price, fits) = tokio::join!(
        cloud.offers_for_model(&wanted, &gpu_names),
        cloud.offers(&capped),
        cloud.offers(&wanted)
    );
    assert!(matches!(by_name, Err(CloudError::IncompleteCatalog(_))));
    assert!(matches!(by_price, Err(CloudError::IncompleteCatalog(_))));
    assert_eq!(fits.unwrap()[0].id, "a100");
    assert_eq!(requests.count.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn runpod_reports_a_rejected_key_when_neither_catalog_answers() {
    let app = Router::new().route(
        "/catalog/gpus",
        get(async |Query(q): Query<HashMap<String, String>>| {
            if q["cloud"] == "SECURE" {
                return (StatusCode::OK, Json(json!({"message":"missing GPUs"})));
            }
            (StatusCode::UNAUTHORIZED, Json(json!({"message":"denied"})))
        }),
    );
    let (base, _) = serve(app).await;
    let cloud = RunPod::new(reqwest::Client::new(), &base, "test");
    assert!(matches!(
        cloud.offers(&need()).await,
        Err(CloudError::Auth(_))
    ));
}

#[tokio::test]
async fn runpod_compares_a_late_cheaper_tier_before_the_deadline() {
    let app = Router::new().route(
        "/catalog/gpus",
        get(async |Query(q): Query<HashMap<String, String>>| {
            if q["cloud"] == "COMMUNITY" {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Json(json!({"gpus": [{
                "id": "small", "name": "RTX 4060 Ti", "memory": 16,
                "price": {"secure": 0.40, "community": 0.12}, "availability": "HIGH"
            }]}))
        }),
    );
    let (base, _) = serve(app).await;
    let cloud = RunPod::new(reqwest::Client::new(), &base, "test");
    let wanted = need();
    let offers = cloud
        .offers_until(
            &wanted,
            &[],
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap();
    let ranked = rank(offers, &wanted, &[], &|_| false);
    assert_eq!(ranked.len(), 2);
    assert_eq!(ranked[0].trust.as_deref(), Some("community"));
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

/// One Salad class per row, with its price, stock response delay and high-priority count.
fn timed_salad_catalog(rows: &'static [(&str, f64, u64, Option<u32>)]) -> Router {
    let items = rows.iter().map(|&(id, price, _, _)| json!({
        "id": id, "name": "RTX 4060 Ti (16 GB)", "prices": [{"priority":"high","price":price}]
    })).collect::<Vec<_>>();
    Router::new()
        .route(
            "/organizations/org/gpu-classes",
            get(async move || Json(json!({"items":items}))),
        )
        .route(
            "/organizations/org/availability/sce-gpu-availability",
            post(move |Json(q): Json<Value>| async move {
                let classes = q["gpu_classes"].as_array().unwrap();
                if classes.len() > 1 {
                    let free: u32 = rows
                        .iter()
                        .filter(|row| classes.iter().any(|id| id == row.0))
                        .filter_map(|row| row.3)
                        .sum();
                    return Json(json!({"available_gpu_high":free}));
                }
                let (_, _, delay, free) = rows.iter().find(|row| classes[0] == row.0).unwrap();
                tokio::time::sleep(Duration::from_millis(*delay)).await;
                Json(json!({"available_gpu_high":free}))
            }),
        )
}

#[tokio::test]
async fn salad_waits_for_cheaper_and_equal_quotes_while_a_premium_check_stalls() {
    use futures_util::FutureExt as _;
    let (base, _) = serve(timed_salad_catalog(&[
        ("cheap", 0.18, 2300, Some(1)),
        ("peer", 0.18, 2600, Some(3)),
        ("fast", 0.21, 0, Some(2)),
        ("premium", 0.34, 4500, Some(1)),
    ]))
    .await;
    let cloud = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
    let need = need();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let rank = |candidates| std::future::ready(rank(candidates, &need, &[], &|_| false)).boxed();
    let (offers, preview) = tokio::join!(
        cloud.launch_offers(&need, &[], deadline, &rank),
        cloud.placement_offers(&need, &[], deadline, &rank),
    );
    assert_eq!(
        offers
            .unwrap()
            .iter()
            .map(|o| o.id.as_str())
            .collect::<Vec<_>>(),
        ["cheap", "peer", "fast"]
    );
    assert_eq!(
        preview
            .unwrap()
            .iter()
            .map(|o| o.id.as_str())
            .collect::<Vec<_>>(),
        ["cheap", "peer", "fast", "premium"]
    );
}

#[tokio::test]
async fn salad_keeps_confirmed_price_peers_across_a_split_when_an_extra_check_stalls() {
    use futures_util::FutureExt as _;
    let (base, requests) = serve(timed_salad_catalog(&[
        ("a", 0.10, 0, Some(0)),
        ("b", 0.10, 0, Some(0)),
        ("c", 0.10, 0, Some(0)),
        ("d", 0.10, 0, Some(0)),
        ("e", 0.10, 0, Some(0)),
        ("f", 0.10, 0, Some(0)),
        ("g", 0.12, 0, Some(0)),
        ("h", 0.12, 0, Some(0)),
        ("i", 0.12, 0, Some(0)),
        ("j", 0.12, 0, Some(0)),
        ("k", 0.20, 0, Some(1)),
        ("l", 0.20, 0, Some(3)),
        ("m", 0.20, 0, None),
        ("n", 0.20, 8000, Some(5)),
        ("o", 0.21, 0, Some(1)),
        ("p", 0.27, 0, Some(4)),
    ]))
    .await;
    let cloud = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
    let need = need();
    let rank = |rows| std::future::ready(rank(rows, &need, &[], &|_| false)).boxed();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let offers = tokio::time::timeout(
        Duration::from_secs(5),
        cloud.launch_offers(&need, &[], deadline, &rank),
    )
    .await
    .expect("return the confirmed peers while n is stalled")
    .unwrap();
    assert_eq!(
        offers
            .iter()
            .map(|o| (o.id.as_str(), o.availability.as_deref()))
            .collect::<Vec<_>>(),
        [("k", Some("1 free")), ("l", Some("3 free"))]
    );
    // One catalog, six sold-out classes, a group count, five classes in its lower
    // half, and the three price peers. Neither pricier class needs a stock check.
    assert_eq!(requests.count.load(Ordering::Relaxed), 16);
}

#[tokio::test]
async fn salad_keeps_confirmed_quotes_when_a_cheaper_check_misses_the_callers_deadline() {
    use futures_util::FutureExt as _;
    let (base, _) = serve(timed_salad_catalog(&[
        ("stalled", 0.12, 30_000, Some(4)),
        ("sold-out", 0.14, 0, Some(0)),
        ("cheap", 0.18, 30, Some(3)),
        ("premium", 0.34, 0, Some(2)),
    ]))
    .await;
    let cloud = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
    let need = need();
    let rank = |candidates| std::future::ready(rank(candidates, &need, &[], &|_| false)).boxed();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(900);
    let offers = cloud
        .launch_offers(&need, &[], deadline, &rank)
        .await
        .unwrap();
    assert_eq!(
        offers
            .iter()
            .map(|o| (o.id.as_str(), o.availability.as_deref()))
            .collect::<Vec<_>>(),
        [("cheap", Some("3 free")), ("premium", Some("2 free"))]
    );
}

#[tokio::test]
async fn salad_needs_positive_stock_to_cut_a_lookup_short() {
    use futures_util::FutureExt as _;
    let (base, _) = serve(timed_salad_catalog(&[
        ("unknown", 0.12, 0, None),
        ("confirmed", 0.18, 2500, Some(1)),
    ]))
    .await;
    let cloud = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
    let need = need();
    let start = tokio::time::Instant::now();
    let rank = |candidates| std::future::ready(rank(candidates, &need, &[], &|_| false)).boxed();
    let (short, long) = tokio::join!(
        cloud.offers_until(&need, &[], start + Duration::from_millis(900)),
        cloud.launch_offers(&need, &[], start + Duration::from_secs(6), &rank),
    );
    assert!(matches!(short, Err(CloudError::IncompleteCatalog(_))));
    let offers = long.unwrap();
    assert_eq!(
        offers
            .iter()
            .map(|o| o.availability.as_deref())
            .collect::<Vec<_>>(),
        [Some("unknown"), Some("1 free")]
    );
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
async fn salad_shares_live_stock_only_for_the_same_account_and_resources() {
    use axum::http::HeaderMap;
    use futures_util::FutureExt as _;

    let revision = Arc::new(AtomicUsize::new(1));
    let current = Arc::clone(&revision);
    let app = Router::new()
        .route(
            "/organizations/org/gpu-classes",
            get(async || {
                Json(json!({"items": [{"id":"3090", "name":"RTX 3090 (24 GB)",
                "prices":[{"priority":"high","price":0.21}]}]}))
            }),
        )
        .route(
            "/organizations/org/availability/sce-gpu-availability",
            post(move |headers: HeaderMap, Json(q): Json<Value>| {
                let stock = if headers["salad-api-key"] == "other" {
                    9
                } else if q["cpu"] == 8 {
                    0
                } else if q["memory"] == 32 * 1024 {
                    2
                } else if q["storage_amount"] == 160_u64 << 30 {
                    3
                } else {
                    current.load(Ordering::Relaxed)
                };
                async move { Json(json!({"available_gpu_high":stock})) }
            }),
        );
    let (base, requests) = serve(app).await;
    let client = |key: &str| Salad::new(reqwest::Client::new(), &base, key, "org", "project");
    let salad = client("key");
    let other = client("other");
    let base_need = need();
    let readers = [
        (&salad, base_need.clone()),
        (
            &salad,
            Need {
                max_hourly_usd: 0.22,
                ..need()
            },
        ),
        (
            &salad,
            Need {
                min_cpu_cores: 8,
                ..need()
            },
        ),
        (
            &salad,
            Need {
                min_ram_gb: 32,
                ..need()
            },
        ),
        (
            &salad,
            Need {
                disk_gb: 160,
                ..need()
            },
        ),
        (&other, base_need.clone()),
    ];
    let together = tokio::sync::Barrier::new(readers.len());
    let rank = |offers| {
        async {
            together.wait().await;
            offers
        }
        .boxed()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let offers = futures_util::future::join_all(
        readers
            .iter()
            .map(|(cloud, need)| cloud.placement_offers(need, &[], deadline, &rank)),
    )
    .await;
    for (result, expected) in offers.into_iter().zip([
        Some("1 free"),
        Some("1 free"),
        None,
        Some("2 free"),
        Some("3 free"),
        Some("9 free"),
    ]) {
        let offers = result.unwrap();
        assert_eq!(
            offers.first().and_then(|o| o.availability.as_deref()),
            expected
        );
    }
    // One catalog per account, then one live check per distinct stock request.
    assert_eq!(requests.count.load(Ordering::Relaxed), 2 + 5);
    revision.store(7, Ordering::Relaxed);
    let fresh = salad.offers(&base_need).await.unwrap();
    assert_eq!(fresh[0].availability.as_deref(), Some("7 free"));
    assert_eq!(requests.count.load(Ordering::Relaxed), 2 + 5 + 2);
}

#[tokio::test]
async fn salad_refreshes_in_flight_prices_after_an_inventory_change() {
    let reads = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::clone(&release);
    let entered = Arc::clone(&started);
    let catalog = get(move || {
        let n = reads.fetch_add(1, Ordering::Relaxed);
        let gate = Arc::clone(&gate);
        let entered = Arc::clone(&entered);
        async move {
            if n % 2 == 1 {
                entered.notify_one();
                gate.notified().await;
            }
            Json(json!({"items":[{"id":"card","name":"RTX 4060 Ti (16 GB)",
                "prices":[{"priority":"high","price":format!("0.{}", 14+n)}]}]}))
        }
    });
    let api = Router::new()
        .route("/organizations/org/gpu-classes", catalog)
        .route(
            "/organizations/org/availability/sce-gpu-availability",
            post(async || Json(json!({"available_gpu_high":3}))),
        )
        .route(
            "/organizations/org/projects/test/containers",
            post(async || StatusCode::CONFLICT),
        )
        .route(
            "/organizations/org/projects/test/containers/cold",
            axum::routing::delete(async || StatusCode::NO_CONTENT),
        );
    let (base, _) = serve(api).await;
    let salad = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
    let launch = Launch {
        name: "cold".into(),
        image: "runtime".into(),
        script: "true".into(),
        env: BTreeMap::new(),
        need: need(),
    };
    let initial = salad.offers(&launch.need).await.unwrap().remove(0);
    for (action, old_price, new_price) in [
        ("rent", 0.15_f64, 0.16_f64),
        ("end", 0.17, 0.18),
        ("refresh", 0.19, 0.20),
    ] {
        let refresh = async {
            started.notified().await;
            let deadline = tokio::time::Instant::now() + Duration::from_millis(10);
            let expired = salad.offers_until(&launch.need, &[], deadline).await;
            assert!(matches!(expired, Err(CloudError::Transport(_))));
            match action {
                "rent" => assert!(matches!(
                    salad.rent(&initial, &launch).await,
                    Err(CloudError::Rejected(_))
                )),
                "end" => salad.end(&launch.name, None).await.unwrap(),
                _ => salad.discard_offer_reads_before(tokio::time::Instant::now()),
            }
            let offers = salad.offers(&launch.need).await.unwrap();
            release.notify_one();
            offers
        };
        let (old, new) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(salad.offers(&launch.need), refresh)
        })
        .await
        .unwrap();
        assert_eq!(old.unwrap()[0].hourly_usd.to_bits(), old_price.to_bits());
        assert_eq!(new[0].hourly_usd.to_bits(), new_price.to_bits());
    }
}

#[tokio::test]
async fn cancelling_a_salad_preview_preserves_an_overlapping_read() {
    use futures_util::FutureExt as _;

    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = Arc::clone(&release);
    let app = Router::new()
        .route(
            "/organizations/org/gpu-classes",
            get(async || {
                Json(json!({"items":[{"id":"card-7", "name":"RTX 5090 (32 GB)",
                "prices":[{"priority":"high","price":0.8}]}]}))
            }),
        )
        .route(
            "/organizations/org/availability/sce-gpu-availability",
            post(move || {
                let gate = Arc::clone(&gate);
                async move {
                    gate.acquire().await.unwrap().forget();
                    Json(json!({"available_gpu_high":3}))
                }
            }),
        );
    let (base, requests) = serve(app).await;
    let salad = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
    // Both callers reach the stock check in the same poll that runs their
    // rank callback. Drop the preview while the provider is still answering.
    let need = need();
    let requested = ["5090".to_string()];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let joined = tokio::sync::Notify::new();
    let rank = |offers| {
        joined.notify_one();
        std::future::ready(offers).boxed()
    };
    let mut preview = Box::pin(salad.placement_offers(&need, &requested, deadline, &rank));
    tokio::select! {
        biased;
        _ = &mut preview => panic!("preview finished before the stock request"),
        () = joined.notified() => {}
    }
    let mut placement = Box::pin(salad.placement_offers(&need, &requested, deadline, &rank));
    tokio::select! {
        biased;
        _ = &mut placement => panic!("placement finished before the stock request"),
        () = joined.notified() => {}
    }
    drop(preview);
    release.add_permits(2);
    let offers = placement.await.unwrap();
    assert_eq!(offers[0].id, "card-7");
    assert_eq!(requests.count.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn salad_uses_its_first_stock_checks_on_classes_the_fleet_can_rent() {
    use futures_util::FutureExt as _;

    let (base, requests) = serve(salad_catalog()).await;
    let cloud = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
    let wanted = Need {
        max_hourly_usd: 0.75,
        ..need()
    };
    let deadline = || tokio::time::Instant::now() + Duration::from_secs(5);
    let eligible = |candidates| {
        std::future::ready(rank(candidates, &wanted, &[], &|o| o.id != "card-6")).boxed()
    };
    let offers = cloud
        .placement_offers(&wanted, &[], deadline(), &eligible)
        .await
        .unwrap();
    assert_eq!(offers.len(), 1);
    assert_eq!(offers[0].id, "card-6");
    assert_eq!(
        requests.count.load(Ordering::Relaxed),
        2,
        "one catalog read and one stock check"
    );

    let unscoped =
        |candidates| std::future::ready(rank(candidates, &wanted, &[], &|_| false)).boxed();
    let offers = cloud
        .placement_offers(&wanted, &[], deadline(), &unscoped)
        .await
        .unwrap();
    assert_eq!(
        offers[0].id, "card-0",
        "the next request can use the cheaper stock"
    );
    assert_eq!(requests.count.load(Ordering::Relaxed), 9);
    let unavailable = |_: Vec<_>| std::future::ready(Vec::new()).boxed();
    let offers = cloud
        .placement_offers(&wanted, &[], deadline(), &unavailable)
        .await
        .unwrap();
    assert_eq!(offers.len(), 0);
    assert_eq!(
        requests.count.load(Ordering::Relaxed),
        10,
        "no eligible stock to check"
    );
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum SaladInventory {
    Sparse,
    SoldOut,
    NoGroupCounts,
    StalledGroup,
    StockMoved,
    StockVanished,
}

impl SaladInventory {
    fn response(self, ids: &[u32]) -> Value {
        if self == Self::NoGroupCounts && ids.len() > 1 {
            return json!({});
        }
        let count = ids
            .iter()
            .map(|id| match id {
                _ if self == Self::SoldOut => 0,
                _ if self == Self::StockVanished && ids.len() == 1 => 0,
                8 if self == Self::StockMoved && ids.len() > 1 => 1,
                21 | 23 if self == Self::StockMoved && ids.len() == 1 => 0,
                21 => 2,
                23 => 3,
                29 => 8,
                _ => 0,
            })
            .sum::<u32>();
        json!({"available_gpu_high": count})
    }
}

#[tokio::test]
async fn salad_uses_live_stock_to_resolve_catalog_resource_limits() {
    let catalog = get(async || {
        let mut items = Vec::new();
        for (id, limits) in [
            ("a", json!({"max_vcpu":3})),
            ("b", json!({"max_ram":16383})),
            ("c", json!({"max_storage":(80_u64 << 30) - 1})),
            ("d", json!({"max_vcpu":1})),
            (
                "e",
                json!({"max_vcpu":4, "max_ram":16384, "max_storage":80_u64 << 30}),
            ),
            (
                "f",
                json!({"max_vcpu":0, "max_ram":null, "max_storage":"unknown"}),
            ),
        ] {
            let mut row = limits;
            row["id"] = json!(id);
            row["name"] = json!("RTX 4060 Ti (16 GB)");
            row["prices"] = json!([{"priority":"high","price":if id < "e" {0.20} else {0.27}}]);
            items.push(row);
        }
        Json(json!({"items":items}))
    });
    for reply in ["zero", "positive", "unknown", "stalled"] {
        let app = Router::new()
            .route("/organizations/org/gpu-classes", catalog.clone())
            .route(
                "/organizations/org/availability/sce-gpu-availability",
                post(move |Json(body): Json<Value>| async move {
                    let ids = body["gpu_classes"].as_array().unwrap();
                    assert_eq!(body["cpu"], 4);
                    assert_eq!(body["memory"], 16384);
                    assert_eq!(body["storage_amount"], 80_u64 << 30);
                    if ids.len() > 1 {
                        assert_eq!(body["gpu_classes"], json!(["a", "b", "c", "d"]));
                        return match reply {
                            "positive" => Json(json!({"available_gpu_high":1})),
                            "unknown" => Json(json!({})),
                            "stalled" => std::future::pending().await,
                            _ => Json(json!({"available_gpu_high":0})),
                        };
                    }
                    let free = ids[0] == "e" || (ids[0] == "b" && reply != "zero");
                    Json(json!({"available_gpu_high":u32::from(free)}))
                }),
            );
        let (base, requests) = serve(app).await;
        let cloud = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let offers = cloud.offers_until(&need(), &[], deadline).await.unwrap();
        let ids: Vec<_> = offers.iter().map(|o| o.id.as_str()).collect();
        if reply == "zero" {
            assert_eq!(ids, ["e"]);
            assert_eq!(requests.count.load(Ordering::Relaxed), 4);
        } else {
            assert_eq!(ids, ["b", "e"], "{reply}");
            assert_eq!(requests.count.load(Ordering::Relaxed), 8, "{reply}");
        }
    }
}

fn salad_inventory_market(
    stock: Arc<std::sync::Mutex<SaladInventory>>,
    calls: Arc<std::sync::Mutex<Vec<Vec<u32>>>>,
    limited_classes: u32,
) -> Router {
    Router::new()
        .route(
            "/organizations/org/gpu-classes",
            get(async move || {
                let mut items: Vec<_> = (1..=32)
                    .rev()
                    .map(|i| {
                        json!({
                            "id": i.to_string(), "name": "RTX 4060 Ti (16 GB)",
                            "max_vcpu": if i <= limited_classes {2} else {8},
                            "prices":[{"priority":"high", "price":f64::from(i)/100.0}]
                        })
                    })
                    .collect();
                items.push(json!({"id":"excluded","name":"RTX 3080 (10 GB)",
                "prices":[{"priority":"high", "price":0.01}]}));
                Json(json!({"items":items}))
            }),
        )
        .route(
            "/organizations/org/availability/sce-gpu-availability",
            post(move |Json(q): Json<Value>| {
                let inventory = *stock.lock().unwrap();
                let ids: Vec<u32> = q["gpu_classes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|id| id.as_str().unwrap().parse().unwrap())
                    .collect();
                assert!(ids.iter().all(|&id| id <= 30), "over-budget class");
                assert_eq!(
                    (
                        q["cpu"].as_u64(),
                        q["memory"].as_u64(),
                        q["storage_amount"].as_u64()
                    ),
                    (Some(4), Some(16 * 1024), Some(80 << 30))
                );
                let response = inventory.response(&ids);
                let grouped = ids.len() > 1;
                let first_batch = ids[0] <= 6;
                calls.lock().unwrap().push(ids);
                async move {
                    if inventory == SaladInventory::StalledGroup && grouped {
                        return std::future::pending().await;
                    }
                    if inventory == SaladInventory::StalledGroup && first_batch {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Json(response)
                }
            }),
        )
}

#[tokio::test]
async fn salad_finds_individually_available_classes_beyond_sold_out_offers() {
    use SaladInventory::{NoGroupCounts, SoldOut, Sparse, StalledGroup, StockMoved, StockVanished};
    let revision = Arc::new(std::sync::Mutex::new(Sparse));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (base, requests) = serve(salad_inventory_market(
        Arc::clone(&revision),
        Arc::clone(&seen),
        0,
    ))
    .await;
    let cloud = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
    let need = Need {
        max_hourly_usd: 0.30,
        ..need()
    };
    for inventory in [Sparse, SoldOut, NoGroupCounts, StockMoved, StockVanished] {
        *revision.lock().unwrap() = inventory;
        seen.lock().unwrap().clear();
        let offers = cloud
            .offers_for_model(&need, &["4060".into()])
            .await
            .unwrap();
        let found: Vec<_> = offers
            .iter()
            .map(|o| (o.id.as_str(), o.availability.as_deref()))
            .collect();
        match inventory {
            SoldOut | StockVanished => assert_eq!(found.len(), 0),
            StockMoved => assert_eq!(found, [("29", Some("8 free"))], "cheaper stock moved"),
            Sparse | NoGroupCounts | StalledGroup => {
                assert_eq!(found, [("21", Some("2 free")), ("23", Some("3 free"))]);
            }
        }
        let calls = seen.lock().unwrap();
        assert!(calls.contains(&(7..=30).collect()));
        if matches!(inventory, Sparse | StockMoved | StockVanished) {
            assert!(calls.contains(&(7..=18).collect()));
            // Only StockMoved reported stock in the cheaper half that disappeared.
            assert_eq!(
                calls.contains(&(19..=30).collect()),
                inventory == StockMoved
            );
            assert!(calls.contains(&vec![21]));
        }
        if inventory == Sparse {
            assert!(
                !calls
                    .iter()
                    .any(|ids| ids.len() == 1 && (7..=18).contains(&ids[0]))
            );
        } else if inventory == SoldOut {
            assert_eq!(
                calls.len(),
                7,
                "six singles and one check for the entire remainder"
            );
        }
    }
    assert_eq!(requests.peak.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn salad_reuses_a_positive_resource_check_only_for_the_classes_it_covered() {
    let need = Need {
        max_hourly_usd: 0.30,
        ..need()
    };
    for limited in [22, 30] {
        let inventory = Arc::new(std::sync::Mutex::new(SaladInventory::Sparse));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (base, _) = serve(salad_inventory_market(
            inventory,
            Arc::clone(&seen),
            limited,
        ))
        .await;
        let cloud = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
        let offers = cloud
            .offers_for_model(&need, &["4060".into()])
            .await
            .unwrap();
        assert_eq!(
            offers.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
            ["21", "23"]
        );
        let calls = seen.lock().unwrap();
        assert!(calls.contains(&(1..=limited).collect()));
        assert_eq!(calls.contains(&(7..=30).collect()), limited < 30);
        assert!(!calls.contains(&(19..=30).collect()));
    }
}

#[tokio::test]
async fn salad_checks_individual_classes_before_a_stalled_group_exhausts_the_deadline() {
    let inventory = Arc::new(std::sync::Mutex::new(SaladInventory::StalledGroup));
    let (base, _) = serve(salad_inventory_market(inventory, Arc::default(), 0)).await;
    let cloud = Salad::new(reqwest::Client::new(), &base, "test", "org", "project");
    let need = Need {
        max_hourly_usd: 0.30,
        ..need()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let offers = cloud
        .offers_until(&need, &["4060".into()], deadline)
        .await
        .unwrap();
    assert_eq!(
        offers
            .iter()
            .map(|o| (o.id.as_str(), o.availability.as_deref()))
            .collect::<Vec<_>>(),
        [("21", Some("2 free")), ("23", Some("3 free"))]
    );
}
