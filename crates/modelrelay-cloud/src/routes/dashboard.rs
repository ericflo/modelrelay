use std::fmt::Write;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::{Form, Json};
use modelrelay_protocol::admin_api::{
    ApiKeyMetadata, RoutingStateResponse, UpdateRoutingConfigRequest,
};
use modelrelay_web::templates::{AppNotice, AppShell, AppView, app_shell};
use tower_sessions::Session;

use crate::state::CloudState;

use super::{OptionalSession, accounts, csrf, notice};

mod pages;

use pages::{BillingView, DashboardView, dashboard_css, dashboard_shared_js, dashboard_views};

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

// ─── GET /dashboard and its sections ────────────────────────────────────────

/// GET /dashboard, /dashboard/models, /dashboard/spend, … — the signed-in
/// account's relay. Each section has an address of its own and they are all
/// one document, so the address says which is showing and moving between
/// them loads nothing again. Every account gets the same pages. An
/// administrator's also has the accounts.
#[allow(clippy::too_many_lines)]
pub async fn page(uri: Uri, session: Session, State(state): State<Arc<CloudState>>) -> Response {
    let wanted = AppView::from_path(uri.path()).unwrap_or(AppView::Overview);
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

    let accounts_panel = if user.is_admin {
        Some(accounts::accounts_panel_html(pool, user_id, state.billing(), &csrf_field).await)
    } else {
        None
    };
    let password_panel = accounts::password_panel_html(user.has_password, &csrf_field);

    let views = dashboard_views(&DashboardView {
        relay_url: &state.public_relay_url,
        entitled,
        keys: &keys,
        other_keys: &other_keys,
        billing,
        csrf_field: &csrf_field,
        email: &user.email,
        account_id: user_id,
        is_admin: user.is_admin,
        password_panel_html: &password_panel,
        accounts_panel_html: accounts_panel.as_deref(),
    });
    // A section this account does not have leads to the one every account
    // has.
    if !views.iter().any(|(view, _)| *view == wanted) {
        return Redirect::to(AppView::Overview.path()).into_response();
    }

    // What the form that led here did, said once.
    let said = notice::take(&session).await;
    Html(app_shell(&AppShell {
        active: wanted,
        email: &user.email,
        is_admin: user.is_admin,
        relay_url: &state.public_relay_url,
        csrf_token: &csrf_token,
        fleet_base: FLEET_PROXY_BASE,
        views: &views,
        // What the navigation counts, wherever the account is: its machines,
        // its models (on its own machines and virtual), what renting costs
        // now, and whether a cloud has refused its key.
        always: if entitled {
            &["workers", "routing", "models", "spend", "creds"]
        } else {
            &[]
        },
        notice: said.as_ref().map(|said| AppNotice {
            text: &said.text,
            error: said.error,
        }),
        head: dashboard_css(),
        scripts: dashboard_shared_js(),
    }))
    .into_response()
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

    let return_url = format!(
        "{}{}",
        state.public_site_url.trim_end_matches('/'),
        AppView::Settings.path()
    );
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

    let keys = AppView::Keys.path();
    let name = accounts::key_name(form.name.as_deref());
    match accounts::make_key(&state, pool, user_id, &name).await {
        Ok(key_id) => {
            tracing::info!(key_id = %key_id, account = %user_id, "API key made");
            let said = format!("Made the key \u{201c}{name}\u{201d}.");
            notice::done(&session, keys, &said).await
        }
        Err(e) => {
            tracing::error!("keys_generate error: {e}");
            notice::failed(
                &session,
                keys,
                "Could not make an API key: the relay may be unreachable. Please try again.",
            )
            .await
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

    let keys = AppView::Keys.path();
    let key_row: Option<(String, String)> = sqlx::query_as(
        "SELECT key_id, name FROM api_keys WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
    )
    .bind(key_uuid)
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    let Some((key_id, name)) = key_row else {
        return notice::failed(&session, keys, "That key is already revoked.").await;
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
            return notice::failed(
                &session,
                keys,
                "The relay could not revoke the key, so it still works. Please try again.",
            )
            .await;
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
        return notice::failed(
            &session,
            keys,
            "Could not revoke the key. Please try again.",
        )
        .await;
    }

    tracing::info!(key_id = %key_id, account = %user_id, "API key revoked");
    let said =
        format!("Revoked the key \u{201c}{name}\u{201d}. Anything using it has stopped working.");
    notice::done(&session, keys, &said).await
}

/// `POST /dashboard/keys/relay/{key_id}/revoke` — revoke a key the relay has
/// for the signed-in account that was not made on this dashboard, such as
/// one from before the relay had accounts.
pub async fn relay_key_revoke(
    session: Session,
    State(state): State<Arc<CloudState>>,
    Path(key_id): Path<String>,
) -> Response {
    let user_id = match require_user(&session).await {
        Ok(id) => id,
        Err(r) => return r.into_response(),
    };
    let keys = AppView::Keys.path();
    let refuse = |why: &'static str| notice::failed(&session, keys, why);
    let (Some(internal_url), Some(internal_secret)) = (&state.internal_url, &state.internal_secret)
    else {
        return refuse("This dashboard is not connected to the relay, so the key was not revoked.")
            .await;
    };

    // Only a key the relay says is in this account.
    let listed = match accounts::relay_keys(&state, user_id).await {
        Ok(listed) => listed,
        Err(e) => {
            tracing::error!("relay_key_revoke list error: {e}");
            return refuse("Could not reach the relay, so the key still works. Please try again.")
                .await;
        }
    };
    let Some(key) = listed.iter().find(|key| key.id == key_id) else {
        return refuse("That key is already revoked.").await;
    };

    if let Err(e) =
        super::webhook::revoke_api_key(&state.http_client, internal_url, internal_secret, &key_id)
            .await
    {
        tracing::error!(key_id = %key_id, error = %e, "relay_key_revoke server call failed");
        return refuse("The relay could not revoke the key, so it still works. Please try again.")
            .await;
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
    let said = format!(
        "Revoked the key \u{201c}{}\u{201d}. Anything using it has stopped working.",
        key.name
    );
    notice::done(&session, keys, &said).await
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
                relay_unreachable(serde_json::json!({"workers": []}))
            }
        },
        Ok(resp) => {
            let status = resp.status();
            tracing::warn!("workers proxy upstream error: {status}");
            relay_unreachable(serde_json::json!({"workers": []}))
        }
        Err(e) => {
            tracing::error!("workers proxy request error: {e}");
            relay_unreachable(serde_json::json!({"workers": []}))
        }
    }
}

/// The answer when the relay could not be asked: a failure, with the empty
/// shape the page expects beside it. Answering 200 with nothing in it would
/// tell an account with ten machines that it has none.
fn relay_unreachable(mut empty: serde_json::Value) -> Response {
    if let Some(body) = empty.as_object_mut() {
        body.insert(
            "error".to_string(),
            serde_json::Value::String("The relay is not answering.".to_string()),
        );
    }
    (StatusCode::BAD_GATEWAY, axum::Json(empty)).into_response()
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
                relay_unreachable(empty_stats())
            }
        },
        Ok(resp) => {
            let status = resp.status();
            tracing::warn!("stats proxy upstream error: {status}");
            relay_unreachable(empty_stats())
        }
        Err(e) => {
            tracing::error!("stats proxy request error: {e}");
            relay_unreachable(empty_stats())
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
const FLEET_QUERY_KEYS: [&str; 8] = [
    "include_ended",
    "limit",
    "reason",
    "before_id",
    "trigger",
    "only_tools",
    "q",
    "include_briefing",
];

/// The parts of the relay's fleet API an account reaches through the
/// dashboard, by the path's first segments. What moves things between
/// accounts (`fleet/transfer`) is the relay operator's alone.
const FLEET_PATHS: [&str; 14] = [
    "virtual-models",
    "fleet/credentials",
    "fleet/settings",
    "fleet/instances",
    "fleet/leases",
    "fleet/events",
    "fleet/spend",
    "fleet/offers",
    "fleet/models/clear-hold",
    "workload/snapshot",
    "workload/agent/status",
    "workload/agent/history",
    "workload/agent/trigger",
    "workload/agent/compact",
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

/// Minimal HTML entity escaping for untrusted strings.
fn html_escape(s: &str) -> String {
    modelrelay_web::templates::html_escape(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A relay that cannot be asked is a failure the page can tell from an
    /// account with no machines: not a 200 with an empty list.
    #[tokio::test]
    async fn an_unreachable_relay_is_an_error_not_an_empty_answer() {
        let response = relay_unreachable(serde_json::json!({"workers": []}));
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["workers"], serde_json::json!([]));
        assert_eq!(body["error"], "The relay is not answering.");
    }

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
            "fleet/instances/abc/drain",
            "fleet/instances/abc/reallocate",
            "fleet/instances/abc/standby",
            "fleet/leases",
            "fleet/leases/session-1",
            "fleet/events",
            "fleet/spend",
            "fleet/offers",
            "fleet/models/clear-hold",
            "workload/snapshot",
            "workload/agent/status",
            "workload/agent/history",
            "workload/agent/history/42",
            "workload/agent/trigger",
            "workload/agent/compact",
        ] {
            assert!(url(path, None).is_some(), "{path}");
        }
        // Moving things between accounts is the relay operator's, and the
        // rest of what the relay keeps for the dashboard is out of reach.
        for path in [
            "fleet/transfer",
            "fleet",
            "fleet/settingsx",
            "workload/agent/report",
            "workload/events",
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
}
