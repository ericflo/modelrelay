use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;
use tower_sessions::{MemoryStore, SessionManagerLayer};

use modelrelay_cloud::routes;
use modelrelay_cloud::state::CloudState;

/// The state of a site that sells subscriptions, as the hosted one does,
/// with no database: enough for the routes that need none. Nothing here
/// reaches Stripe, the key is only what says that payments are set up.
///
/// NOTE: These tests run without a session layer, so the CSRF middleware
/// passes through (no session in request extensions = skip validation).
fn test_state() -> Arc<CloudState> {
    state_with_stripe_key(Some("sk_test_never_used"))
}

/// The state of a relay someone runs for themselves: at an address of its
/// own, charging nothing.
fn free_state() -> Arc<CloudState> {
    let mut state = (*state_with_stripe_key(None)).clone();
    state.public_relay_url = "http://relay.selfhosted.test:8080".into();
    state.public_site_url = "http://ui.selfhosted.test:8081".into();
    Arc::new(state)
}

fn state_with_stripe_key(stripe_key: Option<&str>) -> Arc<CloudState> {
    Arc::new(CloudState {
        db: None,
        stripe_key: stripe_key.map(str::to_string),
        webhook_secret: Some("whsec_test_secret".into()),
        internal_url: None,
        internal_secret: None,
        public_relay_url: modelrelay_cloud::state::DEFAULT_PUBLIC_RELAY_URL.into(),
        public_site_url: modelrelay_cloud::state::DEFAULT_PUBLIC_SITE_URL.into(),
        http_client: modelrelay_cloud::state::default_http_client(),
        admin_emails: vec![],
        rate_limiter: std::sync::Arc::new(modelrelay_cloud::state::RateLimiter::new(
            5,
            std::time::Duration::from_mins(15),
        )),
    })
}

fn app() -> axum::Router {
    routes::router(test_state())
}

/// Build a router with an in-memory session layer attached, so session-dependent
/// routes don't 503 under the session guard middleware. Used by tests that
/// want to inspect rendered page HTML (canonical/og meta tags, etc.).
fn app_with_session() -> axum::Router {
    let session_layer = SessionManagerLayer::new(MemoryStore::default());
    routes::router(test_state()).layer(session_layer)
}

async fn get_with_session(path: &str) -> (StatusCode, String) {
    let resp = app_with_session()
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

async fn get(path: &str) -> (StatusCode, String) {
    let resp = app()
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

async fn post(path: &str, content_type: &str, body: &str) -> (StatusCode, String) {
    let resp = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", content_type)
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

// ─── Landing page ──────────────────────────────────────────────────────────

#[tokio::test]
async fn landing_page_returns_200_with_html() {
    let (status, body) = get("/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("ModelRelay") || body.contains("<!DOCTYPE") || body.contains("<html"),
        "expected HTML landing page, got: {}",
        &body[..body.len().min(200)]
    );
}

/// The landing page places the click-to-play explainer above "How It Works",
/// serves its poster locally with immutable caching, emits no `<video>` element
/// until pressed, and the CSP lets the player load the film from its own host.
#[tokio::test]
async fn landing_explainer_loads_on_click_above_how_it_works() {
    const EXPLAINER: &str = "https://modelrelay-explainer.neuralcolumn.com";

    let resp = app()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let csp = resp
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&bytes);

    let explainer_at = body.find(r#"id="explainer""#);
    let how_at = body.find(r#"id="how""#);
    assert!(
        matches!((explainer_at, how_at), (Some(e), Some(h)) if e < h),
        "explainer ({explainer_at:?}) must appear before how ({how_at:?})"
    );
    assert!(
        !body.contains("<video"),
        "landing page rendered an eager <video> tag instead of a click-to-play facade"
    );
    for want in [
        format!(r#"data-video="{EXPLAINER}/modelrelay-small.mp4""#),
        format!(r#"href="{EXPLAINER}/""#),
        r#"srcset="/assets/explainer-poster.webp""#.to_owned(),
        r#"src="/assets/explainer-poster.jpg""#.to_owned(),
        r#"loading="lazy" decoding="async""#.to_owned(),
    ] {
        assert!(body.contains(&want), "landing page is missing {want}");
    }
    assert!(
        csp.contains(&format!("media-src 'self' {EXPLAINER}")),
        "CSP must let the explainer video load from its host: {csp}"
    );

    for (path, want_type, magic) in [
        ("/assets/explainer-poster.webp", "image/webp", &b"RIFF"[..]),
        (
            "/assets/explainer-poster.jpg",
            "image/jpeg",
            &b"\xff\xd8\xff"[..],
        ),
    ] {
        let resp = app()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET {path}");
        let header = |name: axum::http::header::HeaderName| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned()
        };
        let content_type = header(axum::http::header::CONTENT_TYPE);
        let cache_control = header(axum::http::header::CACHE_CONTROL);
        assert!(
            content_type.starts_with(want_type),
            "GET {path}: Content-Type = {content_type}, want {want_type}"
        );
        assert!(
            cache_control.contains("immutable"),
            "GET {path}: Cache-Control = {cache_control}, want immutable"
        );
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(
            bytes.starts_with(magic),
            "GET {path}: not a real image ({} bytes)",
            bytes.len()
        );
    }
}

// ─── Health endpoint ───────────────────────────────────────────────────────

#[tokio::test]
async fn liveness_is_independent_of_the_database_and_session() {
    let (status, body) = get("/livez").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
}

#[tokio::test]
async fn health_returns_503_when_db_unavailable() {
    let (status, body) = get("/health").await;
    // db: None → should return 503
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let json: serde_json::Value = serde_json::from_str(&body).expect("health response is JSON");
    assert_eq!(json["status"], "degraded");
    assert_eq!(json["db_connected"], false);
    assert_eq!(json["stripe_configured"], true);
}

// ─── Pricing page ──────────────────────────────────────────────────────────

#[tokio::test]
async fn pricing_returns_503_without_session_layer() {
    let (status, body) = get("/pricing").await;
    // Without a session layer the session guard middleware returns a styled 503.
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body.contains("Service Temporarily Unavailable"),
        "expected styled 503 page"
    );
}

// ─── Auth pages ────────────────────────────────────────────────────────────

#[tokio::test]
async fn signup_page_is_unavailable_without_a_database() {
    // Whether an account can be made is something only the database says.
    for (status, body) in [get("/signup").await, get_with_session("/signup").await] {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("Not available right now"), "{body}");
        assert!(!body.contains("<form method=\"POST\" action=\"/signup\""));
    }
}

#[tokio::test]
async fn a_site_that_charges_nothing_leads_from_its_front_page_to_the_dashboard() {
    for path in ["/", "/pricing"] {
        let resp = routes::router(free_state())
            .layer(SessionManagerLayer::new(MemoryStore::default()))
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}");
        assert_eq!(resp.headers().get("location").unwrap(), "/dashboard");
    }
}

/// The hosted site is the project's own. Its front page and its pricing
/// page are there whether or not payments are set up on it.
#[tokio::test]
async fn the_hosted_site_keeps_its_front_page_and_pricing_page_without_payments() {
    for path in ["/", "/pricing"] {
        let resp = routes::router(state_with_stripe_key(None))
            .layer(SessionManagerLayer::new(MemoryStore::default()))
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn the_login_page_of_a_site_that_charges_nothing_says_nothing_of_pricing() {
    let resp = routes::router(free_state())
        .layer(SessionManagerLayer::new(MemoryStore::default()))
        .oneshot(
            Request::builder()
                .uri("/login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(!body.contains(r#"href="/pricing""#));
    assert!(body.contains("made by an administrator"));
}

#[tokio::test]
async fn there_is_no_admin_token_page() {
    for path in ["/admin", "/admin/", "/admin/dashboard", "/admin/setup"] {
        let (status, _) = get_with_session(path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn login_page_returns_503_without_session_layer() {
    let (status, body) = get("/login").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body.contains("Service Temporarily Unavailable"),
        "expected styled 503 page"
    );
}

// ─── POST /signup without DB returns error ─────────────────────────────────

#[tokio::test]
async fn signup_submit_without_a_database_is_unavailable() {
    let (status, body) = post(
        "/signup",
        "application/x-www-form-urlencoded",
        "email=test%40example.com&password=longpassword123",
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("Not available right now"), "{body}");
}

// ─── POST /login with no DB returns error ──────────────────────────────────

#[tokio::test]
async fn login_submit_without_session_returns_503() {
    let (status, body) = post(
        "/login",
        "application/x-www-form-urlencoded",
        "email=test%40example.com&password=wrongpassword",
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body.contains("Service Temporarily Unavailable"),
        "expected styled 503 page"
    );
}

// ─── GET /dashboard without session redirects to /login ────────────────────

#[tokio::test]
async fn dashboard_without_session_returns_503() {
    let resp = app()
        .oneshot(
            Request::builder()
                .uri("/dashboard")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Without a session layer the session guard middleware returns 503.
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

// ─── Checkout routes ──────────────────────────────────────────────────────

#[tokio::test]
async fn checkout_without_session_returns_503() {
    // Without a session layer the session guard middleware returns 503.
    let (status, body) = post("/checkout", "application/x-www-form-urlencoded", "").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body.contains("Service Temporarily Unavailable"),
        "expected styled 503 page"
    );
}

#[tokio::test]
async fn checkout_cancel_returns_200() {
    let (status, body) = get("/checkout/cancel").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains('<') && body.len() > 50,
        "expected HTML cancel page"
    );
}

#[tokio::test]
async fn checkout_success_without_session_returns_503() {
    // GET /checkout/success uses Session, so without session layer → 503.
    let (status, body) = get("/checkout/success").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body.contains("Service Temporarily Unavailable"),
        "expected styled 503 page"
    );
}

// ─── SEO routes ───────────────────────────────────────────────────────────

#[tokio::test]
async fn robots_txt_returns_200_with_correct_content() {
    let (status, body) = get("/robots.txt").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("User-agent: *"),
        "missing User-agent directive"
    );
    assert!(body.contains("Allow: /"), "missing Allow directive");
    assert!(
        body.contains("Sitemap: https://modelrelay.io/sitemap.xml"),
        "missing Sitemap directive"
    );
}

#[tokio::test]
async fn sitemap_xml_returns_200_with_correct_content() {
    let (status, body) = get("/sitemap.xml").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("http://www.sitemaps.org/schemas/sitemap/0.9"),
        "missing sitemap namespace"
    );
    for path in &["/", "/login", "/setup", "/integrate", "/terms", "/privacy"] {
        assert!(
            body.contains(&format!("https://modelrelay.io{path}")),
            "missing URL for {path}"
        );
    }
}

// ─── Legal pages ──────────────────────────────────────────────────────────

#[tokio::test]
async fn terms_page_returns_200_with_heading() {
    // /terms is session-exempt, so it renders even without a session layer.
    let (status, body) = get("/terms").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("<h1>Terms of Service</h1>"),
        "expected <h1>Terms of Service</h1> in response, got body starting: {}",
        &body[..body.len().min(500)]
    );
    assert!(
        body.contains(r#"<meta property="og:url" content="https://modelrelay.io/terms""#),
        "/terms should have per-page og:url"
    );
    assert!(
        body.contains(r#"<link rel="canonical" href="https://modelrelay.io/terms""#),
        "/terms should have per-page canonical link"
    );
}

#[tokio::test]
async fn privacy_page_returns_200_with_heading() {
    // /privacy is session-exempt, so it renders even without a session layer.
    let (status, body) = get("/privacy").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("<h1>Privacy Policy</h1>"),
        "expected <h1>Privacy Policy</h1> in response, got body starting: {}",
        &body[..body.len().min(500)]
    );
    assert!(
        body.contains(r#"<meta property="og:url" content="https://modelrelay.io/privacy""#),
        "/privacy should have per-page og:url"
    );
    assert!(
        body.contains(r#"<link rel="canonical" href="https://modelrelay.io/privacy""#),
        "/privacy should have per-page canonical link"
    );
}

#[tokio::test]
async fn sitemap_xml_includes_legal_pages() {
    let (status, body) = get("/sitemap.xml").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("<loc>https://modelrelay.io/terms</loc>"),
        "sitemap missing /terms"
    );
    assert!(
        body.contains("<loc>https://modelrelay.io/privacy</loc>"),
        "sitemap missing /privacy"
    );
}

#[tokio::test]
async fn login_page_links_to_pricing_for_new_hosted_accounts() {
    let (status, body) = get_with_session("/login").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"href="/pricing""#),
        "/login should link visitors without an account to /pricing"
    );
}

#[tokio::test]
async fn download_redirects_to_hash_anchor() {
    let resp = app()
        .oneshot(
            Request::builder()
                .uri("/download")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::TEMPORARY_REDIRECT,
        "/download should return 307 Temporary Redirect"
    );
    let location = resp
        .headers()
        .get(axum::http::header::LOCATION)
        .expect("Location header should be set")
        .to_str()
        .expect("Location header should be valid UTF-8");
    assert_eq!(
        location, "/#download",
        "/download should redirect to the #download anchor on the landing page"
    );
}

#[tokio::test]
async fn desktop_download_unknown_platform_falls_back_to_releases_page() {
    let resp = app()
        .oneshot(
            Request::builder()
                .uri("/download/desktop/freebsd")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
    let location = resp
        .headers()
        .get(axum::http::header::LOCATION)
        .expect("Location header should be set")
        .to_str()
        .expect("Location header should be valid UTF-8");
    assert_eq!(
        location, "https://github.com/ericflo/modelrelay/releases/latest",
        "unknown platform should redirect to the releases landing page"
    );
}

#[tokio::test]
async fn favicon_returns_success() {
    let resp = app()
        .oneshot(
            Request::builder()
                .uri("/favicon.ico")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let content_type = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .expect("favicon should set Content-Type")
        .to_str()
        .expect("Content-Type should be valid UTF-8");
    assert_eq!(content_type, "image/x-icon");

    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    // Windows .ico files start with 00 00 01 00 (reserved + type=icon).
    assert!(
        bytes.len() >= 4 && &bytes[..4] == b"\x00\x00\x01\x00",
        "expected a real Windows .ico resource, got {} bytes starting with {:?}",
        bytes.len(),
        &bytes[..bytes.len().min(8)]
    );
}

#[tokio::test]
async fn apple_touch_icon_returns_png() {
    let resp = app()
        .oneshot(
            Request::builder()
                .uri("/apple-touch-icon.png")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let content_type = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .expect("apple-touch-icon should set Content-Type")
        .to_str()
        .expect("Content-Type should be valid UTF-8");
    assert_eq!(content_type, "image/png");

    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    // PNG files start with 89 50 4E 47 0D 0A 1A 0A.
    assert!(
        bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n",
        "expected a real PNG, got {} bytes",
        bytes.len()
    );
}

#[tokio::test]
async fn og_image_returns_png() {
    let resp = app()
        .oneshot(
            Request::builder()
                .uri("/og-image.png")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let content_type = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .expect("og-image should set Content-Type")
        .to_str()
        .expect("Content-Type should be valid UTF-8");
    assert!(
        content_type.starts_with("image/png"),
        "expected image/png, got {content_type}"
    );

    let cache_control = resp
        .headers()
        .get(axum::http::header::CACHE_CONTROL)
        .expect("og-image should set Cache-Control")
        .to_str()
        .expect("Cache-Control should be valid UTF-8");
    assert!(
        cache_control.contains("max-age"),
        "expected Cache-Control with max-age, got {cache_control}"
    );

    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(
        body.len() > 1000,
        "og-image should be a real PNG, got {} bytes",
        body.len()
    );
    // PNG magic bytes: 89 50 4E 47 0D 0A 1A 0A
    assert_eq!(
        &body[..8],
        &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a],
        "body should start with PNG magic bytes"
    );
}

#[tokio::test]
async fn landing_page_includes_og_image_meta() {
    let (status, body) = get("/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"property="og:image" content="https://modelrelay.io/og-image.png""#),
        "landing page should include og:image meta tag"
    );
    assert!(
        body.contains(r#"name="twitter:card" content="summary_large_image""#),
        "landing page should use summary_large_image twitter card"
    );
    assert!(
        body.contains(r#"name="twitter:image" content="https://modelrelay.io/og-image.png""#),
        "landing page should include twitter:image meta tag"
    );
}

// ─── Stripe webhook ────────────────────────────────────────────────────────

#[tokio::test]
async fn webhook_without_signature_returns_400() {
    let (status, _body) = post(
        "/webhook/stripe",
        "application/json",
        r#"{"type":"checkout.session.completed"}"#,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "webhook without Stripe-Signature should return 400"
    );
}

#[tokio::test]
async fn webhook_with_invalid_signature_returns_400() {
    let resp = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook/stripe")
                .header("content-type", "application/json")
                .header(
                    "Stripe-Signature",
                    "t=1700000000,v1=0000000000000000000000000000000000000000000000000000000000000000",
                )
                .body(Body::from(
                    r#"{"type":"checkout.session.completed"}"#.to_owned(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "webhook with invalid signature should return 400"
    );
}

#[tokio::test]
async fn webhook_with_missing_v1_returns_400() {
    let resp = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook/stripe")
                .header("content-type", "application/json")
                .header("Stripe-Signature", "t=1700000000")
                .body(Body::from("{}".to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

// ─── Security headers ─────────────────────────────────────────────────────

#[tokio::test]
async fn responses_include_security_headers() {
    let resp = app()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);

    let headers = resp.headers();
    assert_eq!(
        headers
            .get("x-content-type-options")
            .map(|v| v.to_str().unwrap()),
        Some("nosniff"),
    );
    assert_eq!(
        headers.get("x-frame-options").map(|v| v.to_str().unwrap()),
        Some("DENY"),
    );
    assert_eq!(
        headers.get("referrer-policy").map(|v| v.to_str().unwrap()),
        Some("strict-origin-when-cross-origin"),
    );
    assert_eq!(
        headers
            .get("permissions-policy")
            .map(|v| v.to_str().unwrap()),
        Some("camera=(), microphone=(), geolocation=()"),
    );
    let csp = headers
        .get("content-security-policy")
        .map(|v| v.to_str().unwrap());
    assert!(csp.is_some(), "missing content-security-policy header");
    assert!(
        csp.unwrap().contains("https://js.stripe.com"),
        "CSP must allow Stripe JS"
    );
}

// ─── Per-page og:url + canonical meta tags ────────────────────────────────

#[tokio::test]
async fn landing_page_has_root_og_url_and_canonical() {
    let (status, body) = get_with_session("/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"<meta property="og:url" content="https://modelrelay.io/""#),
        "landing page missing og:url for root path"
    );
    assert!(
        body.contains(r#"<link rel="canonical" href="https://modelrelay.io/""#),
        "landing page missing canonical for root path"
    );
}

#[tokio::test]
async fn login_page_has_per_page_og_url_and_canonical() {
    let (status, body) = get_with_session("/login").await;
    assert_eq!(status, StatusCode::OK, "/login should render with session");
    assert!(
        body.contains(r#"<meta property="og:url" content="https://modelrelay.io/login""#),
        "/login should have og:url pointing at /login, got body starting: {}",
        &body[..body.len().min(500)]
    );
    assert!(
        body.contains(r#"<link rel="canonical" href="https://modelrelay.io/login""#),
        "/login should have canonical link pointing at /login"
    );
}

#[tokio::test]
async fn signup_page_has_per_page_og_url_and_canonical() {
    let (status, body) = get_with_session("/signup").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body.contains(r#"<meta property="og:url" content="https://modelrelay.io/signup""#),
        "/signup should have og:url pointing at /signup"
    );
    assert!(
        body.contains(r#"<link rel="canonical" href="https://modelrelay.io/signup""#),
        "/signup should have canonical link pointing at /signup"
    );
}

#[tokio::test]
async fn pricing_page_has_og_url_and_canonical() {
    let (status, body) = get_with_session("/pricing").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "/pricing should render with session"
    );
    assert!(
        body.contains(r#"<meta property="og:url" content="https://modelrelay.io/pricing""#),
        "/pricing should have og:url pointing at /pricing"
    );
    assert!(
        body.contains(r#"<link rel="canonical" href="https://modelrelay.io/pricing""#),
        "/pricing should have canonical link pointing at /pricing"
    );
    assert!(
        body.contains(r#"<meta property="og:title" content="Pricing — ModelRelay""#),
        "/pricing should have og:title"
    );
    assert!(
        body.contains(r#"<meta property="og:description""#),
        "/pricing should have og:description"
    );
    assert!(
        body.contains(r#"<meta property="og:type" content="website""#),
        "/pricing should have og:type"
    );
    assert!(
        body.contains(r#"<meta name="twitter:card" content="summary_large_image""#),
        "/pricing should have twitter:card set to summary_large_image"
    );
    assert!(
        body.contains(r#"<meta name="twitter:title" content="Pricing — ModelRelay""#),
        "/pricing should have twitter:title"
    );
    assert!(
        body.contains(r#"<meta name="twitter:description""#),
        "/pricing should have twitter:description"
    );
}

#[tokio::test]
async fn checkout_cancel_has_per_page_og_url_and_canonical() {
    // /checkout/cancel is session-exempt, so it renders even without the session layer.
    let (status, body) = get("/checkout/cancel").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"<meta property="og:url" content="https://modelrelay.io/checkout/cancel""#),
        "/checkout/cancel should have og:url pointing at /checkout/cancel"
    );
    assert!(
        body.contains(r#"<link rel="canonical" href="https://modelrelay.io/checkout/cancel""#),
        "/checkout/cancel should have canonical link pointing at /checkout/cancel"
    );
}

// ─── Webhook with no webhook_secret configured returns 500 ────────────────

#[tokio::test]
async fn webhook_without_secret_configured_returns_500() {
    let state = Arc::new(CloudState {
        db: None,
        stripe_key: None,
        webhook_secret: None, // no secret configured
        internal_url: None,
        internal_secret: None,
        public_relay_url: modelrelay_cloud::state::DEFAULT_PUBLIC_RELAY_URL.into(),
        public_site_url: modelrelay_cloud::state::DEFAULT_PUBLIC_SITE_URL.into(),
        http_client: modelrelay_cloud::state::default_http_client(),
        admin_emails: vec![],
        rate_limiter: std::sync::Arc::new(modelrelay_cloud::state::RateLimiter::new(
            5,
            std::time::Duration::from_mins(15),
        )),
    });

    let resp = routes::router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook/stripe")
                .header("content-type", "application/json")
                .header("Stripe-Signature", "t=1700000000,v1=abc")
                .body(Body::from("{}".to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "webhook with no secret configured should return 500"
    );
}

// ─── CSRF Content-Type bypass regression (F-28) ───────────────────────────

#[tokio::test]
async fn csrf_rejects_text_plain_and_multipart_posts_without_token() {
    let app = app_with_session();

    for content_type in [
        "text/plain",
        "multipart/form-data; boundary=----abc",
        "application/json",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/dashboard/keys/generate")
                    .header("content-type", content_type)
                    .body(Body::from("x=1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "POST with content-type `{content_type}` and no CSRF token must be rejected"
        );
    }
}

// ─── Public relay URL & CSP regression (F-21) ─────────────────────────────

#[tokio::test]
async fn csp_connect_src_includes_public_relay_origin() {
    let state = Arc::new(CloudState {
        db: None,
        stripe_key: Some("sk_test_never_used".into()),
        webhook_secret: None,
        internal_url: Some("http://proxy.internal:8080".into()),
        internal_secret: Some("secret".into()),
        public_relay_url: "https://relay.example.com".into(),
        public_site_url: "https://site.example.com".into(),
        http_client: modelrelay_cloud::state::default_http_client(),
        admin_emails: vec![],
        rate_limiter: std::sync::Arc::new(modelrelay_cloud::state::RateLimiter::new(
            5,
            std::time::Duration::from_mins(15),
        )),
    });

    let resp = routes::router(state)
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();

    let csp = resp
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        csp.contains("https://relay.example.com"),
        "CSP connect-src must include public relay origin: {csp}"
    );
    assert!(
        !csp.contains("proxy.internal"),
        "CSP must never expose internal internal_url: {csp}"
    );
}

// ─── Overhauled website routes: /downloads, /docs, /integrate, /assets ────

#[tokio::test]
async fn downloads_page_returns_200_with_platforms_and_cli() {
    let (status, body) = get("/downloads").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("ModelRelay Desktop"));
    assert!(body.contains("/download/desktop/macos"));
    assert!(body.contains("/download/desktop/linux-appimage"));
    assert!(body.contains("/download/desktop/windows-msi"));
    assert!(body.contains("/assets/desktop-dashboard.png"));
    assert!(body.contains(r#"<link rel="canonical" href="https://modelrelay.io/downloads""#));
}

#[tokio::test]
async fn docs_hub_and_all_sections_render_cleanly() {
    for (path, expected) in [
        ("/docs", "ModelRelay Overview"),
        ("/docs/api", "api.modelrelay.io"),
        ("/docs/pi", "/pi/modelrelay.ts"),
        ("/docs/workers", "Desktop App"),
        (
            "/docs/virtual-models",
            "A virtual model is a model ID with no machine behind it",
        ),
        ("/docs/self-hosting", "Self-Hosting ModelRelay"),
        ("/docs/architecture", "Architecture"),
    ] {
        let (status, body) = get(path).await;
        assert_eq!(status, StatusCode::OK, "{path} should return 200");
        assert!(
            body.contains(expected),
            "{path} should contain `{expected}`"
        );
        assert!(
            body.contains(&format!(
                r#"<link rel="canonical" href="https://modelrelay.io{path}""#
            )),
            "{path} missing canonical URL"
        );
    }

    let (status, _) = get("/docs/does-not-exist").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn integrate_page_focuses_on_api_curl_and_pi_provider() {
    let (status, body) = get("/integrate").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("api.modelrelay.io"));
    assert!(body.contains("/pi/modelrelay.ts"));
    assert!(body.contains("pi.registerProvider"));
    assert!(body.contains("~/.pi/agent/extensions/modelrelay.ts"));
    assert!(body.contains("~/.pi/agent/auth.json"));
    assert!(body.contains("@earendil-works/pi-coding-agent"));
    assert!(body.contains("thinkingLevelMap"));
    assert!(body.contains("reasoning_efforts"));
    assert!(body.contains("thinkingFormat"));
    assert!(body.contains("supportsReasoningEffort"));
    assert!(body.contains("contextWindow"));
    assert!(body.contains("maxTokens"));
    assert!(
        !body.contains("pi-thinking-mode")
            && !body.contains("pi-ctx-window")
            && !body.contains("MODELRELAY_CONTEXT_WINDOW"),
        "/integrate should stay fully dynamic without manual thinking/context dropdowns or env var hacks"
    );
    assert!(
        body.contains("client-codex-code")
            && body.contains("client-claude-code")
            && body.contains("/login modelrelay"),
        "/integrate should provide pre-filled terminal copy-paste setup for Pi, Codex CLI, and Claude Code"
    );
    assert!(
        !body.contains("Continue.dev") && !body.contains("Aider"),
        "/integrate should not clutter the page with legacy third-party editors"
    );
    assert!(
        !body.contains("@mariozechner/pi-coding-agent"),
        "/integrate should not use the outdated Pi npm package name"
    );

    let (pi_doc_status, pi_doc) = get("/docs/pi").await;
    assert_eq!(pi_doc_status, StatusCode::OK);
    for needle in [
        "thinkingLevelMap",
        "thinkingFormat",
        "thinkingTokenBudgetField",
        "contextWindow",
        "maxTokens",
        "supportsUsageInStreaming",
    ] {
        assert!(
            pi_doc.contains(needle),
            "/docs/pi should document {needle} for Pi thinking levels & context limits"
        );
    }
}

#[tokio::test]
async fn desktop_screenshot_assets_return_png() {
    for path in [
        "/assets/desktop-dashboard.png",
        "/assets/desktop-onboarding.png",
        "/assets/desktop-settings.png",
    ] {
        let resp = app()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path} should return 200");
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(
            bytes.len() > 1000 && &bytes[..8] == b"\x89PNG\r\n\x1a\n",
            "{path} should be a valid PNG"
        );
    }
}

#[tokio::test]
async fn sitemap_includes_downloads_and_docs_routes() {
    let (status, body) = get("/sitemap.xml").await;
    assert_eq!(status, StatusCode::OK);
    for path in &[
        "/downloads",
        "/docs",
        "/docs/api",
        "/docs/pi",
        "/docs/workers",
        "/docs/self-hosting",
        "/docs/architecture",
    ] {
        assert!(
            body.contains(&format!("<loc>https://modelrelay.io{path}</loc>")),
            "sitemap missing {path}"
        );
    }
}

// ─── OAuth 2.0 PKCE provider ──────────────────────────────────────────────

#[tokio::test]
async fn oauth_authorize_rejects_invalid_params_with_400() {
    let challenge = modelrelay_cloud::routes::oauth::compute_s256_challenge(
        "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
    );

    // Non-HTTPS non-localhost callback rejected
    let (status, _) = get_with_session(&format!(
        "/oauth/authorize?callback_url=http://evil.example/&code_challenge={challenge}&code_challenge_method=S256"
    ))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Non-S256 PKCE rejected
    let (status, _) = get_with_session(&format!(
        "/oauth/authorize?callback_url=https://chat.neuralcolumn.com/&code_challenge={challenge}&code_challenge_method=plain"
    ))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn oauth_authorize_logged_out_redirects_to_login_with_next() {
    let challenge = modelrelay_cloud::routes::oauth::compute_s256_challenge(
        "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
    );
    let uri = format!(
        "/oauth/authorize?callback_url=https%3A%2F%2Fchat.neuralcolumn.com%2F&code_challenge={challenge}&code_challenge_method=S256&state=mr.teststate&key_label=NeuralColumn+Chat"
    );
    let resp = app_with_session()
        .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let loc = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        loc.starts_with("/login?next=%2Foauth%2Fauthorize"),
        "expected redirect to /login?next=..., got: {loc}"
    );
}

#[tokio::test]
async fn login_preserves_safe_next_and_strips_open_redirect() {
    let (status, body) = get_with_session("/login?next=%2Foauth%2Fauthorize%3Fstate%3Dmr.1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#"name="next" value="/oauth/authorize?state=mr.1""#));

    let (status, body) = get_with_session("/login?next=https%3A%2F%2Fevil.example%2F").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("evil.example"));
}

#[tokio::test]
async fn oauth_token_endpoints_support_cors_preflight_and_bypass_csrf() {
    for path in ["/api/v1/auth/keys", "/oauth/token"] {
        let preflight = app()
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri(path)
                    .header("origin", "https://chat.neuralcolumn.com")
                    .header("access-control-request-method", "POST")
                    .header("access-control-request-headers", "content-type")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            preflight
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*"),
            "{path} OPTIONS must include Access-Control-Allow-Origin: *"
        );

        // POST JSON with missing verifier returns 400 JSON (NOT 403 CSRF) with CORS header
        let resp = app_with_session()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"code":"mrc_bad","code_verifier":""}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "{path} should bypass CSRF and return 400 on missing verifier"
        );
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
    }
}

#[tokio::test]
async fn oauth_authorize_deny_redirects_with_access_denied_and_state() {
    let challenge = modelrelay_cloud::routes::oauth::compute_s256_challenge(
        "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
    );
    let router = app_with_session();

    // First GET /login to acquire session cookie and CSRF token
    let login_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = login_resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .unwrap()
        .to_owned();
    let login_html = String::from_utf8(
        login_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    let csrf_marker = r#"name="_csrf" value=""#;
    let start = login_html.find(csrf_marker).unwrap() + csrf_marker.len();
    let end = login_html[start..].find('"').unwrap() + start;
    let csrf_token = &login_html[start..end];

    let form_body = format!(
        "_csrf={csrf_token}&decision=deny&callback_url=https%3A%2F%2Fchat.neuralcolumn.com%2F&code_challenge={challenge}&code_challenge_method=S256&state=mr.cancel99&key_label=NeuralColumn+Chat"
    );
    let deny_resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/authorize")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form_body))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(deny_resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        deny_resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok()),
        Some("https://chat.neuralcolumn.com/?error=access_denied&state=mr.cancel99")
    );
}

// ─── AGENTS.md & homepage agent-bootstrap section ───────────────────────────

#[tokio::test]
async fn agents_md_is_served_with_markdown_and_cors_on_both_cases() {
    for path in ["/AGENTS.md", "/agents.md"] {
        let resp = app()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "expected 200 for {path}");
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("text/markdown; charset=utf-8")
        );
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        let body = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("modelrelay-worker"));
        assert!(body.contains("max_concurrency"));
        assert!(body.contains("~/.pi/agent/extensions/modelrelay.ts"));
        assert!(body.contains("~/.pi/agent/auth.json"));
        assert!(body.contains("Claude Code"));
        assert!(body.contains("Codex"));
        assert!(body.contains("/oauth/authorize"));
        assert!(body.contains("/oauth/token"));
        assert!(body.contains("NEVER ask the user to paste an API key"));
    }
}

#[tokio::test]
async fn pi_extension_endpoint_serves_dynamic_provider_script() {
    let resp = app()
        .oneshot(
            Request::builder()
                .uri("/pi/modelrelay.ts")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/typescript; charset=utf-8")
    );
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
    let body = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains(r#"pi.registerProvider("modelrelay""#));
    assert!(body.contains("reasoning_efforts"));
    assert!(body.contains("thinkingLevelMap"));
    assert!(body.contains("contextWindow"));
    assert!(body.contains("fetchLlamaProps"));
    assert!(body.contains("fetchLmStudioCatalog"));
    assert!(body.contains("fetchOllamaShow"));
    assert!(body.contains("loginWithModelRelayOAuth"));
    assert!(body.contains("max_model_len"));
    assert!(body.contains("qwen-chat-template"));
}

#[tokio::test]
async fn landing_page_includes_agent_bootstrap_prompts_and_agents_md_link() {
    let (status, body) = get("/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("/AGENTS.md"));
    assert!(body.contains("https://modelrelay.io/AGENTS.md"));
    assert!(body.contains("https://api.modelrelay.io"));
    assert!(body.contains("Serve an LLM"));
    assert!(body.contains("Connect a Client"));
    assert!(body.contains("prompt-serve"));
    assert!(body.contains("prompt-connect"));
    assert!(body.contains("cmd-serve-claude"));
    assert!(body.contains("cmd-serve-codex"));
    assert!(body.contains("cmd-serve-pi"));
    assert!(body.contains("cmd-connect-claude"));
    assert!(body.contains("cmd-connect-codex"));
    assert!(body.contains("cmd-connect-pi"));
    assert!(!body.contains("prompt-full"));
    assert!(!body.contains("help set up modelrelay-server"));
    assert!(!body.contains("Ask me for my ModelRelay URL and API key"));
    assert!(!body.contains("my installed coding agents (Pi, Codex CLI, and/or Claude Code)"));
    assert!(body.contains("connect Pi on this machine"));

    let (setup_status, setup_body) = get("/setup").await;
    assert_eq!(setup_status, StatusCode::OK);
    assert!(setup_body.contains("setup-prompt-serve"));
    assert!(setup_body.contains("setup-cmd-claude"));
    assert!(setup_body.contains("setup-cmd-codex"));
    assert!(setup_body.contains("setup-cmd-pi"));
    assert!(setup_body.contains("https://modelrelay.io/AGENTS.md"));
    assert!(setup_body.contains("https://api.modelrelay.io"));
    assert!(!setup_body.contains("wizard-progress"));
}

#[tokio::test]
async fn every_page_of_a_site_that_is_not_the_hosted_one_names_its_own_relay() {
    let state = Arc::new(CloudState {
        db: None,
        stripe_key: None,
        webhook_secret: None,
        internal_url: None,
        internal_secret: None,
        public_relay_url: "http://relay.selfhosted.test:8080".into(),
        public_site_url: "http://ui.selfhosted.test:8000".into(),
        http_client: modelrelay_cloud::state::default_http_client(),
        admin_emails: vec![],
        rate_limiter: std::sync::Arc::new(modelrelay_cloud::state::RateLimiter::new(
            5,
            std::time::Duration::from_mins(15),
        )),
    });
    let router = routes::router(state).layer(SessionManagerLayer::new(MemoryStore::default()));

    for path in [
        "/login",
        "/docs",
        "/docs/api",
        "/docs/pi",
        "/docs/workers",
        "/docs/self-hosting",
        "/docs/architecture",
        "/downloads",
        "/integrate",
        "/terms",
        "/a-page-there-is-not",
    ] {
        let resp = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8_lossy(&body);
        // Someone following a page would otherwise send their requests,
        // and their API key, to the hosted relay.
        assert!(!body.contains("api.modelrelay.io"), "{path}");
        assert!(!body.contains("https://modelrelay.io"), "{path}");
        assert!(body.contains("</html>"), "{path}");
    }

    let page = |path: &'static str| {
        let router = router.clone();
        async move {
            let resp = router
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            String::from_utf8_lossy(&body).into_owned()
        }
    };
    let api = page("/docs/api").await;
    assert!(api.contains("http://relay.selfhosted.test:8080/v1/chat/completions"));
    // An address that is not the relay's or the site's stays as written.
    assert!(page("/terms").await.contains("support@modelrelay.io"));
}

#[tokio::test]
async fn custom_public_urls_override_landing_agents_md_and_pi_extension() {
    let state = Arc::new(CloudState {
        db: None,
        stripe_key: Some("sk_test_never_used".into()),
        webhook_secret: None,
        internal_url: None,
        internal_secret: None,
        public_relay_url: "https://relay.selfhosted.test".into(),
        public_site_url: "https://ui.selfhosted.test".into(),
        http_client: modelrelay_cloud::state::default_http_client(),
        admin_emails: vec![],
        rate_limiter: std::sync::Arc::new(modelrelay_cloud::state::RateLimiter::new(
            5,
            std::time::Duration::from_mins(15),
        )),
    });
    let router = routes::router(state);

    for (path, expected_relay, expected_site) in [
        (
            "/",
            "https://relay.selfhosted.test",
            "https://ui.selfhosted.test/AGENTS.md",
        ),
        (
            "/AGENTS.md",
            "https://relay.selfhosted.test",
            "https://ui.selfhosted.test/oauth/authorize",
        ),
        (
            "/pi/modelrelay.ts",
            "https://relay.selfhosted.test/v1",
            "https://ui.selfhosted.test",
        ),
        (
            "/setup",
            "https://relay.selfhosted.test",
            "https://ui.selfhosted.test/AGENTS.md",
        ),
    ] {
        let resp = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "expected 200 for {path}");
        let body = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            body.contains(expected_relay),
            "{path} should contain overridden relay URL `{expected_relay}`"
        );
        assert!(
            body.contains(expected_site),
            "{path} should contain overridden site URL `{expected_site}`"
        );
    }
}

#[tokio::test]
async fn dashboard_routing_enforces_session_auth_and_csrf() {
    // 1. Without a session layer, GET and POST return 503 via session_guard.
    let (status_no_sess, _) = get("/dashboard/routing").await;
    assert_eq!(status_no_sess, StatusCode::SERVICE_UNAVAILABLE);

    let (post_no_sess, _) =
        post("/dashboard/routing", "application/json", r#"{"config":{}}"#).await;
    assert_eq!(post_no_sess, StatusCode::SERVICE_UNAVAILABLE);

    // 2. With a session layer and no logged-in user, GET redirects to /login.
    let (status_unauth, _) = get_with_session("/dashboard/routing").await;
    assert_eq!(status_unauth, StatusCode::SEE_OTHER);

    // 3. With a session layer, POST without X-CSRF-Token is rejected with 403.
    let router = app_with_session();
    let resp_no_csrf = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/dashboard/routing")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"config":{}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_no_csrf.status(), StatusCode::FORBIDDEN);

    // 4. Obtain a valid session cookie + CSRF token from /login and verify
    // POST /dashboard/routing with X-CSRF-Token passes CSRF middleware and hits require_user (303).
    let login_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = login_resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .to_string();
    let login_html = String::from_utf8(
        login_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    let csrf_marker = r#"name="_csrf" value=""#;
    let start = login_html.find(csrf_marker).unwrap() + csrf_marker.len();
    let end = login_html[start..].find('"').unwrap() + start;
    let csrf_token = &login_html[start..end];

    let resp_with_csrf = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/dashboard/routing")
                .header("cookie", &cookie)
                .header("content-type", "application/json")
                .header("x-csrf-token", csrf_token)
                .body(Body::from(r#"{"config":{}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_with_csrf.status(), StatusCode::SEE_OTHER);
}
