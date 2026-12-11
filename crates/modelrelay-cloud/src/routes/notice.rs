//! What a form says once it has been sent: one line, shown once, on the
//! page the form was on.
//!
//! A form that worked says what it did. A form that could not be acted on
//! sends its reader back to where they were with the reason, instead of to
//! a page of its own that they then have to find their way back from.

use axum::response::{IntoResponse, Redirect, Response};
use serde::{Deserialize, Serialize};
use tower_sessions::Session;

const KEY: &str = "notice";

/// One line for the next page the session is shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Notice {
    pub text: String,
    /// Whether it says something could not be done.
    pub error: bool,
}

async fn leave(session: &Session, text: &str, error: bool) {
    let notice = Notice {
        text: text.to_string(),
        error,
    };
    if let Err(e) = session.insert(KEY, notice).await {
        tracing::warn!("could not keep a notice for the next page: {e}");
    }
}

/// Goes to `to`, which then says what was done.
pub(super) async fn done(session: &Session, to: &str, text: &str) -> Response {
    leave(session, text, false).await;
    Redirect::to(to).into_response()
}

/// Goes back to `to`, which then says why nothing was done.
pub(super) async fn failed(session: &Session, to: &str, text: &str) -> Response {
    leave(session, text, true).await;
    Redirect::to(to).into_response()
}

/// The line left for this page, which is then gone: it is said once.
pub(super) async fn take(session: &Session) -> Option<Notice> {
    session.remove::<Notice>(KEY).await.ok().flatten()
}
