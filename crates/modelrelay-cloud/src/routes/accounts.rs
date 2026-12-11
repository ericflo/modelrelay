//! Accounts: making one, what one may do, and what an administrator decides
//! about the others.
//!
//! Every account is the same kind of thing. It signs in, holds API keys, and
//! with a key connects its own workers and serves its own models; it sees
//! nothing of any other account. One flag sets some accounts apart: an
//! administrator also decides who else has an account.

use std::fmt::Write;
use std::sync::Arc;

use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use modelrelay_protocol::admin_api::{
    AccountTransferRequest, AccountTransferResponse, AccountsResponse, AdminKeysResponse,
    ApiKeyMetadata, BEFORE_ACCOUNTS,
};
use modelrelay_web::templates::html_escape;
use serde::Deserialize;
use sqlx::PgPool;
use tower_sessions::Session;
use uuid::Uuid;

use crate::state::CloudState;

use super::{OptionalSession, auth, csrf, webhook};

/// The fewest characters a password may have.
const MIN_PASSWORD_CHARS: usize = 8;
/// The most bytes a password may have: hashing one is work, and nobody
/// types more.
const MAX_PASSWORD_BYTES: usize = 1024;
/// The longest email address there is.
const MAX_EMAIL_BYTES: usize = 254;
/// The longest name an API key may be given.
const MAX_KEY_NAME_CHARS: usize = 64;
/// How many accounts the administrators' list shows.
const ACCOUNTS_LISTED: i64 = 500;

/// Held, for the length of a transaction, by whatever makes an account or
/// changes who is an administrator. Accounts are made one at a time, so
/// exactly one can be the first, and administrators are removed one at a
/// time, so one always remains.
const ACCOUNTS_LOCK: i64 = 0x6d72_6163_6374;

// ─── Whether an account can be made ─────────────────────────────────────────

/// Whether an account can be made on `/signup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Registration {
    /// Nobody has an account yet. Whoever makes the first is its
    /// administrator.
    First,
    /// An administrator opened registration to anyone.
    Open,
    /// Accounts are made by an administrator.
    Closed,
}

const fn registration_of(accounts: i64, open: bool) -> Registration {
    if accounts == 0 {
        Registration::First
    } else if open {
        Registration::Open
    } else {
        Registration::Closed
    }
}

pub(super) async fn registration(pool: &PgPool) -> Result<Registration, sqlx::Error> {
    let (accounts, open): (i64, bool) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM users), \
                EXISTS(SELECT 1 FROM site_settings WHERE name = 'registration' AND value = 'open')",
    )
    .fetch_one(pool)
    .await?;
    Ok(registration_of(accounts, open))
}

// ─── What an account may do ─────────────────────────────────────────────────

/// Whether an account may use the relay: hold API keys, and with them
/// connect workers, serve models and send requests.
///
/// Where nothing is charged, every account may. Where subscriptions are
/// sold, an account may while it has an active one, and an administrator
/// always may.
///
/// An account that was removed may not, whatever is still signed in as it.
pub(super) async fn may_use_relay(state: &CloudState, pool: &PgPool, user_id: Uuid) -> bool {
    let query = if state.billing() {
        "SELECT EXISTS(SELECT 1 FROM users WHERE id = $1 AND is_admin) \
             OR EXISTS(SELECT 1 FROM subscriptions WHERE user_id = $1 AND status = 'active')"
    } else {
        "SELECT EXISTS(SELECT 1 FROM users WHERE id = $1)"
    };
    sqlx::query_scalar::<_, bool>(query)
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap_or(false)
}

/// Revokes every API key of an account that may no longer use the relay, as
/// when its subscription ended. An account that still may keeps its keys.
///
/// # Errors
///
/// Returns the first failure. Keys already revoked stay revoked, and the
/// next call takes up the rest.
pub(super) async fn revoke_keys_unless_entitled(
    state: &CloudState,
    pool: &PgPool,
    user_id: Uuid,
) -> Result<usize, String> {
    if may_use_relay(state, pool, user_id).await {
        return Ok(0);
    }
    let keys: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id, key_id FROM api_keys WHERE user_id = $1 AND revoked_at IS NULL")
            .bind(user_id)
            .fetch_all(pool)
            .await
            .map_err(|e| format!("api key query error: {e}"))?;
    let mut revoked = 0;
    for (row_id, key_id) in keys {
        if let (Some(url), Some(secret)) = (&state.internal_url, &state.internal_secret) {
            webhook::revoke_api_key(&state.http_client, url, secret, &key_id).await?;
        } else {
            tracing::warn!("relay connection not configured — cannot revoke API key {key_id}");
        }
        sqlx::query("UPDATE api_keys SET revoked_at = now() WHERE id = $1")
            .bind(row_id)
            .execute(pool)
            .await
            .map_err(|e| format!("api key revoke error: {e}"))?;
        revoked += 1;
    }
    Ok(revoked)
}

// ─── API keys ───────────────────────────────────────────────────────────────

/// The name a new API key gets: what was asked for, or the time it was made.
pub(super) fn key_name(asked: Option<&str>) -> String {
    let asked: String = asked
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let asked = asked.trim();
    if asked.is_empty() {
        return format!("key-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S"));
    }
    asked.chars().take(MAX_KEY_NAME_CHARS).collect()
}

/// Makes an API key in an account, on the relay and in the list the
/// dashboard shows. A key the dashboard could not list is revoked again.
///
/// # Errors
///
/// Returns why no key was made.
pub(super) async fn make_key(
    state: &CloudState,
    pool: &PgPool,
    user_id: Uuid,
    name: &str,
) -> Result<String, String> {
    let (Some(url), Some(secret)) = (&state.internal_url, &state.internal_secret) else {
        return Err("this dashboard is not connected to the relay".to_string());
    };
    let (key_id, raw_key) = webhook::provision_api_key(
        &state.http_client,
        url,
        secret,
        name,
        &webhook::account_id(user_id),
    )
    .await?;
    if let Err(e) =
        sqlx::query("INSERT INTO api_keys (user_id, key_id, raw_key, name) VALUES ($1, $2, $3, $4)")
            .bind(user_id)
            .bind(&key_id)
            .bind(&raw_key)
            .bind(name)
            .execute(pool)
            .await
    {
        if let Err(revoke_err) =
            webhook::revoke_api_key(&state.http_client, url, secret, &key_id).await
        {
            tracing::error!(
                key_id = %key_id,
                error = %revoke_err,
                "could not revoke an API key the dashboard failed to list"
            );
        }
        return Err(format!("could not save the API key: {e}"));
    }
    Ok(key_id)
}

/// The API keys the relay has for an account, whether or not the dashboard
/// made them.
///
/// # Errors
///
/// Returns why the relay could not be asked.
pub(super) async fn relay_keys(
    state: &CloudState,
    user_id: Uuid,
) -> Result<Vec<ApiKeyMetadata>, String> {
    let (Some(url), Some(secret)) = (&state.internal_url, &state.internal_secret) else {
        return Err("this dashboard is not connected to the relay".to_string());
    };
    let resp = state
        .http_client
        .get(format!(
            "{}/admin/keys?account_id={}",
            url.trim_end_matches('/'),
            webhook::account_id(user_id)
        ))
        .bearer_auth(secret)
        .timeout(std::time::Duration::from_secs(4))
        .send()
        .await
        .map_err(|e| format!("relay request error: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("relay returned {}", resp.status()));
    }
    let listed: AdminKeysResponse = resp
        .json()
        .await
        .map_err(|e| format!("relay response parse error: {e}"))?;
    let account = webhook::account_id(user_id);
    // A relay from before this call took `account_id` lists every key.
    Ok(listed
        .keys
        .into_iter()
        .filter(|key| key.account_id == account && !key.revoked)
        .collect())
}

// ─── Making an account ──────────────────────────────────────────────────────

/// An address as accounts are known by: trimmed and in lower case. `None`
/// when it is not an email address.
pub(super) fn normalized_email(raw: &str) -> Option<String> {
    let email = raw.trim().to_lowercase();
    let (local, domain) = email.split_once('@')?;
    let well_formed = !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && email.len() <= MAX_EMAIL_BYTES
        && !email.chars().any(|c| c.is_whitespace() || c.is_control());
    well_formed.then_some(email)
}

/// What is wrong with a password someone chose, if anything.
pub(super) fn password_problem(password: &str) -> Option<&'static str> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        Some("Choose a password of at least 8 characters.")
    } else if password.len() > MAX_PASSWORD_BYTES {
        Some("That password is too long.")
    } else {
        None
    }
}

/// Who is making an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MadeBy {
    /// Its owner, on `/signup`: only while registration allows it.
    Registration,
    /// An administrator, who also says whether it is one.
    Administrator { admin: bool },
}

#[derive(Debug)]
pub(super) struct NewAccount {
    pub id: Uuid,
    /// Whether it is the first account there is.
    pub first: bool,
}

#[derive(Debug)]
pub(super) enum CreateError {
    /// Registration is closed.
    Closed,
    /// The address already has an account.
    Taken,
    Database(sqlx::Error),
}

impl From<sqlx::Error> for CreateError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

/// Makes an account. The first one there is becomes an administrator and
/// is named as the account that takes over what the relay kept before it
/// had accounts.
pub(super) async fn create_account(
    state: &CloudState,
    pool: &PgPool,
    email: &str,
    password_hash: &str,
    made_by: MadeBy,
) -> Result<NewAccount, CreateError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ACCOUNTS_LOCK)
        .execute(&mut *tx)
        .await?;
    let (accounts, open): (i64, bool) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM users), \
                EXISTS(SELECT 1 FROM site_settings WHERE name = 'registration' AND value = 'open')",
    )
    .fetch_one(&mut *tx)
    .await?;
    let first = accounts == 0;
    if made_by == MadeBy::Registration && registration_of(accounts, open) == Registration::Closed {
        return Err(CreateError::Closed);
    }
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE lower(email) = $1)")
            .bind(email)
            .fetch_one(&mut *tx)
            .await?;
    if taken {
        return Err(CreateError::Taken);
    }
    let is_admin = first
        || made_by == MadeBy::Administrator { admin: true }
        || state.admin_emails.iter().any(|listed| listed == email);
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, password_hash, is_admin) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(email)
    .bind(password_hash)
    .bind(is_admin)
    .fetch_one(&mut *tx)
    .await?;
    if first {
        sqlx::query(
            "INSERT INTO site_settings (name, value) VALUES ('before_accounts_heir', $1) \
             ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
        )
        .bind(webhook::account_id(id))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    tracing::info!(account = %id, first, is_admin, "account made");
    Ok(NewAccount { id, first })
}

/// Gives a new account its first API key when it may hold one, so there is
/// something to connect a machine with straight away. Failing is not the
/// end of anything: the dashboard makes keys too.
async fn give_first_key(state: &CloudState, pool: &PgPool, user_id: Uuid) {
    if !may_use_relay(state, pool, user_id).await {
        return;
    }
    if let Err(error) = make_key(state, pool, user_id, "default").await {
        tracing::warn!(account = %user_id, error, "could not make a new account's first API key");
    }
}

// ─── What the relay kept before it had accounts ─────────────────────────────

/// The accounts on the relay that hold what it kept before it had accounts.
///
/// There are two kinds. A relay with no accounts kept things for itself,
/// and the upgrade put those in the account [`BEFORE_ACCOUNTS`]. Older
/// releases kept what each API key registered under the key's own ID, and
/// the upgrade made each such key the one key of an account with that ID.
/// An account the dashboard made is named by its user's ID, which is never
/// the ID of a key, so none of those is ever one of these.
fn accounts_from_before(listed: &AccountsResponse, heir: &str) -> Vec<String> {
    let mut from = vec![BEFORE_ACCOUNTS.to_string()];
    from.extend(
        listed
            .accounts
            .iter()
            .filter(|account| account.account_id != BEFORE_ACCOUNTS && account.account_id != heir)
            .filter(|account| account.keys.iter().any(|key| key.id == account.account_id))
            .map(|account| account.account_id.clone()),
    );
    from
}

/// Has the first account take over what the relay kept before it had
/// accounts: API keys, routing settings, virtual models, cloud keys and
/// limits. Returns whether anything was waiting to be handed over.
///
/// # Errors
///
/// Returns why not. What is waiting stays waiting, and what was already
/// handed over stays with the account: handing over again moves nothing.
pub async fn take_over_what_the_relay_held(state: &CloudState) -> Result<bool, String> {
    let Some(pool) = &state.db else {
        return Ok(false);
    };
    let heir: Option<String> =
        sqlx::query_scalar("SELECT value FROM site_settings WHERE name = 'before_accounts_heir'")
            .fetch_optional(pool)
            .await
            .map_err(|e| format!("settings query error: {e}"))?;
    let Some(heir) = heir else {
        return Ok(false);
    };
    let (Some(url), Some(secret)) = (&state.internal_url, &state.internal_secret) else {
        return Err("this dashboard is not connected to the relay".to_string());
    };
    let url = url.trim_end_matches('/');

    let resp = state
        .http_client
        .get(format!("{url}/admin/accounts"))
        .bearer_auth(secret)
        .send()
        .await
        .map_err(|e| format!("relay request error: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("relay returned {}", resp.status()));
    }
    let listed: AccountsResponse = resp
        .json()
        .await
        .map_err(|e| format!("relay response parse error: {e}"))?;

    let (mut keys, mut models, mut routing) = (0, 0, false);
    for from in accounts_from_before(&listed, &heir) {
        let resp = state
            .http_client
            .post(format!("{url}/admin/accounts/transfer"))
            .bearer_auth(secret)
            .json(&AccountTransferRequest {
                from_account_id: from,
                to_account_id: heir.clone(),
            })
            .send()
            .await
            .map_err(|e| format!("relay request error: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("relay returned {status}: {body}"));
        }
        let moved: AccountTransferResponse = resp
            .json()
            .await
            .map_err(|e| format!("relay response parse error: {e}"))?;
        keys += moved.keys_moved.len();
        models += moved
            .fleet
            .as_ref()
            .map_or(0, |fleet| fleet.models_moved.len());
        routing |= moved.routing_moved;
    }

    sqlx::query("DELETE FROM site_settings WHERE name = 'before_accounts_heir' AND value = $1")
        .bind(&heir)
        .execute(pool)
        .await
        .map_err(|e| format!("settings update error: {e}"))?;
    tracing::info!(
        account = %heir,
        keys,
        routing,
        models,
        "the first account took over what the relay kept before it had accounts"
    );
    Ok(true)
}

/// Keeps trying [`take_over_what_the_relay_held`] until the relay has
/// answered. With nothing waiting, that is at once.
pub fn hand_the_first_account_what_the_relay_held(state: Arc<CloudState>) {
    tokio::spawn(async move {
        let mut wait = std::time::Duration::from_secs(2);
        loop {
            match take_over_what_the_relay_held(&state).await {
                Ok(_) => break,
                Err(error) => {
                    tracing::warn!(
                        error,
                        retry_in_secs = wait.as_secs(),
                        "the first account could not yet take over what the relay kept before it had accounts"
                    );
                }
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(std::time::Duration::from_mins(5));
        }
    });
}

// ─── GET / POST /signup ─────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct SignupForm {
    email: String,
    password: String,
    #[allow(dead_code)]
    _csrf: Option<String>,
}

fn signup_shell(body: &str) -> Html<String> {
    Html(modelrelay_web::templates::page_shell(
        "Create Account",
        "/signup",
        body,
        false,
    ))
}

fn signup_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        signup_shell(
            "<div class=\"card\"><h2>Not available right now</h2>\
             <p>Accounts cannot be made at the moment. Please try again shortly.</p></div>",
        ),
    )
        .into_response()
}

fn signup_closed(billing: bool) -> Response {
    let how = if billing {
        "New accounts are made by subscribing on the <a href=\"/pricing\">pricing page</a>."
    } else {
        "Accounts here are made by an administrator. Ask yours for one."
    };
    let body = format!(
        r#"<div style="display:flex;flex-direction:column;align-items:center;justify-content:center;min-height:55vh;text-align:center;padding:2rem">
<h1 style="font-size:2.6rem;font-weight:800;color:var(--accent-bright);line-height:1.1;margin:0">Registration is closed</h1>
<p style="color:var(--text-secondary);max-width:34rem;margin:1.25rem 0 2rem">{how}</p>
<div style="display:flex;gap:12px;flex-wrap:wrap;justify-content:center;">
  <a href="/login" class="btn">Log In</a>
</div>
</div>"#
    );
    (StatusCode::FORBIDDEN, signup_shell(&body)).into_response()
}

fn signup_form_html(first: bool, error: Option<&str>, email: &str, csrf_field: &str) -> String {
    let error_html = error
        .map(|e| format!("<div class=\"error-msg\">{}</div>", html_escape(e)))
        .unwrap_or_default();
    let email = html_escape(email);
    let (headline, sub, heading) = if first {
        (
            "Set up this relay.",
            "Nobody has an account here yet. The first account administers the relay: it decides who else gets an account.",
            "Create the first account",
        )
    } else {
        (
            "Create your account.",
            "An account has its own API keys, its own connected machines and its own models. Nothing in it is shared with any other account.",
            "Create an account",
        )
    };
    // With no account yet there is nobody to sign in as.
    let switch = if first {
        ""
    } else {
        r#"<p class="auth-switch">Already have an account? <a href="/login">Log in</a></p>"#
    };
    format!(
        r#"<div class="auth-split">
  <div class="auth-value">
    <h1 class="auth-value-headline">{headline}</h1>
    <p class="auth-value-sub">{sub}</p>
  </div>
  <div class="auth-form-panel">
    <div class="auth-form-inner">
      <h2>{heading}</h2>
      {error_html}
      <form method="POST" action="/signup" class="auth-form" id="signup-form">
        {csrf_field}
        <div class="form-group">
          <label for="email">Email</label>
          <input type="email" id="email" name="email" required placeholder="you@example.com" value="{email}" autocomplete="username" autofocus>
        </div>
        <div class="form-group">
          <label for="password">Password</label>
          <input type="password" id="password" name="password" required minlength="{MIN_PASSWORD_CHARS}" placeholder="At least {MIN_PASSWORD_CHARS} characters" autocomplete="new-password">
        </div>
        <button type="submit" class="btn auth-submit">Create Account</button>
      </form>
      {switch}
    </div>
  </div>
</div>"#
    )
}

/// GET /signup — the form for making an account, while one can be made.
pub async fn signup_page(
    OptionalSession(session): OptionalSession,
    State(state): State<Arc<CloudState>>,
) -> Response {
    let (Some(session), Some(pool)) = (session, state.db.as_ref()) else {
        return signup_unavailable();
    };
    if let Ok(Some(_)) = session.get::<String>("user_id").await {
        return Redirect::to("/dashboard").into_response();
    }
    match registration(pool).await {
        Ok(Registration::Closed) => signup_closed(state.billing()),
        Ok(open) => {
            let csrf_field = csrf::hidden_field(&session).await;
            signup_shell(&signup_form_html(
                open == Registration::First,
                None,
                "",
                &csrf_field,
            ))
            .into_response()
        }
        Err(e) => {
            tracing::error!("signup registration query error: {e}");
            signup_unavailable()
        }
    }
}

/// POST /signup — make an account and sign it in.
pub async fn signup_submit(
    headers: HeaderMap,
    OptionalSession(session): OptionalSession,
    State(state): State<Arc<CloudState>>,
    Form(form): Form<SignupForm>,
) -> Response {
    let (Some(session), Some(pool)) = (session, state.db.as_ref()) else {
        return signup_unavailable();
    };
    // Making accounts counts against the same per-address limit as signing
    // in, so neither can be tried without end.
    let ip = auth::client_ip(&headers);
    if state.rate_limiter.is_limited(ip) {
        return auth::rate_limit_response("/signup");
    }
    state.rate_limiter.record_attempt(ip);

    let first = match registration(pool).await {
        Ok(Registration::Closed) => return signup_closed(state.billing()),
        Ok(open) => open == Registration::First,
        Err(e) => {
            tracing::error!("signup registration query error: {e}");
            return signup_unavailable();
        }
    };
    let csrf_field = csrf::hidden_field(&session).await;
    let again = |error: &str, email: &str| {
        signup_shell(&signup_form_html(first, Some(error), email, &csrf_field)).into_response()
    };

    let Some(email) = normalized_email(&form.email) else {
        return again("Enter a valid email address.", form.email.trim());
    };
    if let Some(problem) = password_problem(&form.password) {
        return again(problem, &email);
    }
    let hash = match auth::hash_password(&form.password) {
        Ok(hash) => hash,
        Err(e) => {
            tracing::error!("signup password hash error: {e}");
            return signup_unavailable();
        }
    };

    let account = match create_account(&state, pool, &email, &hash, MadeBy::Registration).await {
        Ok(account) => account,
        Err(CreateError::Closed) => return signup_closed(state.billing()),
        Err(CreateError::Taken) => {
            return again("That email already has an account. Log in instead.", &email);
        }
        Err(CreateError::Database(e)) => {
            tracing::error!("signup account insert error: {e}");
            return signup_unavailable();
        }
    };

    if let Err(e) = session.cycle_id().await {
        tracing::warn!("session cycle_id error: {e}");
    }
    if let Err(e) = session.insert("user_id", account.id.to_string()).await {
        tracing::error!("session insert error: {e}");
    }

    if account.first
        && let Err(error) = take_over_what_the_relay_held(&state).await
    {
        tracing::warn!(
            error,
            "the first account could not yet take over what the relay kept before it had accounts"
        );
        hand_the_first_account_what_the_relay_held(Arc::clone(&state));
    }
    give_first_key(&state, pool, account.id).await;

    Redirect::to("/dashboard").into_response()
}

// ─── What an administrator decides ──────────────────────────────────────────

fn accounts_error(path: &str, message: &str) -> Response {
    let body = format!(
        "<div class=\"card\"><h2>Error</h2><p>{}</p>\
         <p class=\"back-link\"><a href=\"/dashboard\">&larr; Back to dashboard</a></p></div>",
        html_escape(message)
    );
    Html(modelrelay_web::templates::page_shell(
        "Error", path, &body, true,
    ))
    .into_response()
}

/// The signed-in account, when there is one.
async fn signed_in(session: &Session, state: &CloudState) -> Result<(Uuid, PgPool), Box<Response>> {
    let Some(pool) = state.db.clone() else {
        return Err(Box::new(accounts_error(
            "/dashboard",
            "Database not available.",
        )));
    };
    let user_id: Option<Uuid> = session
        .get::<String>("user_id")
        .await
        .unwrap_or(None)
        .and_then(|id| id.parse().ok());
    match user_id {
        Some(user_id) => Ok((user_id, pool)),
        None => Err(Box::new(Redirect::to("/login").into_response())),
    }
}

/// The signed-in account, when it is an administrator.
async fn signed_in_admin(
    session: &Session,
    state: &CloudState,
) -> Result<(Uuid, PgPool), Box<Response>> {
    let (user_id, pool) = signed_in(session, state).await?;
    let is_admin = sqlx::query_scalar::<_, bool>("SELECT is_admin FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten()
        == Some(true);
    if is_admin {
        Ok((user_id, pool))
    } else {
        Err(Box::new(
            (StatusCode::FORBIDDEN, "Forbidden").into_response(),
        ))
    }
}

#[derive(Deserialize)]
pub struct RegistrationForm {
    open: String,
    #[allow(dead_code)]
    _csrf: Option<String>,
}

/// Where an administrator lands after changing something about the accounts.
const ACCOUNTS_PAGE: &str = "/dashboard/accounts";
/// Where an account lands after changing something of its own.
const SETTINGS_PAGE: &str = "/dashboard/settings";

/// POST /dashboard/accounts/registration — open or close `/signup`.
pub async fn registration_set(
    session: Session,
    State(state): State<Arc<CloudState>>,
    Form(form): Form<RegistrationForm>,
) -> Response {
    let (admin, pool) = match signed_in_admin(&session, &state).await {
        Ok(found) => found,
        Err(refusal) => return *refusal,
    };
    let value = if form.open == "true" {
        "open"
    } else {
        "closed"
    };
    if let Err(e) = sqlx::query(
        "INSERT INTO site_settings (name, value) VALUES ('registration', $1) \
         ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
    )
    .bind(value)
    .execute(&pool)
    .await
    {
        tracing::error!("registration setting error: {e}");
        return accounts_error(
            "/dashboard/accounts/registration",
            "Could not save that. Please try again.",
        );
    }
    tracing::info!(by = %admin, registration = value, "registration setting changed");
    Redirect::to(ACCOUNTS_PAGE).into_response()
}

#[derive(Deserialize)]
pub struct CreateAccountForm {
    email: String,
    password: String,
    #[serde(default)]
    admin: Option<String>,
    #[allow(dead_code)]
    _csrf: Option<String>,
}

/// POST /dashboard/accounts/create — an administrator makes an account for
/// someone, with a password to pass on to them.
pub async fn account_create(
    session: Session,
    State(state): State<Arc<CloudState>>,
    Form(form): Form<CreateAccountForm>,
) -> Response {
    const PATH: &str = "/dashboard/accounts/create";
    let (admin, pool) = match signed_in_admin(&session, &state).await {
        Ok(found) => found,
        Err(refusal) => return *refusal,
    };
    let Some(email) = normalized_email(&form.email) else {
        return accounts_error(PATH, "Enter a valid email address.");
    };
    if let Some(problem) = password_problem(&form.password) {
        return accounts_error(PATH, problem);
    }
    let hash = match auth::hash_password(&form.password) {
        Ok(hash) => hash,
        Err(e) => {
            tracing::error!("account create password hash error: {e}");
            return accounts_error(PATH, "Could not make the account. Please try again.");
        }
    };
    let made_by = MadeBy::Administrator {
        admin: form.admin.is_some(),
    };
    match create_account(&state, &pool, &email, &hash, made_by).await {
        Ok(account) => {
            tracing::info!(by = %admin, account = %account.id, "an administrator made an account");
            give_first_key(&state, &pool, account.id).await;
            Redirect::to(ACCOUNTS_PAGE).into_response()
        }
        Err(CreateError::Taken) => accounts_error(PATH, "That email already has an account."),
        Err(CreateError::Closed) => accounts_error(PATH, "Registration is closed."),
        Err(CreateError::Database(e)) => {
            tracing::error!("account create insert error: {e}");
            accounts_error(PATH, "Could not make the account. Please try again.")
        }
    }
}

#[derive(Deserialize)]
pub struct AdminFlagForm {
    admin: String,
    #[allow(dead_code)]
    _csrf: Option<String>,
}

/// POST /dashboard/accounts/{id}/admin — make an account an administrator,
/// or stop it being one. One administrator always remains.
pub async fn account_admin_set(
    session: Session,
    State(state): State<Arc<CloudState>>,
    Path(account): Path<Uuid>,
    Form(form): Form<AdminFlagForm>,
) -> Response {
    let path = format!("/dashboard/accounts/{account}/admin");
    let (admin, pool) = match signed_in_admin(&session, &state).await {
        Ok(found) => found,
        Err(refusal) => return *refusal,
    };
    let make_admin = form.admin == "true";
    let changed: Result<bool, sqlx::Error> = async {
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(ACCOUNTS_LOCK)
            .execute(&mut *tx)
            .await?;
        let rows = if make_admin {
            sqlx::query("UPDATE users SET is_admin = true WHERE id = $1")
                .bind(account)
                .execute(&mut *tx)
                .await?
                .rows_affected()
        } else {
            sqlx::query(
                "UPDATE users SET is_admin = false WHERE id = $1 \
                 AND EXISTS(SELECT 1 FROM users WHERE is_admin AND id <> $1)",
            )
            .bind(account)
            .execute(&mut *tx)
            .await?
            .rows_affected()
        };
        tx.commit().await?;
        Ok(rows > 0)
    }
    .await;
    match changed {
        Ok(true) => {
            tracing::info!(by = %admin, account = %account, make_admin, "administrator flag changed");
            if !make_admin
                && let Err(error) = revoke_keys_unless_entitled(&state, &pool, account).await
            {
                tracing::error!(
                    account = %account,
                    error,
                    "could not revoke the API keys of an account that may no longer use the relay"
                );
            }
            Redirect::to(ACCOUNTS_PAGE).into_response()
        }
        Ok(false) => accounts_error(
            &path,
            "Nothing changed: there is no such account, or it is the only administrator, and one always remains.",
        ),
        Err(e) => {
            tracing::error!("administrator flag update error: {e}");
            accounts_error(&path, "Could not save that. Please try again.")
        }
    }
}

/// Revokes, on the relay, every API key the relay has for an account,
/// whether or not the dashboard made it.
async fn revoke_every_key(state: &CloudState, account: Uuid) -> Result<usize, String> {
    let (Some(url), Some(secret)) = (&state.internal_url, &state.internal_secret) else {
        return Err("this dashboard is not connected to the relay".to_string());
    };
    let keys = relay_keys(state, account).await?;
    for key in &keys {
        webhook::revoke_api_key(&state.http_client, url, secret, &key.id).await?;
    }
    Ok(keys.len())
}

/// POST /dashboard/accounts/{id}/remove — an administrator removes an
/// account. Its API keys stop working, so nothing can connect a machine to
/// it or ask for its models, and nobody can sign in to it.
pub async fn account_remove(
    session: Session,
    State(state): State<Arc<CloudState>>,
    Path(account): Path<Uuid>,
) -> Response {
    let path = format!("/dashboard/accounts/{account}/remove");
    let (admin, pool) = match signed_in_admin(&session, &state).await {
        Ok(found) => found,
        Err(refusal) => return *refusal,
    };
    // Which also keeps one administrator: the one doing this.
    if account == admin {
        return accounts_error(&path, "You cannot remove the account you are signed in to.");
    }
    let paying = state.billing()
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM subscriptions WHERE user_id = $1 AND status = 'active')",
        )
        .bind(account)
        .fetch_one(&pool)
        .await
        .unwrap_or(true);
    if paying {
        return accounts_error(
            &path,
            "This account has an active subscription, which removing it would not end. Cancel the subscription first.",
        );
    }

    // The keys go first. Were the account to go first and the relay then
    // not answer, its keys would work on with nothing left to revoke them by.
    let revoked = match revoke_every_key(&state, account).await {
        Ok(revoked) => revoked,
        Err(error) => {
            tracing::error!(account = %account, error, "could not revoke the API keys of an account being removed");
            return accounts_error(
                &path,
                "The relay could not revoke this account's API keys, so the account was not removed. Please try again.",
            );
        }
    };
    let removed = sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(account)
        .execute(&pool)
        .await
        .map(|done| done.rows_affected() > 0);
    match removed {
        Ok(true) => {
            // A key made while this was under way was made before the
            // account went, and none can be made after.
            if let Err(error) = revoke_every_key(&state, account).await {
                tracing::error!(account = %account, error, "could not look again for API keys of a removed account");
            }
            tracing::info!(by = %admin, account = %account, revoked, "an administrator removed an account");
            Redirect::to(ACCOUNTS_PAGE).into_response()
        }
        Ok(false) => accounts_error(&path, "There is no such account."),
        Err(e) => {
            tracing::error!("account delete error: {e}");
            accounts_error(&path, "Could not remove the account. Please try again.")
        }
    }
}

#[derive(Deserialize)]
pub struct SetPasswordForm {
    password: String,
    #[allow(dead_code)]
    _csrf: Option<String>,
}

/// POST /dashboard/accounts/{id}/password — an administrator gives an
/// account a new password, for someone who lost theirs.
pub async fn account_password_set(
    session: Session,
    State(state): State<Arc<CloudState>>,
    Path(account): Path<Uuid>,
    Form(form): Form<SetPasswordForm>,
) -> Response {
    let path = format!("/dashboard/accounts/{account}/password");
    let (admin, pool) = match signed_in_admin(&session, &state).await {
        Ok(found) => found,
        Err(refusal) => return *refusal,
    };
    if let Some(problem) = password_problem(&form.password) {
        return accounts_error(&path, problem);
    }
    match store_password(&pool, account, &form.password).await {
        Ok(true) => {
            tracing::info!(by = %admin, account = %account, "an administrator set an account's password");
            Redirect::to(ACCOUNTS_PAGE).into_response()
        }
        Ok(false) => accounts_error(&path, "There is no such account."),
        Err(e) => {
            tracing::error!("password update error: {e}");
            accounts_error(&path, "Could not save the password. Please try again.")
        }
    }
}

#[derive(Deserialize)]
pub struct ChangePasswordForm {
    #[serde(default)]
    current: String,
    password: String,
    #[allow(dead_code)]
    _csrf: Option<String>,
}

/// POST /dashboard/password — the signed-in account changes its own
/// password. It gives the one it has, unless it has none yet.
pub async fn password_change(
    session: Session,
    State(state): State<Arc<CloudState>>,
    Form(form): Form<ChangePasswordForm>,
) -> Response {
    const PATH: &str = "/dashboard/password";
    let (user_id, pool) = match signed_in(&session, &state).await {
        Ok(found) => found,
        Err(refusal) => return *refusal,
    };
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    let Some(stored) = stored else {
        return Redirect::to("/login").into_response();
    };
    if let Some(stored) = stored
        && !auth::verify_password(&form.current, &stored)
    {
        return accounts_error(PATH, "The current password is not right.");
    }
    if let Some(problem) = password_problem(&form.password) {
        return accounts_error(PATH, problem);
    }
    match store_password(&pool, user_id, &form.password).await {
        Ok(_) => Redirect::to(SETTINGS_PAGE).into_response(),
        Err(e) => {
            tracing::error!("password update error: {e}");
            accounts_error(PATH, "Could not save the password. Please try again.")
        }
    }
}

async fn store_password(pool: &PgPool, account: Uuid, password: &str) -> Result<bool, String> {
    let hash = auth::hash_password(password)?;
    sqlx::query("UPDATE users SET password_hash = $1 WHERE id = $2")
        .bind(hash)
        .bind(account)
        .execute(pool)
        .await
        .map(|done| done.rows_affected() > 0)
        .map_err(|e| e.to_string())
}

// ─── What the dashboard shows of this ───────────────────────────────────────

/// The card every account changes its own password on.
pub(super) fn password_card_html(has_password: bool, csrf_field: &str) -> String {
    let current = if has_password {
        r#"<div class="form-group">
            <label for="acct-current">Current password</label>
            <input type="password" id="acct-current" name="current" required autocomplete="current-password">
          </div>"#
    } else {
        ""
    };
    let (heading, sub) = if has_password {
        (
            "Password",
            "Changing it does not sign out the places you are signed in.",
        )
    } else {
        (
            "Set a password",
            "This account has no password yet. Set one to sign in with your email.",
        )
    };
    format!(
        r#"<div class="dash-surface acct-card">
          <div class="dash-surface-head">
            <div>
              <h2>{heading}</h2>
              <p class="dash-surface-sub">{sub}</p>
            </div>
          </div>
          <form method="POST" action="/dashboard/password" class="acct-form">
            {csrf_field}
            {current}
            <div class="form-group">
              <label for="acct-new">New password</label>
              <input type="password" id="acct-new" name="password" required minlength="{MIN_PASSWORD_CHARS}" placeholder="At least {MIN_PASSWORD_CHARS} characters" autocomplete="new-password">
            </div>
            <button type="submit" class="btn btn-sm">Save password</button>
          </form>
        </div>"#
    )
}

#[derive(sqlx::FromRow)]
struct ListedAccount {
    id: Uuid,
    email: String,
    is_admin: bool,
    created_at: chrono::DateTime<chrono::Utc>,
    keys: i64,
    plan: Option<String>,
}

/// What an administrator sees of the accounts: who has one, and the
/// controls over that. Nothing an account holds on the relay is here.
#[allow(clippy::too_many_lines)]
pub(super) async fn accounts_panel_html(
    pool: &PgPool,
    me: Uuid,
    billing: bool,
    csrf_field: &str,
) -> String {
    let open = matches!(registration(pool).await, Ok(Registration::Open));
    let listed: Vec<ListedAccount> = sqlx::query_as(
        "SELECT u.id, u.email, u.is_admin, u.created_at, \
                (SELECT count(*) FROM api_keys k \
                  WHERE k.user_id = u.id AND k.revoked_at IS NULL) AS keys, \
                (SELECT s.status FROM subscriptions s \
                  WHERE s.user_id = u.id ORDER BY s.updated_at DESC LIMIT 1) AS plan \
         FROM users u ORDER BY u.created_at, u.email LIMIT $1",
    )
    .bind(ACCOUNTS_LISTED)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(pool)
        .await
        .unwrap_or(0);

    let mut out = String::new();
    let (state_badge, state_text, button, next) = if open {
        (
            "<span class=\"badge badge-active\">Open</span>",
            "Anyone who reaches this site can make an account on <code>/signup</code>.",
            "Close registration",
            "false",
        )
    } else {
        (
            "<span class=\"badge\">Closed</span>",
            "Only you and the other administrators make accounts.",
            "Open registration",
            "true",
        )
    };
    let _ = write!(
        out,
        r#"<div class="dash-keys-grid">
        <div class="dash-surface acct-card">
          <div class="dash-surface-head">
            <div>
              <h2>Registration {state_badge}</h2>
              <p class="dash-surface-sub">{state_text}</p>
            </div>
          </div>
          <form method="POST" action="/dashboard/accounts/registration">
            {csrf_field}
            <input type="hidden" name="open" value="{next}">
            <button type="submit" class="btn btn-sm btn-secondary">{button}</button>
          </form>
        </div>
        <div class="dash-surface acct-card">
          <div class="dash-surface-head">
            <div>
              <h2>Make an account</h2>
              <p class="dash-surface-sub">Pass the password on to its owner, who can change it after signing in.</p>
            </div>
          </div>
          <form method="POST" action="/dashboard/accounts/create" class="acct-form">
            {csrf_field}
            <div class="form-group">
              <label for="acct-make-email">Email</label>
              <input type="email" id="acct-make-email" name="email" required placeholder="them@example.com" autocomplete="off">
            </div>
            <div class="form-group">
              <label for="acct-make-password">Password</label>
              <input type="text" id="acct-make-password" name="password" required minlength="{MIN_PASSWORD_CHARS}" placeholder="At least {MIN_PASSWORD_CHARS} characters" autocomplete="off">
            </div>
            <label class="acct-check"><input type="checkbox" name="admin" value="true"> Administrator</label>
            <button type="submit" class="btn btn-sm">Make account</button>
          </form>
        </div>
        </div>"#
    );

    let _ = write!(
        out,
        r#"<div class="dash-surface">
          <div class="dash-surface-head">
            <div>
              <h2>Accounts <span class="dash-count-pill">{total}</span></h2>
              <p class="dash-surface-sub">Each account has its own keys, machines and models, and sees no other account's.</p>
            </div>
          </div>
          <div class="acct-list">"#
    );
    for account in &listed {
        let id = account.id;
        let email = html_escape(&account.email);
        let joined = account.created_at.format("%b %d, %Y");
        let mut badges = String::new();
        if account.is_admin {
            badges.push_str(" <span class=\"badge badge-active\">Admin</span>");
        }
        if id == me {
            badges.push_str(" <span class=\"badge\">You</span>");
        }
        if billing && let Some(plan) = &account.plan {
            let _ = write!(
                badges,
                " <span class=\"badge\">{}</span>",
                html_escape(plan)
            );
        }
        let keys = match account.keys {
            1 => "1 key".to_string(),
            n => format!("{n} keys"),
        };
        let (flag_value, flag_label, flag_class) = if account.is_admin {
            ("false", "Remove admin", "btn btn-sm btn-secondary")
        } else {
            ("true", "Make admin", "btn btn-sm btn-secondary")
        };
        let remove = if id == me {
            String::new()
        } else {
            format!(
                r#"<form method="POST" action="/dashboard/accounts/{id}/remove">
                  {csrf_field}
                  <button type="submit" class="btn btn-sm btn-danger"
                    onclick="return confirm('Remove this account? Its API keys stop working and nobody can sign in to it. This cannot be undone.')">Remove</button>
                </form>"#
            )
        };
        let _ = write!(
            out,
            r#"<div class="acct-row">
              <div class="acct-who">
                <span class="acct-email">{email}{badges}</span>
                <span class="acct-meta">Since {joined} &middot; {keys} &middot; ID <code class="acct-id">{id}</code></span>
              </div>
              <div class="acct-actions">
                <form method="POST" action="/dashboard/accounts/{id}/admin">
                  {csrf_field}
                  <input type="hidden" name="admin" value="{flag_value}">
                  <button type="submit" class="{flag_class}">{flag_label}</button>
                </form>
                <form method="POST" action="/dashboard/accounts/{id}/password" class="acct-inline">
                  {csrf_field}
                  <input type="text" name="password" required minlength="{MIN_PASSWORD_CHARS}" placeholder="New password" autocomplete="off" aria-label="New password for {email}">
                  <button type="submit" class="btn btn-sm btn-secondary">Set password</button>
                </form>
                {remove}
              </div>
            </div>"#
        );
    }
    out.push_str("</div>");
    if total > ACCOUNTS_LISTED {
        let _ = write!(
            out,
            "<p class=\"dash-surface-sub\">Showing the first {ACCOUNTS_LISTED} of {total}.</p>"
        );
    }
    out.push_str("</div>");
    out
}

/// Styles of the account cards and the administrators' list.
pub(super) const fn accounts_css() -> &'static str {
    r"<style>
    .acct-card { align-self: start; }
    .acct-form { max-width: 420px; }
    .acct-form .form-group { margin-bottom: 14px; }
    .acct-form input[type=email], .acct-form input[type=password], .acct-form input[type=text],
    .acct-inline input[type=text] {
      width: 100%; padding: 8px 10px; border-radius: 8px; border: 1px solid var(--border);
      background: var(--bg-elevated, var(--bg)); color: var(--text); font: inherit;
    }
    .acct-form label { display: block; font-size: 0.85rem; color: var(--text-secondary); margin-bottom: 6px; }
    .acct-check { display: flex !important; align-items: center; gap: 8px; margin: 4px 0 14px; }
    .acct-check input { width: auto; }
    .acct-list { display: flex; flex-direction: column; }
    .acct-row {
      display: flex; align-items: center; justify-content: space-between; gap: 16px; flex-wrap: wrap;
      padding: 12px 0; border-top: 1px solid var(--border);
    }
    .acct-row:first-child { border-top: 0; }
    .acct-who { display: flex; flex-direction: column; gap: 4px; min-width: 0; }
    .acct-email { font-weight: 600; overflow-wrap: anywhere; }
    .acct-meta { font-size: 0.82rem; color: var(--text-secondary); }
    .acct-id { font-size: 0.76rem; user-select: all; }
    .acct-actions { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }
    .acct-inline { display: flex; align-items: center; gap: 8px; }
    .acct-inline input[type=text] { width: 170px; }
    </style>"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_account_can_always_be_made_and_later_ones_when_registration_is_open() {
        assert_eq!(registration_of(0, false), Registration::First);
        assert_eq!(registration_of(0, true), Registration::First);
        assert_eq!(registration_of(1, true), Registration::Open);
        assert_eq!(registration_of(1, false), Registration::Closed);
        assert_eq!(registration_of(40, false), Registration::Closed);
    }

    #[test]
    fn the_first_account_takes_over_only_what_is_from_before_accounts() {
        use modelrelay_protocol::admin_api::{AccountKeyView, AccountView};
        let account = |id: &str, key_ids: &[&str]| AccountView {
            account_id: id.to_string(),
            keys: key_ids
                .iter()
                .map(|key| AccountKeyView {
                    id: (*key).to_string(),
                    name: "a key".to_string(),
                })
                .collect(),
            virtual_models: 0,
        };
        let listed = AccountsResponse {
            accounts: vec![
                // Kept by a relay with no accounts.
                account("relay", &["k0"]),
                // Kept under a key's own ID by a release before accounts.
                account("k1", &["k1"]),
                // The account that takes over, and another user's.
                account("heir", &["k2"]),
                account("someone-else", &["k3", "k4"]),
            ],
        };
        assert_eq!(accounts_from_before(&listed, "heir"), ["relay", "k1"]);
        // The relay's own is asked for even when it is not listed, since
        // it may hold routing settings and no key.
        let none = AccountsResponse { accounts: vec![] };
        assert_eq!(accounts_from_before(&none, "heir"), ["relay"]);
    }

    #[test]
    fn an_email_is_kept_trimmed_and_in_lower_case() {
        assert_eq!(
            normalized_email("  Ada@Example.COM "),
            Some("ada@example.com".to_string())
        );
        assert_eq!(
            normalized_email("root@localhost"),
            Some("root@localhost".to_string())
        );
    }

    #[test]
    fn what_is_not_an_email_is_refused() {
        for bad in [
            "",
            "ada",
            "@example.com",
            "ada@",
            "a@b@c",
            "a da@example.com",
            "ada@exa\nmple.com",
        ] {
            assert_eq!(normalized_email(bad), None, "{bad:?}");
        }
        let long = format!("{}@example.com", "a".repeat(MAX_EMAIL_BYTES));
        assert_eq!(normalized_email(&long), None);
    }

    #[test]
    fn a_password_has_a_least_and_a_most() {
        assert!(password_problem("short").is_some());
        assert!(password_problem("1234567").is_some());
        assert!(password_problem("12345678").is_none());
        assert!(password_problem("pässwörd").is_none());
        assert!(password_problem(&"x".repeat(MAX_PASSWORD_BYTES)).is_none());
        assert!(password_problem(&"x".repeat(MAX_PASSWORD_BYTES + 1)).is_some());
    }

    #[test]
    fn a_key_is_named_as_asked_or_by_when_it_was_made() {
        assert_eq!(key_name(Some("  laptop ")), "laptop");
        assert!(key_name(None).starts_with("key-"));
        assert!(key_name(Some("   ")).starts_with("key-"));
        assert_eq!(key_name(Some("a\u{7}b")), "ab");
        assert_eq!(
            key_name(Some(&"n".repeat(200))).chars().count(),
            MAX_KEY_NAME_CHARS
        );
    }

    #[test]
    fn the_password_card_asks_for_the_current_password_only_when_there_is_one() {
        let with = password_card_html(true, "");
        assert!(with.contains("name=\"current\""));
        let without = password_card_html(false, "");
        assert!(!without.contains("name=\"current\""));
        assert!(without.contains("Set a password"));
    }

    #[test]
    fn the_sign_up_form_says_what_the_first_account_is() {
        let first = signup_form_html(true, None, "", "");
        assert!(first.contains("Create the first account"));
        assert!(first.contains("administers the relay"));
        let later = signup_form_html(false, Some("<b>bad</b>"), "a@b\"c", "");
        assert!(later.contains("Create an account"));
        assert!(later.contains("&lt;b&gt;bad&lt;/b&gt;"));
        assert!(!later.contains("a@b\"c"));
    }
}
