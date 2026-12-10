//! A relay with virtual models and a pretend GPU cloud, for trying the API
//! without renting anything.
//!
//! ```text
//! cargo run -p modelrelay-server --example fleet_demo
//! ```
//!
//! It listens on `127.0.0.1:8089`. Everything on it belongs to one account,
//! `demo`: at start-up it makes an API key of that account and prints it.
//! Two cloud keys are already stored for the account, three virtual models
//! are registered, and two weeks of made-up launch history are loaded.
//! Machines "rented" here are simulated in this process: each one boots for
//! a few seconds, then connects a real worker to a tiny chat backend. Ask
//! for a model, with the key it printed, to watch one start:
//!
//! ```text
//! curl http://127.0.0.1:8089/v1/chat/completions \
//!   -H 'Authorization: Bearer <the key it printed>' \
//!   -H 'Content-Type: application/json' \
//!   -d '{"model":"acme/chat","messages":[{"role":"user","content":"hi"}]}'
//! ```
//!
//! The same key reads and changes what the account holds, under
//! `/v1/virtual-models` and `/v1/fleet/*`. `/admin/*` answers to the internal
//! secret `demo`, as it would to a dashboard service, and each call there
//! names the account with `?account_id=demo`.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{Json, Router, routing::post};
use modelrelay_fleet::cloud::mock::{MockCloud, MockConnector};
use modelrelay_fleet::{
    Fleet, FleetConfig, FleetStore, MemoryFleetStore, RecordKind, Report, SecretBox,
};
use modelrelay_protocol::fleet_api::{CloudKind, CredentialInput, VirtualModelSpec};
use modelrelay_server::{
    ApiKeyStore, CoreRelay, FleetHttpOptions, InMemoryApiKeyStore, ProxyHttpApp, ProxyServerCore,
    WorkerSocketApp,
};
use modelrelay_worker::{WorkerDaemon, WorkerDaemonConfig};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::time::sleep;
use tower_http::cors::CorsLayer;

const LISTEN: &str = "127.0.0.1:8089";
/// The one account of the demo. Everything on the relay belongs to it.
const ACCOUNT: &str = "demo";
/// What `/admin/*` answers to, as a dashboard service would present it.
const INTERNAL_SECRET: &str = "demo";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Two weeks of launches that never happened, so the spend view has
/// something to show.
async fn seed_history(store: &MemoryFleetStore) {
    let machines = [
        ("acme/chat", "vllm", "runpod", "RTX 4090", 24, 0.69, "US-TX"),
        ("acme/chat", "vllm", "vast", "RTX 3090", 24, 0.24, "PL"),
        (
            "acme/embed",
            "dockerfile",
            "vast",
            "RTX 3060",
            12,
            0.09,
            "CA",
        ),
        (
            "acme/coder-gguf",
            "llama_cpp",
            "runpod",
            "RTX A5000",
            24,
            0.36,
            "EU-RO",
        ),
    ];
    let day = 86_400;
    let start = now() - 13 * day;
    for n in 0..34_u64 {
        let (model, runtime, cloud, gpu, vram, hourly, region) = machines[(n % 4) as usize];
        let created = start + (n * 9 * 3600) + (n % 5) * 1700;
        let ran = 1500 + (n * 2711) % 14_000;
        let failed = n % 11 == 7;
        let ended = created + if failed { 420 } else { ran };
        if ended >= now() {
            continue;
        }
        let id = format!("{n:012x}");
        let record = json!({
            "id": id,
            "owner": ACCOUNT,
            "model_id": model,
            "runtime": runtime,
            "fingerprint": "demo",
            "name": format!("mr-demo0000-{id}"),
            "token_hash": format!("seed-{id}"),
            "cloud": cloud,
            "cloud_instance_id": format!("{cloud}-seed-{n}"),
            "state": "terminated",
            "gpu": gpu,
            "gpu_count": 1,
            "vram_gb": vram,
            "region": region,
            "hourly_usd": hourly,
            "created_at": created,
            "rented_at": created + 20,
            "ready_at": if failed { Value::Null } else { json!(created + 380) },
            "ended_at": ended,
            "end_reason": if failed { "the model server stopped: CUDA out of memory" } else { "idle" },
            "failed": failed,
        });
        store
            .put(RecordKind::Instance, &id, &record)
            .await
            .expect("seed instance");
    }
}

async fn spawn_backend() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind backend");
    let addr = listener.local_addr().expect("backend addr");
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            sleep(Duration::from_millis(600)).await;
            Json(json!({
                "id": "chatcmpl-demo",
                "object": "chat.completion",
                "model": body["model"],
                "choices": [{
                    "index": 0,
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "Hello from a pretend GPU."},
                }],
            }))
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve backend");
    });
    addr
}

/// Plays the part of one rented machine: fetch the boot script, report
/// progress, then connect a worker.
async fn play_instance(fleet: Arc<Fleet>, token: String, backend: SocketAddr) {
    let report = |phase: &str, detail: &str, log: &str| Report {
        phase: phase.to_string(),
        detail: detail.to_string(),
        log: log.to_string(),
        cloud_id: String::new(),
    };
    sleep(Duration::from_secs(3)).await;
    if fleet.bootstrap(&token).await.is_none() {
        return;
    }
    fleet
        .report(&token, report("boot", "the container is up", ""))
        .await;
    sleep(Duration::from_secs(3)).await;
    fleet
        .report(
            &token,
            report(
                "loading",
                "downloading the model",
                "Fetching 14 files:  43%|####3     | 6/14 [00:21<00:27,  3.4s/it]",
            ),
        )
        .await;
    sleep(Duration::from_secs(4)).await;
    fleet
        .report(
            &token,
            report(
                "serving",
                "the model server is healthy",
                "INFO:     Application startup complete.\nINFO:     Uvicorn running on http://127.0.0.1:8000",
            ),
        )
        .await;
    let daemon = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{LISTEN}"),
        provider: "local".to_string(),
        api_key: token,
        worker_name: "pretend-gpu".to_string(),
        models: vec!["*".to_string()],
        max_concurrent: 8,
        backend_base_url: format!("http://{backend}"),
        endpoint_prefixes: vec![],
    });
    let _ = daemon.run().await;
}

fn join_token(script: &str) -> Option<String> {
    script
        .lines()
        .find_map(|line| line.strip_prefix("T='"))
        .and_then(|rest| rest.strip_suffix('\''))
        .map(ToOwned::to_owned)
}

fn spec(value: Value) -> VirtualModelSpec {
    serde_json::from_value(value).expect("demo spec")
}

/// Gives the demo's account what a real one would have set up: a key for
/// each pretend cloud, and three virtual models.
async fn stock_account(fleet: &Fleet) {
    let account = ACCOUNT.to_string();
    for (provider, key) in [
        (CloudKind::Runpod, "rpa_DEMODEMODEMO4f2a"),
        (CloudKind::Vast, "vast_DEMODEMODEMO91c7"),
    ] {
        fleet
            .put_credential(
                &account,
                provider.into(),
                CredentialInput {
                    api_key: Some(key.to_string()),
                    organization: None,
                    project: None,
                    enabled: true,
                },
            )
            .await
            .expect("demo key");
        let _ = fleet.verify_credential(&account, provider.into()).await;
    }
    for model in [
        json!({"model_id": "acme/chat", "type": "vllm", "source": "Qwen/Qwen2.5-7B-Instruct",
               "scaling": {"max_instances": 2, "idle_timeout_secs": 120}}),
        json!({"model_id": "acme/coder-gguf", "type": "llama_cpp",
               "source": "bartowski/Qwen2.5-Coder-7B-Instruct-GGUF:Q4_K_M",
               "scaling": {"min_instances": 1}}),
        json!({"model_id": "acme/embed", "type": "dockerfile",
               "dockerfile": "FROM ghcr.io/huggingface/text-embeddings-inference:1.5\nEXPOSE 8080\nCMD [\"--model-id\", \"BAAI/bge-small-en-v1.5\", \"--port\", \"8080\"]",
               "constraints": {"min_vram_gb": 8}}),
    ] {
        fleet
            .put_model(&account, spec(model), true)
            .await
            .expect("demo model");
    }
}

#[tokio::main]
async fn main() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let clouds = MockConnector::new();
    let store = Arc::new(MemoryFleetStore::new());
    seed_history(&store).await;

    let fleet = Fleet::open(
        FleetConfig {
            public_url: Some(format!("http://{LISTEN}")),
            tick: Duration::from_secs(2),
            listing_secs: 5,
            ..FleetConfig::default()
        },
        Arc::clone(&store) as Arc<dyn FleetStore>,
        Arc::new(clouds.clone()),
        SecretBox::new(Some("demo passphrase")),
        Arc::new(CoreRelay::new(Arc::clone(&core))),
    )
    .await
    .expect("open fleet");
    core.lock().await.set_demand_notifier(fleet.waker());

    // The account's API key: what a request carries, and what a machine of
    // the account's own would join with.
    let keys: Arc<dyn ApiKeyStore> = Arc::new(InMemoryApiKeyStore::new());
    let (_, api_key) = keys
        .create_key_in("fleet demo".to_string(), ACCOUNT.to_string())
        .await
        .expect("demo API key");

    let runpod: MockCloud = clouds.cloud(CloudKind::Runpod);
    runpod.set_offers(vec![
        runpod.offer("rp-4090", "RTX 4090", 24, 0.69),
        runpod.offer("rp-a5000", "RTX A5000", 24, 0.36),
        runpod.offer("rp-a100", "A100", 80, 1.64),
    ]);
    let vast: MockCloud = clouds.cloud(CloudKind::Vast);
    vast.set_offers(vec![
        vast.offer("v-3090", "RTX 3090", 24, 0.24),
        vast.offer("v-3060", "RTX 3060", 12, 0.09),
        vast.offer("v-4090", "RTX 4090", 24, 0.41),
    ]);
    stock_account(&fleet).await;

    // Every machine the pretend clouds are asked for gets played.
    let backend = spawn_backend().await;
    let player = Arc::clone(&fleet);
    tokio::spawn(async move {
        let mut seen = HashSet::new();
        loop {
            for cloud in [&runpod, &vast] {
                for (_, launch) in cloud.launches() {
                    if seen.insert(launch.name.clone())
                        && let Some(token) = join_token(&launch.script)
                    {
                        tokio::spawn(play_instance(Arc::clone(&player), token, backend));
                    }
                }
            }
            sleep(Duration::from_millis(500)).await;
        }
    });

    let app = ProxyHttpApp::new(Arc::clone(&core))
        .with_models_provider("local")
        .with_worker_socket_app(WorkerSocketApp::new(Arc::clone(&core)))
        .with_internal_secret(Some(INTERNAL_SECRET.to_string()))
        .with_api_key_store(keys)
        .with_request_timeout(Some(Duration::from_secs(300)))
        .with_public_cors(Some(CorsLayer::permissive()))
        .with_fleet(Arc::clone(&fleet), FleetHttpOptions::default())
        .router();
    tokio::spawn(fleet.run(std::future::pending()));

    let listener = TcpListener::bind(LISTEN).await.expect("bind");
    print_instructions(&api_key);
    axum::serve(listener, app).await.expect("serve");
}

/// Says where the demo listens and how to use it. Every request carries the
/// account's API key, so the key is printed with the commands that use it.
fn print_instructions(api_key: &str) {
    let auth = format!("-H 'Authorization: Bearer {api_key}'");
    println!("fleet demo: http://{LISTEN}");
    println!("everything on it belongs to the account `{ACCOUNT}`. Its API key, made just now:");
    println!("  {api_key}");
    println!("every request carries the key. Ask for a model to watch a machine start:");
    println!("  curl http://{LISTEN}/v1/chat/completions {auth} \\");
    println!("    -H 'Content-Type: application/json' \\");
    println!(
        "    -d '{{\"model\":\"acme/chat\",\"messages\":[{{\"role\":\"user\",\"content\":\"hi\"}}]}}'"
    );
    println!("the same key shows what the account holds:");
    println!("  curl http://{LISTEN}/v1/virtual-models {auth}");
    println!("  curl http://{LISTEN}/v1/fleet/instances {auth}");
    println!("  curl http://{LISTEN}/v1/fleet/spend {auth}");
    println!(
        "/admin/* answers to the internal secret `{INTERNAL_SECRET}`, as to a dashboard service, \
         and each call names the account:"
    );
    println!(
        "  curl 'http://{LISTEN}/admin/virtual-models?account_id={ACCOUNT}' \
         -H 'Authorization: Bearer {INTERNAL_SECRET}'"
    );
}
