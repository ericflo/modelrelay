//! Virtual models through the relay's own HTTP and WebSocket surface, with
//! an in-memory GPU cloud standing in for the real ones and a real worker
//! daemon standing in for the rented machine.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::{Json, Router, routing::post};
use modelrelay_fleet::cloud::mock::{MockCloud, MockConnector};
use modelrelay_fleet::{Fleet, FleetConfig, MemoryFleetStore, SecretBox};
use modelrelay_protocol::fleet_api::CloudKind;
use modelrelay_server::{
    ApiKeyStore, CoreRelay, FleetHttpOptions, InMemoryApiKeyStore, ProxyHttpApp, ProxyServerCore,
    WorkerSocketApp, WorkerSocketProviderConfig,
};
use modelrelay_worker::{WorkerDaemon, WorkerDaemonConfig};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};

const ADMIN: &str = "admin-token";

struct Relay {
    addr: SocketAddr,
    clouds: MockConnector,
    fleet: Arc<Fleet>,
    http: reqwest::Client,
}

impl Relay {
    async fn start() -> Self {
        Self::start_with(false, false).await
    }

    async fn start_with(ephemeral: bool, require_api_keys: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let core = Arc::new(Mutex::new(ProxyServerCore::new()));
        let clouds = MockConnector::new();
        let keys = Arc::new(InMemoryApiKeyStore::new());
        let fleet = Fleet::open(
            FleetConfig {
                public_url: Some(format!("http://{addr}")),
                ephemeral,
                tick: Duration::from_millis(40),
                listing_secs: 0,
                ..FleetConfig::default()
            },
            Arc::new(MemoryFleetStore::new()),
            Arc::new(clouds.clone()),
            SecretBox::new(Some("test passphrase")),
            Arc::new(CoreRelay::new(Arc::clone(&core))),
        )
        .await
        .expect("fleet");
        core.lock().await.set_demand_notifier(fleet.waker());

        let worker_socket_app = WorkerSocketApp::new(Arc::clone(&core))
            .with_provider("local", WorkerSocketProviderConfig::enabled("top-secret"))
            .with_api_key_store(Arc::clone(&keys) as Arc<dyn ApiKeyStore>);
        let app = ProxyHttpApp::new(Arc::clone(&core))
            .with_models_provider("local")
            .with_worker_socket_app(worker_socket_app)
            .with_admin_token(Some(ADMIN.to_string()))
            .with_api_key_store(Arc::clone(&keys) as Arc<dyn ApiKeyStore>)
            .with_require_api_keys(require_api_keys)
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
        }
    }

    /// Makes an API key through the admin API, in `account` or, with none,
    /// in the relay's own, which is named `relay`. Returns its ID and the
    /// key itself.
    async fn key(&self, name: &str, account: Option<&str>) -> (String, String) {
        let account = account.unwrap_or("relay");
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
        let (id, key) = self.key(name, Some("about-to-be-its-own")).await;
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

    async fn admin(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        self.call(method, path, Some(ADMIN), body).await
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

    /// Stores a `RunPod` key for the relay's own account and offers one machine.
    async fn runpod(&self) -> MockCloud {
        let (status, saved) = self
            .admin(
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

    async fn register(&self, model_id: &str) {
        let (status, body) = self
            .admin(
                reqwest::Method::POST,
                "/admin/virtual-models",
                Some(json!({"model_id": model_id, "type": "vllm", "source": "org/model"})),
            )
            .await;
        assert_eq!(status, 201, "{body}");
    }
}

/// What the stage-1 script of the first rental carries: the instance's ID
/// and its join token.
async fn first_launch(cloud: &MockCloud) -> (String, String) {
    let launch = timeout(Duration::from_secs(30), async {
        loop {
            if let Some((_, launch)) = cloud.launches().into_iter().next() {
                return launch;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("an instance is rented");
    let field = |name: &str| {
        launch
            .script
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
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            Json(json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "model": body["model"],
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello from the GPU"}}],
            }))
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve backend");
    });
    addr
}

/// A machine of someone's own, as it joins the relay with the relay's worker
/// secret or with an API key.
fn own_worker(relay: &Relay, backend: SocketAddr, secret: &str, models: &[&str]) -> WorkerDaemon {
    WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{}", relay.addr),
        provider: "local".to_string(),
        worker_secret: secret.to_string(),
        worker_name: "own".to_string(),
        models: models.iter().map(ToString::to_string).collect(),
        max_concurrent: 4,
        backend_base_url: format!("http://{backend}"),
        endpoint_prefixes: vec![],
    })
}

fn worker(relay: &Relay, backend: SocketAddr, secret: &str, models: &[&str]) -> WorkerDaemon {
    WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{}", relay.addr),
        provider: "some-other-provider".to_string(),
        worker_secret: secret.to_string(),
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
#[allow(clippy::too_many_lines)]
async fn a_request_for_a_cold_virtual_model_boots_an_instance_and_is_answered() {
    let relay = Relay::start().await;
    let runpod = relay.runpod().await;
    relay.register("acme/chat").await;

    // Listed before anything serves it, and nothing is rented yet.
    let (_, models) = relay
        .call(reqwest::Method::GET, "/v1/models", None, None)
        .await;
    assert_eq!(models["data"][0]["id"], "acme/chat");
    sleep(Duration::from_millis(200)).await;
    assert_eq!(runpod.launches().len(), 0);

    // A probe for metadata does not start a machine.
    let (status, probe) = relay
        .call(reqwest::Method::GET, "/props?model=acme/chat", None, None)
        .await;
    assert_eq!(status, 503, "{probe}");
    sleep(Duration::from_millis(200)).await;
    assert_eq!(runpod.launches().len(), 0);

    // The request waits while the machine boots.
    let client = relay.http.clone();
    let url = relay.url("/v1/chat/completions");
    let answer = tokio::spawn(async move {
        let response = client
            .post(url)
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
        .admin(
            reqwest::Method::GET,
            "/admin/virtual-models/acme/chat",
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(view["status"]["state"], "starting", "{view}");
    assert_eq!(view["status"]["queued_requests"], 1, "{view}");

    // The machine fetches its script, with its token and nothing else.
    let bootstrap = format!("/v1/fleet/bootstrap?instance={instance_id}");
    let (status, script) = relay
        .call(reqwest::Method::GET, &bootstrap, Some(&token), None)
        .await;
    assert_eq!(status, 200);
    let script = script.as_str().expect("a script");
    assert!(script.contains("vllm serve 'org/model' --served-model-name 'acme/chat'"));
    for wrong in [None, Some("top-secret"), Some(ADMIN), Some("mrj_guess")] {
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
        .admin(reqwest::Method::GET, "/admin/fleet/instances", None)
        .await;
    assert_eq!(instances["data"][0]["state"], "booting", "{instances}");
    assert_eq!(instances["data"][0]["phase"], "loading");
    assert_eq!(instances["data"][0]["detail"], "50% of the weights");

    // Its worker connects with the join token. Whatever it claims to serve,
    // it serves the instance's model.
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
    eventually("the instance is ready", || async {
        let (_, view) = relay
            .admin(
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
            None,
            Some(json!({"model": "acme/chat", "messages": []})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(runpod.launches().len(), 1);

    // Deleting the model gives the machine back and drops its worker.
    let (status, _) = relay
        .admin(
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
        .admin(reqwest::Method::GET, "/admin/fleet/spend", None)
        .await;
    assert_eq!(spend["total_launches"], 1, "{spend}");
    let (_, events) = relay
        .admin(reqwest::Method::GET, "/admin/fleet/events", None)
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
            None,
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
            None,
            Some(json!({"model": "acme/chat", "messages": [], "stream": true})),
        )
        .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], "virtual_model_unavailable");

    // A model nobody registered is an ordinary request: it queues and times
    // out as before.
    let (_, view) = relay
        .admin(reqwest::Method::GET, "/admin/virtual-models", None)
        .await;
    assert_eq!(view["data"][0]["status"]["state"], "blocked", "{view}");
    assert_eq!(view["fleet"]["enabled"], true);
}

#[tokio::test]
async fn a_request_waiting_when_its_model_becomes_unstartable_is_refused() {
    let relay = Relay::start().await;
    let runpod = relay.runpod().await;
    relay.register("acme/chat").await;

    let client = relay.http.clone();
    let url = relay.url("/v1/chat/completions");
    let answer = tokio::spawn(async move {
        let response = client
            .post(url)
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
        .admin(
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
    let relay = Relay::start_with(false, true).await;

    // No credentials, or a worker secret: nothing.
    for bearer in [None, Some("top-secret"), Some("mr_not_a_key")] {
        for path in [
            "/v1/virtual-models",
            "/v1/fleet/credentials",
            "/v1/fleet/instances",
        ] {
            let (status, _) = relay.call(reqwest::Method::GET, path, bearer, None).await;
            assert_eq!(status, 401, "{bearer:?} on {path}");
        }
        let (status, _) = relay
            .call(reqwest::Method::GET, "/admin/virtual-models", bearer, None)
            .await;
        assert_eq!(status, 403, "{bearer:?} on /admin");
    }

    let (_, first) = relay.key("laptop", Some("acme")).await;
    let (_, second) = relay.key("server", Some("acme")).await;
    let (_, other) = relay.key("someone else", Some("globex")).await;
    // A key made in no account belongs to the relay's own.
    let (_, home) = relay.key("on the relay", None).await;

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

    // No other account finds any of it, by any road: not another named
    // account, and not the relay's own.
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
        let (status, _) = relay
            .call(
                reqwest::Method::GET,
                "/admin/virtual-models",
                Some(stranger),
                None,
            )
            .await;
        assert_eq!(status, 403);
    }

    // The relay is an account itself: its admin token and the keys that
    // were put in no other account act for it, and it is as closed to the
    // others as they are to each other.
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
    relay.register("home/second").await;
    for (path, bearer) in [
        ("/v1/virtual-models", home.as_str()),
        ("/admin/virtual-models", ADMIN),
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

    // The admin acts on another account by naming it.
    let spec = json!({"model_id": "acme/second", "type": "vllm", "source": "org/model"});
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
            .model_ids("/admin/virtual-models?scope=all", ADMIN)
            .await,
        ["acme/chat", "acme/second", "home/chat", "home/second"]
    );
    // The name the parameter had before accounts still works.
    assert_eq!(
        relay
            .model_ids("/admin/virtual-models?owner_key_id=acme", ADMIN)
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

    // The accounts, as the admin lists them: the relay's own first.
    let (status, listed) = relay
        .admin(reqwest::Method::GET, "/admin/accounts", None)
        .await;
    assert_eq!(status, 200, "{listed}");
    let accounts = listed["accounts"].as_array().expect("accounts");
    assert_eq!(accounts.len(), 3, "{listed}");
    assert_eq!(accounts[0]["account_id"], "relay", "{listed}");
    assert_eq!(accounts[0]["virtual_models"], 2, "{listed}");
    assert_eq!(accounts[0]["keys"][0]["name"], "on the relay", "{listed}");
    let acme = accounts
        .iter()
        .find(|account| account["account_id"] == "acme")
        .expect("acme");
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

    // And so is a key that names no account: nothing lands in one by
    // default, the relay's own included.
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
    let relay = Relay::start_with(false, true).await;
    let (laptop_id, laptop) = relay.key("laptop", Some("acme")).await;
    let (_, server) = relay.key("server", Some("acme")).await;
    let (_, other) = relay.key("someone else", Some("globex")).await;
    let (_, home) = relay.key("on the relay", None).await;
    let backend = spawn_backend().await;

    // One machine joins with the relay's worker secret, one with a key of
    // the account acme.
    let relays = tokio::spawn(own_worker(&relay, backend, "top-secret", &["home-model"]).run());
    let acmes = tokio::spawn(own_worker(&relay, backend, &laptop, &["acme-model"]).run());
    eventually("both workers have joined", || async {
        let joined = relay.model_ids("/v1/models", &home).await == ["home-model"]
            && relay.model_ids("/v1/models", &laptop).await == ["acme-model"];
        joined.then_some(())
    })
    .await;

    // Every key of acme reaches acme's worker. Nobody else does, and acme
    // does not reach the relay's own: no worker is shared.
    assert_eq!(relay.model_ids("/v1/models", &server).await, ["acme-model"]);
    assert_eq!(relay.model_ids("/v1/models", &other).await, [] as [&str; 0]);
    assert_eq!(relay.model_ids("/v1/models", &home).await, ["home-model"]);
    assert_eq!(ask(&relay, Some(&server), "acme-model").await, 200);
    assert_eq!(ask(&relay, Some(&home), "home-model").await, 200);

    // The admin sees whose each worker is, and can ask for one account's.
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
    assert_eq!(owners, ["acme", "relay"], "{all}");
    for (account, workers) in [("acme", 1), ("globex", 0), ("relay", 1)] {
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
    relays.abort();
    acmes.abort();
}

#[tokio::test]
async fn a_relay_that_asks_for_no_api_key_is_one_account() {
    let relay = Relay::start().await;
    let (_, placed) = relay.key("in an account", Some("acme")).await;
    let (_, home) = relay.key("on the relay", None).await;
    let backend = spawn_backend().await;
    let daemon = tokio::spawn(own_worker(&relay, backend, "top-secret", &["home-model"]).run());
    relay.register("home/chat").await;

    // Whoever does not say who they are is the relay's own account, as is
    // a key that was put in no other.
    let relay = &relay;
    let listed = |bearer: Option<String>| async move {
        let (status, body) = relay
            .call(reqwest::Method::GET, "/v1/models", bearer.as_deref(), None)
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
        (listed(None).await == ["home-model", "home/chat"]).then_some(())
    })
    .await;
    assert_eq!(
        listed(Some(home.clone())).await,
        ["home-model", "home/chat"]
    );
    assert_eq!(ask(relay, None, "home-model").await, 200);
    assert_eq!(ask(relay, Some("sk-anything"), "home-model").await, 200);

    // A key of another account still sees only that account's.
    assert_eq!(listed(Some(placed)).await, [] as [&str; 0]);
    daemon.abort();
}

#[tokio::test]
async fn a_request_reaches_its_own_accounts_virtual_models_and_no_others() {
    let model = |blocked: Option<&str>| modelrelay_server::OnDemandModel {
        queue_timeout: Duration::from_secs(60),
        blocked: blocked.map(str::to_string),
        listed: true,
    };
    let mut core = ProxyServerCore::new();
    let _ = core.set_on_demand_models(
        [
            ((Some("acme".to_string()), "chat".to_string()), model(None)),
            ((None, "home".to_string()), model(None)),
        ]
        .into(),
    );
    assert!(core.on_demand_admission(Some("acme"), "chat").is_some());
    assert!(core.on_demand_admission(Some("globex"), "chat").is_none());
    // The relay's own account is an account like the others: its models
    // are its alone, and it reaches no other's.
    assert!(core.on_demand_admission(None, "home").is_some());
    assert!(core.on_demand_admission(Some("acme"), "home").is_none());
    assert!(core.on_demand_admission(None, "chat").is_none());
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn what_an_account_holds_can_be_handed_to_another_and_its_machines_keep_serving() {
    let relay = Relay::start_with(false, true).await;
    let (_, old) = relay.key("old account", Some("old")).await;
    let (_, teammate) = relay.key("teammate", Some("team")).await;
    let (_, stranger) = relay.key("stranger", Some("elsewhere")).await;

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

    // Only the admin moves things between accounts.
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

    // The relay's own account hands over what it holds the same way.
    relay.register("home/chat").await;
    let (status, moved) = relay
        .admin(
            reqwest::Method::POST,
            "/admin/fleet/transfer",
            Some(json!({"to_account_id": "team"})),
        )
        .await;
    assert_eq!(status, 200, "{moved}");
    assert_eq!(moved["models_moved"], json!(["home/chat"]));
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &teammate).await,
        ["home/chat", "own/chat"]
    );
    assert_eq!(
        relay.model_ids("/admin/virtual-models", ADMIN).await,
        [] as [&str; 0]
    );
    daemon.abort();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_key_from_before_accounts_brings_what_was_kept_under_it() {
    let relay = Relay::start_with(false, true).await;
    let (key_id, key) = relay.key_from_before_accounts("made before accounts").await;
    let (_, teammate) = relay.key("teammate", Some("team")).await;

    // As a release before accounts left it: a model, a cloud key and
    // limits kept under the key's own ID.
    let legacy = Some(key_id.clone());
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
        ("/admin/virtual-models", ADMIN),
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
            .model_ids(&format!("/admin/virtual-models?account_id={key_id}"), ADMIN)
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

    // Back in the relay's own account, it leaves the team's things with
    // the team.
    let (status, back) = relay
        .admin(
            reqwest::Method::PUT,
            &path,
            Some(json!({"account_id": "relay"})),
        )
        .await;
    assert_eq!(status, 200, "{back}");
    assert_eq!(back["account_id"], "relay", "{back}");
    assert!(back.get("moved").is_none(), "{back}");
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &key).await,
        [] as [&str; 0]
    );
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &teammate).await,
        ["own/chat"]
    );

    // What was kept under a key can go to the relay's own account too.
    let (second_id, second) = relay.key_from_before_accounts("another from before").await;
    relay
        .fleet
        .put_model(&Some(second_id.clone()), spec("second/chat"), true)
        .await
        .expect("model");
    let (status, kept) = relay
        .admin(
            reqwest::Method::PUT,
            &format!("/admin/keys/{second_id}/account"),
            Some(json!({"account_id": "relay"})),
        )
        .await;
    assert_eq!(status, 200, "{kept}");
    assert_eq!(kept["moved"]["models_moved"], json!(["second/chat"]));
    for (path, bearer) in [
        ("/v1/virtual-models", second.as_str()),
        ("/v1/virtual-models", key.as_str()),
        ("/admin/virtual-models", ADMIN),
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
    let relay = Relay::start_with(false, true).await;
    let (first_id, first) = relay.key("laptop", Some("acme")).await;
    let (second_id, second) = relay.key("server", Some("acme")).await;
    let (home_id, home) = relay.key("on the relay", None).await;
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
            .admin(
                reqwest::Method::GET,
                &format!("/admin/fleet/settings{account}"),
                None,
            )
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
    assert_eq!(limits("?account_id=acme").await["enabled"], true);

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
            .model_ids("/admin/virtual-models?account_id=acme", ADMIN)
            .await,
        ["acme/chat"]
    );
    assert_eq!(limits("?account_id=acme").await["enabled"], false);
    let (_, events) = relay
        .admin(
            reqwest::Method::GET,
            "/admin/fleet/events?account_id=acme",
            None,
        )
        .await;
    assert_eq!(events["data"][0]["kind"], "renting_off", "{events}");
    let (_, third) = relay.key("new laptop", Some("acme")).await;
    assert_eq!(
        relay.model_ids("/v1/virtual-models", &third).await,
        ["acme/chat"]
    );

    // The relay's own account always has its admin token: revoking its
    // last key changes nothing about it.
    let (status, _) = relay
        .admin(
            reqwest::Method::DELETE,
            &format!("/admin/keys/{home_id}"),
            None,
        )
        .await;
    assert_eq!(status, 204);
    assert_eq!(
        relay.model_ids("/admin/virtual-models", ADMIN).await,
        ["home/chat"]
    );
    assert_eq!(limits("").await["enabled"], true);

    // A key from a release before accounts is the one key of an account
    // like any other: what it registered is kept, and renting stops.
    let spec = serde_json::from_value(
        json!({"model_id": "old/chat", "type": "vllm", "source": "org/model"}),
    )
    .expect("spec");
    relay
        .fleet
        .put_model(&Some(old_id.clone()), spec, true)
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
            .model_ids(&format!("/admin/virtual-models?account_id={old_id}"), ADMIN)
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
        .admin(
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
            .admin(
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
            .admin(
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
        .admin(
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
        .admin(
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
        .admin(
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
        .admin(
            reqwest::Method::POST,
            "/admin/virtual-models",
            Some(json!({"model_id": "m", "type": "vllm", "source": "org/model"})),
        )
        .await;
    assert_eq!(status, 409);
    let (status, body) = relay
        .admin(
            reqwest::Method::PUT,
            "/admin/virtual-models/m",
            Some(json!({"model_id": "other", "type": "vllm", "source": "org/model"})),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    let (status, _) = relay
        .admin(reqwest::Method::DELETE, "/admin/virtual-models/nope", None)
        .await;
    assert_eq!(status, 404);
    let (status, _) = relay
        .admin(
            reqwest::Method::PUT,
            "/admin/fleet/credentials/nope",
            Some(json!({"api_key": "x"})),
        )
        .await;
    assert_eq!(status, 404);

    // A key is never echoed.
    let (status, saved) = relay
        .admin(
            reqwest::Method::PUT,
            "/admin/fleet/credentials/vast",
            Some(json!({"api_key": "vast_SECRETSECRET9876"})),
        )
        .await;
    assert_eq!(status, 200);
    assert!(!saved.to_string().contains("SECRETSECRET"), "{saved}");
    let (_, listed) = relay
        .admin(reqwest::Method::GET, "/admin/fleet/credentials", None)
        .await;
    assert!(!listed.to_string().contains("SECRETSECRET"), "{listed}");
    let (status, offers) = relay
        .admin(
            reqwest::Method::POST,
            "/admin/fleet/offers",
            Some(json!({"min_vram_gb": 16})),
        )
        .await;
    assert_eq!(status, 200, "{offers}");
}

#[tokio::test]
async fn a_relay_without_durable_state_registers_models_and_rents_nothing() {
    let relay = Relay::start_with(true, false).await;
    let runpod = relay.runpod().await;
    relay.register("acme/chat").await;
    let (_, view) = relay
        .admin(reqwest::Method::GET, "/admin/virtual-models", None)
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
            None,
            Some(json!({"model": "acme/chat", "messages": []})),
        )
        .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(runpod.launches().len(), 0);
}
