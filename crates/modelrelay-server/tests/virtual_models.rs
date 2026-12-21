//! Virtual models through the relay's own HTTP and WebSocket surface, with
//! an in-memory GPU cloud standing in for the real ones and a real worker
//! daemon standing in for the rented machine.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Json, Router,
    routing::{get, post},
};
use modelrelay_fleet::cloud::mock::{MockCloud, MockConnector, MockRent};
use modelrelay_fleet::cloud::{
    Clore, Cloud, CloudConnector, CloudEndpoints, CloudError, CloudSecret, HttpConnector, Lium,
};
use modelrelay_fleet::{Fleet, FleetConfig, FleetStore, MemoryFleetStore, RecordKind, SecretBox};
use modelrelay_protocol::fleet_api::{CloudKind, ResourceConstraints, RuntimeKind};
use modelrelay_server::{
    CoreRelay, FleetHttpOptions, ProxyHttpApp, ProxyServerCore, WorkerSocketApp,
    testing::{self, ACCOUNT},
};
use modelrelay_worker::{WorkerDaemon, WorkerDaemonConfig};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};

/// The secret the relay shares with the dashboard service: what `/admin/*`
/// answers to. It acts for no account, so a call names the one it is for.
const INTERNAL_SECRET: &str = "internal-secret";

struct Relay {
    addr: SocketAddr,
    clouds: MockConnector,
    fleet: Arc<Fleet>,
    http: reqwest::Client,
    /// An API key of [`ACCOUNT`], the account a test uses when it is not
    /// about accounts.
    key: String,
}

impl Relay {
    async fn start() -> Self {
        Self::start_with(false).await
    }

    async fn start_with(ephemeral: bool) -> Self {
        Self::start_with_tick(ephemeral, Duration::from_millis(40)).await
    }

    async fn start_with_tick(ephemeral: bool, tick: Duration) -> Self {
        Self::start_with_connector(ephemeral, tick, |clouds| Arc::new(clouds.clone())).await
    }

    async fn start_with_connector(
        ephemeral: bool,
        tick: Duration,
        connector: impl FnOnce(&MockConnector) -> Arc<dyn CloudConnector>,
    ) -> Self {
        Self::start_with_store(
            ephemeral,
            tick,
            connector,
            Arc::new(MemoryFleetStore::new()),
        )
        .await
    }

    async fn start_with_store(
        ephemeral: bool,
        tick: Duration,
        connector: impl FnOnce(&MockConnector) -> Arc<dyn CloudConnector>,
        store: Arc<dyn FleetStore>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let core = Arc::new(Mutex::new(ProxyServerCore::new()));
        let clouds = MockConnector::new();
        let (keys, key) = testing::account_key().await;
        let fleet = Fleet::open(
            FleetConfig {
                public_url: Some(format!("http://{addr}")),
                ephemeral,
                tick,
                listing_secs: 0,
                ..FleetConfig::default()
            },
            store,
            connector(&clouds),
            SecretBox::new(Some("test passphrase")),
            Arc::new(CoreRelay::new(Arc::clone(&core))),
        )
        .await
        .expect("fleet");
        core.lock().await.set_demand_notifier(fleet.waker());

        let app = ProxyHttpApp::new(Arc::clone(&core))
            .with_models_provider("local")
            .with_worker_socket_app(WorkerSocketApp::new(Arc::clone(&core)))
            .with_internal_secret(Some(INTERNAL_SECRET.to_string()))
            .with_api_key_store(keys)
            .with_request_timeout(Some(Duration::from_secs(20)))
            .with_fleet(Arc::clone(&fleet), FleetHttpOptions::default())
            .router();
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        tokio::spawn(Arc::clone(&fleet).run(std::future::pending()));

        Self {
            addr,
            clouds,
            fleet,
            http: reqwest::Client::new(),
            key,
        }
    }

    /// Makes an API key of the account `account` through the admin API.
    /// Returns its ID and the key itself.
    async fn key(&self, name: &str, account: &str) -> (String, String) {
        let body = json!({"name": name, "account_id": account});
        let (status, made) = self
            .admin(reqwest::Method::POST, "/admin/keys", Some(body))
            .await;
        assert_eq!(status, 201, "{made}");
        assert_eq!(made["account_id"], account, "{made}");
        (
            made["id"].as_str().expect("id").to_string(),
            made["secret"].as_str().expect("secret").to_string(),
        )
    }

    /// Makes an API key as the upgrade leaves one from a release before
    /// accounts: the one key of an account named by the key's own ID.
    async fn key_from_before_accounts(&self, name: &str) -> (String, String) {
        let (id, key) = self.key(name, "about-to-be-its-own").await;
        let (status, moved) = self
            .admin(
                reqwest::Method::PUT,
                &format!("/admin/keys/{id}/account"),
                Some(json!({"account_id": id})),
            )
            .await;
        assert_eq!(status, 200, "{moved}");
        assert_eq!(moved["account_id"], id.as_str(), "{moved}");
        (id, key)
    }

    /// The virtual models a bearer lists at `path`, by ID.
    async fn model_ids(&self, path: &str, bearer: &str) -> Vec<String> {
        let (status, body) = self
            .call(reqwest::Method::GET, path, Some(bearer), None)
            .await;
        assert_eq!(status, 200, "{body}");
        let mut ids = body["data"]
            .as_array()
            .expect("data")
            .iter()
            .map(|model| {
                model["model_id"]
                    .as_str()
                    .or_else(|| model["id"].as_str())
                    .unwrap_or_default()
                    .to_string()
            })
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// A call as the dashboard service makes one: with the internal secret.
    async fn admin(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        self.call(method, path, Some(INTERNAL_SECRET), body).await
    }

    /// A call the dashboard service makes for the account `account`: with
    /// the internal secret, naming the account.
    async fn admin_for(
        &self,
        account: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let join = if path.contains('?') { '&' } else { '?' };
        self.admin(method, &format!("{path}{join}account_id={account}"), body)
            .await
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = self.http.request(method, self.url(path));
        if let Some(bearer) = bearer {
            request = request.bearer_auth(bearer);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("response");
        let status = response.status().as_u16();
        let text = response.text().await.expect("body");
        let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, value)
    }

    /// Stores a `RunPod` key for [`ACCOUNT`] and offers one machine.
    async fn runpod(&self) -> MockCloud {
        let (status, saved) = self
            .admin_for(
                ACCOUNT,
                reqwest::Method::PUT,
                "/admin/fleet/credentials/runpod",
                Some(json!({"api_key": "rpa_0123456789abcdef"})),
            )
            .await;
        assert_eq!(status, 200, "{saved}");
        let cloud = self.clouds.cloud(CloudKind::Runpod);
        cloud.set_offers(vec![cloud.offer("a", "RTX 4090", 24, 0.5)]);
        cloud
    }

    /// Registers a virtual model for [`ACCOUNT`].
    async fn register(&self, model_id: &str) {
        self.register_for(ACCOUNT, model_id).await;
    }

    /// Registers a virtual model for the account `account`, as the
    /// dashboard service does.
    async fn register_for(&self, account: &str, model_id: &str) {
        self.register_source(account, model_id, "org/model", RuntimeKind::Vllm)
            .await;
    }

    async fn register_source(
        &self,
        account: &str,
        model_id: &str,
        source: &str,
        runtime: RuntimeKind,
    ) {
        let (status, body) = self
            .admin_for(
                account,
                reqwest::Method::POST,
                "/admin/virtual-models",
                Some(json!({"model_id": model_id, "type": runtime, "source": source})),
            )
            .await;
        assert_eq!(status, 201, "{body}");
        assert_eq!(body["account_id"], account, "{body}");
    }
}

/// What the stage-1 script of the first rental carries: the instance's ID
/// and its join token.
async fn first_launch(cloud: &MockCloud) -> (String, String) {
    launch_at(cloud, 0).await
}

async fn launch_at(cloud: &MockCloud, index: usize) -> (String, String) {
    timeout(Duration::from_secs(30), wait_for_launch(cloud, index))
        .await
        .expect("an instance is rented")
}

async fn wait_for_launch(cloud: &MockCloud, index: usize) -> (String, String) {
    loop {
        if let Some((_, launch)) = cloud.launches().into_iter().nth(index) {
            return launch_fields(&launch.script);
        }
        sleep(Duration::from_millis(20)).await;
    }
}

fn launch_fields(script: &str) -> (String, String) {
    let field = |name: &str| {
        script
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}='")))
            .and_then(|rest| rest.strip_suffix('\''))
            .unwrap_or_else(|| panic!("no {name} in the boot script"))
            .to_string()
    };
    (field("I"), field("T"))
}

/// A model server that answers chat completions.
async fn spawn_backend() -> SocketAddr {
    spawn_backend_saying("hello from the GPU").await
}

/// Time a cold streaming request at the client, through the real relay and
/// worker. The cloud records a rental in memory and the model loads in a
/// fixed 100 ms. Run explicitly so CI load does not become a latency target.
#[tokio::test]
#[ignore = "local cold-stream timing fixture"]
async fn benchmark_cold_stream_first_output() {
    for runtime in [RuntimeKind::Vllm, RuntimeKind::Sglang] {
        let relay = Relay::start_with_tick(false, FleetConfig::default().tick).await;
        let cloud = relay.runpod().await;
        time_cold_stream_with_launch(&relay, runtime, first_launch(&cloud)).await;
        assert_eq!(cloud.launches().len(), 1);
    }
}

/// Use one provider's HTTP adapter against a loopback market and mock the others.
struct Markets(MockConnector, Arc<dyn Cloud>);

impl CloudConnector for Markets {
    fn connect(&self, kind: CloudKind, secret: &CloudSecret) -> Result<Arc<dyn Cloud>, CloudError> {
        if kind == self.1.kind() {
            Ok(self.1.clone())
        } else {
            self.0.connect(kind, secret)
        }
    }
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with cancelled market previews"]
async fn benchmark_cold_stream_after_cancelled_market_previews() {
    let api = Router::new()
        .route(
            "/marketplace",
            get(async || Json(json!({"code":0, "servers":[]}))),
        )
        .route(
            "/my_orders",
            get(async || Json(json!({"code":0, "orders":[]}))),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let relay = Relay::start_with_connector(false, FleetConfig::default().tick, |clouds| {
        Arc::new(Markets(
            clouds.clone(),
            Arc::new(Clore::new(reqwest::Client::new(), &base, "test")),
        ))
    })
    .await;
    let cloud = relay.runpod().await;
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/credentials/clore",
            Some(json!({"api_key":"clore-test-0123456789"})),
        )
        .await;
    assert_eq!(status, 200);
    let owner = ACCOUNT.to_string();
    let constraints = ResourceConstraints {
        clouds: vec![CloudKind::Clore],
        ..ResourceConstraints::default()
    };
    let preview = || relay.fleet.offers(&owner, &constraints);
    let initial = preview().await;
    assert_eq!(initial.data.len(), 0);
    assert!(
        initial
            .skipped
            .iter()
            .all(|entry| entry.cloud != CloudKind::Clore)
    );
    // All four callers leave while waiting for the next permitted API request.
    let mut previews = Box::pin(futures_util::future::join_all((0..4).map(|_| preview())));
    assert!(futures_util::poll!(&mut previews).is_pending());
    drop(previews);
    time_cold_stream(&relay, &cloud, 0).await;
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with stock moving between providers"]
async fn benchmark_cold_stream_when_the_last_offer_is_taken() {
    let attempts = tokio::join!(
        time_stock_move(RuntimeKind::Vllm, 0, 0.21),
        time_stock_move(RuntimeKind::Sglang, 0, 0.21)
    );
    assert_eq!(attempts, (1, 1));
}

#[tokio::test]
#[ignore = "cold stream after the same serving image has already rejected an older NVIDIA driver"]
async fn benchmark_cold_stream_on_clore_after_driver_failure() {
    let runs = tokio::join!(
        time_clore_driver(RuntimeKind::Vllm),
        time_clore_driver(RuntimeKind::Sglang)
    );
    assert_eq!(runs, (vec![102], vec![102]));
}

const OLD_DRIVER: &str = "The NVIDIA driver on your system is too old (found version 12060)";

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloreListings {
    DriverPair,
    PriceRise,
}

fn clore_market(
    market: CloreListings,
    created: tokio::sync::mpsc::UnboundedSender<(u64, (String, String))>,
) -> Router {
    use base64::Engine as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    let orders = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listed = Arc::clone(&orders);
    let rented = Arc::clone(&orders);
    let repriced = Arc::new(AtomicBool::new(false));
    let catalog = Arc::clone(&repriced);
    let create_order = move |Json(body): Json<Value>| {
        let created = created.clone();
        let rows = Arc::clone(&rented);
        let repriced = Arc::clone(&repriced);
        async move {
            let host = body["renting_server"].as_u64().unwrap();
            if market == CloreListings::PriceRise {
                assert_eq!(host, 101);
                if !repriced.swap(true, Ordering::Relaxed) {
                    assert_eq!(body["required_price"], 4.32);
                    return Json(json!({"code":6,"error":"price_not_matching"}));
                }
            }
            assert_eq!(body["required_price"], 4.8);
            let script: String = (0..)
                .map_while(|i| body["env"][format!("MR_BOOT_{i}")].as_str())
                .collect();
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(script)
                .unwrap();
            let ct = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            rows.lock().await.push(json!({
                "id":host + 1000, "si":host, "ct":ct, "price":4.8, "currency":"USD-Blockchain"
            }));
            created
                .send((host, launch_fields(std::str::from_utf8(&decoded).unwrap())))
                .unwrap();
            Json(json!({"code":0}))
        }
    };
    let marketplace = async move || {
        if market == CloreListings::PriceRise {
            let day = if catalog.load(Ordering::Relaxed) {
                4.8
            } else {
                4.32
            };
            return Json(json!({"code":0,"servers":[{
                "id":101,"mrl":24,"price":{"on_demand":{"USD-Blockchain":day}},
                "specs":{"gpu":"1x NVIDIA RTX 3090","gpuram":24,"net":{"down":960}}
            }]}));
        }
        let rows = [(101, "12.6"), (102, "13.0")].map(|(id, cuda)| json!({
            "id":id, "cuda_version":cuda, "mrl":24, "price":{"on_demand":{"USD-Blockchain":4.8}},
            "specs":{"gpu":"1x NVIDIA RTX 3090","gpuram":24,"net":{"down":800}}
        }));
        Json(json!({"code":0,"servers":rows}))
    };
    Router::new()
        .route("/marketplace", get(marketplace))
        .route(
            "/my_orders",
            get(move || {
                let rows = Arc::clone(&listed);
                async move { Json(json!({"code":0,"orders":*rows.lock().await})) }
            }),
        )
        .route("/create_order", post(create_order))
        .route(
            "/cancel_order",
            post(move |Json(body): Json<Value>| {
                let rows = Arc::clone(&orders);
                async move {
                    rows.lock().await.retain(|r| r["id"] != body["id"]);
                    Json(json!({"code":0}))
                }
            }),
        )
}

async fn relay_with_clore(api: Router, store: Arc<MemoryFleetStore>) -> Relay {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, api).await.unwrap();
    });
    let relay = Relay::start_with_store(
        false,
        Duration::from_millis(250),
        |clouds| {
            Arc::new(Markets(
                clouds.clone(),
                Arc::new(Clore::new(reqwest::Client::new(), &base, "test")),
            ))
        },
        store,
    )
    .await;
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/credentials/clore",
            Some(json!({"api_key":"clore-test-0123456789"})),
        )
        .await;
    assert_eq!(status, 200);
    relay
}

async fn time_clore_driver(runtime: RuntimeKind) -> Vec<u64> {
    let store = Arc::new(MemoryFleetStore::new());
    seed_boot_failure(
        &store,
        CloudKind::Vast,
        "previous-host",
        runtime,
        Some(OLD_DRIVER),
    )
    .await;
    let (created, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let relay = relay_with_clore(clore_market(CloreListings::DriverPair, created), store).await;
    let runpod = relay.runpod().await;
    runpod.set_offers(vec![runpod.offer("premium", "RTX A6000", 48, 0.34)]);
    register_benchmark_model(&relay, runtime).await;
    let mut rented = Vec::new();
    let boot = async {
        loop {
            let (host, (instance, token)) = tokio::select! {
                launch = launches.recv() => launch.unwrap(),
                _ = wait_for_launch(&runpod, 0) => panic!("the premium RunPod offer was rented"),
            };
            rented.push(host);
            eprintln!("Clore started host {host} ({runtime:?})");
            let order = (host + 1000).to_string();
            let (status, _) = relay
                .call(
                    reqwest::Method::GET,
                    &format!("/v1/fleet/bootstrap?instance={instance}&cloud_id={order}"),
                    Some(&token),
                    None,
                )
                .await;
            assert_eq!(status, 200);
            if host == 102 {
                break (instance, token);
            }
            assert_eq!(host, 101);
            relay
                .http
                .post(relay.url("/v1/fleet/report"))
                .bearer_auth(token)
                .form(&[
                    ("phase", "failed"),
                    ("detail", "the model server exited before it was ready"),
                    ("log", OLD_DRIVER),
                    ("cloud_id", order.as_str()),
                ])
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        }
    };
    time_registered_cold_stream(&relay, runtime, boot, 60).await;
    assert_eq!(runpod.launches().len(), 0);
    eprintln!("Clore rental hosts {rented:?} ({runtime:?})");
    rented
}

#[tokio::test]
#[ignore = "cold stream when Clore raises a 3090 quote and another market has a pricier fallback"]
async fn benchmark_cold_stream_after_clore_price_change() {
    let winners = tokio::join!(
        time_clore_price(RuntimeKind::Vllm),
        time_clore_price(RuntimeKind::Sglang)
    );
    assert_eq!(winners, (CloudKind::Clore, CloudKind::Clore));
}

async fn time_clore_price(runtime: RuntimeKind) -> CloudKind {
    let (created, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let relay = relay_with_clore(
        clore_market(CloreListings::PriceRise, created),
        Arc::new(MemoryFleetStore::new()),
    )
    .await;
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/credentials/vast",
            Some(json!({"api_key":"vast-test-0123456789"})),
        )
        .await;
    assert_eq!(status, 200);
    let vast = relay.clouds.cloud(CloudKind::Vast);
    let mut fallback = vast.offer("premium", "RTX A6000", 48, 0.315);
    fallback.fixed_usd = 0.10;
    fallback.download_mbps = Some(160);
    vast.set_offers(vec![fallback]);
    register_benchmark_model(&relay, runtime).await;
    let mut selected = CloudKind::Vast;
    let boot = async {
        let (launch, mbps) = tokio::select! {
            launch = launches.recv() => {
                let (host, (instance, token)) = launch.unwrap();
                assert_eq!(host, 101);
                let (status, _) = relay.call(reqwest::Method::GET,
                    &format!("/v1/fleet/bootstrap?instance={instance}&cloud_id=1101"), Some(&token), None).await;
                assert_eq!(status, 200);
                selected = CloudKind::Clore;
                ((instance, token), 960)
            }
            launch = first_launch(&vast) => (launch, 160),
        };
        sleep(Duration::from_millis(256 * 8 * 1000 / mbps)).await;
        launch
    };
    time_registered_cold_stream(&relay, runtime, boot, 45).await;
    assert_eq!(
        vast.launches().len(),
        usize::from(selected == CloudKind::Vast)
    );
    assert!(launches.try_recv().is_err());
    eprintln!("Selected {selected} after Clore refused the old daily price ({runtime:?})");
    selected
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with stale costlier fallback listings"]
async fn benchmark_cold_stream_with_stale_premium_fallbacks() {
    let attempts = tokio::join!(
        time_stock_move(RuntimeKind::Vllm, 4, 0.21),
        time_stock_move(RuntimeKind::Sglang, 4, 0.21)
    );
    assert_eq!(attempts, (1, 1));
}

#[tokio::test]
async fn cold_stream_rents_new_stock_below_the_remaining_fallback_rate() {
    let attempts = tokio::join!(
        time_stock_move(RuntimeKind::Vllm, 4, 0.24),
        time_stock_move(RuntimeKind::Sglang, 4, 0.24)
    );
    assert_eq!(attempts, (1, 1));
}

async fn time_stock_move(runtime: RuntimeKind, premium_fallbacks: usize, new_rate: f64) -> usize {
    let relay = Relay::start_with_tick(false, FleetConfig::default().tick).await;
    let runpod = relay.runpod().await;
    let mut replacement = runpod.offer("3090", "RTX 3090", 24, new_rate);
    replacement.trust = Some("community".into());
    runpod.set_offers(vec![replacement.clone()]);
    runpod.push_offers(vec![]);
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/credentials/vast",
            Some(json!({"api_key": "vast-test-0123456789"})),
        )
        .await;
    assert_eq!(status, 200);
    let vast = relay.clouds.cloud(CloudKind::Vast);
    let mut listings = vec![vast.offer("gone", "RTX 3090", 24, 0.21)];
    for i in 0..premium_fallbacks {
        listings.push(vast.offer(&format!("premium-{i}"), "RTX A6000", 48, 0.34));
    }
    for _ in &listings {
        vast.push_rent(MockRent::Fail(CloudError::NoRoom("no_such_ask".into())));
    }
    vast.set_offers(listings);
    register_benchmark_model(&relay, runtime).await;
    // Allow the original planner's first backoff to elapse in a baseline run.
    time_registered_cold_stream(&relay, runtime, wait_for_launch(&runpod, 0), 45).await;
    eprintln!(
        "Vast rental attempts {} ({runtime:?})",
        vast.launches().len()
    );
    assert_eq!(vast.live().len(), 0);
    assert_eq!(runpod.launches().len(), 1);
    assert_eq!(runpod.launches()[0].0, replacement);
    assert_eq!(runpod.live().len(), 1);
    vast.launches().len()
}

async fn relay_with_lium(api: Router) -> Relay {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let relay = Relay::start_with_connector(false, FleetConfig::default().tick, |clouds| {
        Arc::new(Markets(
            clouds.clone(),
            Arc::new(Lium::new(reqwest::Client::new(), &base, "test")),
        ))
    })
    .await;
    let (status, body) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/credentials/lium",
            Some(json!({"api_key":"lium-test-0123456789"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    relay
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with concurrent Lium inventory previews"]
async fn benchmark_cold_stream_during_lium_inventory_previews() {
    let reads = tokio::join!(
        time_lium_previews(RuntimeKind::Vllm),
        time_lium_previews(RuntimeKind::Sglang)
    );
    assert_eq!(reads, (1, 1));
}

async fn time_lium_previews(runtime: RuntimeKind) -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let reads = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&reads);
    let first_read = Arc::new(tokio::sync::Notify::new());
    let started = Arc::clone(&first_read);
    // Model a busy inventory endpoint serving one 100 ms request at a time.
    let capacity = Arc::new(tokio::sync::Semaphore::new(1));
    let api = Router::new()
        .route("/pods", get(async || Json(json!([]))))
        .route(
            "/executors",
            get(move || {
                let capacity = Arc::clone(&capacity);
                let started = Arc::clone(&started);
                count.fetch_add(1, Ordering::Relaxed);
                async move {
                    let _slot = capacity.acquire().await.unwrap();
                    started.notify_one();
                    sleep(Duration::from_millis(100)).await;
                    Json(lium_inventory(0.20))
                }
            }),
        );
    let relay = relay_with_lium(api).await;
    let runpod = relay.runpod().await;
    let cheapest = runpod.offer("3090", "RTX 3090", 24, 0.19);
    runpod.set_offers(vec![cheapest.clone()]);
    register_benchmark_model(&relay, runtime).await;
    let owner = ACCOUNT.to_owned();
    let constraints = ResourceConstraints {
        clouds: vec![CloudKind::Lium],
        ..Default::default()
    };
    let previews =
        futures_util::future::join_all((0..4).map(|_| relay.fleet.offers(&owner, &constraints)));
    let cold = async {
        first_read.notified().await;
        time_registered_cold_stream(&relay, runtime, first_launch(&runpod), 10).await;
    };
    let (quotes, ()) = tokio::join!(previews, cold);
    for quote in quotes {
        assert_eq!(quote.data.len(), 3);
        assert!(
            quote
                .data
                .iter()
                .all(|offer| offer.cloud == CloudKind::Lium)
        );
    }
    assert_eq!(runpod.launches().len(), 1);
    assert_eq!(runpod.launches()[0].0, cheapest);
    let reads = reads.load(Ordering::Relaxed);
    eprintln!("Lium inventory reads {reads} ({runtime:?})");
    reads
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with a provider refusing the runtime image"]
async fn benchmark_cold_stream_after_lium_image_refusal() {
    let (vllm, sglang) = tokio::join!(
        time_lium_image_refusal(RuntimeKind::Vllm),
        time_lium_image_refusal(RuntimeKind::Sglang)
    );
    // One refused rent, all three executors still available for another image.
    assert_eq!((vllm, sglang), ((1, 3), (1, 3)));
}

async fn time_lium_image_refusal(runtime: RuntimeKind) -> (usize, usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let attempts = Arc::new(AtomicUsize::new(0));
    let rents = Arc::clone(&attempts);
    let api = Router::new()
        .route("/pods", get(async || Json(json!([]))))
        .route("/executors", get(async || {
            Json((0..3).map(|i| json!({
                "id":format!("executor-{i}"), "tier":"secure", "price_per_gpu":0.20,
                "available_gpu_count":1, "gpu_count":1, "specs":{
                    "gpu":{"details":[{"name":"NVIDIA GeForce RTX 3090","capacity":24576}]}
                }
            })).collect::<Vec<_>>())
        }))
        .route("/templates", post(async || Json(json!({"id":"template"}))))
        .route("/templates/{id}", axum::routing::delete(async || axum::http::StatusCode::NO_CONTENT))
        .route("/executors/{id}/rent", post(move || {
            rents.fetch_add(1, Ordering::Relaxed);
            async {
                (axum::http::StatusCode::BAD_REQUEST,
                 Json(json!({"success":false,"error":{"code":"image_needs_registry_credentials"},
                             "message":"Registry needs a login"})))
            }
        }));
    let relay = relay_with_lium(api).await;
    let runpod = relay.runpod().await;
    let fallback = runpod.offer("3090", "RTX 3090", 24, 0.21);
    runpod.set_offers(vec![fallback.clone()]);
    time_cold_stream_with_launch(&relay, runtime, first_launch(&runpod)).await;
    assert_eq!(runpod.launches().len(), 1);
    assert_eq!(runpod.launches()[0].0, fallback);
    let offers = relay
        .fleet
        .offers(&ACCOUNT.to_string(), &ResourceConstraints::default())
        .await;
    let available = offers
        .data
        .iter()
        .filter(|o| o.cloud == CloudKind::Lium)
        .count();
    let attempts = attempts.load(Ordering::Relaxed);
    eprintln!("Lium rental refusals {attempts}, available executors {available} ({runtime:?})");
    (attempts, available)
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture after a four-GPU Lium refusal"]
async fn benchmark_cold_stream_after_lium_gpu_count_refusal() {
    let (vllm, sglang) = tokio::join!(
        time_lium_market_change(RuntimeKind::Vllm, LiumChange::Count),
        time_lium_market_change(RuntimeKind::Sglang, LiumChange::Count)
    );
    assert_eq!((vllm, sglang), (CloudKind::Lium, CloudKind::Lium));
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture after a provider changes its quote"]
async fn benchmark_cold_stream_after_lium_price_change() {
    let (vllm, sglang) = tokio::join!(
        time_lium_market_change(RuntimeKind::Vllm, LiumChange::Price),
        time_lium_market_change(RuntimeKind::Sglang, LiumChange::Price)
    );
    assert_eq!((vllm, sglang), (CloudKind::Lium, CloudKind::Lium));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LiumChange {
    Count,
    Price,
}

fn lium_inventory(shared_rate: f64) -> [Value; 3] {
    let executor = |id: &str, total, rate| {
        json!({
            "id": id, "tier": "secure", "price_per_gpu": rate, "gpu_count": total,
            "min_gpu_count_for_rental": 1, "available_gpu_count": total,
            "specs": {"gpu": {"details": [{"name": "RTX 3090", "capacity": 24576}]}}
        })
    };
    [
        executor("shared", 4, shared_rate),
        executor("stale-a", 1, 0.21),
        executor("stale-b", 1, 0.22),
    ]
}

fn lium_market(
    change: LiumChange,
    attempts: Arc<Mutex<Vec<(String, u64)>>>,
    pods: Arc<Mutex<Vec<Value>>>,
    accepted: tokio::sync::mpsc::UnboundedSender<(String, String)>,
    refusal: tokio::sync::mpsc::UnboundedSender<()>,
) -> Router {
    use axum::{extract::Path, http::StatusCode};
    use base64::Engine as _;

    let templates = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let created = Arc::clone(&templates);
    let rented = Arc::clone(&pods);
    let repriced = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let catalog = Arc::clone(&repriced);
    let inventory = move || {
        let rate =
            if change == LiumChange::Price && !catalog.load(std::sync::atomic::Ordering::Relaxed) {
                0.18
            } else {
                0.20
            };
        std::future::ready(Json(lium_inventory(rate)))
    };
    let template = move |Json(body): Json<Value>| {
        let created = Arc::clone(&created);
        async move {
            let id = body["name"].as_str().unwrap();
            let script = base64::engine::general_purpose::STANDARD
                .decode(body["environment"]["MR_BOOT"].as_str().unwrap())
                .unwrap();
            let launch = launch_fields(std::str::from_utf8(&script).unwrap());
            created.lock().await.insert(id.to_owned(), launch);
            Json(json!({"id": id}))
        }
    };
    let rent = move |Path(id): Path<String>, Json(body): Json<Value>| {
        let templates = Arc::clone(&templates);
        let attempts = Arc::clone(&attempts);
        let pods = Arc::clone(&rented);
        let accepted = accepted.clone();
        let repriced = Arc::clone(&repriced);
        let refusal = refusal.clone();
        async move {
            let count = body["gpu_count"].as_u64().unwrap();
            attempts.lock().await.push((id.clone(), count));
            if id == "shared"
                && change == LiumChange::Price
                && body["expected_price_per_gpu_hour"] == json!(0.18)
            {
                repriced.store(true, std::sync::atomic::Ordering::Relaxed);
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "success": false, "error": {"code":"price_changed"}, "message":{"price_per_gpu_hour":0.20}
                    })),
                );
            }
            let code = if count == 4 {
                assert_eq!(id, "shared");
                refusal.send(()).unwrap();
                "gpu_count_invalid"
            } else if id == "shared" {
                assert_eq!(count, 1);
                assert_eq!(body["expected_price_per_gpu_hour"], json!(0.20));
                let template_id = body["template_id"].as_str().unwrap();
                let launch = templates.lock().await.remove(template_id).unwrap();
                pods.lock().await.push(json!({
                    "id": "p", "pod_name": body["pod_name"], "status": "RUNNING", "price": 0.20
                }));
                accepted.send(launch).unwrap();
                return (
                    StatusCode::OK,
                    Json(json!({"success": true, "pod_id": "p"})),
                );
            } else {
                "node_unavailable"
            };
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"success": false, "error": {"code": code}})),
            )
        }
    };
    Router::new()
        .route(
            "/pods",
            get(move || {
                let pods = Arc::clone(&pods);
                async move { Json(pods.lock().await.clone()) }
            }),
        )
        .route("/executors", get(inventory))
        .route("/templates", post(template))
        .route(
            "/templates/{id}",
            axum::routing::delete(async || StatusCode::NO_CONTENT),
        )
        .route("/executors/{id}/rent", post(rent))
}

async fn time_lium_market_change(runtime: RuntimeKind, change: LiumChange) -> CloudKind {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let pods = Arc::new(Mutex::new(Vec::new()));
    let (accepted, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let (refusal, mut refused) = tokio::sync::mpsc::unbounded_channel();
    let api = lium_market(
        change,
        Arc::clone(&attempts),
        Arc::clone(&pods),
        accepted,
        refusal,
    );
    let relay = relay_with_lium(api).await;
    let runpod = relay.runpod().await;
    let fallback = runpod.offer("fallback", "RTX A6000", 48, 0.34);
    runpod.set_offers(vec![fallback]);
    if change == LiumChange::Count {
        let (status, body) = relay
            .admin_for(
                ACCOUNT,
                reqwest::Method::POST,
                "/admin/virtual-models",
                Some(
                    json!({"model_id":"large","source":"org/large","type":runtime,
                    "constraints":{"gpu_count":4},"scaling":{"min_instances":1}}),
                ),
            )
            .await;
        assert_eq!(status, 201, "{body}");
        timeout(Duration::from_secs(10), refused.recv())
            .await
            .unwrap()
            .unwrap();
        sleep(Duration::from_secs(2)).await; // Let the setup rent interval elapse.
    }
    register_benchmark_model(&relay, runtime).await;
    let mut selected = CloudKind::Lium;
    let boot = async {
        tokio::select! {
            launch = launches.recv() => launch.unwrap(),
            launch = first_launch(&runpod) => { selected = CloudKind::Runpod; launch }
        }
    };
    time_registered_cold_stream(&relay, runtime, boot, 10).await;
    let attempts = attempts.lock().await;
    let runpod_rents = runpod.live().len();
    let lium_rents = pods.lock().await.len();
    assert_eq!(lium_rents + runpod_rents, 1);
    if selected == CloudKind::Lium {
        assert_eq!(
            attempts.as_slice(),
            [
                (
                    "shared".into(),
                    if change == LiumChange::Count { 4 } else { 1 }
                ),
                ("shared".into(), 1)
            ]
        );
    }
    eprintln!("Selected {selected}, Lium rent calls {attempts:?} ({runtime:?})");
    selected
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture after a capacity rejection"]
async fn benchmark_cold_stream_after_four_gpu_capacity_miss() {
    let relay = Relay::start_with_tick(false, FleetConfig::default().tick).await;
    let cloud = relay.runpod().await;
    let mut four = cloud.offer("a", "RTX 4090", 24, 0.80);
    four.gpu_count = 4;
    cloud.set_offers(vec![four]);
    cloud.push_rent(MockRent::Fail(CloudError::NoRoom(
        "no four cards on one host".into(),
    )));
    let (status, body) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::POST,
            "/admin/virtual-models",
            Some(json!({
                "model_id": "large", "type": "sglang", "source": "org/model",
                "constraints": {"gpu_count": 4}, "scaling": {"min_instances": 1}
            })),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    first_launch(&cloud).await;
    cloud.set_offers(vec![cloud.offer("a", "RTX 4090", 24, 0.20)]);
    time_cold_stream(&relay, &cloud, 1).await;
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture after a different workload fails to boot"]
async fn benchmark_cold_stream_after_unrelated_pool_failure() {
    let relay = Relay::start_with_tick(false, FleetConfig::default().tick).await;
    let cloud = relay.runpod().await;
    let mut offer = cloud.offer("rtx-3090", "RTX 3090", 24, 0.22);
    offer.trust = Some("community".into());
    cloud.set_offers(vec![offer.clone()]);
    let (status, body) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::POST,
            "/admin/virtual-models",
            Some(json!({
                "model_id": "other", "type": "sglang", "source": "org/other",
                "scaling": {"min_instances": 1}
            })),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    first_launch(&cloud).await;
    let rental = cloud.live()[0].id.clone();
    cloud.set_rental_state(&rental, modelrelay_fleet::cloud::RentalState::Stopped);
    relay.fleet.tick().await;
    assert_eq!(cloud.ended(), [rental]);

    time_cold_stream(&relay, &cloud, 1).await;
    assert_eq!(cloud.launches()[1].0, offer);
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with a failed RunPod tier lookup"]
async fn benchmark_cold_stream_with_one_failed_runpod_catalog() {
    time_runpod_catalogs(RuntimeKind::Vllm, 0).await;
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with concurrent RunPod catalog previews"]
async fn benchmark_cold_stream_during_runpod_catalog_previews() {
    tokio::join!(
        time_runpod_catalogs(RuntimeKind::Vllm, 4),
        time_runpod_catalogs(RuntimeKind::Sglang, 4)
    );
}

fn runpod_catalog(
    busy: bool,
    count: Arc<std::sync::atomic::AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
) -> axum::routing::MethodRouter {
    use axum::extract::Query;
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;

    let slots = Arc::new(tokio::sync::Semaphore::new(2));
    get(move |Query(q): Query<HashMap<String, String>>| {
        let slots = Arc::clone(&slots);
        let started = Arc::clone(&started);
        count.fetch_add(1, Ordering::Relaxed);
        async move {
            let _slot = slots.acquire().await.unwrap();
            started.notify_one();
            if busy {
                sleep(Duration::from_millis(150)).await;
            } else if q["cloud"] == "SECURE" {
                return Json(json!({"message":"catalog unavailable"}));
            }
            Json(json!({"gpus": [{
                "id": "3090", "name": "RTX 3090", "memory": 24,
                "availability": "HIGH", "price": {"community": 0.19, "secure": 0.30}
            }]}))
        }
    })
}

fn benchmark_runpod_pods(
    pods: &Arc<Mutex<Vec<Value>>>,
    created: tokio::sync::mpsc::UnboundedSender<(String, String)>,
) -> axum::routing::MethodRouter {
    use base64::Engine as _;
    let listed = Arc::clone(pods);
    let rented = Arc::clone(pods);
    get(move || {
        let pods = Arc::clone(&listed);
        async move { Json(json!({"pods":*pods.lock().await})) }
    })
    .post(move |Json(body): Json<Value>| {
        let pods = Arc::clone(&rented);
        let created = created.clone();
        async move {
            let cost = match (body["cloud"].as_str(), body["gpu"]["id"].as_str()) {
                (Some("COMMUNITY"), Some("3090")) => 0.19,
                (Some("SECURE"), Some("a6000")) => 0.34,
                quote => panic!("unexpected RunPod tier and GPU {quote:?}"),
            };
            let script = base64::engine::general_purpose::STANDARD
                .decode(body["env"]["MR_BOOT"].as_str().unwrap())
                .unwrap();
            let pod = json!({"id":"pod", "name":body["name"], "status":"RUNNING", "cost":cost, "gpu":body["gpu"]["id"]});
            pods.lock().await.push(pod.clone());
            created.send(launch_fields(std::str::from_utf8(&script).unwrap())).unwrap();
            Json(pod)
        }
    })
}

async fn relay_with_runpod_market(api: Router) -> Relay {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let relay = Relay::start_with_connector(false, FleetConfig::default().tick, |_| {
        Arc::new(HttpConnector::with_endpoints(CloudEndpoints {
            runpod: base.clone(),
            vast: base,
            ..CloudEndpoints::default()
        }))
    })
    .await;
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/credentials/runpod",
            Some(json!({"api_key":"runpod-test-0123456789"})),
        )
        .await;
    assert_eq!(status, 200);
    relay
}

async fn time_runpod_catalogs(runtime: RuntimeKind, previews: usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (created, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let pods = Arc::new(Mutex::new(Vec::new()));
    let reads = Arc::new(AtomicUsize::new(0));
    let first_read = Arc::new(tokio::sync::Notify::new());
    let api = Router::new()
        .route(
            "/catalog/gpus",
            runpod_catalog(previews > 0, Arc::clone(&reads), Arc::clone(&first_read)),
        )
        .route("/pods", benchmark_runpod_pods(&pods, created));
    let relay = relay_with_runpod_market(api).await;
    register_benchmark_model(&relay, runtime).await;
    let owner = ACCOUNT.to_string();
    let constraints = ResourceConstraints::default();
    let lookups = futures_util::future::join_all(
        (0..previews).map(|_| relay.fleet.offers(&owner, &constraints)),
    );
    let stream = async {
        if previews > 0 {
            first_read.notified().await;
        }
        time_registered_cold_stream(
            &relay,
            runtime,
            async { launches.recv().await.unwrap() },
            10,
        )
        .await;
    };
    let (quotes, ()) = tokio::join!(lookups, stream);
    for quote in quotes {
        assert_eq!(quote.data.len(), 2);
        assert_eq!(quote.data[0].hourly_usd.to_bits(), 0.19_f64.to_bits());
    }
    eprintln!(
        "RunPod catalog reads {} ({runtime:?})",
        reads.load(Ordering::Relaxed)
    );
    assert_eq!(pods.lock().await.len(), 1);
}

/// Keep a `RunPod` Community preview in flight across a Vast rejection. Its old
/// snapshot is released only after placement commits to a replacement.
#[derive(Default)]
struct MovingStock {
    vast_rent: tokio::sync::Notify,
    preview_started: tokio::sync::Notify,
    replacement_rented: tokio::sync::Notify,
    community_reads: std::sync::atomic::AtomicUsize,
}

fn vast_single_3090() -> Router {
    Router::new()
        .route(
            "/api/v1/instances/",
            get(async || Json(json!({"instances":[]}))),
        )
        .route(
            "/api/v0/bundles/",
            post(async || {
                Json(json!({"offers":[{
                    "id":1, "gpu_name":"RTX 3090", "gpu_ram":24576, "dph_total":0.21
                }]}))
            }),
        )
}

fn moving_stock_market(market: &Arc<MovingStock>) -> Router {
    use axum::extract::Query;
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;

    let vast = Arc::clone(market);
    let runpod = Arc::clone(market);
    vast_single_3090()
        .route(
            "/api/v0/asks/1/",
            axum::routing::put(move || {
                let market = Arc::clone(&vast);
                async move {
                    market.vast_rent.notify_one();
                    market.preview_started.notified().await;
                    axum::http::StatusCode::GONE
                }
            }),
        )
        .route(
            "/catalog/gpus",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let market = Arc::clone(&runpod);
                async move {
                    if q["cloud"] == "SECURE" {
                        return Json(json!({"gpus":[{"id":"a6000","name":"RTX A6000","memory":48,
                        "availability":"HIGH","price":{"secure":0.34}}]}));
                    }
                    match market.community_reads.fetch_add(1, Ordering::Relaxed) {
                        0 => Json(json!({"gpus":[]})),
                        1 => {
                            market.preview_started.notify_one();
                            market.replacement_rented.notified().await;
                            Json(json!({"gpus":[]}))
                        }
                        _ => Json(json!({"gpus":[{"id":"3090","name":"RTX 3090","memory":24,
                        "availability":"HIGH","price":{"community":0.19}}]})),
                    }
                }
            }),
        )
}

#[tokio::test]
async fn cold_stream_refreshes_other_clouds_after_a_stockout_during_a_preview() {
    let (vllm, sglang) = tokio::join!(
        time_cross_cloud_refresh(RuntimeKind::Vllm),
        time_cross_cloud_refresh(RuntimeKind::Sglang),
    );
    assert_eq!([vllm.as_str(), sglang.as_str()], ["3090"; 2]);
}

async fn relay_with_vast_and_runpod(api: Router) -> Relay {
    let relay = relay_with_runpod_market(api).await;
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/credentials/vast",
            Some(json!({"api_key":"vast-test-0123456789"})),
        )
        .await;
    assert_eq!(status, 200);
    relay
}

async fn time_cross_cloud_refresh(runtime: RuntimeKind) -> String {
    let market = Arc::new(MovingStock::default());
    let (created, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let pods = Arc::new(Mutex::new(Vec::new()));
    let api = moving_stock_market(&market).route("/pods", benchmark_runpod_pods(&pods, created));
    let relay = relay_with_vast_and_runpod(api).await;
    register_benchmark_model(&relay, runtime).await;
    let preview = async {
        market.vast_rent.notified().await;
        let constraints = ResourceConstraints {
            clouds: vec![CloudKind::Runpod],
            ..Default::default()
        };
        let offers = relay.fleet.offers(&ACCOUNT.to_string(), &constraints).await;
        assert_eq!(offers.data.len(), 1);
        assert_eq!(offers.data[0].gpu, "RTX A6000");
    };
    let launch = async {
        let credentials = launches.recv().await.unwrap();
        market.replacement_rented.notify_one();
        credentials
    };
    tokio::join!(
        preview,
        time_registered_cold_stream(&relay, runtime, launch, 10)
    );
    let pods = pods.lock().await;
    assert_eq!(pods.len(), 1);
    eprintln!(
        "Selected {} at {} USD/hour ({runtime:?})",
        pods[0]["gpu"], pods[0]["cost"]
    );
    pods[0]["gpu"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn cold_stream_recovers_a_partial_catalog_when_the_last_offer_is_taken() {
    let same_launch = tokio::join!(
        time_partial_catalog_refresh(RuntimeKind::Vllm),
        time_partial_catalog_refresh(RuntimeKind::Sglang)
    );
    assert_eq!(
        same_launch,
        (true, true),
        "the original launch should serve"
    );
}

async fn time_partial_catalog_refresh(runtime: RuntimeKind) -> bool {
    use axum::extract::Query;
    use std::collections::HashMap;
    use std::sync::OnceLock;

    let refused_name = Arc::new(OnceLock::<String>::new());
    let vast = Arc::clone(&refused_name);
    let community = Arc::clone(&refused_name);
    let (created, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let pods = Arc::new(Mutex::new(Vec::new()));
    let api = vast_single_3090()
        .route(
            "/api/v0/asks/1/",
            axum::routing::put(move |Json(body): Json<Value>| async move {
                vast.set(body["label"].as_str().unwrap().to_owned())
                    .unwrap();
                axum::http::StatusCode::GONE
            }),
        )
        .route(
            "/catalog/gpus",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                if q["cloud"] == "SECURE" {
                    return Json(json!({"message":"catalog unavailable"}));
                }
                if community.get().is_none() {
                    return Json(json!({"gpus":[]}));
                }
                Json(json!({"gpus":[{"id":"3090","name":"RTX 3090","memory":24,
                "availability":"HIGH","price":{"community":0.19}}]}))
            }),
        )
        .route("/pods", benchmark_runpod_pods(&pods, created));
    let relay = relay_with_vast_and_runpod(api).await;
    register_benchmark_model(&relay, runtime).await;
    time_registered_cold_stream(
        &relay,
        runtime,
        async { launches.recv().await.unwrap() },
        45,
    )
    .await;
    let pods = pods.lock().await;
    assert_eq!(pods.len(), 1);
    assert_eq!(pods[0]["gpu"], "3090");
    assert_eq!(pods[0]["cost"], 0.19);
    pods[0]["name"].as_str() == Some(refused_name.get().unwrap().as_str())
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with sold-out Salad classes"]
async fn benchmark_cold_stream_after_salad_stockout() {
    tokio::join!(
        time_salad_stock_search(RuntimeKind::Vllm, SaladMarket::Sparse, 0),
        time_salad_stock_search(RuntimeKind::Sglang, SaladMarket::Sparse, 0)
    );
}

#[tokio::test]
#[ignore = "cold stream while a grouped availability check takes five seconds"]
async fn benchmark_cold_stream_with_slow_salad_group_stock() {
    tokio::join!(
        time_salad_stock_search(RuntimeKind::Vllm, SaladMarket::SlowGroup, 0),
        time_salad_stock_search(RuntimeKind::Sglang, SaladMarket::SlowGroup, 0)
    );
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with an available Salad class on cooldown"]
async fn benchmark_cold_stream_after_salad_class_failure() {
    time_salad_stock_search(RuntimeKind::Vllm, SaladMarket::FailedClass, 0).await;
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with simultaneous Salad offer previews"]
async fn benchmark_cold_stream_during_salad_stock_previews() {
    for runtime in [RuntimeKind::Vllm, RuntimeKind::Sglang] {
        time_salad_stock_search(runtime, SaladMarket::Sparse, 3).await;
    }
}

#[tokio::test]
#[ignore = "cold stream during a rate-limited Salad price catalog read"]
async fn benchmark_cold_stream_during_salad_catalog_preview() {
    let (vllm, sglang) = tokio::join!(
        time_salad_catalog_preview(RuntimeKind::Vllm),
        time_salad_catalog_preview(RuntimeKind::Sglang)
    );
    for result in [vllm, sglang] {
        assert_eq!(result, (1, "class-7".into()));
    }
}

async fn time_salad_catalog_preview(runtime: RuntimeKind) -> (usize, String) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let reads = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&reads);
    let first_read = Arc::new(tokio::sync::Notify::new());
    let started = Arc::clone(&first_read);
    let capacity = Arc::new(tokio::sync::Semaphore::new(1));
    let market = SaladMarket::TiedClasses;
    let catalog = get(move || {
        let capacity = Arc::clone(&capacity);
        let started = Arc::clone(&started);
        count.fetch_add(1, Ordering::Relaxed);
        async move {
            use axum::http::StatusCode;
            let Ok(_slot) = capacity.try_acquire() else {
                return (StatusCode::TOO_MANY_REQUESTS, Json(json!({})));
            };
            started.notify_one();
            sleep(Duration::from_millis(200)).await;
            (
                StatusCode::OK,
                Json(json!({"items":salad_market_classes(market)})),
            )
        }
    });
    let store = Arc::new(MemoryFleetStore::new());
    let model = seed_salad_timings(&store, runtime).await;
    let (created, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let groups = Arc::new(Mutex::new(Vec::new()));
    let api = salad_stock_market(
        Arc::clone(&groups),
        created,
        market,
        Duration::ZERO,
        Arc::default(),
        Arc::default(),
        catalog,
    );
    let relay = relay_with_salad(api, store).await;
    register_stream_model(&relay, model).await;
    let owner = ACCOUNT.to_owned();
    let only_4080 = ResourceConstraints {
        gpu_models: vec!["RTX 4080".into()],
        min_vram_gb: 16,
        ..Default::default()
    };
    let cold = async {
        first_read.notified().await;
        time_registered_cold_stream(
            &relay,
            runtime,
            salad_launch(&mut launches, &groups, market),
            10,
        )
        .await;
    };
    let (quotes, ()) = tokio::join!(relay.fleet.offers(&owner, &only_4080), cold);
    assert_eq!(quotes.data.len(), 1);
    assert_eq!(quotes.data[0].gpu, "RTX 4080");
    let groups = groups.lock().await;
    assert_eq!(groups.len(), 1);
    let class = groups[0]["container"]["resources"]["gpu_classes"][0]
        .as_str()
        .unwrap();
    let reads = reads.load(Ordering::Relaxed);
    eprintln!("Salad catalog GETs {reads}, selected {class} at $0.27/hour ({runtime:?})");
    (reads, class.to_owned())
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with one slow premium GPU stock check"]
async fn benchmark_cold_stream_with_slow_salad_premium_stock() {
    for runtime in [RuntimeKind::Vllm, RuntimeKind::Sglang] {
        time_salad_stock_search(runtime, SaladMarket::SlowPremium, 0).await;
    }
}

#[tokio::test]
async fn cold_stream_uses_boot_history_across_equally_priced_salad_batches() {
    let (vllm, sglang) = tokio::join!(
        time_salad_stock_search(RuntimeKind::Vllm, SaladMarket::TiedClasses, 0),
        time_salad_stock_search(RuntimeKind::Sglang, SaladMarket::TiedClasses, 0),
    );
    assert_eq!([vllm.0.as_str(), sglang.0.as_str()], ["class-7"; 2]);
}

#[tokio::test]
async fn cold_stream_checks_resource_limited_salad_classes_together() {
    let (vllm, sglang) = tokio::join!(
        time_salad_stock_search(RuntimeKind::Vllm, SaladMarket::ResourceLimits, 0),
        time_salad_stock_search(RuntimeKind::Sglang, SaladMarket::ResourceLimits, 0),
    );
    assert_eq!(vllm, ("class-21".into(), 5));
    assert_eq!(sglang, vllm);
}

async fn seed_failed_gpu(store: &MemoryFleetStore, cloud: CloudKind, host: &str) {
    seed_boot_failure(store, cloud, host, RuntimeKind::Vllm, None).await;
}

async fn seed_boot_failure(
    store: &MemoryFleetStore,
    cloud: CloudKind,
    host: &str,
    runtime: RuntimeKind,
    reason: Option<&str>,
) {
    use std::time::{SystemTime, UNIX_EPOCH};

    let spec: modelrelay_protocol::fleet_api::VirtualModelSpec = serde_json::from_value(json!({
        "model_id": "acme/chat", "type": runtime,
        "source": benchmark_checkpoint().as_deref().unwrap_or("org/model"),
    }))
    .unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let record = json!({
        "id": "previous", "owner": ACCOUNT, "model_id": spec.model_id, "runtime": spec.runtime,
        "fingerprint": modelrelay_fleet::runtime::fingerprint(&spec),
        "image_request": {
            "image": modelrelay_fleet::runtime::plan(&spec).unwrap().image,
            "min_cpu_cores": spec.constraints.min_cpu_cores, "min_ram_gb": spec.constraints.min_ram_gb,
            "disk_gb": spec.constraints.disk_gb
        },
        "name": "previous", "token_hash": "previous", "state": "terminated", "cloud": cloud,
        "offer_key": format!("{cloud}:{host}"), "gpu": "RTX 3090", "gpu_count": 1,
        "vram_gb": 24, "hourly_usd": 0.21, "failed": true, "end_reason": reason,
        "created_at": now - 500, "rented_at": now - 490, "ended_at": now - 300
    });
    store
        .put(RecordKind::Instance, "previous", &record)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "cold-stream placement replay across a change in requested host RAM"]
async fn benchmark_cold_stream_after_host_ram_change() {
    replay_changed_market(MarketChange::HostRam).await;
}

#[tokio::test]
#[ignore = "cold-stream placement replay after the cheaper machine recovers"]
async fn benchmark_cold_stream_after_provider_recovery() {
    replay_changed_market(MarketChange::ProviderRecovery).await;
}

#[derive(Clone, Copy)]
enum MarketChange {
    HostRam,
    ProviderRecovery,
}

async fn replay_changed_market(change: MarketChange) {
    let (vllm, sglang) = tokio::join!(
        time_changed_market(RuntimeKind::Vllm, change),
        time_changed_market(RuntimeKind::Sglang, change)
    );
    for selection in [vllm, sglang] {
        assert_eq!(selection, (CloudKind::Vast, 0.20_f64.to_bits()));
    }
}

async fn seed_market_history(store: &MemoryFleetStore, model: &Value, change: MarketChange) {
    use modelrelay_protocol::fleet_api::VirtualModelSpec;
    use std::time::{SystemTime, UNIX_EPOCH};
    let mut spec: VirtualModelSpec = serde_json::from_value(model.clone()).unwrap();

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // Five recent observations reverse the old speed advantage on both cards.
    for i in 0..25 {
        let old = i < 20;
        let mut at = now - (26 - i) * 900;
        if old {
            match change {
                MarketChange::HostRam => spec.constraints.min_ram_gb = 16,
                MarketChange::ProviderRecovery => at -= 2 * 86_400,
            }
        } else {
            spec.constraints.min_ram_gb = 64;
        }
        for (cloud, gpu, vram, rate, ready) in [
            (
                CloudKind::Vast,
                "RTX 3090",
                24,
                0.20,
                if old { 620 } else { 75 },
            ),
            (
                CloudKind::Runpod,
                "RTX A6000",
                48,
                0.22,
                if old { 65 } else { 280 },
            ),
        ] {
            let id = format!("{cloud}-{i}");
            let record = json!({
                "id":id, "name":id, "token_hash":id, "state":"terminated", "owner":ACCOUNT,
                "model_id":spec.model_id, "runtime":spec.runtime, "fingerprint":modelrelay_fleet::runtime::fingerprint(&spec),
                "image_request":{"image":modelrelay_fleet::runtime::plan(&spec).unwrap().image,
                    "min_cpu_cores":4, "min_ram_gb":spec.constraints.min_ram_gb, "disk_gb":80},
                "cloud":cloud, "offer_key":format!("{cloud}:host"), "gpu":gpu, "gpu_count":1,
                "vram_gb":vram, "offer_tier":"secure", "hourly_usd":rate,
                "created_at":at, "rent_requested_at":at, "rented_at":at+1, "contact_at":at+10,
                "ready_at":at+ready, "ended_at":at+ready+100
            });
            store.put(RecordKind::Instance, &id, &record).await.unwrap();
        }
    }
}

async fn time_changed_market(runtime: RuntimeKind, change: MarketChange) -> (CloudKind, u64) {
    let store = Arc::new(MemoryFleetStore::new());
    let source = benchmark_checkpoint().unwrap_or_else(|| "org/model".into());
    let model = json!({"model_id":"acme/chat", "type":runtime, "source":source, "constraints":{"min_ram_gb":64}});
    seed_market_history(&store, &model, change).await;
    let relay = Relay::start_with_store(
        false,
        FleetConfig::default().tick,
        |clouds| Arc::new(clouds.clone()),
        store,
    )
    .await;
    let runpod = relay.runpod().await;
    runpod.set_offers(vec![runpod.offer("host", "RTX A6000", 48, 0.22)]);
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/credentials/vast",
            Some(json!({"api_key":"vast-test-0123456789"})),
        )
        .await;
    assert_eq!(status, 200);
    let vast = relay.clouds.cloud(CloudKind::Vast);
    vast.set_offers(vec![vast.offer("host", "RTX 3090", 24, 0.20)]);
    let (status, body) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::POST,
            "/admin/virtual-models",
            Some(model),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    sleep(Duration::from_millis(650)).await;
    let boot = async {
        // Replay current startup seconds as milliseconds on loopback.
        let (launch, millis) = tokio::select! {
            l = first_launch(&vast) => (l, 75),
            l = first_launch(&runpod) => (l, 280),
        };
        sleep(Duration::from_millis(millis)).await;
        launch
    };
    time_registered_cold_stream(&relay, runtime, boot, 10).await;
    let launches: Vec<_> = vast
        .launches()
        .into_iter()
        .chain(runpod.launches())
        .collect();
    assert_eq!(launches.len(), 1);
    let (offer, launch) = &launches[0];
    assert_eq!(launch.need.min_ram_gb, 64);
    eprintln!(
        "Selected {} {} at ${:.2}/hour ({runtime:?})",
        offer.cloud, offer.gpu, offer.hourly_usd
    );
    (offer.cloud, offer.hourly_usd.to_bits())
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with a full page of ineligible Vast listings"]
async fn benchmark_cold_stream_after_vast_page_exclusions() {
    for runtime in [RuntimeKind::Vllm, RuntimeKind::Sglang] {
        let (ask, _) = time_vast_listings(runtime, VastListings::CrowdedPage).await;
        assert_eq!(ask, 201);
    }
}

#[tokio::test]
#[ignore = "local cold-stream replay with multiple Vast listings belonging to one host user"]
async fn benchmark_cold_stream_with_vast_seller_id() {
    let ((vllm, _), (sglang, _)) = tokio::join!(
        time_vast_listings(RuntimeKind::Vllm, VastListings::SameSeller),
        time_vast_listings(RuntimeKind::Sglang, VastListings::SameSeller)
    );
    assert_eq!((vllm, sglang), (201, 201));
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with overlapping two-page Vast searches"]
async fn benchmark_cold_stream_during_vast_search_previews() {
    let results = tokio::join!(
        time_vast_listings(RuntimeKind::Vllm, VastListings::ConcurrentPreviews),
        time_vast_listings(RuntimeKind::Sglang, VastListings::ConcurrentPreviews)
    );
    assert_eq!(results, ((201, 2), (201, 2)));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VastListings {
    CrowdedPage,
    SameSeller,
    ConcurrentPreviews,
    UntriedHosts,
    RegionalPage,
    ShortCooldownPage,
    AdaWorkstation,
}

#[tokio::test]
async fn cold_stream_can_rent_a_16gb_rtx_2000_ada_from_the_first_page() {
    let runs = tokio::join!(
        time_vast_listings(RuntimeKind::Vllm, VastListings::AdaWorkstation),
        time_vast_listings(RuntimeKind::Sglang, VastListings::AdaWorkstation)
    );
    assert_eq!(runs, ((201, 1), (201, 1)));
}

#[tokio::test]
#[ignore = "local cold-stream timing fixture with a bandwidth-limited transfer on untried hosts"]
async fn benchmark_cold_stream_on_untried_vast_hosts() {
    let runs = tokio::join!(
        time_vast_listings(RuntimeKind::Vllm, VastListings::UntriedHosts),
        time_vast_listings(RuntimeKind::Sglang, VastListings::UntriedHosts)
    );
    assert_eq!(runs, ((204, 1), (204, 1)));
}

#[tokio::test]
#[ignore = "cold stream with an equally priced fast host hidden beyond a regional inventory page"]
async fn benchmark_cold_stream_with_regional_vast_inventory() {
    let runs = tokio::join!(
        time_vast_listings(RuntimeKind::Vllm, VastListings::RegionalPage),
        time_vast_listings(RuntimeKind::Sglang, VastListings::RegionalPage)
    );
    assert_eq!(runs, ((204, 1), (204, 1)));
}

#[tokio::test]
#[ignore = "cold stream after host cooldowns leave a single choice on a short Vast page"]
async fn benchmark_cold_stream_after_vast_short_page_cooldowns() {
    let runs = tokio::join!(
        time_vast_listings(RuntimeKind::Vllm, VastListings::ShortCooldownPage),
        time_vast_listings(RuntimeKind::Sglang, VastListings::ShortCooldownPage)
    );
    assert_eq!(runs, ((204, 2), (204, 2)));
}

fn host_mbps(id: u64) -> u64 {
    match id {
        203 => 160,
        204 => 960,
        202 => 2000,
        _ => panic!("unexpected host {id}"),
    }
}

fn vast_boot_ms(market: VastListings, id: u64) -> u64 {
    let transfer_ms = |mb: u64| mb * 8 * 1000 / host_mbps(id);
    match market {
        VastListings::ShortCooldownPage => transfer_ms(64),
        VastListings::UntriedHosts | VastListings::RegionalPage => transfer_ms(12),
        VastListings::SameSeller if id == 201 => 95,
        VastListings::SameSeller => 265,
        _ => 0,
    }
}

fn vast_page(market: VastListings, q: &Value) -> Value {
    if market == VastListings::AdaWorkstation {
        let excluded = q["gpu_name"]["notin"].as_array();
        let rows: Vec<_> = [
            (200, "RTX 2080 Ti", 22528, 0.18),
            (201, "RTX 2000 Ada", 16384, 0.21),
            (202, "RTX A6000", 49152, 0.34),
        ]
        .into_iter()
        .filter(|(_, name, _, _)| !excluded.is_some_and(|names| names.contains(&json!(name))))
        .take(2)
        .map(|(id, name, ram, price)| {
            json!({
                "id":id, "machine_id":id, "gpu_name":name, "gpu_ram":ram, "dph_total":price
            })
        })
        .collect();
        return json!({"offers":rows});
    }
    if market == VastListings::ShortCooldownPage {
        // The endpoint honors the ask contract filter before sampling its page.
        let skip = q["ask_contract_id"]["notin"].as_array();
        let rows: Vec<_> = (195..200)
            .chain([203, 204])
            .filter(|id| !skip.is_some_and(|ids| ids.contains(&json!(id))))
            .take(6)
            .map(|id| {
                json!({
                    "id": id, "ask_contract_id": id, "machine_id": if id < 200 { 700 } else { id },
                    "gpu_name": if id == 203 { "RTX A6000" } else { "RTX 3090" },
                    "gpu_ram": if id == 203 { 49152 } else { 24576 },
                    "dph_total": if id < 200 { 0.18 } else { 0.21 },
                    "inet_down_cost": if id == 203 { 0.005 } else { 0.0 },
                    "inet_down": if id < 200 { 500 } else { host_mbps(id) }
                })
            })
            .collect();
        return json!({"offers":rows,"truncated":false});
    }
    if matches!(
        market,
        VastListings::UntriedHosts | VastListings::RegionalPage
    ) {
        let hosts = [203, 204, 202].map(|id| {
            json!({
                "id":id, "machine_id":id, "inet_down":host_mbps(id),
                "geolocation":"US",
                "gpu_name":if id == 202 { "RTX A6000" } else { "RTX 3090" },
                "gpu_ram":if id == 202 { 49152 } else { 24576 },
                "dph_total":if id == 202 { 0.34 } else { 0.21 }
            })
        });
        if market == VastListings::RegionalPage {
            // The public endpoint returned 64 listings even when asked for 200.
            let blocked = (1..=63).map(|id| {
                json!({
                    "id":id,"machine_id":id,"gpu_name":"RTX 3090","gpu_ram":24576,
                    "dph_total":0.18,"geolocation":"CN"
                })
            });
            let excluded = q["geolocation"]["notin"].as_array();
            let rows: Vec<_> = blocked
                .chain(hosts)
                .filter(|row| {
                    !excluded.is_some_and(|regions| regions.contains(&row["geolocation"]))
                })
                .take(64)
                .collect();
            return json!({"offers":rows,"truncated":false});
        }
        return json!({"offers":hosts});
    }
    if market == VastListings::SameSeller {
        // The first machine is cooling down. The second listing names only its seller.
        return json!({"offers":[
            {"id":200, "machine_id":700, "host_id":700, "gpu_name":"RTX 3090", "gpu_ram":24576, "dph_total":0.18},
            {"id":201, "host_id":700, "gpu_name":"RTX 3090", "gpu_ram":24576, "dph_total":0.21},
            {"id":202, "machine_id":800, "host_id":800, "gpu_name":"RTX A6000", "gpu_ram":49152, "dph_total":0.34}
        ]});
    }
    let excluded = q["id"]["notin"].as_array();
    let rows = (1..=202)
        .filter(|id| !excluded.is_some_and(|ids| ids.contains(&json!(id))))
        .take(q["limit"].as_u64().unwrap().try_into().unwrap())
        .map(|id| json!({
            "id": id, "machine_id": if id == 200 { 700 } else { id },
            "gpu_name": if id == 202 { "RTX A6000" } else { "RTX 3090" },
            "gpu_ram": if id == 202 { 49152 } else { 24576 },
            "geolocation": if id < 200 || (id == 200 && market == VastListings::ConcurrentPreviews) { "CN" } else { "US" },
            "dph_total": if id == 202 { 0.34 } else { 0.21 }
        })).collect::<Vec<_>>();
    json!({"offers":rows})
}

fn vast_search(
    market: VastListings,
    count: Arc<std::sync::atomic::AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
) -> axum::routing::MethodRouter {
    let busy = Arc::new(tokio::sync::Semaphore::new(1));
    post(move |Json(q): Json<Value>| {
        let busy = Arc::clone(&busy);
        let started = Arc::clone(&started);
        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        async move {
            if market == VastListings::ConcurrentPreviews {
                let _slot = busy.acquire().await.unwrap();
                started.notify_one();
                sleep(Duration::from_millis(75)).await;
            }
            if market == VastListings::ShortCooldownPage {
                sleep(Duration::from_millis(750)).await;
            }
            if market == VastListings::AdaWorkstation {
                sleep(Duration::from_millis(75)).await;
            }
            Json(vast_page(market, &q))
        }
    })
}

async fn time_vast_listings(runtime: RuntimeKind, market: VastListings) -> (u64, usize) {
    use axum::{extract::Path, routing::put};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let store = Arc::new(MemoryFleetStore::new());
    seed_failed_gpu(&store, CloudKind::Vast, "700").await;
    let (created, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let instances = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listed = Arc::clone(&instances);
    let rented = Arc::clone(&instances);
    let reads = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let api = Router::new()
        .route("/api/v0/bundles/", vast_search(market, Arc::clone(&reads), Arc::clone(&started)))
        .route("/api/v1/instances/", get(move || {
            let rows = Arc::clone(&listed);
            async move { Json(json!({"instances":*rows.lock().await})) }
        }))
        .route("/api/v0/asks/{id}/", put(move |Path(id): Path<u64>, Json(body): Json<Value>| {
            let rows = Arc::clone(&rented);
            let created = created.clone();
            async move {
                let rate = match id { 200 => 0.18, 201 | 203 | 204 => 0.21, 202 => 0.34, _ => panic!("unexpected ask {id}") };
                rows.lock().await.push(json!({"id":1000+id, "label":body["label"], "actual_status":"running", "dph_total":rate}));
                created.send((id, launch_fields(body["onstart"].as_str().unwrap()))).unwrap();
                Json(json!({"success":true,"new_contract":1000+id}))
            }
        }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let relay = Relay::start_with_store(
        false,
        FleetConfig::default().tick,
        |_| {
            Arc::new(HttpConnector::with_endpoints(CloudEndpoints {
                vast: base,
                ..CloudEndpoints::default()
            }))
        },
        store,
    )
    .await;
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/credentials/vast",
            Some(json!({"api_key":"vast-test-0123456789"})),
        )
        .await;
    assert_eq!(status, 200);
    let owner = ACCOUNT.to_owned();
    let mut constraints = ResourceConstraints::default();
    if market == VastListings::AdaWorkstation {
        constraints.min_vram_gb = 16;
    }
    register_stream_model(&relay, benchmark_model(runtime, &constraints)).await;
    let previews = if market == VastListings::ConcurrentPreviews {
        4
    } else {
        0
    };
    let lookups = futures_util::future::join_all(
        (0..previews).map(|_| relay.fleet.offers(&owner, &constraints)),
    );
    let launch = async {
        let (id, launch) = launches.recv().await.unwrap();
        let delay_ms = vast_boot_ms(market, id);
        if delay_ms > 0 {
            sleep(Duration::from_millis(delay_ms)).await;
        }
        launch
    };
    let cold = async {
        if previews > 0 {
            started.notified().await;
        }
        time_registered_cold_stream(&relay, runtime, launch, 10).await;
    };
    let (quotes, ()) = tokio::join!(lookups, cold);
    for quote in quotes {
        assert_eq!(quote.data.len(), 2);
        assert_eq!(quote.data[0].hourly_usd.to_bits(), 0.21_f64.to_bits());
    }
    let rows = instances.lock().await;
    assert_eq!(rows.len(), 1);
    let ask = rows[0]["id"].as_u64().unwrap() - 1000;
    let reads = reads.load(Ordering::Relaxed);
    eprintln!(
        "Vast ask {ask} at ${}/hour, {reads} inventory reads ({runtime:?})",
        rows[0]["dph_total"]
    );
    (ask, reads)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SaladMarket {
    Sparse,
    SlowGroup,
    FailedClass,
    SlowPremium,
    TiedClasses,
    ResourceLimits,
}

fn salad_class(id: usize, name: &str, price: f64) -> Value {
    json!({"id":format!("class-{id}"), "name":name, "prices":[{"priority":"high","price":price}]})
}

fn salad_market_classes(market: SaladMarket) -> Vec<Value> {
    if market == SaladMarket::TiedClasses {
        return [
            ("RTX 4060 Ti (16 GB)", 0.14),
            ("RTX 5060 Ti (16 GB)", 0.155),
            ("RTX 3090 (24 GB)", 0.20),
            ("RTX 3090 Ti (24 GB)", 0.22),
            ("RTX 4070 Ti Super (16 GB)", 0.24),
            ("RTX 4080 (16 GB)", 0.27),
            ("RTX 5070 Ti (16 GB)", 0.27),
            ("RTX 5080 (16 GB)", 0.32),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (name, price))| salad_class(i + 1, name, price))
        .collect();
    }
    (1_u16..=24)
        .map(|i| {
            let cents = if market == SaladMarket::FailedClass {
                i.max(21)
            } else {
                i
            };
            let mut class =
                salad_class(usize::from(i), "RTX 3090 (24 GB)", f64::from(cents) / 100.0);
            if market == SaladMarket::ResourceLimits && i <= 20 {
                match i % 3 {
                    0 => class["max_vcpu"] = json!(2),
                    1 => class["max_ram"] = json!(8192),
                    _ => class["max_storage"] = json!(40_u64 << 30),
                }
            }
            class
        })
        .collect()
}

fn salad_stock_market(
    groups: Arc<Mutex<Vec<Value>>>,
    created: tokio::sync::mpsc::UnboundedSender<(String, String)>,
    market: SaladMarket,
    delay: Duration,
    checks: Arc<std::sync::atomic::AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    catalog: axum::routing::MethodRouter,
) -> Router {
    use base64::Engine as _;

    let listed = Arc::clone(&groups);
    Router::new()
        .route("/organizations/org/gpu-classes", catalog)
        .route(
            "/organizations/org/availability/sce-gpu-availability",
            post(move |Json(q): Json<Value>| {
                if checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                    started.notify_one();
                }
                async move {
                    if !delay.is_zero() {
                        sleep(delay).await;
                    }
                    let classes = q["gpu_classes"].as_array().unwrap();
                    if market == SaladMarket::SlowGroup && classes.len() == 18 {
                        sleep(Duration::from_secs(5)).await;
                    }
                    if market == SaladMarket::SlowPremium
                        && classes.as_slice() == [json!("class-24")]
                    {
                        sleep(Duration::from_secs(5)).await;
                    }
                    let free = classes.contains(&json!("class-21"))
                        || (market == SaladMarket::SlowGroup
                            && classes.contains(&json!("class-7")))
                        || (market == SaladMarket::TiedClasses
                            && (classes.contains(&json!("class-6"))
                                || classes.contains(&json!("class-7"))))
                        || (market == SaladMarket::FailedClass
                            && (classes.contains(&json!("class-1"))
                                || classes.contains(&json!("class-24"))));
                    Json(json!({"available_gpu_high":u32::from(free)}))
                }
            }),
        )
        .route(
            "/organizations/org/projects/test/containers",
            get(move || {
                let rows = Arc::clone(&listed);
                async move { Json(json!({"items":*rows.lock().await})) }
            })
            .post(move |Json(body): Json<Value>| {
                let rows = Arc::clone(&groups);
                let created = created.clone();
                async move {
                    let classes = body["container"]["resources"]["gpu_classes"]
                        .as_array()
                        .unwrap();
                    assert_eq!(classes.len(), 1);
                    assert_eq!(body["replicas"], 1);
                    let script = base64::engine::general_purpose::STANDARD
                        .decode(
                            body["container"]["environment_variables"]["MR_BOOT"]
                                .as_str()
                                .unwrap(),
                        )
                        .unwrap();
                    let group = json!({"name":body["name"], "current_state":{"status":"running"},
                        "container":{"resources":{"gpu_classes":classes}}});
                    rows.lock().await.push(group.clone());
                    created
                        .send(launch_fields(std::str::from_utf8(&script).unwrap()))
                        .unwrap();
                    Json(group)
                }
            }),
        )
}

async fn seed_salad_timings(store: &MemoryFleetStore, runtime: RuntimeKind) -> Value {
    use modelrelay_protocol::fleet_api::VirtualModelSpec;
    use std::time::{SystemTime, UNIX_EPOCH};
    let model = benchmark_model(
        runtime,
        &ResourceConstraints {
            min_vram_gb: 16,
            ..Default::default()
        },
    );
    let spec: VirtualModelSpec = serde_json::from_value(model.clone()).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for i in 1..=5 {
        let at = now - i * 1000;
        for (class, gpu, seconds) in [("class-6", "RTX 4080", 480), ("class-7", "RTX 5070 Ti", 60)]
        {
            let id = format!("{class}-{i}");
            let record = json!({
                "id":id, "name":id, "token_hash":id, "state":"terminated", "owner":ACCOUNT,
                "model_id":spec.model_id, "runtime":runtime, "fingerprint":modelrelay_fleet::runtime::fingerprint(&spec),
                "image_request":{"image":modelrelay_fleet::runtime::plan(&spec).unwrap().image,
                    "min_cpu_cores":4,"min_ram_gb":16,"disk_gb":80},
                "cloud":"salad", "offer_key":format!("salad:{class}"), "offer_tier":"community",
                "gpu":gpu, "vram_gb":16, "gpu_count":1, "hourly_usd":0.27, "created_at":at,
                "rent_requested_at":at, "rented_at":at+1, "contact_at":at+5, "ready_at":at+seconds,
                "ended_at":at+seconds+60
            });
            store.put(RecordKind::Instance, &id, &record).await.unwrap();
        }
    }
    model
}

async fn relay_with_salad(api: Router, store: Arc<MemoryFleetStore>) -> Relay {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let relay = Relay::start_with_store(
        false,
        FleetConfig::default().tick,
        |_| {
            Arc::new(HttpConnector::with_endpoints(CloudEndpoints {
                salad: base,
                ..CloudEndpoints::default()
            }))
        },
        store,
    )
    .await;
    let (status, body) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/credentials/salad",
            Some(json!({"api_key":"salad-test-0123456789","organization":"org","project":"test"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    relay
}

async fn time_salad_stock_search(
    runtime: RuntimeKind,
    market: SaladMarket,
    previews: usize,
) -> (String, usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let store = Arc::new(MemoryFleetStore::new());
    if market == SaladMarket::FailedClass {
        seed_failed_gpu(&store, CloudKind::Salad, "class-1").await;
    }
    let model = if market == SaladMarket::TiedClasses {
        Some(seed_salad_timings(&store, runtime).await)
    } else {
        None
    };
    let (created, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let groups = Arc::new(Mutex::new(Vec::<Value>::new()));
    let checks = Arc::new(AtomicUsize::new(0));
    let first_check = Arc::new(tokio::sync::Notify::new());
    let delay = if previews > 0
        || matches!(
            market,
            SaladMarket::Sparse | SaladMarket::ResourceLimits | SaladMarket::SlowGroup
        ) {
        Duration::from_millis(75)
    } else {
        Duration::ZERO
    };
    let api = salad_stock_market(
        Arc::clone(&groups),
        created,
        market,
        delay,
        Arc::clone(&checks),
        Arc::clone(&first_check),
        get(move || async move { Json(json!({"items":salad_market_classes(market)})) }),
    );
    let relay = relay_with_salad(api, store).await;
    if let Some(model) = model {
        register_stream_model(&relay, model).await;
    } else {
        register_benchmark_model(&relay, runtime).await;
    }
    let owner = ACCOUNT.to_string();
    let constraints = ResourceConstraints::default();
    let lookups = futures_util::future::join_all(
        (0..previews).map(|_| relay.fleet.offers(&owner, &constraints)),
    );
    let stream = async {
        if previews > 0 {
            first_check.notified().await;
        }
        time_registered_cold_stream(
            &relay,
            runtime,
            salad_launch(&mut launches, &groups, market),
            10,
        )
        .await;
    };
    let (quotes, ()) = tokio::join!(lookups, stream);
    for quote in quotes {
        assert_eq!(quote.data.len(), 1);
        assert_eq!(quote.data[0].hourly_usd.to_bits(), 0.21_f64.to_bits());
    }
    let checks = checks.load(Ordering::Relaxed);
    eprintln!("Salad stock checks: {checks} ({runtime:?})");
    let groups = groups.lock().await;
    assert_eq!(groups.len(), 1);
    let class = groups[0]["container"]["resources"]["gpu_classes"][0]
        .as_str()
        .unwrap();
    if market == SaladMarket::TiedClasses {
        eprintln!("Selected Salad {class} at $0.27/hour ({runtime:?})");
    } else if market == SaladMarket::SlowGroup {
        assert_eq!(class, "class-7");
    } else {
        assert_eq!(class, "class-21");
    }
    (class.to_owned(), checks)
}

async fn salad_launch(
    launches: &mut tokio::sync::mpsc::UnboundedReceiver<(String, String)>,
    groups: &Mutex<Vec<Value>>,
    market: SaladMarket,
) -> (String, String) {
    let launch = launches.recv().await.unwrap();
    if market == SaladMarket::TiedClasses {
        let millis =
            match groups.lock().await[0]["container"]["resources"]["gpu_classes"][0].as_str() {
                Some("class-6") => 480,
                Some("class-7") => 60,
                class => panic!("unexpected Salad class {class:?}"),
            };
        sleep(Duration::from_millis(millis)).await;
    }
    launch
}

async fn time_cold_stream(relay: &Relay, cloud: &MockCloud, prior_attempts: usize) {
    time_cold_stream_with_launch(relay, RuntimeKind::Vllm, async {
        assert_eq!(cloud.launches().len(), prior_attempts);
        launch_at(cloud, prior_attempts).await
    })
    .await;
    assert_eq!(cloud.launches().len(), prior_attempts + 1);
}

fn benchmark_checkpoint() -> Option<String> {
    std::env::var("MODELRELAY_BENCH_CHECKPOINT_URL")
        .or_else(|_| std::env::var("MODELRELAY_BENCH_HUB_REPO"))
        .ok()
}

async fn time_cold_stream_with_launch(
    relay: &Relay,
    runtime: RuntimeKind,
    launch: impl Future<Output = (String, String)>,
) {
    register_benchmark_model(relay, runtime).await;
    time_registered_cold_stream(relay, runtime, launch, 10).await;
}

async fn register_benchmark_model(relay: &Relay, runtime: RuntimeKind) {
    register_stream_model(
        relay,
        benchmark_model(runtime, &ResourceConstraints::default()),
    )
    .await;
}

fn benchmark_model(runtime: RuntimeKind, constraints: &ResourceConstraints) -> Value {
    json!({"model_id":"acme/chat","type":runtime,
        "source":benchmark_checkpoint().as_deref().unwrap_or("org/model"), "constraints":constraints})
}

async fn register_stream_model(relay: &Relay, model: Value) {
    let (status, body) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::POST,
            "/admin/virtual-models",
            Some(model),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["account_id"], ACCOUNT, "{body}");
    // Let the configuration wakes settle before admitting a cold request.
    sleep(Duration::from_millis(650)).await;
}

async fn time_registered_cold_stream(
    relay: &Relay,
    runtime: RuntimeKind,
    launch: impl Future<Output = (String, String)>,
    deadline_secs: u64,
) {
    let checkpoint = benchmark_checkpoint();
    let boot = async {
        let (instance, token) = launch.await;
        if let Some(url) = &checkpoint {
            let (status, script) = relay
                .call(
                    reqwest::Method::GET,
                    &format!("/v1/fleet/bootstrap?instance={instance}"),
                    Some(&token),
                    None,
                )
                .await;
            assert_eq!(status, 200);
            prepare_stream_checkpoint(script.as_str().unwrap(), url, runtime).await;
        }
        sleep(Duration::from_millis(100)).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let backend = Router::new()
            .route(
                "/v1/models",
                get(async || Json(json!({"data": [{"id":"acme/chat"}]}))),
            )
            .route(
                "/v1/chat/completions",
                post(async || {
                    (
                        [("content-type", "text/event-stream")],
                        concat!(
                            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                            "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
                            "data: [DONE]\n\n"
                        ),
                    )
                }),
            );
        tokio::spawn(async move { axum::serve(listener, backend).await.unwrap() });
        tokio::spawn(worker(relay, addr, &token, &["acme/chat", "*"]).run()).abort_handle()
    };
    let request = async {
        let started = std::time::Instant::now();
        let mut response = relay
            .http
            .post(relay.url("/v1/chat/completions"))
            .bearer_auth(&relay.key)
            .json(&json!({
                "model": "acme/chat", "stream": true,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let mut bytes = Vec::new();
        let marker = b"\"content\":\"hello\"";
        while let Some(chunk) = response.chunk().await.unwrap() {
            bytes.extend_from_slice(&chunk);
            if bytes.windows(marker.len()).any(|part| part == marker) {
                return started.elapsed();
            }
        }
        panic!("the stream ended before generated output");
    };
    let deadline = if checkpoint.is_some() {
        120
    } else {
        deadline_secs
    };
    let (worker, ttft) = timeout(Duration::from_secs(deadline), async {
        tokio::join!(boot, request)
    })
    .await
    .unwrap();
    worker.abort();
    eprintln!("Client cold TTFT {ttft:?} ({runtime:?})");
}

/// Run only checkpoint preparation on the test machine. The mock cloud and
/// simulated GPU load still keep this client timing independent of a rental.
async fn prepare_stream_checkpoint(script: &str, source: &str, runtime: RuntimeKind) {
    use modelrelay_fleet::source::{ModelSource, parse_source};

    let plan = modelrelay_fleet::runtime::plan(
        &serde_json::from_value(json!({
            "model_id": "acme/chat", "type": runtime, "source": source,
        }))
        .unwrap(),
    )
    .unwrap();
    let (repo, revision) = match parse_source(source).unwrap() {
        ModelSource::HuggingFace {
            repo,
            revision,
            file: None,
            ..
        } => (repo, revision.unwrap_or_else(|| "main".into())),
        _ => (String::new(), String::new()),
    };
    let baseline = std::env::var_os("MODELRELAY_BENCH_BASELINE")
        .map(|p| std::fs::read_to_string(p).expect("read the baseline bootstrap"));
    // A baseline that predates blob reuse had no preparation step for this
    // vLLM repo. Run its own loader against its empty working cache.
    let prepare = if !repo.is_empty()
        && baseline
            .as_ref()
            .is_some_and(|s| !s.contains("mr_reuse_hub_blobs()"))
    {
        ""
    } else {
        &plan.prepare
    };
    let script = baseline.as_deref().unwrap_or(script);
    let start = script
        .find("# Downloads URL to DEST")
        .expect("download helpers");
    let end = script[start..]
        .find("# Work on whichever disk")
        .expect("end of download helpers")
        + start;
    let bash = format!(
        r#"set -u
MR_DATA=$(mktemp -d) || exit 1
trap 'rm -rf "$MR_DATA"' EXIT
MR_IMAGE_HUB_CACHE="${{HF_HOME:-${{XDG_CACHE_HOME:-$HOME/.cache}}/huggingface}}/hub"
export HF_HOME="$MR_DATA/hf"
mr_phase() {{ :; }}
mr_log() {{ :; }}
mr_fail() {{ echo "$*" >&2; exit 1; }}
{}
{prepare}
if [ -n "$1" ]; then
  python3 -c 'import sys; from huggingface_hub import snapshot_download; snapshot_download(sys.argv[1], revision=sys.argv[2])' "$1" "$2"
fi
"#,
        &script[start..end]
    );
    tokio::task::spawn_blocking(move || {
        let output = std::process::Command::new("bash")
            .args(["-c", &bash, "bootstrap", &repo, &revision])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "checkpoint preparation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    })
    .await
    .unwrap();
}

/// A model server that answers chat completions with `content`, to tell
/// which server a request reached.
async fn spawn_backend_saying(content: &'static str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| async move {
            Json(json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "model": body["model"],
                "choices": [{"index": 0, "message": {"role": "assistant", "content": content}}],
            }))
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve backend");
    });
    addr
}

/// A model server that also has a model list of its own, as vLLM and the
/// others do, with `entry` in it.
async fn spawn_listing_backend(entry: Value) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = Router::new()
        .route(
            "/v1/models",
            get(move || {
                let entry = entry.clone();
                async move { Json(json!({"object": "list", "data": [entry]})) }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                Json(json!({
                    "id": "chatcmpl-1",
                    "object": "chat.completion",
                    "model": body["model"],
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}}],
                }))
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve backend");
    });
    addr
}

/// The entry for `model` in the relay's model list, as `key` is shown it:
/// what the list says the model is, and apart from that what it says the
/// relay is doing for it (`virtual_model`).
async fn listed(relay: &Relay, key: &str, model: &str) -> (Value, Value) {
    let (status, models) = relay
        .call(reqwest::Method::GET, "/v1/models", Some(key), None)
        .await;
    assert_eq!(status, 200, "{models}");
    let mut entry = models["data"]
        .as_array()
        .expect("data")
        .iter()
        .find(|entry| entry["id"] == model)
        .cloned()
        .unwrap_or_else(|| panic!("{model} is not in the list: {models}"));
    let doing = entry
        .as_object_mut()
        .and_then(|fields| fields.remove("virtual_model"))
        .unwrap_or(Value::Null);
    (entry, doing)
}

/// What the list says a model is.
async fn listed_as(relay: &Relay, key: &str, model: &str) -> Value {
    listed(relay, key, model).await.0
}

/// What the list says the relay is doing for a model.
async fn state_of(relay: &Relay, key: &str, model: &str) -> Value {
    listed(relay, key, model).await.1
}

/// A machine of someone's own, as it joins the relay with an API key of its
/// account.
fn own_worker(relay: &Relay, backend: SocketAddr, key: &str, models: &[&str]) -> WorkerDaemon {
    WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{}", relay.addr),
        provider: "local".to_string(),
        api_key: key.to_string(),
        worker_name: "own".to_string(),
        models: models.iter().map(ToString::to_string).collect(),
        max_concurrent: 4,
        backend_base_url: format!("http://{backend}"),
        endpoint_prefixes: vec![],
    })
}

/// A rented machine's worker, as it joins the relay with its instance's
/// join token.
fn worker(relay: &Relay, backend: SocketAddr, token: &str, models: &[&str]) -> WorkerDaemon {
    WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{}", relay.addr),
        provider: "some-other-provider".to_string(),
        api_key: token.to_string(),
        worker_name: "rented".to_string(),
        models: models.iter().map(ToString::to_string).collect(),
        max_concurrent: 4,
        backend_base_url: format!("http://{backend}"),
        endpoint_prefixes: vec![],
    })
}

async fn eventually<T, F, Fut>(what: &str, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    timeout(Duration::from_secs(30), async {
        loop {
            if let Some(found) = check().await {
                return found;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"))
}

#[tokio::test]
async fn early_scale_up_wakes_the_fleet_while_the_worker_still_has_room() {
    use futures_util::FutureExt;
    use modelrelay_protocol::workload_api::{DemandEventKind, WorkloadStreamEvent};
    use modelrelay_server::{SubmissionOutcome, testing::OneAccount};

    // Drive the fleet by hand so a periodic tick cannot hide a missed wake.
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let clouds = MockConnector::new();
    let cloud = clouds.cloud(CloudKind::Runpod);
    cloud.set_offers(vec![
        cloud.offer("a", "RTX 4090", 24, 0.5),
        cloud.offer("b", "RTX 4090", 24, 0.5),
    ]);
    let fleet = Fleet::open(
        FleetConfig {
            public_url: Some("https://relay.example.com".to_string()),
            ..FleetConfig::default()
        },
        Arc::new(MemoryFleetStore::new()),
        Arc::new(clouds),
        SecretBox::new(Some("test passphrase")),
        Arc::new(CoreRelay::new(Arc::clone(&core))),
    )
    .await
    .unwrap();
    let owner = ACCOUNT.to_owned();
    fleet
        .put_credential(
            &owner,
            CloudKind::Runpod.into(),
            serde_json::from_value(json!({"api_key": "rpa_0123456789abcdef"})).unwrap(),
        )
        .await
        .unwrap();
    let spec = serde_json::from_value(json!({
        "model_id": "chat", "runtime": "vllm", "source": "org/model",
        "additional_models": ["alias"],
        "scaling": {"min_instances": 1, "max_instances": 3,
            "max_concurrency": 4, "scale_up_at_concurrency": 3}
    }))
    .unwrap();
    fleet.put_model(&owner, spec, true).await.unwrap();
    fleet.tick().await;
    let (id, token) = first_launch(&cloud).await;
    let bootstrap = fleet.bootstrap(&token).await.unwrap();
    assert!(bootstrap.contains("MR_CONCURRENCY=4"));
    core.lock().await.register_managed_worker_models(
        "local",
        serde_json::from_value(json!({
            "worker_name": "first", "models": ["chat"], "max_concurrent": 4
        }))
        .unwrap(),
        owner,
        &id,
        vec!["chat".into(), "alias".into()],
    );
    fleet.tick().await;
    let wake = fleet.waker();
    let _ = wake.notified().now_or_never();
    {
        let mut core = core.lock().await;
        core.set_demand_notifier(wake.clone());
        let mut events = core.workload_hub().subscribe();
        for model in ["chat", "alias", "alias"] {
            assert!(wake.notified().now_or_never().is_none());
            assert!(matches!(
                core.submit_request("local", model),
                SubmissionOutcome::Dispatched(_)
            ));
        }
        assert!(wake.notified().now_or_never().is_some());
        assert!(core.on_demand_queue_depths().is_empty());
        let WorkloadStreamEvent::Demand(event) = events.try_recv().unwrap() else {
            panic!("expected a demand event");
        };
        assert_eq!(event.kind, DemandEventKind::ScaleUpThreshold);
        assert_eq!(event.model_id, "chat");
        assert_eq!(
            (event.busy_slots_for_model, event.total_slots_for_model),
            (3, 4)
        );
        assert!(events.try_recv().is_err());
    }
    fleet.tick().await;
    assert_eq!(cloud.launches().len(), 2);

    // The fourth request still fits while the new instance boots.
    {
        let mut core = core.lock().await;
        assert!(matches!(
            core.submit_request("local", "chat"),
            SubmissionOutcome::Dispatched(_)
        ));
        assert!(matches!(
            core.submit_request("local", "chat"),
            SubmissionOutcome::Queued(_)
        ));
    }
    fleet.tick().await;
    assert_eq!(cloud.launches().len(), 2);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_request_for_a_cold_virtual_model_boots_an_instance_and_is_answered() {
    let relay = Relay::start().await;
    let runpod = relay.runpod().await;
    relay.register("acme/chat").await;

    // Listed before anything serves it, and nothing is rented yet.
    let (_, models) = relay
        .call(reqwest::Method::GET, "/v1/models", Some(&relay.key), None)
        .await;
    assert_eq!(models["data"][0]["id"], "acme/chat");
    sleep(Duration::from_millis(200)).await;
    assert_eq!(runpod.launches().len(), 0);

    // A probe for metadata does not start a machine.
    let (status, probe) = relay
        .call(
            reqwest::Method::GET,
            "/props?model=acme/chat",
            Some(&relay.key),
            None,
        )
        .await;
    assert_eq!(status, 503, "{probe}");
    sleep(Duration::from_millis(200)).await;
    assert_eq!(runpod.launches().len(), 0);

    // The request waits while the machine boots.
    let client = relay.http.clone();
    let url = relay.url("/v1/chat/completions");
    let key = relay.key.clone();
    let answer = tokio::spawn(async move {
        let response = client
            .post(url)
            .bearer_auth(key)
            .json(&json!({"model": "acme/chat", "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .expect("response");
        (
            response.status().as_u16(),
            response.json::<Value>().await.expect("json"),
        )
    });

    let (instance_id, token) = first_launch(&runpod).await;
    let (status, view) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::GET,
            "/admin/virtual-models/acme/chat",
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(view["status"]["state"], "starting", "{view}");
    assert_eq!(view["status"]["queued_requests"], 1, "{view}");

    // The machine fetches its script, with its token and nothing else: not
    // an API key of the account it serves, and not the internal secret.
    let bootstrap = format!("/v1/fleet/bootstrap?instance={instance_id}");
    let (status, script) = relay
        .call(reqwest::Method::GET, &bootstrap, Some(&token), None)
        .await;
    assert_eq!(status, 200);
    let script = script.as_str().expect("a script");
    assert!(script.contains("vllm serve 'org/model' --served-model-name 'acme/chat'"));
    assert!(script.contains("MR_BOOT_REPORTED=0\n"));
    // A new launch reports its boot even if the provider exposes no rental ID.
    let (status, acknowledged) = relay
        .call(
            reqwest::Method::GET,
            &format!("{bootstrap}&cloud_id="),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert!(
        acknowledged
            .as_str()
            .expect("a script")
            .contains("MR_BOOT_REPORTED=1\n")
    );
    for wrong in [
        None,
        Some(relay.key.as_str()),
        Some(INTERNAL_SECRET),
        Some("mrj_guess"),
    ] {
        let (status, _) = relay
            .call(reqwest::Method::GET, &bootstrap, wrong, None)
            .await;
        assert!(status == 401 || status == 404, "{wrong:?} got {status}");
    }

    // It reports progress.
    let report = relay
        .http
        .post(relay.url("/v1/fleet/report"))
        .bearer_auth(&token)
        .form(&[
            ("phase", "loading"),
            ("detail", "50% of the weights"),
            ("cloud_id", ""),
        ])
        .send()
        .await
        .expect("report");
    assert_eq!(report.status().as_u16(), 200);
    assert_eq!(report.text().await.expect("text"), "ok");
    let (_, instances) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::GET,
            "/admin/fleet/instances",
            None,
        )
        .await;
    assert_eq!(instances["data"][0]["state"], "booting", "{instances}");
    assert_eq!(instances["data"][0]["account_id"], ACCOUNT, "{instances}");
    assert_eq!(instances["data"][0]["phase"], "loading");
    assert_eq!(instances["data"][0]["detail"], "50% of the weights");

    // Its worker connects with the join token. Whatever it claims to serve,
    // it serves the instance's model, for the account the model is in.
    let backend = spawn_backend().await;
    let daemon = tokio::spawn(worker(&relay, backend, &token, &["something-else", "*"]).run());

    let (status, body) = timeout(Duration::from_secs(30), answer)
        .await
        .expect("the waiting request is answered")
        .expect("join");
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "hello from the GPU"
    );

    let (_, workers) = relay
        .admin(reqwest::Method::GET, "/admin/workers", None)
        .await;
    assert_eq!(
        workers["workers"][0]["models"],
        json!(["acme/chat"]),
        "{workers}"
    );
    assert_eq!(workers["workers"][0]["account_id"], ACCOUNT, "{workers}");
    eventually("the instance is ready", || async {
        let (_, view) = relay
            .admin_for(
                ACCOUNT,
                reqwest::Method::GET,
                "/admin/virtual-models/acme/chat",
                None,
            )
            .await;
        (view["status"]["state"] == "ready" && view["status"]["instances_ready"] == 1).then_some(())
    })
    .await;

    // A warm model answers at once.
    let (status, body) = relay
        .call(
            reqwest::Method::POST,
            "/v1/chat/completions",
            Some(&relay.key),
            Some(json!({"model": "acme/chat", "messages": []})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(runpod.launches().len(), 1);

    // Deleting the model gives the machine back and drops its worker.
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::DELETE,
            "/admin/virtual-models/acme/chat",
            None,
        )
        .await;
    assert_eq!(status, 204);
    eventually("the rental is ended", || async {
        (runpod.ended().len() == 1).then_some(())
    })
    .await;
    timeout(Duration::from_secs(30), daemon)
        .await
        .expect("the worker's connection is closed")
        .expect("join")
        .ok();
    let (_, spend) = relay
        .admin_for(ACCOUNT, reqwest::Method::GET, "/admin/fleet/spend", None)
        .await;
    assert_eq!(spend["total_launches"], 1, "{spend}");
    let (_, events) = relay
        .admin_for(ACCOUNT, reqwest::Method::GET, "/admin/fleet/events", None)
        .await;
    let kinds = events["data"]
        .as_array()
        .expect("events")
        .iter()
        .map(|event| event["kind"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    for expected in ["model_registered", "rented", "ready", "model_deleted"] {
        assert!(
            kinds.iter().any(|kind| kind == expected),
            "no {expected} in {kinds:?}"
        );
    }

    // With the model gone its token opens nothing.
    let _ = timeout(
        Duration::from_secs(30),
        worker(&relay, backend, &token, &["acme/chat"]).run(),
    )
    .await
    .expect("a refused worker's session ends");
    let (_, workers) = relay
        .admin(reqwest::Method::GET, "/admin/workers", None)
        .await;
    assert_eq!(
        workers["workers"],
        json!([]),
        "a dead join token must not connect a worker"
    );
}

#[tokio::test]
async fn a_virtual_model_that_cannot_start_is_refused_at_once() {
    let relay = Relay::start().await;
    relay.register("acme/chat").await;

    let asked = tokio::time::Instant::now();
    let (status, body) = relay
        .call(
            reqwest::Method::POST,
            "/v1/chat/completions",
            Some(&relay.key),
            Some(json!({"model": "acme/chat", "messages": []})),
        )
        .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], "virtual_model_unavailable");
    let message = body["error"]["message"].as_str().expect("message");
    assert!(message.contains("no GPU cloud key"), "{message}");
    assert!(asked.elapsed() < Duration::from_secs(10));

    // The same for a streaming request.
    let (status, body) = relay
        .call(
            reqwest::Method::POST,
            "/v1/chat/completions",
            Some(&relay.key),
            Some(json!({"model": "acme/chat", "messages": [], "stream": true})),
        )
        .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], "virtual_model_unavailable");

    // A model nobody registered is an ordinary request: it queues and times
    // out as before.
    let (_, view) = relay
        .admin_for(ACCOUNT, reqwest::Method::GET, "/admin/virtual-models", None)
        .await;
    assert_eq!(view["data"][0]["status"]["state"], "blocked", "{view}");
    assert_eq!(view["fleet"]["enabled"], true);
}

#[tokio::test]
async fn a_cold_request_survives_another_models_temporary_rental_slot() {
    let relay = Arc::new(Relay::start().await);
    let cloud = relay.runpod().await;
    assert_eq!(
        relay
            .admin_for(
                ACCOUNT,
                reqwest::Method::PUT,
                "/admin/fleet/settings",
                Some(json!({"max_instances":1}))
            )
            .await
            .0,
        200
    );
    relay.register("first").await;
    relay.register("second").await;
    let request = |model: &'static str| {
        let relay = Arc::clone(&relay);
        tokio::spawn(async move { ask(&relay, Some(&relay.key), model).await })
    };
    let first = request("first");
    first_launch(&cloud).await;
    let second = request("second");
    eventually("the second request waits for an account slot", || async {
        let (_, model) = relay
            .admin_for(
                ACCOUNT,
                reqwest::Method::GET,
                "/admin/virtual-models/second",
                None,
            )
            .await;
        (model["status"]["waiting_for_slot"] == true).then_some(())
    })
    .await;
    assert_eq!(cloud.launches().len(), 1);
    assert!(!second.is_finished());

    // The owner retires the first model. The original second request can now boot and serve.
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::DELETE,
            "/admin/virtual-models/first",
            None,
        )
        .await;
    assert!((200..300).contains(&status));
    first.abort();
    let (_, token) = launch_at(&cloud, 1).await;
    let worker = tokio::spawn(worker(&relay, spawn_backend().await, &token, &["second"]).run());
    assert_eq!(
        timeout(Duration::from_secs(30), second)
            .await
            .unwrap()
            .unwrap(),
        200
    );
    assert_eq!(cloud.launches().len(), 2);
    worker.abort();
}

#[tokio::test]
async fn a_request_waiting_when_its_model_becomes_unstartable_is_refused() {
    let relay = Relay::start().await;
    let runpod = relay.runpod().await;
    relay.register("acme/chat").await;

    let client = relay.http.clone();
    let url = relay.url("/v1/chat/completions");
    let key = relay.key.clone();
    let answer = tokio::spawn(async move {
        let response = client
            .post(url)
            .bearer_auth(key)
            .json(&json!({"model": "acme/chat", "messages": []}))
            .send()
            .await
            .expect("response");
        (
            response.status().as_u16(),
            response.json::<Value>().await.expect("json"),
        )
    });
    first_launch(&runpod).await;

    // The owner switches the fleet off while the request waits.
    let (status, saved) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/settings",
            Some(json!({"enabled": false})),
        )
        .await;
    assert_eq!(status, 200, "{saved}");
    let (status, body) = timeout(Duration::from_secs(30), answer)
        .await
        .expect("the waiting request is refused")
        .expect("join");
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], "virtual_model_unavailable");
    eventually("the rental is ended", || async {
        (runpod.ended().len() == 1).then_some(())
    })
    .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn everything_belongs_to_one_account_and_nothing_is_shared() {
    let relay = Relay::start().await;

    // No credentials, a key the relay does not know, or the secret the
    // dashboard service holds: nothing under `/v1`, which answers to an
    // account's API keys alone.
    for bearer in [None, Some("mr_not_a_key"), Some(INTERNAL_SECRET)] {
        for path in [
            "/v1/virtual-models",
            "/v1/fleet/credentials",
            "/v1/fleet/instances",
        ] {
            let (status, _) = relay.call(reqwest::Method::GET, path, bearer, None).await;
            assert_eq!(status, 401, "{bearer:?} on {path}");
        }
    }
    // And nothing under `/admin` without that secret.
    for bearer in [None, Some("mr_not_a_key")] {
        let (status, _) = relay
            .call(
                reqwest::Method::GET,
                "/admin/virtual-models?account_id=acme",
                bearer,
                None,
            )
            .await;
        assert_eq!(status, 403, "{bearer:?} on /admin");
    }

    let (_, first) = relay.key("laptop", "acme").await;
    let (_, second) = relay.key("server", "acme").await;
    let (_, other) = relay.key("someone else", "globex").await;
    // No account name is special: `relay` names an account like any other.
    let (_, home) = relay.key("home", "relay").await;

    // What one key of an account registers and stores, the other finds.
    let (status, made) = relay
        .call(
            reqwest::Method::PUT,
            "/v1/virtual-models/acme/chat",
            Some(&first),
            Some(json!({"type": "llama_cpp", "source": "org/model-GGUF:Q4_K_M"})),
        )
        .await;
    assert_eq!(status, 200, "{made}");
    assert_eq!(made["account_id"], "acme");
    assert!(made.get("owner_scope").is_none(), "{made}");
    let (status, saved) = relay
        .call(
            reqwest::Method::PUT,
            "/v1/fleet/credentials/runpod",
            Some(&second),
            Some(json!({"api_key": "rpa_0123456789abcdef"})),
        )
        .await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &second).await,
        ["acme/chat"]
    );
    let (_, slots) = relay
        .call(
            reqwest::Method::GET,
            "/v1/fleet/credentials",
            Some(&first),
            None,
        )
        .await;
    let runpod = slots["data"]
        .as_array()
        .expect("data")
        .iter()
        .find(|slot| slot["provider"] == "runpod")
        .expect("runpod");
    assert_eq!(runpod["configured"], true, "{slots}");
    for key in [&first, &second] {
        assert_eq!(relay.model_ids("/v1/models", key).await, ["acme/chat"]);
    }

    // No other account finds any of it, by any road.
    for stranger in [&other, &home] {
        for path in [
            "/v1/virtual-models",
            "/v1/virtual-models?scope=all",
            "/v1/virtual-models?account_id=acme",
            "/v1/models",
        ] {
            assert_eq!(
                relay.model_ids(path, stranger).await,
                [] as [&str; 0],
                "{path}"
            );
        }
        for method in [reqwest::Method::GET, reqwest::Method::DELETE] {
            let (status, _) = relay
                .call(method, "/v1/virtual-models/acme/chat", Some(stranger), None)
                .await;
            assert_eq!(status, 404);
        }
        let (_, slots) = relay
            .call(
                reqwest::Method::GET,
                "/v1/fleet/credentials",
                Some(stranger),
                None,
            )
            .await;
        assert!(
            slots["data"]
                .as_array()
                .expect("data")
                .iter()
                .all(|slot| slot["configured"] == false),
            "{slots}"
        );
        // An API key opens nothing under `/admin`, whatever account the
        // call names.
        for path in [
            "/admin/virtual-models",
            "/admin/virtual-models?account_id=acme",
            "/admin/virtual-models?scope=all",
        ] {
            let (status, _) = relay
                .call(reqwest::Method::GET, path, Some(stranger), None)
                .await;
            assert_eq!(status, 403, "{path}");
        }
    }

    // The account named `relay` is an account like the others: its keys
    // act for it, the dashboard service acts for it by naming it, and it is
    // as closed to the others as they are to each other.
    let (status, made) = relay
        .call(
            reqwest::Method::PUT,
            "/v1/virtual-models/home/chat",
            Some(&home),
            Some(json!({"type": "vllm", "source": "org/model"})),
        )
        .await;
    assert_eq!(status, 200, "{made}");
    assert_eq!(made["account_id"], "relay", "{made}");
    relay.register_for("relay", "home/second").await;
    for (path, bearer) in [
        ("/v1/virtual-models", home.as_str()),
        ("/admin/virtual-models?account_id=relay", INTERNAL_SECRET),
    ] {
        assert_eq!(
            relay.model_ids(path, bearer).await,
            ["home/chat", "home/second"]
        );
    }
    assert_eq!(
        relay.model_ids("/v1/models", &home).await,
        ["home/chat", "home/second"]
    );
    for key in [&first, &other] {
        let (status, _) = relay
            .call(
                reqwest::Method::GET,
                "/v1/virtual-models/home/chat",
                Some(key),
                None,
            )
            .await;
        assert_eq!(status, 404);
    }
    assert_eq!(relay.model_ids("/v1/models", &first).await, ["acme/chat"]);

    // The dashboard service acts for no account of its own: a call that
    // names none is refused, whatever it is for.
    let spec = json!({"model_id": "acme/second", "type": "vllm", "source": "org/model"});
    for (method, path, body) in [
        (reqwest::Method::GET, "/admin/virtual-models", None),
        (
            reqwest::Method::POST,
            "/admin/virtual-models",
            Some(spec.clone()),
        ),
        (
            reqwest::Method::GET,
            "/admin/virtual-models/acme/chat",
            None,
        ),
        (reqwest::Method::GET, "/admin/fleet/credentials", None),
        (reqwest::Method::GET, "/admin/fleet/settings", None),
        (reqwest::Method::GET, "/admin/fleet/instances", None),
        (reqwest::Method::GET, "/admin/fleet/events", None),
        (reqwest::Method::GET, "/admin/fleet/spend", None),
        (
            reqwest::Method::POST,
            "/admin/fleet/offers",
            Some(json!({"min_vram_gb": 16})),
        ),
        // What is one account's is not listed across accounts.
        (
            reqwest::Method::GET,
            "/admin/fleet/credentials?scope=all",
            None,
        ),
        (
            reqwest::Method::GET,
            "/admin/fleet/settings?scope=all",
            None,
        ),
    ] {
        let (status, refused) = relay.admin(method.clone(), path, body).await;
        assert_eq!(status, 400, "{method} {path}: {refused}");
        assert_eq!(
            refused["error"]["type"], "account_required",
            "{method} {path}: {refused}"
        );
    }
    // A listing may be of every account instead.
    for path in [
        "/admin/virtual-models?scope=all",
        "/admin/fleet/instances?scope=all",
        "/admin/fleet/events?scope=all",
        "/admin/fleet/spend?scope=all",
    ] {
        let (status, listed) = relay.admin(reqwest::Method::GET, path, None).await;
        assert_eq!(status, 200, "{path}: {listed}");
    }

    // It acts for an account by naming it.
    let (status, made) = relay
        .admin(
            reqwest::Method::POST,
            "/admin/virtual-models?account_id=acme",
            Some(spec),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    assert_eq!(made["account_id"], "acme");
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &first).await,
        ["acme/chat", "acme/second"]
    );
    assert_eq!(
        relay
            .model_ids("/admin/virtual-models?scope=all", INTERNAL_SECRET)
            .await,
        ["acme/chat", "acme/second", "home/chat", "home/second"]
    );
    // The name the parameter had before accounts still works.
    assert_eq!(
        relay
            .model_ids("/admin/virtual-models?owner_key_id=acme", INTERNAL_SECRET)
            .await,
        ["acme/chat", "acme/second"]
    );
    let (status, refused) = relay
        .admin(
            reqwest::Method::GET,
            "/admin/virtual-models?account_id=not%20an%20id",
            None,
        )
        .await;
    assert_eq!(status, 400, "{refused}");

    // The accounts, as the dashboard service lists them: every one that
    // has a key or a virtual model, each named by a string and none ahead
    // of the others.
    let (status, listed) = relay
        .admin(reqwest::Method::GET, "/admin/accounts", None)
        .await;
    assert_eq!(status, 200, "{listed}");
    let accounts = listed["accounts"].as_array().expect("accounts");
    let ids = accounts
        .iter()
        .map(|account| account["account_id"].as_str().expect("an account's ID"))
        .collect::<Vec<_>>();
    assert_eq!(ids, ["acme", "globex", "relay", ACCOUNT], "{listed}");
    let account = |id: &str| {
        accounts
            .iter()
            .find(|account| account["account_id"] == id)
            .unwrap_or_else(|| panic!("no {id} in {listed}"))
    };
    assert_eq!(account("relay")["virtual_models"], 2, "{listed}");
    assert_eq!(account("relay")["keys"][0]["name"], "home", "{listed}");
    assert_eq!(account("globex")["virtual_models"], 0, "{listed}");
    let acme = account("acme");
    assert_eq!(acme["virtual_models"], 2, "{listed}");
    let mut names = acme["keys"]
        .as_array()
        .expect("keys")
        .iter()
        .map(|key| key["name"].as_str().unwrap_or_default())
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(names, ["laptop", "server"]);

    // An account ID that could not be one is refused when a key is made.
    let (status, refused) = relay
        .admin(
            reqwest::Method::POST,
            "/admin/keys",
            Some(json!({"name": "bad", "account_id": "two words"})),
        )
        .await;
    assert_eq!(status, 400, "{refused}");

    // And so is a key that names no account: no key lands in an account
    // by default.
    let (status, refused) = relay
        .admin(
            reqwest::Method::POST,
            "/admin/keys",
            Some(json!({"name": "nowhere"})),
        )
        .await;
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["type"], "account_required", "{refused}");
}

/// Asks `model` a question as `bearer`, and returns the status.
async fn ask(relay: &Relay, bearer: Option<&str>, model: &str) -> u16 {
    let mut request = relay
        .http
        .post(relay.url("/v1/chat/completions"))
        .json(&json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}));
    if let Some(bearer) = bearer {
        request = request.bearer_auth(bearer);
    }
    timeout(Duration::from_secs(30), request.send())
        .await
        .expect("an answer in time")
        .expect("response")
        .status()
        .as_u16()
}

#[tokio::test]
async fn a_worker_serves_the_account_it_joined_and_no_other() {
    let relay = Relay::start().await;
    let (laptop_id, laptop) = relay.key("laptop", "acme").await;
    let (_, server) = relay.key("server", "acme").await;
    let (_, other) = relay.key("someone else", "globex").await;
    let (_, initech) = relay.key("workstation", "initech").await;
    let backend = spawn_backend().await;

    // Two machines join, each with an API key of its own account.
    let initechs = tokio::spawn(own_worker(&relay, backend, &initech, &["initech-model"]).run());
    let acmes = tokio::spawn(own_worker(&relay, backend, &laptop, &["acme-model"]).run());
    eventually("both workers have joined", || async {
        let joined = relay.model_ids("/v1/models", &initech).await == ["initech-model"]
            && relay.model_ids("/v1/models", &laptop).await == ["acme-model"];
        joined.then_some(())
    })
    .await;

    // Every key of acme reaches acme's worker. Nobody else does, and acme
    // does not reach initech's: no worker is shared.
    assert_eq!(relay.model_ids("/v1/models", &server).await, ["acme-model"]);
    assert_eq!(relay.model_ids("/v1/models", &other).await, [] as [&str; 0]);
    assert_eq!(
        relay.model_ids("/v1/models", &initech).await,
        ["initech-model"]
    );
    assert_eq!(ask(&relay, Some(&server), "acme-model").await, 200);
    assert_eq!(ask(&relay, Some(&initech), "initech-model").await, 200);

    // The dashboard service sees whose each worker is, and can ask for one
    // account's.
    let (_, all) = relay
        .admin(reqwest::Method::GET, "/admin/workers", None)
        .await;
    let mut owners = all["workers"]
        .as_array()
        .expect("workers")
        .iter()
        .map(|worker| {
            worker["account_id"]
                .as_str()
                .expect("every worker names its account")
        })
        .collect::<Vec<_>>();
    owners.sort_unstable();
    assert_eq!(owners, ["acme", "initech"], "{all}");
    for (account, workers) in [("acme", 1), ("globex", 0), ("initech", 1)] {
        let (_, theirs) = relay
            .admin(
                reqwest::Method::GET,
                &format!("/admin/workers?account_id={account}"),
                None,
            )
            .await;
        assert_eq!(
            theirs["workers"].as_array().map(Vec::len),
            Some(workers),
            "{theirs}"
        );
        let (_, stats) = relay
            .admin(
                reqwest::Method::GET,
                &format!("/admin/stats?account_id={account}"),
                None,
            )
            .await;
        assert_eq!(stats["active_workers"], workers, "{stats}");
    }

    // A worker follows the key it joined with into another account.
    let (status, moved) = relay
        .admin(
            reqwest::Method::PUT,
            &format!("/admin/keys/{laptop_id}/account"),
            Some(json!({"account_id": "globex"})),
        )
        .await;
    assert_eq!(status, 200, "{moved}");
    assert_eq!(relay.model_ids("/v1/models", &other).await, ["acme-model"]);
    assert_eq!(
        relay.model_ids("/v1/models", &server).await,
        [] as [&str; 0]
    );
    assert_eq!(ask(&relay, Some(&other), "acme-model").await, 200);
    initechs.abort();
    acmes.abort();
}

#[tokio::test]
async fn a_request_without_an_api_key_is_refused_whatever_it_asks_for() {
    let relay = Relay::start().await;
    let (_, placed) = relay.key("in another account", "acme").await;
    let backend = spawn_backend().await;
    let daemon = tokio::spawn(own_worker(&relay, backend, &relay.key, &["home-model"]).run());
    relay.register("home/chat").await;

    let relay = &relay;
    let listed = |bearer: String| async move {
        let (status, body) = relay
            .call(reqwest::Method::GET, "/v1/models", Some(&bearer), None)
            .await;
        assert_eq!(status, 200, "{body}");
        let mut ids = body["data"]
            .as_array()
            .expect("data")
            .iter()
            .map(|model| model["id"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    };
    eventually("the worker has joined", || async {
        (listed(relay.key.clone()).await == ["home-model", "home/chat"]).then_some(())
    })
    .await;
    assert_eq!(ask(relay, Some(&relay.key), "home-model").await, 200);

    // Whoever does not say who they are is nobody: there is no account a
    // request without a key could be for, and a key the relay does not
    // know is no key. The secret the dashboard service holds is not one
    // either.
    for (bearer, message) in [
        (None, "API key required"),
        (Some("sk-anything"), "Invalid API key"),
        (Some(INTERNAL_SECRET), "Invalid API key"),
    ] {
        let (status, refused) = relay
            .call(reqwest::Method::GET, "/v1/models", bearer, None)
            .await;
        assert_eq!(status, 401, "{bearer:?}: {refused}");
        assert_eq!(
            refused,
            json!({"error": {"type": "auth_error", "message": message}}),
            "{bearer:?}"
        );
        assert_eq!(ask(relay, bearer, "home-model").await, 401, "{bearer:?}");
        assert_eq!(ask(relay, bearer, "home/chat").await, 401, "{bearer:?}");
    }

    // A key of another account sees only that account's.
    assert_eq!(listed(placed).await, [] as [&str; 0]);
    daemon.abort();
}

/// A client sets itself up from the model list, and most often reads it
/// while the model has no machine: the list has to say then what it says
/// when one serves.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn the_model_list_says_what_a_virtual_model_is_with_a_machine_and_without() {
    let relay = Relay::start().await;
    let runpod = relay.runpod().await;

    // A model whose configuration gives its context length is listed with
    // it before anything is rented, along with what its owner says of it.
    let (status, body) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::POST,
            "/admin/virtual-models",
            Some(json!({
                "model_id": "sized",
                "type": "vllm",
                "source": "org/model",
                "context_length": 32768,
                "metadata": {"reasoning": true, "input_modalities": ["text", "image"]},
            })),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        body["metadata"],
        json!({"reasoning": true, "input_modalities": ["text", "image"]})
    );
    assert_eq!(
        listed_as(&relay, &relay.key, "sized").await,
        json!({
            "id": "sized",
            "object": "model",
            "owned_by": "worker-proxy",
            "context_length": 32768,
            "reasoning": true,
            "input_modalities": ["text", "image"],
        })
    );

    // One left to find its own has nothing to say until a machine serves.
    relay.register("auto").await;
    assert_eq!(
        listed_as(&relay, &relay.key, "auto").await,
        json!({"id": "auto", "object": "model", "owned_by": "worker-proxy"})
    );
    // Nothing runs for either, and the list says so: a request would start
    // a machine and wait for it.
    for model in ["sized", "auto"] {
        assert_eq!(
            state_of(&relay, &relay.key, model).await,
            json!({"state": "cold"})
        );
    }
    assert_eq!(runpod.launches().len(), 0, "reading the list rents nothing");

    let answer = {
        let (client, url, key) = (
            relay.http.clone(),
            relay.url("/v1/chat/completions"),
            relay.key.clone(),
        );
        tokio::spawn(async move {
            client
                .post(url)
                .bearer_auth(key)
                .json(&json!({"model": "auto", "messages": [{"role": "user", "content": "hi"}]}))
                .send()
                .await
                .expect("response")
                .status()
                .as_u16()
        })
    };
    let (instance_id, token) = first_launch(&runpod).await;
    // The machine calls home for its script, as every rented machine does.
    let (status, _) = relay
        .call(
            reqwest::Method::GET,
            &format!("/v1/fleet/bootstrap?instance={instance_id}"),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, 200);
    // A machine is on its way for the one that was asked for.
    eventually("the list says a machine is starting", || async {
        (state_of(&relay, &relay.key, "auto").await == json!({"state": "starting"})).then_some(())
    })
    .await;
    assert_eq!(
        state_of(&relay, &relay.key, "sized").await,
        json!({"state": "cold"})
    );
    let backend = spawn_listing_backend(json!({
        "id": "auto",
        "object": "model",
        "created": 1_765_000_000,
        "owned_by": "vllm",
        "root": "org/model",
        "max_model_len": 98304,
        "permission": [{"id": "modelperm-1", "created": 1_765_000_000}],
    }))
    .await;
    // As the boot script starts it: by the model's name, and asking the
    // server for its own list.
    let daemon = tokio::spawn(
        worker(&relay, backend, &token, &["auto", "*"])
            .with_wildcard_discovery(true)
            .run(),
    );
    let status = timeout(Duration::from_secs(30), answer)
        .await
        .expect("the waiting request is answered")
        .expect("join");
    assert_eq!(status, 200);

    // While a machine serves, the list says what its server says.
    let warm = eventually("the list says what the server says", || async {
        let entry = listed_as(&relay, &relay.key, "auto").await;
        (entry["max_model_len"] == 98304).then_some(entry)
    })
    .await;
    assert_eq!(warm["owned_by"], "vllm", "{warm}");
    assert_eq!(warm["created"], 1_765_000_000, "{warm}");
    assert_eq!(
        state_of(&relay, &relay.key, "auto").await,
        json!({"state": "ready"}),
        "a request would be answered at once"
    );

    // And it goes on saying so when the machine has gone, less what belonged
    // to that one run of the server.
    eventually("the fleet counts the machine as serving", || async {
        let (_, view) = relay
            .admin_for(
                ACCOUNT,
                reqwest::Method::GET,
                "/admin/virtual-models/auto",
                None,
            )
            .await;
        (view["status"]["state"] == "ready").then_some(())
    })
    .await;
    relay.fleet.tick().await;
    daemon.abort();
    let cold = eventually("the worker has gone", || async {
        let entry = listed_as(&relay, &relay.key, "auto").await;
        entry.get("created").is_none().then_some(entry)
    })
    .await;
    assert_eq!(
        cold,
        json!({
            "id": "auto",
            "object": "model",
            "owned_by": "vllm",
            "root": "org/model",
            "max_model_len": 98304,
        })
    );
    assert_eq!(
        state_of(&relay, &relay.key, "auto").await,
        json!({"state": "cold"}),
        "described as it was, and said to have nothing serving it"
    );

    // What a server said speaks only for the configuration it ran under.
    // Changed, the model is listed by what its configuration says now.
    let (status, body) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/virtual-models/auto",
            Some(json!({"type": "vllm", "source": "org/model", "context_length": 16384})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        listed_as(&relay, &relay.key, "auto").await,
        json!({
            "id": "auto",
            "object": "model",
            "owned_by": "worker-proxy",
            "context_length": 16384,
        })
    );
}

/// A client that offers a virtual model wants to say whether asking for it
/// will be answered at once, will wait for a machine, or will be refused.
#[tokio::test]
async fn the_model_list_says_what_asking_for_a_virtual_model_would_meet() {
    use modelrelay_protocol::RegisterMessage;
    use modelrelay_server::{OnDemandListing, OnDemandModel};

    let model = |blocked: Option<&str>, starting: bool, set: Value| OnDemandModel {
        queue_timeout: Duration::from_secs(60),
        blocked: blocked.map(str::to_string),
        listed: true,
        starting,
        listing: OnDemandListing {
            set: set.as_object().cloned().expect("fields"),
            ..OnDemandListing::default()
        },
    };
    let key = |id: &str| ("acme".to_string(), id.to_string());
    let mut core = ProxyServerCore::new();
    let _ = core.set_on_demand_models(
        [
            (key("cold"), model(None, false, json!({}))),
            (key("starting"), model(None, true, json!({}))),
            (
                key("stuck"),
                model(Some("no cloud key is stored"), false, json!({})),
            ),
            // Held back with a machine still on its way: it will not be let
            // serve, and the list says what a request meets.
            (
                key("held"),
                model(Some("the daily limit is reached"), true, json!({})),
            ),
            // What the relay is doing is the relay's to say.
            (
                key("claims"),
                model(None, false, json!({"virtual_model": {"state": "ready"}})),
            ),
            (
                key("served"),
                model(Some("the fleet is switched off"), false, json!({})),
            ),
        ]
        .into(),
    );
    let _ = core.register_managed_worker(
        "local",
        RegisterMessage {
            worker_name: "i-1".to_string(),
            models: vec!["served".to_string()],
            max_concurrent: 4,
            protocol_version: None,
            current_load: None,
            endpoint_prefixes: vec![],
            model_metadata: std::collections::BTreeMap::new(),
            max_ws_message_bytes: None,
        },
        "acme".to_string(),
        "i-1",
        "served",
    );
    let states = core
        .provider_model_entries_for_owner("local", "acme")
        .into_iter()
        .map(|entry| {
            (
                entry["id"].as_str().expect("id").to_string(),
                entry["virtual_model"].clone(),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(
        serde_json::to_value(&states).expect("json"),
        json!({
            "cold": {"state": "cold"},
            "starting": {"state": "starting"},
            "stuck": {"state": "blocked", "reason": "no cloud key is stored"},
            "held": {"state": "blocked", "reason": "the daily limit is reached"},
            "claims": {"state": "cold"},
            // What cannot be started is still served by what already runs.
            "served": {"state": "ready"},
        })
    );

    // A worker told to finish takes no new request: the model it served is
    // not ready for one.
    let worker = core.managed_worker_id("i-1").expect("the worker");
    assert!(core.begin_worker_drain(&worker, None, Duration::from_secs(5)));
    let entries = core.provider_model_entries_for_owner("local", "acme");
    let served = entries
        .iter()
        .find(|entry| entry["id"] == "served")
        .expect("still listed");
    assert_eq!(
        served["virtual_model"],
        json!({"state": "blocked", "reason": "the fleet is switched off"})
    );
}

/// A worker that takes any model (`*`) has said nothing of a virtual model.
/// The model has a machine of its own to start, so the worker has it only by
/// listing it: handing it the request would keep that machine from starting,
/// and counting it would call every virtual model of the account ready.
#[test]
#[allow(clippy::too_many_lines)]
fn a_worker_that_takes_any_model_has_a_virtual_model_only_by_listing_it() {
    use modelrelay_protocol::{ModelsUpdateMessage, RegisterMessage};
    use modelrelay_server::{
        DispatchAssignment, OnDemandListing, OnDemandModel, QueuedAssignment, RequestFailureReason,
        RequestState, SubmissionOutcome,
    };

    fn virtual_models(
        models: &[(&str, Option<&str>)],
    ) -> std::collections::HashMap<(String, String), OnDemandModel> {
        models
            .iter()
            .map(|(id, blocked)| {
                (
                    ("acme".to_string(), (*id).to_string()),
                    OnDemandModel {
                        queue_timeout: Duration::from_secs(60),
                        blocked: blocked.map(str::to_string),
                        listed: true,
                        starting: false,
                        listing: OnDemandListing::default(),
                    },
                )
            })
            .collect()
    }
    fn joining(name: &str, models: &[&str], max_concurrent: u32) -> RegisterMessage {
        RegisterMessage {
            worker_name: name.to_string(),
            models: models.iter().map(ToString::to_string).collect(),
            max_concurrent,
            protocol_version: None,
            current_load: None,
            endpoint_prefixes: vec![],
            model_metadata: std::collections::BTreeMap::new(),
            max_ws_message_bytes: None,
        }
    }
    fn ask(core: &mut ProxyServerCore, model: &str) -> SubmissionOutcome {
        core.submit_transport_request_for_owner(
            "local",
            model,
            "/v1/chat/completions",
            "POST",
            false,
            json!({"model": model, "messages": []}).to_string(),
            std::collections::BTreeMap::new(),
            None,
            "acme".to_string(),
        )
    }
    fn state(core: &ProxyServerCore, model: &str) -> Value {
        core.provider_model_entries_for_owner("local", "acme")
            .into_iter()
            .find(|entry| entry["id"] == model)
            .unwrap_or_else(|| panic!("{model} is not listed"))["virtual_model"]
            .clone()
    }
    fn serving(core: &ProxyServerCore, model: &str) -> Vec<String> {
        core.routing_state_snapshot("local", "acme")
            .live_models
            .into_iter()
            .find(|live| live.model_id == model)
            .map(|live| {
                live.workers
                    .into_iter()
                    .map(|worker| worker.worker_name)
                    .collect()
            })
            .unwrap_or_default()
    }
    fn waiting(core: &ProxyServerCore) -> Vec<(String, usize)> {
        let mut waiting = core
            .on_demand_queue_depths()
            .into_iter()
            .map(|((_, model), depth)| (model, depth))
            .collect::<Vec<_>>();
        waiting.sort();
        waiting
    }
    let dispatched = |request: &str, worker: &str| {
        SubmissionOutcome::Dispatched(DispatchAssignment {
            request_id: request.to_string(),
            worker_id: worker.to_string(),
        })
    };
    let taking_any = |load: u32| ModelsUpdateMessage {
        models: vec!["*".to_string()],
        current_load: load,
        model_metadata: std::collections::BTreeMap::new(),
    };

    let mut core = ProxyServerCore::new();
    let _ = core.set_on_demand_models(virtual_models(&[
        ("virtual", None),
        ("stuck", Some("no cloud key is stored")),
        ("mine", None),
        ("named", None),
    ]));
    let own = core
        .register_worker_for_owner("local", joining("own", &["*"], 4), "acme".to_string())
        .worker_id;

    // Nothing serves a virtual model for the worker's taking any model: not
    // in the list, and not for a request, which is refused at once where the
    // model cannot be started.
    assert_eq!(state(&core, "virtual"), json!({"state": "cold"}));
    assert_eq!(
        state(&core, "stuck"),
        json!({"state": "blocked", "reason": "no cloud key is stored"})
    );
    let admission = core
        .on_demand_admission("acme", "virtual")
        .expect("virtual");
    assert!(!admission.served, "{admission:?}");
    assert_eq!(
        core.on_demand_admission("acme", "stuck")
            .expect("virtual")
            .refusal(),
        Some("no cloud key is stored")
    );

    // A request for the model waits for the model's own machine, where the
    // fleet sees it waiting...
    assert_eq!(
        ask(&mut core, "virtual"),
        SubmissionOutcome::Queued(QueuedAssignment {
            request_id: "request-1".to_string(),
            queue_len: 1,
        })
    );
    assert_eq!(waiting(&core), [("virtual".to_string(), 1)]);
    // ...while the worker takes whatever else is asked for, as it did, and a
    // slot of its coming free does not get it the waiting request.
    assert_eq!(
        ask(&mut core, "anything-else"),
        dispatched("request-2", &own)
    );
    assert_eq!(core.finish_request(&own, "request-2"), None);
    assert_eq!(core.update_worker_models(&own, taking_any(0)), []);
    assert_eq!(core.request_state("request-1"), Some(RequestState::Queued));

    // The model's machine joins and has the request.
    let machine = core
        .register_managed_worker(
            "local",
            joining("i-1", &["virtual", "*"], 4),
            "acme".to_string(),
            "i-1",
            "virtual",
        )
        .worker_id;
    assert_eq!(
        core.request_state("request-1"),
        Some(RequestState::InFlight {
            worker_id: machine.clone(),
            cancellation: None,
        })
    );
    assert_eq!(waiting(&core), []);
    assert_eq!(state(&core, "virtual"), json!({"state": "ready"}));
    // The dashboard's account of who serves the model says the same.
    assert_eq!(serving(&core, "virtual"), ["i-1"]);
    // A machine is held to the model it was rented for, whatever it says it
    // takes: it does not serve the account's other virtual models.
    assert_eq!(state(&core, "mine"), json!({"state": "cold"}));

    // A worker has a virtual model by listing it. Its server's own model
    // list holds the model:
    core.apply_probed_worker_metadata(
        &own,
        [(
            "mine".to_string(),
            json!({"id": "mine"})
                .as_object()
                .cloned()
                .expect("an entry"),
        )]
        .into(),
    );
    assert_eq!(state(&core, "mine"), json!({"state": "ready"}));
    assert_eq!(ask(&mut core, "mine"), dispatched("request-3", &own));
    assert_eq!(state(&core, "named"), json!({"state": "cold"}));
    // ...or the worker names it among the models it advertises.
    let _ = core.update_worker_models(
        &own,
        ModelsUpdateMessage {
            models: vec!["*".to_string(), "named".to_string()],
            ..taking_any(1)
        },
    );
    assert_eq!(state(&core, "named"), json!({"state": "ready"}));
    assert_eq!(serving(&core, "named"), ["own"]);
    assert_eq!(ask(&mut core, "named"), dispatched("request-4", &own));
    assert!(
        core.on_demand_admission("acme", "named")
            .expect("virtual")
            .served
    );

    // A request waiting on a busy worker follows what its model becomes. The
    // name is made a virtual model: the worker, free again, leaves it for the
    // model's machine.
    let mut core = ProxyServerCore::new();
    let own = core
        .register_worker_for_owner("local", joining("own", &["*"], 1), "acme".to_string())
        .worker_id;
    assert_eq!(ask(&mut core, "later"), dispatched("request-1", &own));
    assert!(matches!(
        ask(&mut core, "later"),
        SubmissionOutcome::Queued(_)
    ));
    assert_eq!(waiting(&core), []);
    let _ = core.set_on_demand_models(virtual_models(&[("later", None)]));
    assert_eq!(core.finish_request(&own, "request-1"), None);
    assert_eq!(core.request_state("request-2"), Some(RequestState::Queued));
    assert_eq!(waiting(&core), [("later".to_string(), 1)]);
    // The virtual model is deleted: the name is any other again, and the
    // worker has the request at its next chance.
    let _ = core.set_on_demand_models(virtual_models(&[]));
    assert_eq!(
        core.update_worker_models(&own, taking_any(0)),
        [DispatchAssignment {
            request_id: "request-2".to_string(),
            worker_id: own.clone(),
        }]
    );

    // A worker that takes any model at some paths and not at the one asked
    // for has other names refused at once, as a path their worker lacks. It
    // is not the virtual model's worker: that request waits for the machine.
    let mut core = ProxyServerCore::new();
    let _ = core.set_on_demand_models(virtual_models(&[("virtual", None)]));
    let _ = core.register_worker_for_owner(
        "local",
        RegisterMessage {
            endpoint_prefixes: vec!["/v1/embeddings".to_string()],
            ..joining("embedder", &["*"], 4)
        },
        "acme".to_string(),
    );
    assert!(matches!(
        ask(&mut core, "anything-else"),
        SubmissionOutcome::Rejected(refused)
            if refused.reason == RequestFailureReason::EndpointNotSupported
    ));
    assert!(matches!(
        ask(&mut core, "virtual"),
        SubmissionOutcome::Queued(_)
    ));
    assert_eq!(waiting(&core), [("virtual".to_string(), 1)]);
}

/// The same through the relay's own surface, as an account had it: its own
/// machine joined saying it takes any model, and every virtual model of the
/// account was called ready with no machine up.
#[tokio::test]
async fn a_virtual_model_starts_its_machine_though_a_worker_takes_any_model() {
    async fn said(relay: &Relay, model: &str) -> (u16, String) {
        let (status, body) = relay
            .call(
                reqwest::Method::POST,
                "/v1/chat/completions",
                Some(&relay.key),
                Some(json!({"model": model, "messages": [{"role": "user", "content": "hi"}]})),
            )
            .await;
        let content = body["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        (status, content)
    }

    let relay = Relay::start().await;
    let runpod = relay.runpod().await;
    relay.register("acme/chat").await;

    // The account's own machine takes any model. A worker that has read its
    // server's model list names the models; one that could not reach its
    // server, or one from before workers read the list, says `*` and no more.
    let laptop = spawn_backend_saying("hello from the laptop").await;
    let own = tokio::spawn(
        own_worker(&relay, laptop, &relay.key, &["*"])
            .with_wildcard_discovery(false)
            .run(),
    );
    eventually("the worker has joined", || async {
        let (_, all) = relay
            .admin(reqwest::Method::GET, "/admin/workers", None)
            .await;
        (all["workers"].as_array().map(Vec::len) == Some(1)).then_some(())
    })
    .await;

    // The model is not ready for that, and the worker has whatever else is
    // asked for, with nothing rented.
    assert_eq!(
        state_of(&relay, &relay.key, "acme/chat").await,
        json!({"state": "cold"})
    );
    assert_eq!(
        said(&relay, "anything-else").await,
        (200, "hello from the laptop".to_string())
    );
    assert_eq!(runpod.launches().len(), 0);

    // A request for the model starts the model's machine...
    let asking = {
        let (client, url, key) = (
            relay.http.clone(),
            relay.url("/v1/chat/completions"),
            relay.key.clone(),
        );
        tokio::spawn(async move {
            let response = client
                .post(url)
                .bearer_auth(key)
                .json(
                    &json!({"model": "acme/chat", "messages": [{"role": "user", "content": "hi"}]}),
                )
                .send()
                .await
                .expect("response");
            let status = response.status().as_u16();
            let body = response.json::<Value>().await.expect("json");
            (status, body["choices"][0]["message"]["content"].clone())
        })
    };
    let (instance_id, token) = first_launch(&runpod).await;
    eventually("the list says a machine is on its way", || async {
        (state_of(&relay, &relay.key, "acme/chat").await == json!({"state": "starting"}))
            .then_some(())
    })
    .await;

    // ...which joins and answers it.
    let (status, _) = relay
        .call(
            reqwest::Method::GET,
            &format!("/v1/fleet/bootstrap?instance={instance_id}"),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, 200);
    let gpu = spawn_backend().await;
    let machine = tokio::spawn(worker(&relay, gpu, &token, &["acme/chat"]).run());
    let answer = timeout(Duration::from_secs(30), asking)
        .await
        .expect("an answer in time")
        .expect("the request");
    assert_eq!(answer, (200, json!("hello from the GPU")));
    assert_eq!(
        state_of(&relay, &relay.key, "acme/chat").await,
        json!({"state": "ready"})
    );
    assert_eq!(runpod.launches().len(), 1);

    // The worker still has the rest.
    assert_eq!(
        said(&relay, "anything-else").await,
        (200, "hello from the laptop".to_string())
    );
    machine.abort();
    own.abort();
}

/// What each source says of a model, and which is believed.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_worker_serving_a_virtual_model_is_believed_over_what_was_last_said_of_it() {
    use modelrelay_protocol::RegisterMessage;
    use modelrelay_server::{OnDemandListing, OnDemandModel};

    let fields = |value: Value| value.as_object().cloned().expect("an object");
    let model = |listing: OnDemandListing| OnDemandModel {
        queue_timeout: Duration::from_secs(60),
        blocked: None,
        listed: true,
        starting: false,
        listing,
    };
    let mut core = ProxyServerCore::new();
    let _ = core.set_on_demand_models(
        [
            (
                // Changed from 196,608 to 393,216 while a machine serves it
                // as it was.
                ("acme".to_string(), "changed".to_string()),
                model(OnDemandListing {
                    context_length: Some(393_216),
                    ..OnDemandListing::default()
                }),
            ),
            (
                // Its server's own list gives no context length.
                ("acme".to_string(), "quiet".to_string()),
                model(OnDemandListing {
                    context_length: Some(8192),
                    last: Some(fields(json!({"owned_by": "old"}))),
                    ..OnDemandListing::default()
                }),
            ),
            (
                // Its owner says what a client is to go by.
                ("acme".to_string(), "told".to_string()),
                model(OnDemandListing {
                    set: fields(json!({"context_length": 100_000, "reasoning": true})),
                    last: Some(fields(json!({"owned_by": "vllm", "max_model_len": 98304}))),
                    context_length: None,
                }),
            ),
        ]
        .into(),
    );
    let whole = |core: &ProxyServerCore, model: &str| {
        core.provider_model_entries_for_owner("local", "acme")
            .into_iter()
            .find(|entry| entry["id"] == model)
            .unwrap_or_else(|| panic!("{model} is not listed"))
    };
    // What the list says the model is, apart from what the relay is doing
    // for it.
    let entry = |core: &ProxyServerCore, model: &str| {
        let mut fields = whole(core, model);
        fields.remove("virtual_model");
        Value::Object(fields)
    };
    let state = |core: &ProxyServerCore, model: &str| whole(core, model)["virtual_model"].clone();
    for model in ["changed", "quiet", "told"] {
        assert_eq!(state(&core, model), json!({"state": "cold"}), "{model}");
    }
    assert_eq!(entry(&core, "changed")["context_length"], 393_216);
    assert_eq!(
        entry(&core, "quiet"),
        json!({"id": "quiet", "object": "model", "owned_by": "old", "context_length": 8192})
    );
    assert_eq!(
        entry(&core, "told"),
        json!({
            "id": "told",
            "object": "model",
            "owned_by": "vllm",
            "max_model_len": 98304,
            "context_length": 100_000,
            "reasoning": true,
        })
    );

    let serve = |core: &mut ProxyServerCore, instance: &str, model: &str, says: Value| {
        let _ = core.register_managed_worker(
            "local",
            RegisterMessage {
                worker_name: instance.to_string(),
                models: vec![model.to_string()],
                max_concurrent: 4,
                protocol_version: None,
                current_load: None,
                endpoint_prefixes: vec![],
                model_metadata: [(model.to_string(), fields(says))].into(),
                max_ws_message_bytes: None,
            },
            "acme".to_string(),
            instance,
            model,
        );
    };
    serve(
        &mut core,
        "i-1",
        "changed",
        json!({"owned_by": "vllm", "max_model_len": 196_608}),
    );
    serve(
        &mut core,
        "i-2",
        "quiet",
        json!({"owned_by": "llamacpp", "meta": {"n_ctx_train": 131_072}}),
    );
    serve(
        &mut core,
        "i-3",
        "told",
        json!({"owned_by": "vllm", "max_model_len": 65536, "context_length": 65536}),
    );

    // What serves now is the model as it was: the list says what a request
    // sent now would meet.
    assert_eq!(
        entry(&core, "changed"),
        json!({"id": "changed", "object": "model", "owned_by": "vllm", "max_model_len": 196_608})
    );
    // The configured length fills in for a server that gives none.
    assert_eq!(
        entry(&core, "quiet"),
        json!({
            "id": "quiet",
            "object": "model",
            "owned_by": "llamacpp",
            "meta": {"n_ctx_train": 131_072},
            "context_length": 8192,
        })
    );
    // The owner's word is over the worker's too.
    assert_eq!(
        entry(&core, "told"),
        json!({
            "id": "told",
            "object": "model",
            "owned_by": "vllm",
            "max_model_len": 65536,
            "context_length": 100_000,
            "reasoning": true,
        })
    );

    for model in ["changed", "quiet", "told"] {
        assert_eq!(state(&core, model), json!({"state": "ready"}), "{model}");
    }

    // The fleet is shown what each worker says, to keep for later.
    let said = core
        .managed_workers()
        .into_iter()
        .map(|worker| (worker.instance_id, worker.listing.map(Value::Object)))
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(
        said["i-1"],
        Some(json!({"owned_by": "vllm", "max_model_len": 196_608}))
    );
    // Nobody else's account is shown any of it.
    assert_eq!(core.provider_model_entries_for_owner("local", "globex"), []);
}

#[tokio::test]
async fn a_request_reaches_its_own_accounts_virtual_models_and_no_others() {
    let model = |blocked: Option<&str>| modelrelay_server::OnDemandModel {
        queue_timeout: Duration::from_secs(60),
        blocked: blocked.map(str::to_string),
        listed: true,
        starting: false,
        listing: modelrelay_server::OnDemandListing::default(),
    };
    let mut core = ProxyServerCore::new();
    let _ = core.set_on_demand_models(
        [
            (("acme".to_string(), "chat".to_string()), model(None)),
            (("relay".to_string(), "home".to_string()), model(None)),
        ]
        .into(),
    );
    assert!(core.on_demand_admission("acme", "chat").is_some());
    assert!(core.on_demand_admission("globex", "chat").is_none());
    // No account name is special. The account named `relay` is an account
    // like the others: its models are its alone, and it reaches no other's.
    assert!(core.on_demand_admission("relay", "home").is_some());
    assert!(core.on_demand_admission("acme", "home").is_none());
    assert!(core.on_demand_admission("relay", "chat").is_none());
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn what_an_account_holds_can_be_handed_to_another_and_its_machines_keep_serving() {
    let relay = Relay::start().await;
    let (_, old) = relay.key("old account", "old").await;
    let (_, teammate) = relay.key("teammate", "team").await;
    let (_, stranger) = relay.key("stranger", "elsewhere").await;

    // The old account stores a cloud key, sets limits and registers a
    // model, and a request boots a machine for it.
    let call = |method, path: &'static str, body| relay.call(method, path, Some(&old), Some(body));
    let (status, saved) = call(
        reqwest::Method::PUT,
        "/v1/fleet/credentials/runpod",
        json!({"api_key": "rpa_0123456789abcdef"}),
    )
    .await;
    assert_eq!(status, 200, "{saved}");
    let (status, saved) = call(
        reqwest::Method::PUT,
        "/v1/fleet/settings",
        json!({"enabled": true, "max_instances": 3, "max_hourly_usd": 9.0, "max_instance_hourly_usd": 4.0}),
    )
    .await;
    assert_eq!(status, 200, "{saved}");
    let (status, made) = call(
        reqwest::Method::PUT,
        "/v1/virtual-models/own/chat",
        json!({"type": "vllm", "source": "org/model"}),
    )
    .await;
    assert_eq!(status, 200, "{made}");
    let runpod = relay.clouds.cloud(CloudKind::Runpod);
    runpod.set_offers(vec![runpod.offer("a", "RTX 4090", 24, 0.5)]);

    let answer = {
        let (client, url, old) = (
            relay.http.clone(),
            relay.url("/v1/chat/completions"),
            old.clone(),
        );
        tokio::spawn(async move {
            client
                .post(url)
                .bearer_auth(old)
                .json(
                    &json!({"model": "own/chat", "messages": [{"role": "user", "content": "hi"}]}),
                )
                .send()
                .await
                .expect("response")
                .status()
                .as_u16()
        })
    };
    let (instance_id, token) = first_launch(&runpod).await;
    let backend = spawn_backend().await;
    let daemon = tokio::spawn(worker(&relay, backend, &token, &["*"]).run());
    let status = timeout(Duration::from_secs(30), answer)
        .await
        .expect("the waiting request is answered")
        .expect("join");
    assert_eq!(status, 200);
    assert_eq!(
        relay.model_ids("/v1/models", &teammate).await,
        [] as [&str; 0],
        "not the team's yet"
    );

    // Only the dashboard service moves things between accounts.
    let transfer = json!({"from_account_id": "old", "to_account_id": "team"});
    let (status, _) = relay
        .call(
            reqwest::Method::POST,
            "/admin/fleet/transfer",
            Some(&old),
            Some(transfer.clone()),
        )
        .await;
    assert_eq!(status, 403);
    let (status, _) = relay
        .admin(
            reqwest::Method::POST,
            "/admin/fleet/transfer",
            Some(json!({"from_account_id": "old", "to_account_id": "old"})),
        )
        .await;
    assert_eq!(status, 400);

    let (status, moved) = relay
        .admin(
            reqwest::Method::POST,
            "/admin/fleet/transfer",
            Some(transfer),
        )
        .await;
    assert_eq!(status, 200, "{moved}");
    assert_eq!(moved["models_moved"], json!(["own/chat"]));
    assert_eq!(moved["credentials_moved"], json!(["runpod"]));
    assert_eq!(moved["settings_moved"], true);
    assert_eq!(moved["instances_moved"], json!([instance_id]));

    assert_eq!(
        relay.model_ids("/v1/virtual-models", &teammate).await,
        ["own/chat"]
    );
    let (_, limits) = relay
        .call(
            reqwest::Method::GET,
            "/v1/fleet/settings",
            Some(&teammate),
            None,
        )
        .await;
    assert_eq!(limits["max_instances"], 3, "{limits}");
    let (_, instances) = relay
        .call(
            reqwest::Method::GET,
            "/v1/fleet/instances",
            Some(&teammate),
            None,
        )
        .await;
    assert_eq!(instances["data"][0]["id"], instance_id.as_str());
    assert_eq!(instances["data"][0]["account_id"], "team");

    // The machine that was running answers the team, and nobody else: not
    // the account that handed it over, and not a stranger.
    assert_eq!(ask(&relay, Some(&teammate), "own/chat").await, 200);
    assert_eq!(runpod.launches().len(), 1, "nothing more was rented");
    for outsider in [&old, &stranger] {
        assert_eq!(
            relay.model_ids("/v1/models", outsider).await,
            [] as [&str; 0]
        );
        assert_eq!(
            relay.model_ids("/v1/virtual-models", outsider).await,
            [] as [&str; 0]
        );
    }

    // Any account hands over what it holds the same way, to one that
    // holds things already.
    relay.register_for("elsewhere", "home/chat").await;
    let (status, moved) = relay
        .admin(
            reqwest::Method::POST,
            "/admin/fleet/transfer",
            Some(json!({"from_account_id": "elsewhere", "to_account_id": "team"})),
        )
        .await;
    assert_eq!(status, 200, "{moved}");
    assert_eq!(moved["models_moved"], json!(["home/chat"]));
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &teammate).await,
        ["home/chat", "own/chat"]
    );
    assert_eq!(
        relay
            .model_ids(
                "/admin/virtual-models?account_id=elsewhere",
                INTERNAL_SECRET
            )
            .await,
        [] as [&str; 0]
    );

    // A transfer names the account it takes from and the one it gives to.
    // There is no account either could mean when it is left out, so such a
    // transfer is refused and moves nothing.
    relay.register_for("elsewhere", "late/chat").await;
    for unnamed in [
        json!({"to_account_id": "team"}),
        json!({"from_account_id": "elsewhere"}),
        json!({"from_account_id": null, "to_account_id": "team"}),
        json!({"from_account_id": "elsewhere", "to_account_id": null}),
    ] {
        let (status, refused) = relay
            .admin(
                reqwest::Method::POST,
                "/admin/fleet/transfer",
                Some(unnamed.clone()),
            )
            .await;
        assert!(
            (400..500).contains(&status),
            "{unnamed} got {status}: {refused}"
        );
    }
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &stranger).await,
        ["late/chat"]
    );
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &teammate).await,
        ["home/chat", "own/chat"]
    );
    daemon.abort();
}

#[tokio::test]
async fn a_transfer_moves_an_accounts_virtual_models_and_routing_settings_and_leaves_it_neither() {
    let relay = Relay::start().await;
    let (_, old) = relay.key("old account", "old").await;
    let (_, new) = relay.key("new account", "new").await;
    let relay = &relay;
    // The routing settings an account has, as its own key reads them.
    let routing = |key: &str| {
        let key = key.to_string();
        async move {
            let (status, state) = relay
                .call(reqwest::Method::GET, "/v1/routing", Some(&key), None)
                .await;
            assert_eq!(status, 200, "{state}");
            state["config"].clone()
        }
    };

    // The old account registers a virtual model and saves routing settings
    // of its own. The new account has neither: no model, and the built-in
    // routing policy.
    let built_in = routing(&new).await;
    assert_eq!(built_in["default_policy"]["strategy"], "prefix_aware");
    assert_eq!(routing(&old).await, built_in);
    let (status, made) = relay
        .call(
            reqwest::Method::PUT,
            "/v1/virtual-models/own/chat",
            Some(&old),
            Some(json!({"type": "vllm", "source": "org/model"})),
        )
        .await;
    assert_eq!(status, 200, "{made}");
    let (status, saved) = relay
        .call(
            reqwest::Method::PUT,
            "/v1/routing",
            Some(&old),
            Some(json!({"config": {
                "default_policy": {"strategy": "round_robin", "prefix_ttl_secs": 60},
                "expose_debug_headers": true,
            }})),
        )
        .await;
    assert_eq!(status, 200, "{saved}");
    let own = routing(&old).await;
    assert_eq!(own["default_policy"]["strategy"], "round_robin");
    assert_eq!(own["default_policy"]["prefix_ttl_secs"], 60);
    assert_eq!(own["expose_debug_headers"], true);
    assert_eq!(routing(&new).await, built_in, "not the new account's yet");
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &new).await,
        [] as [&str; 0]
    );

    let (status, moved) = relay
        .admin(
            reqwest::Method::POST,
            "/admin/fleet/transfer",
            Some(json!({"from_account_id": "old", "to_account_id": "new"})),
        )
        .await;
    assert_eq!(status, 200, "{moved}");
    assert_eq!(moved["models_moved"], json!(["own/chat"]));

    // The new account has both, by its key and as the dashboard service
    // sees it.
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &new).await,
        ["own/chat"]
    );
    assert_eq!(relay.model_ids("/v1/models", &new).await, ["own/chat"]);
    assert_eq!(routing(&new).await, own);
    let (status, named) = relay
        .admin_for("new", reqwest::Method::GET, "/admin/routing", None)
        .await;
    assert_eq!(status, 200, "{named}");
    assert_eq!(named["config"], own);

    // The account they came from has neither any more: no model, and the
    // built-in routing policy again.
    for path in ["/v1/virtual-models", "/v1/models"] {
        assert_eq!(relay.model_ids(path, &old).await, [] as [&str; 0], "{path}");
    }
    assert_eq!(
        relay
            .model_ids("/admin/virtual-models?account_id=old", INTERNAL_SECRET)
            .await,
        [] as [&str; 0]
    );
    assert_eq!(routing(&old).await, built_in);
    let (status, named) = relay
        .admin_for("old", reqwest::Method::GET, "/admin/routing", None)
        .await;
    assert_eq!(status, 200, "{named}");
    assert_eq!(named["config"], built_in);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_key_from_before_accounts_brings_what_was_kept_under_it() {
    let relay = Relay::start().await;
    let (key_id, key) = relay.key_from_before_accounts("made before accounts").await;
    let (_, teammate) = relay.key("teammate", "team").await;

    // As a release before accounts left it: a model, a cloud key and
    // limits kept under the key's own ID.
    let legacy = key_id.clone();
    let spec = |id: &str| {
        serde_json::from_value(json!({"model_id": id, "type": "vllm", "source": "org/model"}))
            .expect("spec")
    };
    relay
        .fleet
        .put_model(&legacy, spec("own/chat"), true)
        .await
        .expect("model");
    relay
        .fleet
        .put_credential(
            &legacy,
            modelrelay_protocol::fleet_api::CredentialProvider::Runpod,
            serde_json::from_value(json!({"api_key": "rpa_0123456789abcdef"})).expect("input"),
        )
        .await
        .expect("credential");
    let mut limits = relay.fleet.settings(&legacy).await;
    limits.max_instances = 3;
    relay
        .fleet
        .put_settings(&legacy, limits)
        .await
        .expect("limits");
    // The upgrade changes nothing for the key: it reaches what it did,
    // and nobody else does.
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &key).await,
        ["own/chat"]
    );
    for (path, bearer) in [
        ("/v1/virtual-models", teammate.as_str()),
        ("/admin/virtual-models?account_id=team", INTERNAL_SECRET),
    ] {
        assert_eq!(relay.model_ids(path, bearer).await, [] as [&str; 0]);
    }

    // Put in an account, the key brings all of it.
    let path = format!("/admin/keys/{key_id}/account");
    let (status, joined) = relay
        .admin(
            reqwest::Method::PUT,
            &path,
            Some(json!({"account_id": "team"})),
        )
        .await;
    assert_eq!(status, 200, "{joined}");
    assert_eq!(joined["account_id"], "team");
    assert_eq!(joined["id"], key_id.as_str());
    assert_eq!(joined["moved"]["models_moved"], json!(["own/chat"]));
    assert_eq!(joined["moved"]["credentials_moved"], json!(["runpod"]));
    assert_eq!(joined["moved"]["settings_moved"], true);
    for member in [&key, &teammate] {
        assert_eq!(
            relay.model_ids("/v1/virtual-models", member).await,
            ["own/chat"]
        );
        let (_, limits) = relay
            .call(
                reqwest::Method::GET,
                "/v1/fleet/settings",
                Some(member),
                None,
            )
            .await;
        assert_eq!(limits["max_instances"], 3, "{limits}");
    }
    assert_eq!(
        relay
            .model_ids(
                &format!("/admin/virtual-models?account_id={key_id}"),
                INTERNAL_SECRET
            )
            .await,
        [] as [&str; 0],
        "nothing is left under the key"
    );

    // Putting it there again changes nothing.
    let (status, again) = relay
        .admin(
            reqwest::Method::PUT,
            &path,
            Some(json!({"account_id": "team"})),
        )
        .await;
    assert_eq!(status, 200, "{again}");
    assert!(again.get("moved").is_none(), "{again}");

    // Put in another account after that, it leaves the team's things
    // with the team.
    let (status, back) = relay
        .admin(
            reqwest::Method::PUT,
            &path,
            Some(json!({"account_id": "elsewhere"})),
        )
        .await;
    assert_eq!(status, 200, "{back}");
    assert_eq!(back["account_id"], "elsewhere", "{back}");
    assert!(back.get("moved").is_none(), "{back}");
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &key).await,
        [] as [&str; 0]
    );
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &teammate).await,
        ["own/chat"]
    );

    // What was kept under a key goes the same way to any account, and to
    // every key that account has already.
    let (second_id, second) = relay.key_from_before_accounts("another from before").await;
    relay
        .fleet
        .put_model(&second_id, spec("second/chat"), true)
        .await
        .expect("model");
    let (status, kept) = relay
        .admin(
            reqwest::Method::PUT,
            &format!("/admin/keys/{second_id}/account"),
            Some(json!({"account_id": "elsewhere"})),
        )
        .await;
    assert_eq!(status, 200, "{kept}");
    assert_eq!(kept["moved"]["models_moved"], json!(["second/chat"]));
    for (path, bearer) in [
        ("/v1/virtual-models", second.as_str()),
        ("/v1/virtual-models", key.as_str()),
        (
            "/admin/virtual-models?account_id=elsewhere",
            INTERNAL_SECRET,
        ),
    ] {
        assert_eq!(relay.model_ids(path, bearer).await, ["second/chat"]);
    }

    let (status, _) = relay
        .admin(
            reqwest::Method::PUT,
            "/admin/keys/00000000-0000-0000-0000-000000000000/account",
            Some(json!({"account_id": "team"})),
        )
        .await;
    assert_eq!(status, 404);
    let (status, _) = relay
        .admin(
            reqwest::Method::PUT,
            &path,
            Some(json!({"account_id": "not an id"})),
        )
        .await;
    assert_eq!(status, 400);

    // A key is never taken out of every account: one has to be named.
    for nowhere in [json!({}), json!({"account_id": null})] {
        let (status, refused) = relay
            .admin(reqwest::Method::PUT, &path, Some(nowhere))
            .await;
        assert_eq!(status, 400, "{refused}");
        assert_eq!(refused["error"]["type"], "account_required", "{refused}");
    }
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &key).await,
        ["second/chat"],
        "the key is still where it was"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn revoking_an_accounts_keys_keeps_what_it_registered_and_stops_renting() {
    let relay = Relay::start().await;
    let (first_id, first) = relay.key("laptop", "acme").await;
    let (second_id, second) = relay.key("server", "acme").await;
    // No account name is special: `relay` names an account like any other.
    let (home_id, home) = relay.key("home", "relay").await;
    let (old_id, _) = relay.key_from_before_accounts("made before accounts").await;
    for (key, model) in [(&first, "acme/chat"), (&home, "home/chat")] {
        let (status, made) = relay
            .call(
                reqwest::Method::PUT,
                &format!("/v1/virtual-models/{model}"),
                Some(key),
                Some(json!({"type": "vllm", "source": "org/model"})),
            )
            .await;
        assert_eq!(status, 200, "{made}");
    }
    let relay = &relay;
    let limits = |account: &'static str| async move {
        relay
            .admin_for(account, reqwest::Method::GET, "/admin/fleet/settings", None)
            .await
            .1
    };

    // One key of two: the account is as it was.
    let (status, _) = relay
        .admin(
            reqwest::Method::DELETE,
            &format!("/admin/keys/{first_id}"),
            None,
        )
        .await;
    assert_eq!(status, 204);
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &second).await,
        ["acme/chat"]
    );
    assert_eq!(limits("acme").await["enabled"], true);

    // The last one: what the account registered stays, and renting is off
    // until its owner turns it back on.
    let (status, _) = relay
        .admin(
            reqwest::Method::DELETE,
            &format!("/admin/keys/{second_id}"),
            None,
        )
        .await;
    assert_eq!(status, 204);
    assert_eq!(
        relay
            .model_ids("/admin/virtual-models?account_id=acme", INTERNAL_SECRET)
            .await,
        ["acme/chat"]
    );
    assert_eq!(limits("acme").await["enabled"], false);
    let (_, events) = relay
        .admin(
            reqwest::Method::GET,
            "/admin/fleet/events?account_id=acme",
            None,
        )
        .await;
    assert_eq!(events["data"][0]["kind"], "renting_off", "{events}");
    let (_, third) = relay.key("new laptop", "acme").await;
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &third).await,
        ["acme/chat"]
    );

    // No account is exempt. The one named `relay` has nothing but its
    // keys to act for it either: with its last one revoked, what it
    // registered stays and renting is off.
    assert_eq!(limits("relay").await["enabled"], true);
    let (status, _) = relay
        .admin(
            reqwest::Method::DELETE,
            &format!("/admin/keys/{home_id}"),
            None,
        )
        .await;
    assert_eq!(status, 204);
    assert_eq!(
        relay
            .model_ids("/admin/virtual-models?account_id=relay", INTERNAL_SECRET)
            .await,
        ["home/chat"]
    );
    assert_eq!(limits("relay").await["enabled"], false);

    // A key from a release before accounts is the one key of an account
    // like any other: what it registered is kept, and renting stops.
    let spec = serde_json::from_value(
        json!({"model_id": "old/chat", "type": "vllm", "source": "org/model"}),
    )
    .expect("spec");
    relay
        .fleet
        .put_model(&old_id, spec, true)
        .await
        .expect("model");
    let (status, _) = relay
        .admin(
            reqwest::Method::DELETE,
            &format!("/admin/keys/{old_id}"),
            None,
        )
        .await;
    assert_eq!(status, 204);
    assert_eq!(
        relay
            .model_ids(
                &format!("/admin/virtual-models?account_id={old_id}"),
                INTERNAL_SECRET
            )
            .await,
        ["old/chat"]
    );
    let (_, old_limits) = relay
        .admin(
            reqwest::Method::GET,
            &format!("/admin/fleet/settings?account_id={old_id}"),
            None,
        )
        .await;
    assert_eq!(old_limits["enabled"], false, "{old_limits}");
}

#[tokio::test]
async fn any_server_option_reaches_the_machine_that_serves_the_model() {
    let relay = Relay::start().await;
    let runpod = relay.runpod().await;

    // Arguments typed as on a command line, over several lines, with a file
    // for the option that takes one.
    let template = "{%- for m in messages %}\n{{ m['content'] }}\n{%- endfor %}";
    let (status, view) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::POST,
            "/admin/virtual-models",
            Some(json!({
                "model_id": "acme/agent",
                "type": "vllm",
                "source": "org/model",
                "args": "--enable-auto-tool-choice \\\n  --tool-call-parser hermes \\\n  \
                         --chat-template /tmp/mr-files/chat.jinja --stop 'two words' --port 8000",
                "env": {"VLLM_LOGGING_LEVEL": "DEBUG"},
                "files": {"chat.jinja": template},
                "scaling": {"min_instances": 1},
            })),
        )
        .await;
    assert_eq!(status, 201, "{view}");
    assert_eq!(
        view["args"],
        json!([
            "--enable-auto-tool-choice",
            "--tool-call-parser",
            "hermes",
            "--chat-template",
            "/tmp/mr-files/chat.jinja",
            "--stop",
            "two words",
            "--port",
            "8000"
        ])
    );
    assert_eq!(view["files"]["chat.jinja"], template);
    // The whole command, with the relay's own --port left to the owner's.
    let command = "vllm serve 'org/model' --served-model-name 'acme/agent' --host 127.0.0.1 \
                   --max-model-len auto --enable-auto-tool-choice --tool-call-parser hermes \
                   --chat-template /tmp/mr-files/chat.jinja --stop 'two words' --port 8000";
    assert_eq!(view["command"], command, "{view}");
    assert!(view.get("warnings").is_none(), "{view}");

    // The machine rented for it is told all of it.
    let (instance_id, token) = first_launch(&runpod).await;
    let (status, script) = relay
        .call(
            reqwest::Method::GET,
            &format!("/v1/fleet/bootstrap?instance={instance_id}"),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, 200);
    let script = script.as_str().expect("a script");
    assert!(script.contains(&format!("  exec {command}\n")), "{script}");
    assert!(script.contains("export VLLM_LOGGING_LEVEL='DEBUG'"));
    assert!(script.contains(
        "printf '%s' '{%- for m in messages %}\n{{ m['\\''content'\\''] }}\n{%- endfor %}' > '/tmp/mr-files/chat.jinja'"
    ));
}

#[tokio::test]
async fn options_the_relay_cannot_use_are_refused_or_warned_about() {
    let relay = Relay::start().await;

    // What cannot be read as a command line is refused in words, on POST
    // and PUT alike, and so is a value that is neither a line nor a list.
    for (method, path) in [
        (reqwest::Method::POST, "/admin/virtual-models"),
        (reqwest::Method::PUT, "/admin/virtual-models/acme/other"),
    ] {
        let (status, body) = relay
            .admin_for(
                ACCOUNT,
                method.clone(),
                path,
                Some(json!({
                    "model_id": "acme/other", "type": "vllm", "source": "org/model",
                    "args": "--stop 'two words",
                })),
            )
            .await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(
            body["error"]["message"],
            "the arguments open a ' quote and never close it"
        );
        let (status, body) = relay
            .admin_for(
                ACCOUNT,
                method,
                path,
                Some(json!({
                    "model_id": "acme/other", "type": "vllm", "source": "org/model", "args": 7,
                })),
            )
            .await;
        assert_eq!(status, 400, "{body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .expect("message")
                .contains("a list of arguments, or one string"),
            "{body}"
        );
    }
    let (status, body) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/virtual-models/acme/other",
            Some(json!({"type": "vllm", "source": "org/model", "files": {"../escape": "x"}})),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("message")
            .contains("not a valid file name"),
        "{body}"
    );

    // An argument that would hide the server from the relay is saved, and
    // warned about.
    let (status, view) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/virtual-models/acme/other",
            Some(json!({"type": "vllm", "source": "org/model", "args": ["--port", "9000"]})),
        )
        .await;
    assert_eq!(status, 200, "{view}");
    assert!(
        view["warnings"][0]
            .as_str()
            .expect("a warning")
            .contains("looks for the server on port 8000"),
        "{view}"
    );
}

#[tokio::test]
async fn bad_input_is_refused_with_a_reason() {
    let relay = Relay::start().await;
    let (status, body) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::POST,
            "/admin/virtual-models",
            Some(json!({"model_id": "m", "type": "vllm", "source": ""})),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("message")
            .contains("source")
    );

    relay.register("m").await;
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::POST,
            "/admin/virtual-models",
            Some(json!({"model_id": "m", "type": "vllm", "source": "org/model"})),
        )
        .await;
    assert_eq!(status, 409);
    let (status, body) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/virtual-models/m",
            Some(json!({"model_id": "other", "type": "vllm", "source": "org/model"})),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::DELETE,
            "/admin/virtual-models/nope",
            None,
        )
        .await;
    assert_eq!(status, 404);
    let (status, _) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/credentials/nope",
            Some(json!({"api_key": "x"})),
        )
        .await;
    assert_eq!(status, 404);

    // A key is never echoed.
    let (status, saved) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::PUT,
            "/admin/fleet/credentials/vast",
            Some(json!({"api_key": "vast_SECRETSECRET9876"})),
        )
        .await;
    assert_eq!(status, 200);
    assert!(!saved.to_string().contains("SECRETSECRET"), "{saved}");
    let (_, listed) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::GET,
            "/admin/fleet/credentials",
            None,
        )
        .await;
    assert!(!listed.to_string().contains("SECRETSECRET"), "{listed}");
    let (status, offers) = relay
        .admin_for(
            ACCOUNT,
            reqwest::Method::POST,
            "/admin/fleet/offers",
            Some(json!({"min_vram_gb": 16})),
        )
        .await;
    assert_eq!(status, 200, "{offers}");
}

#[tokio::test]
async fn a_relay_without_durable_state_registers_models_and_rents_nothing() {
    let relay = Relay::start_with(true).await;
    let runpod = relay.runpod().await;
    relay.register("acme/chat").await;
    let (_, view) = relay
        .admin_for(ACCOUNT, reqwest::Method::GET, "/admin/virtual-models", None)
        .await;
    assert_eq!(view["fleet"]["enabled"], false, "{view}");
    assert!(
        view["fleet"]["reason"]
            .as_str()
            .expect("reason")
            .contains("MODELRELAY_FLEET_STATE")
    );
    let (status, body) = relay
        .call(
            reqwest::Method::POST,
            "/v1/chat/completions",
            Some(&relay.key),
            Some(json!({"model": "acme/chat", "messages": []})),
        )
        .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(runpod.launches().len(), 0);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn multi_lora_virtual_model_serves_all_adapters_from_one_gpu_and_supports_warm_leases() {
    let relay = Relay::start().await;
    let runpod = relay.runpod().await;
    runpod.set_offers(vec![runpod.offer("h100-1", "H100", 80, 2.5)]);

    // Register one vLLM virtual model with two LoRA adapters.
    let (status, registered) = relay
        .call(
            reqwest::Method::PUT,
            "/v1/virtual-models/aex-studio-inkling",
            Some(&relay.key),
            Some(json!({
                "type": "vllm",
                "source": "thinkingmachines/Inkling-2-Mini",
                "lora_modules": {
                    "aex-director-v3": "org/director-lora",
                    "aex-scene-craft-v5": "org/scene-craft-lora"
                },
                "constraints": { "min_vram_gb": 80 },
                "scaling": { "min_instances": 0, "max_instances": 1 }
            })),
        )
        .await;
    assert_eq!(status, 200, "{registered}");

    // Another virtual model cannot hijack an adapter ID already served by the bundle.
    let (status, conflict) = relay
        .call(
            reqwest::Method::PUT,
            "/v1/virtual-models/aex-director-v3",
            Some(&relay.key),
            Some(json!({
                "type": "vllm",
                "source": "org/other"
            })),
        )
        .await;
    assert_eq!(status, 409, "{conflict}");

    // GET /v1/models lists the base + every LoRA adapter as cold virtual models.
    let listed = relay.model_ids("/v1/models", &relay.key).await;
    assert!(
        listed.iter().any(|id| id == "aex-studio-inkling"),
        "{listed:?}"
    );
    assert!(
        listed.iter().any(|id| id == "aex-director-v3"),
        "{listed:?}"
    );
    assert!(
        listed.iter().any(|id| id == "aex-scene-craft-v5"),
        "{listed:?}"
    );

    // A Warm Lease referencing a LoRA adapter resolves to the owning virtual model
    // and pre-warms ONE GPU immediately without any inference request queued.
    let (status, lease) = relay
        .call(
            reqwest::Method::POST,
            "/v1/fleet/leases",
            Some(&relay.key),
            Some(json!({
                "lease_id": "aex-session-test",
                "models": ["aex-director-v3", "aex-scene-craft-v5", "nonexistent-external"],
                "ttl_secs": 600,
                "reason": "test film production"
            })),
        )
        .await;
    assert_eq!(status, 200, "{lease}");
    assert_eq!(lease["lease_id"], "aex-session-test");
    assert_eq!(lease["models"], json!(["aex-studio-inkling"]));
    assert_eq!(lease["unresolved_models"], json!(["nonexistent-external"]));

    let (status, leases) = relay
        .call(
            reqwest::Method::GET,
            "/v1/fleet/leases",
            Some(&relay.key),
            None,
        )
        .await;
    assert_eq!(status, 200, "{leases}");
    assert_eq!(leases["data"].as_array().map(Vec::len), Some(1));

    // Workload snapshot exposes the active warm lease for the agentic manager.
    let (status, snap) = relay
        .call(
            reqwest::Method::GET,
            "/v1/workload/snapshot",
            Some(&relay.key),
            None,
        )
        .await;
    assert_eq!(status, 200, "{snap}");
    assert_eq!(snap["warm_leases"].as_array().map(Vec::len), Some(1));

    // Wait for the pre-warm launch driven purely by the warm lease.
    let (_instance_id, token) = first_launch(&runpod).await;
    assert_eq!(runpod.launches().len(), 1);

    let backend = spawn_backend().await;
    let daemon = tokio::spawn(worker(&relay, backend, &token, &["*"]).run());

    // Both LoRA adapters are immediately served by the single managed worker.
    for target_model in ["aex-director-v3", "aex-scene-craft-v5"] {
        let resp = timeout(
            Duration::from_secs(30),
            relay
                .http
                .post(relay.url("/v1/chat/completions"))
                .bearer_auth(&relay.key)
                .json(&json!({
                    "model": target_model,
                    "messages": [{"role": "user", "content": "hi"}]
                }))
                .send(),
        )
        .await
        .expect("served by shared worker")
        .expect("http ok");
        assert_eq!(resp.status().as_u16(), 200, "model={target_model}");
    }
    assert_eq!(
        runpod.launches().len(),
        1,
        "requests to multiple LoRAs must reuse the single shared GPU"
    );

    // Releasing the lease succeeds and removes it from active leases.
    let (status, _) = relay
        .call(
            reqwest::Method::DELETE,
            "/v1/fleet/leases/aex-session-test",
            Some(&relay.key),
            None,
        )
        .await;
    assert_eq!(status, 204);
    let (_, after) = relay
        .call(
            reqwest::Method::GET,
            "/v1/fleet/leases",
            Some(&relay.key),
            None,
        )
        .await;
    assert_eq!(after["data"].as_array().map(Vec::len), Some(0));

    daemon.abort();
}
