use std::fmt::Write;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::{Form, Json};
use modelrelay_protocol::admin_api::{
    ApiKeyMetadata, RoutingStateResponse, UpdateRoutingConfigRequest,
};
use modelrelay_web::templates::{
    FleetPanelConfig, RoutingPanelConfig, render_fleet_panel, render_routing_panel,
};
use tower_sessions::Session;

use crate::state::CloudState;

use super::{OptionalSession, accounts, csrf};

// ─── Helpers shared across handlers ─────────────────────────────────────────

/// Load `user_id` from session, returning a redirect to /login if absent.
async fn require_user(session: &Session) -> Result<uuid::Uuid, Redirect> {
    let user_id: Option<String> = session.get("user_id").await.unwrap_or(None);
    let Some(user_id) = user_id else {
        return Err(Redirect::to("/login"));
    };
    user_id.parse().map_err(|_| Redirect::to("/login"))
}

#[derive(sqlx::FromRow)]
struct UserRow {
    #[allow(dead_code)]
    id: uuid::Uuid,
    email: String,
    stripe_customer_id: Option<String>,
    is_admin: bool,
    has_password: bool,
}

#[derive(sqlx::FromRow)]
struct SubscriptionRow {
    #[allow(dead_code)]
    id: uuid::Uuid,
    #[allow(dead_code)]
    stripe_subscription_id: String,
    status: String,
    updated_at: chrono::DateTime<chrono::Utc>,
}

#[derive(sqlx::FromRow)]
struct ApiKeyRow {
    id: uuid::Uuid,
    key_id: String,
    raw_key: String,
    name: String,
    created_at: chrono::DateTime<chrono::Utc>,
}

// ─── GET /dashboard ─────────────────────────────────────────────────────────

/// GET /dashboard — the signed-in account's relay: its machines, API keys,
/// routing, virtual models and quick connect. Every account gets the same
/// page. An administrator's also lists the accounts.
#[allow(clippy::too_many_lines)]
pub async fn page(session: Session, State(state): State<Arc<CloudState>>) -> Response {
    let Some(ref pool) = state.db else {
        return Html(modelrelay_web::templates::page_shell(
            "Dashboard",
            "/dashboard",
            &no_db_html(),
            true,
        ))
        .into_response();
    };

    let user_id = match require_user(&session).await {
        Ok(id) => id,
        Err(r) => return r.into_response(),
    };

    let csrf_token = csrf::get_or_create_token(&session).await;
    let csrf_field = format!(r#"<input type="hidden" name="_csrf" value="{csrf_token}">"#);

    let user = sqlx::query_as::<_, UserRow>(
        "SELECT id, email, stripe_customer_id, is_admin, \
                password_hash IS NOT NULL AS has_password \
         FROM users WHERE id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await;

    let user = match user {
        Ok(Some(u)) => u,
        Ok(None) => return Redirect::to("/login").into_response(),
        Err(e) => {
            tracing::error!("dashboard user query error: {e}");
            return Html(modelrelay_web::templates::page_shell(
                "Dashboard",
                "/dashboard",
                "<div class=\"card\"><h2>Error</h2><p>Could not load your account. Please try again later.</p></div>",
                true,
            ))
            .into_response();
        }
    };

    let entitled = accounts::may_use_relay(&state, pool, user_id).await;

    let keys = sqlx::query_as::<_, ApiKeyRow>(
        "SELECT id, key_id, raw_key, name, created_at FROM api_keys \
         WHERE user_id = $1 AND revoked_at IS NULL ORDER BY created_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    // Keys the relay has for the account that were not made here, such as
    // the ones a relay had before it had accounts. They work, so they are
    // shown, and can be revoked.
    let other_keys: Vec<ApiKeyMetadata> = match accounts::relay_keys(&state, user_id).await {
        Ok(listed) => listed
            .into_iter()
            .filter(|key| !keys.iter().any(|mine| mine.key_id == key.id))
            .collect(),
        Err(error) => {
            tracing::debug!(
                error,
                "could not ask the relay which keys it has for the account"
            );
            Vec::new()
        }
    };

    let subscription = if state.billing() {
        sqlx::query_as::<_, SubscriptionRow>(
            "SELECT id, stripe_subscription_id, status, updated_at \
             FROM subscriptions WHERE user_id = $1 ORDER BY updated_at DESC LIMIT 1",
        )
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .inspect_err(|e| tracing::error!("dashboard subscription query error: {e}"))
        .ok()
        .flatten()
    } else {
        None
    };
    let billing = state.billing().then(|| BillingView {
        sub: subscription.as_ref(),
        has_stripe_customer: user.stripe_customer_id.is_some(),
    });

    // What an account does with the relay, for an account that may use it.
    let panels = entitled.then(|| {
        let fleet = render_fleet_panel(&FleetPanelConfig {
            api_base: FLEET_PROXY_BASE.to_string(),
            csrf_token: Some(csrf_token.clone()),
        });
        let routing = render_routing_panel(&RoutingPanelConfig {
            get_url: "/dashboard/routing".to_string(),
            save_url: "/dashboard/routing".to_string(),
            save_method: "POST".to_string(),
            csrf_token: Some(csrf_token.clone()),
            show_workers_table: false,
            sync_worker_kpi_id: None,
        });
        (fleet, routing)
    });
    let (fleet_panel, routing_panel) = match &panels {
        Some((fleet, routing)) => (Some(fleet), Some(routing)),
        None => (None, None),
    };

    let accounts_panel = if user.is_admin {
        Some(accounts::accounts_panel_html(pool, user_id, state.billing(), &csrf_field).await)
    } else {
        None
    };
    let password_card = accounts::password_card_html(user.has_password, &csrf_field);

    let html = dashboard_html(&DashboardView {
        email: &user.email,
        is_admin: user.is_admin,
        relay_url: &state.public_relay_url,
        entitled,
        keys: &keys,
        other_keys: &other_keys,
        billing,
        csrf_field: &csrf_field,
        routing_panel_html: routing_panel.map_or("", |p| p.html.as_str()),
        fleet_panel_html: fleet_panel.map_or("", |p| p.html.as_str()),
        password_card_html: &password_card,
        accounts_panel_html: accounts_panel.as_deref(),
    });
    let extra_css = format!(
        "{}\n{}\n{}\n{}",
        dashboard_css(),
        accounts::accounts_css(),
        routing_panel.map_or("", |p| p.css.as_str()),
        fleet_panel.map_or("", |p| p.css.as_str()),
    );
    let extra_js = format!(
        "{}\n{}\n{}",
        routing_panel.map_or("", |p| p.js.as_str()),
        fleet_panel.map_or("", |p| p.js.as_str()),
        dashboard_shared_js()
    );
    Html(wrap_dashboard_shell(&html, &extra_css, &extra_js)).into_response()
}

// ─── POST /dashboard/billing-portal ─────────────────────────────────────────

pub async fn billing_portal(session: Session, State(state): State<Arc<CloudState>>) -> Response {
    let Some(ref key) = state.stripe_key else {
        return error_page("/dashboard/billing-portal", "Billing not configured").into_response();
    };

    let Some(ref pool) = state.db else {
        return error_page("/dashboard/billing-portal", "Database not available").into_response();
    };

    let user_id = match require_user(&session).await {
        Ok(id) => id,
        Err(r) => return r.into_response(),
    };

    let customer_id: Option<String> =
        sqlx::query_scalar("SELECT stripe_customer_id FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();

    let Some(customer_id) = customer_id else {
        return Html(modelrelay_web::templates::page_shell(
            "Error",
            "/dashboard/billing-portal",
            "<div class=\"card\"><h2>No billing account</h2>\
             <p>No Stripe customer found for your account.</p>\
             <p class=\"back-link\"><a href=\"/dashboard\">&larr; Back to dashboard</a></p></div>",
            true,
        ))
        .into_response();
    };

    let return_url = format!("{}/dashboard", state.public_site_url.trim_end_matches('/'));
    let params = [
        ("customer", customer_id.as_str()),
        ("return_url", return_url.as_str()),
    ];

    let resp = state
        .http_client
        .post("https://api.stripe.com/v1/billing_portal/sessions")
        .bearer_auth(key)
        .form(&params)
        .send()
        .await;

    match resp {
        Ok(r) if r.status().is_success() => match r.json::<serde_json::Value>().await {
            Ok(body) => {
                if let Some(url) = body["url"].as_str() {
                    Redirect::to(url).into_response()
                } else {
                    error_page(
                        "/dashboard/billing-portal",
                        "Stripe did not return a portal URL.",
                    )
                    .into_response()
                }
            }
            Err(e) => {
                tracing::error!("stripe portal response parse error: {e}");
                error_page(
                    "/dashboard/billing-portal",
                    "Could not process billing portal response.",
                )
                .into_response()
            }
        },
        Ok(r) => {
            let status = r.status();
            let body = r.text().await.unwrap_or_default();
            tracing::error!("stripe billing portal API error: {status} — {body}");
            error_page(
                "/dashboard/billing-portal",
                "Could not open billing portal. Please try again later.",
            )
            .into_response()
        }
        Err(e) => {
            tracing::error!("stripe billing portal request error: {e}");
            error_page(
                "/dashboard/billing-portal",
                "Could not reach payment provider. Please try again later.",
            )
            .into_response()
        }
    }
}

// ─── POST /dashboard/keys/generate ──────────────────────────────────────────

#[derive(serde::Deserialize)]
pub struct KeyForm {
    #[serde(default)]
    name: Option<String>,
    #[allow(dead_code)]
    _csrf: Option<String>,
}

/// POST /dashboard/keys/generate — make another API key in the signed-in
/// account.
pub async fn keys_generate(
    session: Session,
    State(state): State<Arc<CloudState>>,
    Form(form): Form<KeyForm>,
) -> Response {
    const PATH: &str = "/dashboard/keys/generate";
    let Some(ref pool) = state.db else {
        return error_page(PATH, "Database not available").into_response();
    };

    let user_id = match require_user(&session).await {
        Ok(id) => id,
        Err(r) => return r.into_response(),
    };

    if !accounts::may_use_relay(&state, pool, user_id).await {
        return (
            StatusCode::FORBIDDEN,
            error_page(
                PATH,
                if state.billing() {
                    "An active subscription is needed to make API keys."
                } else {
                    "This account can no longer make API keys."
                },
            ),
        )
            .into_response();
    }

    let name = accounts::key_name(form.name.as_deref());
    match accounts::make_key(&state, pool, user_id, &name).await {
        Ok(key_id) => {
            tracing::info!(key_id = %key_id, account = %user_id, "API key made");
            Redirect::to("/dashboard").into_response()
        }
        Err(e) => {
            tracing::error!("keys_generate error: {e}");
            error_page(
                PATH,
                "Could not generate an API key. The relay may be unreachable. Please try again later.",
            )
            .into_response()
        }
    }
}

// ─── POST /dashboard/keys/:id/revoke ────────────────────────────────────────

/// POST /dashboard/keys/{id}/revoke — revoke one of the signed-in account's
/// API keys.
pub async fn keys_revoke(
    session: Session,
    State(state): State<Arc<CloudState>>,
    Path(key_uuid): Path<uuid::Uuid>,
) -> Response {
    let path = format!("/dashboard/keys/{key_uuid}/revoke");
    let Some(ref pool) = state.db else {
        return error_page(&path, "Database not available").into_response();
    };

    let user_id = match require_user(&session).await {
        Ok(id) => id,
        Err(r) => return r.into_response(),
    };

    let key_row: Option<(String,)> = sqlx::query_as(
        "SELECT key_id FROM api_keys WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
    )
    .bind(key_uuid)
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    let Some((key_id,)) = key_row else {
        return error_page(&path, "API key not found or already revoked.").into_response();
    };

    if let (Some(internal_url), Some(internal_secret)) =
        (&state.internal_url, &state.internal_secret)
    {
        if let Err(e) = super::webhook::revoke_api_key(
            &state.http_client,
            internal_url,
            internal_secret,
            &key_id,
        )
        .await
        {
            tracing::error!(key_id = %key_id, error = %e, "keys_revoke server call failed");
            return error_page(
                &path,
                "Could not revoke the API key on the relay server. The key is still active — please retry.",
            )
            .into_response();
        }
    } else {
        tracing::warn!("relay connection not configured — revoking key locally only");
    }

    if let Err(e) = sqlx::query("UPDATE api_keys SET revoked_at = now() WHERE id = $1")
        .bind(key_uuid)
        .execute(pool)
        .await
    {
        tracing::error!("keys_revoke db update error: {e}");
        return error_page(&path, "Could not revoke key. Please try again.").into_response();
    }

    tracing::info!(key_id = %key_id, account = %user_id, "API key revoked");
    Redirect::to("/dashboard").into_response()
}

/// `POST /dashboard/keys/relay/{key_id}/revoke` — revoke a key the relay has
/// for the signed-in account that was not made on this dashboard, such as
/// one from before the relay had accounts.
pub async fn relay_key_revoke(
    session: Session,
    State(state): State<Arc<CloudState>>,
    Path(key_id): Path<String>,
) -> Response {
    const PATH: &str = "/dashboard/keys/relay/revoke";
    let user_id = match require_user(&session).await {
        Ok(id) => id,
        Err(r) => return r.into_response(),
    };
    let (Some(internal_url), Some(internal_secret)) = (&state.internal_url, &state.internal_secret)
    else {
        return error_page(PATH, "This dashboard is not connected to the relay.").into_response();
    };

    // Only a key the relay says is in this account.
    let listed = match accounts::relay_keys(&state, user_id).await {
        Ok(listed) => listed,
        Err(e) => {
            tracing::error!("relay_key_revoke list error: {e}");
            return error_page(PATH, "Could not reach the relay server. Please retry.")
                .into_response();
        }
    };
    if !listed.iter().any(|key| key.id == key_id) {
        return error_page(PATH, "API key not found or already revoked.").into_response();
    }

    if let Err(e) =
        super::webhook::revoke_api_key(&state.http_client, internal_url, internal_secret, &key_id)
            .await
    {
        tracing::error!(key_id = %key_id, error = %e, "relay_key_revoke server call failed");
        return error_page(
            PATH,
            "Could not revoke the API key on the relay server. The key is still active — please retry.",
        )
        .into_response();
    }
    if let Some(ref pool) = state.db
        && let Err(e) = sqlx::query(
            "UPDATE api_keys SET revoked_at = now() \
             WHERE key_id = $1 AND user_id = $2 AND revoked_at IS NULL",
        )
        .bind(&key_id)
        .bind(user_id)
        .execute(pool)
        .await
    {
        tracing::error!("relay_key_revoke db update error: {e}");
    }

    tracing::info!(key_id = %key_id, account = %user_id, "API key revoked");
    Redirect::to("/dashboard").into_response()
}

/// Whether the signed-in account may use the relay. See
/// [`accounts::may_use_relay`].
async fn may_use_relay(state: &CloudState, user_id: uuid::Uuid) -> bool {
    match &state.db {
        Some(pool) => accounts::may_use_relay(state, pool, user_id).await,
        None => false,
    }
}

// ─── GET /dashboard/workers ─────────────────────────────────────────────────

pub async fn workers(session: Session, State(state): State<Arc<CloudState>>) -> Response {
    let user_id = match require_user(&session).await {
        Ok(id) => id,
        Err(r) => return r.into_response(),
    };

    let Some(ref internal_url) = state.internal_url else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(
                serde_json::json!({"error": "relay connection not configured", "workers": []}),
            ),
        )
            .into_response();
    };
    let Some(ref internal_secret) = state.internal_secret else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(
                serde_json::json!({"error": "relay connection not configured", "workers": []}),
            ),
        )
            .into_response();
    };

    // The signed-in account's own machines, like everything else here.
    let url = format!(
        "{}/admin/workers?account_id={}",
        internal_url.trim_end_matches('/'),
        percent_encode_query_value(&super::webhook::account_id(user_id))
    );
    match state
        .http_client
        .get(&url)
        .bearer_auth(internal_secret)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
            Ok(body) => axum::Json(body).into_response(),
            Err(e) => {
                tracing::error!("workers proxy parse error: {e}");
                axum::Json(serde_json::json!({"workers": []})).into_response()
            }
        },
        Ok(resp) => {
            let status = resp.status();
            tracing::warn!("workers proxy upstream error: {status}");
            axum::Json(serde_json::json!({"workers": []})).into_response()
        }
        Err(e) => {
            tracing::error!("workers proxy request error: {e}");
            axum::Json(serde_json::json!({"workers": []})).into_response()
        }
    }
}

// ─── GET /dashboard/stats ───────────────────────────────────────────────────

pub async fn stats(session: Session, State(state): State<Arc<CloudState>>) -> Response {
    let user_id = match require_user(&session).await {
        Ok(id) => id,
        Err(r) => return r.into_response(),
    };

    let empty_stats = || serde_json::json!({"queue_depth": {}, "active_workers": 0});

    let Some(ref internal_url) = state.internal_url else {
        return (StatusCode::SERVICE_UNAVAILABLE, axum::Json(empty_stats())).into_response();
    };
    let Some(ref internal_secret) = state.internal_secret else {
        return (StatusCode::SERVICE_UNAVAILABLE, axum::Json(empty_stats())).into_response();
    };

    // Counts for the signed-in account: nobody is shown how busy anyone
    // else's machines are.
    let url = format!(
        "{}/admin/stats?account_id={}",
        internal_url.trim_end_matches('/'),
        percent_encode_query_value(&super::webhook::account_id(user_id))
    );
    match state
        .http_client
        .get(&url)
        .bearer_auth(internal_secret)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
            Ok(body) => axum::Json(body).into_response(),
            Err(e) => {
                tracing::error!("stats proxy parse error: {e}");
                axum::Json(empty_stats()).into_response()
            }
        },
        Ok(resp) => {
            let status = resp.status();
            tracing::warn!("stats proxy upstream error: {status}");
            axum::Json(empty_stats()).into_response()
        }
        Err(e) => {
            tracing::error!("stats proxy request error: {e}");
            axum::Json(empty_stats()).into_response()
        }
    }
}

// ─── GET / POST /dashboard/routing ──────────────────────────────────────────

#[derive(serde::Serialize)]
struct RoutingErrorPayload {
    error: String,
}

#[derive(serde::Deserialize)]
struct UpstreamErrorDetail {
    message: String,
}

#[derive(serde::Deserialize)]
struct UpstreamErrorEnvelope {
    error: UpstreamErrorDetail,
}

fn percent_encode_query_value(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// The account whose routing settings the dashboard reads and saves: the
/// signed-in one, when it may use the relay.
async fn resolve_dashboard_routing_scope(
    state: &CloudState,
    user_id: uuid::Uuid,
) -> Result<String, (StatusCode, Json<RoutingErrorPayload>)> {
    if state.db.is_none() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(RoutingErrorPayload {
                error: "database unavailable".to_string(),
            }),
        ));
    }
    if !may_use_relay(state, user_id).await {
        return Err((
            StatusCode::FORBIDDEN,
            Json(RoutingErrorPayload {
                error: "an active subscription is required to manage smart routing".to_string(),
            }),
        ));
    }
    Ok(super::webhook::account_id(user_id))
}

fn build_server_routing_url(internal_url: &str, account_id: &str) -> String {
    format!(
        "{}/admin/routing?account_id={}",
        internal_url.trim_end_matches('/'),
        percent_encode_query_value(account_id)
    )
}

/// `GET /dashboard/routing` — typed proxy to the relay server's unified
/// routing state endpoint, for the signed-in user's own account.
pub async fn routing_get(session: Session, State(state): State<Arc<CloudState>>) -> Response {
    let user_id = match require_user(&session).await {
        Ok(id) => id,
        Err(r) => return r.into_response(),
    };

    let account_id = match resolve_dashboard_routing_scope(&state, user_id).await {
        Ok(scope) => scope,
        Err(resp) => return resp.into_response(),
    };

    let (Some(internal_url), Some(internal_secret)) = (&state.internal_url, &state.internal_secret)
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(RoutingErrorPayload {
                error: "relay routing API not configured".to_string(),
            }),
        )
            .into_response();
    };

    let url = build_server_routing_url(internal_url, &account_id);
    match state
        .http_client
        .get(&url)
        .bearer_auth(internal_secret)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => match resp.json::<RoutingStateResponse>().await {
            Ok(snapshot) => Json(snapshot).into_response(),
            Err(e) => {
                tracing::error!("routing_get proxy parse error: {e}");
                (
                    StatusCode::BAD_GATEWAY,
                    Json(RoutingErrorPayload {
                        error: "invalid routing state from relay server".to_string(),
                    }),
                )
                    .into_response()
            }
        },
        Ok(resp) => {
            let status = resp.status();
            tracing::warn!("routing_get proxy upstream error: {status}");
            (
                StatusCode::BAD_GATEWAY,
                Json(RoutingErrorPayload {
                    error: format!("relay server returned HTTP {}", status.as_u16()),
                }),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!("routing_get proxy request error: {e}");
            (
                StatusCode::BAD_GATEWAY,
                Json(RoutingErrorPayload {
                    error: "could not reach relay server".to_string(),
                }),
            )
                .into_response()
        }
    }
}

/// `POST /dashboard/routing` — CSRF-protected typed proxy to update the signed-in
/// user's persisted routing configuration on the relay server.
pub async fn routing_save(
    session: Session,
    State(state): State<Arc<CloudState>>,
    Json(payload): Json<UpdateRoutingConfigRequest>,
) -> Response {
    let user_id = match require_user(&session).await {
        Ok(id) => id,
        Err(r) => return r.into_response(),
    };

    let account_id = match resolve_dashboard_routing_scope(&state, user_id).await {
        Ok(scope) => scope,
        Err(resp) => return resp.into_response(),
    };

    let (Some(internal_url), Some(internal_secret)) = (&state.internal_url, &state.internal_secret)
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(RoutingErrorPayload {
                error: "relay routing API not configured".to_string(),
            }),
        )
            .into_response();
    };

    let url = build_server_routing_url(internal_url, &account_id);
    match state
        .http_client
        .put(&url)
        .bearer_auth(internal_secret)
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => match resp.json::<RoutingStateResponse>().await {
            Ok(snapshot) => Json(snapshot).into_response(),
            Err(e) => {
                tracing::error!("routing_save proxy parse error: {e}");
                (
                    StatusCode::BAD_GATEWAY,
                    Json(RoutingErrorPayload {
                        error: "invalid routing response from relay server".to_string(),
                    }),
                )
                    .into_response()
            }
        },
        Ok(resp) if resp.status() == StatusCode::BAD_REQUEST => {
            let msg = resp.json::<UpstreamErrorEnvelope>().await.map_or_else(
                |_| "invalid routing configuration".to_string(),
                |e| e.error.message,
            );
            (
                StatusCode::BAD_REQUEST,
                Json(RoutingErrorPayload { error: msg }),
            )
                .into_response()
        }
        Ok(resp) => {
            let status = resp.status();
            tracing::warn!("routing_save proxy upstream error: {status}");
            (
                StatusCode::BAD_GATEWAY,
                Json(RoutingErrorPayload {
                    error: format!("relay server rejected update (HTTP {})", status.as_u16()),
                }),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!("routing_save proxy request error: {e}");
            (
                StatusCode::BAD_GATEWAY,
                Json(RoutingErrorPayload {
                    error: "could not reach relay server".to_string(),
                }),
            )
                .into_response()
        }
    }
}

async fn load_cloud_config(
    session: Option<Session>,
    state: &CloudState,
) -> Option<modelrelay_web::templates::CloudWizardConfig> {
    let session = session?;
    let user_id = require_user(&session).await.ok()?;
    let api_key: Option<String> = if let Some(ref pool) = state.db {
        sqlx::query_scalar(
            "SELECT raw_key FROM api_keys WHERE user_id = $1 AND revoked_at IS NULL \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    } else {
        None
    };

    Some(modelrelay_web::templates::CloudWizardConfig {
        server_url: state.public_relay_url.clone(),
        api_key,
        workers_poll_url: "/dashboard/workers".to_string(),
    })
}

// ─── /dashboard/fleet/* ─────────────────────────────────────────────────────

/// Where the Virtual Models panel sends its requests.
const FLEET_PROXY_BASE: &str = "/dashboard/fleet";

/// Query parameters of the relay's fleet API that the dashboard may pass on.
/// Which account a call acts on is never one of them: the proxy names the
/// signed-in user's own.
const FLEET_QUERY_KEYS: [&str; 2] = ["include_ended", "limit"];

/// The parts of the relay's fleet API an account reaches through the
/// dashboard, by the path's first segments. What moves things between
/// accounts (`fleet/transfer`) is the relay operator's alone.
const FLEET_PATHS: [&str; 7] = [
    "virtual-models",
    "fleet/credentials",
    "fleet/settings",
    "fleet/instances",
    "fleet/events",
    "fleet/spend",
    "fleet/offers",
];

/// How long the relay may take. Checking a key or listing offers asks the
/// GPU clouds, which answer slowly.
const FLEET_PROXY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

fn fleet_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": { "message": message } })),
    )
        .into_response()
}

/// The relay URL for one fleet API call made for `account_id`, or `None`
/// when the path is not part of the fleet API an account may use. The proxy
/// cannot be pointed at the rest of what the relay keeps for the dashboard, and the account
/// is the one given here whatever the caller's query says.
fn build_server_fleet_url(
    internal_url: &str,
    path: &str,
    query: Option<&str>,
    account_id: &str,
) -> Option<String> {
    let allowed = FLEET_PATHS.iter().any(|allowed| {
        path.strip_prefix(allowed)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    });
    if !allowed {
        return None;
    }
    let mut url = format!("{}/admin", internal_url.trim_end_matches('/'));
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        url.push('/');
        url.push_str(&percent_encode_query_value(segment));
    }
    let mut kept: Vec<String> = query
        .unwrap_or("")
        .split('&')
        .filter(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            FLEET_QUERY_KEYS.contains(&key)
                && value.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'%')
                })
        })
        .map(ToOwned::to_owned)
        .collect();
    kept.push(format!(
        "account_id={}",
        percent_encode_query_value(account_id)
    ));
    url.push('?');
    url.push_str(&kept.join("&"));
    Some(url)
}

/// `GET|POST|PUT|DELETE /dashboard/fleet/{*path}` — proxy to the relay's
/// virtual model and fleet API, for the signed-in user's own account.
///
/// Virtual models rent machines with the GPU cloud keys an account stored on
/// the relay, so every call acts on the account of whoever is signed in and
/// on no other, and every write needs the session's CSRF token (the CSRF
/// middleware covers `POST` only).
pub async fn fleet_proxy(
    session: Session,
    State(state): State<Arc<CloudState>>,
    method: Method,
    Path(path): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let user_id: Option<uuid::Uuid> = session
        .get::<String>("user_id")
        .await
        .unwrap_or(None)
        .and_then(|id| id.parse().ok());
    let Some(user_id) = user_id else {
        return fleet_error(StatusCode::UNAUTHORIZED, "Sign in again to continue.");
    };
    if !may_use_relay(&state, user_id).await {
        return fleet_error(
            StatusCode::FORBIDDEN,
            "An active subscription is needed to manage virtual models.",
        );
    }
    if method != Method::GET {
        let token = headers
            .get("x-csrf-token")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if !csrf::validate(&session, token.trim()).await {
            return fleet_error(
                StatusCode::FORBIDDEN,
                "This page is out of date. Reload it and try again.",
            );
        }
    }
    let (Some(internal_url), Some(internal_secret)) = (&state.internal_url, &state.internal_secret)
    else {
        return fleet_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "This dashboard is not connected to the relay.",
        );
    };
    let account_id = super::webhook::account_id(user_id);
    let Some(url) = build_server_fleet_url(internal_url, &path, query.as_deref(), &account_id)
    else {
        return fleet_error(StatusCode::NOT_FOUND, "No such fleet endpoint.");
    };

    let mut request = state
        .http_client
        .request(method, &url)
        .bearer_auth(internal_secret)
        .timeout(FLEET_PROXY_TIMEOUT);
    if !body.is_empty() {
        request = request
            .header(header::CONTENT_TYPE, "application/json")
            .body(body);
    }
    let upstream = match request.send().await {
        Ok(upstream) => upstream,
        Err(error) => {
            tracing::error!("fleet proxy request error: {error}");
            return fleet_error(StatusCode::BAD_GATEWAY, "Could not reach the relay server.");
        }
    };
    let status = upstream.status();
    match upstream.bytes().await {
        Ok(bytes) => (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Err(error) => {
            tracing::error!("fleet proxy read error: {error}");
            fleet_error(
                StatusCode::BAD_GATEWAY,
                "The relay server's answer was cut short.",
            )
        }
    }
}

// ─── GET /setup ─────────────────────────────────────────────────────────────

pub async fn setup(
    OptionalSession(session): OptionalSession,
    State(state): State<Arc<CloudState>>,
) -> Response {
    let cloud_config = load_cloud_config(session, &state).await;
    Html(modelrelay_web::templates::setup_wizard_page_with_urls(
        cloud_config.as_ref(),
        &state.public_relay_url,
        &state.public_site_url,
    ))
    .into_response()
}

// ─── GET /integrate ──────────────────────────────────────────────────────────

pub async fn integrate(
    OptionalSession(session): OptionalSession,
    State(state): State<Arc<CloudState>>,
) -> Response {
    let cloud_config = load_cloud_config(session, &state).await;
    Html(modelrelay_web::templates::integrate_page_with_config(
        cloud_config.as_ref(),
    ))
    .into_response()
}

// ─── HTML rendering ─────────────────────────────────────────────────────────

fn error_page(path: &str, message: &str) -> Html<String> {
    Html(modelrelay_web::templates::page_shell(
        "Error",
        path,
        &format!(
            "<div class=\"card\" style=\"border-left: 3px solid var(--danger);\">\
             <h2>Something went wrong</h2>\
             <p>{}</p>\
             <p class=\"back-link\"><a href=\"/dashboard\">&larr; Back to dashboard</a></p></div>",
            html_escape(message)
        ),
        true,
    ))
}

fn no_db_html() -> String {
    "<div class=\"card\" style=\"border-left: 3px solid var(--warning);\">\
     <h2>Dashboard Unavailable</h2>\
     <p>The database connection is temporarily unavailable. Please check back shortly.</p></div>"
        .to_string()
}

fn status_badge(status: &str) -> &'static str {
    match status {
        "active" => "<span class=\"badge badge-active\">Active</span>",
        "past_due" => "<span class=\"badge badge-warn\">Past Due</span>",
        "canceled" => "<span class=\"badge badge-cancel\">Canceled</span>",
        "incomplete" => "<span class=\"badge\">Incomplete</span>",
        _ => "<span class=\"badge\">Unknown</span>",
    }
}

fn mask_key(raw: &str) -> String {
    if raw.len() <= 14 {
        return "••••••••••••".to_string();
    }
    let prefix = &raw[..10];
    let suffix = &raw[raw.len() - 4..];
    format!("{prefix}••••••••{suffix}")
}

fn mask_key_short(raw: &str) -> String {
    if raw.len() <= 14 {
        return "••••••".to_string();
    }
    let prefix = &raw[..10];
    let suffix = &raw[raw.len() - 4..];
    format!("{prefix}••{suffix}")
}

fn wrap_dashboard_shell(body_html: &str, extra_css: &str, extra_js: &str) -> String {
    let wrapped = format!(r#"<div class="dash-page">{body_html}</div>"#);
    modelrelay_web::templates::page_shell_full(
        "Dashboard",
        "/dashboard",
        &wrapped,
        true,
        extra_css,
        extra_js,
    )
}

#[allow(clippy::too_many_lines)]
fn dashboard_css() -> &'static str {
    r#"<style>
    .dash-page {
      --dash-chrome-bg: linear-gradient(180deg, rgba(16, 20, 32, 0.78) 0%, rgba(11, 14, 22, 0.45) 100%);
      --dash-dot-color: rgba(148, 163, 184, 0.14);
      --dash-surface: #0d1018;
      --dash-surface-border: rgba(255, 255, 255, 0.08);
      --dash-surface-sheen: inset 0 1px 0 rgba(255, 255, 255, 0.045);
      --dash-well: rgba(255, 255, 255, 0.024);
      --dash-well-hover: rgba(255, 255, 255, 0.048);
      --dash-hairline: rgba(148, 163, 184, 0.12);
      --dash-shadow: 0 1px 2px rgba(0, 0, 0, 0.35), 0 12px 30px rgba(0, 0, 0, 0.22);
      position: relative;
      padding-bottom: 64px;
      overflow-x: clip;
    }
    @media (prefers-color-scheme: light) {
      :root:not([data-theme="dark"]) .dash-page {
        --dash-chrome-bg: linear-gradient(180deg, #ffffff 0%, #faf8f4 100%);
        --dash-dot-color: rgba(15, 23, 42, 0.08);
        --dash-surface: #ffffff;
        --dash-surface-border: rgba(15, 23, 42, 0.09);
        --dash-surface-sheen: inset 0 1px 0 rgba(255, 255, 255, 0.92);
        --dash-well: #f7f5f0;
        --dash-well-hover: #efece4;
        --dash-hairline: rgba(15, 23, 42, 0.085);
        --dash-shadow: 0 1px 2px rgba(15, 23, 42, 0.04), 0 8px 22px rgba(15, 23, 42, 0.045);
      }
      :root:not([data-theme="dark"]) .dash-chrome::before {
        background: radial-gradient(ellipse at 50% 0%, rgba(67, 56, 202, 0.075) 0%, rgba(2, 132, 199, 0.03) 48%, transparent 74%);
      }
    }
    :root[data-theme="light"] .dash-page {
      --dash-chrome-bg: linear-gradient(180deg, #ffffff 0%, #faf8f4 100%);
      --dash-dot-color: rgba(15, 23, 42, 0.08);
      --dash-surface: #ffffff;
      --dash-surface-border: rgba(15, 23, 42, 0.09);
      --dash-surface-sheen: inset 0 1px 0 rgba(255, 255, 255, 0.92);
      --dash-well: #f7f5f0;
      --dash-well-hover: #efece4;
      --dash-hairline: rgba(15, 23, 42, 0.085);
      --dash-shadow: 0 1px 2px rgba(15, 23, 42, 0.04), 0 8px 22px rgba(15, 23, 42, 0.045);
    }
    :root[data-theme="light"] .dash-chrome::before {
      background: radial-gradient(ellipse at 50% 0%, rgba(67, 56, 202, 0.075) 0%, rgba(2, 132, 199, 0.03) 48%, transparent 74%);
    }

    /* ── Full-Bleed App Workspace Chrome ── */
    .dash-chrome {
      position: relative;
      background: var(--dash-chrome-bg);
      border-bottom: 1px solid var(--dash-hairline);
      overflow: hidden;
    }
    .dash-chrome::before {
      content: ''; position: absolute; inset: 0; pointer-events: none;
      background: radial-gradient(ellipse at 50% -20%, rgba(99, 102, 241, 0.14) 0%, rgba(56, 189, 248, 0.045) 48%, transparent 75%);
    }
    .dash-chrome::after {
      content: ''; position: absolute; inset: 0; pointer-events: none;
      background-image: radial-gradient(var(--dash-dot-color) 1px, transparent 1px);
      background-size: 22px 22px;
      mask-image: linear-gradient(180deg, rgba(0, 0, 0, 0.65) 0%, transparent 100%);
      -webkit-mask-image: linear-gradient(180deg, rgba(0, 0, 0, 0.65) 0%, transparent 100%);
    }
    .dash-chrome > .container { position: relative; z-index: 1; }

    .dash-chrome-top {
      display: flex; justify-content: space-between; align-items: center;
      gap: 16px; flex-wrap: wrap;
      padding: 20px 0 14px;
    }
    .dash-identity { min-width: 0; }
    .dash-title-lockup {
      display: flex; align-items: center; gap: 10px; flex-wrap: wrap; margin-bottom: 4px;
    }
    .dash-chrome h1 {
      font-size: 1.52rem; font-weight: 800; letter-spacing: -0.035em; line-height: 1.12;
      color: var(--text-strong); margin: 0;
    }
    .dash-status-pill {
      display: inline-flex; align-items: center; gap: 7px;
      padding: 3px 10px; border-radius: 999px;
      background: var(--dash-surface); border: 1px solid var(--dash-surface-border);
      font-size: 0.73rem; font-weight: 600; color: var(--text-secondary);
      box-shadow: var(--dash-surface-sheen); white-space: nowrap;
    }
    .dash-status-dot {
      width: 7px; height: 7px; border-radius: 50%; background: var(--text-muted); flex-shrink: 0;
    }
    .dash-status-pill.ok { color: var(--success-fg); border-color: rgba(5, 150, 105, 0.32); background: var(--success-soft); }
    .dash-status-pill.ok .dash-status-dot { background: var(--success); box-shadow: 0 0 8px rgba(52, 211, 153, 0.7); }
    .dash-status-pill.warn { color: var(--warning-fg); border-color: rgba(217, 119, 6, 0.32); background: var(--warning-soft); }
    .dash-status-pill.warn .dash-status-dot { background: var(--warning); }

    .dash-user {
      color: var(--text-secondary); font-size: 0.82rem;
      display: flex; align-items: center; gap: 7px; flex-wrap: wrap;
    }
    .dash-user strong { color: var(--text-primary); font-weight: 600; }
    .dash-user-sep { color: var(--text-muted); opacity: 0.6; }

    .dash-chrome-actions {
      display: flex; align-items: center; gap: 9px; flex-wrap: wrap;
    }
    .dash-endpoint-pill {
      display: inline-flex; align-items: center; gap: 10px; max-width: 100%;
      padding: 4px 5px 4px 11px; border-radius: 9px;
      background: var(--dash-surface); border: 1px solid var(--dash-surface-border);
      box-shadow: var(--dash-surface-sheen);
    }
    .dash-ep-left {
      display: inline-flex; align-items: center; gap: 8px; min-width: 0;
    }
    .dash-ep-dot { width: 7px; height: 7px; border-radius: 50%; background: var(--cyan); flex-shrink: 0; }
    .dash-ep-url {
      font-family: var(--font-mono); font-size: 0.78rem; font-weight: 600;
      color: var(--text-strong); white-space: nowrap; overflow: hidden; text-overflow: ellipsis;
    }

    /* ── Flush Workspace Tab Bar ── */
    .dash-tabs-bar {
      display: flex; align-items: center; justify-content: space-between; gap: 16px;
      margin-top: 2px;
    }
    .dash-tabs {
      display: flex; align-items: center; gap: 4px;
      overflow-x: auto; scrollbar-width: none; -ms-overflow-style: none;
    }
    .dash-tabs::-webkit-scrollbar { display: none; }
    .dash-tab {
      position: relative;
      display: inline-flex; align-items: center; gap: 7px;
      padding: 10px 13px 11px;
      background: transparent; border: none; border-radius: 8px 8px 0 0;
      color: var(--text-secondary); font-family: inherit;
      font-size: 0.85rem; font-weight: 600; cursor: pointer;
      white-space: nowrap; transition: color 0.14s ease, background 0.14s ease;
    }
    .dash-tab:hover { color: var(--text-strong); background: var(--dash-well); }
    .dash-tab svg { width: 15px; height: 15px; opacity: 0.72; flex-shrink: 0; transition: opacity 0.14s ease; }
    .dash-tab.is-active { color: var(--text-strong); }
    .dash-tab.is-active svg { opacity: 1; color: var(--accent-bright); }
    .dash-tab.is-active::after {
      content: ''; position: absolute; left: 8px; right: 8px; bottom: 0; height: 2px;
      border-radius: 2px 2px 0 0;
      background: linear-gradient(90deg, var(--accent-bright), var(--cyan));
    }
    .dash-tab-badge {
      display: inline-flex; align-items: center; justify-content: center;
      min-width: 19px; height: 18px; padding: 0 6px; border-radius: 999px;
      background: var(--dash-well-hover); border: 1px solid var(--dash-hairline);
      font-size: 0.69rem; font-weight: 700; color: var(--text-secondary);
      font-variant-numeric: tabular-nums;
    }
    .dash-tab.is-active .dash-tab-badge {
      background: var(--accent-soft); border-color: var(--accent-border); color: var(--accent-fg);
    }
    .dash-tab-links {
      display: flex; align-items: center; gap: 14px; flex-shrink: 0;
      font-size: 0.78rem; padding-bottom: 2px;
    }
    .dash-tab-links a,
    .dash-tab-links .dash-chrome-link-btn {
      color: var(--text-muted); font-weight: 600; text-decoration: none;
      background: none; border: none; padding: 0; font-family: inherit; font-size: inherit;
      cursor: pointer; transition: color 0.14s ease; white-space: nowrap;
    }
    .dash-tab-links a:hover,
    .dash-tab-links .dash-chrome-link-btn:hover { color: var(--text-strong); text-decoration: none; }

    /* ── Main Workspace Canvas ── */
    .dash-main { padding-top: 18px; }
    .dash-panel[hidden] { display: none !important; }
    .dash-panel { display: flex; flex-direction: column; gap: 16px; }

    /* ── Compact Single-Row Fleet Status Strip ── */
    .fleet-strip {
      display: grid; grid-template-columns: repeat(4, minmax(0, 1fr));
      background: var(--dash-surface); border: 1px solid var(--dash-surface-border);
      border-radius: 13px; overflow: hidden;
      box-shadow: var(--dash-surface-sheen), var(--dash-shadow);
    }
    .fleet-cell {
      padding: 11px 16px; min-width: 0;
      display: flex; align-items: center; justify-content: space-between; gap: 10px;
    }
    .fleet-cell + .fleet-cell { border-left: 1px solid var(--dash-hairline); }
    .fleet-cell-left { display: flex; flex-direction: column; gap: 2px; min-width: 0; }
    .fleet-label {
      font-size: 0.65rem; font-weight: 700; text-transform: uppercase;
      letter-spacing: 0.085em; color: var(--text-muted); white-space: nowrap;
    }
    .fleet-val-row {
      display: flex; align-items: baseline; gap: 7px; flex-wrap: nowrap; min-width: 0;
    }
    .fleet-val {
      font-size: 1.12rem; font-weight: 750; letter-spacing: -0.03em; line-height: 1.15;
      color: var(--text-strong); font-variant-numeric: tabular-nums; white-space: nowrap;
    }
    .fleet-meta {
      font-size: 0.74rem; color: var(--text-muted); font-variant-numeric: tabular-nums;
      white-space: nowrap; overflow: hidden; text-overflow: ellipsis;
    }
    .fleet-meter {
      width: 48px; height: 5px; border-radius: 999px;
      background: var(--dash-hairline); overflow: hidden; flex-shrink: 0;
    }
    .fleet-meter-fill {
      display: block; height: 100%; border-radius: 999px; width: 0%;
      background: linear-gradient(90deg, var(--accent-bright), var(--cyan));
      transition: width 0.35s ease;
    }
    .fleet-meter-fill.warn { background: var(--warning); }
    .fleet-pill {
      font-size: 0.68rem; font-weight: 650; padding: 2px 7px; border-radius: 999px;
      background: var(--success-soft); color: var(--success-fg);
      border: 1px solid rgba(5, 150, 105, 0.28); white-space: nowrap; flex-shrink: 0;
    }
    .fleet-pill.warn {
      background: var(--warning-soft); color: var(--warning-fg);
      border-color: rgba(217, 119, 6, 0.28);
    }

    /* ── Architectural Surfaces ── */
    .dash-surface {
      background: var(--dash-surface); border: 1px solid var(--dash-surface-border);
      border-radius: 14px; padding: 20px 22px;
      box-shadow: var(--dash-surface-sheen), var(--dash-shadow);
      min-width: 0; display: flex; flex-direction: column;
    }
    .dash-surface-head {
      display: flex; justify-content: space-between; align-items: flex-start;
      gap: 14px; flex-wrap: wrap; margin-bottom: 14px;
    }
    .dash-surface-head--inline { align-items: center; }
    .dash-surface-head h2 {
      margin: 0 0 2px; font-size: 1.02rem; font-weight: 700; letter-spacing: -0.02em;
      color: var(--text-strong); display: inline-flex; align-items: center; gap: 9px;
    }
    .dash-surface-sub { font-size: 0.82rem; color: var(--text-secondary); margin: 0; }
    .dash-surface-actions { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; flex-shrink: 0; }
    .dash-count-pill {
      display: inline-flex; align-items: center; justify-content: center;
      min-width: 21px; height: 20px; padding: 0 7px; border-radius: 999px;
      background: var(--dash-well-hover); border: 1px solid var(--dash-hairline);
      font-size: 0.72rem; font-weight: 700; color: var(--text-secondary);
      font-variant-numeric: tabular-nums;
    }

    /* ── API Keys Dedicated Workspace ── */
    .dash-keys-grid {
      display: grid; grid-template-columns: 1.45fr 0.85fr; gap: 16px; align-items: start;
    }
    .dash-keys-grid > * { min-width: 0; }
    .key-make-form { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
    .key-make-form input[type=text] {
      width: 180px; padding: 7px 10px; border-radius: 8px; border: 1px solid var(--dash-hairline);
      background: var(--dash-well); color: var(--text); font: inherit; font-size: 0.85rem;
    }
    .key-others-note { margin: 18px 0 10px; }
    .key-list {
      display: flex; flex-direction: column;
      border: 1px solid var(--dash-hairline); border-radius: 12px;
      background: var(--dash-well); overflow: hidden;
    }
    .key-item {
      padding: 15px 17px;
      display: flex; flex-direction: column; gap: 10px;
      transition: background 0.14s ease;
    }
    .key-item + .key-item { border-top: 1px solid var(--dash-hairline); }
    .key-item:hover { background: var(--dash-well-hover); }
    .key-item-top {
      display: flex; justify-content: space-between; align-items: center; gap: 12px; flex-wrap: wrap;
    }
    .key-item-name {
      font-weight: 650; font-size: 0.88rem; color: var(--text-strong);
      font-family: var(--font-mono); overflow-wrap: anywhere;
    }
    .key-item-date { font-size: 0.76rem; color: var(--text-muted); white-space: nowrap; }
    .key-item-bottom {
      display: flex; align-items: center; justify-content: space-between; gap: 10px; flex-wrap: wrap;
    }
    .key-token-well {
      font-family: var(--font-mono); font-size: 0.81rem; color: var(--accent-fg);
      padding: 6px 11px; border-radius: 8px;
      background: var(--bg-input); border: 1px solid var(--dash-hairline);
      word-break: break-all; flex: 1 1 240px; min-width: 0;
    }
    .key-item-btns { display: flex; gap: 6px; align-items: center; flex-wrap: wrap; flex-shrink: 0; }
    .key-item-btns .copy-btn,
    .key-item-btns .btn-danger {
      height: 30px; padding: 0 11px; font-size: 0.75rem; border-radius: 7px;
      line-height: 1; display: inline-flex; align-items: center; justify-content: center;
    }

    .key-usage-notes {
      margin-top: 14px; display: grid; grid-template-columns: 1fr 1fr; gap: 10px;
    }
    .key-usage-note {
      padding: 12px 14px; border-radius: 10px;
      background: var(--dash-well); border: 1px solid var(--dash-hairline);
      font-size: 0.79rem; color: var(--text-secondary); line-height: 1.5;
    }
    .key-usage-note strong {
      display: block; color: var(--text-strong); font-size: 0.8rem; margin-bottom: 3px;
    }
    .key-usage-note code { white-space: nowrap; }

    .sub-plan-card {
      display: flex; flex-direction: column; gap: 14px;
    }
    .sub-plan-row {
      display: flex; align-items: center; justify-content: space-between; gap: 12px;
      padding: 12px 14px; border-radius: 10px;
      background: var(--dash-well); border: 1px solid var(--dash-hairline);
    }
    .sub-plan-meta { display: flex; flex-direction: column; gap: 2px; }
    .sub-plan-meta strong { font-size: 0.88rem; color: var(--text-strong); }
    .sub-plan-meta span { font-size: 0.77rem; color: var(--text-muted); }

    .card--empty {
      border: 1px dashed var(--border-strong); background: var(--dash-well);
      border-radius: 12px; text-align: center; padding: 30px 22px;
    }
    .card--empty h3 { font-size: 1.02rem; color: var(--text-strong); margin: 0 0 6px; }
    .card--empty p { font-size: 0.86rem; color: var(--text-secondary); margin: 0 0 16px; }

    /* ── Quick Connect & Live Diagnostics Console ── */
    .diag-bar {
      display: flex; align-items: center; justify-content: space-between; gap: 14px; flex-wrap: wrap;
      padding: 13px 16px; border-radius: 11px;
      background: var(--dash-well); border: 1px solid var(--dash-hairline);
    }
    .diag-endpoint { display: flex; flex-direction: column; gap: 4px; min-width: 0; flex: 1 1 240px; }
    .diag-endpoint-line {
      display: inline-flex; align-items: center; gap: 8px; flex-wrap: wrap; min-width: 0;
    }
    .diag-method {
      font-family: var(--font-mono); font-size: 0.68rem; font-weight: 750; letter-spacing: 0.04em;
      padding: 2px 7px; border-radius: 5px;
      background: var(--cyan-soft); color: var(--cyan-fg); border: 1px solid rgba(2, 132, 199, 0.28);
      flex-shrink: 0;
    }
    .diag-endpoint-url {
      font-family: var(--font-mono); font-size: 0.82rem; font-weight: 650;
      color: var(--text-strong); overflow-wrap: anywhere;
    }
    .diag-status {
      font-size: 0.78rem; color: var(--text-secondary); font-family: var(--font-mono);
    }
    .diag-status.ok { color: var(--success-fg); }
    .diag-status.err { color: var(--danger-fg); }
    .diag-models {
      display: flex; gap: 7px; flex-wrap: wrap; margin-top: 12px;
    }
    .diag-models[hidden] { display: none !important; }
    .diag-model-chip {
      display: inline-flex; align-items: center; gap: 6px;
      padding: 4px 10px; border-radius: 999px;
      background: var(--dash-well); border: 1px solid var(--dash-hairline);
      font-family: var(--font-mono); font-size: 0.75rem; font-weight: 600;
      color: var(--text-primary); cursor: pointer;
      transition: border-color 0.14s ease, color 0.14s ease, background 0.14s ease;
    }
    .diag-model-chip:hover { border-color: var(--accent-border); color: var(--accent-fg); background: var(--accent-soft); }
    .diag-model-chip.copied { border-color: rgba(5, 150, 105, 0.35); color: var(--success-fg); background: var(--success-soft); }

    .qc-tabs {
      display: inline-flex; gap: 3px; padding: 3px; border-radius: 9px;
      background: var(--dash-well); border: 1px solid var(--dash-hairline);
      flex-wrap: nowrap; max-width: 100%;
    }
    .qc-tab {
      padding: 5px 11px; border-radius: 6px; border: 1px solid transparent;
      background: transparent; color: var(--text-muted);
      font-size: 0.77rem; font-weight: 600; font-family: inherit; cursor: pointer;
      white-space: nowrap; transition: color 0.14s ease;
    }
    .qc-tab:hover { color: var(--text-strong); }
    .qc-tab.active {
      background: var(--dash-surface); border-color: var(--dash-surface-border);
      color: var(--text-strong); box-shadow: 0 1px 2px rgba(0, 0, 0, 0.14);
    }
    .qc-pane { display: none; }
    .qc-pane.active { display: block; }
    .qc-pane .code-shell { margin: 0; }
    .qc-pane .code-shell-header { gap: 10px; }
    .qc-pane .code-shell-header > span {
      min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
    }
    .qc-pane .code-shell-header .copy-btn { flex-shrink: 0; }
    .qc-pane .code-shell pre { font-size: 0.79rem; padding: 14px 16px; line-height: 1.62; }
    .qc-note {
      margin-top: 10px; font-size: 0.78rem; color: var(--text-muted);
    }

    .dash-links-row {
      display: flex; gap: 16px; flex-wrap: wrap; align-items: center;
      margin-top: 14px; padding-top: 13px; border-top: 1px solid var(--dash-hairline);
      font-size: 0.8rem;
    }
    .dash-links-row a { font-weight: 600; color: var(--text-secondary); }
    .dash-links-row a:hover { color: var(--accent-bright); text-decoration: none; }

    .dash-skel {
      background: linear-gradient(90deg, var(--dash-well) 25%, var(--dash-well-hover) 50%, var(--dash-well) 75%);
      background-size: 200% 100%; animation: dash-pulse 1.4s ease-in-out infinite;
      border-radius: 8px; height: 14px; margin-bottom: 10px;
    }
    .dash-skel-w70 { width: 70%; }
    .dash-skel-w45 { width: 45%; }
    @keyframes dash-pulse { 0% { background-position: 200% 0; } 100% { background-position: -200% 0; } }
    .empty-msg { color: var(--text-muted); font-size: 0.85rem; margin: 0; }

    @media (max-width: 960px) {
      .fleet-strip { grid-template-columns: repeat(2, minmax(0, 1fr)); }
      .fleet-cell + .fleet-cell { border-left: none; }
      .fleet-cell:nth-child(2n) { border-left: 1px solid var(--dash-hairline); }
      .fleet-cell:nth-child(n+3) { border-top: 1px solid var(--dash-hairline); }
      .dash-keys-grid { grid-template-columns: 1fr; }
      .dash-tab-links { display: none; }
      .dash-chrome-actions { width: 100%; }
    }
    @media (max-width: 640px) {
      .dash-page { padding-bottom: 44px; }
      .dash-chrome-top { padding: 15px 0 11px; gap: 11px; }
      .dash-chrome h1 { font-size: 1.36rem; }
      .dash-endpoint-pill { width: 100%; justify-content: space-between; }
      .dash-chrome-actions .btn { width: 100%; }
      .dash-tab { padding: 9px 10px 10px; font-size: 0.81rem; gap: 6px; }
      .dash-tab svg { width: 14px; height: 14px; }
      .dash-main { padding-top: 14px; }
      .dash-surface { padding: 16px 14px; border-radius: 13px; }
      .fleet-cell { padding: 10px 12px; }
      .fleet-cell--meter { flex-direction: column; align-items: stretch; gap: 6px; }
      .fleet-cell--meter .fleet-meter { width: 100%; }
      .fleet-val { font-size: 1.04rem; }
      .key-item { padding: 13px 13px; }
      .key-token-well { flex-basis: 100%; }
      .key-usage-notes { grid-template-columns: 1fr; }
      .diag-bar .btn { width: 100%; }
      .diag-endpoint-url { font-size: 0.76rem; }
      .qc-tabs { width: 100%; display: grid; grid-template-columns: repeat(4, minmax(0, 1fr)); }
      .qc-tab { padding: 6px 4px; font-size: 0.74rem; text-align: center; }
    }
    </style>"#
}

#[allow(clippy::too_many_lines)]
fn dashboard_shared_js() -> &'static str {
    r"<script>
(function() {
  // Workspace tabs (Overview | API Keys | Quick Connect) with hash + redirect persistence
  var tabBtns = Array.prototype.slice.call(document.querySelectorAll('.js-dash-tab'));
  var tabPanels = Array.prototype.slice.call(document.querySelectorAll('.dash-panel[data-tab-panel]'));

  function activateTab(name, syncHash) {
    if (!tabBtns.length) return;
    var valid = tabBtns.some(function(b) { return b.getAttribute('data-dash-tab') === name; });
    if (!valid) name = tabBtns[0].getAttribute('data-dash-tab');
    tabBtns.forEach(function(b) {
      var active = b.getAttribute('data-dash-tab') === name;
      b.classList.toggle('is-active', active);
      b.setAttribute('aria-selected', active ? 'true' : 'false');
      b.setAttribute('tabindex', active ? '0' : '-1');
    });
    tabPanels.forEach(function(p) {
      var active = p.getAttribute('data-tab-panel') === name;
      p.hidden = !active;
    });
    if (syncHash && window.history && window.history.replaceState) {
      var targetHash = name === 'overview' ? '' : '#' + name;
      var nextUrl = window.location.pathname + window.location.search + targetHash;
      try { window.history.replaceState(null, '', nextUrl); } catch (_) {}
    }
  }

  if (tabBtns.length) {
    var initTab = 'overview';
    var hashTab = (window.location.hash || '').replace(/^#/, '');
    if (hashTab === 'keys-section') hashTab = 'keys';
    var storedTab = null;
    try {
      storedTab = sessionStorage.getItem('mr_dash_tab');
      if (storedTab) sessionStorage.removeItem('mr_dash_tab');
    } catch (_) {}
    if (storedTab) initTab = storedTab;
    else if (hashTab) initTab = hashTab;
    activateTab(initTab, false);

    tabBtns.forEach(function(btn, idx) {
      btn.addEventListener('click', function() {
        activateTab(btn.getAttribute('data-dash-tab'), true);
      });
      btn.addEventListener('keydown', function(e) {
        if (e.key !== 'ArrowRight' && e.key !== 'ArrowLeft') return;
        e.preventDefault();
        var nextIdx = e.key === 'ArrowRight' ? (idx + 1) % tabBtns.length : (idx - 1 + tabBtns.length) % tabBtns.length;
        tabBtns[nextIdx].focus();
        activateTab(tabBtns[nextIdx].getAttribute('data-dash-tab'), true);
      });
    });

    window.addEventListener('hashchange', function() {
      var h = (window.location.hash || '').replace(/^#/, '') || 'overview';
      if (h === 'keys-section') h = 'keys';
      activateTab(h, false);
    });

    document.addEventListener('click', function(e) {
      var jump = e.target.closest('[data-jump-tab]');
      if (!jump) return;
      e.preventDefault();
      activateTab(jump.getAttribute('data-jump-tab'), true);
    });

    document.addEventListener('submit', function(e) {
      var stay = e.target && e.target.getAttribute && e.target.getAttribute('data-stay-tab');
      if (stay) {
        try { sessionStorage.setItem('mr_dash_tab', stay); } catch (_) {}
      }
    });
  }

  // Key reveal/hide toggle
  document.addEventListener('click', function(e) {
    var toggle = e.target.closest('[data-toggle-key]');
    if (!toggle) return;
    var target = document.getElementById(toggle.getAttribute('data-toggle-key'));
    if (!target) return;
    var revealed = target.getAttribute('data-revealed') === 'true';
    target.textContent = revealed ? target.getAttribute('data-masked') : target.getAttribute('data-full');
    target.setAttribute('data-revealed', revealed ? 'false' : 'true');
    toggle.textContent = revealed ? 'Reveal' : 'Hide';
  });

  // Quick Connect client tabs
  document.querySelectorAll('.js-qc-tab').forEach(function(btn) {
    btn.addEventListener('click', function() {
      var target = btn.getAttribute('data-qc-tab');
      var wrap = btn.closest('.dash-surface') || document;
      wrap.querySelectorAll('.js-qc-tab').forEach(function(b) {
        var on = b === btn;
        b.classList.toggle('active', on);
        b.setAttribute('aria-selected', on ? 'true' : 'false');
      });
      wrap.querySelectorAll('.qc-pane').forEach(function(p) {
        p.classList.toggle('active', p.getAttribute('data-qc-pane') === target);
      });
    });
  });

  // Live /v1/models diagnostics ping + discovered model chips
  var pingBtn = document.getElementById('dash-live-ping-btn');
  if (pingBtn) {
    pingBtn.addEventListener('click', function() {
      var statusEl = document.getElementById('dash-live-ping-status');
      var modelsEl = document.getElementById('dash-live-ping-models');
      var url = pingBtn.getAttribute('data-relay-url');
      var key = pingBtn.getAttribute('data-api-key');
      if (!url || !key || !statusEl) return;
      pingBtn.disabled = true;
      statusEl.className = 'diag-status';
      statusEl.textContent = 'Pinging /v1/models\u2026';
      if (modelsEl) { modelsEl.hidden = true; modelsEl.textContent = ''; }
      var t0 = performance.now();
      fetch(url.replace(/\/+$/, '') + '/v1/models', { headers: { 'Authorization': 'Bearer ' + key } })
        .then(function(r) {
          var ms = Math.round(performance.now() - t0);
          if (!r.ok) throw new Error('HTTP ' + r.status + ' (' + ms + 'ms)');
          return r.json().then(function(d) { return { ms: ms, models: d.data || [] }; });
        })
        .then(function(res) {
          var n = res.models.length;
          statusEl.className = 'diag-status ok';
          statusEl.textContent = '200 OK \u00b7 ' + res.ms + 'ms \u00b7 ' + n + ' live model' + (n === 1 ? '' : 's') + ' discovered';
          if (modelsEl && n > 0) {
            modelsEl.textContent = '';
            res.models.forEach(function(m) {
              var id = m && m.id ? String(m.id) : '';
              if (!id) return;
              var chip = document.createElement('button');
              chip.type = 'button';
              chip.className = 'diag-model-chip';
              chip.title = 'Click to copy model ID';
              chip.textContent = id;
              chip.addEventListener('click', function() {
                if (navigator.clipboard && navigator.clipboard.writeText) {
                  navigator.clipboard.writeText(id).catch(function() {});
                }
                chip.classList.add('copied');
                chip.textContent = id + ' \u2713';
                setTimeout(function() {
                  chip.classList.remove('copied');
                  chip.textContent = id;
                }, 1400);
              });
              modelsEl.appendChild(chip);
            });
            modelsEl.hidden = false;
          }
        })
        .catch(function(err) {
          statusEl.className = 'diag-status err';
          statusEl.textContent = err && err.message ? err.message : 'Endpoint unreachable';
        })
        .finally(function() { pingBtn.disabled = false; });
    });
  }

  // Shared header & fleet status strip updater
  function updateFleetPulse(workers, liveModels, telemetry) {
    var ws = workers || [];
    var used = 0, cap = 0;
    ws.forEach(function(w) {
      used += Number(w.in_flight_count) || 0;
      cap += Number(w.max_concurrent) || 0;
    });
    var pct = cap > 0 ? Math.min(100, Math.round((used / cap) * 100)) : 0;

    var pill = document.getElementById('dash-status-pill');
    var pillTxt = document.getElementById('dash-status-text');
    if (pill && pillTxt) {
      if (ws.length > 0) {
        pill.className = 'dash-status-pill ok';
        pillTxt.textContent = 'Operational \u00b7 ' + ws.length + ' machine' + (ws.length === 1 ? '' : 's') + ' online';
      } else {
        pill.className = 'dash-status-pill warn';
        pillTxt.textContent = 'Standby \u00b7 0 machines';
      }
    }

    var wKpi = document.getElementById('kpi-workers');
    if (wKpi) {
      wKpi.textContent = String(ws.length);
      wKpi.style.color = ws.length > 0 ? 'var(--success)' : 'var(--warning)';
    }
    var wSub = document.getElementById('kpi-workers-sub');
    if (wSub) {
      wSub.textContent = ws.length > 0 ? 'online' : 'standby';
    }

    var slotsVal = document.getElementById('kpi-slots');
    if (slotsVal) {
      slotsVal.textContent = cap > 0 ? (used + ' / ' + cap) : '0';
    }
    var slotsSub = document.getElementById('kpi-slots-sub');
    if (slotsSub) {
      slotsSub.textContent = cap > 0 ? (pct + '% busy') : 'idle';
    }
    var slotsFill = document.getElementById('kpi-slots-fill');
    if (slotsFill) {
      slotsFill.style.width = pct + '%';
      slotsFill.className = 'fleet-meter-fill' + (pct >= 85 ? ' warn' : '');
    }

    if (liveModels) {
      var mKpi = document.getElementById('kpi-models');
      var mSub = document.getElementById('kpi-models-sub');
      var pools = liveModels.filter(function(m) { return m.is_unified_pool; }).length;
      if (mKpi) mKpi.textContent = String(liveModels.length);
      if (mSub) {
        if (pools > 0) mSub.textContent = pools + ' pool' + (pools === 1 ? '' : 's');
        else if (liveModels.length > 0) mSub.textContent = 'ready';
        else mSub.textContent = 'none live';
      }
    }
  }

  function updateQueuePulse(d) {
    var qd = (d && d.queue_depth) || {};
    var total = 0;
    Object.keys(qd).forEach(function(k) { total += Number(qd[k]) || 0; });
    var kq = document.getElementById('kpi-queue');
    var kqTag = document.getElementById('kpi-queue-tag');
    if (kq) {
      kq.textContent = String(total);
      kq.style.color = total > 0 ? 'var(--warning)' : 'var(--text-strong)';
    }
    if (kqTag) {
      kqTag.textContent = total > 0 ? 'Queued' : 'Instant';
      kqTag.className = total > 0 ? 'fleet-pill warn' : 'fleet-pill';
    }
  }

  // The account's connected machines (merges /dashboard/workers + routing telemetry immediately)
  var machinesEl = document.getElementById('dash-machines');
  if (machinesEl) {
    var latestRawWorkers = null;
    var latestRoutingState = window.__mrLastRoutingState || null;

    function renderMachines() {
      var rtWorkers = (latestRoutingState && latestRoutingState.workers) || window.__mrLastRoutingWorkers || [];
      var rtMap = {};
      rtWorkers.forEach(function(rw) { rtMap[rw.worker_id] = rw; });

      var merged = [];
      if (latestRawWorkers) {
        merged = latestRawWorkers.map(function(w) {
          var rw = rtMap[w.worker_id];
          return Object.assign({}, w, rw ? {
            avg_ttft_ms: rw.avg_ttft_ms,
            warm_prefix_count: rw.warm_prefix_count,
            provider: w.provider || rw.provider
          } : {});
        });
      } else if (rtWorkers.length) {
        merged = rtWorkers;
      } else {
        return;
      }

      var cnt = document.getElementById('dash-machines-count');
      if (cnt) cnt.textContent = String(merged.length);

      updateFleetPulse(
        merged,
        latestRoutingState ? latestRoutingState.live_models : null,
        latestRoutingState ? latestRoutingState.telemetry : null
      );

      if (typeof window.__mrRenderWorkerCards === 'function') {
        window.__mrRenderWorkerCards(machinesEl, merged, {
          emptyText: 'No GPU machines connected right now. Launch ModelRelay Desktop or modelrelay-worker on your GPU boxes.',
          emptyCtaHref: '/downloads',
          emptyCtaLabel: 'Download Desktop App \u2192'
        });
      }
    }

    window.addEventListener('mr:routing-updated', function(ev) {
      latestRoutingState = ev.detail || null;
      renderMachines();
    });

    function pollMachines() {
      fetch('/dashboard/workers', { credentials: 'same-origin' })
        .then(function(r) { return r.json(); })
        .then(function(d) {
          latestRawWorkers = d.workers || [];
          renderMachines();
        })
        .catch(function() {
          if (!latestRawWorkers) {
            machinesEl.textContent = '';
            var p = document.createElement('p');
            p.className = 'empty-msg';
            p.textContent = 'Could not load connected machines right now.';
            machinesEl.appendChild(p);
          }
        });
    }
    function pollStats() {
      fetch('/dashboard/stats', { credentials: 'same-origin' })
        .then(function(r) { return r.json(); })
        .then(function(d) { updateQueuePulse(d); })
        .catch(function() {});
    }

    pollMachines();
    pollStats();
    setInterval(function() { pollMachines(); pollStats(); }, 5000);
  }
})();
</script>"
}

const ICON_OVERVIEW: &str = r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="2" y="2" width="5" height="5" rx="1.2"/><rect x="9" y="2" width="5" height="5" rx="1.2"/><rect x="2" y="9" width="5" height="5" rx="1.2"/><rect x="9" y="9" width="5" height="5" rx="1.2"/></svg>"#;
const ICON_KEY: &str = r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="5.5" cy="8" r="3"/><path d="M8.5 8H14M12 8v2.2M14 8v1.6"/></svg>"#;
const ICON_CLOUD: &str = r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4.5 12.5h7a3 3 0 0 0 .4-5.97 4 4 0 0 0-7.7-.9A3.5 3.5 0 0 0 4.5 12.5Z"/><path d="M8 7.2v3.3M6.5 9l1.5 1.5L9.5 9"/></svg>"#;
const ICON_ACCOUNT: &str = r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="8" cy="5.5" r="2.5"/><path d="M3 13.5c.6-2.4 2.6-3.7 5-3.7s4.4 1.3 5 3.7"/></svg>"#;
const ICON_ACCOUNTS: &str = r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="6" cy="5.5" r="2.2"/><path d="M1.8 13c.5-2.1 2.2-3.3 4.2-3.3s3.7 1.2 4.2 3.3"/><circle cx="11.6" cy="6.2" r="1.7"/><path d="M11.4 9.8c1.5.1 2.6 1.1 2.9 2.7"/></svg>"#;
const ICON_TERMINAL: &str = r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M2.5 4.5L6.5 8l-4 3.5"/><path d="M8.5 11.5h5"/></svg>"#;

#[allow(clippy::too_many_lines)]
fn render_quick_connect_panel(relay_url: &str, first_key: Option<&str>) -> String {
    let relay_clean = relay_url.trim_end_matches('/');
    let relay_escaped = html_escape(relay_clean);
    let site_url = "https://modelrelay.io";

    let (
        curl_display,
        curl_copy,
        openai_display,
        openai_copy,
        claude_display,
        claude_copy,
        diag_sub,
        ping_btn,
    ) = if let Some(key) = first_key {
        let masked = mask_key_short(key);
        let curl_disp = html_escape(&format!(
            "curl {relay_clean}/v1/models \\\n  -H \"Authorization: Bearer {masked}\""
        ));
        let curl_real = html_escape(&format!(
            "curl {relay_clean}/v1/models \\\n  -H \"Authorization: Bearer {key}\""
        ));
        let sdk_disp = html_escape(&format!(
            "from openai import OpenAI\n\nclient = OpenAI(\n    base_url=\"{relay_clean}/v1\",\n    api_key=\"{masked}\",\n)\n\nmodels = client.models.list()\nprint([m.id for m in models.data])"
        ));
        let sdk_real = html_escape(&format!(
            "from openai import OpenAI\n\nclient = OpenAI(\n    base_url=\"{relay_clean}/v1\",\n    api_key=\"{key}\",\n)\n\nmodels = client.models.list()\nprint([m.id for m in models.data])"
        ));
        let anthropic_disp = html_escape(&format!(
            "ANTHROPIC_BASE_URL={relay_clean} \\\n  ANTHROPIC_AUTH_TOKEN={masked} \\\n  claude"
        ));
        let anthropic_real = html_escape(&format!(
            "ANTHROPIC_BASE_URL={relay_clean} \\\n  ANTHROPIC_AUTH_TOKEN={key} \\\n  claude"
        ));
        let btn = format!(
            r#"<button type="button" class="btn btn-sm" id="dash-live-ping-btn" data-relay-url="{relay_escaped}" data-api-key="{}">Ping /v1/models</button>"#,
            html_escape(key)
        );
        (
            curl_disp,
            curl_real,
            sdk_disp,
            sdk_real,
            anthropic_disp,
            anthropic_real,
            format!("Ready to test with active key {}", html_escape(&masked)),
            btn,
        )
    } else {
        let curl_env = html_escape(&format!(
            "curl {relay_clean}/v1/models \\\n  -H \"Authorization: Bearer $MODELRELAY_API_KEY\""
        ));
        let sdk_env = html_escape(&format!(
            "from openai import OpenAI\nimport os\n\nclient = OpenAI(\n    base_url=\"{relay_clean}/v1\",\n    api_key=os.environ[\"MODELRELAY_API_KEY\"],\n)\n\nmodels = client.models.list()\nprint([m.id for m in models.data])"
        ));
        let anthropic_env = html_escape(&format!(
            "ANTHROPIC_BASE_URL={relay_clean} \\\n  ANTHROPIC_AUTH_TOKEN=\"$MODELRELAY_API_KEY\" \\\n  claude"
        ));
        let btn = r#"<button type="button" class="btn btn-sm btn-secondary" data-jump-tab="keys">Go to API Keys &rarr;</button>"#.to_string();
        (
            curl_env.clone(),
            curl_env,
            sdk_env.clone(),
            sdk_env,
            anthropic_env.clone(),
            anthropic_env,
            "Generate an active API key first to run live endpoint checks.".to_string(),
            btn,
        )
    };

    let pi_cmd = html_escape(&format!(
        "curl -fsSL {site_url}/pi/modelrelay.ts \\\n  --create-dirs -o ~/.pi/agent/extensions/modelrelay.ts\n\n# Then sign in via OAuth inside Pi (no manual key paste needed):\npi\n/login modelrelay"
    ));

    format!(
        r#"<div class="dash-surface">
          <div class="dash-surface-head dash-surface-head--inline">
            <div>
              <h2>Live Endpoint Diagnostics</h2>
              <p class="dash-surface-sub">Verify end-to-end TLS, bearer auth, and live model discovery directly from your browser.</p>
            </div>
          </div>
          <div class="diag-bar">
            <div class="diag-endpoint">
              <div class="diag-endpoint-line">
                <span class="diag-method">GET</span>
                <span class="diag-endpoint-url">{relay_escaped}/v1/models</span>
              </div>
              <span id="dash-live-ping-status" class="diag-status">{diag_sub}</span>
            </div>
            {ping_btn}
          </div>
          <div id="dash-live-ping-models" class="diag-models" hidden></div>
        </div>

        <div class="dash-surface">
          <div class="dash-surface-head dash-surface-head--inline">
            <div>
              <h2>Client Setup Console</h2>
              <p class="dash-surface-sub">Drop-in OpenAI, Anthropic, Responses API, and Pi Coding Agent snippets.</p>
            </div>
            <div class="qc-tabs" role="tablist">
              <button type="button" class="qc-tab active js-qc-tab" role="tab" aria-selected="true" data-qc-tab="pi">Pi Agent</button>
              <button type="button" class="qc-tab js-qc-tab" role="tab" aria-selected="false" data-qc-tab="curl">curl</button>
              <button type="button" class="qc-tab js-qc-tab" role="tab" aria-selected="false" data-qc-tab="openai">OpenAI</button>
              <button type="button" class="qc-tab js-qc-tab" role="tab" aria-selected="false" data-qc-tab="claude">Claude</button>
            </div>
          </div>

          <div class="qc-pane active" data-qc-pane="pi">
            <div class="code-shell">
              <div class="code-shell-header">
                <span>~/.pi/agent/extensions/modelrelay.ts</span>
                <button type="button" class="copy-btn" data-copy-text="{pi_cmd}">Copy</button>
              </div>
              <pre><code>{pi_cmd}</code></pre>
            </div>
            <p class="qc-note">The Pi extension dynamically syncs every live model and unified pool exposed by your relay.</p>
          </div>

          <div class="qc-pane" data-qc-pane="curl">
            <div class="code-shell">
              <div class="code-shell-header">
                <span>GET /v1/models &middot; token masked visually, copied in full</span>
                <button type="button" class="copy-btn" data-copy-text="{curl_copy}">Copy</button>
              </div>
              <pre><code>{curl_display}</code></pre>
            </div>
          </div>

          <div class="qc-pane" data-qc-pane="openai">
            <div class="code-shell">
              <div class="code-shell-header">
                <span>python &middot; openai&gt;=1.0</span>
                <button type="button" class="copy-btn" data-copy-text="{openai_copy}">Copy</button>
              </div>
              <pre><code>{openai_display}</code></pre>
            </div>
          </div>

          <div class="qc-pane" data-qc-pane="claude">
            <div class="code-shell">
              <div class="code-shell-header">
                <span>Anthropic Messages API compatible</span>
                <button type="button" class="copy-btn" data-copy-text="{claude_copy}">Copy</button>
              </div>
              <pre><code>{claude_display}</code></pre>
            </div>
          </div>

          <div class="dash-links-row">
            <a href="/integrate#pi">Pi &amp; API Guide &rarr;</a>
            <a href="/setup">Connect GPU Worker &rarr;</a>
            <a href="/downloads">Desktop App &rarr;</a>
            <a href="/docs">Documentation &rarr;</a>
          </div>
        </div>"#
    )
}

/// The account's subscription, on a site that sells them.
struct BillingView<'a> {
    sub: Option<&'a SubscriptionRow>,
    has_stripe_customer: bool,
}

/// Everything the dashboard page shows. It is the same page for every
/// account: what differs is what the account holds, and that an
/// administrator's also has the accounts.
struct DashboardView<'a> {
    email: &'a str,
    is_admin: bool,
    relay_url: &'a str,
    /// Whether the account may hold keys and use the relay.
    entitled: bool,
    keys: &'a [ApiKeyRow],
    /// Keys the relay has for the account that were not made here.
    other_keys: &'a [ApiKeyMetadata],
    /// `None` where nothing is charged.
    billing: Option<BillingView<'a>>,
    csrf_field: &'a str,
    routing_panel_html: &'a str,
    fleet_panel_html: &'a str,
    password_card_html: &'a str,
    /// The accounts, for an administrator.
    accounts_panel_html: Option<&'a str>,
}

#[allow(clippy::too_many_lines)]
fn dashboard_html(view: &DashboardView<'_>) -> String {
    let csrf_field = view.csrf_field;
    let email_escaped = html_escape(view.email);
    let relay_escaped = html_escape(view.relay_url);
    let key_count = view.keys.len() + view.other_keys.len();
    let first_key = view.keys.first().map(|k| k.raw_key.as_str());
    let fleet_tab = if view.fleet_panel_html.is_empty() {
        String::new()
    } else {
        format!(
            r#"<button type="button" class="dash-tab js-dash-tab" role="tab" aria-selected="false" data-dash-tab="virtual-models">{ICON_CLOUD}<span>Virtual Models</span></button>"#
        )
    };
    let accounts_tab = if view.accounts_panel_html.is_some() {
        format!(
            r#"<button type="button" class="dash-tab js-dash-tab" role="tab" aria-selected="false" data-dash-tab="accounts">{ICON_ACCOUNTS}<span>Accounts</span></button>"#
        )
    } else {
        String::new()
    };

    // What sets accounts apart, shown beside the email: being an
    // administrator, and where subscriptions are sold, the plan.
    let mut pills = String::new();
    if view.is_admin {
        pills.push_str(
            r#"<span class="dash-user-sep" aria-hidden="true">&middot;</span><span class="badge badge-active">Admin</span>"#,
        );
    }
    let sub_pill = view.billing.as_ref().map(|billing| {
        billing
            .sub
            .map_or("<span class=\"badge\">No Plan</span>", |s| {
                status_badge(&s.status)
            })
    });
    if let Some(sub_pill) = sub_pill {
        let _ = write!(
            pills,
            r#"<span class="dash-user-sep" aria-hidden="true">&middot;</span>{sub_pill}"#
        );
    }
    let billing_chrome_btn = match &view.billing {
        Some(billing) if billing.has_stripe_customer => format!(
            "<form method=\"POST\" action=\"/dashboard/billing-portal\" style=\"display:inline;\">\
               {csrf_field}\
               <button type=\"submit\" class=\"dash-chrome-link-btn\">Billing &#8599;</button>\
             </form>"
        ),
        Some(_) => "<a href=\"/pricing\">Pricing &#8599;</a>".to_string(),
        None => String::new(),
    };

    let mut out = String::new();

    // ── Full-Bleed Workspace Chrome + Flush Tabs ──
    let _ = write!(
        out,
        r#"<header class="dash-chrome">
          <div class="container">
            <div class="dash-chrome-top">
              <div class="dash-identity">
                <div class="dash-title-lockup">
                  <h1>Control Plane</h1>
                  <div class="dash-status-pill" id="dash-status-pill">
                    <span class="dash-status-dot" aria-hidden="true"></span>
                    <span id="dash-status-text">Checking your machines&hellip;</span>
                  </div>
                </div>
                <div class="dash-user">
                  <strong>{email_escaped}</strong>
                  {pills}
                </div>
              </div>

              <div class="dash-chrome-actions">
                <div class="dash-endpoint-pill" title="Public relay base URL">
                  <span class="dash-ep-left">
                    <span class="dash-ep-dot" aria-hidden="true"></span>
                    <span class="dash-ep-url">{relay_escaped}</span>
                  </span>
                  <button type="button" class="copy-btn" data-copy-text="{relay_escaped}">Copy</button>
                </div>
                <a href="/setup" class="btn btn-sm">+ Connect Machine</a>
              </div>
            </div>

            <div class="dash-tabs-bar">
              <div class="dash-tabs" role="tablist" aria-label="Dashboard sections">
                <button type="button" class="dash-tab is-active js-dash-tab" role="tab" aria-selected="true" data-dash-tab="overview">
                  {ICON_OVERVIEW}<span>Overview</span>
                </button>
                <button type="button" class="dash-tab js-dash-tab" role="tab" aria-selected="false" data-dash-tab="keys">
                  {ICON_KEY}<span>API Keys</span><span class="dash-tab-badge">{key_count}</span>
                </button>
                {fleet_tab}
                <button type="button" class="dash-tab js-dash-tab" role="tab" aria-selected="false" data-dash-tab="connect">
                  {ICON_TERMINAL}<span>Quick Connect</span>
                </button>
                <button type="button" class="dash-tab js-dash-tab" role="tab" aria-selected="false" data-dash-tab="account">
                  {ICON_ACCOUNT}<span>Account</span>
                </button>
                {accounts_tab}
              </div>
              <div class="dash-tab-links">
                <a href="/integrate#pi">Pi &amp; API Setup &#8599;</a>
                <a href="/downloads">Downloads &#8599;</a>
                {billing_chrome_btn}
              </div>
            </div>
          </div>
        </header>

        <div class="dash-main">
          <div class="container">"#
    );

    // ── Overview: status strip, connected machines, smart routing ──
    out.push_str(
        r#"<div class="dash-panel" data-tab-panel="overview" role="tabpanel">
          <div class="fleet-strip">
            <div class="fleet-cell">
              <div class="fleet-cell-left">
                <span class="fleet-label">Machines</span>
                <div class="fleet-val-row">
                  <span class="fleet-val" id="kpi-workers">&mdash;</span>
                  <span class="fleet-meta" id="kpi-workers-sub">checking</span>
                </div>
              </div>
            </div>
            <div class="fleet-cell fleet-cell--meter">
              <div class="fleet-cell-left">
                <span class="fleet-label">GPU Slots</span>
                <div class="fleet-val-row">
                  <span class="fleet-val" id="kpi-slots">&mdash;</span>
                  <span class="fleet-meta" id="kpi-slots-sub">loading</span>
                </div>
              </div>
              <div class="fleet-meter" aria-hidden="true"><span class="fleet-meter-fill" id="kpi-slots-fill"></span></div>
            </div>
            <div class="fleet-cell">
              <div class="fleet-cell-left">
                <span class="fleet-label">Queue</span>
                <div class="fleet-val-row">
                  <span class="fleet-val" id="kpi-queue">&mdash;</span>
                </div>
              </div>
              <span class="fleet-pill" id="kpi-queue-tag">Checking</span>
            </div>
            <div class="fleet-cell">
              <div class="fleet-cell-left">
                <span class="fleet-label">Live Models</span>
                <div class="fleet-val-row">
                  <span class="fleet-val" id="kpi-models">&mdash;</span>
                  <span class="fleet-meta" id="kpi-models-sub">discovering</span>
                </div>
              </div>
            </div>
          </div>

          <div class="dash-surface">
            <div class="dash-surface-head">
              <div>
                <h2><span class="mr-rt-live-dot" aria-hidden="true"></span> Connected Machines <span class="dash-count-pill" id="dash-machines-count">&mdash;</span></h2>
                <p class="dash-surface-sub">Live slot occupancy, EWMA time-to-first-token, and warm KV prefix nodes per GPU box.</p>
              </div>
            </div>
            <div id="dash-machines">
              <div class="dash-skel dash-skel-w70"></div>
              <div class="dash-skel dash-skel-w45"></div>
            </div>
          </div>"#,
    );

    if !view.routing_panel_html.is_empty() {
        out.push_str(view.routing_panel_html);
    } else if !view.entitled {
        out.push_str(
            "<div class=\"dash-surface\"><div class=\"card--empty\">\
               <h3>Start Routing Inference Requests</h3>\
               <p>Subscribe for a hosted relay key to connect unlimited GPU workers, or self-host ModelRelay for free.</p>\
               <div style=\"display:flex;gap:10px;justify-content:center;flex-wrap:wrap;\">\
                 <a href=\"/pricing\" class=\"btn btn-sm\">View Pricing &rarr;</a>\
                 <a href=\"/docs/self-hosting\" class=\"btn btn-sm btn-secondary\">Self-Hosting Guide</a>\
               </div>\
             </div></div>",
        );
    }

    out.push_str("</div>"); // close overview panel

    // ── API Keys, and where subscriptions are sold, the plan beside them ──
    out.push_str(
        r#"<div class="dash-panel" data-tab-panel="keys" id="keys-section" role="tabpanel" hidden>"#,
    );
    if view.billing.is_some() {
        out.push_str(r#"<div class="dash-keys-grid">"#);
    }
    let generate_form = if view.entitled {
        format!(
            r#"<form method="POST" action="/dashboard/keys/generate" data-stay-tab="keys" class="key-make-form">
              {csrf_field}
              <input type="text" name="name" maxlength="64" placeholder="Name (optional)" aria-label="Name for the new key">
              <button type="submit" class="btn btn-sm">+ Generate Key</button>
            </form>"#
        )
    } else {
        String::new()
    };
    let _ = write!(
        out,
        r#"<div class="dash-surface">
          <div class="dash-surface-head">
            <div>
              <h2>API Keys <span class="dash-count-pill">{key_count}</span></h2>
              <p class="dash-surface-sub">One kind of key connects your GPU workers and authenticates OpenAI, Anthropic, and Pi clients.</p>
            </div>
            {generate_form}
          </div>"#
    );

    if key_count == 0 {
        if view.entitled {
            out.push_str(
                "<div class=\"card--empty\">\
                   <h3>No active API keys</h3>\
                   <p>Generate a key to connect GPU workers and configure Pi Coding Agent.</p>\
                 </div>",
            );
        } else {
            out.push_str(
                "<div class=\"card--empty\">\
                   <h3>Get Your API Key</h3>\
                   <p>An active subscription is required for hosted API key access.</p>\
                   <a href=\"/pricing\" class=\"btn btn-sm\">View Pricing &rarr;</a>\
                 </div>",
            );
        }
    }
    if !view.keys.is_empty() {
        out.push_str("<div class=\"key-list\">");
        for (idx, key) in view.keys.iter().enumerate() {
            let name_escaped = html_escape(&key.name);
            let key_escaped = html_escape(&key.raw_key);
            let masked = html_escape(&mask_key(&key.raw_key));
            let created = key.created_at.format("%b %d, %Y").to_string();
            let auth_snippet = html_escape(&format!(
                "{{\n  \"modelrelay\": {{\n    \"type\": \"api_key\",\n    \"key\": \"{}\"\n  }}\n}}",
                key.raw_key
            ));
            let _ = write!(
                out,
                r#"<div class="key-item">
                  <div class="key-item-top">
                    <span class="key-item-name">{name_escaped}</span>
                    <span class="key-item-date">Created {created}</span>
                  </div>
                  <div class="key-item-bottom">
                    <span class="key-token-well" id="dash-key-{idx}" data-masked="{masked}" data-full="{key_escaped}" data-revealed="false">{masked}</span>
                    <div class="key-item-btns">
                      <button type="button" class="copy-btn" data-toggle-key="dash-key-{idx}">Reveal</button>
                      <button type="button" class="copy-btn" data-copy-text="{key_escaped}">Copy</button>
                      <button type="button" class="copy-btn" data-copy-text="{auth_snippet}">Pi auth.json</button>
                      <form method="POST" action="/dashboard/keys/{}/revoke" data-stay-tab="keys" style="display:inline">
                        {csrf_field}
                        <button type="submit" class="btn btn-sm btn-danger"
                          onclick="return confirm('Revoke this API key? This cannot be undone.')">
                          Revoke
                        </button>
                      </form>
                    </div>
                  </div>
                </div>"#,
                key.id,
            );
        }
        out.push_str("</div>");
    }
    if !view.other_keys.is_empty() {
        out.push_str(
            "<p class=\"dash-surface-sub key-others-note\">These keys work for this account but were not made on this page, \
             so the keys themselves are not kept here. A relay that was running before it had accounts hands its keys to the first account.</p>\
             <div class=\"key-list\">",
        );
        for key in view.other_keys {
            let name_escaped = html_escape(&key.name);
            let created = i64::try_from(key.created_at)
                .ok()
                .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
                .map_or_else(String::new, |at| at.format("%b %d, %Y").to_string());
            let prefix_escaped = html_escape(&key.prefix);
            let id_escaped = html_escape(&percent_encode_query_value(&key.id));
            let _ = write!(
                out,
                r#"<div class="key-item">
                  <div class="key-item-top">
                    <span class="key-item-name">{name_escaped}</span>
                    <span class="key-item-date">Created {created}</span>
                  </div>
                  <div class="key-item-bottom">
                    <span class="key-token-well">{prefix_escaped}&hellip;</span>
                    <div class="key-item-btns">
                      <form method="POST" action="/dashboard/keys/relay/{id_escaped}/revoke" data-stay-tab="keys" style="display:inline">
                        {csrf_field}
                        <button type="submit" class="btn btn-sm btn-danger"
                          onclick="return confirm('Revoke this API key? This cannot be undone.')">
                          Revoke
                        </button>
                      </form>
                    </div>
                  </div>
                </div>"#
            );
        }
        out.push_str("</div>");
    }

    out.push_str(
        r#"<div class="key-usage-notes">
            <div class="key-usage-note">
              <strong>GPU Workers</strong>
              Set as <code>api_key</code> in <code>worker.toml</code> or sign in inside ModelRelay Desktop.
            </div>
            <div class="key-usage-note">
              <strong>Clients &amp; Agents</strong>
              Pass via <code>Authorization: Bearer</code> or authenticate Pi automatically via <code>/login modelrelay</code>.
            </div>
          </div>
        </div>"#,
    );

    if let Some(billing) = &view.billing {
        let billing_action = if billing.has_stripe_customer {
            format!(
                "<form method=\"POST\" action=\"/dashboard/billing-portal\">\
                   {csrf_field}\
                   <button type=\"submit\" class=\"btn btn-sm btn-secondary\" style=\"width:100%\">Manage billing &amp; invoices &rarr;</button>\
                 </form>"
            )
        } else {
            "<a href=\"/pricing\" class=\"btn btn-sm\" style=\"width:100%\">View plans &rarr;</a>"
                .to_string()
        };
        let sub_updated = billing.sub.map_or_else(
            || "Not subscribed".to_string(),
            |s| format!("Updated {}", s.updated_at.format("%b %d, %Y")),
        );
        let sub_pill = sub_pill.unwrap_or_default();
        let _ = write!(
            out,
            r#"<div class="dash-surface sub-plan-card">
              <div class="dash-surface-head" style="margin-bottom:0;">
                <div>
                  <h2>Subscription &amp; Billing</h2>
                  <p class="dash-surface-sub">Flat-rate relay with unlimited GPU workers and zero per-request fees.</p>
                </div>
              </div>
              <div class="sub-plan-row">
                <div class="sub-plan-meta">
                  <strong>Hosted Cloud Relay</strong>
                  <span>{sub_updated}</span>
                </div>
                {sub_pill}
              </div>
              {billing_action}
            </div>
          </div>"#
        );
    }
    out.push_str("</div>"); // close keys panel

    // ── Virtual Models (models, GPU cloud keys, fleet and spend) ──
    if !view.fleet_panel_html.is_empty() {
        out.push_str(
            r#"<div class="dash-panel" data-tab-panel="virtual-models" role="tabpanel" hidden>"#,
        );
        out.push_str(view.fleet_panel_html);
        out.push_str("</div>");
    }

    // ── Quick Connect & Diagnostics ──
    out.push_str(r#"<div class="dash-panel" data-tab-panel="connect" role="tabpanel" hidden>"#);
    out.push_str(&render_quick_connect_panel(view.relay_url, first_key));
    out.push_str("</div>");

    // ── Account: the signed-in account's own password ──
    out.push_str(r#"<div class="dash-panel" data-tab-panel="account" role="tabpanel" hidden>"#);
    out.push_str(view.password_card_html);
    out.push_str("</div>");

    // ── Accounts: who has one, for an administrator ──
    if let Some(accounts_panel_html) = view.accounts_panel_html {
        out.push_str(
            r#"<div class="dash-panel" data-tab-panel="accounts" role="tabpanel" hidden>"#,
        );
        out.push_str(accounts_panel_html);
        out.push_str("</div>");
    }

    out.push_str("</div></div>"); // close .container and .dash-main
    out
}

/// Minimal HTML entity escaping for untrusted strings.
fn html_escape(s: &str) -> String {
    modelrelay_web::templates::html_escape(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_ampersand() {
        assert_eq!(html_escape("a&b"), "a&amp;b");
    }

    #[test]
    fn escapes_less_than() {
        assert_eq!(html_escape("<script>"), "&lt;script&gt;");
    }

    #[test]
    fn escapes_greater_than() {
        assert_eq!(html_escape("a>b"), "a&gt;b");
    }

    #[test]
    fn escapes_double_quote() {
        assert_eq!(html_escape(r#"a"b"#), "a&quot;b");
    }

    #[test]
    fn escapes_single_quote() {
        assert_eq!(html_escape("a'b"), "a&#x27;b");
    }

    #[test]
    fn escapes_all_at_once() {
        assert_eq!(
            html_escape(r#"<div class="x" data-val='a&b'>"#),
            "&lt;div class=&quot;x&quot; data-val=&#x27;a&amp;b&#x27;&gt;"
        );
    }

    #[test]
    fn no_escape_needed() {
        assert_eq!(html_escape("hello world 123"), "hello world 123");
    }

    #[test]
    fn empty_string() {
        assert_eq!(html_escape(""), "");
    }

    #[test]
    fn status_badge_renders_correctly() {
        assert!(status_badge("active").contains("badge-active"));
        assert!(status_badge("past_due").contains("badge-warn"));
        assert!(status_badge("canceled").contains("badge-cancel"));
        assert!(status_badge("unknown_status").contains("Unknown"));
    }

    #[test]
    fn mask_key_hides_middle_bytes() {
        let masked = mask_key("mr_live_1234567890abcdef");
        assert!(masked.starts_with("mr_live_12"));
        assert!(masked.ends_with("cdef"));
        assert!(!masked.contains("567890ab"));
    }

    /// A page for an account that may use the relay and holds nothing yet.
    fn view<'a>() -> DashboardView<'a> {
        DashboardView {
            email: "someone@example.com",
            is_admin: false,
            relay_url: "https://api.modelrelay.io",
            entitled: true,
            keys: &[],
            other_keys: &[],
            billing: None,
            csrf_field: "",
            routing_panel_html: "",
            fleet_panel_html: "",
            password_card_html: "",
            accounts_panel_html: None,
        }
    }

    fn key(name: &str, raw_key: &str) -> ApiKeyRow {
        ApiKeyRow {
            id: uuid::Uuid::nil(),
            key_id: "key_1".to_string(),
            raw_key: raw_key.to_string(),
            name: name.to_string(),
            created_at: chrono::DateTime::parse_from_rfc3339("2026-11-26T09:14:22Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        }
    }

    /// The tabs a page has, in order.
    fn tabs(html: &str) -> Vec<&str> {
        html.split(r#"data-dash-tab=""#)
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect()
    }

    #[test]
    fn every_account_gets_the_same_page_and_an_administrator_also_gets_the_accounts() {
        let routing = render_routing_panel(&RoutingPanelConfig {
            get_url: "/dashboard/routing".to_string(),
            save_url: "/dashboard/routing".to_string(),
            save_method: "POST".to_string(),
            csrf_token: Some("tok-test".to_string()),
            show_workers_table: false,
            sync_worker_kpi_id: None,
        });
        let fleet = render_fleet_panel(&FleetPanelConfig {
            api_base: FLEET_PROXY_BASE.to_string(),
            csrf_token: Some("tok-test".to_string()),
        });
        let account = dashboard_html(&DashboardView {
            routing_panel_html: &routing.html,
            fleet_panel_html: &fleet.html,
            ..view()
        });
        let administrator = dashboard_html(&DashboardView {
            is_admin: true,
            routing_panel_html: &routing.html,
            fleet_panel_html: &fleet.html,
            accounts_panel_html: Some("<p>accounts-panel-marker</p>"),
            ..view()
        });

        assert_eq!(
            tabs(&account),
            ["overview", "keys", "virtual-models", "connect", "account"]
        );
        assert_eq!(
            tabs(&administrator),
            [
                "overview",
                "keys",
                "virtual-models",
                "connect",
                "account",
                "accounts"
            ]
        );
        for html in [&account, &administrator] {
            assert!(html.contains("Smart Multi-Worker Routing"));
            assert!(html.contains("+ Tie Models Together"));
            assert!(html.contains("mr-rt-telemetry"));
            assert!(html.contains(r#"data-tab-panel="virtual-models""#));
            assert!(html.contains("mr-fl-section"));
            assert!(html.contains(r#"id="dash-machines""#));
            assert!(html.contains(r#"action="/dashboard/keys/generate""#));
        }
        assert!(fleet.js.contains(r#""apiBase":"/dashboard/fleet""#));

        // What differs is the badge, and the accounts.
        assert!(administrator.contains(r#"<span class="badge badge-active">Admin</span>"#));
        assert!(!account.contains(">Admin</span>"));
        assert!(administrator.contains("accounts-panel-marker"));
        assert!(!account.contains(r#"data-tab-panel="accounts""#));
    }

    #[test]
    fn every_stylesheet_of_the_page_is_a_style_element() {
        // What goes in the page's head is markup: styles outside a style
        // element are printed on the page as text.
        for css in [dashboard_css(), accounts::accounts_css()] {
            assert!(css.trim_start().starts_with("<style>"));
            assert!(css.trim_end().ends_with("</style>"));
        }
    }

    #[test]
    fn where_nothing_is_charged_the_page_says_nothing_of_plans() {
        let html = dashboard_html(&view());
        for word in ["/pricing", "billing-portal", "Subscription", "No Plan"] {
            assert!(!html.contains(word), "{word}");
        }
        assert!(html.contains("No active API keys"));
    }

    #[test]
    fn where_subscriptions_are_sold_an_account_without_one_is_shown_how_to_get_keys() {
        let html = dashboard_html(&DashboardView {
            entitled: false,
            billing: Some(BillingView {
                sub: None,
                has_stripe_customer: false,
            }),
            ..view()
        });
        assert!(html.contains("Get Your API Key"));
        assert!(html.contains("No Plan"));
        assert!(html.contains(r#"href="/pricing""#));
        assert!(html.contains("Subscription &amp; Billing"));
        // No keys to make, no routing or virtual models to manage.
        assert!(!html.contains(r#"action="/dashboard/keys/generate""#));
        assert!(!html.contains("virtual-models"));
        assert_eq!(tabs(&html), ["overview", "keys", "connect", "account"]);
    }

    #[test]
    fn an_account_sees_every_key_it_holds_and_can_revoke_each() {
        let keys = [
            key("laptop", "mr_live_1234567890abcdef9876543210"),
            key("server", "mr_live_abcdef1234567890abcdef1234"),
        ];
        let others = [ApiKeyMetadata {
            id: "0b0e7d0c-0000-4000-8000-00000000000a".to_string(),
            name: "from <before>".to_string(),
            prefix: "mr_live_oldprefix".to_string(),
            created_at: 1_764_000_000,
            last_used_at: None,
            revoked: false,
            account_id: "acct".to_string(),
        }];
        let html = dashboard_html(&DashboardView {
            keys: &keys,
            other_keys: &others,
            ..view()
        });
        assert!(html.contains(r#"<span class="dash-tab-badge">3</span>"#));
        assert!(html.contains("laptop"));
        assert!(html.contains("server"));
        assert_eq!(html.matches("data-toggle-key=").count(), 2);
        // A key that was not made here is listed by name and prefix, with
        // nothing to reveal, and a way to revoke it.
        assert!(html.contains("from &lt;before&gt;"));
        assert!(html.contains("mr_live_oldprefix&hellip;"));
        assert!(html.contains(
            r#"action="/dashboard/keys/relay/0b0e7d0c-0000-4000-8000-00000000000a/revoke""#
        ));
    }

    #[test]
    fn the_fleet_proxy_acts_on_the_signed_in_account_and_on_nothing_else() {
        let base = "http://127.0.0.1:8080/";
        let me = "0b0e7d0c-0000-4000-8000-00000000000a";
        let url = |path: &str, query: Option<&str>| build_server_fleet_url(base, path, query, me);
        assert_eq!(
            url("virtual-models", None).as_deref(),
            Some(
                "http://127.0.0.1:8080/admin/virtual-models?account_id=0b0e7d0c-0000-4000-8000-00000000000a"
            )
        );
        assert_eq!(
            url("virtual-models/acme/chat v3", Some("")).as_deref(),
            Some(
                "http://127.0.0.1:8080/admin/virtual-models/acme/chat%20v3?account_id=0b0e7d0c-0000-4000-8000-00000000000a"
            )
        );
        // Whatever the page asks for, the account is the one signed in:
        // another account's ID, the old name for it, and "every account"
        // are all dropped.
        assert_eq!(
            url(
                "fleet/instances",
                Some(
                    "include_ended=true&account_id=someone-else&limit=300&scope=all&evil=1&owner_key_id=a b"
                )
            )
            .as_deref(),
            Some(
                "http://127.0.0.1:8080/admin/fleet/instances?include_ended=true&limit=300&account_id=0b0e7d0c-0000-4000-8000-00000000000a"
            )
        );
        for path in [
            "fleet/credentials",
            "fleet/credentials/runpod/verify",
            "fleet/settings",
            "fleet/instances/abc",
            "fleet/events",
            "fleet/spend",
            "fleet/offers",
        ] {
            assert!(url(path, None).is_some(), "{path}");
        }
        // Moving things between accounts is the relay operator's, and the
        // rest of what the relay keeps for the dashboard is out of reach.
        for path in [
            "fleet/transfer",
            "fleet",
            "fleet/settingsx",
            "accounts",
            "keys",
            "keys/abc/account",
            "routing",
            "",
            "fleet/../keys",
            "fleet/credentials/../transfer",
            "virtual-models/../../v1/models",
            "fleet//instances",
            "fleetx/instances",
        ] {
            assert_eq!(url(path, None), None, "{path}");
        }
        // A model ID cannot smuggle a query string or a fragment upstream.
        assert_eq!(
            url("virtual-models/a?account_id=other#x", None).as_deref(),
            Some(
                "http://127.0.0.1:8080/admin/virtual-models/a%3Faccount_id%3Dother%23x?account_id=0b0e7d0c-0000-4000-8000-00000000000a"
            )
        );
    }

    #[test]
    fn build_server_routing_url_names_the_account() {
        assert_eq!(
            build_server_routing_url("http://127.0.0.1:8080/", "acct_abc+123"),
            "http://127.0.0.1:8080/admin/routing?account_id=acct_abc%2B123"
        );
    }

    #[test]
    fn quick_connect_masks_raw_key_in_visible_curl_snippet() {
        let raw_key = "mr_live_1234567890abcdef9876543210";
        let keys = [key("primary-key", raw_key)];
        let html = dashboard_html(&DashboardView {
            keys: &keys,
            ..view()
        });
        assert!(html.contains("dash-endpoint-pill"));
        assert!(html.contains("fleet-strip"));
        assert!(html.contains("dash-tabs"));
        assert!(html.contains("dash-live-ping-btn"));
        assert!(
            html.contains(&format!("Bearer {}", mask_key_short(raw_key))),
            "visible curl snippet should mask the bearer token"
        );
        assert!(
            !html.contains(&format!("<code>curl https://api.modelrelay.io/v1/models \\\n  -H &quot;Authorization: Bearer {raw_key}&quot;</code>")),
            "visible curl code block must not display raw key in plain text"
        );
        assert!(
            !html.contains(&format!("<code>ANTHROPIC_BASE_URL=https://api.modelrelay.io \\\n  ANTHROPIC_AUTH_TOKEN={raw_key}")),
            "visible Claude Code block must not display raw key in plain text"
        );
        assert!(
            html.contains(&format!("api_key=&quot;{}&quot;", mask_key_short(raw_key))),
            "visible OpenAI SDK snippet should mask the key"
        );
    }
}
