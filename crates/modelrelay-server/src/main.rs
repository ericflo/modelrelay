use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{HeaderName, HeaderValue, Method};
use clap::{CommandFactory, Parser};
use clap_complete::{Shell, generate};
use modelrelay_fleet::cloud::HttpConnector;
use modelrelay_fleet::{
    DEFAULT_WORKER_URLS, FileFleetStore, Fleet, FleetConfig, FleetStore, MemoryFleetStore,
    SecretBox,
};
use modelrelay_server::{
    ApiKeyStore, CoreRelay, FileRoutingConfigStore, FleetHttpOptions, InMemoryApiKeyStore,
    InMemoryRoutingConfigStore, ProviderQueuePolicy, ProxyHttpApp, ProxyServerCore,
    RoutingConfigStore, WorkerSocketApp,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer, ExposeHeaders};
use tracing_subscriber::EnvFilter;

const CANCELLED_REQUEST_REAP_GRACE: Duration = Duration::from_secs(5);
const WORKER_AUTH_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(15);
const GRACEFUL_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

/// Remote LLM worker proxy server.
///
/// Accepts provider-compatible inference requests and routes them to remote
/// workers over WebSocket, where those workers speak to local model servers.
///
/// Everything on a relay belongs to an account. A worker joins with an API
/// key of its account and a request carries one; the relay serves nothing
/// to anyone without. Accounts and their keys are made on the dashboard
/// (`modelrelay-cloud`), which runs beside the relay and shares
/// `MODELRELAY_INTERNAL_SECRET` with it.
#[derive(Parser, Debug)]
#[command(name = "modelrelay-server", version)]
#[allow(clippy::struct_excessive_bools)]
struct Args {
    /// Address to listen on
    #[arg(long, env = "LISTEN_ADDR", default_value = "127.0.0.1:8080")]
    listen: String,

    /// Provider name used for worker routing and request dispatch
    #[arg(long, env = "PROVIDER_NAME", default_value = "local")]
    provider: String,

    /// Maximum number of requests that may be queued (0 = unlimited)
    #[arg(long, env = "MAX_QUEUE_LEN", default_value = "100")]
    max_queue_len: usize,

    /// Seconds before a queued request times out (0 = no timeout)
    #[arg(long, env = "QUEUE_TIMEOUT_SECS", default_value = "30")]
    queue_timeout: u64,

    /// Seconds before an in-flight HTTP request (or streaming chunk gap) times out (0 = no timeout)
    #[arg(long, env = "REQUEST_TIMEOUT_SECS", default_value = "300")]
    request_timeout: u64,

    /// Maximum HTTP request body size in MiB
    #[arg(long, env = "MAX_BODY_MB", default_value = "64")]
    max_body_mb: usize,

    /// Maximum WebSocket frame/message size in MiB for worker traffic.
    /// Defaults to `2 * MAX_BODY_MB + 1` MiB to cover JSON envelope and escaping overhead.
    #[arg(long, env = "MAX_WS_MESSAGE_MB")]
    max_ws_message_mb: Option<usize>,

    /// Log level filter (e.g. info, debug, warn, error, or a directive like
    /// `modelrelay_server=debug`). Overridden by `RUST_LOG` if set.
    #[arg(long, env = "LOG_LEVEL", default_value = "info")]
    log_level: String,

    /// The secret the dashboard (`modelrelay-cloud`) presents to this relay
    /// to make API keys for its accounts and show each account its own
    /// workers, models and settings. Set the same value on both. It is a
    /// link between the two programs, not a login: it acts for no account,
    /// and no worker or request is accepted with it. Without it `/admin/*`
    /// answers nothing and no API key can be made.
    #[arg(long, env = "MODELRELAY_INTERNAL_SECRET", hide_env_values = true)]
    internal_secret: Option<String>,

    /// Comma-separated allowed CORS origins (e.g. `https://modelrelay.io,http://localhost:3000`)
    /// or `*` for wildcard, for `/v1/*` and `/health`. When unset, any origin may make
    /// browser inference requests. `/admin/*` never allows another origin.
    #[arg(long, env = "CORS_ALLOWED_ORIGINS")]
    cors_allowed_origins: Option<String>,

    /// Trust `X-Forwarded-For` / `Forwarded` headers for worker auth rate limiting.
    /// Only enable behind a trusted reverse proxy.
    #[arg(long, env = "TRUST_PROXY_HEADERS", default_value = "false")]
    trust_proxy_headers: bool,

    /// `PostgreSQL` connection URL: where API keys, routing settings and the
    /// GPU fleet's state are kept. If unset, keys are stored in memory and
    /// lost on restart, which is only good for trying the relay out.
    #[arg(long, env = "DATABASE_URL")]
    database_url: Option<String>,

    /// Optional JSON file path for persisting routing group configurations
    /// without `DATABASE_URL`.
    #[arg(long, env = "ROUTING_CONFIG_PATH")]
    routing_config: Option<String>,

    /// The URL rented GPU instances use to reach this relay, such as
    /// `https://relay.example.com`. Virtual models rent nothing without it.
    #[arg(long, env = "MODELRELAY_PUBLIC_URL")]
    public_url: Option<String>,

    /// JSON file that holds the GPU fleet's state (virtual models, cloud keys,
    /// rentals) when `DATABASE_URL` is not set. With neither, the state lives
    /// in memory and nothing is rented.
    #[arg(long, env = "MODELRELAY_FLEET_STATE")]
    fleet_state: Option<String>,

    /// Passphrase that encrypts GPU cloud keys at rest. Without it they are
    /// stored as given. Changing it makes stored keys unreadable.
    #[arg(long, env = "MODELRELAY_SECRETS_KEY", hide_env_values = true)]
    secrets_key: Option<String>,

    /// URL rented instances download `modelrelay-worker` from when their image
    /// has none, tried before the GitHub release.
    #[arg(long, env = "MODELRELAY_FLEET_WORKER_URL")]
    fleet_worker_url: Option<String>,

    /// Path of a `modelrelay-worker` binary for Linux x86-64 that this relay
    /// serves to its rented instances, tried before the GitHub release.
    #[arg(long, env = "MODELRELAY_FLEET_WORKER_BINARY")]
    fleet_worker_binary: Option<String>,

    /// Probe the local server's `/health` endpoint and exit 0 if healthy (1 otherwise).
    /// Useful for container `HEALTHCHECK` probes in scratch/distroless images without curl.
    #[arg(long)]
    healthcheck: bool,

    /// Generate shell completion script for the given shell and exit
    #[arg(long, value_name = "SHELL", hide = true)]
    completions: Option<Shell>,
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() {
    let mut args = Args::parse();

    if args.healthcheck {
        let exit_code = run_healthcheck(&args.listen).await;
        std::process::exit(exit_code);
    }

    if let Some(shell) = args.completions {
        generate(
            shell,
            &mut Args::command(),
            "modelrelay-server",
            &mut std::io::stdout(),
        );
        return;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&args.log_level)),
        )
        .init();

    let internal_secret = internal_secret(args.internal_secret.take());
    warn_of_settings_no_longer_read();

    let core = Arc::new(Mutex::new(ProxyServerCore::new()));

    let max_queue_len = if args.max_queue_len == 0 {
        usize::MAX
    } else {
        args.max_queue_len
    };

    let queue_timeout_ticks = if args.queue_timeout == 0 {
        None
    } else {
        Some(args.queue_timeout)
    };

    let default_policy = ProviderQueuePolicy {
        max_queue_len,
        queue_timeout_ticks,
    };

    {
        let mut guard = core.lock().await;
        guard.set_default_queue_policy(default_policy);
        guard.configure_provider_queue(&args.provider, default_policy);
    }

    let (api_key_store, routing_config_store, database_fleet_store) =
        build_stores(args.database_url.as_deref(), args.routing_config.as_deref()).await;

    let fleet = open_fleet(
        &core,
        database_fleet_store,
        FleetArgs {
            public_url: args.public_url.as_deref(),
            state_path: args.fleet_state.as_deref(),
            secrets_key: args.secrets_key.as_deref(),
            worker_url: args.fleet_worker_url.as_deref(),
            worker_binary: args.fleet_worker_binary.as_deref(),
        },
    )
    .await;
    let fleet_options = FleetHttpOptions {
        worker_binary: args.fleet_worker_binary.as_deref().map(Into::into),
    };

    match routing_config_store.load_all().await {
        Ok(configs) => {
            if !configs.is_empty() {
                tracing::info!(scopes = configs.len(), "loaded persisted routing configs");
            }
            core.lock().await.load_routing_configs(configs);
        }
        Err(error) => {
            tracing::warn!(error = %error, "failed to load persisted routing configs; using defaults");
        }
    }

    let max_body_mb = args.max_body_mb.max(1);
    let max_body_bytes = max_body_mb.saturating_mul(1024 * 1024);
    let max_ws_message_bytes = args.max_ws_message_mb.map_or_else(
        || modelrelay_protocol::ws_message_limit_for_http_body(max_body_bytes),
        |mb| mb.max(1).saturating_mul(1024 * 1024),
    );
    if max_ws_message_bytes < max_body_bytes {
        tracing::warn!(
            max_body_bytes,
            max_ws_message_bytes,
            "MAX_WS_MESSAGE_MB is smaller than MAX_BODY_MB; requests whose encoded WebSocket envelope exceeds max_ws_message_bytes will be rejected with HTTP 413"
        );
    }
    core.lock()
        .await
        .set_max_ws_message_bytes(max_ws_message_bytes);

    let worker_socket_app = WorkerSocketApp::new(Arc::clone(&core))
        .with_api_key_store(Arc::clone(&api_key_store))
        .with_auth_rate_limit_cooldown(WORKER_AUTH_RATE_LIMIT_COOLDOWN)
        .with_trust_proxy_headers(args.trust_proxy_headers)
        .with_max_ws_message_bytes(max_ws_message_bytes);

    let public_cors = build_cors_layer(args.cors_allowed_origins.as_deref());
    let request_timeout =
        (args.request_timeout > 0).then(|| Duration::from_secs(args.request_timeout));

    let http_app = ProxyHttpApp::new(Arc::clone(&core))
        .with_models_provider(&args.provider)
        .with_worker_socket_app(worker_socket_app)
        .with_internal_secret(internal_secret)
        .with_api_key_store(api_key_store)
        .with_routing_config_store(routing_config_store)
        .with_request_timeout(request_timeout)
        .with_max_body_bytes(max_body_bytes)
        .with_max_ws_message_bytes(max_ws_message_bytes)
        .with_public_cors(public_cors)
        .with_legacy_models_probe(true);
    let http_app = match &fleet {
        Some(fleet) => http_app.with_fleet(Arc::clone(fleet), fleet_options),
        None => http_app,
    };

    let router = http_app.router();

    // Always run maintenance loop to expire queued timeouts, reap unacknowledged
    // cancelled requests, and expire graceful shutdown deadlines.
    spawn_maintenance_loop(Arc::clone(&core));

    // The fleet's reconcile loop. Rented instances outlive the relay: they
    // are found again in the stored state when it comes back.
    if let Some(fleet) = fleet {
        tokio::spawn(fleet.run(std::future::pending()));
    }

    let listener = tokio::net::TcpListener::bind(&args.listen)
        .await
        .unwrap_or_else(|e| panic!("Failed to bind to {}: {e}", args.listen));

    let queue_timeout_display = display_timeout(args.queue_timeout);
    let request_timeout_display = display_timeout(args.request_timeout);
    let max_queue_display = if args.max_queue_len == 0 {
        "unlimited".to_string()
    } else {
        args.max_queue_len.to_string()
    };
    tracing::info!(
        listen = %args.listen,
        provider = %args.provider,
        queue_timeout = %queue_timeout_display,
        request_timeout = %request_timeout_display,
        max_queue_len = %max_queue_display,
        max_body_mb,
        max_body_bytes,
        max_ws_message_bytes,
        trust_proxy_headers = args.trust_proxy_headers,
        "modelrelay-server starting"
    );

    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(Arc::clone(&core)))
    .await
    .expect("server error");
}

/// The cross-origin rules of `/v1/*` and `/health`, which browsers call with
/// an API key. `/admin/*` gets none: only the dashboard service calls it,
/// from a server.
fn build_cors_layer(configured_origins: Option<&str>) -> Option<CorsLayer> {
    // DELETE is for `/v1/virtual-models` and `/v1/fleet`, managed with an API key.
    let public_methods = AllowMethods::list([
        Method::GET,
        Method::POST,
        Method::PUT,
        Method::DELETE,
        Method::OPTIONS,
    ]);
    let public_headers = AllowHeaders::list([
        HeaderName::from_static("accept"),
        HeaderName::from_static("authorization"),
        HeaderName::from_static("content-type"),
        HeaderName::from_static("x-api-key"),
        HeaderName::from_static("x-model"),
        HeaderName::from_static("x-provider"),
        HeaderName::from_static("x-modelrelay-debug"),
        HeaderName::from_static("anthropic-version"),
        HeaderName::from_static("anthropic-beta"),
        HeaderName::from_static("anthropic-dangerous-direct-browser-access"),
        HeaderName::from_static("http-referer"),
        HeaderName::from_static("x-title"),
        HeaderName::from_static("x-client-request-id"),
        HeaderName::from_static("x-session-affinity"),
        HeaderName::from_static("session_id"),
        HeaderName::from_static("x-session-id"),
        HeaderName::from_static("x-stainless-lang"),
        HeaderName::from_static("x-stainless-package-version"),
        HeaderName::from_static("x-stainless-os"),
        HeaderName::from_static("x-stainless-arch"),
        HeaderName::from_static("x-stainless-runtime"),
        HeaderName::from_static("x-stainless-runtime-version"),
        HeaderName::from_static("x-stainless-retry-count"),
        HeaderName::from_static("x-stainless-timeout"),
        HeaderName::from_static("x-stainless-helper-method"),
    ]);
    let public_expose = ExposeHeaders::list([
        HeaderName::from_static("x-modelrelay-worker"),
        HeaderName::from_static("x-modelrelay-route-reason"),
        HeaderName::from_static("x-modelrelay-prefix-match-bytes"),
    ]);

    let origin = match configured_origins.map(str::trim) {
        Some("" | "none") => return None,
        // With nothing configured, any origin may make inference requests.
        Some("*") | None => AllowOrigin::any(),
        Some(list) => {
            let origins: Vec<HeaderValue> = list
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .filter_map(|origin| match HeaderValue::from_str(origin) {
                    Ok(value) => Some(value),
                    Err(error) => {
                        tracing::warn!(origin = %origin, error = %error, "ignoring invalid CORS origin");
                        None
                    }
                })
                .collect();
            if origins.is_empty() {
                return None;
            }
            AllowOrigin::list(origins)
        }
    };
    Some(
        CorsLayer::new()
            .allow_origin(origin)
            .allow_methods(public_methods)
            .allow_headers(public_headers)
            .expose_headers(public_expose),
    )
}

/// The secret shared with the dashboard. `MODELRELAY_ADMIN_TOKEN` is the
/// name it had up to 0.1.15, still read so that a relay and dashboard set
/// up before then keep talking to each other.
fn internal_secret(configured: Option<String>) -> Option<String> {
    let secret = configured
        .or_else(|| std::env::var("MODELRELAY_ADMIN_TOKEN").ok())
        .map(|secret| secret.trim().to_string())
        .filter(|secret| !secret.is_empty());
    if secret.is_none() {
        tracing::warn!(
            "MODELRELAY_INTERNAL_SECRET is not set: no dashboard can reach this relay, so no \
             account can be given an API key and nothing will be served. Set the same value \
             here and on modelrelay-cloud"
        );
    }
    secret
}

/// Says so when a setting from before accounts is still in the
/// environment, so that nobody thinks it does something.
fn warn_of_settings_no_longer_read() {
    const GONE: [(&str, &str); 4] = [
        (
            "WORKER_SECRET",
            "a worker joins with an API key of its account: start it with --api-key",
        ),
        (
            "MODELRELAY_REQUIRE_API_KEYS",
            "every request needs an API key, always",
        ),
        (
            "MODELRELAY_BOOTSTRAP_API_KEY",
            "API keys are made on the dashboard, by the account they belong to",
        ),
        (
            "MODELRELAY_BOOTSTRAP_API_KEY_ACCOUNT",
            "API keys are made on the dashboard, by the account they belong to",
        ),
    ];
    for (name, instead) in GONE {
        if std::env::var_os(name).is_some() {
            tracing::warn!(setting = name, "this setting is no longer read: {instead}");
        }
    }
}

async fn run_healthcheck(listen: &str) -> i32 {
    let target = listen
        .replace("0.0.0.0:", "127.0.0.1:")
        .replace("[::]:", "[::1]:");
    let probe = async {
        let mut stream = tokio::net::TcpStream::connect(&target).await.ok()?;
        let request = "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut buf = [0_u8; 256];
        let n = stream.read(&mut buf).await.ok()?;
        let head = std::str::from_utf8(&buf[..n]).ok()?;
        let status_line = head.lines().next()?;
        if status_line.contains(" 200 ") {
            Some(())
        } else {
            None
        }
    };

    match tokio::time::timeout(Duration::from_secs(5), probe).await {
        Ok(Some(())) => 0,
        _ => 1,
    }
}

fn display_timeout(seconds: u64) -> String {
    if seconds == 0 {
        "none".to_string()
    } else {
        format!("{seconds}s")
    }
}

struct FleetArgs<'a> {
    public_url: Option<&'a str>,
    state_path: Option<&'a str>,
    secrets_key: Option<&'a str>,
    worker_url: Option<&'a str>,
    worker_binary: Option<&'a str>,
}

/// Opens the GPU fleet over whichever store this deployment has, and lets
/// the core wake it when a request waits for a virtual model.
///
/// A fleet whose state cannot be read is left out, with an error in the log:
/// the relay still proxies for its connected workers, which matters more
/// than virtual models do. Machines it rented earlier end themselves once
/// they have gone unanswered for long enough.
async fn open_fleet(
    core: &Arc<Mutex<ProxyServerCore>>,
    database_store: Option<Arc<dyn FleetStore>>,
    args: FleetArgs<'_>,
) -> Option<Arc<Fleet>> {
    let filled = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    };
    let (store, ephemeral): (Arc<dyn FleetStore>, bool) = match (
        database_store,
        filled(args.state_path),
    ) {
        (Some(store), _) => {
            tracing::info!("fleet state: postgres-backed");
            (store, false)
        }
        (None, Some(path)) => match FileFleetStore::open(&path) {
            Ok(store) => {
                tracing::info!(path = %path, "fleet state: json file-backed");
                (Arc::new(store), false)
            }
            Err(error) => {
                tracing::error!(path = %path, error = %error, "virtual models are off: the fleet state file cannot be opened");
                return None;
            }
        },
        (None, None) => (Arc::new(MemoryFleetStore::new()), true),
    };

    let public_url = filled(args.public_url).map(|url| url.trim_end_matches('/').to_string());
    let mut worker_urls = Vec::new();
    worker_urls.extend(filled(args.worker_url));
    if filled(args.worker_binary).is_some()
        && let Some(public_url) = &public_url
    {
        worker_urls.push(format!("{public_url}/v1/fleet/worker"));
    }
    worker_urls.extend(DEFAULT_WORKER_URLS.map(str::to_string));

    let secrets = SecretBox::new(filled(args.secrets_key).as_deref());
    let fleet = match Fleet::open(
        FleetConfig {
            public_url,
            ephemeral,
            worker_urls,
            ..FleetConfig::default()
        },
        store,
        Arc::new(HttpConnector::new()),
        secrets,
        Arc::new(CoreRelay::new(Arc::clone(core))),
    )
    .await
    {
        Ok(fleet) => fleet,
        Err(error) => {
            tracing::error!(error = %error, "virtual models are off: the fleet state cannot be loaded");
            return None;
        }
    };

    if let Some(reason) = fleet.halt() {
        tracing::info!(reason, "virtual models: nothing will be rented");
    } else {
        tracing::info!("virtual models: GPU instances are rented on demand");
    }
    core.lock().await.set_demand_notifier(fleet.waker());
    Some(fleet)
}

async fn build_stores(
    database_url: Option<&str>,
    routing_config_path: Option<&str>,
) -> (
    Arc<dyn ApiKeyStore>,
    Arc<dyn RoutingConfigStore>,
    Option<Arc<dyn FleetStore>>,
) {
    match database_url {
        #[cfg(feature = "postgres")]
        Some(url) => {
            let pool = connect_postgres_with_retry(url).await;
            sqlx::migrate!("./migrations")
                .run(&pool)
                .await
                .expect("failed to run server migrations");
            let key_store = modelrelay_server::PostgresApiKeyStore::new(pool.clone());
            let routing_store = modelrelay_server::PostgresRoutingConfigStore::new(pool.clone());
            let fleet_store = modelrelay_server::PostgresFleetStore::new(pool);
            tracing::info!("stores: api keys + routing configs postgres-backed");
            (
                Arc::new(key_store),
                Arc::new(routing_store),
                Some(Arc::new(fleet_store)),
            )
        }
        #[cfg(not(feature = "postgres"))]
        Some(_) => {
            panic!("DATABASE_URL set but server was compiled without the `postgres` feature");
        }
        None => {
            tracing::warn!(
                "DATABASE_URL not set \u{2014} API keys are kept in memory and lost on restart, \
                 while the dashboard keeps its accounts: use this only to try the relay out"
            );
            let routing_store: Arc<dyn RoutingConfigStore> = match routing_config_path {
                Some(path) if !path.trim().is_empty() => {
                    tracing::info!(path = %path, "routing config store: json file-backed");
                    Arc::new(FileRoutingConfigStore::new(path.trim()))
                }
                _ => Arc::new(InMemoryRoutingConfigStore::new()),
            };
            (Arc::new(InMemoryApiKeyStore::new()), routing_store, None)
        }
    }
}

#[cfg(feature = "postgres")]
async fn connect_postgres_with_retry(url: &str) -> sqlx::PgPool {
    let mut attempt = 0_u32;
    let max_attempts = 5_u32;
    loop {
        attempt += 1;
        match sqlx::PgPool::connect(url).await {
            Ok(pool) => return pool,
            Err(error) if attempt < max_attempts => {
                let delay_secs = 1_u64 << (attempt - 1);
                tracing::warn!(
                    attempt,
                    max_attempts,
                    delay_secs,
                    error = %error,
                    "failed to connect to DATABASE_URL; retrying"
                );
                tokio::time::sleep(Duration::from_secs(delay_secs)).await;
            }
            Err(error) => {
                panic!("failed to connect to DATABASE_URL after {max_attempts} attempts: {error}");
            }
        }
    }
}

/// Spawn a background maintenance task to expire queued requests, reap
/// unacknowledged cancelled requests, and expire graceful shutdown deadlines.
fn spawn_maintenance_loop(core: Arc<Mutex<ProxyServerCore>>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let now = Instant::now();
            let (failures, reaped) = {
                let mut guard = core.lock().await;
                let failures = guard.expire_queue_timeouts(now);
                let reaped = guard.expire_cancelled_requests(now, CANCELLED_REQUEST_REAP_GRACE);
                let _ = guard.expire_graceful_shutdown(now);
                guard.sweep_routing_state(now);
                (failures, reaped)
            };
            for failure in &failures {
                tracing::debug!(
                    request_id = %failure.request_id,
                    "queued request timed out"
                );
            }
            for request_id in &reaped {
                tracing::warn!(
                    request_id = %request_id,
                    "reaped unacknowledged cancelled request"
                );
            }
        }
    });
}

async fn shutdown_signal(core: Arc<Mutex<ProxyServerCore>>) {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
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

    tracing::info!("shutdown signal received; draining connected workers");
    {
        let mut guard = core.lock().await;
        let _ = guard.begin_graceful_shutdown(
            Some("server shutting down"),
            GRACEFUL_SHUTDOWN_DRAIN_TIMEOUT,
        );
    }

    let deadline = Instant::now() + GRACEFUL_SHUTDOWN_DRAIN_TIMEOUT + Duration::from_secs(1);
    while Instant::now() < deadline {
        let remaining = {
            let mut guard = core.lock().await;
            let _ = guard.expire_graceful_shutdown(Instant::now());
            guard.connected_worker_count()
        };
        if remaining == 0 {
            tracing::info!("all workers drained cleanly");
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    tracing::warn!("graceful shutdown drain deadline reached; exiting");
}
