//! Wire protocol types for communication between the modelrelay proxy server and remote workers.
//!
//! This crate defines the JSON-serializable message types exchanged over WebSocket connections
//! between the central proxy server and worker daemons. Messages are tagged with a `"type"` field
//! for unambiguous deserialization.

#![deny(missing_docs)]

#[cfg(feature = "admin-api")]
pub mod admin_api;
#[cfg(feature = "admin-api")]
pub mod fleet_api;
pub mod words;
#[cfg(feature = "admin-api")]
pub mod workload_api;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A case-insensitive-style header map carried alongside requests and responses.
///
/// Keys are header names (lowercase by convention) and values are header values.
pub type HeaderMap = BTreeMap<String, String>;

/// Per-model JSON metadata objects keyed by model ID, preserving backend `/v1/models`
/// fields such as context length, max output tokens, reasoning efforts, and modalities.
pub type ModelMetadataMap = BTreeMap<String, serde_json::Map<String, serde_json::Value>>;

/// Maximum serialized byte size retained for a single model's metadata object.
pub const MAX_MODEL_METADATA_BYTES: usize = 32 * 1024;

/// Maximum number of per-model metadata entries retained per worker.
pub const MAX_MODEL_METADATA_ENTRIES: usize = 256;

/// Default maximum HTTP request body size accepted by the proxy server (64 MiB).
pub const DEFAULT_MAX_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Legacy WebSocket frame size ceiling (16 MiB, `tungstenite`'s default
/// `max_frame_size`). Applied conservatively when a legacy worker registers
/// without advertising [`RegisterMessage::max_ws_message_bytes`] or when a
/// legacy server replies without [`RegisterAck::max_ws_message_bytes`].
pub const LEGACY_MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Multiplier applied to an HTTP body limit when deriving the default
/// WebSocket message/frame limit, accounting for JSON string escaping (`"` ->
/// `\"`, `\` -> `\\`, newlines, etc.) when embedding a JSON body inside a
/// JSON WebSocket envelope.
pub const WS_BODY_ENCODING_OVERHEAD_MULTIPLIER: usize = 2;

/// Fixed byte headroom added when deriving the default WebSocket message/frame
/// limit from an HTTP body limit, covering JSON envelope keys, request ID,
/// model, path, method, and forwarded HTTP headers.
pub const WS_ENVELOPE_OVERHEAD_BYTES: usize = 1024 * 1024;

/// Computes the WebSocket frame and message byte limit required to reliably
/// transport an HTTP payload up to `max_http_body_bytes` after JSON envelope
/// and string-escaping overhead (`2 * max_http_body_bytes + 1 MiB`, saturating).
#[must_use]
pub const fn ws_message_limit_for_http_body(max_http_body_bytes: usize) -> usize {
    max_http_body_bytes
        .saturating_mul(WS_BODY_ENCODING_OVERHEAD_MULTIPLIER)
        .saturating_add(WS_ENVELOPE_OVERHEAD_BYTES)
}

/// Default maximum WebSocket frame and message size (129 MiB), sized to carry
/// [`DEFAULT_MAX_REQUEST_BODY_BYTES`] (64 MiB) plus JSON envelope and escaping
/// overhead.
pub const DEFAULT_MAX_WS_MESSAGE_BYTES: usize =
    ws_message_limit_for_http_body(DEFAULT_MAX_REQUEST_BODY_BYTES);

/// Non-allocating `std::io::Write` sink that counts serialized byte length.
struct ByteCounter {
    len: usize,
}

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.len = self.len.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Returns the exact UTF-8 byte length of `value` when serialized as compact
/// JSON via `serde_json::to_string`, without allocating a serialized buffer.
///
/// # Errors
///
/// Returns a [`serde_json::Error`] if `value`'s [`Serialize`] implementation fails.
pub fn serialized_json_len<T: Serialize>(value: &T) -> Result<usize, serde_json::Error> {
    let mut counter = ByteCounter { len: 0 };
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.len)
}

/// Borrowed mirror of [`ServerToWorkerMessage::Request`] for zero-allocation
/// serialized byte length measurement without cloning the request body.
#[derive(Serialize)]
struct BorrowedRequestEnvelope<'a> {
    #[serde(rename = "type")]
    msg_type: &'static str,
    request_id: &'a str,
    model: &'a str,
    endpoint_path: &'a str,
    method: &'a str,
    is_streaming: bool,
    body: &'a str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    headers: &'a HeaderMap,
}

/// Computes the exact serialized JSON WebSocket message byte length for a
/// [`ServerToWorkerMessage::Request`] without cloning `body` or allocating a
/// serialized output buffer.
#[must_use]
pub fn encoded_request_ws_bytes(
    request_id: &str,
    model: &str,
    endpoint_path: &str,
    method: &str,
    is_streaming: bool,
    body: &str,
    headers: &HeaderMap,
) -> usize {
    let envelope = BorrowedRequestEnvelope {
        msg_type: "request",
        request_id,
        model,
        endpoint_path,
        method,
        is_streaming,
        body,
        headers,
    };
    serialized_json_len(&envelope).unwrap_or(usize::MAX)
}

/// Parses an OpenAI-compatible `GET /v1/models` JSON payload (`{"data": [{"id": ...}, ...]}`)
/// into an ordered, deduplicated list of model IDs and a sanitized [`ModelMetadataMap`].
///
/// Returns `None` when the payload does not contain a `"data"` array.
#[must_use]
pub fn parse_openai_models_response(
    body: &serde_json::Value,
) -> Option<(Vec<String>, ModelMetadataMap)> {
    let data = body.get("data")?.as_array()?;
    let mut models = Vec::new();
    let mut metadata = ModelMetadataMap::new();

    for entry in data {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(raw_id) = obj.get("id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let id = raw_id.trim();
        if id.is_empty() {
            continue;
        }
        if !models.iter().any(|existing| existing == id) {
            models.push(id.to_string());
        }
        if metadata.len() < MAX_MODEL_METADATA_ENTRIES
            && !metadata.contains_key(id)
            && serde_json::to_string(obj)
                .is_ok_and(|serialized| serialized.len() <= MAX_MODEL_METADATA_BYTES)
        {
            metadata.insert(id.to_string(), obj.clone());
        }
    }

    Some((models, metadata))
}

/// OpenRouter-compatible provider routing preferences.
///
/// Allows clients to influence which workers handle their request based on
/// provider-level filtering, ordering, and fallback behavior.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRouting {
    /// Only route to workers whose provider matches one of these names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Vec<String>>,
    /// Never route to workers whose provider matches one of these names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore: Option<Vec<String>>,
    /// Preferred provider order (first match wins among otherwise-equal workers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Vec<String>>,
    /// Whether to fall back to non-listed providers when preferred ones are unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_fallbacks: Option<bool>,
    /// Sorting strategy for eligible workers (e.g. `"prefix"`, `"load"`, `"priority"`, `"round_robin"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
}

/// Messages sent from the proxy server to a connected worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerToWorkerMessage {
    /// Acknowledges a worker's registration and confirms its assigned identity.
    RegisterAck(RegisterAck),
    /// Dispatches an inference request to the worker for processing.
    Request(RequestMessage),
    /// Instructs the worker to cancel an in-flight request.
    Cancel(CancelMessage),
    /// Server-initiated keepalive probe; the worker must reply with [`WorkerToServerMessage::Pong`].
    Ping(PingMessage),
    /// Asks the worker to stop accepting new requests and drain its in-flight work.
    GracefulShutdown(GracefulShutdownMessage),
    /// Asks the worker to re-advertise its current model list.
    ModelsRefresh(ModelsRefreshMessage),
}

/// Messages sent from a worker back to the proxy server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerToServerMessage {
    /// Initial registration announcing the worker's identity, models, and capacity.
    Register(RegisterMessage),
    /// Updates the server with the worker's current model list and load.
    ModelsUpdate(ModelsUpdateMessage),
    /// Delivers one chunk of a streaming response back to the waiting client.
    ResponseChunk(ResponseChunkMessage),
    /// Signals that the worker has finished processing a request.
    ResponseComplete(ResponseCompleteMessage),
    /// Reply to a server [`ServerToWorkerMessage::Ping`], carrying current load information.
    Pong(PongMessage),
    /// Reports an error encountered while processing a request or a general worker fault.
    Error(ErrorMessage),
}

/// Sent by a worker when it first connects to register its capabilities.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegisterMessage {
    /// Human-readable name for this worker (e.g. hostname or GPU box label).
    pub worker_name: String,
    /// Model identifiers this worker can serve.
    pub models: Vec<String>,
    /// Maximum number of concurrent requests this worker can handle.
    pub max_concurrent: u32,
    /// Protocol version the worker speaks, for forward compatibility negotiation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    /// Number of requests the worker is currently processing at connect time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_load: Option<u32>,
    /// API endpoint path prefixes this worker supports (e.g. `["/v1/chat", "/v1/messages"]`).
    /// An empty list means the worker accepts any endpoint (legacy behavior).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoint_prefixes: Vec<String>,
    /// Optional per-model metadata objects discovered from the backend's `/v1/models`
    /// endpoint (context window, max output tokens, reasoning efforts, modalities, etc.).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_metadata: ModelMetadataMap,
    /// Maximum WebSocket frame/message size (in bytes) this worker accepts.
    ///
    /// When omitted (`None`, e.g. legacy workers prior to v0.1.10), the server
    /// assumes [`LEGACY_MAX_WS_MESSAGE_BYTES`] (16 MiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ws_message_bytes: Option<usize>,
}

/// Server's acknowledgment of a successful worker registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterAck {
    /// Unique identifier assigned to this worker by the server.
    pub worker_id: String,
    /// Confirmed set of models the server accepted from the worker's advertisement.
    pub models: Vec<String>,
    /// Non-fatal issues detected during registration (e.g. duplicate model names).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Protocol version the server will use for this connection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    /// Confirmed endpoint prefixes the server accepted from the worker.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoint_prefixes: Vec<String>,
    /// Maximum WebSocket frame/message size (in bytes) the server accepts on
    /// this worker connection.
    ///
    /// When omitted (`None`, e.g. legacy servers prior to v0.1.10), workers
    /// assume [`LEGACY_MAX_WS_MESSAGE_BYTES`] (16 MiB) for outbound messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ws_message_bytes: Option<usize>,
}

/// Default HTTP method for requests when not explicitly specified.
fn default_method() -> String {
    "POST".to_string()
}

/// An inference request dispatched from the server to a worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestMessage {
    /// Unique identifier for this request, used to correlate responses and cancellations.
    pub request_id: String,
    /// The model to use for this inference request.
    pub model: String,
    /// The HTTP path the worker should forward to its local backend (e.g. `/v1/chat/completions`).
    pub endpoint_path: String,
    /// The HTTP method to use when forwarding to the backend (defaults to POST).
    #[serde(default = "default_method")]
    pub method: String,
    /// Whether the client expects a streaming (SSE) response.
    pub is_streaming: bool,
    /// The raw JSON request body to forward to the local backend.
    pub body: String,
    /// HTTP headers to forward to the local backend.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: HeaderMap,
}

/// Instructs a worker to cancel an in-flight request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelMessage {
    /// The request to cancel.
    pub request_id: String,
    /// Why the request is being cancelled.
    pub reason: CancelReason,
}

/// The reason a request was cancelled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    /// The original HTTP client disconnected before the response completed.
    ClientDisconnect,
    /// The request exceeded its allowed processing time.
    Timeout,
    /// The server is shutting down gracefully and draining in-flight work.
    GracefulShutdown,
    /// The assigned worker disconnected unexpectedly.
    WorkerDisconnect,
    /// The request was requeued too many times after worker failures.
    RequeueExhausted,
    /// The server is shutting down immediately.
    ServerShutdown,
    /// A cancellation reason not covered by the other variants.
    Other(String),
}

/// Server-initiated keepalive probe sent to workers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PingMessage {
    /// Optional Unix timestamp in milliseconds for round-trip latency measurement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_unix_ms: Option<u64>,
}

/// Worker's reply to a [`PingMessage`], carrying current load information.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PongMessage {
    /// Number of requests the worker is currently processing.
    pub current_load: u32,
    /// Echoed timestamp from the corresponding [`PingMessage`] for latency measurement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_unix_ms: Option<u64>,
}

/// Asks the worker to stop accepting new requests and finish in-flight work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GracefulShutdownMessage {
    /// Human-readable explanation for the shutdown (e.g. "maintenance").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// How many seconds the worker has to finish in-flight requests before being disconnected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drain_timeout_secs: Option<u64>,
}

/// Asks the worker to re-scan and re-advertise its available models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelsRefreshMessage {
    /// Optional explanation for why a refresh was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Sent by a worker to update the server with its current model list and load.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelsUpdateMessage {
    /// Current set of models the worker can serve.
    pub models: Vec<String>,
    /// Number of requests the worker is currently processing.
    pub current_load: u32,
    /// Optional per-model metadata objects discovered from the backend's `/v1/models`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_metadata: ModelMetadataMap,
}

/// One chunk of a streaming response being relayed back to the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseChunkMessage {
    /// The request this chunk belongs to.
    pub request_id: String,
    /// Raw SSE or body chunk data to forward to the waiting HTTP client.
    pub chunk: String,
}

/// Signals that the worker has finished processing a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseCompleteMessage {
    /// The request that completed.
    pub request_id: String,
    /// HTTP status code from the worker's local backend.
    pub status_code: u16,
    /// Response headers from the worker's local backend.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: HeaderMap,
    /// Full response body for non-streaming requests, or a final body segment for streaming ones.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Token usage statistics reported by the backend, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_counts: Option<TokenCounts>,
}

/// Token usage statistics for a completed inference request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenCounts {
    /// Number of tokens in the input prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u32>,
    /// Number of tokens generated in the completion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u32>,
    /// Total token count (prompt + completion).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u32>,
    /// Number of prompt tokens served from the backend's KV/prefix cache, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_prompt_tokens: Option<u32>,
}

/// Reports an error from the worker, either for a specific request or a general fault.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorMessage {
    /// The request that caused the error, or `None` for general worker-level errors.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Machine-readable error code (e.g. `"upstream_error"`, `"model_not_found"`).
    pub code: String,
    /// Human-readable error description.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::{
        CancelMessage, CancelReason, ErrorMessage, GracefulShutdownMessage, HeaderMap,
        ModelsUpdateMessage, RegisterAck, RegisterMessage, RequestMessage, ResponseChunkMessage,
        ResponseCompleteMessage, ServerToWorkerMessage, TokenCounts, WorkerToServerMessage,
    };

    #[test]
    fn round_trips_register_ack_message() {
        let message = ServerToWorkerMessage::RegisterAck(RegisterAck {
            worker_id: "worker-123".to_string(),
            models: vec!["gpt-oss-120b".to_string(), "llama-4".to_string()],
            warnings: vec!["duplicate model dropped".to_string()],
            protocol_version: Some("2026-04-bridge-v1".to_string()),
            endpoint_prefixes: vec!["/v1/chat".to_string()],
            max_ws_message_bytes: Some(super::DEFAULT_MAX_WS_MESSAGE_BYTES),
        });

        let json = serde_json::to_string(&message).expect("serialize register ack");
        let decoded: ServerToWorkerMessage =
            serde_json::from_str(&json).expect("deserialize register ack");

        assert_eq!(decoded, message);
        assert!(json.contains("\"type\":\"register_ack\""));
        assert!(json.contains("\"max_ws_message_bytes\":"));

        // Backward compatibility: legacy register_ack without max_ws_message_bytes still deserializes.
        let legacy_ack = r#"{"type":"register_ack","worker_id":"w-1","models":["m1"]}"#;
        let parsed_legacy: ServerToWorkerMessage =
            serde_json::from_str(legacy_ack).expect("deserialize legacy register_ack");
        assert!(matches!(
            parsed_legacy,
            ServerToWorkerMessage::RegisterAck(a) if a.max_ws_message_bytes.is_none()
        ));
    }

    #[test]
    fn round_trips_request_message_with_headers_and_raw_body() {
        let headers = HeaderMap::from([
            ("authorization".to_string(), "Bearer token".to_string()),
            ("x-trace-id".to_string(), "trace-123".to_string()),
        ]);
        let message = ServerToWorkerMessage::Request(RequestMessage {
            request_id: "req-42".to_string(),
            model: "gpt-oss-120b".to_string(),
            endpoint_path: "/v1/chat/completions".to_string(),
            method: "POST".to_string(),
            is_streaming: true,
            body: r#"{"model":"gpt-oss-120b","stream":true}"#.to_string(),
            headers,
        });

        let json = serde_json::to_string(&message).expect("serialize request");
        let decoded: ServerToWorkerMessage =
            serde_json::from_str(&json).expect("deserialize request");

        assert_eq!(decoded, message);
        assert!(json.contains("\"endpoint_path\":\"/v1/chat/completions\""));
        assert!(json.contains("\"is_streaming\":true"));
    }

    #[test]
    fn round_trips_worker_messages_for_registration_and_updates() {
        let mut model_metadata = super::ModelMetadataMap::new();
        model_metadata.insert(
            "gpt-oss-120b".to_string(),
            serde_json::json!({
                "id": "gpt-oss-120b",
                "object": "model",
                "context_length": 131_072,
                "reasoning": true,
                "reasoning_efforts": ["none", "low", "medium", "high"]
            })
            .as_object()
            .expect("json object")
            .clone(),
        );
        let register = WorkerToServerMessage::Register(RegisterMessage {
            worker_name: "gpu-box-a".to_string(),
            models: vec!["gpt-oss-120b".to_string()],
            max_concurrent: 2,
            protocol_version: Some("2026-04-bridge-v1".to_string()),
            current_load: Some(1),
            endpoint_prefixes: vec!["/v1/chat".to_string(), "/v1/messages".to_string()],
            model_metadata: model_metadata.clone(),
            max_ws_message_bytes: Some(super::DEFAULT_MAX_WS_MESSAGE_BYTES),
        });
        let update = WorkerToServerMessage::ModelsUpdate(ModelsUpdateMessage {
            models: vec!["gpt-oss-120b".to_string(), "qwen3".to_string()],
            current_load: 1,
            model_metadata,
        });

        let register_json = serde_json::to_string(&register).expect("serialize register");
        let update_json = serde_json::to_string(&update).expect("serialize models_update");

        let decoded_register: WorkerToServerMessage =
            serde_json::from_str(&register_json).expect("deserialize register");
        let decoded_update: WorkerToServerMessage =
            serde_json::from_str(&update_json).expect("deserialize models_update");

        assert_eq!(decoded_register, register);
        assert_eq!(decoded_update, update);
        assert!(register_json.contains("\"type\":\"register\""));
        assert!(register_json.contains("\"context_length\":131072"));
        assert!(update_json.contains("\"type\":\"models_update\""));

        // Backward compatibility: legacy messages without `model_metadata` still deserialize cleanly.
        let legacy_register =
            r#"{"type":"register","worker_name":"legacy","models":["m1"],"max_concurrent":1}"#;
        let parsed_legacy: WorkerToServerMessage =
            serde_json::from_str(legacy_register).expect("deserialize legacy register");
        assert!(matches!(
            parsed_legacy,
            WorkerToServerMessage::Register(r)
                if r.model_metadata.is_empty() && r.max_ws_message_bytes.is_none()
        ));

        let legacy_update = r#"{"type":"models_update","models":["m1"],"current_load":0}"#;
        let parsed_legacy_update: WorkerToServerMessage =
            serde_json::from_str(legacy_update).expect("deserialize legacy update");
        assert!(matches!(
            parsed_legacy_update,
            WorkerToServerMessage::ModelsUpdate(u) if u.model_metadata.is_empty()
        ));
    }

    #[test]
    fn round_trips_response_messages() {
        let chunk = WorkerToServerMessage::ResponseChunk(ResponseChunkMessage {
            request_id: "req-42".to_string(),
            chunk: "data: {\"delta\":\"hello\"}\n\n".to_string(),
        });
        let complete = WorkerToServerMessage::ResponseComplete(ResponseCompleteMessage {
            request_id: "req-42".to_string(),
            status_code: 200,
            headers: HeaderMap::from([(
                "content-type".to_string(),
                "text/event-stream".to_string(),
            )]),
            body: Some("{\"done\":true}".to_string()),
            token_counts: Some(TokenCounts {
                prompt_tokens: Some(11),
                completion_tokens: Some(7),
                total_tokens: Some(18),
                cached_prompt_tokens: Some(9),
            }),
        });

        let chunk_json = serde_json::to_string(&chunk).expect("serialize response chunk");
        let complete_json = serde_json::to_string(&complete).expect("serialize response complete");

        let decoded_chunk: WorkerToServerMessage =
            serde_json::from_str(&chunk_json).expect("deserialize response chunk");
        let decoded_complete: WorkerToServerMessage =
            serde_json::from_str(&complete_json).expect("deserialize response complete");

        assert_eq!(decoded_chunk, chunk);
        assert_eq!(decoded_complete, complete);
        assert!(complete_json.contains("\"status_code\":200"));
        assert!(complete_json.contains("\"cached_prompt_tokens\":9"));

        // Backward compatibility: legacy messages without `cached_prompt_tokens` still deserialize.
        let legacy_json = r#"{"type":"response_complete","request_id":"req-1","status_code":200,"token_counts":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
        let legacy_decoded: WorkerToServerMessage =
            serde_json::from_str(legacy_json).expect("deserialize legacy response_complete");
        assert!(matches!(
            legacy_decoded,
            WorkerToServerMessage::ResponseComplete(ResponseCompleteMessage {
                token_counts: Some(TokenCounts {
                    prompt_tokens: Some(10),
                    completion_tokens: Some(5),
                    total_tokens: Some(15),
                    cached_prompt_tokens: None,
                }),
                ..
            })
        ));
    }

    #[test]
    fn round_trips_control_and_error_messages() {
        let cancel = ServerToWorkerMessage::Cancel(CancelMessage {
            request_id: "req-42".to_string(),
            reason: CancelReason::ClientDisconnect,
        });
        let shutdown = ServerToWorkerMessage::GracefulShutdown(GracefulShutdownMessage {
            reason: Some("maintenance".to_string()),
            drain_timeout_secs: Some(30),
        });
        let error = WorkerToServerMessage::Error(ErrorMessage {
            request_id: Some("req-42".to_string()),
            code: "upstream_error".to_string(),
            message: "worker backend disconnected".to_string(),
        });

        let cancel_json = serde_json::to_string(&cancel).expect("serialize cancel");
        let shutdown_json = serde_json::to_string(&shutdown).expect("serialize shutdown");
        let error_json = serde_json::to_string(&error).expect("serialize error");

        let decoded_cancel: ServerToWorkerMessage =
            serde_json::from_str(&cancel_json).expect("deserialize cancel");
        let decoded_shutdown: ServerToWorkerMessage =
            serde_json::from_str(&shutdown_json).expect("deserialize shutdown");
        let decoded_error: WorkerToServerMessage =
            serde_json::from_str(&error_json).expect("deserialize error");

        assert_eq!(decoded_cancel, cancel);
        assert_eq!(decoded_shutdown, shutdown);
        assert_eq!(decoded_error, error);
        assert!(cancel_json.contains("\"reason\":\"client_disconnect\""));
    }

    #[test]
    fn encoded_request_ws_bytes_matches_serialized_envelope_exactly() {
        let cases = [
            (
                "request-1",
                "gpt-oss-120b",
                "/v1/chat/completions",
                "POST",
                true,
                r#"{"model":"gpt-oss-120b","messages":[{"role":"user","content":"hello \"world\" \\ \n \u0000 🚀"}]}"#,
                HeaderMap::new(),
            ),
            (
                "request-987654321",
                "qwen3.5-27b",
                "/v1/messages",
                "POST",
                false,
                "",
                HeaderMap::from([
                    ("content-type".to_string(), "application/json".to_string()),
                    ("anthropic-version".to_string(), "2023-06-01".to_string()),
                ]),
            ),
        ];

        for (request_id, model, endpoint_path, method, is_streaming, body, headers) in cases {
            let measured = super::encoded_request_ws_bytes(
                request_id,
                model,
                endpoint_path,
                method,
                is_streaming,
                body,
                &headers,
            );
            let base = super::encoded_request_ws_bytes(
                "",
                model,
                endpoint_path,
                method,
                is_streaming,
                body,
                &headers,
            );
            let serialized =
                serde_json::to_string(&ServerToWorkerMessage::Request(RequestMessage {
                    request_id: request_id.to_string(),
                    model: model.to_string(),
                    endpoint_path: endpoint_path.to_string(),
                    method: method.to_string(),
                    is_streaming,
                    body: body.to_string(),
                    headers,
                }))
                .expect("serialize request");

            assert_eq!(measured, serialized.len());
            assert_eq!(base + request_id.len(), serialized.len());
        }

        assert_eq!(
            super::ws_message_limit_for_http_body(super::DEFAULT_MAX_REQUEST_BODY_BYTES),
            super::DEFAULT_MAX_WS_MESSAGE_BYTES
        );
        const {
            assert!(super::DEFAULT_MAX_WS_MESSAGE_BYTES > super::DEFAULT_MAX_REQUEST_BODY_BYTES);
            assert!(super::DEFAULT_MAX_REQUEST_BODY_BYTES > super::LEGACY_MAX_WS_MESSAGE_BYTES);
        }
    }
}
