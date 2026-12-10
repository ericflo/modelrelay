//! Shorthand for tests of a relay that one account uses.
//!
//! Everything on a relay belongs to an account, so every worker a test
//! registers and every request it submits names one. Most tests are not
//! about accounts and use a single one throughout: [`ACCOUNT`]. This is for
//! tests only. Nothing in the relay knows the name, and it means nothing to
//! a running one.

use std::sync::Arc;

use modelrelay_protocol::{HeaderMap, RegisterMessage};

use crate::{
    ApiKeyStore, InMemoryApiKeyStore, PendingHttpResponse, PendingStreamingHttpResponse,
    ProviderRouting, ProxyServerCore, RegisteredWorker, RequestFailure, SubmissionOutcome,
};

/// The account a test uses when it is not about accounts.
pub const ACCOUNT: &str = "test-account";

/// A store holding one API key of [`ACCOUNT`], and that key: what a worker
/// joins with and what a request carries.
///
/// # Panics
///
/// Never: the store is in memory and cannot fail.
pub async fn account_key() -> (Arc<dyn ApiKeyStore>, String) {
    let store: Arc<dyn ApiKeyStore> = Arc::new(InMemoryApiKeyStore::new());
    let key = key_in(&store, ACCOUNT).await;
    (store, key)
}

/// A new API key of the account `account_id` in `store`.
///
/// # Panics
///
/// When the store refuses to make the key.
pub async fn key_in(store: &Arc<dyn ApiKeyStore>, account_id: &str) -> String {
    store
        .create_key_in(format!("{account_id}-key"), account_id.to_string())
        .await
        .expect("a test API key")
        .1
}

/// The core's calls with the account left out, made for [`ACCOUNT`].
pub trait OneAccount {
    /// [`ProxyServerCore::register_worker_for_owner`] for [`ACCOUNT`].
    fn register_worker(
        &mut self,
        provider: impl Into<String>,
        register: RegisterMessage,
    ) -> RegisteredWorker;

    /// A bare request for `model`, made for [`ACCOUNT`].
    fn submit_request(
        &mut self,
        provider: impl Into<String>,
        model: impl Into<String>,
    ) -> SubmissionOutcome;

    /// [`ProxyServerCore::submit_transport_request_for_owner`] for
    /// [`ACCOUNT`].
    #[allow(clippy::too_many_arguments)]
    fn submit_transport_request(
        &mut self,
        provider: impl Into<String>,
        model: impl Into<String>,
        endpoint_path: impl Into<String>,
        method: impl Into<String>,
        is_streaming: bool,
        body: impl Into<String>,
        headers: HeaderMap,
        provider_routing: Option<ProviderRouting>,
    ) -> SubmissionOutcome;

    /// [`ProxyServerCore::submit_http_response_request_for_owner`] for
    /// [`ACCOUNT`].
    ///
    /// # Errors
    ///
    /// As that call does.
    #[allow(clippy::too_many_arguments)]
    fn submit_http_response_request(
        &mut self,
        provider: impl Into<String>,
        model: impl Into<String>,
        endpoint_path: impl Into<String>,
        method: impl Into<String>,
        body: impl Into<String>,
        headers: HeaderMap,
        provider_routing: Option<ProviderRouting>,
    ) -> Result<PendingHttpResponse, RequestFailure>;

    /// [`ProxyServerCore::submit_http_streaming_request_for_owner`] for
    /// [`ACCOUNT`].
    ///
    /// # Errors
    ///
    /// As that call does.
    #[allow(clippy::too_many_arguments)]
    fn submit_http_streaming_request(
        &mut self,
        provider: impl Into<String>,
        model: impl Into<String>,
        endpoint_path: impl Into<String>,
        method: impl Into<String>,
        body: impl Into<String>,
        headers: HeaderMap,
        provider_routing: Option<ProviderRouting>,
    ) -> Result<PendingStreamingHttpResponse, RequestFailure>;

    /// [`ProxyServerCore::provider_models_for_owner`] for [`ACCOUNT`].
    fn provider_models(&self, provider: &str) -> Vec<String>;
}

impl OneAccount for ProxyServerCore {
    fn register_worker(
        &mut self,
        provider: impl Into<String>,
        register: RegisterMessage,
    ) -> RegisteredWorker {
        self.register_worker_for_owner(provider, register, ACCOUNT.to_string())
    }

    fn submit_request(
        &mut self,
        provider: impl Into<String>,
        model: impl Into<String>,
    ) -> SubmissionOutcome {
        self.submit_transport_request_for_owner(
            provider,
            model,
            "/".to_string(),
            "POST",
            false,
            String::new(),
            HeaderMap::new(),
            None,
            ACCOUNT.to_string(),
        )
    }

    fn submit_transport_request(
        &mut self,
        provider: impl Into<String>,
        model: impl Into<String>,
        endpoint_path: impl Into<String>,
        method: impl Into<String>,
        is_streaming: bool,
        body: impl Into<String>,
        headers: HeaderMap,
        provider_routing: Option<ProviderRouting>,
    ) -> SubmissionOutcome {
        self.submit_transport_request_for_owner(
            provider,
            model,
            endpoint_path,
            method,
            is_streaming,
            body,
            headers,
            provider_routing,
            ACCOUNT.to_string(),
        )
    }

    fn submit_http_response_request(
        &mut self,
        provider: impl Into<String>,
        model: impl Into<String>,
        endpoint_path: impl Into<String>,
        method: impl Into<String>,
        body: impl Into<String>,
        headers: HeaderMap,
        provider_routing: Option<ProviderRouting>,
    ) -> Result<PendingHttpResponse, RequestFailure> {
        self.submit_http_response_request_for_owner(
            provider,
            model,
            endpoint_path,
            method,
            body,
            headers,
            provider_routing,
            ACCOUNT.to_string(),
        )
    }

    fn submit_http_streaming_request(
        &mut self,
        provider: impl Into<String>,
        model: impl Into<String>,
        endpoint_path: impl Into<String>,
        method: impl Into<String>,
        body: impl Into<String>,
        headers: HeaderMap,
        provider_routing: Option<ProviderRouting>,
    ) -> Result<PendingStreamingHttpResponse, RequestFailure> {
        self.submit_http_streaming_request_for_owner(
            provider,
            model,
            endpoint_path,
            method,
            body,
            headers,
            provider_routing,
            ACCOUNT.to_string(),
        )
    }

    fn provider_models(&self, provider: &str) -> Vec<String> {
        self.provider_models_for_owner(provider, ACCOUNT)
    }
}
