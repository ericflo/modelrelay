use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tower_sessions::Session;

use crate::state::CloudState;

mod accounts;
mod auth;
mod checkout;
pub mod csrf;
mod dashboard;
mod docs;
mod downloads;
mod landing;
mod legal;
mod notice;
pub mod oauth;
mod pricing;
mod updater;
mod webhook;

pub use accounts::hand_the_first_account_what_the_relay_held;
pub use webhook::reconcile_key_accounts;

/// Non-failing extractor for `tower_sessions::Session` on session-exempt public routes.
///
/// Allows public pages (`/`, `/downloads`, `/docs`, `/integrate`, `/setup`, `/terms`, `/privacy`)
/// to render the authenticated navigation bar when a user is signed in while still serving
/// cleanly when the session middleware is not attached (e.g. during DB outages or unit tests).
pub(super) struct OptionalSession(pub(super) Option<Session>);

impl<S: Send + Sync> FromRequestParts<S> for OptionalSession {
    type Rejection = Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(Ok(Self(parts.extensions.get::<Session>().cloned())))
    }
}

/// What a signed-in account does on its dashboard, and what an
/// administrator decides there about the accounts.
fn dashboard_routes() -> Router<Arc<CloudState>> {
    // Each section of the dashboard has an address of its own. They are one
    // document, which shows the section its address names.
    let pages = modelrelay_web::templates::AppView::ALL
        .into_iter()
        .fold(Router::new(), |router, view| {
            router.route(view.path(), get(dashboard::page))
        });
    pages
        .route("/dashboard/billing-portal", post(dashboard::billing_portal))
        .route("/dashboard/keys/generate", post(dashboard::keys_generate))
        .route("/dashboard/keys/{id}/revoke", post(dashboard::keys_revoke))
        .route(
            "/dashboard/keys/relay/{key_id}/revoke",
            post(dashboard::relay_key_revoke),
        )
        .route("/dashboard/password", post(accounts::password_change))
        .route(
            "/dashboard/accounts/registration",
            post(accounts::registration_set),
        )
        .route("/dashboard/accounts/create", post(accounts::account_create))
        .route(
            "/dashboard/accounts/{id}/admin",
            post(accounts::account_admin_set),
        )
        .route(
            "/dashboard/accounts/{id}/remove",
            post(accounts::account_remove),
        )
        .route(
            "/dashboard/accounts/{id}/password",
            post(accounts::account_password_set),
        )
        .route("/dashboard/workers", get(dashboard::workers))
        .route("/dashboard/stats", get(dashboard::stats))
        .route(
            "/dashboard/routing",
            get(dashboard::routing_get).post(dashboard::routing_save),
        )
        .route(
            "/dashboard/fleet/{*path}",
            get(dashboard::fleet_proxy)
                .post(dashboard::fleet_proxy)
                .put(dashboard::fleet_proxy)
                .delete(dashboard::fleet_proxy),
        )
}

/// Build the dashboard site's router.
#[must_use = "returns the configured router"]
pub fn router(state: Arc<CloudState>) -> Router {
    Router::new()
        .route("/", get(landing::page))
        .route("/downloads", get(downloads::page))
        .route("/download", get(download_redirect))
        .route(
            "/download/desktop/{platform}",
            get(desktop_download_redirect),
        )
        .route(
            "/updater/desktop/{target}/{arch}/{current_version}",
            get(updater::desktop_update_check),
        )
        .route("/docs", get(docs::index))
        .route("/docs/{slug}", get(docs::page))
        .route("/livez", get(|| async { StatusCode::OK }))
        .route("/health", get(health))
        .route("/pricing", get(pricing::page))
        .route("/privacy", get(legal::privacy_page))
        .route(
            "/signup",
            get(accounts::signup_page).post(accounts::signup_submit),
        )
        .route("/terms", get(legal::terms_page))
        .route("/login", get(auth::login_page).post(auth::login_submit))
        .route("/logout", post(auth::logout))
        .route(
            "/oauth/authorize",
            get(oauth::authorize_get).post(oauth::authorize_post),
        )
        .route(
            "/api/v1/auth/keys",
            post(oauth::exchange_code).options(oauth::token_preflight),
        )
        .route(
            "/oauth/token",
            post(oauth::exchange_code).options(oauth::token_preflight),
        )
        .route("/checkout", post(checkout::create))
        .route("/checkout/success", get(checkout::success))
        .route("/checkout/cancel", get(checkout::cancel))
        .merge(dashboard_routes())
        .route("/setup", get(dashboard::setup))
        .route("/integrate", get(dashboard::integrate))
        .route("/webhook/stripe", post(webhook::handle))
        .route("/robots.txt", get(robots_txt))
        .route("/sitemap.xml", get(sitemap_xml))
        .route("/AGENTS.md", get(agents_md))
        .route("/agents.md", get(agents_md))
        .route("/pi/modelrelay.ts", get(pi_extension_ts))
        .merge(modelrelay_web::icon_routes())
        .route("/og-image.png", get(og_image))
        .route(
            "/assets/desktop-dashboard.png",
            get(desktop_dashboard_screenshot),
        )
        .route(
            "/assets/desktop-onboarding.png",
            get(desktop_onboarding_screenshot),
        )
        .route(
            "/assets/desktop-settings.png",
            get(desktop_settings_screenshot),
        )
        .route("/assets/explainer-poster.webp", get(explainer_poster_webp))
        .route("/assets/explainer-poster.jpg", get(explainer_poster_jpg))
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            own_addresses_in_pages,
        ))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            security_headers,
        ))
        .layer(middleware::from_fn(csrf::csrf_middleware))
        .layer(middleware::from_fn(session_guard))
        .with_state(state)
}

/// Redirect `/download` to the `#download` section on the landing page.
async fn download_redirect() -> Redirect {
    Redirect::temporary("/#download")
}

pub(super) async fn not_found(request: Request) -> impl IntoResponse {
    let logged_in = if let Some(s) = request.extensions().get::<Session>() {
        s.get::<String>("user_id").await.ok().flatten().is_some()
    } else {
        false
    };
    let body = r#"<div style="display:flex;flex-direction:column;align-items:center;justify-content:center;min-height:55vh;text-align:center;padding:2rem">
<h1 style="font-size:5rem;font-weight:800;color:var(--accent-bright);line-height:1;margin:0">404</h1>
<h2 style="font-size:1.4rem;font-weight:600;margin:1rem 0 .5rem">There is no page here</h2>
<p style="color:var(--text-secondary);max-width:28rem;margin-bottom:2rem">The address may be mistyped, or the page may have moved.</p>
<div style="display:flex;gap:12px;flex-wrap:wrap;justify-content:center;">
  <a href="/" class="btn">Go to the front page</a>
  <a href="/docs" class="btn btn-secondary">Read the docs</a>
</div>
</div>"#;
    (
        StatusCode::NOT_FOUND,
        Html(modelrelay_web::templates::page_shell_custom(
            "404 — Not Found",
            "/",
            body,
            logged_in,
            "",
            "",
        )),
    )
}

async fn robots_txt() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        "User-agent: *\nAllow: /\nSitemap: https://modelrelay.io/sitemap.xml\n",
    )
}

static AGENTS_MD_TEXT: &str = include_str!("../../assets/AGENTS.md");

/// The name the hosted service is at, as the pages are written with it.
const HOSTED_NAME: &str = "modelrelay.io";

/// A page as this site serves it: with its own addresses where the page was
/// written with the hosted service's.
fn rewrite_public_urls(template: &str, state: &CloudState) -> String {
    let relay = state.public_relay_url.trim().trim_end_matches('/');
    let site = state.public_site_url.trim().trim_end_matches('/');
    with_own_addresses(
        template,
        (relay != crate::state::DEFAULT_PUBLIC_RELAY_URL).then_some(relay),
        (site != crate::state::DEFAULT_PUBLIC_SITE_URL).then_some(site),
    )
}

/// Puts `relay` where a text names the hosted relay (`https://api.modelrelay.io`,
/// or `api.modelrelay.io` alone) and `site` where it names the hosted site
/// (`https://modelrelay.io`, or `modelrelay.io` alone). `None` leaves that one
/// as written.
///
/// Only those names are touched. One that is part of a longer name, as an
/// email address is or another host under the same domain, stays as it is.
fn with_own_addresses(text: &str, relay: Option<&str>, site: Option<&str>) -> String {
    fn host(url: &str) -> &str {
        url.strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .unwrap_or(url)
    }
    /// Whether what stands before a name is more of the same name.
    fn mid_name(before: &str) -> bool {
        before
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '@' | '_'))
    }
    /// Whether what follows a name is more of the same name. A full stop
    /// that ends a sentence is not.
    fn name_goes_on(after: &str) -> bool {
        let mut chars = after.chars();
        match chars.next() {
            Some(c) if c.is_ascii_alphanumeric() || c == '-' => true,
            Some('.') => chars.next().is_some_and(|c| c.is_ascii_alphanumeric()),
            _ => false,
        }
    }

    if relay.is_none() && site.is_none() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(HOSTED_NAME) {
        let (before, found) = rest.split_at(at);
        let after = &found[HOSTED_NAME.len()..];
        // What of `before` stays, and what stands for the rest of it and
        // the name.
        let (kept, own) = if name_goes_on(after) {
            (before, None)
        } else if let Some(kept) = before.strip_suffix("https://api.") {
            (kept, relay.map(str::to_string))
        } else if let Some(kept) = before.strip_suffix("api.").filter(|kept| !mid_name(kept)) {
            (kept, relay.map(|relay| host(relay).to_string()))
        } else if let Some(kept) = before.strip_suffix("https://") {
            (kept, site.map(str::to_string))
        } else if mid_name(before) {
            (before, None)
        } else {
            (before, site.map(|site| host(site).to_string()))
        };
        if let Some(own) = own {
            out.push_str(kept);
            out.push_str(&own);
        } else {
            out.push_str(before);
            out.push_str(HOSTED_NAME);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Middleware for a site that is not the hosted one: every page it serves
/// names its own relay and its own address. The pages are written with the
/// hosted service's, and someone following one would otherwise send their
/// requests, and the API key with them, somewhere else.
async fn own_addresses_in_pages(
    State(state): State<Arc<CloudState>>,
    request: Request,
    next: Next,
) -> Response {
    let response = next.run(request).await;
    let hosted = state.public_relay_url.trim().trim_end_matches('/')
        == crate::state::DEFAULT_PUBLIC_RELAY_URL
        && state.public_site_url.trim().trim_end_matches('/')
            == crate::state::DEFAULT_PUBLIC_SITE_URL;
    let is_page = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/html"));
    if hosted || !is_page {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match std::str::from_utf8(&bytes) {
        Ok(page) => {
            parts.headers.remove(axum::http::header::CONTENT_LENGTH);
            Response::from_parts(parts, rewrite_public_urls(page, &state).into())
        }
        Err(_) => Response::from_parts(parts, bytes.into()),
    }
}

async fn agents_md(State(state): State<Arc<CloudState>>) -> impl IntoResponse {
    let body = rewrite_public_urls(AGENTS_MD_TEXT, &state);
    (
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/markdown; charset=utf-8",
            ),
            (axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (axum::http::header::CACHE_CONTROL, "public, max-age=300"),
        ],
        body,
    )
}

async fn pi_extension_ts(State(state): State<Arc<CloudState>>) -> impl IntoResponse {
    let body = rewrite_public_urls(modelrelay_web::templates::PI_EXTENSION_TS, &state);
    (
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/typescript; charset=utf-8",
            ),
            (axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (axum::http::header::CACHE_CONTROL, "public, max-age=300"),
        ],
        body,
    )
}

async fn sitemap_xml() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/xml; charset=utf-8",
        )],
        r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>https://modelrelay.io/</loc></url>
  <url><loc>https://modelrelay.io/AGENTS.md</loc></url>
  <url><loc>https://modelrelay.io/downloads</loc></url>
  <url><loc>https://modelrelay.io/integrate</loc></url>
  <url><loc>https://modelrelay.io/setup</loc></url>
  <url><loc>https://modelrelay.io/docs</loc></url>
  <url><loc>https://modelrelay.io/docs/api</loc></url>
  <url><loc>https://modelrelay.io/docs/pi</loc></url>
  <url><loc>https://modelrelay.io/docs/workers</loc></url>
  <url><loc>https://modelrelay.io/docs/virtual-models</loc></url>
  <url><loc>https://modelrelay.io/docs/self-hosting</loc></url>
  <url><loc>https://modelrelay.io/docs/architecture</loc></url>
  <url><loc>https://modelrelay.io/login</loc></url>
  <url><loc>https://modelrelay.io/terms</loc></url>
  <url><loc>https://modelrelay.io/privacy</loc></url>
</urlset>
"#,
    )
}

static OG_IMAGE_BYTES: &[u8] = include_bytes!("../../assets/og-image.png");
static DESKTOP_DASHBOARD_PNG: &[u8] =
    include_bytes!("../../../../docs/screenshots/desktop/dashboard.png");
static DESKTOP_ONBOARDING_PNG: &[u8] =
    include_bytes!("../../../../docs/screenshots/desktop/onboarding.png");
static DESKTOP_SETTINGS_PNG: &[u8] =
    include_bytes!("../../../../docs/screenshots/desktop/settings.png");
static EXPLAINER_POSTER_WEBP: &[u8] = include_bytes!("../../assets/explainer-poster.webp");
static EXPLAINER_POSTER_JPG: &[u8] = include_bytes!("../../assets/explainer-poster.jpg");

fn immutable_asset(content_type: &'static str, bytes: &'static [u8]) -> impl IntoResponse {
    (
        [
            (axum::http::header::CONTENT_TYPE, content_type),
            (
                axum::http::header::CACHE_CONTROL,
                "public, max-age=86400, immutable",
            ),
        ],
        bytes,
    )
}

async fn og_image() -> impl IntoResponse {
    immutable_asset("image/png", OG_IMAGE_BYTES)
}

async fn desktop_dashboard_screenshot() -> impl IntoResponse {
    immutable_asset("image/png", DESKTOP_DASHBOARD_PNG)
}

async fn desktop_onboarding_screenshot() -> impl IntoResponse {
    immutable_asset("image/png", DESKTOP_ONBOARDING_PNG)
}

async fn desktop_settings_screenshot() -> impl IntoResponse {
    immutable_asset("image/png", DESKTOP_SETTINGS_PNG)
}

async fn explainer_poster_webp() -> impl IntoResponse {
    immutable_asset("image/webp", EXPLAINER_POSTER_WEBP)
}

async fn explainer_poster_jpg() -> impl IntoResponse {
    immutable_asset("image/jpeg", EXPLAINER_POSTER_JPG)
}

/// Routes that do not require a session.
const SESSION_EXEMPT_ROUTES: &[&str] = &[
    "/",
    "/downloads",
    "/download",
    "/docs",
    "/setup",
    "/integrate",
    "/livez",
    "/health",
    "/robots.txt",
    "/sitemap.xml",
    "/AGENTS.md",
    "/agents.md",
    "/pi/modelrelay.ts",
    "/favicon.ico",
    "/favicon-32.png",
    "/apple-touch-icon.png",
    "/icon-512.png",
    "/og-image.png",
    "/checkout/cancel",
    "/terms",
    "/privacy",
    "/signup",
    "/api/v1/auth/keys",
    "/oauth/token",
];

/// URL prefixes that do not require a session.
const SESSION_EXEMPT_PREFIXES: &[&str] = &[
    "/download/desktop/",
    "/docs/",
    "/assets/",
    "/updater/",
    "/webhook/",
];

/// Middleware that returns a styled 503 page when a session-dependent route is
/// hit but the `SessionManagerLayer` has not injected a `Session` into the
/// request extensions (e.g. because the database is unreachable at startup).
async fn session_guard(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();

    let exempt = SESSION_EXEMPT_ROUTES.contains(&path.as_str())
        || SESSION_EXEMPT_PREFIXES
            .iter()
            .any(|prefix| path.starts_with(prefix));

    if !exempt {
        let has_session = request.extensions().get::<Session>().is_some();

        if !has_session {
            let body = r#"<div style="display:flex;flex-direction:column;align-items:center;justify-content:center;min-height:55vh;text-align:center;padding:2rem">
<h1 style="font-size:3rem;font-weight:800;color:var(--warning);line-height:1;margin:0">503</h1>
<h2 style="font-size:1.45rem;font-weight:600;margin:1rem 0 .5rem">Service Temporarily Unavailable</h2>
<p style="color:var(--text-secondary);max-width:28rem;margin-bottom:2rem">We&rsquo;re experiencing a temporary issue connecting to our database. Please try again in a few moments.</p>
<a href="/" class="btn">Back to Home</a>
</div>"#;
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Html(modelrelay_web::templates::page_shell_custom(
                    "Service Unavailable",
                    &path,
                    body,
                    false,
                    "",
                    "",
                )),
            )
                .into_response();
        }
    }

    next.run(request).await
}

/// Middleware that sets standard HTTP security headers on every response,
/// including the configured public relay origin in `connect-src` so browser
/// inference tests on `/setup`, `/integrate`, and `/dashboard` are allowed.
async fn security_headers(
    State(state): State<Arc<CloudState>>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert(
        "referrer-policy",
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    headers.insert(
        "permissions-policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    let relay_origin = state.public_relay_url.trim().trim_end_matches('/');
    // The landing page's explainer video plays from its own host on click.
    let explainer = landing::EXPLAINER_ORIGIN;
    let csp = if relay_origin.starts_with("http://") || relay_origin.starts_with("https://") {
        format!(
            "default-src 'self'; script-src 'self' 'unsafe-inline' https://js.stripe.com; \
             frame-src https://js.stripe.com; style-src 'self' 'unsafe-inline'; \
             img-src 'self' data:; connect-src 'self' https://api.stripe.com {relay_origin}; \
             font-src 'self'; media-src 'self' {explainer}"
        )
    } else {
        format!(
            "default-src 'self'; script-src 'self' 'unsafe-inline' https://js.stripe.com; \
             frame-src https://js.stripe.com; style-src 'self' 'unsafe-inline'; \
             img-src 'self' data:; connect-src 'self' https://api.stripe.com; \
             font-src 'self'; media-src 'self' {explainer}"
        )
    };
    if let Ok(value) = HeaderValue::from_str(&csp) {
        headers.insert("content-security-policy", value);
    }
    response
}

const DESKTOP_FALLBACK_URL: &str = "https://github.com/ericflo/modelrelay/releases/latest";

/// Map a `/download/desktop/{platform}` slug to the asset filename suffix
/// produced by the Tauri release workflow.
fn desktop_asset_suffix(platform: &str) -> Option<&'static str> {
    match platform {
        "macos" => Some("_aarch64.dmg"),
        "macos-intel" => Some("_x64.dmg"),
        "linux" | "linux-deb" => Some("_amd64.deb"),
        "linux-appimage" => Some("_amd64.AppImage"),
        "windows" | "windows-exe" => Some("_x64-setup.exe"),
        "windows-msi" => Some("_x64_en-US.msi"),
        _ => None,
    }
}

/// Redirect `/download/desktop/{platform}` to the matching asset on the latest
/// `desktop-v*` GitHub release (using the shared updater cache), with a
/// graceful fallback to the releases landing page.
async fn desktop_download_redirect(
    State(state): State<Arc<CloudState>>,
    Path(platform): Path<String>,
) -> Redirect {
    let Some(suffix) = desktop_asset_suffix(&platform) else {
        return Redirect::temporary(DESKTOP_FALLBACK_URL);
    };

    let url = updater::latest_release(&state.http_client)
        .await
        .and_then(|release| {
            release
                .assets
                .into_iter()
                .find(|a| a.name.ends_with(suffix))
                .map(|a| a.url)
        });

    match url {
        Some(url) => Redirect::temporary(&url),
        None => Redirect::temporary(DESKTOP_FALLBACK_URL),
    }
}

async fn health(State(state): State<Arc<CloudState>>) -> (StatusCode, Json<Value>) {
    let db_ok = if let Some(ref pool) = state.db {
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(pool)
            .await
            .is_ok()
    } else {
        false
    };

    let (status_code, status_text) = if db_ok {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "degraded")
    };

    (
        status_code,
        Json(json!({
            "status": status_text,
            "db_connected": db_ok,
            "stripe_configured": state.stripe_key.is_some(),
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::{desktop_asset_suffix, not_found, with_own_addresses};

    #[test]
    fn a_page_names_this_sites_own_relay_and_address() {
        let relay = Some("http://localhost:8080");
        let site = Some("http://localhost:8000");
        let own = |text: &str| with_own_addresses(text, relay, site);

        assert_eq!(
            own("curl https://api.modelrelay.io/v1/models"),
            "curl http://localhost:8080/v1/models"
        );
        assert_eq!(
            own("PROXY_URL=https://api.modelrelay.io"),
            "PROXY_URL=http://localhost:8080"
        );
        // The name alone is the host alone, and a full stop after it ends
        // the sentence, not the name.
        assert_eq!(
            own("<code>api.modelrelay.io</code> or api.modelrelay.io."),
            "<code>localhost:8080</code> or localhost:8080."
        );
        assert_eq!(
            own(r#"href="https://modelrelay.io/docs/api" on modelrelay.io"#),
            r#"href="http://localhost:8000/docs/api" on localhost:8000"#
        );
    }

    #[test]
    fn a_name_that_is_part_of_a_longer_one_is_left_as_written() {
        let own = |text: &str| {
            with_own_addresses(
                text,
                Some("https://relay.example"),
                Some("https://ui.example"),
            )
        };
        for text in [
            "mailto:support@modelrelay.io",
            "status.modelrelay.io",
            "https://myapi.modelrelay.io/v1",
            "modelrelay.io.example.net",
            "modelrelay.iota",
            "github.com/ericflo/modelrelay",
        ] {
            assert_eq!(own(text), text);
        }
    }

    #[test]
    fn an_address_that_is_the_hosted_one_is_left_as_written() {
        let text = "https://api.modelrelay.io and https://modelrelay.io/login";
        assert_eq!(with_own_addresses(text, None, None), text);
        assert_eq!(
            with_own_addresses(text, Some("https://relay.example"), None),
            "https://relay.example and https://modelrelay.io/login"
        );
        assert_eq!(
            with_own_addresses(text, None, Some("https://ui.example")),
            "https://api.modelrelay.io and https://ui.example/login"
        );
        // A relay that is itself under the hosted name is not rewritten a
        // second time for the site.
        assert_eq!(
            with_own_addresses(
                text,
                Some("https://api-staging.modelrelay.io"),
                Some("https://staging.modelrelay.io"),
            ),
            "https://api-staging.modelrelay.io and https://staging.modelrelay.io/login"
        );
    }

    #[test]
    fn maps_known_platforms_to_asset_suffixes() {
        assert_eq!(desktop_asset_suffix("macos"), Some("_aarch64.dmg"));
        assert_eq!(desktop_asset_suffix("macos-intel"), Some("_x64.dmg"));
        assert_eq!(desktop_asset_suffix("linux"), Some("_amd64.deb"));
        assert_eq!(desktop_asset_suffix("linux-deb"), Some("_amd64.deb"));
        assert_eq!(
            desktop_asset_suffix("linux-appimage"),
            Some("_amd64.AppImage")
        );
        assert_eq!(desktop_asset_suffix("windows"), Some("_x64-setup.exe"));
        assert_eq!(desktop_asset_suffix("windows-exe"), Some("_x64-setup.exe"));
        assert_eq!(desktop_asset_suffix("windows-msi"), Some("_x64_en-US.msi"));
    }

    #[test]
    fn unknown_platforms_have_no_mapping() {
        assert_eq!(desktop_asset_suffix(""), None);
        assert_eq!(desktop_asset_suffix("freebsd"), None);
        assert_eq!(desktop_asset_suffix("MACOS"), None);
    }

    #[tokio::test]
    async fn not_found_does_not_self_canonicalize() {
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        use axum::response::IntoResponse;
        let req = HttpRequest::builder()
            .uri("/nonexistent-xyz")
            .body(Body::empty())
            .unwrap();
        let resp = not_found(req).await.into_response();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(
            !html.contains("/nonexistent-xyz"),
            "404 page must not emit the missing URL (found canonical/og:url pointing to it)"
        );
        assert!(
            html.contains("canonical\" href=\"https://modelrelay.io/\""),
            "404 page should canonicalize to home"
        );
    }
}
