//! Stopping the relay: it answers what is queued, refuses what arrives, and
//! is gone within seconds, however long a request would otherwise wait.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use modelrelay_protocol::{RegisterMessage, ServerToWorkerMessage, WorkerToServerMessage};
use modelrelay_server::{
    ProviderQueuePolicy, ProxyHttpApp, ProxyServerCore, WorkerSocketApp,
    shutdown::{RETRY_AFTER_SECS, Timing, serve_until},
    testing,
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::{Mutex, oneshot},
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{self, Message, client::IntoClientRequest},
};

type WorkerSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// How long a request with no worker waits in the queue of these relays:
/// far longer than any test, as a request for a model that is still starting
/// waits.
const QUEUE_WAIT_SECS: u64 = 600;

/// How long these relays give their workers to leave once told to stop.
const WORKER_DRAIN: Duration = Duration::from_millis(500);

/// The linger these relays give open connections after that.
const LINGER: Duration = Duration::from_millis(400);

/// The model the workers of these tests serve.
const SERVED: &str = "served-model";

struct Relay {
    addr: SocketAddr,
    core: Arc<Mutex<ProxyServerCore>>,
    key: String,
    stop: oneshot::Sender<()>,
    served: JoinHandle<std::io::Result<()>>,
}

/// A relay served the way the program serves one, with no worker connected,
/// where a request waits in a queue for one.
async fn spawn_relay() -> Relay {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    core.lock().await.configure_provider_queue(
        "openai",
        ProviderQueuePolicy {
            max_queue_len: 16,
            queue_timeout_ticks: Some(QUEUE_WAIT_SECS),
        },
    );
    let (store, key) = testing::account_key().await;
    let router = ProxyHttpApp::new(core.clone())
        .with_worker_socket_app(WorkerSocketApp::new(core.clone()))
        .with_api_key_store(store)
        .router();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (stop, stopped) = oneshot::channel::<()>();
    let served = tokio::spawn(serve_until(
        listener,
        router,
        core.clone(),
        async move {
            let _ = stopped.await;
        },
        Timing {
            worker_drain: WORKER_DRAIN,
            linger: LINGER,
        },
    ));
    Relay {
        addr,
        core,
        key,
        stop,
        served,
    }
}

/// A chat request for a model no worker serves.
fn ask(relay: &Relay) -> reqwest::RequestBuilder {
    ask_for(relay, "still-starting")
}

fn ask_for(relay: &Relay, model: &str) -> reqwest::RequestBuilder {
    reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", relay.addr))
        .bearer_auth(&relay.key)
        .json(&serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": "hello"}],
        }))
}

/// What a worker of the relay's account asks to join with.
fn join_request(relay: &Relay) -> tungstenite::handshake::client::Request {
    let mut request = format!("ws://{}/v1/worker/connect?provider=openai", relay.addr)
        .into_client_request()
        .expect("build websocket request");
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", relay.key)
            .parse()
            .expect("authorization header"),
    );
    request
}

/// A worker that has joined the relay and serves [`SERVED`], one request at
/// a time.
async fn join(relay: &Relay) -> WorkerSocket {
    let (mut socket, _) = connect_async(join_request(relay))
        .await
        .expect("the worker joins");
    let register = WorkerToServerMessage::Register(RegisterMessage {
        worker_name: "gpu-box".to_string(),
        models: vec![SERVED.to_string()],
        max_concurrent: 1,
        protocol_version: Some("2026-04-bridge-v1".to_string()),
        endpoint_prefixes: vec![],
        current_load: None,
        model_metadata: modelrelay_protocol::ModelMetadataMap::new(),
        max_ws_message_bytes: Some(modelrelay_protocol::DEFAULT_MAX_WS_MESSAGE_BYTES),
    });
    socket
        .send(Message::Text(
            serde_json::to_string(&register).expect("register").into(),
        ))
        .await
        .expect("send register");
    loop {
        let message = next_from_relay(&mut socket).await;
        if matches!(message, ServerToWorkerMessage::RegisterAck(_)) {
            break;
        }
    }
    socket
}

/// The next thing the relay says to a worker that is not a heartbeat.
async fn next_from_relay(socket: &mut WorkerSocket) -> ServerToWorkerMessage {
    loop {
        let frame = timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("the relay says something")
            .expect("the socket is open")
            .expect("a frame");
        let Message::Text(text) = frame else { continue };
        let message: ServerToWorkerMessage = serde_json::from_str(&text).expect("a message");
        if !matches!(message, ServerToWorkerMessage::Ping(_)) {
            return message;
        }
    }
}

async fn wait_until_queued(core: &Arc<Mutex<ProxyServerCore>>, requests: usize) {
    timeout(Duration::from_secs(5), async {
        while core.lock().await.total_queue_depth() < requests {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the request should be waiting in the queue");
}

fn assert_told_to_retry(response: &reqwest::Response) {
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
        Some(RETRY_AFTER_SECS.to_string().as_str()),
        "a request the relay cannot serve because it is stopping says when to ask again"
    );
}

#[tokio::test]
async fn a_request_waiting_in_a_queue_is_told_to_retry_and_the_relay_is_gone_in_seconds() {
    let relay = spawn_relay().await;
    let waiting = tokio::spawn(ask(&relay).send());
    wait_until_queued(&relay.core, 1).await;

    let told = Instant::now();
    relay.stop.send(()).expect("tell the relay to stop");

    let response = timeout(Duration::from_secs(5), waiting)
        .await
        .expect("the queued request is answered, not left to wait out its queue")
        .expect("join")
        .expect("response");
    assert_told_to_retry(&response);
    assert!(
        response
            .text()
            .await
            .expect("body")
            .contains("retry shortly")
    );

    timeout(Duration::from_secs(5), relay.served)
        .await
        .expect("the relay is gone within seconds of being told to stop")
        .expect("join")
        .expect("served");
    assert!(told.elapsed() < Duration::from_secs(5));
    assert_eq!(relay.core.lock().await.total_queue_depth(), 0);
}

#[tokio::test]
async fn a_request_that_arrives_while_the_relay_is_stopping_does_not_wait_either() {
    let relay = spawn_relay().await;
    // Stopping has begun and the relay still answers, as it does while its
    // workers finish what they have.
    assert_eq!(relay.core.lock().await.stop_queueing(), vec![]);

    let response = timeout(Duration::from_secs(5), ask(&relay).send())
        .await
        .expect("the request is answered at once")
        .expect("response");
    assert_told_to_retry(&response);
    assert_eq!(relay.core.lock().await.total_queue_depth(), 0);
}

#[tokio::test]
async fn a_connection_that_stays_open_does_not_keep_the_relay_from_leaving() {
    let relay = spawn_relay().await;
    // A request whose body never arrives: the server has no way to finish
    // with this connection, and would wait on it for as long as it stays.
    let mut stuck = TcpStream::connect(relay.addr).await.expect("connect");
    stuck
        .write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
                 Content-Type: application/json\r\nContent-Length: 4096\r\n\r\n{{\"model\":",
                relay.addr, relay.key
            )
            .as_bytes(),
        )
        .await
        .expect("write part of a request");
    stuck.flush().await.expect("flush");
    sleep(Duration::from_millis(100)).await;

    let told = Instant::now();
    relay.stop.send(()).expect("tell the relay to stop");
    timeout(Duration::from_secs(5), relay.served)
        .await
        .expect("the relay leaves though a connection is still open")
        .expect("join")
        .expect("served");
    // It did wait on the connection, for as long as it allows and no longer.
    assert!(told.elapsed() >= LINGER, "left after {:?}", told.elapsed());
    drop(stuck);
}

#[tokio::test]
async fn a_stopping_relay_gives_its_workers_no_new_request() {
    let relay = spawn_relay().await;
    let mut worker = join(&relay).await;

    // The worker is free, and takes a request the relay gets now.
    let served = tokio::spawn(ask_for(&relay, SERVED).send());
    let given = next_from_relay(&mut worker).await;
    assert!(
        matches!(given, ServerToWorkerMessage::Request(_)),
        "a free worker is given the request: {given:?}"
    );
    served.abort();
    timeout(Duration::from_secs(5), async {
        while !matches!(
            next_from_relay(&mut worker).await,
            ServerToWorkerMessage::Cancel(_)
        ) {}
    })
    .await
    .expect("the worker is told its request was given up");

    assert_eq!(relay.core.lock().await.stop_queueing(), vec![]);
    let response = timeout(Duration::from_secs(5), ask_for(&relay, SERVED).send())
        .await
        .expect("the request is answered at once")
        .expect("response");
    assert_told_to_retry(&response);
}

#[tokio::test]
async fn a_worker_that_asks_to_join_a_stopping_relay_is_told_to_come_back() {
    let relay = spawn_relay().await;
    assert_eq!(relay.core.lock().await.stop_queueing(), vec![]);

    let refused = connect_async(join_request(&relay))
        .await
        .expect_err("a stopping relay takes no worker");
    let tungstenite::Error::Http(response) = refused else {
        panic!("expected the relay to answer, got {refused:?}");
    };
    assert_eq!(response.status(), http::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some(RETRY_AFTER_SECS.to_string().as_str())
    );
    assert_eq!(relay.core.lock().await.connected_worker_count(), 0);
}

#[tokio::test]
async fn a_worker_that_leaves_when_asked_lets_the_relay_go_at_once() {
    let relay = spawn_relay().await;
    let mut worker = join(&relay).await;

    let told = Instant::now();
    relay.stop.send(()).expect("tell the relay to stop");
    let asked = next_from_relay(&mut worker).await;
    assert!(
        matches!(asked, ServerToWorkerMessage::GracefulShutdown(_)),
        "the worker is asked to leave: {asked:?}"
    );
    worker.close(None).await.expect("the worker leaves");
    drop(worker);

    timeout(Duration::from_secs(5), relay.served)
        .await
        .expect("the relay is gone once its worker is")
        .expect("join")
        .expect("served");
    assert!(
        told.elapsed() < WORKER_DRAIN,
        "it waited for nothing else: {:?}",
        told.elapsed()
    );
}

#[tokio::test]
async fn a_worker_that_will_not_leave_does_not_keep_the_relay_from_leaving() {
    let relay = spawn_relay().await;
    let mut worker = join(&relay).await;
    // The worker has a request, and never answers it or anything else.
    let unanswered = tokio::spawn(ask_for(&relay, SERVED).send());
    let given = next_from_relay(&mut worker).await;
    assert!(matches!(given, ServerToWorkerMessage::Request(_)));

    let told = Instant::now();
    relay.stop.send(()).expect("tell the relay to stop");
    timeout(Duration::from_secs(10), relay.served)
        .await
        .expect("the relay leaves though its worker never did")
        .expect("join")
        .expect("served");
    assert!(
        told.elapsed() >= WORKER_DRAIN,
        "the worker had its time to finish: {:?}",
        told.elapsed()
    );
    assert!(
        told.elapsed() < WORKER_DRAIN + Duration::from_secs(1) + LINGER + Duration::from_secs(2),
        "and no more than that and the linger: {:?}",
        told.elapsed()
    );

    // Whoever sent the request the worker held is answered, not left hanging.
    let response = timeout(Duration::from_secs(5), unanswered)
        .await
        .expect("the request the worker held is answered")
        .expect("join");
    if let Ok(response) = response {
        assert!(response.status().is_server_error());
    }
    drop(worker);
}
