use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::Arc,
    time::{Duration as StdDuration, Instant},
};

use axum::{
    Router,
    extract::{
        ConnectInfo, FromRequestParts, Query, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::request::Parts,
    routing::get,
};
use futures_util::{SinkExt, stream};
use modelrelay_fleet::{Fleet, JOIN_TOKEN_PREFIX};
use modelrelay_protocol::{
    CancelMessage, CancelReason, DEFAULT_MAX_WS_MESSAGE_BYTES, GracefulShutdownMessage,
    ModelsUpdateMessage, PingMessage, PongMessage, ResponseChunkMessage, ServerToWorkerMessage,
    WorkerToServerMessage,
};
use serde::Deserialize;
use tokio::sync::{Mutex, Notify};
use tokio::time::{Duration, timeout};

use crate::{
    ApiKeyStore, GracefulShutdownDisconnectReason, GracefulShutdownSignal, HttpResponseEvent,
    ProxyServerCore, WorkerCancelSignal, WorkerModelsRefreshSignal,
};

/// The header workers up to 0.1.15 send their API key or join token in.
const LEGACY_KEY_HEADER: &str = "x-worker-secret";
const WORKER_PROTOCOL_VERSION: &str = "2026-04-bridge-v1";
const CLOSE_REASON_AUTH_FAILED: &str = "worker authentication failed";
const CLOSE_REASON_PROTOCOL_ERROR: &str = "worker registration protocol error";
const CLOSE_REASON_AUTH_RATE_LIMITED: &str = "worker authentication temporarily rate limited";
const CLOSE_REASON_GRACEFUL_SHUTDOWN_COMPLETE: &str = "graceful shutdown complete";
const CLOSE_REASON_GRACEFUL_SHUTDOWN_TIMED_OUT: &str = "graceful shutdown timed out";
const CLOSE_REASON_STALE_HEARTBEAT: &str = "worker heartbeat timed out";
const CLOSE_REASON_EVICTED: &str = "worker disconnected by the relay";
const CLOSE_CODE_POLICY_VIOLATION: u16 = 1008;
const CLOSE_CODE_MESSAGE_TOO_BIG: u16 = 1009;
const CLOSE_CODE_PROTOCOL_ERROR: u16 = 1002;
const CLOSE_CODE_NORMAL: u16 = 1000;
const AUTH_FAILURE_THRESHOLD: u32 = 3;
const DEFAULT_AUTH_RATE_LIMIT_COOLDOWN: StdDuration = StdDuration::from_millis(250);
const MAX_FAILED_AUTH_CLIENTS: usize = 10_000;
const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const DEFAULT_HEARTBEAT_PONG_TIMEOUT: Duration = Duration::from_secs(10);
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(10);
const SOCKET_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const SOCKET_SEND_MAX_TIMEOUT: Duration = Duration::from_secs(180);
const SOCKET_SEND_FLOOR_BYTES_PER_SEC: usize = 512 * 1024;
const SOCKET_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
const STREAM_CHUNK_SEND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct WorkerSocketApp {
    state: WorkerSocketState,
}

impl WorkerSocketApp {
    pub const ROUTE_PATH: &str = "/v1/worker/connect";

    #[must_use]
    pub fn new(core: Arc<Mutex<ProxyServerCore>>) -> Self {
        Self {
            state: WorkerSocketState {
                core,
                api_key_store: None,
                heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
                heartbeat_pong_timeout: DEFAULT_HEARTBEAT_PONG_TIMEOUT,
                auth_rate_limit_cooldown: DEFAULT_AUTH_RATE_LIMIT_COOLDOWN,
                trust_proxy_headers: false,
                max_ws_message_bytes: None,
                failed_auth_by_client: Arc::new(Mutex::new(HashMap::new())),
                fleet: None,
            },
        }
    }

    /// Override the maximum WebSocket frame and message size (in bytes) accepted
    /// and sent on worker connections. Defaults to [`DEFAULT_MAX_WS_MESSAGE_BYTES`].
    #[must_use]
    pub fn with_max_ws_message_bytes(mut self, max_bytes: usize) -> Self {
        self.state.max_ws_message_bytes = Some(max_bytes.max(1));
        self
    }

    pub(crate) const fn configured_max_ws_message_bytes(&self) -> Option<usize> {
        self.state.max_ws_message_bytes
    }

    pub(crate) fn with_effective_max_ws_message_bytes(mut self, max_bytes: usize) -> Self {
        self.state.max_ws_message_bytes = Some(max_bytes.max(1));
        self
    }

    /// Override heartbeat timing (for tests). Production uses 30s interval / 10s pong timeout.
    #[must_use]
    pub fn with_heartbeat(mut self, interval: Duration, pong_timeout: Duration) -> Self {
        self.state.heartbeat_interval = interval;
        self.state.heartbeat_pong_timeout = pong_timeout;
        self
    }

    /// Override the cooldown duration applied after repeated failed authentication attempts.
    #[must_use]
    pub fn with_auth_rate_limit_cooldown(mut self, cooldown: StdDuration) -> Self {
        self.state.auth_rate_limit_cooldown = cooldown;
        self
    }

    /// Trust `Forwarded` / `X-Forwarded-For` headers when identifying worker peers for
    /// auth rate limiting. Keep `false` unless running behind a trusted reverse proxy.
    #[must_use]
    pub fn with_trust_proxy_headers(mut self, trust: bool) -> Self {
        self.state.trust_proxy_headers = trust;
        self
    }

    /// The API keys workers join with.
    ///
    /// A worker presents an API key that has not been revoked and serves
    /// the account that key is in: every key of that account reaches it,
    /// and no other account does. Nothing else lets a worker join, apart
    /// from the join token of an instance the fleet rented. Mounted on a
    /// [`crate::ProxyHttpApp`], the app's own key store is used unless one
    /// was given here.
    #[must_use]
    pub fn with_api_key_store(mut self, store: Arc<dyn ApiKeyStore>) -> Self {
        self.state.api_key_store = Some(store);
        self
    }

    pub(crate) fn with_api_key_store_unless_set(mut self, store: &Arc<dyn ApiKeyStore>) -> Self {
        if self.state.api_key_store.is_none() {
            self.state.api_key_store = Some(Arc::clone(store));
        }
        self
    }

    /// Accept workers started by `fleet` on rented instances. Such a worker
    /// presents its instance's join token in place of an API key, joins
    /// `provider`, and serves only the model its instance was rented for.
    #[must_use]
    pub fn with_fleet(mut self, fleet: Arc<Fleet>, provider: impl Into<String>) -> Self {
        self.state.fleet = Some((fleet, provider.into()));
        self
    }

    pub fn router(self) -> Router {
        if let Some(limit) = self.state.max_ws_message_bytes
            && let Ok(mut core) = self.state.core.try_lock()
        {
            core.set_max_ws_message_bytes(limit);
        }
        Router::new()
            .route(Self::ROUTE_PATH, get(worker_connect_handler))
            .with_state(self.state)
    }
}

#[derive(Clone)]
struct WorkerSocketState {
    core: Arc<Mutex<ProxyServerCore>>,
    api_key_store: Option<Arc<dyn ApiKeyStore>>,
    heartbeat_interval: Duration,
    heartbeat_pong_timeout: Duration,
    auth_rate_limit_cooldown: StdDuration,
    trust_proxy_headers: bool,
    max_ws_message_bytes: Option<usize>,
    failed_auth_by_client: Arc<Mutex<HashMap<String, FailedAuthState>>>,
    /// The GPU fleet, whose instances connect workers with join tokens, and
    /// the provider those workers serve.
    fleet: Option<(Arc<Fleet>, String)>,
}

impl WorkerSocketState {
    fn effective_max_ws_message_bytes(&self) -> usize {
        self.max_ws_message_bytes
            .unwrap_or(DEFAULT_MAX_WS_MESSAGE_BYTES)
    }
}

#[derive(Debug, Deserialize)]
struct WorkerConnectQuery {
    provider: Option<String>,
    /// The API key, for a client that cannot set a header. Named as
    /// released workers send it.
    #[serde(default, rename = "worker_secret")]
    key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AuthOutcome {
    Authenticated {
        provider: String,
        /// The account the worker serves.
        account_id: String,
        /// The API key that was presented, when one was.
        joined_key_id: Option<String>,
        /// Set when a fleet instance's join token was presented.
        managed: Option<ManagedWorker>,
    },
    Rejected {
        reason: &'static str,
    },
}

/// Whose a joining worker is.
struct WorkerOwner {
    /// The account it serves.
    account_id: String,
    /// The API key it joined with, when it joined with one. The worker
    /// follows that key if the key is put in another account.
    joined_key_id: Option<String>,
}

/// What a fleet worker is bound to: its instance and authorized model IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ManagedWorker {
    instance_id: String,
    models: Vec<String>,
}

#[derive(Debug, Clone)]
struct FailedAuthState {
    failures: u32,
    last_failed_at: Instant,
    blocked_until: Option<Instant>,
}

/// Optional peer `SocketAddr` extractor that never fails when the server is mounted
/// without `into_make_service_with_connect_info` (e.g., in integration tests).
struct MaybeConnectInfo(Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for MaybeConnectInfo {
    type Rejection = std::convert::Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let addr = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0);
        std::future::ready(Ok(Self(addr)))
    }
}

fn resolve_client_identity(
    state: &WorkerSocketState,
    peer_addr: Option<SocketAddr>,
    headers: &axum::http::HeaderMap,
) -> String {
    if state.trust_proxy_headers
        && let Some(forwarded) = headers
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                headers
                    .get(axum::http::header::FORWARDED)
                    .and_then(|value| value.to_str().ok())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            })
    {
        return forwarded.to_string();
    }

    if let Some(addr) = peer_addr {
        return addr.ip().to_string();
    }

    "unknown-client".to_string()
}

async fn worker_connect_handler(
    ws: WebSocketUpgrade,
    State(state): State<WorkerSocketState>,
    MaybeConnectInfo(peer_addr): MaybeConnectInfo,
    Query(query): Query<WorkerConnectQuery>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    // A relay that is stopping has asked its workers to leave. One that came
    // straight back would be given nothing and keep the relay from going.
    if state.core.lock().await.is_stopping() {
        return crate::shutdown::retry_shortly();
    }

    let client_identity = resolve_client_identity(&state, peer_addr, &headers);
    let max_ws_message_bytes = state.effective_max_ws_message_bytes();
    let ws = ws
        .max_message_size(max_ws_message_bytes)
        .max_frame_size(max_ws_message_bytes);

    match authenticate_connection(&state, &client_identity, &headers, &query).await {
        AuthOutcome::Authenticated {
            provider,
            account_id,
            joined_key_id,
            managed,
        } => ws.on_upgrade(move |socket| async move {
            let owner = WorkerOwner {
                account_id,
                joined_key_id,
            };
            handle_authenticated_socket(socket, state, provider, owner, managed).await;
        }),
        AuthOutcome::Rejected { reason } => {
            tracing::warn!(
                client = %client_identity,
                reason = %reason,
                "rejecting worker websocket authentication"
            );
            ws.on_upgrade(move |socket| async move {
                close_socket(socket, CLOSE_CODE_POLICY_VIOLATION, reason).await;
            })
        }
    }
}

async fn authenticate_connection(
    state: &WorkerSocketState,
    client_identity: &str,
    headers: &axum::http::HeaderMap,
    query: &WorkerConnectQuery,
) -> AuthOutcome {
    if client_is_rate_limited(state, client_identity).await {
        return AuthOutcome::Rejected {
            reason: CLOSE_REASON_AUTH_RATE_LIMITED,
        };
    }

    let Some(presented) = presented_credential(headers, query) else {
        record_failed_auth(state, client_identity.to_string()).await;
        return AuthOutcome::Rejected {
            reason: CLOSE_REASON_AUTH_FAILED,
        };
    };

    // A fleet instance's join token. It names its own account and model, so
    // whatever provider the worker asked for is ignored.
    if presented.starts_with(JOIN_TOKEN_PREFIX) {
        if let Some((fleet, provider)) = &state.fleet
            && let Some(grant) = fleet.authorize_worker(&presented).await
        {
            clear_failed_auth(state, client_identity).await;
            return AuthOutcome::Authenticated {
                provider: provider.clone(),
                account_id: grant.owner,
                joined_key_id: None,
                managed: Some(ManagedWorker {
                    instance_id: grant.instance_id,
                    models: if grant.served_models.is_empty() {
                        vec![grant.model_id]
                    } else {
                        grant.served_models
                    },
                }),
            };
        }
        record_failed_auth(state, client_identity.to_string()).await;
        return AuthOutcome::Rejected {
            reason: CLOSE_REASON_AUTH_FAILED,
        };
    }

    // An API key. The worker serves the account of the key it presents, so
    // every key of that account reaches it and no other account does.
    // Nothing else lets a worker join: the relay has no secret of its own
    // and no account of its own for a worker to serve.
    if let Some(ref store) = state.api_key_store {
        match store.validate_key(&presented).await {
            Ok(Some(key)) => {
                clear_failed_auth(state, client_identity).await;
                return AuthOutcome::Authenticated {
                    provider: query.provider.as_deref().unwrap_or("local").to_string(),
                    account_id: key.account_id,
                    joined_key_id: Some(key.key_id),
                    managed: None,
                };
            }
            Ok(None) => {}
            Err(error) => {
                tracing::error!(error = %error, "worker API key validation store error");
            }
        }
    }

    record_failed_auth(state, client_identity.to_string()).await;
    AuthOutcome::Rejected {
        reason: CLOSE_REASON_AUTH_FAILED,
    }
}

/// What a joining worker presents: its account's API key, or the join token
/// of the rented instance it runs on. It comes as a bearer token; released
/// workers send it in a header of their own, which is read the same way.
fn presented_credential(
    headers: &axum::http::HeaderMap,
    query: &WorkerConnectQuery,
) -> Option<String> {
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let (scheme, token) = value.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
        });
    let legacy = headers
        .get(LEGACY_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim);
    bearer
        .or(legacy)
        .filter(|presented| !presented.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| query.key.clone())
}

async fn client_is_rate_limited(state: &WorkerSocketState, client_identity: &str) -> bool {
    let now = Instant::now();
    let cooldown = state.auth_rate_limit_cooldown;
    let mut failed_auth_by_client = state.failed_auth_by_client.lock().await;

    match failed_auth_by_client.get(client_identity) {
        Some(entry)
            if entry
                .blocked_until
                .is_some_and(|blocked_until| blocked_until > now) =>
        {
            true
        }
        Some(_) => {
            if failed_auth_by_client
                .get(client_identity)
                .is_some_and(|entry| now.duration_since(entry.last_failed_at) > cooldown)
            {
                failed_auth_by_client.remove(client_identity);
            }
            false
        }
        None => false,
    }
}

async fn record_failed_auth(state: &WorkerSocketState, client_identity: String) {
    let now = Instant::now();
    let cooldown = state.auth_rate_limit_cooldown;
    let mut failed_auth_by_client = state.failed_auth_by_client.lock().await;

    if failed_auth_by_client.len() >= MAX_FAILED_AUTH_CLIENTS {
        failed_auth_by_client.retain(|_, entry| {
            entry.blocked_until.is_some_and(|until| until > now)
                || now.duration_since(entry.last_failed_at) <= cooldown
        });
        if failed_auth_by_client.len() >= MAX_FAILED_AUTH_CLIENTS {
            failed_auth_by_client.clear();
        }
    }

    let entry = failed_auth_by_client
        .entry(client_identity)
        .or_insert(FailedAuthState {
            failures: 0,
            last_failed_at: now,
            blocked_until: None,
        });

    if entry
        .blocked_until
        .is_some_and(|blocked_until| blocked_until <= now)
        || now.duration_since(entry.last_failed_at) > cooldown
    {
        *entry = FailedAuthState {
            failures: 0,
            last_failed_at: now,
            blocked_until: None,
        };
    }

    entry.failures += 1;
    entry.last_failed_at = now;
    if entry.failures >= AUTH_FAILURE_THRESHOLD {
        entry.blocked_until = Some(now + cooldown);
    }
}

async fn clear_failed_auth(state: &WorkerSocketState, client_identity: &str) {
    let mut failed_auth_by_client = state.failed_auth_by_client.lock().await;
    failed_auth_by_client.remove(client_identity);
}

#[allow(clippy::too_many_lines)]
async fn handle_authenticated_socket(
    mut socket: WebSocket,
    state: WorkerSocketState,
    provider: String,
    owner: WorkerOwner,
    managed: Option<ManagedWorker>,
) {
    let fleet = managed
        .as_ref()
        .and(state.fleet.as_ref())
        .map(|(fleet, _)| Arc::clone(fleet));
    let Ok((worker_id, frames, notify)) =
        register_authenticated_worker(&mut socket, &state, provider, owner, managed).await
    else {
        tracing::warn!("worker registration failed or timed out");
        close_socket(
            socket,
            CLOSE_CODE_PROTOCOL_ERROR,
            CLOSE_REASON_PROTOCOL_ERROR,
        )
        .await;
        return;
    };

    let write_timeout = ws_send_timeout_for_bytes(frames.iter().map(String::len).sum());
    let mut messages = stream::iter(
        frames
            .into_iter()
            .map(|frame| Ok(Message::Text(frame.into()))),
    );
    if !matches!(
        timeout(write_timeout, socket.send_all(&mut messages)).await,
        Ok(Ok(()))
    ) {
        tracing::warn!(worker_id = %worker_id, "failed to send worker registration frames");
        disconnect_worker(&state, &worker_id).await;
        return;
    }
    // A fleet instance is ready the moment its worker is connected.
    if let Some(fleet) = fleet {
        fleet.wake();
    }

    // Independent application-level JSON Ping schedule. Inbound transport-level
    // WS Ping/Pong frames must NOT delay or satisfy this schedule so half-open
    // or event-loop-wedged workers are reliably detected and reaped.
    let mut heartbeat_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + state.heartbeat_interval,
        state.heartbeat_interval,
    );
    heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut awaiting_pong_since: Option<tokio::time::Instant> = None;

    loop {
        if flush_all_pending(&mut socket, &state, &worker_id)
            .await
            .is_err()
        {
            tracing::warn!(worker_id = %worker_id, "worker websocket write failed; disconnecting");
            disconnect_worker(&state, &worker_id).await;
            return;
        }

        if let Some((code, reason)) = graceful_shutdown_close_action(&state, &worker_id).await {
            tracing::info!(
                worker_id = %worker_id,
                reason = %reason,
                "closing worker websocket after graceful shutdown"
            );
            close_socket(socket, code, reason).await;
            return;
        }

        // The relay itself dropped this worker (its fleet instance is ending).
        if !state.core.lock().await.has_worker(&worker_id) {
            tracing::info!(worker_id = %worker_id, "closing websocket of a worker the relay disconnected");
            close_socket(socket, CLOSE_CODE_NORMAL, CLOSE_REASON_EVICTED).await;
            return;
        }

        let pong_deadline =
            awaiting_pong_since.map(|sent_at| sent_at + state.heartbeat_pong_timeout);
        let drain_deadline = worker_drain_deadline(&state, &worker_id).await;
        let next_deadline = match (pong_deadline, drain_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        tokio::select! {
            () = notify.notified() => {
                // New work, cancel, models refresh, or graceful shutdown queued.
                // Loop back immediately to flush pending messages.
            }
            _ = heartbeat_tick.tick() => {
                if awaiting_pong_since.is_none() {
                    if send_heartbeat_ping(&mut socket).await.is_err() {
                        tracing::warn!(worker_id = %worker_id, "failed to send heartbeat ping");
                        disconnect_worker(&state, &worker_id).await;
                        return;
                    }
                    awaiting_pong_since = Some(tokio::time::Instant::now());
                }
            }
            () = sleep_until_optional(next_deadline) => {
                if awaiting_pong_since
                    .is_some_and(|sent_at| sent_at.elapsed() >= state.heartbeat_pong_timeout)
                {
                    tracing::warn!(
                        worker_id = %worker_id,
                        pong_timeout_ms = state.heartbeat_pong_timeout.as_millis(),
                        "worker heartbeat pong timed out; disconnecting"
                    );
                    disconnect_worker(&state, &worker_id).await;
                    close_socket(socket, CLOSE_CODE_NORMAL, CLOSE_REASON_STALE_HEARTBEAT).await;
                    return;
                }
                // Otherwise a graceful shutdown deadline elapsed; top of loop handles it.
            }
            maybe_msg = socket.recv() => {
                match maybe_msg {
                    Some(Ok(Message::Text(payload))) => {
                        match handle_worker_message(&state, &worker_id, &payload).await {
                            WorkerMessageOutcome::Ok { is_pong } => {
                                if is_pong {
                                    awaiting_pong_since = None;
                                }
                            }
                            WorkerMessageOutcome::ProtocolError => {
                                tracing::warn!(
                                    worker_id = %worker_id,
                                    "worker sent invalid protocol message; disconnecting"
                                );
                                disconnect_worker(&state, &worker_id).await;
                                close_socket(
                                    socket,
                                    CLOSE_CODE_PROTOCOL_ERROR,
                                    CLOSE_REASON_PROTOCOL_ERROR,
                                )
                                .await;
                                return;
                            }
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let close_code = frame.as_ref().map(|f| f.code);
                        let close_reason = frame.as_ref().map(|f| f.reason.as_str());
                        tracing::info!(
                            worker_id = %worker_id,
                            close_code = ?close_code,
                            close_reason = ?close_reason,
                            "worker closed websocket"
                        );
                        if close_code == Some(CLOSE_CODE_MESSAGE_TOO_BIG) {
                            let reported_limit = parse_message_too_big_limit(close_reason);
                            disconnect_worker_message_too_big(&state, &worker_id, reported_limit)
                                .await;
                        } else {
                            disconnect_worker(&state, &worker_id).await;
                        }
                        return;
                    }
                    Some(Err(error)) => {
                        tracing::warn!(
                            worker_id = %worker_id,
                            error = %error,
                            "worker websocket read error"
                        );
                        disconnect_worker(&state, &worker_id).await;
                        return;
                    }
                    None => {
                        tracing::info!(worker_id = %worker_id, "worker websocket stream ended");
                        disconnect_worker(&state, &worker_id).await;
                        return;
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                        // Transport keepalive frames do not satisfy JSON heartbeat.
                    }
                    Some(Ok(Message::Binary(_))) => {
                        tracing::warn!(
                            worker_id = %worker_id,
                            "worker sent unexpected binary frame; disconnecting"
                        );
                        disconnect_worker(&state, &worker_id).await;
                        close_socket(
                            socket,
                            CLOSE_CODE_PROTOCOL_ERROR,
                            CLOSE_REASON_PROTOCOL_ERROR,
                        )
                        .await;
                        return;
                    }
                }
            }
        }
    }
}

async fn sleep_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(instant) => tokio::time::sleep_until(instant).await,
        None => std::future::pending().await,
    }
}

async fn worker_drain_deadline(
    state: &WorkerSocketState,
    worker_id: &str,
) -> Option<tokio::time::Instant> {
    let deadline = {
        let core = state.core.lock().await;
        core.worker_graceful_shutdown_deadline(worker_id)
    }?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    Some(tokio::time::Instant::now() + remaining)
}

async fn flush_all_pending(
    socket: &mut WebSocket,
    state: &WorkerSocketState,
    worker_id: &str,
) -> Result<(), ()> {
    flush_pending_requests(socket, state, worker_id).await?;
    flush_pending_graceful_shutdowns(socket, state, worker_id).await?;
    flush_pending_models_refreshes(socket, state, worker_id).await?;
    Ok(())
}

async fn register_authenticated_worker(
    socket: &mut WebSocket,
    state: &WorkerSocketState,
    provider: String,
    owner: WorkerOwner,
    managed: Option<ManagedWorker>,
) -> Result<(String, Vec<String>, Arc<Notify>), ()> {
    let deadline = tokio::time::Instant::now() + REGISTRATION_TIMEOUT;
    let payload = loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(());
        }
        match timeout(remaining, socket.recv()).await {
            Ok(Some(Ok(Message::Text(payload)))) => break payload,
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            _ => return Err(()),
        }
    };

    let Ok(WorkerToServerMessage::Register(register)) = serde_json::from_str(&payload) else {
        return Err(());
    };
    if let Some(protocol_version) = register.protocol_version.as_deref()
        && protocol_version != WORKER_PROTOCOL_VERSION
    {
        return Err(());
    }

    let notify = Arc::new(Notify::new());
    let (registered, first_request) = {
        let mut core = state.core.lock().await;
        let registered = match managed {
            Some(managed) => core.register_managed_worker_models(
                provider,
                register,
                owner.account_id,
                &managed.instance_id,
                managed.models,
            ),
            None => core.register_worker_for_owner(provider, register, owner.account_id),
        };
        if let Some(key_id) = &owner.joined_key_id {
            core.set_worker_join_key(&registered.worker_id, key_id);
        }
        let first_request = core.take_registration_request(&registered.worker_id);
        core.register_worker_notifier(&registered.worker_id, Arc::clone(&notify));
        (registered, first_request)
    };
    let worker_id = registered.worker_id;
    let payload = serde_json::to_string(&ServerToWorkerMessage::RegisterAck(registered.ack))
        .map_err(|_| ())?;

    let mut frames = vec![payload];
    frames.extend(first_request);
    Ok((worker_id, frames, notify))
}

async fn disconnect_worker(state: &WorkerSocketState, worker_id: &str) {
    let mut core = state.core.lock().await;
    let _ = core.disconnect_worker(worker_id);
}

async fn disconnect_worker_message_too_big(
    state: &WorkerSocketState,
    worker_id: &str,
    reported_max_bytes: Option<usize>,
) {
    let mut core = state.core.lock().await;
    let _ = core.disconnect_worker_message_too_big(worker_id, reported_max_bytes);
}

fn parse_message_too_big_limit(reason: Option<&str>) -> Option<usize> {
    let reason = reason?;
    let (_, rhs) = reason.rsplit_once('>')?;
    rhs.split_whitespace()
        .next()?
        .parse::<usize>()
        .ok()
        .filter(|&limit| limit > 0)
}

enum WorkerMessageOutcome {
    Ok { is_pong: bool },
    ProtocolError,
}

async fn handle_worker_message(
    state: &WorkerSocketState,
    worker_id: &str,
    payload: &str,
) -> WorkerMessageOutcome {
    match serde_json::from_str(payload) {
        Ok(WorkerToServerMessage::ModelsUpdate(ModelsUpdateMessage {
            models,
            current_load,
            model_metadata,
        })) => {
            let mut core = state.core.lock().await;
            if !core.has_worker(worker_id) {
                return WorkerMessageOutcome::ProtocolError;
            }
            let _ = core.update_worker_models(
                worker_id,
                ModelsUpdateMessage {
                    models,
                    current_load,
                    model_metadata,
                },
            );
            WorkerMessageOutcome::Ok { is_pong: false }
        }
        Ok(WorkerToServerMessage::Pong(PongMessage {
            current_load,
            timestamp_unix_ms,
        })) => {
            let mut core = state.core.lock().await;
            if !core.has_worker(worker_id) {
                return WorkerMessageOutcome::ProtocolError;
            }
            let _ = core.record_worker_pong(
                worker_id,
                &PongMessage {
                    current_load,
                    timestamp_unix_ms,
                },
            );
            WorkerMessageOutcome::Ok { is_pong: true }
        }
        Ok(WorkerToServerMessage::ResponseChunk(ResponseChunkMessage { request_id, chunk })) => {
            let sender = {
                let mut core = state.core.lock().await;
                let Some(sender) =
                    core.prepare_stream_chunk_sender_with_chunk(worker_id, &request_id, &chunk)
                else {
                    return WorkerMessageOutcome::ProtocolError;
                };
                sender
            };
            if let Some(tx) = sender {
                if let Ok(Ok(()) | Err(_)) = timeout(
                    STREAM_CHUNK_SEND_TIMEOUT,
                    tx.send(HttpResponseEvent::Chunk(chunk)),
                )
                .await
                {
                    // Delivered, or HTTP client already disconnected (drop guard cancels).
                } else {
                    tracing::warn!(
                        worker_id = %worker_id,
                        request_id = %request_id,
                        "streaming HTTP client stalled reading chunks; cancelling request"
                    );
                    let mut core = state.core.lock().await;
                    let _ =
                        core.cancel_request(&request_id, crate::CancelReason::ClientDisconnected);
                }
            }
            WorkerMessageOutcome::Ok { is_pong: false }
        }
        Ok(WorkerToServerMessage::ResponseComplete(response)) => {
            let mut core = state.core.lock().await;
            if core.complete_http_response(worker_id, response) {
                WorkerMessageOutcome::Ok { is_pong: false }
            } else {
                WorkerMessageOutcome::ProtocolError
            }
        }
        Ok(WorkerToServerMessage::Error(error_msg)) => {
            let mut core = state.core.lock().await;
            if core.handle_worker_error(
                worker_id,
                error_msg.request_id.as_deref(),
                &error_msg.code,
                &error_msg.message,
            ) {
                WorkerMessageOutcome::Ok { is_pong: false }
            } else {
                WorkerMessageOutcome::ProtocolError
            }
        }
        _ => WorkerMessageOutcome::ProtocolError,
    }
}

async fn flush_pending_requests(
    socket: &mut WebSocket,
    state: &WorkerSocketState,
    worker_id: &str,
) -> Result<(), ()> {
    flush_pending_cancels(socket, state, worker_id).await?;

    let (requests, worker_max_ws_bytes) = {
        let mut core = state.core.lock().await;
        let limit = core
            .worker_max_ws_message_bytes(worker_id)
            .unwrap_or_else(|| state.effective_max_ws_message_bytes());
        (core.take_pending_worker_requests(worker_id), limit)
    };

    for request in requests {
        let request_id = request.request_id.clone();
        let body_bytes = request.body.len();
        let payload = match serde_json::to_string(&ServerToWorkerMessage::Request(request)) {
            Ok(payload) => payload,
            Err(error) => {
                tracing::error!(
                    worker_id = %worker_id,
                    request_id = %request_id,
                    error = %error,
                    "failed to serialize request envelope"
                );
                return Err(());
            }
        };
        let encoded_ws_bytes = payload.len();
        if encoded_ws_bytes > worker_max_ws_bytes {
            tracing::warn!(
                worker_id = %worker_id,
                request_id = %request_id,
                body_bytes,
                encoded_ws_bytes,
                max_ws_message_bytes = worker_max_ws_bytes,
                "rejecting request before websocket dispatch: serialized envelope exceeds worker limit"
            );
            let mut core = state.core.lock().await;
            let _ = core.fail_request_payload_too_large(
                worker_id,
                &request_id,
                encoded_ws_bytes,
                worker_max_ws_bytes,
            );
            continue;
        }
        if let Err(error) = send_ws_text(socket, payload).await {
            tracing::warn!(
                worker_id = %worker_id,
                request_id = %request_id,
                body_bytes,
                encoded_ws_bytes,
                error = %error,
                "failed to write request frame to worker websocket"
            );
            return Err(());
        }
    }

    Ok(())
}

async fn flush_pending_graceful_shutdowns(
    socket: &mut WebSocket,
    state: &WorkerSocketState,
    worker_id: &str,
) -> Result<(), ()> {
    let shutdowns = {
        let mut core = state.core.lock().await;
        core.take_pending_worker_graceful_shutdown_signals(worker_id)
    };

    for shutdown in shutdowns {
        let payload =
            serde_json::to_string(&graceful_shutdown_message(shutdown)).map_err(|_| ())?;
        send_ws_text(socket, payload).await.map_err(|_| ())?;
    }

    Ok(())
}

async fn flush_pending_models_refreshes(
    socket: &mut WebSocket,
    state: &WorkerSocketState,
    worker_id: &str,
) -> Result<(), ()> {
    let refreshes = {
        let mut core = state.core.lock().await;
        core.take_pending_worker_models_refresh_signals(worker_id)
    };

    for refresh in refreshes {
        let payload = serde_json::to_string(&models_refresh_message(refresh)).map_err(|_| ())?;
        send_ws_text(socket, payload).await.map_err(|_| ())?;
    }

    Ok(())
}

async fn flush_pending_cancels(
    socket: &mut WebSocket,
    state: &WorkerSocketState,
    worker_id: &str,
) -> Result<(), ()> {
    let cancels = {
        let mut core = state.core.lock().await;
        core.take_pending_worker_cancel_signals(worker_id)
    };

    for cancel in cancels {
        let payload = serde_json::to_string(&cancel_message(cancel)).map_err(|_| ())?;
        send_ws_text(socket, payload).await.map_err(|_| ())?;
    }

    Ok(())
}

fn cancel_message(cancel: WorkerCancelSignal) -> ServerToWorkerMessage {
    ServerToWorkerMessage::Cancel(CancelMessage {
        request_id: cancel.request_id,
        reason: match cancel.reason {
            crate::CancelReason::ClientDisconnected => CancelReason::ClientDisconnect,
            crate::CancelReason::RequestTimedOut => CancelReason::Timeout,
        },
    })
}

fn graceful_shutdown_message(shutdown: GracefulShutdownSignal) -> ServerToWorkerMessage {
    ServerToWorkerMessage::GracefulShutdown(GracefulShutdownMessage {
        reason: shutdown.reason,
        drain_timeout_secs: Some(shutdown.drain_timeout.as_secs().max(1)),
    })
}

fn models_refresh_message(refresh: WorkerModelsRefreshSignal) -> ServerToWorkerMessage {
    ServerToWorkerMessage::ModelsRefresh(modelrelay_protocol::ModelsRefreshMessage {
        reason: refresh.reason,
    })
}

async fn graceful_shutdown_close_action(
    state: &WorkerSocketState,
    worker_id: &str,
) -> Option<(u16, &'static str)> {
    let mut core = state.core.lock().await;
    let outcome = core.expire_graceful_shutdown(Instant::now());
    if outcome
        .disconnected_worker_ids
        .iter()
        .any(|disconnected_worker_id| disconnected_worker_id == worker_id)
    {
        let _ = core.take_graceful_shutdown_disconnect_reason(worker_id);
        return Some((CLOSE_CODE_NORMAL, CLOSE_REASON_GRACEFUL_SHUTDOWN_TIMED_OUT));
    }

    if core.disconnect_drained_worker_if_idle(worker_id) {
        let _ = core.take_graceful_shutdown_disconnect_reason(worker_id);
        return Some((CLOSE_CODE_NORMAL, CLOSE_REASON_GRACEFUL_SHUTDOWN_COMPLETE));
    }

    match core.take_graceful_shutdown_disconnect_reason(worker_id) {
        Some(GracefulShutdownDisconnectReason::Completed) => {
            Some((CLOSE_CODE_NORMAL, CLOSE_REASON_GRACEFUL_SHUTDOWN_COMPLETE))
        }
        Some(GracefulShutdownDisconnectReason::TimedOut) => {
            Some((CLOSE_CODE_NORMAL, CLOSE_REASON_GRACEFUL_SHUTDOWN_TIMED_OUT))
        }
        None => None,
    }
}

async fn send_heartbeat_ping(socket: &mut WebSocket) -> Result<(), ()> {
    let payload = serde_json::to_string(&ServerToWorkerMessage::Ping(PingMessage {
        timestamp_unix_ms: None,
    }))
    .map_err(|_| ())?;
    send_ws_text(socket, payload).await.map_err(|_| ())
}

fn ws_send_timeout_for_bytes(payload_bytes: usize) -> Duration {
    let extra_secs = u64::try_from(payload_bytes / SOCKET_SEND_FLOOR_BYTES_PER_SEC)
        .unwrap_or(SOCKET_SEND_MAX_TIMEOUT.as_secs());
    SOCKET_SEND_TIMEOUT
        .saturating_add(Duration::from_secs(extra_secs))
        .min(SOCKET_SEND_MAX_TIMEOUT)
}

async fn send_ws_text(socket: &mut WebSocket, payload: String) -> Result<(), String> {
    let write_timeout = ws_send_timeout_for_bytes(payload.len());
    match timeout(write_timeout, socket.send(Message::Text(payload.into()))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err(format!(
            "websocket send timed out after {}s",
            write_timeout.as_secs()
        )),
    }
}

async fn close_socket(mut socket: WebSocket, code: u16, reason: &'static str) {
    let _ = timeout(
        SOCKET_CLOSE_TIMEOUT,
        socket.send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        }))),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::{parse_message_too_big_limit, ws_send_timeout_for_bytes};
    use tokio::time::Duration;

    #[test]
    fn parses_limit_from_message_too_big_close_reasons() {
        assert_eq!(
            parse_message_too_big_limit(Some("message too big: 20863468 > 16777216")),
            Some(16_777_216)
        );
        assert_eq!(
            parse_message_too_big_limit(Some(
                "Space limit exceeded: Message too long: 20863468 > 16777216"
            )),
            Some(16_777_216)
        );
        assert_eq!(parse_message_too_big_limit(Some("Message too big")), None);
        assert_eq!(parse_message_too_big_limit(None), None);
    }

    #[test]
    fn scales_ws_send_timeout_for_large_payloads() {
        assert_eq!(ws_send_timeout_for_bytes(1024), Duration::from_secs(10));
        assert!(ws_send_timeout_for_bytes(20 * 1024 * 1024) >= Duration::from_secs(40));
        assert_eq!(
            ws_send_timeout_for_bytes(512 * 1024 * 1024),
            Duration::from_secs(180)
        );
    }
}
