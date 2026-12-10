use std::{net::SocketAddr, sync::Arc};

use modelrelay_protocol::RegisterMessage;
use modelrelay_server::{ProxyHttpApp, ProxyServerCore, WorkerSocketApp, testing::OneAccount};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Mutex,
};

async fn spawn_server() -> (SocketAddr, Arc<Mutex<ProxyServerCore>>) {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let worker_socket_app = WorkerSocketApp::new(core.clone()).with_heartbeat(
        tokio::time::Duration::from_millis(100),
        tokio::time::Duration::from_millis(300),
    );
    let app = ProxyHttpApp::new(core.clone())
        .with_worker_socket_app(worker_socket_app)
        .router();

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test listener");
    let addr = listener.local_addr().expect("listener local addr");

    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve proxy http app");
    });

    (addr, core)
}

/// A `GET` that carries no API key: `/health` is open to anyone.
async fn get_json(addr: SocketAddr, path: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect to test server");
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");

    stream
        .write_all(request.as_bytes())
        .await
        .expect("write http request");

    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read http response");

    let response = String::from_utf8(response).expect("response is utf-8");
    let (head, body) = response
        .split_once("\r\n\r\n")
        .expect("split http response head and body");
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .expect("parse response status");

    (
        status,
        serde_json::from_str(body.trim()).expect("parse response body"),
    )
}

fn register_message(models: &[&str]) -> RegisterMessage {
    RegisterMessage {
        worker_name: "gpu-box".to_string(),
        models: models.iter().map(|model| (*model).to_string()).collect(),
        max_concurrent: 1,
        protocol_version: Some("2026-04-bridge-v1".to_string()),
        current_load: Some(0),
        endpoint_prefixes: vec![],
        model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
        max_ws_message_bytes: Some(modelrelay_protocol::DEFAULT_MAX_WS_MESSAGE_BYTES),
    }
}

#[tokio::test]
async fn health_endpoint_returns_ok_with_no_workers() {
    let (addr, _core) = spawn_server().await;

    let (status, body) = get_json(addr, "/health").await;

    assert_eq!(status, 200);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["workers_connected"], 0);
    assert_eq!(body["queue_depth"], 0);
    assert!(body["version"].is_string());
    assert_ne!(body["version"].as_str().unwrap(), "");
    assert!(body["uptime_secs"].as_f64().unwrap() >= 0.0);
}

#[tokio::test]
async fn health_endpoint_reflects_connected_workers() {
    let (addr, core) = spawn_server().await;

    {
        let mut core = core.lock().await;
        core.register_worker("openai", register_message(&["llama-3.1-70b"]));
        core.register_worker("openai", register_message(&["mistral-large"]));
    }

    let (status, body) = get_json(addr, "/health").await;

    assert_eq!(status, 200);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["workers_connected"], 2);
    assert_eq!(body["queue_depth"], 0);

    // Workers and the models they serve belong to accounts, and `/health`
    // answers anyone: it counts the workers and names none of them.
    assert!(body.get("workers").is_none(), "{body}");
    let mut fields = body
        .as_object()
        .expect("health answer is an object")
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "models_provider",
            "queue_depth",
            "status",
            "uptime_secs",
            "version",
            "workers_connected",
        ],
        "{body}"
    );
    let answer = body.to_string();
    for private in ["llama-3.1-70b", "mistral-large", "gpu-box", "worker-1"] {
        assert!(!answer.contains(private), "{private} in {answer}");
    }
}

#[tokio::test]
async fn health_endpoint_reflects_worker_disconnect() {
    let (addr, core) = spawn_server().await;

    let worker_id = {
        let mut core = core.lock().await;
        let registered = core.register_worker("openai", register_message(&["llama-3.1-70b"]));
        registered.worker_id
    };

    let (_, body_before) = get_json(addr, "/health").await;
    assert_eq!(body_before["workers_connected"], 1);

    {
        let mut core = core.lock().await;
        core.disconnect_worker(&worker_id);
    }

    let (_, body_after) = get_json(addr, "/health").await;
    assert_eq!(body_after["workers_connected"], 0);
}
