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
    keys: Arc<InMemoryApiKeyStore>,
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
        tokio::spawn(fleet.run(std::future::pending()));

        Self {
            addr,
            clouds,
            keys,
            http: reqwest::Client::new(),
        }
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

    /// Stores a `RunPod` key in the shared scope and offers one machine.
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
async fn managing_the_fleet_takes_the_admin_token_or_an_api_key_scoped_to_itself() {
    let relay = Relay::start_with(false, true).await;
    relay.register("shared/model").await;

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

    // An API key manages its own scope through /v1, and only that.
    let (key_id, key) = {
        let created = relay
            .keys
            .create_key("tenant".to_string())
            .await
            .expect("key");
        (created.0.id, created.1)
    };
    let (status, mine) = relay
        .call(reqwest::Method::GET, "/v1/virtual-models", Some(&key), None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        mine["data"],
        json!([]),
        "the shared scope's model is not the tenant's"
    );
    let (status, created) = relay
        .call(
            reqwest::Method::PUT,
            "/v1/virtual-models/tenant/model",
            Some(&key),
            Some(json!({"type": "llama_cpp", "source": "org/model-GGUF:Q4_K_M"})),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    assert_eq!(created["owner_scope"], key_id.as_str());
    let (status, _) = relay
        .call(
            reqwest::Method::GET,
            "/admin/virtual-models",
            Some(&key),
            None,
        )
        .await;
    assert_eq!(status, 403);
    let (status, _) = relay
        .call(
            reqwest::Method::GET,
            "/v1/virtual-models?scope=all",
            Some(&key),
            None,
        )
        .await;
    assert_eq!(status, 200);

    // The admin sees one scope at a time, or all of them.
    let count = |body: &Value| body["data"].as_array().map_or(0, Vec::len);
    let (_, shared) = relay
        .admin(reqwest::Method::GET, "/v1/virtual-models", None)
        .await;
    assert_eq!(count(&shared), 1);
    let (_, all) = relay
        .admin(
            reqwest::Method::GET,
            "/admin/virtual-models?scope=all",
            None,
        )
        .await;
    assert_eq!(count(&all), 2);
    let (_, tenant) = relay
        .admin(
            reqwest::Method::GET,
            &format!("/admin/virtual-models?owner_key_id={key_id}"),
            None,
        )
        .await;
    assert_eq!(count(&tenant), 1);
    assert_eq!(tenant["data"][0]["model_id"], "tenant/model");

    // The tenant's model is listed to the tenant, not to other keys.
    let other = relay
        .keys
        .create_key("other".to_string())
        .await
        .expect("key")
        .1;
    let ids = |body: &Value| {
        body["data"]
            .as_array()
            .expect("data")
            .iter()
            .map(|model| model["id"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>()
    };
    let (_, seen) = relay
        .call(reqwest::Method::GET, "/v1/models", Some(&key), None)
        .await;
    assert!(ids(&seen).contains(&"tenant/model".to_string()), "{seen}");
    let (_, seen) = relay
        .call(reqwest::Method::GET, "/v1/models", Some(&other), None)
        .await;
    assert!(!ids(&seen).contains(&"tenant/model".to_string()), "{seen}");
    assert!(ids(&seen).contains(&"shared/model".to_string()), "{seen}");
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
