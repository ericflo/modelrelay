use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    extract::OriginalUri,
    http::{HeaderMap as AxumHeaderMap, StatusCode},
    response::Response,
    routing::any,
};
use futures_util::{SinkExt, StreamExt};
use modelrelay_protocol::{
    ProviderRouting, RegisterMessage, ResponseChunkMessage, ServerToWorkerMessage,
    WorkerToServerMessage,
};
use modelrelay_server::testing::{self, OneAccount};
use modelrelay_server::{
    ApiKeyStore, InMemoryApiKeyStore, ProviderQueuePolicy, ProxyHttpApp, ProxyServerCore,
    WorkerSocketApp,
};
use modelrelay_worker::{
    WorkerConnectionState, WorkerDaemon, WorkerDaemonConfig, WorkerStatusSnapshot,
};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, Notify, watch},
    time::timeout,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Bytes, Message, client::IntoClientRequest},
};

/// Starts a relay that one account uses. Returns its address and an API key
/// of that account: what its workers join with and what its requests carry.
async fn spawn_proxy(
    core: Arc<Mutex<ProxyServerCore>>,
    worker_socket_app: WorkerSocketApp,
    http_builder: impl FnOnce(ProxyHttpApp) -> ProxyHttpApp,
) -> (SocketAddr, String) {
    let (store, api_key) = testing::account_key().await;
    let addr = spawn_proxy_with_keys(core, worker_socket_app, store, http_builder).await;
    (addr, api_key)
}

/// Starts a relay whose accounts' API keys are those in `store`.
async fn spawn_proxy_with_keys(
    core: Arc<Mutex<ProxyServerCore>>,
    worker_socket_app: WorkerSocketApp,
    store: Arc<dyn ApiKeyStore>,
    http_builder: impl FnOnce(ProxyHttpApp) -> ProxyHttpApp,
) -> SocketAddr {
    let app = http_builder(
        ProxyHttpApp::new(core)
            .with_worker_socket_app(worker_socket_app)
            .with_api_key_store(store),
    )
    .router();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

fn decode_chunked_body(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some((size_line, after_size)) = rest.split_once("\r\n") {
        let Ok(size) = usize::from_str_radix(size_line.trim(), 16) else {
            return raw.to_string();
        };
        if size == 0 {
            break;
        }
        if after_size.len() < size {
            break;
        }
        out.push_str(&after_size[..size]);
        rest = after_size[size..].strip_prefix("\r\n").unwrap_or("");
    }
    out
}

async fn send_raw_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        use std::fmt::Write as _;
        let _ = write!(req, "{k}: {v}\r\n");
    }
    if let Some(b) = body {
        use std::fmt::Write as _;
        let _ = write!(req, "Content-Length: {}\r\n", b.len());
    }
    req.push_str("\r\n");
    if let Some(b) = body {
        req.push_str(b);
    }
    stream.write_all(req.as_bytes()).await.unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("valid http status");
    (status, head.to_string(), rest.to_string())
}

async fn wait_for_connected(rx: &mut watch::Receiver<WorkerStatusSnapshot>) {
    timeout(Duration::from_secs(5), async {
        loop {
            if rx.borrow().state == WorkerConnectionState::Connected {
                return;
            }
            rx.changed().await.unwrap();
        }
    })
    .await
    .expect("worker should connect within 5s");
}

/// F-01: Cancelling an in-flight request on a real `WorkerDaemon` with `max_concurrent=1`
/// must send `ResponseComplete(499)` and immediately free the worker slot for the next request.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn cancel_frees_worker_slot_immediately_on_max_concurrent_one() {
    let started_first = Arc::new(Notify::new());
    let started_first_clone = Arc::clone(&started_first);
    let call_count = Arc::new(AtomicUsize::new(0));
    let call_count_clone = Arc::clone(&call_count);

    let backend = Router::new().fallback(any(move || {
        let started_first = Arc::clone(&started_first_clone);
        let call_count = Arc::clone(&call_count_clone);
        async move {
            let n = call_count.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                started_first.notify_one();
                // Stream one chunk then stall forever until cancelled.
                let s = futures_util::stream::unfold(0_u8, |step| async move {
                    if step == 0 {
                        Some((
                            Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(
                                b"data: {\"chunk\":1}\n\n",
                            )),
                            1,
                        ))
                    } else {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        None
                    }
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(s))
                    .unwrap()
            } else {
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"ok":true}"#))
                    .unwrap()
            }
        }
    }));

    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(backend_listener, backend).await.unwrap();
    });

    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let (status_tx, mut status_rx) = watch::channel(WorkerStatusSnapshot::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: api_key.clone(),
        worker_name: "w1".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 1,
        backend_base_url: format!("http://{backend_addr}"),
        endpoint_prefixes: vec![],
    })
    .with_status_sender(status_tx)
    .with_shutdown_rx(shutdown_rx);

    let worker_task = tokio::spawn(async move {
        let _ = daemon.run_with_reconnect().await;
    });
    wait_for_connected(&mut status_rx).await;

    // Issue streaming request, wait until first chunk arrives, then abruptly drop TCP!
    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let body = r#"{"model":"m1","stream":true}"#;
    let req = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: {proxy_addr}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    client.write_all(req.as_bytes()).await.unwrap();
    started_first.notified().await;
    let mut buf = [0_u8; 512];
    let n = timeout(Duration::from_secs(3), client.read(&mut buf))
        .await
        .expect("read first chunk")
        .unwrap();
    assert!(n > 0);
    drop(client); // Client disconnects mid-stream!

    // Give cancel -> ResponseComplete(499) a brief moment, then issue a second request.
    let (status, _, resp_body) = timeout(
        Duration::from_secs(3),
        send_raw_http(
            proxy_addr,
            "POST",
            "/v1/chat/completions",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            Some(r#"{"model":"m1","stream":false}"#),
        ),
    )
    .await
    .expect("second request must NOT wedge after cancel!");

    assert_eq!(status, 200);
    assert!(resp_body.contains(r#""ok":true"#), "got: {resp_body}");

    let _ = shutdown_tx.send(true);
    let _ = worker_task.await;
}

/// F-01 safety net: If a legacy worker ignores Cancel, `expire_cancelled_requests` reaps the slot.
#[test]
fn server_reaps_unacknowledged_cancelled_request_after_grace_period() {
    let mut core = ProxyServerCore::new();
    let wid = core
        .register_worker(
            "local",
            RegisterMessage {
                worker_name: "legacy".to_string(),
                models: vec!["m1".to_string()],
                max_concurrent: 1,
                protocol_version: Some("2026-04-bridge-v1".to_string()),
                current_load: Some(0),
                endpoint_prefixes: vec![],
                model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
                max_ws_message_bytes: Some(modelrelay_protocol::DEFAULT_MAX_WS_MESSAGE_BYTES),
            },
        )
        .worker_id;

    let first = core.submit_request("local", "m1");
    assert!(matches!(
        first,
        modelrelay_server::SubmissionOutcome::Dispatched(_)
    ));
    let second = core.submit_request("local", "m1");
    assert!(matches!(
        second,
        modelrelay_server::SubmissionOutcome::Queued(_)
    ));

    let _ = core.cancel_request(
        "request-1",
        modelrelay_server::CancelReason::ClientDisconnected,
    );
    // Still occupied before grace expires
    assert_eq!(core.worker_in_flight_request_ids(&wid), vec!["request-1"]);

    // After grace expires, slot is reclaimed and request-2 is dispatched immediately!
    let reaped = core.expire_cancelled_requests(
        Instant::now() + Duration::from_secs(6),
        Duration::from_secs(5),
    );
    assert_eq!(reaped, vec!["request-1"]);
    assert_eq!(core.worker_in_flight_request_ids(&wid), vec!["request-2"]);
}

/// F-02: Multi-byte UTF-8 characters split byte-by-byte across backend SSE chunks must
/// be reassembled intact without crashing the worker session.
#[tokio::test]
async fn split_multibyte_utf8_stream_does_not_crash_worker() {
    let payload = "data: {\"text\":\"Hello — 世界 🚀!\"}\n\n".to_string();
    let payload_bytes = payload.into_bytes();

    let backend = Router::new().fallback(any(move || {
        let bytes = payload_bytes.clone();
        async move {
            // Emit 1 byte per chunk — splits every multi-byte UTF-8 codepoint!
            let s = futures_util::stream::iter(
                bytes
                    .into_iter()
                    .map(|b| Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(vec![b]))),
            );
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(s))
                .unwrap()
        }
    }));

    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(backend_listener, backend).await.unwrap();
    });

    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let (status_tx, mut status_rx) = watch::channel(WorkerStatusSnapshot::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: api_key.clone(),
        worker_name: "utf8-worker".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 2,
        backend_base_url: format!("http://{backend_addr}"),
        endpoint_prefixes: vec![],
    })
    .with_status_sender(status_tx)
    .with_shutdown_rx(shutdown_rx);

    let worker_task = tokio::spawn(async move {
        let _ = daemon.run_with_reconnect().await;
    });
    wait_for_connected(&mut status_rx).await;

    let (status, _, body) = send_raw_http(
        proxy_addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        Some(r#"{"model":"m1","stream":true}"#),
    )
    .await;

    assert_eq!(status, 200);
    let decoded_body = decode_chunked_body(&body);
    assert!(
        decoded_body.contains("Hello — 世界 🚀!"),
        "expected intact UTF-8 text, got: {decoded_body}"
    );
    assert_eq!(status_rx.borrow().state, WorkerConnectionState::Connected);

    let _ = shutdown_tx.send(true);
    let _ = worker_task.await;
}

/// F-02 & F-15: A backend connection error on one request must return 502 JSON for that
/// request ONLY without aborting sibling in-flight requests or tearing down the worker WS.
#[tokio::test]
async fn single_backend_failure_does_not_abort_sibling_or_disconnect_worker() {
    let sibling_started = Arc::new(Notify::new());
    let sibling_started_clone = Arc::clone(&sibling_started);

    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = backend_listener.accept().await else {
                break;
            };
            let sibling_started = Arc::clone(&sibling_started_clone);
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.contains("/v1/crash") {
                    // Abruptly reset/drop connection without writing any HTTP response!
                    drop(sock);
                } else {
                    sibling_started.notify_one();
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let body = r#"{"sibling":"survived"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
        }
    });

    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let (status_tx, mut status_rx) = watch::channel(WorkerStatusSnapshot::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: api_key.clone(),
        worker_name: "isolated-worker".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 2,
        backend_base_url: format!("http://{backend_addr}"),
        endpoint_prefixes: vec![],
    })
    .with_status_sender(status_tx)
    .with_shutdown_rx(shutdown_rx);

    let worker_task = tokio::spawn(async move {
        let _ = daemon.run_with_reconnect().await;
    });
    wait_for_connected(&mut status_rx).await;
    let initial_worker_id = status_rx.borrow().worker_id.clone();

    let sibling_auth = auth.clone();
    let sibling_fut = tokio::spawn(async move {
        send_raw_http(
            proxy_addr,
            "POST",
            "/v1/healthy",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &sibling_auth),
            ],
            Some(r#"{"model":"m1","stream":false}"#),
        )
        .await
    });

    sibling_started.notified().await;

    let (crash_status, _, crash_body) = send_raw_http(
        proxy_addr,
        "POST",
        "/v1/crash",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        Some(r#"{"model":"m1","stream":false}"#),
    )
    .await;
    assert_eq!(crash_status, 502, "expected 502, got: {crash_body}");
    assert!(crash_body.contains("backend_error"));

    let (sib_status, _, sib_body) = sibling_fut.await.unwrap();
    assert_eq!(sib_status, 200);
    assert!(sib_body.contains("survived"));
    // Worker must STILL be the exact same connected session (never dropped/reconnected)
    assert_eq!(status_rx.borrow().worker_id, initial_worker_id);

    let _ = shutdown_tx.send(true);
    let _ = worker_task.await;
}

/// F-03: Transport-level WS Ping frames arriving faster than `heartbeat_interval` must NOT
/// prevent the server from sending JSON `Ping` and disconnecting a worker that never sends JSON `Pong`.
#[tokio::test]
async fn server_json_heartbeat_fires_despite_faster_client_ws_pings() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core))
        .with_heartbeat(Duration::from_millis(120), Duration::from_millis(200));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let mut req = format!("ws://{proxy_addr}/v1/worker/connect?provider=local")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", auth.parse().unwrap());
    let (mut ws, _) = connect_async(req).await.unwrap();

    let reg = serde_json::to_string(&WorkerToServerMessage::Register(RegisterMessage {
        worker_name: "ping-spammer".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 1,
        protocol_version: Some("2026-04-bridge-v1".to_string()),
        current_load: Some(0),
        endpoint_prefixes: vec![],
        model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
        max_ws_message_bytes: Some(modelrelay_protocol::DEFAULT_MAX_WS_MESSAGE_BYTES),
    }))
    .unwrap();
    ws.send(Message::Text(reg.into())).await.unwrap();

    // Receive RegisterAck
    let ack = ws.next().await.unwrap().unwrap();
    assert!(matches!(ack, Message::Text(_)));

    // Spam WS Ping every 30ms (< 120ms server heartbeat interval) and NEVER answer JSON Ping!
    let mut saw_json_ping = false;
    let mut saw_close = false;
    let mut ping_interval = tokio::time::interval(Duration::from_millis(30));

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        tokio::select! {
            _ = ping_interval.tick() => {
                let _ = ws.send(Message::Ping(Bytes::new())).await;
            }
            msg = ws.next() => {
                match msg {
                    Some(Ok(Message::Text(t))) => {
                        if let Ok(ServerToWorkerMessage::Ping(_)) = serde_json::from_str(&t) {
                            saw_json_ping = true;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        saw_close = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    assert!(
        saw_json_ping,
        "server must send JSON Ping despite WS Ping spam"
    );
    assert!(
        saw_close,
        "server must disconnect worker that ignores JSON Ping"
    );
    assert_eq!(core.lock().await.connected_worker_count(), 0);
}

/// F-06: Mid-stream worker disconnect must emit an SSE error event and NEVER requeue
/// the already-started stream onto another worker.
#[tokio::test]
async fn mid_stream_disconnect_emits_sse_error_without_requeueing() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let worker_auth = auth.as_str();
    let connect_raw = |name: &'static str| async move {
        let mut req = format!("ws://{proxy_addr}/v1/worker/connect?provider=local")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("authorization", worker_auth.parse().unwrap());
        let (mut ws, _) = connect_async(req).await.unwrap();
        let reg = serde_json::to_string(&WorkerToServerMessage::Register(RegisterMessage {
            worker_name: name.to_string(),
            models: vec!["m1".to_string()],
            max_concurrent: 1,
            protocol_version: Some("2026-04-bridge-v1".to_string()),
            current_load: Some(0),
            endpoint_prefixes: vec![],
            model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
            max_ws_message_bytes: Some(modelrelay_protocol::DEFAULT_MAX_WS_MESSAGE_BYTES),
        }))
        .unwrap();
        ws.send(Message::Text(reg.into())).await.unwrap();
        let _ = ws.next().await.unwrap().unwrap(); // RegisterAck
        ws
    };

    let mut w1 = connect_raw("w1").await;
    let mut w2 = connect_raw("w2").await;

    let client_auth = auth.clone();
    let http_task = tokio::spawn(async move {
        send_raw_http(
            proxy_addr,
            "POST",
            "/v1/chat/completions",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &client_auth),
            ],
            Some(r#"{"model":"m1","stream":true}"#),
        )
        .await
    });

    // w1 receives the request, emits 1 chunk, then dies abruptly.
    let msg = w1.next().await.unwrap().unwrap();
    let Message::Text(text) = msg else {
        panic!("expected text Request");
    };
    let ServerToWorkerMessage::Request(req) = serde_json::from_str(&text).unwrap() else {
        panic!("expected Request");
    };

    let chunk = serde_json::to_string(&WorkerToServerMessage::ResponseChunk(
        ResponseChunkMessage {
            request_id: req.request_id,
            chunk: "data: {\"partial\":1}\n\n".to_string(),
        },
    ))
    .unwrap();
    w1.send(Message::Text(chunk.into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    drop(w1);

    let (status, _, body) = timeout(Duration::from_secs(3), http_task)
        .await
        .expect("stream must terminate cleanly")
        .unwrap();
    assert_eq!(status, 200);
    assert!(body.contains("partial"));
    assert!(
        body.contains("event: error") && body.contains("disconnected mid-stream"),
        "expected SSE error frame on mid-stream disconnect, got: {body}"
    );

    // w2 must NOT receive a requeued Franken-stream copy!
    let w2_got = timeout(Duration::from_millis(150), w2.next()).await;
    assert!(
        w2_got.is_err(),
        "second worker must NOT receive a requeued mid-stream request: {w2_got:?}"
    );
}

/// F-10: A streaming request that receives HTTP 400 from the backend must relay HTTP 400
/// with the JSON error body instead of HTTP 200 `text/event-stream`.
#[tokio::test]
async fn streaming_non_2xx_backend_error_relays_real_http_status() {
    let backend = Router::new().fallback(any(|| async {
        Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"error":{"message":"context length exceeded"}}"#,
            ))
            .unwrap()
    }));

    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(backend_listener, backend).await.unwrap();
    });

    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let (status_tx, mut status_rx) = watch::channel(WorkerStatusSnapshot::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: api_key.clone(),
        worker_name: "err-worker".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 1,
        backend_base_url: format!("http://{backend_addr}"),
        endpoint_prefixes: vec![],
    })
    .with_status_sender(status_tx)
    .with_shutdown_rx(shutdown_rx);

    let worker_task = tokio::spawn(async move {
        let _ = daemon.run_with_reconnect().await;
    });
    wait_for_connected(&mut status_rx).await;

    let (status, head, body) = send_raw_http(
        proxy_addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        Some(r#"{"model":"m1","stream":true}"#),
    )
    .await;

    assert_eq!(status, 400, "must relay real 400 status, head={head}");
    assert!(body.contains("context length exceeded"));

    let _ = shutdown_tx.send(true);
    let _ = worker_task.await;
}

/// F-09, F-11, F-30: API key auth accepts `x-api-key`, enforces strict tenant isolation between
/// the workers of different accounts, strips client credentials before forwarding, protects
/// `/v1/models`, and hides per-worker topology on `/health`.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn tenant_isolation_x_api_key_auth_header_stripping_and_health_privacy() {
    type SeenAuthHeaders = Arc<Mutex<Vec<(String, Option<String>, Option<String>)>>>;

    let seen_auth_headers: SeenAuthHeaders = Arc::new(Mutex::new(Vec::new()));

    let spawn_backend = |tag: &'static str, log: SeenAuthHeaders| async move {
        let app = Router::new().fallback(any(move |headers: AxumHeaderMap| {
            let log = Arc::clone(&log);
            async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                let xkey = headers
                    .get("x-api-key")
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                log.lock().await.push((tag.to_string(), auth, xkey));
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(format!(r#"{{"tenant":"{tag}"}}"#)))
                    .unwrap()
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    };

    let backend_a = spawn_backend("tenant-a", Arc::clone(&seen_auth_headers)).await;
    let backend_b = spawn_backend("tenant-b", Arc::clone(&seen_auth_headers)).await;

    let store: Arc<dyn ApiKeyStore> = Arc::new(InMemoryApiKeyStore::new());
    // Two accounts. Each one's worker joins with that account's key.
    let secret_a = testing::key_in(&store, "acct-a").await;
    let secret_b = testing::key_in(&store, "acct-b").await;

    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    core.lock()
        .await
        .set_default_queue_policy(ProviderQueuePolicy {
            max_queue_len: 0,
            queue_timeout_ticks: None,
        });
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let proxy_addr = spawn_proxy_with_keys(Arc::clone(&core), ws_app, store, |app| {
        app.with_models_provider("local")
    })
    .await;

    let (tx_a, mut rx_a) = watch::channel(WorkerStatusSnapshot::default());
    let (stop_a, stop_rx_a) = watch::channel(false);
    let daemon_a = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: secret_a.clone(),
        worker_name: "worker-a".to_string(),
        models: vec!["shared-model".to_string(), "only-a".to_string()],
        max_concurrent: 1,
        backend_base_url: format!("http://{backend_a}"),
        endpoint_prefixes: vec![],
    })
    .with_status_sender(tx_a)
    .with_shutdown_rx(stop_rx_a);
    let task_a = tokio::spawn(async move {
        let _ = daemon_a.run_with_reconnect().await;
    });
    wait_for_connected(&mut rx_a).await;

    let (tx_b, mut rx_b) = watch::channel(WorkerStatusSnapshot::default());
    let (stop_b, stop_rx_b) = watch::channel(false);
    let daemon_b = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: secret_b.clone(),
        worker_name: "worker-b".to_string(),
        models: vec!["shared-model".to_string(), "only-b".to_string()],
        max_concurrent: 1,
        backend_base_url: format!("http://{backend_b}"),
        endpoint_prefixes: vec![],
    })
    .with_status_sender(tx_b)
    .with_shutdown_rx(stop_rx_b);
    let task_b = tokio::spawn(async move {
        let _ = daemon_b.run_with_reconnect().await;
    });
    wait_for_connected(&mut rx_b).await;

    // 1. /health is open to anyone and must NOT leak worker topology
    let (h_status, _, h_body) = send_raw_http(proxy_addr, "GET", "/health", &[], None).await;
    assert_eq!(h_status, 200);
    let h_json: Value = serde_json::from_str(h_body.trim()).unwrap();
    assert!(
        h_json.get("workers").is_none(),
        "workers topology leaked on /health: {h_json}"
    );

    // 2. /v1/models requires API key and scopes results to caller tenant
    let (m_unauth, _, _) = send_raw_http(proxy_addr, "GET", "/v1/models", &[], None).await;
    assert_eq!(m_unauth, 401);

    let (m_status_a, _, m_body_a) = send_raw_http(
        proxy_addr,
        "GET",
        "/v1/models",
        &[("x-api-key", &secret_a)],
        None,
    )
    .await;
    assert_eq!(m_status_a, 200);
    assert!(m_body_a.contains("only-a"));
    assert!(
        !m_body_a.contains("only-b"),
        "tenant A must not see tenant B models: {m_body_a}"
    );

    // 3. Tenant A using Anthropic `x-api-key` routes ONLY to tenant A's worker
    let (status_a, _, body_a) = send_raw_http(
        proxy_addr,
        "POST",
        "/v1/messages",
        &[
            ("Content-Type", "application/json"),
            ("x-api-key", &secret_a),
        ],
        Some(r#"{"model":"shared-model","stream":false}"#),
    )
    .await;
    assert_eq!(status_a, 200);
    assert!(body_a.contains("tenant-a"));

    // 4. Tenant A requesting tenant B's exclusive model is rejected (503), NOT routed to tenant B!
    let (cross_status, _, _) = send_raw_http(
        proxy_addr,
        "POST",
        "/v1/messages",
        &[
            ("Content-Type", "application/json"),
            ("x-api-key", &secret_a),
        ],
        Some(r#"{"model":"only-b","stream":false}"#),
    )
    .await;
    assert_eq!(
        cross_status, 503,
        "tenant A must NEVER route to tenant B's worker"
    );

    // 5. Proxy must have stripped `x-api-key` and `authorization` before forwarding to worker
    let seen = seen_auth_headers.lock().await;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "tenant-a");
    assert_eq!(seen[0].1, None, "authorization header leaked to worker");
    assert_eq!(seen[0].2, None, "x-api-key header leaked to worker");

    let _ = stop_a.send(true);
    let _ = stop_b.send(true);
    let _ = tokio::join!(task_a, task_b);
}

/// F-12 & F-18: `stream: null` is tolerated, query strings are preserved, `/v1` is not doubled,
/// and hop-by-hop headers are stripped.
#[tokio::test]
async fn stream_null_query_string_v1_dedup_and_hop_by_hop_stripping() {
    let observed_uri = Arc::new(Mutex::new(String::new()));
    let observed_uri_clone = Arc::clone(&observed_uri);

    let backend = Router::new().fallback(any(move |OriginalUri(uri): OriginalUri| {
        let observed_uri = Arc::clone(&observed_uri_clone);
        async move {
            *observed_uri.lock().await = uri.to_string();
            // Return a streamed body so hyper legitimately emits `transfer-encoding: chunked`
            // on the wire, plus a custom Connection-nominated hop-by-hop header.
            let body_stream = futures_util::stream::iter(vec![
                Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(
                    br#"{"handled":"#,
                )),
                Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(b"true}")),
            ]);
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .header("connection", "x-hop-secret")
                .header("x-hop-secret", "must-be-stripped")
                .body(Body::from_stream(body_stream))
                .unwrap()
        }
    }));

    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(backend_listener, backend).await.unwrap() });

    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let (tx, mut rx) = watch::channel(WorkerStatusSnapshot::default());
    let (stop_tx, stop_rx) = watch::channel(false);
    let daemon = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: api_key.clone(),
        worker_name: "v1-worker".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 1,
        // Intentionally ends with `/v1` to verify deduplication!
        backend_base_url: format!("http://{backend_addr}/v1"),
        endpoint_prefixes: vec![],
    })
    .with_status_sender(tx)
    .with_shutdown_rx(stop_rx);
    let task = tokio::spawn(async move {
        let _ = daemon.run_with_reconnect().await;
    });
    wait_for_connected(&mut rx).await;

    let (status, head, body) = send_raw_http(
        proxy_addr,
        "POST",
        "/v1/chat/completions?api-version=2024-10-21",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        Some(r#"{"model":"m1","stream":null,"provider":"local"}"#),
    )
    .await;

    assert_eq!(
        status, 200,
        "stream:null + string provider must succeed; body={body}"
    );
    assert!(body.contains(r#""handled":true"#));
    assert!(
        !head
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked"),
        "hop-by-hop transfer-encoding header must be stripped: {head}"
    );
    assert!(
        !head.to_ascii_lowercase().contains("x-hop-secret"),
        "Connection-nominated hop-by-hop header must be stripped: {head}"
    );
    assert_eq!(
        *observed_uri.lock().await,
        "/v1/chat/completions?api-version=2024-10-21"
    );

    let _ = stop_tx.send(true);
    let _ = task.await;
}

/// F-17: In-flight request timeout emits JSON 504 Gateway Timeout and sends Cancel(Timeout).
#[tokio::test]
async fn request_timeout_emits_504_json_and_cancels_worker() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
            .with_request_timeout(Some(Duration::from_millis(150)))
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let mut req = format!("ws://{proxy_addr}/v1/worker/connect?provider=local")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", auth.parse().unwrap());
    let (mut ws, _) = connect_async(req).await.unwrap();
    let reg = serde_json::to_string(&WorkerToServerMessage::Register(RegisterMessage {
        worker_name: "slow-worker".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 1,
        protocol_version: Some("2026-04-bridge-v1".to_string()),
        current_load: Some(0),
        endpoint_prefixes: vec![],
        model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
        max_ws_message_bytes: Some(modelrelay_protocol::DEFAULT_MAX_WS_MESSAGE_BYTES),
    }))
    .unwrap();
    ws.send(Message::Text(reg.into())).await.unwrap();
    let _ = ws.next().await.unwrap().unwrap(); // RegisterAck

    let http_fut = tokio::spawn(async move {
        send_raw_http(
            proxy_addr,
            "POST",
            "/v1/chat/completions",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            Some(r#"{"model":"m1","stream":false}"#),
        )
        .await
    });

    // Receive Request, do NOT reply
    let _ = ws.next().await.unwrap().unwrap();

    let (status, _, body) = http_fut.await.unwrap();
    assert_eq!(status, 504);
    assert!(body.contains("timeout"), "got: {body}");

    // Worker must receive Cancel { reason: Timeout }
    let cancel_msg = timeout(Duration::from_secs(2), ws.next())
        .await
        .expect("worker should receive Cancel")
        .unwrap()
        .unwrap();
    let Message::Text(cancel_text) = cancel_msg else {
        panic!("expected text Cancel");
    };
    let parsed: ServerToWorkerMessage = serde_json::from_str(&cancel_text).unwrap();
    assert!(
        matches!(
            parsed,
            ServerToWorkerMessage::Cancel(ref c)
                if c.reason == modelrelay_protocol::CancelReason::Timeout
        ),
        "expected Cancel(Timeout), got: {parsed:?}"
    );
}

/// F-19: Queued dispatch enforces `ProviderRouting::only` and `ignore`, and `allow_fallbacks`
/// never dispatches to an explicitly `ignore`d provider.
#[test]
fn queued_dispatch_enforces_provider_routing_only_and_ignore() {
    let mut core = ProxyServerCore::new();
    let w_bad = core
        .register_worker(
            "bad-provider",
            RegisterMessage {
                worker_name: "w-bad".to_string(),
                models: vec!["m1".to_string()],
                max_concurrent: 1,
                protocol_version: Some("2026-04-bridge-v1".to_string()),
                current_load: Some(0),
                endpoint_prefixes: vec![],
                model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
                max_ws_message_bytes: Some(modelrelay_protocol::DEFAULT_MAX_WS_MESSAGE_BYTES),
            },
        )
        .worker_id;

    // Request ignores bad-provider even with allow_fallbacks=true -> MUST NOT dispatch to w_bad!
    let outcome = core.submit_transport_request(
        "good-provider",
        "m1",
        "/v1/chat/completions",
        "POST",
        false,
        String::new(),
        modelrelay_protocol::HeaderMap::new(),
        Some(ProviderRouting {
            ignore: Some(vec!["bad-provider".to_string()]),
            allow_fallbacks: Some(true),
            ..Default::default()
        }),
    );
    assert!(
        matches!(outcome, modelrelay_server::SubmissionOutcome::Queued(_)),
        "must queue instead of dispatching to ignored provider: {outcome:?}"
    );

    // Even if bad-provider finishes unrelated work or updates models, it must NEVER pick up request-1!
    let dispatched = core.update_worker_models(
        &w_bad,
        modelrelay_protocol::ModelsUpdateMessage {
            models: vec!["m1".to_string()],
            current_load: 0,
            model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
        },
    );
    assert!(
        dispatched.is_empty(),
        "ignored provider must never drain queued request"
    );

    // When a good-provider worker registers, it immediately drains request-1!
    let w_good = core
        .register_worker(
            "good-provider",
            RegisterMessage {
                worker_name: "w-good".to_string(),
                models: vec!["m1".to_string()],
                max_concurrent: 1,
                protocol_version: Some("2026-04-bridge-v1".to_string()),
                current_load: Some(0),
                endpoint_prefixes: vec![],
                model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
                max_ws_message_bytes: Some(modelrelay_protocol::DEFAULT_MAX_WS_MESSAGE_BYTES),
            },
        )
        .worker_id;
    assert_eq!(
        core.worker_in_flight_request_ids(&w_good),
        vec!["request-1"]
    );
}

/// F-08 & F-16: Worker daemon reports `AuthFailed` over its status watch channel when the
/// proxy closes the connection with code 1008, as it does for an API key it does not know.
#[tokio::test]
async fn worker_status_watch_reports_auth_failed_on_close_1008() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
    })
    .await;

    let (status_tx, mut status_rx) = watch::channel(WorkerStatusSnapshot::default());
    let (stop_tx, stop_rx) = watch::channel(false);
    let daemon = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        // Not an API key of any account on this relay.
        api_key: format!("{api_key}-unknown"),
        worker_name: "bad-auth".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 1,
        backend_base_url: "http://127.0.0.1:1".to_string(),
        endpoint_prefixes: vec![],
    })
    .with_status_sender(status_tx)
    .with_shutdown_rx(stop_rx);

    let task = tokio::spawn(async move {
        let _ = daemon.run_with_reconnect().await;
    });

    timeout(Duration::from_secs(5), async {
        loop {
            if status_rx.borrow().state == WorkerConnectionState::AuthFailed {
                return;
            }
            status_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("worker must surface AuthFailed on 1008 close");

    let snap = status_rx.borrow().clone();
    assert_eq!(snap.state, WorkerConnectionState::AuthFailed);
    assert!(
        snap.last_error
            .as_deref()
            .is_some_and(|e| e.contains("authentication failed")),
        "expected auth failure reason, got: {:?}",
        snap.last_error
    );

    let _ = stop_tx.send(true);
    let _ = task.await;
}

/// Sends an HTTP/1.1 request over raw TCP with concurrent write/read so
/// multi-megabyte payloads and early server HTTP 413 responses never deadlock
/// on OS socket buffers.
async fn send_raw_http_concurrent(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, String, String) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut reader, mut writer) = stream.into_split();

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        use std::fmt::Write as _;
        let _ = write!(req, "{k}: {v}\r\n");
    }
    if let Some(b) = body {
        use std::fmt::Write as _;
        let _ = write!(req, "Content-Length: {}\r\n", b.len());
    }
    req.push_str("\r\n");
    let mut payload = req.into_bytes();
    if let Some(b) = body {
        payload.extend_from_slice(b.as_bytes());
    }

    let write_task = tokio::spawn(async move {
        // Early HTTP 413 responses may close the socket before the full body finishes writing.
        // Return `writer` so `OwnedWriteHalf` is not dropped (sending TCP FIN) before reading
        // the server's HTTP response.
        let _ = writer.write_all(&payload).await;
        writer
    });

    let mut raw = Vec::new();
    let _ = reader.read_to_end(&mut raw).await;
    let _writer = write_task.await;

    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("expected valid http status, got head: {head:?}"));
    (status, head.to_string(), rest.to_string())
}

/// Sends an HTTP/1.1 request using `Transfer-Encoding: chunked` (no `Content-Length`)
/// to exercise streamed body limit enforcement.
async fn send_chunked_http_concurrent(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, String, String) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut reader, mut writer) = stream.into_split();

    let mut wire = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n"
    );
    for (k, v) in headers {
        use std::fmt::Write as _;
        let _ = write!(wire, "{k}: {v}\r\n");
    }
    wire.push_str("\r\n");
    let mut payload = wire.into_bytes();
    for chunk in body.as_bytes().chunks(16 * 1024) {
        let size_line = format!("{:x}\r\n", chunk.len());
        payload.extend_from_slice(size_line.as_bytes());
        payload.extend_from_slice(chunk);
        payload.extend_from_slice(b"\r\n");
    }
    payload.extend_from_slice(b"0\r\n\r\n");

    let write_task = tokio::spawn(async move {
        let _ = writer.write_all(&payload).await;
        writer
    });

    let mut raw = Vec::new();
    let _ = reader.read_to_end(&mut raw).await;
    let _writer = write_task.await;

    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("expected valid http status, got head: {head:?}"));
    (status, head.to_string(), rest.to_string())
}

/// Issue #345: Legitimate payloads above the old 16 MiB tungstenite frame limit
/// (including JSON envelope escaping overhead pushing the wire message above
/// 20 MiB) must succeed end-to-end in both directions without disconnecting the
/// worker, and subsequent small requests must complete on the same worker.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn payload_above_16_mib_succeeds_end_to_end_and_keeps_worker_connected() {
    let backend = Router::new()
        .fallback(any(
            |OriginalUri(uri): OriginalUri, body: String| async move {
                let path = uri.path();
                if path == "/v1/messages/count_tokens" {
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"input_tokens":18}"#))
                        .unwrap();
                }
                if path == "/v1/large-response" {
                    let large = "y".repeat(17 * 1024 * 1024);
                    let resp_body = format!(r#"{{"data":"{large}"}}"#);
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .body(Body::from(resp_body))
                        .unwrap();
                }
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"received_bytes":{},"ok":true}}"#,
                        body.len()
                    )))
                    .unwrap()
            },
        ))
        .layer(axum::extract::DefaultBodyLimit::disable());

    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(backend_listener, backend).await.unwrap();
    });

    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let (status_tx, mut status_rx) = watch::channel(WorkerStatusSnapshot::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: api_key.clone(),
        worker_name: "large-payload-worker".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 2,
        backend_base_url: format!("http://{backend_addr}"),
        endpoint_prefixes: vec![],
    })
    .with_status_sender(status_tx)
    .with_shutdown_rx(shutdown_rx);

    let worker_task = tokio::spawn(async move {
        let _ = daemon.run_with_reconnect().await;
    });
    wait_for_connected(&mut status_rx).await;
    let initial_worker_id = status_rx.borrow().worker_id.clone();

    // Build an ~18 MiB JSON payload with embedded escaped quotes so the
    // serialized WebSocket envelope exceeds 20 MiB (well past the 16 MiB
    // tungstenite default frame ceiling reported in issue #345).
    let content = r#"a\"b"#.repeat(4_750_000);
    let large_body = format!(
        r#"{{"model":"m1","stream":false,"messages":[{{"role":"user","content":"{content}"}}]}}"#
    );
    assert!(large_body.len() > 18 * 1024 * 1024);
    let expected_ws_bytes = modelrelay_protocol::encoded_request_ws_bytes(
        "request-1",
        "m1",
        "/v1/chat/completions",
        "POST",
        false,
        &large_body,
        &modelrelay_protocol::HeaderMap::new(),
    );
    assert!(
        expected_ws_bytes > 20 * 1024 * 1024,
        "expected encoded WS envelope > 20 MiB, got {expected_ws_bytes}"
    );

    let (status, _, resp_body) = timeout(
        Duration::from_secs(30),
        send_raw_http_concurrent(
            proxy_addr,
            "POST",
            "/v1/chat/completions",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            Some(&large_body),
        ),
    )
    .await
    .expect("large request should complete promptly");
    assert_eq!(status, 200, "expected 200, got body: {resp_body}");
    let parsed: Value = serde_json::from_str(resp_body.trim()).unwrap();
    assert_eq!(parsed["received_bytes"], large_body.len());

    // Also verify a >16 MiB non-streaming response coming back from the worker.
    let (resp_status, _, large_resp_body) = timeout(
        Duration::from_secs(30),
        send_raw_http_concurrent(
            proxy_addr,
            "POST",
            "/v1/large-response",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            Some(r#"{"model":"m1","stream":false}"#),
        ),
    )
    .await
    .expect("large response should complete promptly");
    assert_eq!(resp_status, 200);
    assert!(large_resp_body.len() > 17 * 1024 * 1024);

    // Worker must have stayed on the exact same connection throughout.
    assert_eq!(status_rx.borrow().state, WorkerConnectionState::Connected);
    assert_eq!(status_rx.borrow().worker_id, initial_worker_id);

    // Small token-count request completes immediately on the same worker.
    let (tok_status, _, tok_body) = timeout(
        Duration::from_secs(5),
        send_raw_http_concurrent(
            proxy_addr,
            "POST",
            "/v1/messages/count_tokens",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            Some(r#"{"model":"m1","messages":[{"role":"user","content":"hi"}]}"#),
        ),
    )
    .await
    .expect("small request must complete immediately");
    assert_eq!(tok_status, 200, "got: {tok_body}");
    assert!(tok_body.contains(r#""input_tokens":18"#), "got: {tok_body}");
    assert_eq!(status_rx.borrow().worker_id, initial_worker_id);

    let _ = shutdown_tx.send(true);
    let _ = worker_task.await;
}

/// Issue #345: Requests exceeding the configured HTTP body limit (via either
/// `Content-Length` or chunked transfer encoding, unary or streaming) must fail
/// immediately with final HTTP 413 including the applicable limit, keep the
/// worker connected, and allow an immediately following small request to
/// succeed on the exact same worker.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn oversized_http_body_returns_final_413_and_same_worker_serves_next_small_request() {
    let backend_calls = Arc::new(AtomicUsize::new(0));
    let backend_calls_clone = Arc::clone(&backend_calls);

    let backend = Router::new().fallback(any(move |OriginalUri(uri): OriginalUri| {
        let calls = Arc::clone(&backend_calls_clone);
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            if uri.path() == "/v1/messages/count_tokens" {
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"input_tokens":18}"#))
                    .unwrap()
            } else {
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"ok":true}"#))
                    .unwrap()
            }
        }
    }));

    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(backend_listener, backend).await.unwrap();
    });

    let max_body_bytes = 64 * 1024;
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
            .with_max_body_bytes(max_body_bytes)
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let (status_tx, mut status_rx) = watch::channel(WorkerStatusSnapshot::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: api_key.clone(),
        worker_name: "w-http-limit".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 1,
        backend_base_url: format!("http://{backend_addr}"),
        endpoint_prefixes: vec![],
    })
    .with_status_sender(status_tx)
    .with_shutdown_rx(shutdown_rx);

    let worker_task = tokio::spawn(async move {
        let _ = daemon.run_with_reconnect().await;
    });
    wait_for_connected(&mut status_rx).await;
    let initial_worker_id = status_rx.borrow().worker_id.clone();

    let oversized_body = format!(
        r#"{{"model":"m1","stream":false,"messages":[{{"role":"user","content":"{}"}}]}}"#,
        "x".repeat(80 * 1024)
    );

    // 1. Oversized request with Content-Length -> HTTP 413 JSON with limit.
    let (status, _, body) = send_raw_http_concurrent(
        proxy_addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        Some(&oversized_body),
    )
    .await;
    assert_eq!(status, 413, "expected 413, got body: {body}");
    let json: Value = serde_json::from_str(body.trim()).expect("413 body must be JSON");
    assert_eq!(json["error"]["type"], "payload_too_large");
    assert_eq!(json["error"]["limit_bytes"], max_body_bytes);
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("64 KiB"),
        "expected human-readable limit in message: {json}"
    );

    // 2. Oversized chunked request (no Content-Length) -> HTTP 413 JSON with limit.
    let (chunked_status, _, chunked_body) = send_chunked_http_concurrent(
        proxy_addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        &oversized_body,
    )
    .await;
    assert_eq!(chunked_status, 413, "expected 413, got: {chunked_body}");
    let chunked_json: Value = serde_json::from_str(chunked_body.trim()).unwrap();
    assert_eq!(chunked_json["error"]["type"], "payload_too_large");
    assert_eq!(chunked_json["error"]["limit_bytes"], max_body_bytes);

    // Neither oversized request reached the backend or disconnected the worker.
    assert_eq!(backend_calls.load(Ordering::SeqCst), 0);
    assert_eq!(status_rx.borrow().state, WorkerConnectionState::Connected);
    assert_eq!(status_rx.borrow().worker_id, initial_worker_id);

    // 3. Immediately following small request succeeds on the exact same worker.
    let (tok_status, _, tok_body) = timeout(
        Duration::from_secs(5),
        send_raw_http_concurrent(
            proxy_addr,
            "POST",
            "/v1/messages/count_tokens",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            Some(r#"{"model":"m1","messages":[{"role":"user","content":"hi"}]}"#),
        ),
    )
    .await
    .expect("small request must complete immediately after 413");
    assert_eq!(tok_status, 200, "got: {tok_body}");
    assert!(tok_body.contains(r#""input_tokens":18"#), "got: {tok_body}");
    assert_eq!(backend_calls.load(Ordering::SeqCst), 1);
    assert_eq!(status_rx.borrow().worker_id, initial_worker_id);

    let _ = shutdown_tx.send(true);
    let _ = worker_task.await;
}

/// Issue #345: When a request fits within the HTTP body limit but JSON
/// string-escaping / WebSocket envelope overhead pushes the serialized
/// `Request` frame past the server's WebSocket limit, BOTH unary and streaming
/// requests must fail immediately with final HTTP 413 (never 200 SSE) while
/// keeping the worker connected for immediate subsequent requests.
#[tokio::test]
async fn encoding_overhead_exceeding_ws_limit_returns_final_413_and_keeps_worker_connected() {
    let backend_calls = Arc::new(AtomicUsize::new(0));
    let backend_calls_clone = Arc::clone(&backend_calls);

    let backend = Router::new().fallback(any(move || {
        let calls = Arc::clone(&backend_calls_clone);
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"input_tokens":18}"#))
                .unwrap()
        }
    }));

    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(backend_listener, backend).await.unwrap();
    });

    let max_body_bytes = 64 * 1024;
    let max_ws_bytes = 70 * 1024;
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
            .with_max_body_bytes(max_body_bytes)
            .with_max_ws_message_bytes(max_ws_bytes)
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let (status_tx, mut status_rx) = watch::channel(WorkerStatusSnapshot::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: api_key.clone(),
        worker_name: "w-encoding-limit".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 1,
        backend_base_url: format!("http://{backend_addr}"),
        endpoint_prefixes: vec![],
    })
    .with_max_ws_message_bytes(max_ws_bytes)
    .with_status_sender(status_tx)
    .with_shutdown_rx(shutdown_rx);

    let worker_task = tokio::spawn(async move {
        let _ = daemon.run_with_reconnect().await;
    });
    wait_for_connected(&mut status_rx).await;
    let initial_worker_id = status_rx.borrow().worker_id.clone();

    // ~50 KiB raw HTTP body (< 64 KiB HTTP limit), filled with `\"` so JSON
    // string-escaping inside `RequestMessage.body` doubles it to ~100 KiB (> 70 KiB WS limit).
    let escaped_quotes = r#"\""#.repeat(25 * 1024);
    for is_streaming in [false, true] {
        let body = format!(
            r#"{{"model":"m1","stream":{is_streaming},"messages":[{{"role":"user","content":"{escaped_quotes}"}}]}}"#
        );
        assert!(body.len() < max_body_bytes);

        let (status, _, resp_body) = send_raw_http_concurrent(
            proxy_addr,
            "POST",
            "/v1/chat/completions",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            Some(&body),
        )
        .await;
        assert_eq!(
            status, 413,
            "expected 413 for stream={is_streaming}, got: {resp_body}"
        );
        let json: Value = serde_json::from_str(resp_body.trim()).unwrap();
        assert_eq!(json["error"]["type"], "payload_too_large");
        assert_eq!(json["error"]["limit_bytes"], max_ws_bytes);
        assert!(json["error"]["actual_bytes"].as_u64().unwrap() > max_ws_bytes as u64);
    }

    assert_eq!(backend_calls.load(Ordering::SeqCst), 0);
    assert_eq!(status_rx.borrow().state, WorkerConnectionState::Connected);
    assert_eq!(status_rx.borrow().worker_id, initial_worker_id);

    // Small request succeeds immediately on the exact same worker.
    let (ok_status, _, ok_body) = timeout(
        Duration::from_secs(5),
        send_raw_http_concurrent(
            proxy_addr,
            "POST",
            "/v1/messages/count_tokens",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            Some(r#"{"model":"m1","messages":[{"role":"user","content":"hi"}]}"#),
        ),
    )
    .await
    .expect("small request should complete immediately");
    assert_eq!(ok_status, 200, "got: {ok_body}");
    assert!(ok_body.contains(r#""input_tokens":18"#));
    assert_eq!(backend_calls.load(Ordering::SeqCst), 1);
    assert_eq!(status_rx.borrow().worker_id, initial_worker_id);

    let _ = shutdown_tx.send(true);
    let _ = worker_task.await;
}

/// Issue #345: When connected worker(s) advertise a smaller WebSocket limit — or
/// omit `max_ws_message_bytes` (legacy v0.1.9 workers capped at 16 MiB) — the
/// server must reject oversized requests with final HTTP 413 citing the worker's
/// limit, never transmit the oversized frame, keep the worker connected, and
/// serve an immediately following small request on that same worker.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn worker_smaller_and_legacy_limits_reject_with_final_413_without_disconnecting() {
    let backend_calls = Arc::new(AtomicUsize::new(0));
    let backend_calls_clone = Arc::clone(&backend_calls);

    let backend = Router::new().fallback(any(move || {
        let calls = Arc::clone(&backend_calls_clone);
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"input_tokens":18}"#))
                .unwrap()
        }
    }));

    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(backend_listener, backend).await.unwrap();
    });

    // Part 1: Upgraded worker explicitly configured with a tighter 32 KiB WS limit.
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let worker_limit = 32 * 1024;
    let (status_tx, mut status_rx) = watch::channel(WorkerStatusSnapshot::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: api_key.clone(),
        worker_name: "small-limit-worker".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 1,
        backend_base_url: format!("http://{backend_addr}"),
        endpoint_prefixes: vec![],
    })
    .with_max_ws_message_bytes(worker_limit)
    .with_status_sender(status_tx)
    .with_shutdown_rx(shutdown_rx);

    let worker_task = tokio::spawn(async move {
        let _ = daemon.run_with_reconnect().await;
    });
    wait_for_connected(&mut status_rx).await;
    let initial_worker_id = status_rx.borrow().worker_id.clone();

    let too_big_for_worker = format!(
        r#"{{"model":"m1","stream":false,"messages":[{{"role":"user","content":"{}"}}]}}"#,
        "z".repeat(40 * 1024)
    );
    let (status, _, body) = send_raw_http_concurrent(
        proxy_addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        Some(&too_big_for_worker),
    )
    .await;
    assert_eq!(status, 413, "expected 413, got: {body}");
    let json: Value = serde_json::from_str(body.trim()).unwrap();
    assert_eq!(json["error"]["type"], "payload_too_large");
    assert_eq!(json["error"]["limit_bytes"], worker_limit);
    assert_eq!(backend_calls.load(Ordering::SeqCst), 0);
    assert_eq!(status_rx.borrow().state, WorkerConnectionState::Connected);
    assert_eq!(status_rx.borrow().worker_id, initial_worker_id);

    // Immediate small request completes on the exact same worker.
    let (ok_status, _, ok_body) = timeout(
        Duration::from_secs(5),
        send_raw_http_concurrent(
            proxy_addr,
            "POST",
            "/v1/messages/count_tokens",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            Some(r#"{"model":"m1","messages":[{"role":"user","content":"hi"}]}"#),
        ),
    )
    .await
    .expect("small request should succeed immediately");
    assert_eq!(ok_status, 200, "got: {ok_body}");
    assert!(ok_body.contains(r#""input_tokens":18"#));
    assert_eq!(status_rx.borrow().worker_id, initial_worker_id);

    let _ = shutdown_tx.send(true);
    let _ = worker_task.await;

    // Part 2: Legacy v0.1.9 worker (default tungstenite 16 MiB frame limit,
    // omitting `max_ws_message_bytes` in RegisterMessage). A worker that old
    // sends its API key in the `x-worker-secret` header and nowhere else.
    let mut req = format!("ws://{proxy_addr}/v1/worker/connect?provider=local")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("x-worker-secret", api_key.parse().unwrap());
    let (mut legacy_ws, _) = connect_async(req).await.unwrap();
    let legacy_reg = serde_json::to_string(&WorkerToServerMessage::Register(RegisterMessage {
        worker_name: "legacy-v019-worker".to_string(),
        models: vec!["legacy-m1".to_string()],
        max_concurrent: 1,
        protocol_version: Some("2026-04-bridge-v1".to_string()),
        current_load: Some(0),
        endpoint_prefixes: vec![],
        model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
        max_ws_message_bytes: None,
    }))
    .unwrap();
    legacy_ws
        .send(Message::Text(legacy_reg.into()))
        .await
        .unwrap();
    let ack = legacy_ws.next().await.unwrap().unwrap();
    assert!(matches!(ack, Message::Text(_)));

    // 17 MiB request exceeds legacy 16 MiB ceiling -> immediate 413, never sent to legacy_ws!
    let legacy_oversized = format!(
        r#"{{"model":"legacy-m1","stream":false,"messages":[{{"role":"user","content":"{}"}}]}}"#,
        "q".repeat(17 * 1024 * 1024)
    );
    let (legacy_413_status, _, legacy_413_body) = send_raw_http_concurrent(
        proxy_addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        Some(&legacy_oversized),
    )
    .await;
    assert_eq!(legacy_413_status, 413, "got: {legacy_413_body}");
    let legacy_json: Value = serde_json::from_str(legacy_413_body.trim()).unwrap();
    assert_eq!(
        legacy_json["error"]["limit_bytes"],
        modelrelay_protocol::LEGACY_MAX_WS_MESSAGE_BYTES
    );

    // Small request immediately arrives on the exact same legacy WebSocket and succeeds!
    let small_http = tokio::spawn(async move {
        send_raw_http_concurrent(
            proxy_addr,
            "POST",
            "/v1/messages/count_tokens",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            Some(r#"{"model":"legacy-m1","messages":[{"role":"user","content":"hi"}]}"#),
        )
        .await
    });

    let ws_msg = timeout(Duration::from_secs(5), legacy_ws.next())
        .await
        .expect("legacy worker must still be alive and receive small request")
        .unwrap()
        .expect("no Space limit exceeded error on legacy worker");
    let Message::Text(req_text) = ws_msg else {
        panic!("expected text Request on legacy worker");
    };
    let ServerToWorkerMessage::Request(dispatched) = serde_json::from_str(&req_text).unwrap()
    else {
        panic!("expected Request message");
    };
    assert_eq!(dispatched.endpoint_path, "/v1/messages/count_tokens");

    let complete = serde_json::to_string(&WorkerToServerMessage::ResponseComplete(
        modelrelay_protocol::ResponseCompleteMessage {
            request_id: dispatched.request_id,
            status_code: 200,
            headers: modelrelay_protocol::HeaderMap::from([(
                "content-type".to_string(),
                "application/json".to_string(),
            )]),
            body: Some(r#"{"input_tokens":18}"#.to_string()),
            token_counts: None,
        },
    ))
    .unwrap();
    legacy_ws
        .send(Message::Text(complete.into()))
        .await
        .unwrap();

    let (small_status, _, small_body) = small_http.await.unwrap();
    assert_eq!(small_status, 200, "got: {small_body}");
    assert!(small_body.contains(r#""input_tokens":18"#));
}

/// Issue #345: Mixed worker fleet with different WebSocket limits must route
/// large payloads only to workers whose advertised limit accommodates them,
/// leaving smaller-limit workers connected and available.
#[tokio::test]
async fn mixed_fleet_routes_large_payload_only_to_capable_worker() {
    let spawn_tagged_backend = |tag: &'static str| async move {
        let app = Router::new()
            .fallback(any(move || async move {
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(format!(r#"{{"worker":"{tag}"}}"#)))
                    .unwrap()
            }))
            .layer(axum::extract::DefaultBodyLimit::disable());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    };

    let small_backend = spawn_tagged_backend("small").await;
    let large_backend = spawn_tagged_backend("large").await;

    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let (tx_small, mut rx_small) = watch::channel(WorkerStatusSnapshot::default());
    let (stop_small, stop_rx_small) = watch::channel(false);
    let daemon_small = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: api_key.clone(),
        worker_name: "small-worker".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 2,
        backend_base_url: format!("http://{small_backend}"),
        endpoint_prefixes: vec![],
    })
    .with_max_ws_message_bytes(32 * 1024)
    .with_status_sender(tx_small)
    .with_shutdown_rx(stop_rx_small);
    let task_small = tokio::spawn(async move {
        let _ = daemon_small.run_with_reconnect().await;
    });
    wait_for_connected(&mut rx_small).await;
    let small_wid = rx_small.borrow().worker_id.clone();

    let (tx_large, mut rx_large) = watch::channel(WorkerStatusSnapshot::default());
    let (stop_large, stop_rx_large) = watch::channel(false);
    let daemon_large = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: api_key.clone(),
        worker_name: "large-worker".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 2,
        backend_base_url: format!("http://{large_backend}"),
        endpoint_prefixes: vec![],
    })
    .with_max_ws_message_bytes(512 * 1024)
    .with_status_sender(tx_large)
    .with_shutdown_rx(stop_rx_large);
    let task_large = tokio::spawn(async move {
        let _ = daemon_large.run_with_reconnect().await;
    });
    wait_for_connected(&mut rx_large).await;

    // 60 KiB request exceeds small-worker (32 KiB) but fits large-worker (512 KiB).
    let medium_body = format!(
        r#"{{"model":"m1","stream":false,"messages":[{{"role":"user","content":"{}"}}]}}"#,
        "m".repeat(60 * 1024)
    );
    let (status, _, body) = send_raw_http_concurrent(
        proxy_addr,
        "POST",
        "/v1/chat/completions",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        Some(&medium_body),
    )
    .await;
    assert_eq!(status, 200, "got: {body}");
    assert!(
        body.contains(r#""worker":"large""#),
        "expected large worker, got: {body}"
    );
    assert_eq!(rx_small.borrow().state, WorkerConnectionState::Connected);
    assert_eq!(rx_small.borrow().worker_id, small_wid);

    let _ = stop_small.send(true);
    let _ = stop_large.send(true);
    let _ = task_small.await;
    let _ = task_large.await;
}

/// Issue #345 defense-in-depth: If a peer or intermediate proxy closes a worker
/// WebSocket with RFC 6455 close code `1009` (`Message Too Big`), the oversized
/// in-flight request fails as final HTTP 413 (no requeue storm), while an
/// innocent smaller sibling request is requeued cleanly onto a healthy peer.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn close_1009_fails_oversized_request_as_final_413_and_requeues_small_sibling() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let worker_auth = auth.as_str();
    let connect_raw = |name: &'static str, max_concurrent: u32| async move {
        let mut req = format!("ws://{proxy_addr}/v1/worker/connect?provider=local")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("authorization", worker_auth.parse().unwrap());
        let (mut ws, _) = connect_async(req).await.unwrap();
        let reg = serde_json::to_string(&WorkerToServerMessage::Register(RegisterMessage {
            worker_name: name.to_string(),
            models: vec!["m1".to_string()],
            max_concurrent,
            protocol_version: Some("2026-04-bridge-v1".to_string()),
            current_load: Some(0),
            endpoint_prefixes: vec![],
            model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
            max_ws_message_bytes: Some(modelrelay_protocol::DEFAULT_MAX_WS_MESSAGE_BYTES),
        }))
        .unwrap();
        ws.send(Message::Text(reg.into())).await.unwrap();
        let _ = ws.next().await.unwrap().unwrap(); // RegisterAck
        ws
    };

    let mut w1 = connect_raw("w1", 2).await;

    let big_body = format!(
        r#"{{"model":"m1","stream":false,"messages":[{{"role":"user","content":"{}"}}]}}"#,
        "b".repeat(40 * 1024)
    );
    let big_auth = auth.clone();
    let big_http = tokio::spawn(async move {
        send_raw_http_concurrent(
            proxy_addr,
            "POST",
            "/v1/chat/completions",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &big_auth),
            ],
            Some(&big_body),
        )
        .await
    });

    // Wait for w1 to receive the big request.
    let first = w1.next().await.unwrap().unwrap();
    assert!(matches!(first, Message::Text(_)));

    // Submit a small sibling request onto w1 as well (concurrency slot 2).
    let small_auth = auth.clone();
    let small_http = tokio::spawn(async move {
        send_raw_http_concurrent(
            proxy_addr,
            "POST",
            "/v1/messages/count_tokens",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &small_auth),
            ],
            Some(r#"{"model":"m1","messages":[{"role":"user","content":"hi"}]}"#),
        )
        .await
    });
    let second = w1.next().await.unwrap().unwrap();
    assert!(matches!(second, Message::Text(_)));

    // Connect a healthy backup worker w2 before w1 closes with code 1009.
    let mut w2 = connect_raw("w2", 2).await;

    // Simulate a middlebox / worker closing w1 with RFC 6455 close code 1009.
    w1.send(Message::Close(Some(
        tokio_tungstenite::tungstenite::protocol::CloseFrame {
            code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Size,
            reason: "message too big: 42000 > 16384".into(),
        },
    )))
    .await
    .unwrap();

    // The oversized request must fail immediately with final HTTP 413 (never requeued to w2!).
    let (big_status, _, big_resp) = timeout(Duration::from_secs(3), big_http)
        .await
        .expect("oversized request must fail immediately on close 1009")
        .unwrap();
    assert_eq!(big_status, 413, "expected 413, got: {big_resp}");
    let big_json: Value = serde_json::from_str(big_resp.trim()).unwrap();
    assert_eq!(big_json["error"]["type"], "payload_too_large");
    assert_eq!(big_json["error"]["limit_bytes"], 16_384);

    // Only the innocent small sibling request should be requeued onto w2!
    let w2_msg = timeout(Duration::from_secs(3), w2.next())
        .await
        .expect("small sibling must requeue onto w2")
        .unwrap()
        .unwrap();
    let Message::Text(w2_text) = w2_msg else {
        panic!("expected text Request on w2");
    };
    let ServerToWorkerMessage::Request(requeued) = serde_json::from_str(&w2_text).unwrap() else {
        panic!("expected Request on w2");
    };
    assert_eq!(requeued.endpoint_path, "/v1/messages/count_tokens");

    let ok_complete = serde_json::to_string(&WorkerToServerMessage::ResponseComplete(
        modelrelay_protocol::ResponseCompleteMessage {
            request_id: requeued.request_id,
            status_code: 200,
            headers: modelrelay_protocol::HeaderMap::from([(
                "content-type".to_string(),
                "application/json".to_string(),
            )]),
            body: Some(r#"{"input_tokens":18}"#.to_string()),
            token_counts: None,
        },
    ))
    .unwrap();
    w2.send(Message::Text(ok_complete.into())).await.unwrap();

    let (small_status, _, small_resp) = small_http.await.unwrap();
    assert_eq!(small_status, 200, "got: {small_resp}");
    assert!(small_resp.contains(r#""input_tokens":18"#));

    // Confirm w2 did NOT also receive the oversized request.
    let extra = timeout(Duration::from_millis(150), w2.next()).await;
    assert!(
        extra.is_err(),
        "oversized request must NOT be requeued to w2: {extra:?}"
    );
}

/// Issue #345 return-path guard: An oversized unary backend response must report
/// a clean `response_too_large` error without disconnecting the worker, an
/// oversized streaming chunk must split transparently, and subsequent small
/// requests must succeed on the exact same worker.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn worker_guards_oversized_unary_response_and_splits_oversized_sse_chunk() {
    let backend = Router::new().fallback(any(|OriginalUri(uri): OriginalUri| async move {
        match uri.path() {
            "/v1/huge-response" => {
                let body = format!(r#"{{"blob":"{}"}}"#, "r".repeat(48 * 1024));
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap()
            }
            "/v1/huge-stream" => {
                let big_sse = format!("data: {{\"chunk\":\"{}\"}}\n\n", "s".repeat(48 * 1024));
                let s = futures_util::stream::once(async move {
                    Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(big_sse))
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(s))
                    .unwrap()
            }
            _ => Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"input_tokens":18}"#))
                .unwrap(),
        }
    }));

    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(backend_listener, backend).await.unwrap();
    });

    let ws_limit = 32 * 1024;
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let ws_app = WorkerSocketApp::new(Arc::clone(&core));
    let (proxy_addr, api_key) = spawn_proxy(Arc::clone(&core), ws_app, |app| {
        app.with_models_provider("local")
            .with_max_body_bytes(16 * 1024)
            .with_max_ws_message_bytes(ws_limit)
    })
    .await;
    let auth = format!("Bearer {api_key}");

    let (status_tx, mut status_rx) = watch::channel(WorkerStatusSnapshot::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon = WorkerDaemon::new(WorkerDaemonConfig {
        proxy_base_url: format!("http://{proxy_addr}"),
        provider: "local".to_string(),
        api_key: api_key.clone(),
        worker_name: "outbound-guard-worker".to_string(),
        models: vec!["m1".to_string()],
        max_concurrent: 1,
        backend_base_url: format!("http://{backend_addr}"),
        endpoint_prefixes: vec![],
    })
    .with_max_ws_message_bytes(ws_limit)
    .with_status_sender(status_tx)
    .with_shutdown_rx(shutdown_rx);

    let worker_task = tokio::spawn(async move {
        let _ = daemon.run_with_reconnect().await;
    });
    wait_for_connected(&mut status_rx).await;
    let initial_worker_id = status_rx.borrow().worker_id.clone();

    // 1. Oversized unary backend response -> 502 response_too_large, worker stays connected.
    let (unary_status, _, unary_body) = send_raw_http_concurrent(
        proxy_addr,
        "POST",
        "/v1/huge-response",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        Some(r#"{"model":"m1","stream":false}"#),
    )
    .await;
    assert_eq!(unary_status, 502, "expected 502, got: {unary_body}");
    assert!(
        unary_body.contains("response_too_large"),
        "expected response_too_large error, got: {unary_body}"
    );
    assert_eq!(status_rx.borrow().state, WorkerConnectionState::Connected);
    assert_eq!(status_rx.borrow().worker_id, initial_worker_id);

    // 2. Oversized SSE chunk -> transparently split across multiple WS frames and reassembled.
    let (stream_status, _, stream_body) = send_raw_http_concurrent(
        proxy_addr,
        "POST",
        "/v1/huge-stream",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        Some(r#"{"model":"m1","stream":true}"#),
    )
    .await;
    assert_eq!(stream_status, 200);
    let decoded = decode_chunked_body(&stream_body);
    assert!(
        decoded.contains(&"s".repeat(48 * 1024)),
        "expected complete 48 KiB split SSE chunk, got {} bytes",
        decoded.len()
    );
    assert_eq!(status_rx.borrow().worker_id, initial_worker_id);

    // 3. Subsequent small token-count request succeeds immediately on the same worker.
    let (tok_status, _, tok_body) = timeout(
        Duration::from_secs(5),
        send_raw_http_concurrent(
            proxy_addr,
            "POST",
            "/v1/messages/count_tokens",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            Some(r#"{"model":"m1","messages":[{"role":"user","content":"hi"}]}"#),
        ),
    )
    .await
    .expect("small request should succeed immediately");
    assert_eq!(tok_status, 200, "got: {tok_body}");
    assert!(tok_body.contains(r#""input_tokens":18"#));
    assert_eq!(status_rx.borrow().worker_id, initial_worker_id);

    let _ = shutdown_tx.send(true);
    let _ = worker_task.await;
}
