mod support;
use support::*;

use std::{fmt::Write as _, net::SocketAddr, sync::Arc};

use futures_util::SinkExt;
use modelrelay_protocol::{
    CancelMessage, CancelReason, HeaderMap, ModelsUpdateMessage, RegisterMessage,
    ResponseChunkMessage, ResponseCompleteMessage, ServerToWorkerMessage, WorkerToServerMessage,
};
use modelrelay_server::{
    CancelReason as ProxyCancelReason, ProviderQueuePolicy, ProxyHttpApp, ProxyServerCore,
    RequestState, WorkerSocketApp, testing::account_key,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Mutex,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

/// A relay under test: where it listens, and an API key of the one account
/// these tests use. Its workers join with the key and its clients send it.
struct Relay {
    addr: SocketAddr,
    key: String,
}

async fn spawn_server() -> Relay {
    spawn_server_with_core(Arc::new(Mutex::new(ProxyServerCore::new())), true).await
}

async fn spawn_server_with_core(
    core: Arc<Mutex<ProxyServerCore>>,
    provider_enabled: bool,
) -> Relay {
    let (api_key_store, key) = account_key().await;
    let worker_socket_app = WorkerSocketApp::new(core.clone()).with_heartbeat(
        tokio::time::Duration::from_millis(100),
        tokio::time::Duration::from_millis(300),
    );
    let app = ProxyHttpApp::new(core)
        .with_api_key_store(api_key_store)
        .with_models_provider("anthropic")
        .with_provider_enabled(provider_enabled)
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

    Relay { addr, key }
}

fn assert_service_unavailable(response: &str, message: &str) {
    assert!(response.starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
    assert!(response.contains("\r\ncontent-type: text/plain; charset=utf-8\r\n"));
    assert!(response.contains("\r\nx-content-type-options: nosniff\r\n"));
    assert!(response.ends_with(&format!("{message}\n")));
}

/// Asserts that `response` refuses a request for want of a good API key.
fn assert_unauthorized(response: &str, message: &str) {
    let (head, body) = response
        .split_once("\r\n\r\n")
        .expect("split response head and body");
    assert!(
        head.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
        "expected a 401, got: {head}"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(body).expect("parse json response body"),
        serde_json::json!({"error": {"type": "auth_error", "message": message}})
    );
}

/// Asserts that the relay took nothing on for its one worker: no request
/// was queued or handed out, and the worker hears of none.
async fn assert_no_request_reached_a_worker(
    core: &Arc<Mutex<ProxyServerCore>>,
    socket: &mut TestSocket,
) {
    {
        let core = core.lock().await;
        assert_eq!(core.request_state("request-1"), None);
        assert_eq!(core.queued_request_ids("anthropic"), Vec::<String>::new());
        assert_eq!(core.worker_ids_for_provider("anthropic"), ["worker-1"]);
        assert_eq!(
            core.worker_in_flight_request_ids("worker-1"),
            Vec::<String>::new()
        );
    }
    let heard = timeout(
        std::time::Duration::from_millis(150),
        next_server_message(socket, "message to a worker that was asked nothing"),
    )
    .await;
    assert!(
        heard.is_err(),
        "a refused request must not reach a worker: {heard:?}"
    );
}

/// A worker's request to join the relay's account, with the account's API
/// key sent as workers send it.
fn worker_connect_request(relay: &Relay) -> http::Request<()> {
    let mut request = format!("ws://{}/v1/worker/connect?provider=anthropic", relay.addr)
        .into_client_request()
        .expect("build websocket request");
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", relay.key)
            .parse()
            .expect("parse authorization header"),
    );
    request
}

/// A worker's request to join with `key` in the header that workers up to
/// 0.1.15 send their API key in.
fn legacy_worker_connect_request(addr: SocketAddr, key: &str) -> http::Request<()> {
    let mut request = format!("ws://{addr}/v1/worker/connect?provider=anthropic")
        .into_client_request()
        .expect("build websocket request");
    request.headers_mut().insert(
        "x-worker-secret",
        key.parse().expect("parse x-worker-secret header"),
    );
    request
}

async fn register_test_worker(socket: &mut TestSocket) {
    let register = WorkerToServerMessage::Register(RegisterMessage {
        worker_name: "gpu-box-a".to_string(),
        models: vec!["claude-3-5-sonnet-20241022".to_string()],
        max_concurrent: 1,
        protocol_version: Some("2026-04-bridge-v1".to_string()),
        current_load: Some(0),
        endpoint_prefixes: vec![],
        model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
        max_ws_message_bytes: Some(modelrelay_protocol::DEFAULT_MAX_WS_MESSAGE_BYTES),
    });
    let register_payload = serde_json::to_string(&register).expect("serialize register");

    socket
        .send(Message::Text(register_payload.into()))
        .await
        .expect("send register");

    let ServerToWorkerMessage::RegisterAck(_) = next_server_message(socket, "register_ack").await
    else {
        panic!("expected register_ack message");
    };
}

/// Posts `body` to `/v1/messages` with exactly `headers`, and returns the
/// connection the response comes on.
///
/// The request is written out before the future is made, so the future
/// borrows nothing and can be spawned.
fn open_request_with_headers(
    addr: SocketAddr,
    body: &str,
    headers: &[(&str, &str)],
) -> impl Future<Output = TcpStream> + use<> {
    let mut request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        write!(request, "{name}: {value}\r\n").expect("append http request header");
    }
    request.push_str("\r\n");
    request.push_str(body);

    async move {
        let mut stream = TcpStream::connect(addr)
            .await
            .expect("connect to test server");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write http request");
        stream
    }
}

/// Posts `body` as a client of the relay's account does, with its API key
/// ahead of `headers`, and returns the connection the response comes on.
/// The key goes in `x-api-key`, where Anthropic's clients put theirs.
fn open_messages_request(
    relay: &Relay,
    body: &str,
    headers: &[(&str, &str)],
) -> impl Future<Output = TcpStream> + use<> {
    let mut with_key = vec![("x-api-key", relay.key.as_str())];
    with_key.extend_from_slice(headers);
    open_request_with_headers(relay.addr, body, &with_key)
}

/// Posts `body` as a client of the relay's account does and returns the
/// whole response.
fn post_messages(
    relay: &Relay,
    body: &str,
    headers: &[(&str, &str)],
) -> impl Future<Output = String> + use<> {
    let opened = open_messages_request(relay, body, headers);
    async move { read_http_response(&mut opened.await).await }
}

fn assert_messages_response(response: &str, worker_backend: &str, body: &str) {
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.contains("\r\nanthropic-version: 2023-06-01\r\n"));
    assert!(response.contains("\r\ncontent-type: application/json\r\n"));
    assert!(response.contains(&format!("\r\nx-worker-backend: {worker_backend}\r\n")));
    assert!(response.ends_with(body));
}

async fn send_response_chunk(socket: &mut TestSocket, request_id: &str, chunk: &str) {
    let message = WorkerToServerMessage::ResponseChunk(ResponseChunkMessage {
        request_id: request_id.to_string(),
        chunk: chunk.to_string(),
    });
    let payload = serde_json::to_string(&message).expect("serialize response_chunk");

    socket
        .send(Message::Text(payload.into()))
        .await
        .expect("send response_chunk");
}

async fn send_models_update(socket: &mut TestSocket, models: Vec<String>, current_load: u32) {
    let message = WorkerToServerMessage::ModelsUpdate(ModelsUpdateMessage {
        models,
        current_load,
        model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
    });
    let payload = serde_json::to_string(&message).expect("serialize models_update");

    socket
        .send(Message::Text(payload.into()))
        .await
        .expect("send models_update");
}

async fn send_response_complete(
    socket: &mut TestSocket,
    request_id: &str,
    worker_backend: &str,
    body: &str,
) {
    let message = WorkerToServerMessage::ResponseComplete(ResponseCompleteMessage {
        request_id: request_id.to_string(),
        status_code: 200,
        headers: HeaderMap::from([
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ("content-type".to_string(), "application/json".to_string()),
            ("x-worker-backend".to_string(), worker_backend.to_string()),
        ]),
        body: Some(body.to_string()),
        token_counts: None,
    });
    let payload = serde_json::to_string(&message).expect("serialize response_complete");

    socket
        .send(Message::Text(payload.into()))
        .await
        .expect("send response_complete");
}

async fn assert_timed_out_request_state(core: &Arc<Mutex<ProxyServerCore>>, request_id: &str) {
    let core = core.lock().await;
    assert_eq!(
        core.request_state(request_id),
        Some(RequestState::InFlight {
            worker_id: "worker-1".to_string(),
            cancellation: Some(ProxyCancelReason::RequestTimedOut),
        })
    );
    assert_eq!(core.request_state("request-2"), Some(RequestState::Queued));
    assert_eq!(
        core.queued_request_ids("anthropic"),
        vec!["request-2".to_string()]
    );
}

async fn assert_timeout_keeps_http_clients_pending(
    first_http_request: &mut tokio::task::JoinHandle<String>,
    second_http_stream: &mut TcpStream,
) {
    assert!(
        timeout(std::time::Duration::from_millis(200), first_http_request)
            .await
            .is_err(),
        "timed-out in-flight HTTP request should remain pending until the worker completes it"
    );
    assert!(
        timeout(
            std::time::Duration::from_millis(200),
            read_until_contains(second_http_stream, "HTTP/1.1"),
        )
        .await
        .is_err(),
        "queued follow-up HTTP request should remain pending while the timed-out request is uncleared"
    );
}

async fn connect_and_register_replacement_worker(relay: &Relay) -> TestSocket {
    let (mut socket, _) = connect_async(worker_connect_request(relay))
        .await
        .expect("connect second websocket");
    register_test_worker(&mut socket).await;
    send_models_update(
        &mut socket,
        vec!["claude-3-5-sonnet-20241022".to_string()],
        0,
    )
    .await;
    socket
}

#[tokio::test]
async fn worker_backed_messages_route_forwards_anthropic_request_and_preserves_response() {
    let relay = spawn_server().await;
    let (mut socket, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect websocket");
    register_test_worker(&mut socket).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"hello from messages"}]}"#;
    let http_request = tokio::spawn(post_messages(
        &relay,
        body,
        &[
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "tools-2024-04-04"),
        ],
    ));

    let ServerToWorkerMessage::Request(request) =
        next_server_message(&mut socket, "worker request").await
    else {
        panic!("expected worker request message");
    };

    assert_eq!(request.model, "claude-3-5-sonnet-20241022");
    assert_eq!(request.endpoint_path, "/v1/messages");
    assert!(!request.is_streaming);
    assert_eq!(request.body, body);
    assert!(
        !request.headers.contains_key("x-api-key"),
        "the client's API key is the relay's to check and is never passed on to a worker"
    );
    assert_eq!(
        request.headers,
        HeaderMap::from([
            ("anthropic-beta".to_string(), "tools-2024-04-04".to_string()),
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ("content-type".to_string(), "application/json".to_string()),
        ])
    );

    let complete = WorkerToServerMessage::ResponseComplete(ResponseCompleteMessage {
        request_id: request.request_id,
        status_code: 200,
        headers: HeaderMap::from([
            ("content-type".to_string(), "application/json".to_string()),
            ("anthropic-beta".to_string(), "tools-2024-04-04".to_string()),
            ("x-worker-backend".to_string(), "gpu-box-a".to_string()),
        ]),
        body: Some(
            r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"hello"}]}"#
                .to_string(),
        ),
        token_counts: None,
    });
    let complete_payload = serde_json::to_string(&complete).expect("serialize response_complete");

    socket
        .send(Message::Text(complete_payload.into()))
        .await
        .expect("send response_complete");

    let response = http_request.await.expect("join http request task");
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.contains("\r\ncontent-type: application/json\r\n"));
    assert!(response.contains("\r\nanthropic-beta: tools-2024-04-04\r\n"));
    assert!(response.contains("\r\nx-worker-backend: gpu-box-a\r\n"));
    assert!(response.ends_with(
        r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"hello"}]}"#
    ));
}

#[tokio::test]
async fn worker_backed_messages_route_preserves_upstream_http_error() {
    let relay = spawn_server().await;
    let (mut socket, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect websocket");
    register_test_worker(&mut socket).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"bad request"}]}"#;
    let http_request = tokio::spawn(post_messages(
        &relay,
        body,
        &[("anthropic-version", "2023-06-01")],
    ));

    let ServerToWorkerMessage::Request(request) =
        next_server_message(&mut socket, "worker request").await
    else {
        panic!("expected worker request message");
    };

    let error_body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"upstream rejected the payload"}}"#;
    let complete = WorkerToServerMessage::ResponseComplete(ResponseCompleteMessage {
        request_id: request.request_id,
        status_code: 429,
        headers: HeaderMap::from([
            ("content-type".to_string(), "application/json".to_string()),
            ("retry-after".to_string(), "7".to_string()),
            (
                "x-upstream-request-id".to_string(),
                "req-upstream-123".to_string(),
            ),
        ]),
        body: Some(error_body.to_string()),
        token_counts: None,
    });
    let complete_payload = serde_json::to_string(&complete).expect("serialize response_complete");

    socket
        .send(Message::Text(complete_payload.into()))
        .await
        .expect("send response_complete");

    let response = http_request.await.expect("join http request task");
    assert!(response.starts_with("HTTP/1.1 429 Too Many Requests\r\n"));
    assert!(response.contains("\r\ncontent-type: application/json\r\n"));
    assert!(response.contains("\r\nretry-after: 7\r\n"));
    assert!(response.contains("\r\nx-upstream-request-id: req-upstream-123\r\n"));
    assert!(response.ends_with(error_body));
}

#[tokio::test]
async fn worker_backed_messages_route_streams_live_anthropic_sse_events() {
    let relay = spawn_server().await;
    let (mut socket, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect websocket");
    register_test_worker(&mut socket).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","stream":true,"max_tokens":64,"messages":[{"role":"user","content":"hello from messages"}]}"#;
    let mut http_stream =
        open_messages_request(&relay, body, &[("anthropic-version", "2023-06-01")]).await;

    let ServerToWorkerMessage::Request(request) =
        next_server_message(&mut socket, "streaming worker request").await
    else {
        panic!("expected worker request message");
    };

    assert_eq!(request.endpoint_path, "/v1/messages");
    assert!(request.is_streaming);
    assert_eq!(request.body, body);

    send_response_chunk(
        &mut socket,
        &request.request_id,
        "event: message_start\ndata: {\"type\":\"message_start\"}\n\n",
    )
    .await;

    let first_fragment = read_until_contains(
        &mut http_stream,
        "event: message_start\ndata: {\"type\":\"message_start\"}\n\n",
    )
    .await;
    assert!(first_fragment.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(first_fragment.contains("\r\ncontent-type: text/event-stream\r\n"));
    assert!(
        first_fragment.contains("event: message_start\ndata: {\"type\":\"message_start\"}\n\n")
    );
    assert!(!first_fragment.contains("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));

    send_response_chunk(
        &mut socket,
        &request.request_id,
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
    )
    .await;
    send_response_chunk(
        &mut socket,
        &request.request_id,
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    )
    .await;

    let complete = WorkerToServerMessage::ResponseComplete(ResponseCompleteMessage {
        request_id: request.request_id,
        status_code: 200,
        headers: HeaderMap::from([("content-type".to_string(), "text/event-stream".to_string())]),
        body: Some(String::new()),
        token_counts: None,
    });
    let complete_payload = serde_json::to_string(&complete).expect("serialize response_complete");

    socket
        .send(Message::Text(complete_payload.into()))
        .await
        .expect("send response_complete");

    let mut rest = Vec::new();
    http_stream
        .read_to_end(&mut rest)
        .await
        .expect("read streaming http response");
    let full_response = first_fragment + &String::from_utf8(rest).expect("http response is utf8");

    assert!(full_response.contains(
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n"
    ));
    assert!(full_response.contains("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));
    assert!(full_response.ends_with("0\r\n\r\n"));
}

#[tokio::test]
async fn worker_backed_messages_route_cancels_in_flight_request_when_http_client_disconnects() {
    let relay = spawn_server().await;
    let (mut socket, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect websocket");
    register_test_worker(&mut socket).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"cancel me"}]}"#;
    let mut http_stream =
        open_messages_request(&relay, body, &[("anthropic-version", "2023-06-01")]).await;

    let ServerToWorkerMessage::Request(request) =
        next_server_message(&mut socket, "worker request").await
    else {
        panic!("expected worker request message");
    };

    http_stream
        .shutdown()
        .await
        .expect("shutdown disconnected http client");
    drop(http_stream);

    assert_eq!(
        next_server_message(&mut socket, "worker cancel").await,
        ServerToWorkerMessage::Cancel(CancelMessage {
            request_id: request.request_id,
            reason: CancelReason::ClientDisconnect,
        })
    );
}

#[tokio::test]
async fn worker_backed_messages_route_times_out_in_flight_request_before_redispatching_queued_work()
{
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let relay = spawn_server_with_core(core.clone(), true).await;

    let (mut socket, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect websocket");
    register_test_worker(&mut socket).await;

    let first_body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"time out before completion"}]}"#;
    let second_body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"stay queued until timeout clears"}]}"#;

    let mut first_http_request = tokio::spawn(post_messages(
        &relay,
        first_body,
        &[("anthropic-version", "2023-06-01")],
    ));
    let ServerToWorkerMessage::Request(first_request) =
        next_server_message(&mut socket, "first worker request").await
    else {
        panic!("expected first worker request message");
    };
    assert_eq!(first_request.body, first_body);

    let mut second_http_stream =
        open_messages_request(&relay, second_body, &[("anthropic-version", "2023-06-01")]).await;
    wait_for_request_state(&core, "request-2", RequestState::Queued).await;

    {
        let mut core = core.lock().await;
        assert_eq!(
            core.cancel_request(
                &first_request.request_id,
                ProxyCancelReason::RequestTimedOut
            ),
            Some(modelrelay_server::CancellationOutcome::WorkerCancelSent(
                modelrelay_server::WorkerCancelSignal {
                    worker_id: "worker-1".to_string(),
                    request_id: first_request.request_id.clone(),
                    reason: ProxyCancelReason::RequestTimedOut,
                }
            ))
        );
    }
    assert_timed_out_request_state(&core, &first_request.request_id).await;
    assert_worker_emits_single_timeout_cancel_and_stays_idle(
        &mut socket,
        &first_request.request_id,
    )
    .await;
    assert_timeout_keeps_http_clients_pending(&mut first_http_request, &mut second_http_stream)
        .await;

    send_response_complete(
        &mut socket,
        &first_request.request_id,
        "gpu-box-a",
        r#"{"id":"msg_timeout_1","type":"message","role":"assistant","content":[],"model":"claude-3-5-sonnet-20241022","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":4}}"#,
    )
    .await;

    let _first_response = timeout(std::time::Duration::from_secs(2), &mut first_http_request)
        .await
        .expect("first timed-out http request completed before timeout")
        .expect("join first timed-out http request task");

    {
        let core = core.lock().await;
        assert_eq!(core.request_state("request-2"), Some(RequestState::Queued));
        assert_eq!(
            core.queued_request_ids("anthropic"),
            vec!["request-2".to_string()]
        );
    }

    assert_worker_socket_closes(&mut socket).await;
    let mut replacement_socket = connect_and_register_replacement_worker(&relay).await;

    let ServerToWorkerMessage::Request(second_request) = next_server_message(
        &mut replacement_socket,
        "queued worker request after timeout clears",
    )
    .await
    else {
        panic!("expected queued worker request after timeout clears");
    };
    assert_eq!(second_request.request_id, "request-2");
    assert_eq!(second_request.endpoint_path, "/v1/messages");
    assert_eq!(second_request.body, second_body);

    send_response_complete(
        &mut replacement_socket,
        &second_request.request_id,
        "gpu-box-b",
        r#"{"id":"msg_timeout_2","type":"message","role":"assistant","content":[],"model":"claude-3-5-sonnet-20241022","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":4}}"#,
    )
    .await;

    let second_response = read_http_response(&mut second_http_stream).await;
    assert_messages_response(
        &second_response,
        "gpu-box-b",
        r#"{"id":"msg_timeout_2","type":"message","role":"assistant","content":[],"model":"claude-3-5-sonnet-20241022","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":4}}"#,
    );
    assert!(
        !second_response.contains("msg_timeout_1"),
        "late output from the timed-out request should not leak into the queued follow-up response"
    );
}

#[tokio::test]
async fn worker_backed_messages_route_returns_sanitized_no_workers_error() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    {
        let mut core = core.lock().await;
        core.configure_provider_queue(
            "anthropic",
            ProviderQueuePolicy {
                max_queue_len: 0,
                queue_timeout_ticks: None,
            },
        );
    }
    let relay = spawn_server_with_core(core, true).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"hello from messages"}]}"#;
    let response = post_messages(&relay, body, &[("anthropic-version", "2023-06-01")]).await;

    assert_service_unavailable(&response, "No workers available to handle request");
    assert!(
        !response.contains("queue is full"),
        "the client boundary should not expose the raw queue rejection"
    );
}

#[tokio::test]
async fn worker_backed_messages_route_recovers_after_worker_auth_rate_limit_window_expires() {
    let relay = spawn_server().await;

    // These workers send their key as released workers do, in `x-worker-secret`.
    for _ in 0..3 {
        let (mut socket, _) = connect_async(legacy_worker_connect_request(
            relay.addr,
            "mr_live_a-key-of-no-account",
        ))
        .await
        .expect("connect websocket");
        let close_frame = next_close_frame(&mut socket, "unknown API key rejection").await;
        assert_eq!(u16::from(close_frame.code), 1008);
        assert_eq!(close_frame.reason, "worker authentication failed");
    }

    let (mut throttled_socket, _) =
        connect_async(legacy_worker_connect_request(relay.addr, &relay.key))
            .await
            .expect("connect websocket");
    let close_frame = next_close_frame(&mut throttled_socket, "auth rate limit rejection").await;
    assert_eq!(u16::from(close_frame.code), 1008);
    assert_eq!(
        close_frame.reason,
        "worker authentication temporarily rate limited"
    );

    sleep(std::time::Duration::from_millis(300)).await;

    let (mut socket, _) = connect_async(legacy_worker_connect_request(relay.addr, &relay.key))
        .await
        .expect("connect websocket");
    register_test_worker(&mut socket).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"auth cooldown expired"}]}"#;
    let http_request = tokio::spawn(post_messages(
        &relay,
        body,
        &[("anthropic-version", "2023-06-01")],
    ));

    let ServerToWorkerMessage::Request(request) =
        next_server_message(&mut socket, "messages request after auth cooldown").await
    else {
        panic!("expected request message");
    };
    assert_eq!(request.endpoint_path, "/v1/messages");
    assert_eq!(request.body, body);

    send_response_complete(
        &mut socket,
        &request.request_id,
        "gpu-box-a",
        r#"{"id":"msg_auth_expiry","type":"message","role":"assistant","content":[{"type":"text","text":"worker re-authenticated"}],"model":"claude-3-5-sonnet-20241022","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":3}}"#,
    )
    .await;

    let response = http_request.await.expect("join http request");
    assert_messages_response(
        &response,
        "gpu-box-a",
        r#"{"id":"msg_auth_expiry","type":"message","role":"assistant","content":[{"type":"text","text":"worker re-authenticated"}],"model":"claude-3-5-sonnet-20241022","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":3}}"#,
    );
}

#[tokio::test]
async fn worker_backed_messages_route_returns_sanitized_queue_timeout_error() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    {
        let mut core = core.lock().await;
        core.configure_provider_queue(
            "anthropic",
            ProviderQueuePolicy {
                max_queue_len: 1,
                queue_timeout_ticks: Some(0),
            },
        );
    }
    let relay = spawn_server_with_core(core.clone(), true).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"timeout me"}]}"#;
    let http_request = tokio::spawn(post_messages(
        &relay,
        body,
        &[("anthropic-version", "2023-06-01")],
    ));
    wait_for_request_state(&core, "request-1", RequestState::Queued).await;

    {
        let mut core = core.lock().await;
        let failures = core.expire_queue_timeouts(std::time::Instant::now());
        assert_eq!(failures.len(), 1);
    }

    let response = http_request.await.expect("join timed-out http request");
    assert_service_unavailable(&response, "Request timed out waiting for worker");
}

#[tokio::test]
async fn worker_backed_messages_route_returns_sanitized_queue_full_error() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    {
        let mut core = core.lock().await;
        core.configure_provider_queue(
            "anthropic",
            ProviderQueuePolicy {
                max_queue_len: 1,
                queue_timeout_ticks: None,
            },
        );
    }
    let relay = spawn_server_with_core(core.clone(), true).await;
    let (mut socket, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect websocket");
    register_test_worker(&mut socket).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"hello from messages"}]}"#;
    let first_request = tokio::spawn(open_messages_request(
        &relay,
        body,
        &[("anthropic-version", "2023-06-01")],
    ));
    let ServerToWorkerMessage::Request(_) =
        next_server_message(&mut socket, "first worker request").await
    else {
        panic!("expected first worker request message");
    };

    let second_request = tokio::spawn(open_messages_request(
        &relay,
        body,
        &[("anthropic-version", "2023-06-01")],
    ));
    wait_for_request_state(&core, "request-2", RequestState::Queued).await;

    let response = post_messages(&relay, body, &[("anthropic-version", "2023-06-01")]).await;
    assert_service_unavailable(&response, "Service temporarily at capacity, please retry");
    assert!(
        !response.contains("queue is full"),
        "the client boundary should not expose the raw queue-full reason"
    );

    first_request.abort();
    second_request.abort();
}

#[tokio::test]
async fn worker_backed_messages_route_returns_sanitized_provider_disabled_error() {
    let relay = spawn_server_with_core(Arc::new(Mutex::new(ProxyServerCore::new())), false).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"hello from messages"}]}"#;
    let response = post_messages(&relay, body, &[("anthropic-version", "2023-06-01")]).await;

    assert_service_unavailable(&response, "Provider is currently disabled");
    assert!(
        !response.contains("virtual provider is disabled"),
        "the compatibility boundary should use the stable disabled message"
    );
}

#[tokio::test]
async fn worker_backed_messages_route_returns_sanitized_provider_deleted_error() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let relay = spawn_server_with_core(core.clone(), true).await;

    let (mut socket, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect websocket");
    register_test_worker(&mut socket).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"delete provider while in flight"}]}"#;
    let http_request = tokio::spawn(post_messages(
        &relay,
        body,
        &[("anthropic-version", "2023-06-01")],
    ));

    let ServerToWorkerMessage::Request(_) =
        next_server_message(&mut socket, "in-flight worker request").await
    else {
        panic!("expected in-flight worker request message");
    };

    {
        let mut core = core.lock().await;
        core.delete_provider("anthropic");
    }

    let response = http_request
        .await
        .expect("join provider-deleted http request");
    assert_service_unavailable(&response, "Internal server error processing request");
    assert!(
        !response.contains("provider was deleted"),
        "the compatibility boundary should not leak the internal provider-deletion reason"
    );

    assert_worker_socket_closes(&mut socket).await;
}

#[tokio::test]
async fn worker_backed_messages_route_requeues_live_request_after_worker_disconnect() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let relay = spawn_server_with_core(core.clone(), true).await;

    let (mut socket_one, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect first websocket");
    register_test_worker(&mut socket_one).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"finish after reconnect"}]}"#;
    let http_request = tokio::spawn(post_messages(
        &relay,
        body,
        &[("anthropic-version", "2023-06-01")],
    ));

    let ServerToWorkerMessage::Request(first_request) =
        next_server_message(&mut socket_one, "first worker request").await
    else {
        panic!("expected first worker request message");
    };

    socket_one
        .close(None)
        .await
        .expect("close first worker socket");
    wait_for_request_state(&core, &first_request.request_id, RequestState::Queued).await;

    let (mut socket_two, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect second websocket");
    register_test_worker(&mut socket_two).await;
    send_models_update(
        &mut socket_two,
        vec!["claude-3-5-sonnet-20241022".to_string()],
        0,
    )
    .await;

    let ServerToWorkerMessage::Request(requeued_request) =
        next_server_message(&mut socket_two, "requeued worker request").await
    else {
        panic!("expected requeued worker request message");
    };

    assert_eq!(requeued_request.request_id, first_request.request_id);
    assert_eq!(requeued_request.endpoint_path, "/v1/messages");
    assert_eq!(requeued_request.body, body);
    assert!(
        !requeued_request.headers.contains_key("x-api-key"),
        "the client's API key is the relay's to check and is never passed on to a worker"
    );
    assert_eq!(
        requeued_request.headers,
        HeaderMap::from([
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ("content-type".to_string(), "application/json".to_string()),
        ])
    );

    let complete = WorkerToServerMessage::ResponseComplete(ResponseCompleteMessage {
        request_id: requeued_request.request_id,
        status_code: 200,
        headers: HeaderMap::from([
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ("content-type".to_string(), "application/json".to_string()),
            ("x-worker-backend".to_string(), "gpu-box-b".to_string()),
        ]),
        body: Some(
            r#"{"id":"msg_requeued","type":"message","role":"assistant","content":[],"model":"claude-3-5-sonnet-20241022","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":4}}"#.to_string(),
        ),
        token_counts: None,
    });
    let complete_payload = serde_json::to_string(&complete).expect("serialize response_complete");

    socket_two
        .send(Message::Text(complete_payload.into()))
        .await
        .expect("send response_complete");

    let response = timeout(std::time::Duration::from_secs(2), http_request)
        .await
        .expect("http request completed before timeout")
        .expect("join http request task");
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.contains("\r\nanthropic-version: 2023-06-01\r\n"));
    assert!(response.contains("\r\ncontent-type: application/json\r\n"));
    assert!(response.contains("\r\nx-worker-backend: gpu-box-b\r\n"));
    assert!(response.ends_with(
        r#"{"id":"msg_requeued","type":"message","role":"assistant","content":[],"model":"claude-3-5-sonnet-20241022","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":4}}"#
    ));
}

#[tokio::test]
async fn worker_backed_messages_route_drains_in_flight_request_before_redispatching_queued_work() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let relay = spawn_server_with_core(core.clone(), true).await;

    let (mut socket_one, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect first websocket");
    register_test_worker(&mut socket_one).await;

    let first_body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"finish before drain"}]}"#;
    let second_body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"stay queued during drain"}]}"#;
    let first_http_request = tokio::spawn(post_messages(
        &relay,
        first_body,
        &[("anthropic-version", "2023-06-01")],
    ));
    let ServerToWorkerMessage::Request(first_request) =
        next_server_message(&mut socket_one, "first worker request").await
    else {
        panic!("expected first worker request message");
    };
    assert_eq!(first_request.body, first_body);

    let mut second_http_stream =
        open_messages_request(&relay, second_body, &[("anthropic-version", "2023-06-01")]).await;
    wait_for_request_state(&core, "request-2", RequestState::Queued).await;
    begin_graceful_shutdown(&core).await;
    assert_graceful_shutdown_signal(&mut socket_one).await;
    assert_draining_worker_stays_idle(&mut socket_one).await;
    assert!(
        timeout(
            std::time::Duration::from_millis(200),
            read_until_contains(&mut second_http_stream, "HTTP/1.1"),
        )
        .await
        .is_err(),
        "queued HTTP client should remain pending until a replacement worker is available"
    );

    send_response_complete(
        &mut socket_one,
        &first_request.request_id,
        "gpu-box-a",
        r#"{"id":"msg_drain_1","type":"message","role":"assistant","content":[],"model":"claude-3-5-sonnet-20241022","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":4}}"#,
    )
    .await;

    let first_response = timeout(std::time::Duration::from_secs(2), first_http_request)
        .await
        .expect("first http request completed before timeout")
        .expect("join first http request task");
    assert_messages_response(
        &first_response,
        "gpu-box-a",
        r#"{"id":"msg_drain_1","type":"message","role":"assistant","content":[],"model":"claude-3-5-sonnet-20241022","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":4}}"#,
    );
    assert_post_drain_close(&mut socket_one).await;

    {
        let core = core.lock().await;
        assert_eq!(core.request_state("request-2"), Some(RequestState::Queued));
        assert_eq!(
            core.queued_request_ids("anthropic"),
            vec!["request-2".to_string()]
        );
    }

    let mut socket_two = connect_and_register_replacement_worker(&relay).await;

    let ServerToWorkerMessage::Request(second_request) =
        next_server_message(&mut socket_two, "queued worker request after drain").await
    else {
        panic!("expected queued worker request after drain");
    };
    assert_eq!(second_request.request_id, "request-2");
    assert_eq!(second_request.endpoint_path, "/v1/messages");
    assert_eq!(second_request.body, second_body);

    send_response_complete(
        &mut socket_two,
        &second_request.request_id,
        "gpu-box-b",
        r#"{"id":"msg_drain_2","type":"message","role":"assistant","content":[],"model":"claude-3-5-sonnet-20241022","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":4}}"#,
    )
    .await;

    let second_response = read_http_response(&mut second_http_stream).await;
    assert_messages_response(
        &second_response,
        "gpu-box-b",
        r#"{"id":"msg_drain_2","type":"message","role":"assistant","content":[],"model":"claude-3-5-sonnet-20241022","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":4}}"#,
    );
}

#[tokio::test]
async fn worker_backed_messages_route_returns_sanitized_requeue_exhaustion_error() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let relay = spawn_server_with_core(core.clone(), true).await;

    let (mut socket_one, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect first websocket");
    register_test_worker(&mut socket_one).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"keep retrying"}]}"#;
    let http_request = tokio::spawn(post_messages(
        &relay,
        body,
        &[("anthropic-version", "2023-06-01")],
    ));

    let ServerToWorkerMessage::Request(first_request) =
        next_server_message(&mut socket_one, "first worker request").await
    else {
        panic!("expected first worker request message");
    };

    socket_one
        .close(None)
        .await
        .expect("close first worker socket");
    wait_for_request_state(&core, &first_request.request_id, RequestState::Queued).await;

    for label in ["second", "third", "fourth"] {
        let (mut socket, _) = connect_async(worker_connect_request(&relay))
            .await
            .unwrap_or_else(|_| panic!("connect {label} websocket"));
        register_test_worker(&mut socket).await;
        send_models_update(
            &mut socket,
            vec!["claude-3-5-sonnet-20241022".to_string()],
            0,
        )
        .await;

        let ServerToWorkerMessage::Request(requeued_request) =
            next_server_message(&mut socket, &format!("{label} worker request")).await
        else {
            panic!("expected {label} worker request message");
        };
        assert_eq!(requeued_request.request_id, first_request.request_id);

        socket
            .close(None)
            .await
            .unwrap_or_else(|_| panic!("close {label} worker socket"));

        if label != "fourth" {
            wait_for_request_state(&core, &first_request.request_id, RequestState::Queued).await;
        }
    }

    let response = http_request
        .await
        .expect("join requeue exhaustion http request");
    assert_service_unavailable(
        &response,
        "Request could not be processed after multiple attempts",
    );
    assert!(
        !response.contains("exceeded maximum requeue"),
        "the client boundary should not expose the raw requeue exhaustion reason"
    );
}

#[tokio::test]
async fn worker_backed_messages_route_forwards_large_sse_chunks() {
    let relay = spawn_server().await;
    let (mut socket, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect websocket");
    register_test_worker(&mut socket).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","stream":true,"max_tokens":64,"messages":[{"role":"user","content":"overflow"}]}"#;
    let mut http_stream =
        open_messages_request(&relay, body, &[("anthropic-version", "2023-06-01")]).await;

    let ServerToWorkerMessage::Request(request) =
        next_server_message(&mut socket, "large streaming worker request").await
    else {
        panic!("expected large streaming worker request message");
    };

    send_response_chunk(
        &mut socket,
        &request.request_id,
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
    )
    .await;

    let first_fragment = read_until_contains(
        &mut http_stream,
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
    )
    .await;
    assert!(first_fragment.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(first_fragment.contains("\r\ncontent-type: text/event-stream\r\n"));

    // Send a large chunk (~80 KB) — should be forwarded, not rejected
    let large_marker = "large-chunk-data-".repeat(4_200);
    let large_chunk = format!(
        "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"delta\":{{\"type\":\"text_delta\",\"text\":\"{large_marker}\"}}}}\n\n"
    );
    send_response_chunk(&mut socket, &request.request_id, &large_chunk).await;

    let rest = timeout(
        std::time::Duration::from_secs(2),
        read_until_contains(&mut http_stream, &large_marker),
    )
    .await
    .expect("large chunk should be forwarded within timeout");
    let full_response = first_fragment + &rest;

    assert!(
        full_response.contains(&large_marker),
        "large chunks should be forwarded to the HTTP client"
    );
    assert!(
        !full_response.contains("stream exceeded size limit"),
        "large chunks should not trigger the size limit error"
    );

    send_response_complete(
        &mut socket,
        &request.request_id,
        "gpu-box-a",
        r#"{"id":"msg-late","type":"message","role":"assistant","content":[]}"#,
    )
    .await;
    send_response_chunk(
        &mut socket,
        &request.request_id,
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    )
    .await;
}

#[tokio::test]
async fn worker_backed_messages_route_refuses_request_without_api_key_before_reaching_a_worker() {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let relay = spawn_server_with_core(core.clone(), true).await;
    let (mut socket, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect websocket");
    register_test_worker(&mut socket).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"no key"}]}"#;
    let mut http_stream =
        open_request_with_headers(relay.addr, body, &[("anthropic-version", "2023-06-01")]).await;
    let response = read_http_response(&mut http_stream).await;

    assert_unauthorized(&response, "API key required");
    assert_no_request_reached_a_worker(&core, &mut socket).await;
}

#[tokio::test]
async fn worker_backed_messages_route_refuses_request_with_unknown_api_key_before_reaching_a_worker()
 {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    let relay = spawn_server_with_core(core.clone(), true).await;
    let (mut socket, _) = connect_async(worker_connect_request(&relay))
        .await
        .expect("connect websocket");
    register_test_worker(&mut socket).await;

    let body = r#"{"model":"claude-3-5-sonnet-20241022","max_tokens":64,"messages":[{"role":"user","content":"unknown key"}]}"#;
    let mut http_stream = open_request_with_headers(
        relay.addr,
        body,
        &[
            ("x-api-key", "mr_live_a-key-of-no-account"),
            ("anthropic-version", "2023-06-01"),
        ],
    )
    .await;
    let response = read_http_response(&mut http_stream).await;

    assert_unauthorized(&response, "Invalid API key");
    assert_no_request_reached_a_worker(&core, &mut socket).await;
}
