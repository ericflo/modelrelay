//! The GPU fleet inside the relay.
//!
//! Three things live here: [`CoreRelay`], which is what the fleet sees of the
//! relay (the queue to read demand from, the workers to drain and drop); the
//! endpoints that manage virtual models, cloud keys and instances, mounted
//! under both `/v1` and `/admin`; and the three endpoints a rented instance
//! calls with its join token.
//!
//! Everything here belongs to one account: virtual models, cloud keys,
//! limits, instances and spend. Every API key of an account reaches the
//! same ones, and no account reaches another's. Nothing is shared.
//!
//! Managing the fleet spends money on someone's cloud account. Under `/v1`
//! a caller presents an API key and acts on that key's account. Under
//! `/admin` the dashboard presents the secret it shares with the relay and
//! names the account it acts for with `?account_id=`: the secret acts for
//! no account of its own.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, RawForm, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post, put},
};
use modelrelay_fleet::{
    ApiError, Fleet, Relay, RelayView, Report, Route, Scope, Scopes, WorkerLoad,
};
use modelrelay_protocol::fleet_api::{
    ClearModelHoldRequest, CredentialInput, CredentialProvider, FleetSettings,
    FleetTransferRequest, InstanceActionRequest, InstanceState, LaunchInstanceRequest,
    ReallocateInstanceRequest, ResourceConstraints, VirtualModelSpec, WarmLeaseRequest,
};
use modelrelay_protocol::workload_api::{
    AgentCompactRequest, AgentStatusReport, AgentTriggerRequest, AgenticAccountsResponse,
    FleetWakeKind, WorkloadSnapshot, WorkloadStreamEvent,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::agent_history::{AgentHistoryQuery, AgentHistoryStore};
use crate::api_keys::{BAD_ACCOUNT_ID, named_account};
use crate::http::{HttpState, check_admin_auth, extract_client_api_key};
use crate::workload_telemetry::{now_unix_ms, now_unix_secs};
use crate::{OnDemandListing, OnDemandModel, ProxyServerCore};

/// The longest list of instances or events one call returns.
const MAX_LIST: usize = 1000;

/// What the fleet sees of the relay.
pub struct CoreRelay {
    core: Arc<Mutex<ProxyServerCore>>,
}

impl CoreRelay {
    #[must_use]
    pub const fn new(core: Arc<Mutex<ProxyServerCore>>) -> Self {
        Self { core }
    }
}

#[async_trait]
impl Relay for CoreRelay {
    async fn wake_agent(&self, key: modelrelay_fleet::ModelKey, kind: FleetWakeKind) {
        self.core.lock().await.workload_hub().emit_fleet(key, kind);
    }

    async fn remaining_wait(&self, key: &modelrelay_fleet::ModelKey) -> Option<Duration> {
        self.core
            .lock()
            .await
            .remaining_model_wait(key, std::time::Instant::now())
    }

    async fn observe(&self) -> RelayView {
        let core = self.core.lock().await;
        let mut view = RelayView {
            queued: core
                .on_demand_queue_depths()
                .into_iter()
                .map(|(key, waiting)| (key, u32::try_from(waiting).unwrap_or(u32::MAX)))
                .collect(),
            workers: core
                .managed_workers()
                .into_iter()
                .map(|worker| {
                    (
                        worker.instance_id,
                        WorkerLoad {
                            worker_id: worker.worker_id,
                            in_flight: u32::try_from(worker.in_flight_count).unwrap_or(u32::MAX),
                            agent_in_flight: u32::try_from(worker.agent_in_flight)
                                .unwrap_or(u32::MAX),
                            last_client_at: worker.last_client_at,
                            draining: worker.is_draining,
                            listing: worker.listing,
                        },
                    )
                })
                .collect(),
            ..RelayView::default()
        };
        for request in core
            .provider_queues
            .values()
            .flatten()
            .filter(|r| r.is_internal_agent)
        {
            *view
                .agent_queued
                .entry((request.owner_key_id.clone(), request.model.clone()))
                .or_default() += 1;
        }
        view
    }

    async fn publish(&self, routes: Vec<Route>) {
        let mut thresholds = HashMap::<String, HashMap<String, u32>>::new();
        let models = routes
            .into_iter()
            .map(|route| {
                if let Some(at) = route.wake_at_demand {
                    thresholds
                        .entry(route.owner.clone())
                        .or_default()
                        .insert(route.model_id.clone(), at);
                }
                (
                    (route.owner, route.model_id),
                    OnDemandModel {
                        queue_timeout: Duration::from_secs(route.queue_timeout_secs),
                        blocked: route.block,
                        listed: route.listed,
                        starting: route.starting,
                        listing: OnDemandListing {
                            set: route.listing.set,
                            last: route.listing.last,
                            context_length: route.listing.context_length,
                        },
                    },
                )
            })
            .collect();
        let mut core = self.core.lock().await;
        core.scale_up_thresholds = thresholds;
        // Requests the change refuses have already been answered.
        let _ = core.set_on_demand_models(models);
    }

    async fn drain(&self, instance_id: &str, timeout: Duration) {
        let mut core = self.core.lock().await;
        if let Some(worker_id) = core.managed_worker_id(instance_id) {
            core.begin_worker_drain(&worker_id, Some("the instance is idle"), timeout);
        }
    }

    async fn disconnect(&self, instance_id: &str) {
        let mut core = self.core.lock().await;
        while let Some(worker_id) = core.managed_worker_id(instance_id) {
            if core.evict_worker(&worker_id).is_none() {
                break;
            }
        }
    }
}

/// How the relay hands instances a worker binary, when it does, plus optional
/// read-only access to the shared PostgreSQL `mr_agent_durable_entries` store.
#[derive(Debug, Clone, Default)]
pub struct FleetHttpOptions {
    /// A `modelrelay-worker` binary for Linux x86-64 to serve at
    /// `/v1/fleet/worker`. Instances are sent there only when the fleet's
    /// worker URLs name that path.
    pub worker_binary: Option<PathBuf>,
    /// Optional PostgreSQL handle for browsing everlasting `pi-durable` history.
    pub agent_history: AgentHistoryStore,
}

#[derive(Clone)]
struct FleetState {
    http: HttpState,
    fleet: Arc<Fleet>,
    options: FleetHttpOptions,
    /// True for the `/admin` mount, which answers only to the dashboard
    /// service. False for `/v1`, which answers only to API keys.
    admin_only: bool,
}

/// The fleet's routers: the first for the public listener's `/v1`, the
/// second for `/admin`.
pub(crate) fn routers(
    http: &HttpState,
    fleet: &Arc<Fleet>,
    options: &FleetHttpOptions,
) -> (Router, Router) {
    let state = |admin_only| FleetState {
        http: http.clone(),
        fleet: Arc::clone(fleet),
        options: options.clone(),
        admin_only,
    };
    let public = management("/v1")
        .route("/v1/fleet/bootstrap", get(bootstrap_handler))
        .route("/v1/fleet/report", post(report_handler))
        .route("/v1/fleet/worker", get(worker_binary_handler))
        .with_state(state(false));
    let admin = management("/admin")
        .route("/admin/fleet/transfer", post(transfer_handler))
        .route("/admin/workload/accounts", get(agentic_accounts_handler))
        .route(
            "/admin/workload/agent/daemon-heartbeat",
            post(daemon_heartbeat_handler),
        )
        .with_state(state(true));
    (public, admin)
}

fn management(prefix: &str) -> Router<FleetState> {
    let at = |path: &str| format!("{prefix}{path}");
    Router::new()
        .route(
            &at("/virtual-models"),
            get(list_models_handler).post(create_model_handler),
        )
        .route(
            &at("/virtual-models/{*model_id}"),
            get(get_model_handler)
                .put(put_model_handler)
                .delete(delete_model_handler),
        )
        .route(&at("/fleet/credentials"), get(list_credentials_handler))
        .route(
            &at("/fleet/credentials/{provider}"),
            put(put_credential_handler).delete(delete_credential_handler),
        )
        .route(
            &at("/fleet/credentials/{provider}/verify"),
            post(verify_credential_handler),
        )
        .route(
            &at("/fleet/settings"),
            get(get_settings_handler).put(put_settings_handler),
        )
        .route(
            &at("/fleet/instances"),
            get(list_instances_handler).post(launch_instance_handler),
        )
        .route(
            &at("/fleet/instances/{id}"),
            get(get_instance_handler).delete(end_instance_handler),
        )
        .route(
            &at("/fleet/instances/{id}/drain"),
            post(drain_instance_handler),
        )
        .route(
            &at("/fleet/instances/{id}/reallocate"),
            post(reallocate_instance_handler),
        )
        .route(
            &at("/fleet/instances/{id}/standby"),
            post(standby_instance_handler),
        )
        .route(
            &at("/fleet/models/clear-hold"),
            post(clear_model_hold_handler),
        )
        .route(
            &at("/fleet/leases"),
            get(list_leases_handler).post(upsert_lease_handler),
        )
        .route(
            &at("/fleet/leases/{lease_id}"),
            put(put_lease_handler).delete(delete_lease_handler),
        )
        .route(&at("/fleet/events"), get(events_handler))
        .route(&at("/fleet/spend"), get(spend_handler))
        .route(&at("/fleet/offers"), post(offers_handler))
        .route(&at("/workload/snapshot"), get(workload_snapshot_handler))
        .route(&at("/workload/events"), get(workload_events_sse_handler))
        .route(&at("/workload/agent/status"), get(agent_status_handler))
        .route(&at("/workload/agent/history"), get(agent_history_handler))
        .route(
            &at("/workload/agent/history/{entry_id}"),
            get(agent_history_item_handler),
        )
        .route(&at("/workload/agent/report"), post(agent_report_handler))
        .route(&at("/workload/agent/trigger"), post(agent_trigger_handler))
        .route(&at("/workload/agent/compact"), post(agent_compact_handler))
}

/// Which account a call acts on. Under `/v1` it is the account of the API
/// key the call carries, and nothing here is read. Under `/admin` the
/// dashboard service names the account it acts for.
#[derive(Debug, Default, Deserialize)]
struct ScopeQuery {
    /// The account, under `/admin`. `owner_key_id` is the name this had
    /// before accounts.
    #[serde(default, alias = "owner_key_id")]
    account_id: Option<String>,
    /// `all`, under `/admin`, to list across every account.
    #[serde(default)]
    scope: Option<String>,
}

struct Access {
    /// The account the call acts on.
    owner: Scope,
    /// The accounts a listing covers: that account.
    scopes: Scopes,
}

fn error_response(status: StatusCode, kind: &str, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": { "type": kind, "message": message } })),
    )
        .into_response()
}

fn api_error(error: ApiError) -> Response {
    match error {
        ApiError::BadRequest(message) => {
            error_response(StatusCode::BAD_REQUEST, "invalid_request", &message)
        }
        ApiError::NotFound(message) => error_response(StatusCode::NOT_FOUND, "not_found", &message),
        ApiError::Conflict(message) => error_response(StatusCode::CONFLICT, "conflict", &message),
    }
}

impl FleetState {
    /// The one account a call acts on, or the refusal to send back (boxed:
    /// a response is far larger than an [`Access`]).
    ///
    /// Under `/v1` that is the account of the API key the call carries.
    /// Under `/admin` the caller is the dashboard service, which presents
    /// the secret it shares with the relay and names the account. Neither
    /// has a default: there is no account that belongs to nobody.
    async fn access(
        &self,
        headers: &HeaderMap,
        query: &ScopeQuery,
    ) -> Result<Access, Box<Response>> {
        if self.admin_only {
            if check_admin_auth(&self.http, headers).is_err() {
                return Err(Box::new(StatusCode::FORBIDDEN.into_response()));
            }
            let Some(named) = named_in(query) else {
                return Err(Box::new(error_response(
                    StatusCode::BAD_REQUEST,
                    "account_required",
                    "name the account this is for with ?account_id=",
                )));
            };
            let Ok(owner) = named_account(named) else {
                return Err(Box::new(error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    BAD_ACCOUNT_ID,
                )));
            };
            return Ok(Access {
                scopes: Scopes::One(owner.clone()),
                owner,
            });
        }
        let Ok(Some(token)) = extract_client_api_key(headers) else {
            return Err(Box::new(error_response(
                StatusCode::UNAUTHORIZED,
                "auth_error",
                "Managing virtual models needs an API key",
            )));
        };
        match self.http.api_key_store.validate_key(token).await {
            Ok(Some(key)) => Ok(Access {
                owner: key.account_id.clone(),
                scopes: Scopes::One(key.account_id),
            }),
            Ok(None) => Err(Box::new(error_response(
                StatusCode::UNAUTHORIZED,
                "auth_error",
                "Invalid API key",
            ))),
            Err(error) => {
                tracing::error!("validate_key failed: {error}");
                Err(Box::new(StatusCode::INTERNAL_SERVER_ERROR.into_response()))
            }
        }
    }

    /// The accounts a listing covers: the caller's one account, or under
    /// `/admin` with `?scope=all` and no account named, every account.
    async fn listing(
        &self,
        headers: &HeaderMap,
        query: &ScopeQuery,
    ) -> Result<Scopes, Box<Response>> {
        if self.admin_only
            && named_in(query).is_none()
            && query.scope.as_deref() == Some("all")
            && check_admin_auth(&self.http, headers).is_ok()
        {
            return Ok(Scopes::All);
        }
        Ok(self.access(headers, query).await?.scopes)
    }
}

/// The account a query names, if it names one.
fn named_in(query: &ScopeQuery) -> Option<&str> {
    query
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|named| !named.is_empty())
}

async fn list_models_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> Response {
    match state.listing(&headers, &query).await {
        Ok(scopes) => Json(state.fleet.list_models(&scopes).await).into_response(),
        Err(response) => *response,
    }
}

async fn create_model_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Json(body): Json<Value>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    // Parsed here, not by the extractor, so that what is wrong with a
    // registration comes back as a sentence the dashboard can show.
    let spec = match serde_json::from_value::<VirtualModelSpec>(body) {
        Ok(spec) => spec,
        Err(error) => return api_error(ApiError::BadRequest(error.to_string())),
    };
    match state.fleet.put_model(&access.owner, spec, true).await {
        Ok(view) => (StatusCode::CREATED, Json(view)).into_response(),
        Err(error) => api_error(error),
    }
}

async fn get_model_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Path(model_id): Path<String>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    match state.fleet.get_model(&access.owner, &model_id).await {
        Some(view) => Json(view).into_response(),
        None => api_error(ApiError::NotFound(format!(
            "there is no virtual model named {model_id}"
        ))),
    }
}

/// `PUT` registers or replaces. The body's `model_id` may be left out; when
/// given it must match the path.
async fn put_model_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Path(model_id): Path<String>,
    Json(mut body): Json<Value>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let Some(fields) = body.as_object_mut() else {
        return api_error(ApiError::BadRequest(
            "the body must be a JSON object".to_string(),
        ));
    };
    match fields.get("model_id").and_then(Value::as_str) {
        Some(named) if named.trim() != model_id => {
            return api_error(ApiError::BadRequest(format!(
                "the body names {named}, the path {model_id}"
            )));
        }
        Some(_) => {}
        None => {
            fields.insert("model_id".to_string(), Value::String(model_id.clone()));
        }
    }
    let spec = match serde_json::from_value::<VirtualModelSpec>(body) {
        Ok(spec) => spec,
        Err(error) => return api_error(ApiError::BadRequest(error.to_string())),
    };
    match state.fleet.put_model(&access.owner, spec, false).await {
        Ok(view) => Json(view).into_response(),
        Err(error) => api_error(error),
    }
}

async fn delete_model_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Path(model_id): Path<String>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    match state.fleet.delete_model(&access.owner, &model_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => api_error(error),
    }
}

async fn list_credentials_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> Response {
    match state.access(&headers, &query).await {
        Ok(access) => Json(state.fleet.list_credentials(&access.owner).await).into_response(),
        Err(response) => *response,
    }
}

fn provider_named(name: &str) -> Result<CredentialProvider, ApiError> {
    CredentialProvider::ALL
        .into_iter()
        .find(|provider| provider.as_str() == name)
        .ok_or_else(|| ApiError::NotFound(format!("there is no provider named {name}")))
}

async fn put_credential_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Path(provider): Path<String>,
    Json(input): Json<CredentialInput>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let provider = match provider_named(&provider) {
        Ok(provider) => provider,
        Err(error) => return api_error(error),
    };
    match state
        .fleet
        .put_credential(&access.owner, provider, input)
        .await
    {
        Ok(view) => Json(view).into_response(),
        Err(error) => api_error(error),
    }
}

async fn delete_credential_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Path(provider): Path<String>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let provider = match provider_named(&provider) {
        Ok(provider) => provider,
        Err(error) => return api_error(error),
    };
    match state.fleet.delete_credential(&access.owner, provider).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => api_error(error),
    }
}

async fn verify_credential_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Path(provider): Path<String>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let provider = match provider_named(&provider) {
        Ok(provider) => provider,
        Err(error) => return api_error(error),
    };
    match state.fleet.verify_credential(&access.owner, provider).await {
        Ok(view) => Json(view).into_response(),
        Err(error) => api_error(error),
    }
}

async fn get_settings_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> Response {
    match state.access(&headers, &query).await {
        Ok(access) => Json(state.fleet.settings(&access.owner).await).into_response(),
        Err(response) => *response,
    }
}

async fn put_settings_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Json(settings): Json<FleetSettings>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let previous = state.fleet.settings(&access.owner).await;
    match state.fleet.put_settings(&access.owner, settings).await {
        Ok(saved) => {
            let hub = state.http.core.lock().await.workload_hub();
            hub.emit_settings_changed(access.owner.clone(), saved.orchestrator_mode);
            // A newly selected model can finally serve a decision that
            // arrived while the account had no configured agent.
            let model_changed = previous.agentic.as_ref().and_then(|a| a.model_id.as_ref())
                != saved.agentic.as_ref().and_then(|a| a.model_id.as_ref());
            if saved.orchestrator_mode == modelrelay_protocol::fleet_api::OrchestratorMode::Agentic
                && (previous.orchestrator_mode != saved.orchestrator_mode || model_changed)
            {
                for (key, kind) in outstanding_work(&state, Some(&access.owner)).await {
                    hub.emit_fleet(key, kind);
                }
            }
            Json(saved).into_response()
        }
        Err(error) => api_error(error),
    }
}

/// `POST /admin/fleet/transfer` moves everything the relay holds for one
/// account to another: its virtual models, cloud keys, limits and running
/// instances, and its routing settings unless the account it moves to has
/// saved its own. The instances that move keep running, and their workers
/// serve the account they moved to.
async fn transfer_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Json(request): Json<FleetTransferRequest>,
) -> Response {
    if check_admin_auth(&state.http, &headers).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let (Ok(from), Ok(to)) = (
        named_account(&request.from_account_id),
        named_account(&request.to_account_id),
    ) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", BAD_ACCOUNT_ID);
    };
    if from == to {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "the two accounts are the same",
        );
    }
    match state.fleet.transfer(&from, &to).await {
        Ok(report) => {
            let routing = {
                let mut core = state.http.core.lock().await;
                core.adopt_managed_workers(&report.instances_moved, &to);
                core.move_routing_config(&from, &to)
            };
            if let Some(config) = routing {
                state
                    .http
                    .hand_over_routing_config(&from, &to, &config)
                    .await;
            }
            Json(report).into_response()
        }
        Err(error) => api_error(error),
    }
}

#[derive(Debug, Default, Deserialize)]
struct ListQuery {
    #[serde(default, alias = "owner_key_id")]
    account_id: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    /// Whether instances that have ended are listed too.
    #[serde(default)]
    include_ended: Option<bool>,
    #[serde(default)]
    limit: Option<usize>,
}

impl ListQuery {
    fn scope(&self) -> ScopeQuery {
        ScopeQuery {
            account_id: self.account_id.clone(),
            scope: self.scope.clone(),
        }
    }

    fn limit(&self, default: usize) -> usize {
        self.limit.unwrap_or(default).clamp(1, MAX_LIST)
    }
}

async fn list_instances_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Response {
    match state.listing(&headers, &query.scope()).await {
        Ok(scopes) => Json(
            state
                .fleet
                .list_instances(
                    &scopes,
                    query.include_ended.unwrap_or(true),
                    query.limit(200),
                )
                .await,
        )
        .into_response(),
        Err(response) => *response,
    }
}

async fn launch_instance_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Json(mut body): Json<LaunchInstanceRequest>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    body.autoscale |= headers
        .get(crate::INTERNAL_AGENT_HEADER)
        .is_some_and(|v| v == "1");
    match state.fleet.launch_manual(&access.owner, body).await {
        Ok(instance) => (StatusCode::CREATED, Json(instance)).into_response(),
        Err(error) => api_error(error),
    }
}

async fn get_instance_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Path(instance_id): Path<String>,
) -> Response {
    let scopes = match state.listing(&headers, &query).await {
        Ok(scopes) => scopes,
        Err(response) => return *response,
    };
    match state.fleet.get_instance(&scopes, &instance_id).await {
        Some(instance) => Json(instance).into_response(),
        None => api_error(ApiError::NotFound(format!(
            "there is no instance {instance_id}"
        ))),
    }
}

async fn drain_instance_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Path(instance_id): Path<String>,
    body: Option<Json<InstanceActionRequest>>,
) -> Response {
    let scopes = match state.listing(&headers, &query).await {
        Ok(scopes) => scopes,
        Err(response) => return *response,
    };
    let reason = body.and_then(|Json(req)| req.reason);
    match state
        .fleet
        .drain_instance(&scopes, &instance_id, reason.as_deref())
        .await
    {
        Ok(instance) => (StatusCode::ACCEPTED, Json(instance)).into_response(),
        Err(error) => api_error(error),
    }
}

async fn reallocate_instance_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Path(instance_id): Path<String>,
    Json(mut body): Json<ReallocateInstanceRequest>,
) -> Response {
    let scopes = match state.listing(&headers, &query).await {
        Ok(scopes) => scopes,
        Err(response) => return *response,
    };
    body.autoscale |= headers
        .get(crate::INTERNAL_AGENT_HEADER)
        .is_some_and(|v| v == "1");
    match state
        .fleet
        .reallocate_instance(&scopes, &instance_id, body)
        .await
    {
        Ok(instance) => (StatusCode::ACCEPTED, Json(instance)).into_response(),
        Err(error) => api_error(error),
    }
}

async fn standby_instance_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Path(instance_id): Path<String>,
    body: Option<Json<InstanceActionRequest>>,
) -> Response {
    let scopes = match state.listing(&headers, &query).await {
        Ok(scopes) => scopes,
        Err(response) => return *response,
    };
    let reason = body.and_then(|Json(req)| req.reason);
    match state
        .fleet
        .park_instance_standby(&scopes, &instance_id, reason.as_deref())
        .await
    {
        Ok(instance) => (StatusCode::ACCEPTED, Json(instance)).into_response(),
        Err(error) => api_error(error),
    }
}

#[derive(Debug, Default, Deserialize)]
struct EndInstanceQuery {
    #[serde(default, alias = "owner_key_id")]
    account_id: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

async fn end_instance_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<EndInstanceQuery>,
    Path(instance_id): Path<String>,
) -> Response {
    let scope_query = ScopeQuery {
        account_id: query.account_id,
        scope: query.scope,
    };
    let scopes = match state.listing(&headers, &scope_query).await {
        Ok(scopes) => scopes,
        Err(response) => return *response,
    };
    match state
        .fleet
        .end_instance_with_reason(&scopes, &instance_id, query.reason.as_deref())
        .await
    {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(error) => api_error(error),
    }
}

async fn clear_model_hold_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Json(body): Json<ClearModelHoldRequest>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    match state
        .fleet
        .clear_model_hold(&access.owner, &body.model_id)
        .await
    {
        Ok(view) => Json(view).into_response(),
        Err(error) => api_error(error),
    }
}

async fn list_leases_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> Response {
    match state.listing(&headers, &query).await {
        Ok(scopes) => Json(state.fleet.list_warm_leases(&scopes).await).into_response(),
        Err(response) => *response,
    }
}

async fn upsert_lease_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Json(body): Json<WarmLeaseRequest>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    match state.fleet.upsert_warm_lease(&access.owner, body).await {
        // Upsert wakes the fleet immediately. Its minimum-shortfall edge
        // covers new leases, increased floors and recovery without duplicates.
        Ok((view, _)) => Json(view).into_response(),
        Err(error) => api_error(error),
    }
}

async fn put_lease_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Path(lease_id): Path<String>,
    Json(mut body): Json<WarmLeaseRequest>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    body.lease_id = Some(lease_id);
    match state.fleet.upsert_warm_lease(&access.owner, body).await {
        // Upsert wakes the fleet immediately. Its minimum-shortfall edge
        // covers new leases, increased floors and recovery without duplicates.
        Ok((view, _)) => Json(view).into_response(),
        Err(error) => api_error(error),
    }
}

async fn delete_lease_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Path(lease_id): Path<String>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    match state
        .fleet
        .delete_warm_lease(&access.owner, &lease_id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => api_error(error),
    }
}

async fn workload_snapshot_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let core_snapshot = {
        let core = state.http.core.lock().await;
        core.workload_core_snapshot(&state.http.models_provider, &access.owner)
    };
    let fleet_health = state.fleet.health();
    let fleet_settings = state.fleet.settings(&access.owner).await;
    let virtual_models = state.fleet.list_models(&access.scopes).await.data;
    let all_instances = state
        .fleet
        .list_instances(&access.scopes, true, 50)
        .await
        .data;
    let (live_instances, recent_instances) = all_instances
        .into_iter()
        .partition(|instance| instance.state != InstanceState::Terminated);
    let spend = state.fleet.spend(&access.scopes).await;
    let credentials = state.fleet.list_credentials(&access.owner).await.data;
    let recent_events = state.fleet.events(&access.scopes, 50).await.data;
    let host_cooldowns = state.fleet.host_cooldowns(&access.owner).await;
    let cloud_strikes = state.fleet.cloud_strikes(&access.owner).await;
    let model_notes = state.fleet.model_notes(&access.owner).await;
    let warm_leases = state.fleet.warm_leases_for(&access.owner).await;

    let mut fleet_wakes = std::collections::BTreeMap::<_, Vec<_>>::new();
    for ((_, model), kind) in outstanding_work(&state, Some(&access.owner)).await {
        fleet_wakes.entry(model).or_default().push(kind);
    }
    let snapshot = WorkloadSnapshot {
        fleet_wakes,
        account_id: access.owner,
        timestamp_unix: now_unix_secs(),
        timestamp_ms: now_unix_ms(),
        uptime_secs: state.http.started_at.elapsed().as_secs(),
        fleet_health,
        fleet_settings,
        system_windows: core_snapshot.system_windows,
        model_queues: core_snapshot.model_queues,
        model_catalog: core_snapshot.model_catalog,
        workers: core_snapshot.workers,
        virtual_models,
        live_instances,
        recent_instances,
        spend,
        credentials,
        recent_events,
        host_cooldowns,
        cloud_strikes,
        model_notes,
        warm_leases,
        routing: core_snapshot.routing,
    };
    Json(snapshot).into_response()
}

fn stream_event_account(event: &WorkloadStreamEvent) -> &str {
    match event {
        WorkloadStreamEvent::Demand(demand) => &demand.account_id,
        WorkloadStreamEvent::Fleet { account_id, .. }
        | WorkloadStreamEvent::ManualTrigger { account_id, .. }
        | WorkloadStreamEvent::CompactRequested { account_id, .. }
        | WorkloadStreamEvent::SettingsChanged { account_id, .. } => account_id,
    }
}

fn stream_event_name(event: &WorkloadStreamEvent) -> &'static str {
    match event {
        WorkloadStreamEvent::Demand(_) => "demand",
        WorkloadStreamEvent::Fleet { .. } => "fleet",
        WorkloadStreamEvent::ManualTrigger { .. } => "manual_trigger",
        WorkloadStreamEvent::CompactRequested { .. } => "compact_requested",
        WorkloadStreamEvent::SettingsChanged { .. } => "settings_changed",
    }
}

async fn agentic_accounts_handler(State(state): State<FleetState>, headers: HeaderMap) -> Response {
    if !state.admin_only || check_admin_auth(&state.http, &headers).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let data = state.fleet.agentic_accounts().await;
    Json(AgenticAccountsResponse { data }).into_response()
}

async fn daemon_heartbeat_handler(State(state): State<FleetState>, headers: HeaderMap) -> Response {
    if !state.admin_only || check_admin_auth(&state.http, &headers).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let hub = state.http.core.lock().await.workload_hub();
    hub.record_hosted_daemon_heartbeat();
    StatusCode::NO_CONTENT.into_response()
}

fn waiting_clients(
    core: &ProxyServerCore,
    owner: Option<&str>,
) -> HashSet<modelrelay_fleet::ModelKey> {
    core.provider_queues
        .values()
        .flatten()
        .filter(|r| {
            !r.is_internal_agent
                && !r.is_internal_probe
                && owner.is_none_or(|id| r.owner_key_id == id)
        })
        .map(|r| (r.owner_key_id.clone(), r.model.clone()))
        .collect()
}

/// Subscribe before reading current conditions. This closes the gap between
/// connecting and observing work, even after a disconnect or a lagged receiver.
/// Only this subscriber sees the catch-up events.
async fn outstanding_work(
    state: &FleetState,
    owner: Option<&str>,
) -> Vec<(modelrelay_fleet::ModelKey, FleetWakeKind)> {
    let scopes = owner.map_or(Scopes::All, |id| Scopes::One(id.to_owned()));
    let pending = state.fleet.pending_agent_wakes(&scopes).await;
    let core = state.http.core.lock().await;
    pending
        .into_iter()
        .chain(
            waiting_clients(&core, owner)
                .into_iter()
                .map(|key| (key, FleetWakeKind::QueuedDemand)),
        )
        .collect()
}

async fn workload_events_sse_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> Response {
    let owner_filter: Option<String> = if state.admin_only && query.scope.as_deref() == Some("all")
    {
        if check_admin_auth(&state.http, &headers).is_err() {
            return StatusCode::FORBIDDEN.into_response();
        }
        None
    } else {
        match state.access(&headers, &query).await {
            Ok(access) => Some(access.owner),
            Err(response) => return *response,
        }
    };
    let hub = state.http.core.lock().await.workload_hub();
    let rx = hub.subscribe();
    let pending = outstanding_work(&state, owner_filter.as_deref())
        .await
        .into_iter()
        .map(move |(key, kind)| hub.fleet_event(key, kind));
    let stream = futures_util::stream::unfold(
        (rx, owner_filter, pending),
        |(mut rx, owner_filter, mut pending)| async move {
            loop {
                let event = if let Some(event) = pending.next() {
                    event
                } else {
                    match rx.recv().await {
                        Ok(event) => event,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            let payload =
                                serde_json::json!({ "type": "lagged", "skipped": skipped });
                            let event = Event::default().event("lagged").data(payload.to_string());
                            return Some((
                                Ok::<Event, Infallible>(event),
                                (rx, owner_filter, pending),
                            ));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                    }
                };
                if owner_filter
                    .as_deref()
                    .is_none_or(|owner| stream_event_account(&event) == owner)
                    && let Ok(json) = serde_json::to_string(&event)
                {
                    let event = Event::default().event(stream_event_name(&event)).data(json);
                    return Some((Ok::<Event, Infallible>(event), (rx, owner_filter, pending)));
                }
            }
        },
    );
    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keepalive"),
        )
        .into_response()
}

#[derive(Debug, Default, Deserialize)]
struct AgentHistoryParams {
    #[serde(default, alias = "owner_key_id")]
    account_id: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    before_id: Option<i64>,
    #[serde(default)]
    trigger: Option<String>,
    #[serde(default)]
    only_tools: bool,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    include_briefing: bool,
}

impl AgentHistoryParams {
    fn scope(&self) -> ScopeQuery {
        ScopeQuery {
            account_id: self.account_id.clone(),
            scope: self.scope.clone(),
        }
    }
}

async fn agent_status_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let settings = state.fleet.settings(&access.owner).await;
    let hub = state.http.core.lock().await.workload_hub();
    Json(hub.agent_status(&access.owner, &settings)).into_response()
}

async fn agent_history_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(params): Query<AgentHistoryParams>,
) -> Response {
    let access = match state.access(&headers, &params.scope()).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let settings = state.fleet.settings(&access.owner).await;
    let fallback_report = {
        let hub = state.http.core.lock().await.workload_hub();
        hub.agent_status(&access.owner, &settings).report
    };
    let history_query = AgentHistoryQuery {
        limit: params.limit.unwrap_or(20),
        before_id: params.before_id,
        trigger: params.trigger,
        only_tools: params.only_tools,
        query: params.q,
        include_briefing: params.include_briefing,
    };
    let resp = state
        .options
        .agent_history
        .list_history(&access.owner, &history_query, fallback_report.as_ref())
        .await;
    Json(resp).into_response()
}

async fn agent_history_item_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Path(entry_id): Path<i64>,
    Query(query): Query<ScopeQuery>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let settings = state.fleet.settings(&access.owner).await;
    let fallback_report = {
        let hub = state.http.core.lock().await.workload_hub();
        hub.agent_status(&access.owner, &settings).report
    };
    match state
        .options
        .agent_history
        .get_item(&access.owner, entry_id, fallback_report.as_ref())
        .await
    {
        Some(item) => Json(item).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn agent_report_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Json(report): Json<AgentStatusReport>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let hub = state.http.core.lock().await.workload_hub();
    hub.update_agent_report(&access.owner, report);
    StatusCode::NO_CONTENT.into_response()
}

async fn agent_trigger_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    body: Option<Json<AgentTriggerRequest>>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let reason = body
        .and_then(|Json(req)| req.reason)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "manual check requested from dashboard".to_string());
    let hub = state.http.core.lock().await.workload_hub();
    hub.emit_manual_trigger(access.owner, reason);
    StatusCode::ACCEPTED.into_response()
}

async fn agent_compact_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    body: Option<Json<AgentCompactRequest>>,
) -> Response {
    let access = match state.access(&headers, &query).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let instructions = body
        .and_then(|Json(req)| req.instructions)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let hub = state.http.core.lock().await.workload_hub();
    hub.emit_compact_requested(access.owner, instructions);
    StatusCode::ACCEPTED.into_response()
}

async fn events_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Response {
    match state.listing(&headers, &query.scope()).await {
        Ok(scopes) => Json(state.fleet.events(&scopes, query.limit(200)).await).into_response(),
        Err(response) => *response,
    }
}

async fn spend_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> Response {
    match state.listing(&headers, &query).await {
        Ok(scopes) => Json(state.fleet.spend(&scopes).await).into_response(),
        Err(response) => *response,
    }
}

/// What the scope's keys could rent right now for the given constraints.
/// Nothing is rented.
async fn offers_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
    Json(constraints): Json<ResourceConstraints>,
) -> Response {
    match state.access(&headers, &query).await {
        Ok(access) => Json(state.fleet.offers(&access.owner, &constraints).await).into_response(),
        Err(response) => *response,
    }
}

/// The join token an instance presents.
fn join_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

fn plain_text(status: StatusCode, body: impl Into<Body>) -> Response {
    let mut response = Response::new(body.into());
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
struct BootstrapQuery {
    cloud_id: Option<String>,
}

/// Stage 2 of an instance's boot: the script that serves the model and
/// starts its worker.
async fn bootstrap_handler(
    State(state): State<FleetState>,
    Query(query): Query<BootstrapQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(token) = join_token(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    match state
        .fleet
        .bootstrap_with_cloud_id(token, query.cloud_id.as_deref())
        .await
    {
        Some(script) => plain_text(StatusCode::OK, script),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// An instance's report on itself. The reply `reload` tells it to switch
/// assignment in place; `terminate` tells it to stop.
async fn report_handler(
    State(state): State<FleetState>,
    headers: HeaderMap,
    RawForm(form): RawForm,
) -> Response {
    let Some(token) = join_token(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let mut report = Report::default();
    for (name, value) in form_fields(&form) {
        match name.as_str() {
            "phase" => report.phase = value,
            "detail" => report.detail = value,
            "log" => report.log = value,
            "cloud_id" => report.cloud_id = value,
            "generation" => report.generation = value.trim().parse().ok(),
            "cuda_major" => report.cuda_major = value.trim().parse().ok(),
            "cuda_version" => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    report.cuda_version = Some(trimmed.to_string());
                }
            }
            "vram_gb" => report.vram_gb = value.trim().parse().ok(),
            "gpu_count" => report.gpu_count = value.trim().parse().ok(),
            _ => {}
        }
    }
    match state.fleet.report(token, report).await {
        Some(directive) => plain_text(StatusCode::OK, directive.as_str()),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Decodes an `application/x-www-form-urlencoded` body. Bytes that are not
/// UTF-8, as in a log cut mid-character, are replaced rather than refused.
fn form_fields(body: &[u8]) -> Vec<(String, String)> {
    body.split(|byte| *byte == b'&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let mut halves = pair.splitn(2, |byte| *byte == b'=');
            let name = halves.next().unwrap_or_default();
            let value = halves.next().unwrap_or_default();
            (form_decode(name), form_decode(value))
        })
        .collect()
}

fn form_decode(raw: &[u8]) -> String {
    let hex = |byte: u8| {
        char::from(byte)
            .to_digit(16)
            .and_then(|n| u8::try_from(n).ok())
    };
    let mut out = Vec::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        match raw[index] {
            b'+' => out.push(b' '),
            b'%' => {
                let pair = raw
                    .get(index + 1)
                    .copied()
                    .and_then(hex)
                    .zip(raw.get(index + 2).copied().and_then(hex));
                if let Some((high, low)) = pair {
                    out.push(high * 16 + low);
                    index += 2;
                } else {
                    out.push(b'%');
                }
            }
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The worker binary, for instances whose image has none. Only a caller
/// with a live join token gets it.
async fn worker_binary_handler(State(state): State<FleetState>, headers: HeaderMap) -> Response {
    let Some(token) = join_token(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !state.fleet.authorize_instance(token).await {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(path) = &state.options.worker_binary else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match tokio::fs::read(path).await {
        Ok(bytes) => {
            let mut response = Response::new(Body::from(bytes));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            response
        }
        Err(error) => {
            tracing::error!(path = %path.display(), %error, "cannot read the worker binary to serve");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_bodies_decode() {
        let fields =
            form_fields(b"phase=loading&detail=50%25+done&log=a%0Ab&empty=&cloud_id=abc-1");
        assert_eq!(
            fields,
            vec![
                ("phase".to_string(), "loading".to_string()),
                ("detail".to_string(), "50% done".to_string()),
                ("log".to_string(), "a\nb".to_string()),
                ("empty".to_string(), String::new()),
                ("cloud_id".to_string(), "abc-1".to_string()),
            ]
        );
    }

    #[test]
    fn a_broken_escape_or_a_cut_character_is_kept_not_refused() {
        assert_eq!(form_decode(b"100%"), "100%");
        assert_eq!(form_decode(b"%zz"), "%zz");
        // The first byte of a two-byte character, alone.
        assert_eq!(form_decode(b"ok%C3"), "ok\u{fffd}");
    }
}
