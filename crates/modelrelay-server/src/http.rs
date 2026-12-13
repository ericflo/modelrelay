use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{
        DefaultBodyLimit, FromRequest, Path, Query, Request, State,
        rejection::{FailedToBufferBody, StringRejection},
    },
    http::{
        HeaderMap as AxumHeaderMap, HeaderName, HeaderValue, StatusCode,
        header::{
            ACCEPT_ENCODING, AUTHORIZATION, CACHE_CONTROL, CONNECTION, CONTENT_LENGTH,
            CONTENT_TYPE, EXPECT, HOST, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, TE, TRAILER,
            TRANSFER_ENCODING, UPGRADE,
        },
    },
    response::{IntoResponse, Response},
    routing::{any, delete, get, put},
};
use futures_util::{future, stream};
use modelrelay_fleet::Fleet;
use modelrelay_protocol::admin_api::{
    AccountKeyView, AccountTransferRequest, AccountTransferResponse, AccountView, AccountsResponse,
    AdminKeysResponse, CreateKeyResponse, RoutingTelemetryDto, SetKeyAccountResponse,
    UpdateRoutingConfigRequest,
};
use modelrelay_protocol::{
    DEFAULT_MAX_REQUEST_BODY_BYTES, HeaderMap, ProviderRouting, ResponseCompleteMessage,
    encoded_request_ws_bytes, parse_openai_models_response, ws_message_limit_for_http_body,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;
use tower_http::cors::CorsLayer;

use crate::fleet_http::FleetHttpOptions;
use crate::{
    AdminWorkerInfo, CancelReason, HttpResponseEvent, InMemoryRoutingConfigStore,
    OnDemandAdmission, PendingHttpResponse, PendingStreamingHttpResponse, ProxyServerCore,
    RequestFailureReason, RequestRoutingHints, RouteDebugInfo, RoutingConfigStore,
    RoutingStoreError, WorkerSocketApp,
    api_keys::{ApiKeyStore, BAD_ACCOUNT_ID, named_account},
    prefix, validate_and_normalize_config,
};

const OPENAI_MODELS_PROVIDER: &str = "openai";
const LEGACY_MODELS_PROBE_TTL: Duration = Duration::from_secs(30);
const LEGACY_MODELS_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const METADATA_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const DEFAULT_MAX_BODY_BYTES: usize = DEFAULT_MAX_REQUEST_BODY_BYTES; // 64 MiB (supports vision/multimodal payloads)
const MAX_STREAM_RESPONSE_BYTES: usize = 10 * 1024 * 1024 * 1024; // 10 GB
const OVERSIZED_STREAM_ERROR_SSE: &str = "event: error\ndata: {\"error\":{\"type\":\"stream_error\",\"message\":\"stream exceeded size limit\"}}\n\n";
const STREAM_TIMEOUT_ERROR_SSE: &str = "event: error\ndata: {\"error\":{\"type\":\"timeout\",\"message\":\"stream timed out waiting for worker\"}}\n\n";
const STREAM_DISCONNECTED_ERROR_SSE: &str = "event: error\ndata: {\"error\":{\"type\":\"stream_error\",\"message\":\"worker disconnected mid-stream\"}}\n\n";

#[derive(Clone)]
pub struct ProxyHttpApp {
    core: Arc<Mutex<ProxyServerCore>>,
    models_provider: String,
    provider_enabled: bool,
    worker_socket_app: Option<WorkerSocketApp>,
    internal_secret: Option<String>,
    api_key_store: Arc<dyn ApiKeyStore>,
    routing_config_store: Arc<dyn RoutingConfigStore>,
    request_timeout: Option<Duration>,
    max_body_bytes: usize,
    max_ws_message_bytes: Option<usize>,
    public_cors: Option<CorsLayer>,
    legacy_models_probe: bool,
    fleet: Option<(Arc<Fleet>, FleetHttpOptions)>,
}

impl ProxyHttpApp {
    #[must_use]
    pub fn new(core: Arc<Mutex<ProxyServerCore>>) -> Self {
        Self {
            core,
            models_provider: OPENAI_MODELS_PROVIDER.to_string(),
            provider_enabled: true,
            worker_socket_app: None,
            internal_secret: None,
            api_key_store: Arc::new(crate::api_keys::InMemoryApiKeyStore::new()),
            routing_config_store: Arc::new(InMemoryRoutingConfigStore::new()),
            request_timeout: None,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            max_ws_message_bytes: None,
            public_cors: None,
            legacy_models_probe: false,
            fleet: None,
        }
    }

    /// Mount the GPU fleet: the endpoints that manage virtual models under
    /// `/v1` and `/admin`, the endpoints rented instances call, and
    /// join-token authentication for the workers those instances start.
    #[must_use]
    pub fn with_fleet(mut self, fleet: Arc<Fleet>, options: FleetHttpOptions) -> Self {
        self.fleet = Some((fleet, options));
        self
    }

    #[must_use]
    pub fn with_routing_config_store(mut self, store: Arc<dyn RoutingConfigStore>) -> Self {
        self.routing_config_store = store;
        self
    }

    /// The secret the dashboard service presents to manage this relay for
    /// its accounts: `/admin/*` answers only to it, and with none set
    /// answers to nothing. It is a link between two programs and acts for
    /// no account: every call that touches an account's things names the
    /// account.
    #[must_use]
    pub fn with_internal_secret(mut self, secret: Option<String>) -> Self {
        self.internal_secret = secret;
        self
    }

    #[must_use]
    pub fn with_models_provider(mut self, provider: impl Into<String>) -> Self {
        self.models_provider = provider.into();
        self
    }

    #[must_use]
    pub fn with_worker_socket_app(mut self, worker_socket_app: WorkerSocketApp) -> Self {
        self.worker_socket_app = Some(worker_socket_app);
        self
    }

    #[must_use]
    pub fn with_provider_enabled(mut self, enabled: bool) -> Self {
        self.provider_enabled = enabled;
        self
    }

    /// The API keys of the relay's accounts. A request carries one and is
    /// made for that key's account; a worker joins with one and serves that
    /// key's account. Nothing is served without one.
    #[must_use]
    pub fn with_api_key_store(mut self, store: Arc<dyn ApiKeyStore>) -> Self {
        self.api_key_store = store;
        self
    }

    /// Set the request timeout for unary responses and per-chunk idle timeout for
    /// streaming responses. Applied inside the HTTP handlers rather than an outer
    /// middleware so WebSocket upgrades and healthy long-running streams are never
    /// prematurely killed.
    #[must_use]
    pub fn with_request_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Override the maximum accepted HTTP request body size (default: 64 MiB).
    ///
    /// Unless [`Self::with_max_ws_message_bytes`] is also set, the worker
    /// WebSocket frame/message limit is derived automatically using
    /// [`ws_message_limit_for_http_body`] to cover JSON envelope and escaping
    /// overhead.
    #[must_use]
    pub fn with_max_body_bytes(mut self, max_bytes: usize) -> Self {
        self.max_body_bytes = max_bytes.max(1);
        self
    }

    /// Override the maximum WebSocket frame and message size (in bytes) used
    /// between the proxy server and connected workers.
    #[must_use]
    pub fn with_max_ws_message_bytes(mut self, max_bytes: usize) -> Self {
        self.max_ws_message_bytes = Some(max_bytes.max(1));
        self
    }

    /// Configure CORS for public inference & health routes (`/v1/*`, `/health`, fallback).
    #[must_use]
    pub fn with_public_cors(mut self, cors: Option<CorsLayer>) -> Self {
        self.public_cors = cors;
        self
    }

    /// Enable lightweight cached `GET /v1/models` probing against connected legacy
    /// workers that registered without native `model_metadata`, so their backend's
    /// context window and reasoning effort fields pass through `/v1/models` without
    /// requiring an immediate worker upgrade.
    #[must_use]
    pub fn with_legacy_models_probe(mut self, enabled: bool) -> Self {
        self.legacy_models_probe = enabled;
        self
    }

    pub fn router(self) -> Router {
        let ws_explicit = self
            .worker_socket_app
            .as_ref()
            .and_then(WorkerSocketApp::configured_max_ws_message_bytes);
        let effective_max_ws_message_bytes = self
            .max_ws_message_bytes
            .or(ws_explicit)
            .unwrap_or_else(|| ws_message_limit_for_http_body(self.max_body_bytes))
            .max(1);

        if let Ok(mut core) = self.core.try_lock() {
            core.set_max_ws_message_bytes(effective_max_ws_message_bytes);
        }

        let models_provider = self.models_provider.clone();
        let state = HttpState {
            core: self.core,
            models_provider: self.models_provider,
            provider_enabled: self.provider_enabled,
            started_at: Instant::now(),
            internal_secret: self.internal_secret,
            api_key_store: Arc::clone(&self.api_key_store),
            routing_config_store: self.routing_config_store,
            request_timeout: self.request_timeout,
            max_body_bytes: self.max_body_bytes,
            max_ws_message_bytes: effective_max_ws_message_bytes,
            legacy_models_probe: self.legacy_models_probe,
            fleet: self.fleet.as_ref().map(|(fleet, _)| Arc::clone(fleet)),
        };

        let mut admin_router = build_admin_router(state.clone(), self.max_body_bytes);

        let fleet_routers = self
            .fleet
            .as_ref()
            .map(|(fleet, options)| crate::fleet_http::routers(&state, fleet, options));
        let fleet_public = fleet_routers.map(|(public, admin)| {
            admin_router = std::mem::take(&mut admin_router).merge(admin);
            public
        });

        let mut public_router = Router::new()
            .route("/health", get(health_handler))
            .route("/v1/models", get(models_handler))
            .route("/models", get(models_handler))
            .route(
                "/v1/routing",
                get(public_routing_get_handler)
                    .put(public_routing_update_handler)
                    .post(public_routing_update_handler),
            )
            .route("/v1/routing/stats", get(public_routing_stats_handler))
            .fallback(wildcard_handler)
            .layer(DefaultBodyLimit::max(self.max_body_bytes))
            .with_state(state);
        if let Some(fleet_public) = fleet_public {
            public_router = public_router.merge(fleet_public);
        }

        if let Some(public_cors) = self.public_cors {
            public_router = public_router.layer(public_cors);
        }

        let router = public_router.merge(admin_router);

        match self.worker_socket_app {
            Some(mut worker_socket_app) => {
                if let Some((fleet, _)) = self.fleet {
                    worker_socket_app = worker_socket_app.with_fleet(fleet, models_provider);
                }
                router.merge(
                    worker_socket_app
                        .with_api_key_store_unless_set(&self.api_key_store)
                        .with_effective_max_ws_message_bytes(effective_max_ws_message_bytes)
                        .router(),
                )
            }
            None => router,
        }
    }
}

fn build_admin_router(state: HttpState, max_body_bytes: usize) -> Router {
    Router::new()
        .route("/admin/workers", get(admin_workers_handler))
        .route("/admin/stats", get(admin_stats_handler))
        .route(
            "/admin/routing",
            get(admin_routing_get_handler)
                .put(admin_routing_update_handler)
                .post(admin_routing_update_handler),
        )
        .route("/admin/routing/stats", get(admin_routing_stats_handler))
        .route(
            "/admin/keys",
            get(admin_keys_handler).post(admin_keys_create_handler),
        )
        .route("/admin/keys/{id}", delete(admin_keys_revoke_handler))
        .route("/admin/keys/{id}/account", put(admin_keys_account_handler))
        .route("/admin/accounts", get(admin_accounts_handler))
        .route(
            "/admin/accounts/transfer",
            axum::routing::post(admin_accounts_transfer_handler),
        )
        .route(
            "/admin/inference/{account_id}/v1/models",
            get(admin_inference_models_handler),
        )
        .route(
            "/admin/inference/{account_id}/{*rest}",
            any(admin_inference_proxy_handler),
        )
        .layer(DefaultBodyLimit::max(max_body_bytes))
        .with_state(state)
}

#[derive(Clone)]
pub(crate) struct HttpState {
    pub(crate) core: Arc<Mutex<ProxyServerCore>>,
    pub(crate) models_provider: String,
    provider_enabled: bool,
    pub(crate) started_at: Instant,
    internal_secret: Option<String>,
    pub(crate) api_key_store: Arc<dyn ApiKeyStore>,
    routing_config_store: Arc<dyn RoutingConfigStore>,
    request_timeout: Option<Duration>,
    max_body_bytes: usize,
    max_ws_message_bytes: usize,
    legacy_models_probe: bool,
    fleet: Option<Arc<Fleet>>,
}

impl HttpState {
    /// Stores routing settings that moved from the account `from` under the
    /// account `to`, and forgets them under `from`.
    pub(crate) async fn hand_over_routing_config(
        &self,
        from: &str,
        to: &str,
        config: &modelrelay_protocol::admin_api::TenantRoutingConfig,
    ) {
        match self.routing_config_store.save_config(to, config).await {
            Ok(()) => {
                if let Err(error) = self.routing_config_store.delete_config(from).await {
                    tracing::error!(%error, "could not forget the routing settings an account handed over");
                }
            }
            Err(error) => {
                tracing::error!(%error, "could not store the routing settings an account took over");
            }
        }
    }
}

#[derive(Debug, Serialize, PartialEq)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
    workers_connected: usize,
    queue_depth: usize,
    uptime_secs: f64,
    models_provider: String,
}

#[derive(Debug, Serialize, PartialEq)]
struct ModelsResponse {
    object: &'static str,
    data: Vec<serde_json::Map<String, Value>>,
}

/// `GET /health` says the relay is up, to anyone. It names no worker and no
/// model: those belong to accounts, and are shown only to their keys.
async fn health_handler(State(state): State<HttpState>) -> Json<HealthResponse> {
    let (workers_connected, queue_depth) = {
        let core = state.core.lock().await;
        (core.connected_worker_count(), core.total_queue_depth())
    };

    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
        workers_connected,
        queue_depth,
        uptime_secs: state.started_at.elapsed().as_secs_f64(),
        models_provider: state.models_provider.clone(),
    })
}

async fn models_handler(State(state): State<HttpState>, headers: AxumHeaderMap) -> Response {
    let owner_key_id = match check_client_api_key(&state, &headers).await {
        Ok(owner_key_id) => owner_key_id,
        Err(response) => return *response,
    };
    list_models_for_owner(&state, &owner_key_id).await
}

/// Internal admin-authenticated `/v1/models` scoped to a named account, used by
/// the hosted multi-account `modelrelay-agent` service without holding user API keys.
async fn admin_inference_models_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
    Path(account_id): Path<String>,
) -> Response {
    if check_admin_auth(&state, &headers).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(owner) = named_account(&account_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": { "type": "invalid_request", "message": BAD_ACCOUNT_ID }
            })),
        )
            .into_response();
    };
    list_models_for_owner(&state, &owner).await
}

async fn list_models_for_owner(state: &HttpState, owner_key_id: &str) -> Response {
    if state.legacy_models_probe {
        probe_legacy_workers_metadata(state, owner_key_id).await;
    }

    let data = {
        let core = state.core.lock().await;
        core.provider_model_entries_for_owner(&state.models_provider, owner_key_id)
    };

    Json(ModelsResponse {
        object: "list",
        data,
    })
    .into_response()
}

enum LegacyProbeOutcome {
    Metadata(modelrelay_protocol::ModelMetadataMap),
    /// The worker replied cleanly, but this path returned non-2xx or unparseable JSON
    /// (so falling back to an alternate path such as `/models` is worthwhile).
    TryFallback,
    /// Timeout or transport failure — do not burn another timeout on fallback paths.
    Stop,
}

async fn run_single_legacy_models_probe(
    core_ref: &Arc<Mutex<ProxyServerCore>>,
    worker_id: &str,
    endpoint_path: &str,
) -> LegacyProbeOutcome {
    let pending = {
        let mut core = core_ref.lock().await;
        core.submit_worker_models_probe_path(worker_id, endpoint_path)
    };
    let Some(pending) = pending else {
        return LegacyProbeOutcome::TryFallback;
    };

    let request_id = pending.request_id.clone();
    let mut guard = HttpRequestCancellationGuard::new(Arc::clone(core_ref), &pending);
    let result = tokio::time::timeout(LEGACY_MODELS_PROBE_TIMEOUT, pending.response_rx).await;
    match result {
        Ok(Ok(Ok(response))) => {
            guard.disarm();
            if (200..300).contains(&response.status_code) {
                if let Some(body) = response.body.as_deref()
                    && let Ok(parsed) = serde_json::from_str::<Value>(body)
                    && let Some((_, metadata)) = parse_openai_models_response(&parsed)
                    && !metadata.is_empty()
                {
                    return LegacyProbeOutcome::Metadata(metadata);
                }
                tracing::warn!(
                    worker_id = %worker_id,
                    endpoint_path = %endpoint_path,
                    status = response.status_code,
                    "legacy worker models probe returned empty or unparseable body"
                );
                LegacyProbeOutcome::TryFallback
            } else {
                tracing::warn!(
                    worker_id = %worker_id,
                    endpoint_path = %endpoint_path,
                    status = response.status_code,
                    "legacy worker models probe returned non-2xx status"
                );
                LegacyProbeOutcome::TryFallback
            }
        }
        Ok(Ok(Err(reason))) => {
            guard.disarm();
            tracing::warn!(
                worker_id = %worker_id,
                endpoint_path = %endpoint_path,
                ?reason,
                "legacy worker models probe failed"
            );
            LegacyProbeOutcome::Stop
        }
        Ok(Err(_)) => {
            guard.disarm();
            LegacyProbeOutcome::Stop
        }
        Err(_) => {
            guard.disarm();
            tracing::warn!(
                worker_id = %worker_id,
                endpoint_path = %endpoint_path,
                request_id = %request_id,
                "legacy worker models probe timed out"
            );
            let mut core = core_ref.lock().await;
            let _ = core.cancel_request(&request_id, CancelReason::RequestTimedOut);
            LegacyProbeOutcome::Stop
        }
    }
}

async fn probe_legacy_workers_metadata(state: &HttpState, owner_key_id: &str) {
    let targets = {
        let core = state.core.lock().await;
        core.legacy_metadata_probe_targets(
            &state.models_provider,
            owner_key_id,
            Instant::now(),
            LEGACY_MODELS_PROBE_TTL,
        )
    };

    if targets.is_empty() {
        return;
    }

    let core_ref = &state.core;
    let probe_futs = targets.into_iter().map(|worker_id| async move {
        match run_single_legacy_models_probe(core_ref, &worker_id, "/v1/models").await {
            LegacyProbeOutcome::Metadata(metadata) => Some((worker_id, metadata)),
            LegacyProbeOutcome::TryFallback => {
                match run_single_legacy_models_probe(core_ref, &worker_id, "/models").await {
                    LegacyProbeOutcome::Metadata(metadata) => Some((worker_id, metadata)),
                    LegacyProbeOutcome::TryFallback | LegacyProbeOutcome::Stop => None,
                }
            }
            LegacyProbeOutcome::Stop => None,
        }
    });

    let results = future::join_all(probe_futs).await;
    let updates: Vec<_> = results.into_iter().flatten().collect();
    if !updates.is_empty() {
        let mut core = state.core.lock().await;
        for (worker_id, metadata) in updates {
            core.apply_probed_worker_metadata(&worker_id, metadata);
        }
    }
}

/// Whether a call to `/admin/*` came from the dashboard service: it
/// presents the secret the two programs share. No API key passes, and
/// with no secret configured nothing does.
pub(crate) fn check_admin_auth(
    state: &HttpState,
    headers: &AxumHeaderMap,
) -> Result<(), StatusCode> {
    let Some(expected) = &state.internal_secret else {
        return Err(StatusCode::FORBIDDEN);
    };

    let Some(auth_header) = headers.get("authorization") else {
        return Err(StatusCode::FORBIDDEN);
    };

    let Ok(auth_str) = auth_header.to_str() else {
        return Err(StatusCode::FORBIDDEN);
    };

    let token = auth_str.strip_prefix("Bearer ").unwrap_or(auth_str);
    if subtle::ConstantTimeEq::ct_eq(token.as_bytes(), expected.as_bytes()).into() {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

#[derive(Serialize)]
struct AdminWorkersResponse {
    workers: Vec<AdminWorkerInfo>,
}

/// `GET /admin/workers` lists the connected workers, each with the account
/// it serves: every account's, or with `?account_id=` that account's only.
async fn admin_workers_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
    Query(query): Query<RoutingScopeQuery>,
) -> Response {
    if let Err(status) = check_admin_auth(&state, &headers) {
        return status.into_response();
    }

    let account = listed_account(&query);
    let workers = state.core.lock().await.admin_workers_of(account);
    Json(AdminWorkersResponse { workers }).into_response()
}

#[derive(Serialize)]
struct AdminStatsResponse {
    queue_depth: std::collections::HashMap<String, usize>,
    active_workers: usize,
}

/// `GET /admin/stats` counts waiting requests and connected workers: the
/// whole relay's, or with `?account_id=` that account's only.
async fn admin_stats_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
    Query(query): Query<RoutingScopeQuery>,
) -> Response {
    if let Err(status) = check_admin_auth(&state, &headers) {
        return status.into_response();
    }

    let core = state.core.lock().await;
    let (queue_depth, active_workers) = match listed_account(&query) {
        Some(account) => (
            core.admin_queue_depth_of(account),
            core.admin_workers_of(Some(account)).len(),
        ),
        None => (core.admin_queue_depth(), core.connected_worker_count()),
    };
    Json(AdminStatsResponse {
        queue_depth,
        active_workers,
    })
    .into_response()
}

/// `GET /admin/keys` lists the API keys: every account's, or with
/// `?account_id=` that account's only.
async fn admin_keys_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
    Query(query): Query<RoutingScopeQuery>,
) -> Response {
    if let Err(status) = check_admin_auth(&state, &headers) {
        return status.into_response();
    }

    match state.api_key_store.list_keys().await {
        Ok(mut keys) => {
            if let Some(account) = listed_account(&query) {
                keys.retain(|key| key.account_id == account);
            }
            Json(AdminKeysResponse { keys }).into_response()
        }
        Err(e) => {
            tracing::error!("list_keys failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// What `POST /admin/keys` is sent: a
/// [`CreateKeyRequest`](modelrelay_protocol::admin_api::CreateKeyRequest),
/// read so that one with no account gets an answer that says what is
/// missing.
#[derive(Deserialize)]
struct CreateKeyBody {
    name: String,
    #[serde(default)]
    account_id: Option<String>,
}

/// What `PUT /admin/keys/{id}/account` is sent: a
/// [`SetKeyAccountRequest`](modelrelay_protocol::admin_api::SetKeyAccountRequest),
/// read the same way.
#[derive(Deserialize)]
struct SetKeyAccountBody {
    #[serde(default)]
    account_id: Option<String>,
}

/// The account a key request names. Every key is in an account that was
/// named for it: one that names none is refused, never given a default.
fn account_for_a_key(named: Option<&str>) -> Result<String, Box<Response>> {
    let Some(named) = named else {
        return Err(Box::new(account_required(
            "name the account the key belongs to with account_id: every API key is in an account",
        )));
    };
    named_account(named).map_err(|_| Box::new(bad_account_id()))
}

/// The refusal of a call that has to name an account and named none.
fn account_required(message: &str) -> Response {
    admin_error(StatusCode::BAD_REQUEST, "account_required", message)
}

/// `POST /admin/keys` makes an API key in the account it names.
async fn admin_keys_create_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
    Json(body): Json<CreateKeyBody>,
) -> Response {
    if let Err(status) = check_admin_auth(&state, &headers) {
        return status.into_response();
    }

    let account_id = match account_for_a_key(body.account_id.as_deref()) {
        Ok(account_id) => account_id,
        Err(refusal) => return *refusal,
    };
    match state
        .api_key_store
        .create_key_in(body.name, account_id)
        .await
    {
        Ok((metadata, secret)) => (
            StatusCode::CREATED,
            Json(CreateKeyResponse { metadata, secret }),
        )
            .into_response(),
        Err(e) => {
            tracing::error!("create_key failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn admin_error(status: StatusCode, kind: &str, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": { "type": kind, "message": message } })),
    )
        .into_response()
}

fn bad_account_id() -> Response {
    admin_error(StatusCode::BAD_REQUEST, "invalid_request", BAD_ACCOUNT_ID)
}

/// `PUT /admin/keys/{id}/account` puts an API key in the account it names.
/// The workers that joined with the key serve that account from then on.
///
/// Releases before accounts kept virtual models, cloud keys, limits and
/// routing settings under a key's own ID, and the upgrade made each of
/// those keys the one key of an account with that ID. What such an account
/// holds goes with its key, so this is also how a key's things are brought
/// into an account that other keys share.
async fn admin_keys_account_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
    Path(id): Path<String>,
    Json(body): Json<SetKeyAccountBody>,
) -> Response {
    if let Err(status) = check_admin_auth(&state, &headers) {
        return status.into_response();
    }
    let account_id = match account_for_a_key(body.account_id.as_deref()) {
        Ok(account_id) => account_id,
        Err(refusal) => return *refusal,
    };
    let keys = match state.api_key_store.list_keys().await {
        Ok(keys) => keys,
        Err(e) => {
            tracing::error!("list_keys failed: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let Some(key) = keys.iter().find(|key| key.id == id && !key.revoked) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    // What the key holds alone, in the account named by its own ID, goes
    // first: if that is refused, the key stays where it is.
    let mut moved = None;
    if own_account_is_the_keys_alone(&keys, &id)
        && account_id != id
        && let Some(fleet) = &state.fleet
    {
        match fleet.transfer(&id, &account_id).await {
            Ok(report) => {
                state
                    .core
                    .lock()
                    .await
                    .adopt_managed_workers(&report.instances_moved, &account_id);
                moved = Some(report).filter(|report| !report.is_empty());
            }
            Err(error) => {
                return admin_error(StatusCode::CONFLICT, "conflict", &error.to_string());
            }
        }
    }
    let metadata = if key.account_id == account_id {
        key.clone()
    } else {
        match state.api_key_store.set_account(&id, &account_id).await {
            Ok(Some(metadata)) => metadata,
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(e) => {
                tracing::error!("set_account failed: {e}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    };
    let routing = state.core.lock().await.move_key(&id, &account_id);
    if let Some(config) = routing {
        state
            .hand_over_routing_config(&id, &account_id, &config)
            .await;
    }
    tracing::info!(key_id = %id, account_id = %account_id, "API key put in an account");
    Json(SetKeyAccountResponse { metadata, moved }).into_response()
}

/// `POST /admin/accounts/transfer` hands everything one account holds to
/// another: its API keys and the workers that joined with them, its routing
/// settings, and on a relay with virtual models its models, cloud keys,
/// limits and rented instances.
///
/// A relay from before accounts kept all of that for itself, and the
/// upgrade put it in the account
/// [`BEFORE_ACCOUNTS`](modelrelay_protocol::admin_api::BEFORE_ACCOUNTS).
/// This is how the first account made on such a relay takes it over.
/// Handing over twice moves nothing the second time.
async fn admin_accounts_transfer_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
    Json(body): Json<AccountTransferRequest>,
) -> Response {
    if let Err(status) = check_admin_auth(&state, &headers) {
        return status.into_response();
    }
    let (Ok(from), Ok(to)) = (
        named_account(&body.from_account_id),
        named_account(&body.to_account_id),
    ) else {
        return bad_account_id();
    };
    if from == to {
        return admin_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "the two accounts are the same",
        );
    }

    // The fleet's part goes first: if that is refused, nothing has moved.
    let mut fleet_report = None;
    if let Some(fleet) = &state.fleet {
        match fleet.transfer(&from, &to).await {
            Ok(report) => {
                state
                    .core
                    .lock()
                    .await
                    .adopt_managed_workers(&report.instances_moved, &to);
                fleet_report = Some(report);
            }
            Err(error) => {
                return admin_error(StatusCode::CONFLICT, "conflict", &error.to_string());
            }
        }
    }

    let keys = match state.api_key_store.list_keys().await {
        Ok(keys) => keys,
        Err(e) => {
            tracing::error!("list_keys failed: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let mut keys_moved = Vec::new();
    for key in keys
        .iter()
        .filter(|key| key.account_id == from && !key.revoked)
    {
        match state.api_key_store.set_account(&key.id, &to).await {
            Ok(Some(_)) => {
                let routing = state.core.lock().await.move_key(&key.id, &to);
                if let Some(config) = routing {
                    state.hand_over_routing_config(&key.id, &to, &config).await;
                }
                keys_moved.push(key.id.clone());
            }
            Ok(None) => {}
            Err(e) => {
                tracing::error!("set_account failed: {e}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    }

    let routing = state.core.lock().await.move_routing_config(&from, &to);
    let routing_moved = routing.is_some();
    if let Some(config) = routing {
        state.hand_over_routing_config(&from, &to, &config).await;
    }
    tracing::info!(
        from = %from,
        to = %to,
        keys = keys_moved.len(),
        routing_moved,
        "an account took over what another held"
    );
    Json(AccountTransferResponse {
        keys_moved,
        routing_moved,
        fleet: fleet_report,
    })
    .into_response()
}

/// Whether the account named by the ID of the key `id` is that key's
/// alone: what a release before accounts kept under the key, which goes
/// where the key goes. It is not when another key was since put in an
/// account by that name.
fn own_account_is_the_keys_alone(
    keys: &[modelrelay_protocol::admin_api::ApiKeyMetadata],
    id: &str,
) -> bool {
    !keys
        .iter()
        .any(|key| key.id != id && !key.revoked && key.account_id == id)
}

/// `GET /admin/accounts` lists the accounts the relay knows: every one that
/// has an API key or a virtual model.
async fn admin_accounts_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
) -> Response {
    if let Err(status) = check_admin_auth(&state, &headers) {
        return status.into_response();
    }
    let keys = match state.api_key_store.list_keys().await {
        Ok(keys) => keys,
        Err(e) => {
            tracing::error!("list_keys failed: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let models = match &state.fleet {
        Some(fleet) => fleet.model_counts().await,
        None => std::collections::BTreeMap::new(),
    };
    let blank = |account_id: &String| AccountView {
        account_id: account_id.clone(),
        keys: Vec::new(),
        virtual_models: 0,
    };
    let mut accounts = std::collections::BTreeMap::new();
    for (account_id, virtual_models) in models {
        accounts
            .entry(account_id.clone())
            .or_insert_with(|| blank(&account_id))
            .virtual_models = virtual_models;
    }
    for key in keys.into_iter().filter(|key| !key.revoked) {
        accounts
            .entry(key.account_id.clone())
            .or_insert_with(|| blank(&key.account_id))
            .keys
            .push(AccountKeyView {
                id: key.id,
                name: key.name,
            });
    }
    Json(AccountsResponse {
        accounts: accounts.into_values().collect(),
    })
    .into_response()
}

/// `DELETE /admin/keys/{id}` revokes an API key.
///
/// The workers that joined with the key are disconnected: a key that no
/// longer opens the relay keeps nothing connected to it.
///
/// An account outlives its keys, but with none left nothing can ask for its
/// models, so renting is turned off for it and what it registered is kept
/// for the key it is given next.
async fn admin_keys_revoke_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(status) = check_admin_auth(&state, &headers) {
        return status.into_response();
    }

    let keys = match state.api_key_store.list_keys().await {
        Ok(keys) => keys,
        Err(e) => {
            tracing::error!("list_keys failed: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let account_id = keys
        .iter()
        .find(|key| key.id == id)
        .map(|key| key.account_id.clone());
    let last_key = !keys
        .iter()
        .any(|key| key.id != id && !key.revoked && Some(&key.account_id) == account_id.as_ref());

    match state.api_key_store.revoke_key(&id).await {
        Ok(true) => {
            let disconnected = state.core.lock().await.evict_workers_of_key(&id);
            if disconnected > 0 {
                tracing::info!(key_id = %id, workers = disconnected, "disconnected the workers that joined with a revoked API key");
            }
            if let Some(fleet) = &state.fleet
                && let Some(account_id) = account_id
                && last_key
                && fleet
                    .switch_off(&account_id, "the account's last API key was revoked")
                    .await
            {
                tracing::info!(key_id = %id, account_id = %account_id, "renting turned off for an account with no API key");
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!("revoke_key failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Which account a call to `/admin/*` acts on or keeps to.
#[derive(Debug, Default, Deserialize)]
struct RoutingScopeQuery {
    /// `owner_key_id` is the name this had before accounts.
    #[serde(default, alias = "owner_key_id")]
    account_id: Option<String>,
}

/// The account whose routing settings a call acts on. Routing settings are
/// an account's own, so a call that names none is refused: there is no
/// account it could mean.
fn routing_account(query: &RoutingScopeQuery) -> Result<String, Box<Response>> {
    let Some(named) = listed_account(query) else {
        return Err(Box::new(account_required(
            "name the account whose routing settings or counters these are with ?account_id=",
        )));
    };
    named_account(named).map_err(|_| Box::new(bad_account_id()))
}

/// The one account a listing was asked to keep to. A listing that named
/// none is of every account.
fn listed_account(query: &RoutingScopeQuery) -> Option<&str> {
    query
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

async fn admin_routing_get_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
    Query(query): Query<RoutingScopeQuery>,
) -> Response {
    if let Err(status) = check_admin_auth(&state, &headers) {
        return status.into_response();
    }
    let owner_key_id = match routing_account(&query) {
        Ok(account) => account,
        Err(refusal) => return *refusal,
    };
    let snapshot = {
        let core = state.core.lock().await;
        core.routing_state_snapshot(&state.models_provider, &owner_key_id)
    };
    Json(snapshot).into_response()
}

async fn admin_routing_update_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
    Query(query): Query<RoutingScopeQuery>,
    Json(body): Json<UpdateRoutingConfigRequest>,
) -> Response {
    if let Err(status) = check_admin_auth(&state, &headers) {
        return status.into_response();
    }
    let owner_key_id = match routing_account(&query) {
        Ok(account) => account,
        Err(refusal) => return *refusal,
    };
    apply_routing_config_update(&state, owner_key_id, body).await
}

/// `GET /admin/routing/stats?account_id=` gives the routing counters of the
/// account it names. Counters are an account's own, so a call that names
/// none is refused.
async fn admin_routing_stats_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
    Query(query): Query<RoutingScopeQuery>,
) -> Response {
    if let Err(status) = check_admin_auth(&state, &headers) {
        return status.into_response();
    }
    let account = match routing_account(&query) {
        Ok(account) => account,
        Err(refusal) => return *refusal,
    };
    let telemetry = RoutingTelemetryDto::from(state.core.lock().await.routing_telemetry(&account));
    Json(telemetry).into_response()
}

/// `GET /v1/routing` shows the routing settings of the account whose API
/// key asks.
async fn public_routing_get_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
) -> Response {
    let owner_key_id = match check_client_api_key(&state, &headers).await {
        Ok(owner) => owner,
        Err(resp) => return *resp,
    };
    let snapshot = {
        let core = state.core.lock().await;
        core.routing_state_snapshot(&state.models_provider, &owner_key_id)
    };
    Json(snapshot).into_response()
}

/// `PUT /v1/routing` replaces the routing settings of the account whose
/// API key asks.
async fn public_routing_update_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
    Json(body): Json<UpdateRoutingConfigRequest>,
) -> Response {
    let owner_key_id = match check_client_api_key(&state, &headers).await {
        Ok(owner) => owner,
        Err(resp) => return *resp,
    };
    apply_routing_config_update(&state, owner_key_id, body).await
}

/// `GET /v1/routing/stats` gives the routing counters of the account whose
/// API key asks: what its own requests did, and nothing of any other's.
async fn public_routing_stats_handler(
    State(state): State<HttpState>,
    headers: AxumHeaderMap,
) -> Response {
    let account = match check_client_api_key(&state, &headers).await {
        Ok(account) => account,
        Err(resp) => return *resp,
    };
    let telemetry = RoutingTelemetryDto::from(state.core.lock().await.routing_telemetry(&account));
    Json(telemetry).into_response()
}

async fn apply_routing_config_update(
    state: &HttpState,
    owner_key_id: String,
    body: UpdateRoutingConfigRequest,
) -> Response {
    let validated = match validate_and_normalize_config(body.config) {
        Ok(cfg) => cfg,
        Err(RoutingStoreError::InvalidConfig(msg)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": {
                        "type": "invalid_request",
                        "message": msg,
                    }
                })),
            )
                .into_response();
        }
        Err(RoutingStoreError::Internal(msg)) => {
            tracing::error!("routing config validation error: {msg}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    if let Err(err) = state
        .routing_config_store
        .save_config(&owner_key_id, &validated)
        .await
    {
        tracing::error!("failed to persist routing config: {err}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let snapshot = {
        let mut core = state.core.lock().await;
        core.set_routing_config_for_owner(owner_key_id.clone(), validated);
        core.routing_state_snapshot(&state.models_provider, &owner_key_id)
    };
    Json(snapshot).into_response()
}

/// Extract client API key from `Authorization: Bearer <key>` or `x-api-key: <key>`
/// (supporting Anthropic SDKs and `OpenAI` SDKs equally).
pub(crate) fn extract_client_api_key(
    headers: &AxumHeaderMap,
) -> Result<Option<&str>, &'static str> {
    if let Some(auth_header) = headers.get(AUTHORIZATION) {
        let Ok(auth_str) = auth_header.to_str() else {
            return Err("Invalid authorization header");
        };
        let token = auth_str
            .strip_prefix("Bearer ")
            .or_else(|| auth_str.strip_prefix("bearer "))
            .unwrap_or(auth_str)
            .trim();
        if !token.is_empty() {
            return Ok(Some(token));
        }
    }

    if let Some(api_key_header) = headers.get("x-api-key") {
        let Ok(key_str) = api_key_header.to_str() else {
            return Err("Invalid x-api-key header");
        };
        let token = key_str.trim();
        if !token.is_empty() {
            return Ok(Some(token));
        }
    }

    Ok(None)
}

/// The account a request is made for: the account of the API key it
/// carries. A request with no key, or with one that is unknown or revoked,
/// is refused, whatever it asks for: there is nothing on a relay that
/// belongs to no account.
async fn check_client_api_key(
    state: &HttpState,
    headers: &AxumHeaderMap,
) -> Result<String, Box<Response>> {
    let token = match extract_client_api_key(headers) {
        Ok(Some(token)) => token,
        Ok(None) => {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({
                    "error": {
                        "type": "auth_error",
                        "message": "API key required"
                    }
                })),
            )
                .into_response()
                .into());
        }
        Err(message) => {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({
                    "error": {
                        "type": "auth_error",
                        "message": message
                    }
                })),
            )
                .into_response()
                .into());
        }
    };

    match state.api_key_store.validate_key(token).await {
        Ok(Some(key)) => Ok(key.account_id),
        Ok(None) => Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": {
                    "type": "auth_error",
                    "message": "Invalid API key"
                }
            })),
        )
            .into_response()
            .into()),
        Err(e) => {
            tracing::error!("validate_key failed: {e}");
            Err(StatusCode::INTERNAL_SERVER_ERROR.into_response().into())
        }
    }
}

fn extract_query_param(query: Option<&str>, key: &str) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        if k != key {
            return None;
        }
        let decoded = percent_decode_query_value(v);
        let trimmed = decoded.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

fn percent_decode_query_value(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Catch-all handler that proxies any path/method to a worker.
///
/// Extracts the model from the JSON body's `model` field, or from the
/// `X-Model` header. Provider routing can come from the body's `provider`
/// field or the `X-Provider` header (as a provider name filter).
async fn wildcard_handler(
    State(state): State<HttpState>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    req: Request,
) -> Response {
    let owner_key_id = match check_client_api_key(&state, req.headers()).await {
        Ok(owner_key_id) => owner_key_id,
        Err(response) => return *response,
    };
    // Preserve query parameters (e.g. Azure OpenAI `?api-version=...`).
    let endpoint_path = uri
        .path_and_query()
        .map_or_else(|| uri.path().to_string(), ToString::to_string);
    let query = uri.query().map(str::to_string);
    proxy_request_for_owner(
        state,
        owner_key_id,
        endpoint_path,
        query.as_deref(),
        req,
        false,
    )
    .await
}

/// Internal admin-authenticated inference proxy (`/admin/inference/{account_id}/{*rest}`),
/// enabling the hosted multi-account `modelrelay-agent` to run turns on any account's
/// `ModelRelay`-hosted model (virtual, real, or grouped) using `MODELRELAY_INTERNAL_SECRET`
/// without accessing raw user API keys. Always marks requests as internal agent traffic so
/// they never trigger recursive on-demand `DemandEvent`s.
async fn admin_inference_proxy_handler(
    State(state): State<HttpState>,
    Path((account_id, rest)): Path<(String, String)>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    req: Request,
) -> Response {
    if check_admin_auth(&state, req.headers()).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(owner) = named_account(&account_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": { "type": "invalid_request", "message": BAD_ACCOUNT_ID }
            })),
        )
            .into_response();
    };
    let clean_rest = rest.trim_start_matches('/');
    let endpoint_path = match uri.query() {
        Some(q) if !q.is_empty() => format!("/{clean_rest}?{q}"),
        _ => format!("/{clean_rest}"),
    };
    let query = uri.query().map(str::to_string);
    proxy_request_for_owner(state, owner, endpoint_path, query.as_deref(), req, true).await
}

#[allow(clippy::too_many_lines)]
async fn proxy_request_for_owner(
    state: HttpState,
    owner_key_id: String,
    endpoint_path: String,
    raw_query: Option<&str>,
    mut req: Request,
    force_internal_agent: bool,
) -> Response {
    let method = req.method().clone();
    let headers = req.headers().clone();

    if !state.provider_enabled {
        return availability_failure_response(RequestFailureReason::ProviderDisabled);
    }

    let method_str = method.as_str().to_string();

    let declared_content_length = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    if let Some(content_length) = declared_content_length
        && content_length > state.max_body_bytes as u64
    {
        tracing::warn!(
            endpoint = %endpoint_path,
            declared_content_length = content_length,
            max_body_bytes = state.max_body_bytes,
            "rejecting HTTP request: Content-Length exceeds maximum supported body size"
        );
        return payload_too_large_json_response(
            PayloadLimitKind::HttpBody,
            usize::try_from(content_length).ok(),
            state.max_body_bytes,
        );
    }

    DefaultBodyLimit::max(state.max_body_bytes).apply(&mut req);
    let body = match <String as FromRequest<()>>::from_request(req, &()).await {
        Ok(body) => body,
        Err(StringRejection::FailedToBufferBody(FailedToBufferBody::LengthLimitError(_))) => {
            tracing::warn!(
                endpoint = %endpoint_path,
                max_body_bytes = state.max_body_bytes,
                "rejecting HTTP request: streamed body exceeded maximum supported body size"
            );
            return payload_too_large_json_response(
                PayloadLimitKind::HttpBody,
                declared_content_length.and_then(|len| usize::try_from(len).ok()),
                state.max_body_bytes,
            );
        }
        Err(StringRejection::InvalidUtf8(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": {
                        "type": "invalid_request",
                        "message": "Request body must be valid UTF-8"
                    }
                })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": {
                        "type": "invalid_request",
                        "message": "Failed to read request body"
                    }
                })),
            )
                .into_response();
        }
    };

    let parsed = prefix::parse_proxy_request(&method_str, &endpoint_path, &headers, &body);
    let model = parsed.model;
    let is_streaming = parsed.is_streaming;
    let provider_routing = parsed.provider_routing;
    let routing_hints = parsed.routing_hints;

    // Fall back to X-Model header or `?model=<id>` query parameter (e.g. llama.cpp `/props?model=...`).
    let model = model
        .or_else(|| {
            headers
                .get("x-model")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
        .or_else(|| extract_query_param(raw_query, "model"));

    let Some(model) = model else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": {
                    "type": "invalid_request",
                    "message": "model is required (in JSON body or X-Model header)"
                }
            })),
        )
            .into_response();
    };

    // Allow X-Provider header as a shorthand for provider.only routing.
    let provider_routing = provider_routing.or_else(|| {
        headers
            .get("x-provider")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|provider_name| ProviderRouting {
                only: Some(vec![provider_name.to_string()]),
                ..Default::default()
            })
    });

    let mut forwarded_headers = forwarded_request_headers(&headers);
    if force_internal_agent {
        forwarded_headers.insert(
            crate::workload_telemetry::INTERNAL_AGENT_HEADER.to_string(),
            "1".to_string(),
        );
    }
    let base_encoded_ws_bytes = encoded_request_ws_bytes(
        "",
        &model,
        &endpoint_path,
        &method_str,
        is_streaming,
        &body,
        &forwarded_headers,
    );
    if base_encoded_ws_bytes > state.max_ws_message_bytes {
        tracing::warn!(
            endpoint = %endpoint_path,
            model = %model,
            body_bytes = body.len(),
            encoded_ws_bytes = base_encoded_ws_bytes,
            max_ws_message_bytes = state.max_ws_message_bytes,
            "rejecting HTTP request: encoded WebSocket envelope exceeds server limit"
        );
        return payload_too_large_json_response(
            PayloadLimitKind::ServerWebSocket,
            Some(base_encoded_ws_bytes),
            state.max_ws_message_bytes,
        );
    }

    // A virtual model may have no worker yet. Its requests wait for one to
    // boot, unless it cannot start, or this is only a probe for metadata.
    let on_demand = {
        let core = state.core.lock().await;
        core.on_demand_admission(&owner_key_id, &model)
    }
    .map(|admission| OnDemandRequest {
        owner_key_id: owner_key_id.clone(),
        model: model.clone(),
        admission,
    });
    if let Some(request) = &on_demand
        && !request.admission.served
    {
        if let Some(reason) = request.admission.refusal() {
            return model_unavailable_response(&request.model, reason, None);
        }
        if is_metadata_probe_path(&endpoint_path) {
            return model_unavailable_response(
                &request.model,
                "it is not running; a request for the model starts it",
                None,
            );
        }
    }

    if is_streaming {
        return stream_worker_backed_http_response(
            state,
            headers,
            forwarded_headers,
            owner_key_id,
            model,
            body,
            endpoint_path,
            method_str,
            provider_routing,
            routing_hints,
            base_encoded_ws_bytes,
            on_demand,
        )
        .await;
    }

    let client_debug = client_requested_debug_headers(&headers);
    let (pending, expose_debug) = {
        let mut core = state.core.lock().await;
        let expose_debug = client_debug || core.should_expose_debug_headers(&owner_key_id);
        match core.submit_http_response_request_prepared(
            &state.models_provider,
            model,
            &endpoint_path,
            &method_str,
            body,
            forwarded_headers,
            provider_routing,
            owner_key_id,
            routing_hints,
            Some(base_encoded_ws_bytes),
        ) {
            Ok(pending) => (pending, expose_debug),
            Err(failure) => return availability_failure_response(failure.reason),
        }
    };

    let request_id = pending.request_id.clone();
    let mut cancellation_guard = HttpRequestCancellationGuard::new(state.core.clone(), &pending);
    let effective_timeout = if is_metadata_probe_path(&endpoint_path) {
        Some(
            state
                .request_timeout
                .map_or(METADATA_PROBE_TIMEOUT, |limit| {
                    limit.min(METADATA_PROBE_TIMEOUT)
                }),
        )
    } else {
        with_cold_start(state.request_timeout, on_demand.as_ref())
    };
    let wait_result = match effective_timeout {
        Some(limit) => tokio::time::timeout(limit, pending.response_rx).await.ok(),
        None => Some(pending.response_rx.await),
    };

    match wait_result {
        Some(Ok(Ok(response))) => {
            cancellation_guard.disarm();
            let route_debug = if expose_debug {
                state
                    .core
                    .lock()
                    .await
                    .take_request_route_debug(&request_id)
            } else {
                None
            };
            let mut http_resp = response_complete_to_http_response(response);
            attach_route_debug_headers(&mut http_resp, route_debug.as_ref());
            http_resp
        }
        Some(Ok(Err(reason))) => {
            cancellation_guard.disarm();
            on_demand_failure_response(&state, on_demand.as_ref(), reason).await
        }
        Some(Err(_)) => {
            cancellation_guard.disarm();
            bad_gateway_json_response("Worker response channel closed unexpectedly")
        }
        None => {
            cancellation_guard.disarm();
            let mut core = state.core.lock().await;
            let _ = core.cancel_request(&request_id, CancelReason::RequestTimedOut);
            tracing::warn!(request_id = %request_id, "unary HTTP request timed out");
            gateway_timeout_json_response("Request timed out waiting for worker response")
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_worker_backed_http_response(
    state: HttpState,
    headers: AxumHeaderMap,
    forwarded_headers: HeaderMap,
    owner_key_id: String,
    model: String,
    body: String,
    endpoint_path: String,
    method: String,
    provider_routing: Option<ProviderRouting>,
    routing_hints: RequestRoutingHints,
    base_encoded_ws_bytes: usize,
    on_demand: Option<OnDemandRequest>,
) -> Response {
    if !state.provider_enabled {
        return availability_failure_response(RequestFailureReason::ProviderDisabled);
    }

    let client_debug = client_requested_debug_headers(&headers);
    let (mut pending, expose_debug) = {
        let mut core = state.core.lock().await;
        let expose_debug = client_debug || core.should_expose_debug_headers(&owner_key_id);
        match core.submit_http_streaming_request_prepared(
            &state.models_provider,
            model,
            &endpoint_path,
            &method,
            body,
            forwarded_headers,
            provider_routing,
            owner_key_id,
            routing_hints,
            Some(base_encoded_ws_bytes),
        ) {
            Ok(pending) => (pending, expose_debug),
            Err(failure) => return availability_failure_response(failure.reason),
        }
    };

    let request_id = pending.request_id.clone();
    let mut cancellation_guard =
        HttpRequestCancellationGuard::new_streaming(state.core.clone(), &pending);
    let first_event = match with_cold_start(state.request_timeout, on_demand.as_ref()) {
        Some(limit) => tokio::time::timeout(limit, pending.event_rx.recv())
            .await
            .ok(),
        None => Some(pending.event_rx.recv().await),
    };

    match first_event {
        Some(Some(HttpResponseEvent::Chunk(first_chunk))) => {
            let route_debug = if expose_debug {
                state
                    .core
                    .lock()
                    .await
                    .take_request_route_debug(&request_id)
            } else {
                None
            };
            let mut resp = streaming_http_response(
                first_chunk,
                pending,
                cancellation_guard,
                state.core,
                state.request_timeout,
            );
            attach_route_debug_headers(&mut resp, route_debug.as_ref());
            resp
        }
        Some(Some(HttpResponseEvent::Complete(response))) => {
            cancellation_guard.disarm();
            let route_debug = if expose_debug {
                state
                    .core
                    .lock()
                    .await
                    .take_request_route_debug(&request_id)
            } else {
                None
            };
            let mut resp = response_complete_to_http_response(response);
            attach_route_debug_headers(&mut resp, route_debug.as_ref());
            resp
        }
        Some(Some(HttpResponseEvent::Failure(reason))) => {
            cancellation_guard.disarm();
            on_demand_failure_response(&state, on_demand.as_ref(), reason).await
        }
        Some(Some(HttpResponseEvent::WorkerError(message))) => {
            cancellation_guard.disarm();
            bad_gateway_json_response(&message)
        }
        Some(None) => {
            cancellation_guard.disarm();
            bad_gateway_json_response("Worker response stream closed before sending any data")
        }
        None => {
            cancellation_guard.disarm();
            let mut core = state.core.lock().await;
            let _ = core.cancel_request(&request_id, CancelReason::RequestTimedOut);
            tracing::warn!(request_id = %request_id, "streaming request timed out before first chunk");
            gateway_timeout_json_response("Request timed out waiting for first streaming chunk")
        }
    }
}

fn client_requested_debug_headers(headers: &AxumHeaderMap) -> bool {
    headers
        .get("x-modelrelay-debug")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true")
        })
}

fn attach_route_debug_headers(response: &mut Response, debug: Option<&RouteDebugInfo>) {
    let Some(debug) = debug else {
        return;
    };
    let headers = response.headers_mut();
    if let Ok(val) = HeaderValue::from_str(&debug.worker_name) {
        headers.insert(HeaderName::from_static("x-modelrelay-worker"), val);
    }
    headers.insert(
        HeaderName::from_static("x-modelrelay-route-reason"),
        HeaderValue::from_static(debug.reason.as_str()),
    );
    if let Ok(val) = HeaderValue::from_str(&debug.matched_prefix_bytes.to_string()) {
        headers.insert(
            HeaderName::from_static("x-modelrelay-prefix-match-bytes"),
            val,
        );
    }
}

fn is_hop_by_hop_header(name: &HeaderName, connection_tokens: &HashSet<String>) -> bool {
    *name == CONNECTION
        || *name == TRANSFER_ENCODING
        || *name == UPGRADE
        || *name == TE
        || *name == TRAILER
        || *name == PROXY_AUTHENTICATE
        || *name == PROXY_AUTHORIZATION
        || name.as_str().eq_ignore_ascii_case("keep-alive")
        || name.as_str().eq_ignore_ascii_case("trailers")
        || connection_tokens.contains(&name.as_str().to_ascii_lowercase())
}

fn parse_connection_header_tokens(headers: &AxumHeaderMap) -> HashSet<String> {
    let mut tokens = HashSet::new();
    for value in headers.get_all(CONNECTION) {
        if let Ok(raw) = value.to_str() {
            for token in raw.split(',') {
                let trimmed = token.trim().to_ascii_lowercase();
                if !trimmed.is_empty() {
                    tokens.insert(trimmed);
                }
            }
        }
    }
    tokens
}

/// Headers that belong strictly to the client↔proxy HTTP hop (browser CORS /
/// fetch metadata, cookies, and ingress forwarding headers) and must never be
/// relayed to local inference backends behind a worker. Forwarding `Origin` or
/// `Referer` causes localhost backends with DNS-rebinding / CORS guards (such
/// as Ollama, llama-server, or loom) to reject already-authenticated browser
/// requests with `403 Forbidden`.
fn is_client_hop_header(name: &HeaderName) -> bool {
    let lower = name.as_str();
    lower.eq_ignore_ascii_case("origin")
        || lower.eq_ignore_ascii_case("referer")
        || lower.eq_ignore_ascii_case("cookie")
        || lower.eq_ignore_ascii_case("forwarded")
        || lower.eq_ignore_ascii_case("x-real-ip")
        || lower.eq_ignore_ascii_case("true-client-ip")
        || lower.eq_ignore_ascii_case("cdn-loop")
        || lower.starts_with("sec-fetch-")
        || lower.starts_with("sec-ch-")
        || lower.starts_with("x-forwarded-")
        || lower.starts_with("cf-")
}

fn forwarded_request_headers(headers: &AxumHeaderMap) -> HeaderMap {
    let connection_tokens = parse_connection_header_tokens(headers);

    headers
        .iter()
        .filter(|(name, _)| {
            *name != CONTENT_LENGTH
                && *name != HOST
                && *name != ACCEPT_ENCODING
                && *name != EXPECT
                && !is_hop_by_hop_header(name, &connection_tokens)
                && !is_client_hop_header(name)
                // The key is the relay's, for the account it names. It is
                // never passed on to a worker's backend.
                && *name != AUTHORIZATION
                && !name.as_str().eq_ignore_ascii_case("x-api-key")
        })
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_ascii_lowercase(), value.to_string()))
        })
        .collect()
}

fn format_sse_error(error_type: &str, message: &str) -> Bytes {
    let payload = serde_json::json!({
        "error": {
            "type": error_type,
            "message": message,
        }
    });
    Bytes::from(format!("event: error\ndata: {payload}\n\n"))
}

struct StreamState {
    next_chunk: Option<String>,
    event_rx: tokio::sync::mpsc::Receiver<HttpResponseEvent>,
    cancellation_guard: HttpRequestCancellationGuard,
    core: Arc<Mutex<ProxyServerCore>>,
    request_id: String,
    stream_idle_timeout: Option<Duration>,
    streamed_bytes: usize,
    terminated: bool,
}

#[allow(clippy::too_many_lines)]
fn streaming_http_response(
    first_chunk: String,
    pending: PendingStreamingHttpResponse,
    cancellation_guard: HttpRequestCancellationGuard,
    core: Arc<Mutex<ProxyServerCore>>,
    stream_idle_timeout: Option<Duration>,
) -> Response {
    let state = StreamState {
        next_chunk: Some(first_chunk),
        event_rx: pending.event_rx,
        cancellation_guard,
        core,
        request_id: pending.request_id,
        stream_idle_timeout,
        streamed_bytes: 0,
        terminated: false,
    };

    let stream = stream::unfold(state, |mut st| async move {
        if st.terminated {
            return None;
        }

        if let Some(chunk) = st.next_chunk.take() {
            let next_total = st.streamed_bytes.saturating_add(chunk.len());
            if next_total > MAX_STREAM_RESPONSE_BYTES {
                // Cancel worker immediately so it aborts upstream generation.
                st.cancellation_guard
                    .cancel_now(CancelReason::ClientDisconnected);
                st.terminated = true;
                return Some((
                    Ok::<_, std::convert::Infallible>(Bytes::from_static(
                        OVERSIZED_STREAM_ERROR_SSE.as_bytes(),
                    )),
                    st,
                ));
            }
            st.streamed_bytes = next_total;
            return Some((Ok::<_, std::convert::Infallible>(Bytes::from(chunk)), st));
        }

        let next_event = match st.stream_idle_timeout {
            Some(limit) => tokio::time::timeout(limit, st.event_rx.recv()).await.ok(),
            None => Some(st.event_rx.recv().await),
        };

        match next_event {
            Some(Some(HttpResponseEvent::Chunk(chunk))) => {
                let next_total = st.streamed_bytes.saturating_add(chunk.len());
                if next_total > MAX_STREAM_RESPONSE_BYTES {
                    st.cancellation_guard
                        .cancel_now(CancelReason::ClientDisconnected);
                    st.terminated = true;
                    Some((
                        Ok(Bytes::from_static(OVERSIZED_STREAM_ERROR_SSE.as_bytes())),
                        st,
                    ))
                } else {
                    st.streamed_bytes = next_total;
                    Some((Ok(Bytes::from(chunk)), st))
                }
            }
            Some(Some(HttpResponseEvent::Complete(_)) | None) => {
                st.cancellation_guard.disarm();
                None
            }
            Some(Some(HttpResponseEvent::Failure(reason))) => {
                st.cancellation_guard.disarm();
                st.terminated = true;
                let sse = match reason {
                    RequestFailureReason::WorkerDisconnectedMidStream => {
                        Bytes::from_static(STREAM_DISCONNECTED_ERROR_SSE.as_bytes())
                    }
                    RequestFailureReason::PayloadTooLarge {
                        size_bytes,
                        max_bytes,
                    } => {
                        let msg = payload_too_large_message(
                            PayloadLimitKind::WorkerWebSocket,
                            Some(size_bytes),
                            max_bytes,
                        );
                        format_sse_error("payload_too_large", &msg)
                    }
                    other => format_sse_error("stream_error", failure_reason_message(other)),
                };
                Some((Ok(sse), st))
            }
            Some(Some(HttpResponseEvent::WorkerError(message))) => {
                st.cancellation_guard.disarm();
                st.terminated = true;
                Some((Ok(format_sse_error("backend_error", &message)), st))
            }
            None => {
                st.cancellation_guard.disarm();
                {
                    let mut core = st.core.lock().await;
                    let _ = core.cancel_request(&st.request_id, CancelReason::RequestTimedOut);
                }
                tracing::warn!(
                    request_id = %st.request_id,
                    "streaming HTTP response timed out waiting for next chunk"
                );
                st.terminated = true;
                Some((
                    Ok(Bytes::from_static(STREAM_TIMEOUT_ERROR_SSE.as_bytes())),
                    st,
                ))
            }
        }
    });

    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

fn response_complete_to_http_response(response: ResponseCompleteMessage) -> Response {
    let mut http_response = Response::new(response.body.unwrap_or_default().into());
    *http_response.status_mut() =
        StatusCode::from_u16(response.status_code).unwrap_or(StatusCode::BAD_GATEWAY);

    let connection_tokens: HashSet<String> = response
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
        .flat_map(|(_, value)| {
            value
                .split(',')
                .map(|token| token.trim().to_ascii_lowercase())
                .filter(|token| !token.is_empty())
        })
        .collect();

    for (name, value) in response.headers {
        let Ok(header_name) = HeaderName::try_from(name) else {
            continue;
        };
        if header_name == CONTENT_LENGTH
            || is_hop_by_hop_header(&header_name, &connection_tokens)
            || header_name.as_str().starts_with("access-control-")
        {
            continue;
        }
        let Ok(header_value) = HeaderValue::from_str(&value) else {
            continue;
        };
        http_response
            .headers_mut()
            .insert(header_name, header_value);
    }

    http_response
}

fn bad_gateway_json_response(message: &str) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(serde_json::json!({
            "error": {
                "type": "backend_error",
                "message": message,
            }
        })),
    )
        .into_response()
}

fn gateway_timeout_json_response(message: &str) -> Response {
    (
        StatusCode::GATEWAY_TIMEOUT,
        Json(serde_json::json!({
            "error": {
                "type": "timeout",
                "message": message,
            }
        })),
    )
        .into_response()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PayloadLimitKind {
    HttpBody,
    ServerWebSocket,
    WorkerWebSocket,
}

fn format_byte_limit(bytes: usize) -> String {
    const MIB: usize = 1024 * 1024;
    const KIB: usize = 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB ({bytes} bytes)", bytes / MIB)
    } else if bytes >= MIB {
        let tenths = (bytes as u128).saturating_mul(10) / (MIB as u128);
        format!("{}.{} MiB ({bytes} bytes)", tenths / 10, tenths % 10)
    } else if bytes >= KIB && bytes.is_multiple_of(KIB) {
        format!("{} KiB ({bytes} bytes)", bytes / KIB)
    } else {
        format!("{bytes} bytes")
    }
}

fn payload_too_large_message(
    kind: PayloadLimitKind,
    actual_bytes: Option<usize>,
    limit_bytes: usize,
) -> String {
    match kind {
        PayloadLimitKind::HttpBody => {
            let limit = format_byte_limit(limit_bytes);
            if let Some(actual) = actual_bytes {
                format!(
                    "Request body ({}) exceeds the maximum supported HTTP request body limit of {limit}",
                    format_byte_limit(actual)
                )
            } else {
                format!(
                    "Request body exceeds the maximum supported HTTP request body limit of {limit}"
                )
            }
        }
        PayloadLimitKind::ServerWebSocket => {
            let limit = format_byte_limit(limit_bytes);
            if let Some(actual) = actual_bytes {
                format!(
                    "Encoded request payload ({}, including WebSocket envelope and JSON escaping overhead) exceeds the server WebSocket message limit of {limit}",
                    format_byte_limit(actual)
                )
            } else {
                format!(
                    "Encoded request payload exceeds the server WebSocket message limit of {limit}"
                )
            }
        }
        PayloadLimitKind::WorkerWebSocket => {
            if limit_bytes == 0 {
                if let Some(actual) = actual_bytes {
                    format!(
                        "Encoded request payload ({}, including WebSocket envelope and JSON escaping overhead) exceeded the worker WebSocket message size limit",
                        format_byte_limit(actual)
                    )
                } else {
                    "Encoded request payload exceeded the worker WebSocket message size limit"
                        .to_string()
                }
            } else {
                let limit = format_byte_limit(limit_bytes);
                if let Some(actual) = actual_bytes {
                    format!(
                        "Encoded request payload ({}, including WebSocket envelope and JSON escaping overhead) exceeds the applicable WebSocket message limit of {limit}",
                        format_byte_limit(actual)
                    )
                } else {
                    format!(
                        "Encoded request payload exceeds the applicable WebSocket message limit of {limit}"
                    )
                }
            }
        }
    }
}

fn payload_too_large_json_response(
    kind: PayloadLimitKind,
    actual_bytes: Option<usize>,
    limit_bytes: usize,
) -> Response {
    let message = payload_too_large_message(kind, actual_bytes, limit_bytes);
    let mut error_obj = serde_json::Map::new();
    error_obj.insert(
        "type".to_string(),
        Value::String("payload_too_large".to_string()),
    );
    error_obj.insert(
        "code".to_string(),
        Value::String("payload_too_large".to_string()),
    );
    error_obj.insert("message".to_string(), Value::String(message));
    if limit_bytes > 0 {
        error_obj.insert(
            "limit_bytes".to_string(),
            Value::Number(serde_json::Number::from(limit_bytes)),
        );
    }
    if let Some(actual) = actual_bytes {
        error_obj.insert(
            "actual_bytes".to_string(),
            Value::Number(serde_json::Number::from(actual)),
        );
    }

    (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(serde_json::json!({ "error": Value::Object(error_obj) })),
    )
        .into_response()
}

fn is_metadata_probe_path(endpoint_path: &str) -> bool {
    let path = endpoint_path
        .split_once('?')
        .map_or(endpoint_path, |(path, _)| path);
    matches!(
        path,
        "/props" | "/api/v1/models" | "/api/v0/models" | "/api/show"
    )
}

const fn failure_reason_message(reason: RequestFailureReason) -> &'static str {
    match reason {
        RequestFailureReason::QueueTimedOut => "Request timed out waiting for worker",
        RequestFailureReason::QueueFull => "Service temporarily at capacity, please retry",
        RequestFailureReason::NoWorkersAvailable => "No workers available to handle request",
        RequestFailureReason::EndpointNotSupported => {
            "Connected worker does not support this endpoint path"
        }
        RequestFailureReason::PayloadTooLarge { .. } => {
            "Request payload exceeds the maximum supported size"
        }
        RequestFailureReason::ProviderDisabled => "Provider is currently disabled",
        RequestFailureReason::MaxRequeuesExceeded => {
            "Request could not be processed after multiple attempts"
        }
        RequestFailureReason::ProviderDeleted => "Internal server error processing request",
        RequestFailureReason::GracefulShutdownTimedOut => {
            "Service temporarily unavailable while workers shut down"
        }
        RequestFailureReason::ServerShuttingDown => crate::shutdown::RETRY_MESSAGE,
        RequestFailureReason::RequestAlreadyCanceled => "Request was canceled",
        RequestFailureReason::WorkerDisconnectedMidStream => "Worker disconnected mid-stream",
        RequestFailureReason::ModelUnavailable => "The model could not be started",
    }
}

/// A request for a virtual model: who asked, for what, and how the relay
/// treats it.
struct OnDemandRequest {
    owner_key_id: String,
    model: String,
    admission: OnDemandAdmission,
}

/// The time to wait for a response, with room for the model's cold start.
fn with_cold_start(
    request_timeout: Option<Duration>,
    on_demand: Option<&OnDemandRequest>,
) -> Option<Duration> {
    let extra = on_demand.map_or(Duration::ZERO, |request| request.admission.queue_timeout);
    request_timeout.map(|limit| limit.saturating_add(extra))
}

/// `503` for a virtual model that has no worker and will not get one soon.
fn model_unavailable_response(
    model: &str,
    reason: &str,
    retry_after_secs: Option<u64>,
) -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({
            "error": {
                "type": "model_unavailable",
                "code": "virtual_model_unavailable",
                "message": format!("Virtual model {model} is unavailable: {reason}"),
            }
        })),
    )
        .into_response();
    if let Some(secs) = retry_after_secs {
        response
            .headers_mut()
            .insert(axum::http::header::RETRY_AFTER, HeaderValue::from(secs));
    }
    response
}

/// The response for a request that failed before any worker answered. For a
/// virtual model it says what is holding the model up.
async fn on_demand_failure_response(
    state: &HttpState,
    on_demand: Option<&OnDemandRequest>,
    reason: RequestFailureReason,
) -> Response {
    let Some(request) = on_demand else {
        return availability_failure_response(reason);
    };
    match reason {
        RequestFailureReason::ModelUnavailable => {
            let why = state
                .core
                .lock()
                .await
                .on_demand_admission(&request.owner_key_id, &request.model)
                .and_then(|admission| admission.blocked);
            model_unavailable_response(
                &request.model,
                why.as_deref().unwrap_or("it could not be started"),
                None,
            )
        }
        RequestFailureReason::QueueTimedOut if !request.admission.served => {
            model_unavailable_response(
                &request.model,
                &format!(
                    "it was still starting after {} seconds; it keeps starting, so retry shortly",
                    request.admission.queue_timeout.as_secs()
                ),
                Some(30),
            )
        }
        other => availability_failure_response(other),
    }
}

fn availability_failure_response(reason: RequestFailureReason) -> Response {
    if let RequestFailureReason::PayloadTooLarge {
        size_bytes,
        max_bytes,
    } = reason
    {
        return payload_too_large_json_response(
            PayloadLimitKind::WorkerWebSocket,
            Some(size_bytes),
            max_bytes,
        );
    }

    let status = match reason {
        RequestFailureReason::WorkerDisconnectedMidStream => StatusCode::BAD_GATEWAY,
        RequestFailureReason::EndpointNotSupported => StatusCode::NOT_FOUND,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    let message = failure_reason_message(reason);

    let mut response = (
        status,
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (
                HeaderName::from_static("x-content-type-options"),
                HeaderValue::from_static("nosniff"),
            ),
        ],
        format!("{message}\n"),
    )
        .into_response();
    if reason == RequestFailureReason::ServerShuttingDown {
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            HeaderValue::from(crate::shutdown::RETRY_AFTER_SECS),
        );
    }
    response
}

struct HttpRequestCancellationGuard {
    core: Arc<Mutex<ProxyServerCore>>,
    request_id: String,
    armed: bool,
}

impl HttpRequestCancellationGuard {
    fn new(core: Arc<Mutex<ProxyServerCore>>, pending: &PendingHttpResponse) -> Self {
        Self {
            core,
            request_id: pending.request_id.clone(),
            armed: true,
        }
    }

    fn new_streaming(
        core: Arc<Mutex<ProxyServerCore>>,
        pending: &PendingStreamingHttpResponse,
    ) -> Self {
        Self {
            core,
            request_id: pending.request_id.clone(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn cancel_now(&mut self, reason: CancelReason) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let core = self.core.clone();
        let request_id = self.request_id.clone();
        tokio::spawn(async move {
            let mut core = core.lock().await;
            let _ = core.cancel_request(&request_id, reason);
        });
    }
}

impl Drop for HttpRequestCancellationGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let core = self.core.clone();
        let request_id = self.request_id.clone();
        tokio::spawn(async move {
            let mut core = core.lock().await;
            let _ = core.cancel_request(&request_id, CancelReason::ClientDisconnected);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarded_request_headers_strips_browser_origin_and_proxy_headers() {
        let mut raw = AxumHeaderMap::new();
        raw.insert(
            "origin",
            HeaderValue::from_static("https://chat.neuralcolumn.com"),
        );
        raw.insert(
            "referer",
            HeaderValue::from_static("https://chat.neuralcolumn.com/"),
        );
        raw.insert("cookie", HeaderValue::from_static("sid=secret"));
        raw.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        raw.insert("sec-fetch-mode", HeaderValue::from_static("cors"));
        raw.insert(
            "sec-ch-ua",
            HeaderValue::from_static("\"Chromium\";v=\"130\""),
        );
        raw.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.10"));
        raw.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        raw.insert("forwarded", HeaderValue::from_static("for=203.0.113.10"));
        raw.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.10"));
        raw.insert(
            "authorization",
            HeaderValue::from_static("Bearer mr_live_secret"),
        );
        raw.insert("content-type", HeaderValue::from_static("application/json"));
        raw.insert("accept", HeaderValue::from_static("text/event-stream"));
        raw.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));

        let forwarded = forwarded_request_headers(&raw);

        for stripped in [
            "origin",
            "referer",
            "cookie",
            "sec-fetch-site",
            "sec-fetch-mode",
            "sec-ch-ua",
            "x-forwarded-for",
            "x-forwarded-proto",
            "forwarded",
            "cf-connecting-ip",
            "authorization",
        ] {
            assert!(
                !forwarded.contains_key(stripped),
                "expected {stripped} to be stripped from forwarded headers"
            );
        }
        assert_eq!(
            forwarded.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            forwarded.get("accept").map(String::as_str),
            Some("text/event-stream")
        );
        assert_eq!(
            forwarded.get("anthropic-version").map(String::as_str),
            Some("2023-06-01")
        );
    }

    #[test]
    fn response_complete_strips_backend_cors_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type".to_string(), "application/json".to_string());
        headers.insert(
            "access-control-allow-origin".to_string(),
            "http://localhost:3000".to_string(),
        );
        let resp = response_complete_to_http_response(ResponseCompleteMessage {
            request_id: "req-1".to_string(),
            status_code: 200,
            headers,
            body: Some("{}".to_string()),
            token_counts: None,
        });
        assert!(!resp.headers().contains_key("access-control-allow-origin"));
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
    }
}
