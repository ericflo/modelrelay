//! The HTTP client the cloud modules share.
//!
//! Two rules matter here. Reads are retried on rate limits, server errors and
//! dropped connections; calls that spend money are sent exactly once, because
//! a retry could rent twice. And redirects are never followed, because a
//! redirect would carry the API key to another host.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, Shared, WeakShared};
use modelrelay_protocol::fleet_api::CloudKind;
use reqwest::Method;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep_until};

use super::CloudError;

pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_READ_ATTEMPTS: u32 = 3;
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

type WeakRead<V> = WeakShared<BoxFuture<'static, V>>;
pub(super) type SharedRead<V> = Shared<BoxFuture<'static, V>>;

/// Shares matching reads only while callers are waiting. Each caller owns
/// its own deadline. Dropping the last caller cancels the underlying read.
#[derive(Debug)]
pub(super) struct PendingReads<K, V>(std::sync::Mutex<HashMap<K, PendingRead<V>>>);

#[derive(Debug)]
struct PendingRead<V> {
    started: Instant,
    read: WeakRead<V>,
}

impl<K: Eq + Hash + Clone, V: Clone> PendingReads<K, V> {
    pub(super) fn new() -> Self {
        Self(std::sync::Mutex::default())
    }

    /// After a provider write, subsequent callers need a new read. Existing
    /// callers still own their futures and can finish the old read.
    pub(super) fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// A lookup already started since the refusal can serve the replacement search.
    pub(super) fn discard_before(&self, since: Instant) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, pending| pending.started >= since);
    }

    pub(super) fn get_or_start<F>(&self, key: K, start: impl FnOnce(K) -> F) -> SharedRead<V>
    where
        F: Future<Output = V> + Send + 'static,
    {
        let mut pending = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(read) = pending.get(&key).and_then(|entry| entry.read.upgrade())
            && read.peek().is_none()
        {
            return read;
        }
        pending.retain(|_, entry| {
            entry
                .read
                .upgrade()
                .is_some_and(|read| read.peek().is_none())
        });
        let started = Instant::now();
        let read = start(key.clone()).boxed().shared();
        if let Some(weak) = read.downgrade() {
            pending.insert(
                key,
                PendingRead {
                    started,
                    read: weak,
                },
            );
        }
        read
    }
}

pub(super) fn build_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("modelrelay-fleet/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_default()
}

/// A provider's answer: the status and the body as JSON (`Null` when the
/// body is empty or not JSON).
#[derive(Debug, Clone)]
pub(super) struct Reply {
    pub status: u16,
    pub json: Value,
}

impl Reply {
    pub(super) const fn ok(&self) -> bool {
        self.status >= 200 && self.status < 300
    }

    /// The provider's own error text, from whichever field it uses.
    pub(super) fn detail(&self) -> String {
        for key in ["detail", "msg", "message", "error", "title"] {
            match self.json.get(key) {
                Some(Value::String(text)) if !text.is_empty() => return truncate(text, 400),
                Some(Value::Null) | None => {}
                Some(other) => {
                    let text = other.to_string();
                    if text != "\"\"" && text != "{}" && text != "[]" {
                        return truncate(&text, 400);
                    }
                }
            }
        }
        match &self.json {
            Value::Null => "no detail".to_string(),
            other => truncate(&other.to_string(), 400),
        }
    }

    /// Turns a non-2xx reply into the error a read should return.
    pub(super) fn into_error(self) -> CloudError {
        let detail = self.detail();
        match self.status {
            401 | 403 => CloudError::Auth(detail),
            status => CloudError::Api { status, detail },
        }
    }
}

/// A request that did not produce an HTTP answer.
#[derive(Debug, Clone)]
pub(super) struct SendFailure {
    /// True when it is certain the request never left: the connection was
    /// never made. A paid call that failed this way rented nothing.
    pub not_sent: bool,
    pub detail: String,
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// One cloud's API: a base URL and the header that carries the key.
#[derive(Debug)]
pub(super) struct Api {
    client: reqwest::Client,
    cloud: CloudKind,
    base: String,
    auth_header: &'static str,
    auth_value: String,
    throttle: Option<Throttle>,
}

impl Api {
    pub(super) fn new(
        client: reqwest::Client,
        cloud: CloudKind,
        base: &str,
        auth_header: &'static str,
        auth_value: String,
    ) -> Self {
        Self {
            client,
            cloud,
            base: base.trim_end_matches('/').to_string(),
            auth_header,
            auth_value,
            throttle: None,
        }
    }

    /// Spaces every request at least `interval` apart.
    pub(super) fn with_min_interval(mut self, interval: Duration) -> Self {
        self.throttle = Some(Throttle::new(interval));
        self
    }

    /// Sends one request, once.
    pub(super) async fn send_once(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        extra_header: Option<(&str, &str)>,
    ) -> Result<Reply, SendFailure> {
        if let Some(throttle) = &self.throttle {
            throttle.wait().await;
        }
        let url = format!("{}{path}", self.base);
        let mut request = self
            .client
            .request(method, &url)
            .header(self.auth_header, &self.auth_value)
            .header("accept", "application/json");
        let custom_content_type = extra_header
            .filter(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value);
        if let Some((name, value)) = extra_header
            && custom_content_type.is_none()
        {
            request = request.header(name, value);
        }
        if let Some(body) = body {
            if let Some(content_type) = custom_content_type {
                let payload = serde_json::to_vec(body).map_err(|error| SendFailure {
                    not_sent: true,
                    detail: error.to_string(),
                })?;
                request = request.header("content-type", content_type).body(payload);
            } else {
                request = request.json(body);
            }
        } else if let Some(content_type) = custom_content_type {
            request = request.header("content-type", content_type);
        }
        let response = request.send().await.map_err(|error| SendFailure {
            not_sent: error.is_connect(),
            // `without_url` keeps query strings, which can carry IDs, out of logs.
            detail: error.without_url().to_string(),
        })?;
        let status = response.status().as_u16();
        let bytes = response.bytes().await.map_err(|error| SendFailure {
            not_sent: false,
            detail: error.without_url().to_string(),
        })?;
        if bytes.len() > MAX_BODY_BYTES {
            return Err(SendFailure {
                not_sent: false,
                detail: format!("{} answered with more than 32 MiB", self.cloud.title()),
            });
        }
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Ok(Reply { status, json })
    }

    /// Sends a read, retrying rate limits, server errors and dropped
    /// connections. Returns the reply whatever its status once retries are
    /// spent, so callers that treat 404 as an answer can.
    pub(super) async fn read_raw(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Reply, CloudError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.send_once(method.clone(), path, body, None).await {
                Ok(reply) if (reply.status == 429 || reply.status >= 500) => {
                    if attempt >= MAX_READ_ATTEMPTS {
                        return Ok(reply);
                    }
                }
                Ok(reply) => return Ok(reply),
                Err(failure) => {
                    if attempt >= MAX_READ_ATTEMPTS {
                        return Err(CloudError::Transport(failure.detail));
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(u64::from(attempt) * 2)).await;
        }
    }

    /// Sends a read and requires a 2xx answer.
    pub(super) async fn read(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, CloudError> {
        let reply = self.read_raw(method, path, body).await?;
        if reply.ok() {
            Ok(reply.json)
        } else {
            Err(reply.into_error())
        }
    }

    /// `GET path`, retried, 2xx required.
    pub(super) async fn get(&self, path: &str) -> Result<Value, CloudError> {
        self.read(Method::GET, path, None).await
    }

    /// `DELETE path`, where "already gone" (404) counts as done.
    pub(super) async fn delete_idempotent(&self, path: &str) -> Result<(), CloudError> {
        let reply = self.read_raw(Method::DELETE, path, None).await?;
        if reply.ok() || reply.status == 404 {
            Ok(())
        } else {
            Err(reply.into_error())
        }
    }
}

/// Keeps calls at least `interval` apart.
#[derive(Debug)]
pub(super) struct Throttle {
    interval: Duration,
    next: Mutex<Option<Instant>>,
}

impl Throttle {
    pub(super) const fn new(interval: Duration) -> Self {
        Self {
            interval,
            next: Mutex::const_new(None),
        }
    }

    pub(super) async fn wait(&self) {
        // A cancelled waiter releases its place. Only a caller that passes
        // the gate starts a new interval, including after a late timer wake.
        let mut next = self.next.lock().await;
        if let Some(at) = *next
            && at > Instant::now()
        {
            sleep_until(at).await;
        }
        *next = Some(Instant::now() + self.interval);
    }
}

/// Reads `value[key]` as a number, accepting numeric strings.
pub(super) fn num(value: &Value, key: &str) -> Option<f64> {
    match value.get(key)? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Reads `value[key]` as a string, accepting numbers.
pub(super) fn text(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// A price is usable when it is a positive, finite number.
pub(super) fn valid_price(price: f64) -> bool {
    price.is_finite() && price > 0.0
}

/// Rounds a non-negative float to `u32`, saturating.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to u32's range first"
)]
pub(super) fn to_u32(value: f64) -> u32 {
    if value.is_finite() {
        value.round().clamp(0.0, f64::from(u32::MAX)) as u32
    } else {
        0
    }
}

/// Percent-encodes `value` for use as one query-string value.
pub(super) fn encode_query(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Base64 of the stage-1 script, as carried in [`super::BOOT_ENV`].
pub(super) fn encode_script(script: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(script.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_prefers_known_fields() {
        let reply = Reply {
            status: 400,
            json: serde_json::json!({"detail": "", "message": "no capacity"}),
        };
        assert_eq!(reply.detail(), "no capacity");
        let empty = Reply {
            status: 500,
            json: Value::Null,
        };
        assert_eq!(empty.detail(), "no detail");
    }

    #[test]
    fn auth_statuses_become_auth_errors() {
        let reply = Reply {
            status: 401,
            json: serde_json::json!({"error": "bad key"}),
        };
        assert_eq!(reply.into_error(), CloudError::Auth("bad key".to_string()));
    }

    #[test]
    fn num_and_text_accept_either_json_type() {
        let value = serde_json::json!({"a": "0.45", "b": 7});
        assert_eq!(num(&value, "a"), Some(0.45));
        assert_eq!(text(&value, "b"), Some("7".to_string()));
        assert_eq!(to_u32(23.6), 24);
        assert_eq!(to_u32(-1.0), 0);
    }

    #[test]
    fn query_values_keep_only_unreserved_characters() {
        assert_eq!(encode_query("abc-_.~09"), "abc-_.~09");
        assert_eq!(
            encode_query(r#"["id"] a+b/c=é"#),
            "%5B%22id%22%5D%20a%2Bb%2Fc%3D%C3%A9"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_replacements_can_share_a_read_started_after_the_refusal() {
        let reads = PendingReads::new();
        let preview = reads.get_or_start((), |()| async { "old" });
        tokio::time::advance(Duration::from_millis(1)).await;
        let refused = Instant::now();
        reads.discard_before(refused);
        let fresh = reads.get_or_start((), |()| async { "new" });
        reads.discard_before(refused);
        let peer = reads.get_or_start((), |()| async { "duplicate" });
        assert_eq!(tokio::join!(preview, fresh, peer), ("old", "new", "new"));
    }

    #[tokio::test]
    async fn throttle_spaces_calls() {
        let throttle = Throttle::new(Duration::from_millis(40));
        let started = Instant::now();
        throttle.wait().await;
        throttle.wait().await;
        throttle.wait().await;
        assert!(started.elapsed() >= Duration::from_millis(80));
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_waiters_and_late_wakes_spend_only_actual_intervals() {
        use futures_util::poll;

        let interval = Duration::from_secs(1);
        let throttle = Throttle::new(interval);
        throttle.wait().await;
        // Cancel the waiter at the timer and one behind it.
        let mut first = Box::pin(throttle.wait());
        assert!(poll!(&mut first).is_pending());
        assert!(poll!(Box::pin(throttle.wait())).is_pending());
        let mut second = Box::pin(throttle.wait());
        assert!(poll!(&mut second).is_pending());
        drop(first);
        tokio::time::advance(interval).await;
        assert!(poll!(&mut second).is_ready());

        let mut third = Box::pin(throttle.wait());
        let mut fourth = Box::pin(throttle.wait());
        assert!(poll!(&mut third).is_pending());
        assert!(poll!(&mut fourth).is_pending());
        tokio::time::advance(interval * 5).await;
        assert!(poll!(&mut third).is_ready());
        assert!(poll!(&mut fourth).is_pending());
        tokio::time::advance(interval).await;
        assert!(poll!(&mut fourth).is_ready());
    }
}
