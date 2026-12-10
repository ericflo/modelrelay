use std::collections::HashMap;

use serde::{Deserialize, Serialize};

const DEFAULT_PROTOCOL_VERSION: &str = "katamari-worker-v1";
const MAX_WORKER_NAME_LEN: usize = 32;
const MAX_MODELS_PER_WORKER: usize = 4;
const DEFAULT_CLIENT_IDENTITY: &str = "127.0.0.1";
const FAILED_AUTH_RATE_LIMIT_THRESHOLD: usize = 3;
const FAILED_AUTH_RATE_LIMIT_WINDOW_TICKS: u64 = 5;

/// An API key as the relay knows it: the account it is in, and whether it
/// has been revoked. A key is in exactly one account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiKey {
    pub account_id: String,
    pub revoked: bool,
}

impl ApiKey {
    /// A key of `account_id` that a worker can join with.
    #[must_use]
    pub fn active(account_id: impl Into<String>) -> Self {
        Self {
            account_id: account_id.into(),
            revoked: false,
        }
    }

    /// A key of `account_id` that has been revoked.
    #[must_use]
    pub fn revoked(account_id: impl Into<String>) -> Self {
        Self {
            account_id: account_id.into(),
            revoked: true,
        }
    }
}

/// A worker asking to join `provider`, and the API key it presents: in a
/// header, or in the query string as workers that cannot set a header do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectRequest {
    pub provider: String,
    pub header_key: Option<String>,
    pub query_key: Option<String>,
    pub client_identity: String,
}

impl ConnectRequest {
    #[must_use]
    pub fn with_header_key(provider: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            header_key: Some(key.into()),
            query_key: None,
            client_identity: DEFAULT_CLIENT_IDENTITY.to_string(),
        }
    }

    #[must_use]
    pub fn with_query_key(provider: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            header_key: None,
            query_key: Some(key.into()),
            client_identity: DEFAULT_CLIENT_IDENTITY.to_string(),
        }
    }

    /// A worker that presents nothing.
    #[must_use]
    pub fn without_key(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            header_key: None,
            query_key: None,
            client_identity: DEFAULT_CLIENT_IDENTITY.to_string(),
        }
    }

    #[must_use]
    pub fn with_client_identity(mut self, client_identity: impl Into<String>) -> Self {
        self.client_identity = client_identity.into();
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseCode {
    PolicyViolation,
    ProtocolError,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandshakeFailure {
    pub code: CloseCode,
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct RegistrationHarness {
    api_keys: HashMap<String, ApiKey>,
    next_worker_id: usize,
    current_tick: u64,
    failed_auth_attempts: HashMap<String, FailedAuthRateLimitState>,
}

impl RegistrationHarness {
    /// A relay that knows `api_keys`: each raw key, and the account it is in.
    #[must_use]
    pub fn new(api_keys: impl IntoIterator<Item = (impl Into<String>, ApiKey)>) -> Self {
        Self {
            api_keys: api_keys
                .into_iter()
                .map(|(key, api_key)| (key.into(), api_key))
                .collect(),
            next_worker_id: 1,
            current_tick: 0,
            failed_auth_attempts: HashMap::new(),
        }
    }

    pub fn advance_time(&mut self, ticks: u64) {
        self.current_tick += ticks;
        self.expire_failed_auth_rate_limits();
    }

    /// Authenticates an incoming worker connection by the API key it
    /// presents. The worker serves the account that key is in, on whichever
    /// provider it asked to join.
    ///
    /// # Errors
    ///
    /// Returns [`HandshakeFailure`] when the client is rate limited, or when
    /// it presents no API key, one the relay does not know, or one that has
    /// been revoked.
    pub fn connect(
        &mut self,
        request: ConnectRequest,
    ) -> Result<RegistrationSession, HandshakeFailure> {
        self.expire_failed_auth_rate_limits();

        let client_identity = request.client_identity;
        if self.client_is_rate_limited(&client_identity) {
            return Err(HandshakeFailure {
                code: CloseCode::PolicyViolation,
                reason: format!(
                    "worker authentication rate limited for client `{client_identity}`"
                ),
            });
        }

        let account_id = request
            .header_key
            .or(request.query_key)
            .and_then(|presented_key| self.api_keys.get(&presented_key))
            .filter(|api_key| !api_key.revoked)
            .map(|api_key| api_key.account_id.clone());

        let Some(account_id) = account_id else {
            self.record_failed_auth(client_identity);
            return Err(HandshakeFailure {
                code: CloseCode::PolicyViolation,
                reason: "worker authentication failed".to_string(),
            });
        };

        self.failed_auth_attempts.remove(&client_identity);

        let worker_id = format!("worker-{}", self.next_worker_id);
        self.next_worker_id += 1;

        Ok(RegistrationSession {
            worker_id,
            provider: request.provider,
            account_id,
        })
    }

    fn client_is_rate_limited(&self, client_identity: &str) -> bool {
        self.failed_auth_attempts
            .get(client_identity)
            .and_then(|state| state.limited_until_tick)
            .is_some_and(|limited_until_tick| limited_until_tick > self.current_tick)
    }

    fn record_failed_auth(&mut self, client_identity: String) {
        let state =
            self.failed_auth_attempts
                .entry(client_identity)
                .or_insert(FailedAuthRateLimitState {
                    failed_attempts: 0,
                    limited_until_tick: None,
                    expires_at_tick: self.current_tick + FAILED_AUTH_RATE_LIMIT_WINDOW_TICKS,
                });

        state.failed_attempts += 1;
        state.expires_at_tick = self.current_tick + FAILED_AUTH_RATE_LIMIT_WINDOW_TICKS;
        if state.failed_attempts >= FAILED_AUTH_RATE_LIMIT_THRESHOLD {
            state.limited_until_tick =
                Some(self.current_tick + FAILED_AUTH_RATE_LIMIT_WINDOW_TICKS);
        }
    }

    fn expire_failed_auth_rate_limits(&mut self) {
        self.failed_auth_attempts
            .retain(|_, state| state.expires_at_tick > self.current_tick);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FailedAuthRateLimitState {
    failed_attempts: usize,
    limited_until_tick: Option<u64>,
    expires_at_tick: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistrationSession {
    worker_id: String,
    provider: String,
    account_id: String,
}

impl RegistrationSession {
    /// The provider the worker joined.
    #[must_use]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// The account the worker serves: the one its API key is in.
    #[must_use]
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    /// Exchanges one worker JSON message for the next server JSON message.
    ///
    /// # Errors
    ///
    /// Returns [`HandshakeFailure`] when the worker payload is invalid JSON or when
    /// registration violates the protocol contract.
    pub fn exchange_text(&self, worker_message: &str) -> Result<String, HandshakeFailure> {
        let message: WorkerToServer =
            serde_json::from_str(worker_message).map_err(|error| HandshakeFailure {
                code: CloseCode::ProtocolError,
                reason: format!("invalid worker message: {error}"),
            })?;

        match message {
            WorkerToServer::Register(register) => {
                let acknowledged = register.sanitized(&self.worker_id)?;
                serde_json::to_string(&ServerToWorker::RegisterAck(acknowledged)).map_err(|error| {
                    HandshakeFailure {
                        code: CloseCode::ProtocolError,
                        reason: format!("failed to encode register_ack: {error}"),
                    }
                })
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerToServer {
    Register(RegisterMessage),
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerToWorker {
    RegisterAck(RegisterAck),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegisterMessage {
    pub worker_name: String,
    pub models: Vec<String>,
    pub max_concurrent: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
}

impl RegisterMessage {
    fn sanitized(self, worker_id: &str) -> Result<RegisterAck, HandshakeFailure> {
        let protocol_version = self
            .protocol_version
            .unwrap_or_else(|| DEFAULT_PROTOCOL_VERSION.to_string());

        if protocol_version != DEFAULT_PROTOCOL_VERSION {
            return Err(HandshakeFailure {
                code: CloseCode::ProtocolError,
                reason: format!(
                    "unsupported protocol version `{protocol_version}`; expected `{DEFAULT_PROTOCOL_VERSION}`"
                ),
            });
        }

        let mut warnings = Vec::new();

        let trimmed_name = self.worker_name.trim();
        let worker_name = if trimmed_name.len() > MAX_WORKER_NAME_LEN {
            warnings.push(format!(
                "worker_name truncated to {MAX_WORKER_NAME_LEN} characters"
            ));
            trimmed_name[..MAX_WORKER_NAME_LEN].to_string()
        } else {
            trimmed_name.to_string()
        };

        let mut models = Vec::new();
        for model in self.models {
            let sanitized = model.trim();
            if sanitized.is_empty() || models.iter().any(|existing| existing == sanitized) {
                continue;
            }
            if models.len() == MAX_MODELS_PER_WORKER {
                warnings.push(format!(
                    "model list truncated to {MAX_MODELS_PER_WORKER} entries"
                ));
                break;
            }
            models.push(sanitized.to_string());
        }

        if models.is_empty() {
            warnings.push("worker registered without any accepted models".to_string());
        }

        Ok(RegisterAck {
            worker_id: worker_id.to_string(),
            worker_name,
            models,
            max_concurrent: self.max_concurrent.max(1),
            protocol_version,
            warnings,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegisterAck {
    pub worker_id: String,
    pub worker_name: String,
    pub models: Vec<String>,
    pub max_concurrent: u16,
    pub protocol_version: String,
    pub warnings: Vec<String>,
}
