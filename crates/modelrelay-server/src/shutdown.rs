//! Stopping the relay.
//!
//! A relay that is told to stop is usually being replaced, and where one
//! takes the place of another (a restarted service, a rollout that ends the
//! old one first) the new relay cannot start until the old one has gone. How
//! long stopping takes is how long nobody is served, so it is kept to
//! seconds:
//!
//! 1. Every request waiting in a queue is answered `503` with `Retry-After`,
//!    and so is any that arrives from then on. A queued request waits for a
//!    worker, for many minutes when its model is still starting, and this
//!    relay will have none to give it.
//! 2. Connected workers are asked to finish what they have and leave, and are
//!    given [`Timing::worker_drain`] to do it. A request still unfinished
//!    then fails as it does whenever its worker is lost. A worker that asks
//!    to join meanwhile is answered `503` too, and tries again as it does
//!    whenever the relay is away.
//! 3. Connections still open after that are given [`Timing::linger`], and then
//!    the relay leaves anyway.

use std::{future::Future, future::IntoFuture, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    http::{HeaderValue, StatusCode, header::RETRY_AFTER},
    response::{IntoResponse, Response},
};
use tokio::{net::TcpListener, sync::Mutex, time::Instant};

use crate::ProxyServerCore;

/// What a request answered because the relay is stopping is told to wait
/// before it asks again, in seconds: long enough for the relay that takes
/// this one's place to be answering.
pub const RETRY_AFTER_SECS: u64 = 10;

/// What a relay that is stopping says to it.
pub const RETRY_MESSAGE: &str = "The relay is restarting, retry shortly";

/// `503` with `Retry-After`, for whoever asks a relay that is stopping for
/// something it no longer gives.
pub(crate) fn retry_shortly() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(RETRY_AFTER, HeaderValue::from(RETRY_AFTER_SECS))],
        format!("{RETRY_MESSAGE}\n"),
    )
        .into_response()
}

/// How long each step of stopping may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// How long connected workers have to finish their requests and leave.
    pub worker_drain: Duration,
    /// How long connections still open are given after that.
    pub linger: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            worker_drain: Duration::from_secs(15),
            linger: Duration::from_secs(5),
        }
    }
}

/// Serves `router` on `listener` until `stop` resolves, then stops as the
/// module describes, within `timing`.
///
/// # Errors
///
/// Returns the listener's error if serving fails.
pub async fn serve_until(
    listener: TcpListener,
    router: Router,
    core: Arc<Mutex<ProxyServerCore>>,
    stop: impl Future<Output = ()> + Send + 'static,
    timing: Timing,
) -> std::io::Result<()> {
    let (wound_down, mut wound_down_seen) = tokio::sync::oneshot::channel::<()>();
    let serve = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        stop.await;
        wind_down(&core, timing.worker_drain).await;
        let _ = wound_down.send(());
    })
    .into_future();

    // From the moment the workers have drained, the server only waits for
    // open connections to close. That wait has no end of its own.
    let lingered = async {
        if (&mut wound_down_seen).await.is_ok() {
            tokio::time::sleep(timing.linger).await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    tokio::select! {
        served = serve => served,
        () = lingered => {
            tracing::warn!(
                linger_secs = timing.linger.as_secs_f64(),
                "connections were still open after the workers drained; leaving anyway"
            );
            Ok(())
        }
    }
}

/// Answers what is queued and drains the workers.
async fn wind_down(core: &Mutex<ProxyServerCore>, worker_drain: Duration) {
    {
        let mut guard = core.lock().await;
        let answered = guard.stop_queueing();
        tracing::info!(
            queued_requests = answered.len(),
            "told to stop: queued requests are told to retry; draining connected workers"
        );
        let _ = guard.begin_graceful_shutdown(Some("server shutting down"), worker_drain);
    }

    let deadline = Instant::now() + worker_drain + Duration::from_secs(1);
    let drained = loop {
        let remaining = {
            let mut guard = core.lock().await;
            let _ = guard.expire_graceful_shutdown(std::time::Instant::now());
            guard.connected_worker_count()
        };
        if remaining == 0 {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    // A request a leaving worker gave back has nowhere to wait either.
    let _ = core.lock().await.stop_queueing();

    if drained {
        tracing::info!("all workers drained cleanly");
    } else {
        tracing::warn!("workers were still connected at the drain deadline; leaving");
    }
}
