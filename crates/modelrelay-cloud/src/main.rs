use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use tokio::net::TcpListener;
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

use modelrelay_cloud::db;
use modelrelay_cloud::routes;
use modelrelay_cloud::state::{
    self, CloudState, DEFAULT_PUBLIC_RELAY_URL, DEFAULT_PUBLIC_SITE_URL,
};

/// The first of `names` that is set to something.
fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

fn env_url_or_default(var: &str, default: &str) -> String {
    std::env::var(var)
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    // Connect to PostgreSQL (optional — app works without it)
    let pool = db::connect().await;
    if let Some(ref p) = pool {
        db::run_migrations(p).await;
    } else {
        tracing::warn!("DATABASE_URL not set — running without database");
    }

    // Stripe, for a site that sells subscriptions. Without it nothing is
    // charged and every account uses the relay.
    let stripe_key = env_first(&["STRIPE_SECRET_KEY"]);
    if stripe_key.is_none() {
        tracing::info!(
            "STRIPE_SECRET_KEY not set — nothing is charged here: every account uses the relay"
        );
    }

    // Stripe webhook secret (webhooks return 500 without it)
    let webhook_secret = env_first(&["STRIPE_WEBHOOK_SECRET"]);
    if stripe_key.is_some() && webhook_secret.is_none() {
        tracing::warn!("STRIPE_WEBHOOK_SECRET not set — webhook verification disabled");
    }

    // The relay, and the secret this service shares with it. The names with
    // ADMIN in them are the ones these had up to 0.1.15, still read.
    let internal_url = env_first(&["MODELRELAY_RELAY_URL", "MODELRELAY_ADMIN_URL"]);
    let internal_secret = env_first(&["MODELRELAY_INTERNAL_SECRET", "MODELRELAY_ADMIN_TOKEN"]);
    if internal_url.is_none() || internal_secret.is_none() {
        tracing::warn!(
            "MODELRELAY_RELAY_URL or MODELRELAY_INTERNAL_SECRET not set — accounts can sign in \
             but cannot be given API keys"
        );
    }

    let public_relay_url = env_url_or_default("PUBLIC_RELAY_URL", DEFAULT_PUBLIC_RELAY_URL);
    let public_site_url = env_url_or_default("PUBLIC_SITE_URL", DEFAULT_PUBLIC_SITE_URL);

    // Parse admin emails from env var
    let admin_emails =
        state::parse_admin_emails(&std::env::var("ADMIN_EMAILS").unwrap_or_default());
    tracing::info!(
        admin_count = admin_emails.len(),
        public_relay_url = %public_relay_url,
        public_site_url = %public_site_url,
        "cloud configuration loaded"
    );

    // Backfill admin flag for existing users (grant-only, never demote)
    if !admin_emails.is_empty()
        && let Some(ref p) = pool
    {
        match sqlx::query(
            "UPDATE users SET is_admin = true WHERE lower(email) = ANY($1) AND is_admin = false",
        )
        .bind(&admin_emails)
        .execute(p)
        .await
        {
            Ok(r) => tracing::info!(promoted = r.rows_affected(), "admin backfill complete"),
            Err(e) => tracing::error!("admin backfill failed: {e}"),
        }
    }

    // Set up session layer if we have a DB
    let session_layer = if let Some(ref p) = pool {
        let session_store = tower_sessions_sqlx_store::PostgresStore::new(p.clone());
        session_store
            .migrate()
            .await
            .inspect_err(|e| tracing::error!("session migration error: {e}"))
            .ok();

        Some(
            tower_sessions::SessionManagerLayer::new(session_store)
                .with_secure(public_site_url.starts_with("https://"))
                .with_http_only(true),
        )
    } else {
        None
    };

    let state = Arc::new(CloudState {
        db: pool,
        stripe_key,
        webhook_secret,
        internal_url,
        internal_secret,
        public_relay_url,
        public_site_url,
        http_client: state::default_http_client(),
        admin_emails,
        rate_limiter: std::sync::Arc::new(state::RateLimiter::new(
            5,
            std::time::Duration::from_mins(15),
        )),
    });

    keep_keys_in_their_accounts(Arc::clone(&state));
    // A first account made while the relay could not be reached is still
    // owed what the relay kept before it had accounts.
    routes::hand_the_first_account_what_the_relay_held(Arc::clone(&state));

    let mut app = Router::new()
        .merge(routes::router(state))
        .layer(TraceLayer::new_for_http());

    if let Some(layer) = session_layer {
        app = app.layer(layer);
    }

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8000);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("listening on {addr}");

    let listener = TcpListener::bind(addr).await.expect("failed to bind");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("server error");
}

/// Each user's API keys belong to that user's account on the relay. Keys
/// made before the relay had accounts are put there now. The relay may
/// still be starting, so this keeps trying until it has answered for every
/// key.
fn keep_keys_in_their_accounts(state: Arc<CloudState>) {
    tokio::spawn(async move {
        let mut wait = std::time::Duration::from_secs(2);
        loop {
            match routes::reconcile_key_accounts(&state).await {
                Ok(placed) => {
                    tracing::info!(placed, "API keys are in their users' accounts on the relay");
                    break;
                }
                Err(error) => {
                    tracing::warn!(
                        error,
                        retry_in_secs = wait.as_secs(),
                        "could not put every API key in its user's account on the relay"
                    );
                }
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(std::time::Duration::from_mins(5));
        }
    });
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install CTRL+C handler");
    };

    #[cfg(unix)]
    let sigterm = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let sigterm = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = sigterm => {},
    }

    tracing::info!("shutdown signal received");
}
