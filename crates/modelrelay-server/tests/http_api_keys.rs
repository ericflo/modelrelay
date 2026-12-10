use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;

use modelrelay_server::{
    ApiKeyStore, InMemoryApiKeyStore, ProviderQueuePolicy, ProxyHttpApp, ProxyServerCore,
    WorkerSocketApp, testing,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Mutex,
};

/// The secret the relay shares with the dashboard service: what `/admin/*`
/// answers to.
const INTERNAL_SECRET: &str = "internal-secret";

struct TestServer {
    addr: SocketAddr,
}

fn new_store() -> Arc<dyn ApiKeyStore> {
    Arc::new(InMemoryApiKeyStore::new())
}

async fn spawn_server(api_key_store: Arc<dyn ApiKeyStore>) -> TestServer {
    spawn_server_with_internal_secret(Some(INTERNAL_SECRET), api_key_store).await
}

async fn spawn_server_with_internal_secret(
    internal_secret: Option<&str>,
    api_key_store: Arc<dyn ApiKeyStore>,
) -> TestServer {
    let core = Arc::new(Mutex::new(ProxyServerCore::new()));
    {
        let mut c = core.lock().await;
        // Configure queue with max_queue_len=0 so requests without workers
        // get an immediate 503 instead of hanging in the queue.
        c.configure_provider_queue(
            "openai",
            ProviderQueuePolicy {
                max_queue_len: 0,
                queue_timeout_ticks: None,
            },
        );
    }
    let worker_socket_app = WorkerSocketApp::new(core.clone()).with_heartbeat(
        tokio::time::Duration::from_millis(100),
        tokio::time::Duration::from_millis(300),
    );
    let app = ProxyHttpApp::new(core)
        .with_worker_socket_app(worker_socket_app)
        .with_internal_secret(internal_secret.map(str::to_string))
        .with_api_key_store(api_key_store)
        .router();

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test listener");
    let addr = listener.local_addr().expect("listener local addr");

    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve proxy http app");
    });

    TestServer { addr }
}

async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect to test server");

    let body_bytes = body.unwrap_or("");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (name, value) in headers {
        let _ = write!(request, "{name}: {value}\r\n");
    }
    if body.is_some() {
        let _ = write!(request, "Content-Length: {}\r\n", body_bytes.len());
        request.push_str("Content-Type: application/json\r\n");
    }
    request.push_str("\r\n");
    request.push_str(body_bytes);

    stream
        .write_all(request.as_bytes())
        .await
        .expect("write http request");

    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read http response");

    let response = String::from_utf8(response).expect("response is utf-8");
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("parse response status");

    (status, body.trim().to_string())
}

/// The header the dashboard service sends to `/admin/*`.
fn internal_auth() -> String {
    format!("Bearer {INTERNAL_SECRET}")
}

/// What a request with no API key is told, and one with a key the relay
/// does not know.
fn auth_error(message: &str) -> Value {
    json!({"error": {"type": "auth_error", "message": message}})
}

// --- Admin key management tests ---

#[tokio::test]
async fn admin_create_key_returns_secret_once() {
    let store = new_store();
    let server = spawn_server(store).await;

    let (status, body) = http_request(
        server.addr,
        "POST",
        "/admin/keys",
        &[("Authorization", &internal_auth())],
        Some(r#"{"name": "test-key", "account_id": "acct-1"}"#),
    )
    .await;

    assert_eq!(status, 201);
    let json: Value = serde_json::from_str(&body).expect("parse create key response");
    assert_eq!(json["name"], "test-key");
    assert!(json["id"].is_string());
    assert!(json["prefix"].is_string());
    assert!(json["created_at"].is_number());
    assert!(json["secret"].is_string());
    let secret = json["secret"].as_str().unwrap();
    assert!(
        secret.starts_with("mr_live_"),
        "secret should start with mr_live_ prefix"
    );
    assert!(!json["revoked"].as_bool().unwrap());
    assert_eq!(json["account_id"], "acct-1");
}

#[tokio::test]
async fn admin_create_key_refuses_a_key_with_no_account() {
    let store = new_store();
    let server = spawn_server(Arc::clone(&store)).await;

    let (status, body) = http_request(
        server.addr,
        "POST",
        "/admin/keys",
        &[("Authorization", &internal_auth())],
        Some(r#"{"name": "test-key"}"#),
    )
    .await;

    assert_eq!(status, 400, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse refusal");
    assert_eq!(json["error"]["type"], "account_required");
    assert_eq!(store.list_keys().await.unwrap().len(), 0, "no key was made");

    // No account name is special: `relay` names an account like any other.
    let (status, body) = http_request(
        server.addr,
        "POST",
        "/admin/keys",
        &[("Authorization", &internal_auth())],
        Some(r#"{"name": "test-key", "account_id": "relay"}"#),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let json: Value = serde_json::from_str(&body).expect("parse create key response");
    assert_eq!(json["account_id"], "relay");
}

#[tokio::test]
async fn admin_create_key_answers_only_to_the_internal_secret() {
    let (store, api_key) = testing::account_key().await;
    let server = spawn_server(Arc::clone(&store)).await;

    // No credential, a secret that is not the relay's, and an API key: an
    // account's key makes no keys, not even in its own account.
    let api_key_auth = format!("Bearer {api_key}");
    for headers in [
        &[][..],
        &[("Authorization", "Bearer not-the-internal-secret")],
        &[("Authorization", api_key_auth.as_str())],
        &[("x-api-key", api_key.as_str())],
    ] {
        let (status, _) = http_request(
            server.addr,
            "POST",
            "/admin/keys",
            headers,
            Some(r#"{"name": "test-key", "account_id": "acct-1"}"#),
        )
        .await;

        assert_eq!(status, 403, "{headers:?}");
    }
    assert_eq!(store.list_keys().await.unwrap().len(), 1, "no key was made");
}

#[tokio::test]
async fn admin_routes_answer_only_to_the_internal_secret() {
    let (store, api_key) = testing::account_key().await;
    let server = spawn_server(store).await;

    let api_key_auth = format!("Bearer {api_key}");
    for path in [
        "/admin/keys",
        "/admin/accounts",
        "/admin/workers",
        "/admin/stats",
        "/admin/routing?account_id=acct-1",
        "/admin/routing/stats?account_id=acct-1",
    ] {
        for headers in [
            &[][..],
            &[("Authorization", "Bearer not-the-internal-secret")],
            &[("Authorization", api_key_auth.as_str())],
        ] {
            let (status, _) = http_request(server.addr, "GET", path, headers, None).await;
            assert_eq!(status, 403, "{path} with {headers:?}");
        }

        let (status, body) = http_request(
            server.addr,
            "GET",
            path,
            &[("Authorization", &internal_auth())],
            None,
        )
        .await;
        assert_eq!(status, 200, "{path}: {body}");
    }
}

#[tokio::test]
async fn admin_routes_answer_to_nothing_when_the_relay_has_no_internal_secret() {
    let (store, api_key) = testing::account_key().await;
    let server = spawn_server_with_internal_secret(None, store).await;

    let api_key_auth = format!("Bearer {api_key}");
    for path in ["/admin/keys", "/admin/accounts", "/admin/workers"] {
        for headers in [
            &[][..],
            &[("Authorization", "Bearer ")],
            &[("Authorization", &internal_auth())],
            &[("Authorization", api_key_auth.as_str())],
        ] {
            let (status, _) = http_request(server.addr, "GET", path, headers, None).await;
            assert_eq!(status, 403, "{path} with {headers:?}");
        }
    }
}

#[tokio::test]
async fn admin_routing_refuses_a_call_that_names_no_account() {
    let server = spawn_server(new_store()).await;
    let config = r#"{"config": {"default_policy": {"strategy": "round_robin"}}}"#;

    for (method, body) in [("GET", None), ("PUT", Some(config)), ("POST", Some(config))] {
        // The internal secret acts for no account, so it has to name one.
        let (status, refused) = http_request(
            server.addr,
            method,
            "/admin/routing",
            &[("Authorization", &internal_auth())],
            body,
        )
        .await;
        assert_eq!(status, 400, "{method}: {refused}");
        let refused: Value = serde_json::from_str(&refused).expect("parse refusal");
        assert_eq!(refused["error"]["type"], "account_required", "{method}");

        // A name that could not be an account's is not one either.
        let (status, refused) = http_request(
            server.addr,
            method,
            "/admin/routing?account_id=two%20words",
            &[("Authorization", &internal_auth())],
            body,
        )
        .await;
        assert_eq!(status, 400, "{method}: {refused}");
        let refused: Value = serde_json::from_str(&refused).expect("parse refusal");
        assert_eq!(refused["error"]["type"], "invalid_request", "{method}");

        let (status, answer) = http_request(
            server.addr,
            method,
            "/admin/routing?account_id=acct-1",
            &[("Authorization", &internal_auth())],
            body,
        )
        .await;
        assert_eq!(status, 200, "{method}: {answer}");
    }

    // What was saved is the named account's, and no other account's: one
    // that saved nothing has the built-in default.
    for (account, strategy) in [("acct-1", "round_robin"), ("acct-2", "prefix_aware")] {
        let (status, answer) = http_request(
            server.addr,
            "GET",
            &format!("/admin/routing?account_id={account}"),
            &[("Authorization", &internal_auth())],
            None,
        )
        .await;
        assert_eq!(status, 200, "{account}: {answer}");
        let answer: Value = serde_json::from_str(&answer).expect("parse routing state");
        assert_eq!(
            answer["config"]["default_policy"]["strategy"], strategy,
            "{account}"
        );
    }
}

#[tokio::test]
async fn admin_accounts_lists_only_the_accounts_that_have_a_key() {
    let store = new_store();
    let server = spawn_server(Arc::clone(&store)).await;
    let accounts = || async {
        let (status, body) = http_request(
            server.addr,
            "GET",
            "/admin/accounts",
            &[("Authorization", &internal_auth())],
            None,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        serde_json::from_str::<Value>(&body).expect("parse accounts response")
    };

    // A relay nobody has a key on has no account: none is there from the
    // start.
    assert_eq!(accounts().await, json!({"accounts": []}));

    for (name, account) in [
        ("laptop", "acct-1"),
        ("server", "acct-1"),
        ("home", "relay"),
    ] {
        store
            .create_key_in(name.to_string(), account.to_string())
            .await
            .unwrap();
    }

    let listed = accounts().await;
    let listed = listed["accounts"].as_array().expect("accounts is array");
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert_eq!(listed[0]["account_id"], "acct-1");
    assert_eq!(listed[0]["virtual_models"], 0);
    let mut names = listed[0]["keys"]
        .as_array()
        .expect("keys is array")
        .iter()
        .map(|key| key["name"].as_str().expect("key name"))
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(names, ["laptop", "server"]);
    // An account named `relay` is listed like any other, by its keys.
    assert_eq!(listed[1]["account_id"], "relay");
    assert_eq!(listed[1]["keys"][0]["name"], "home");
}

#[tokio::test]
async fn admin_list_keys_keeps_to_the_account_it_is_asked_for() {
    let store = new_store();
    let server = spawn_server(Arc::clone(&store)).await;
    for (name, account) in [
        ("laptop", "acct-1"),
        ("server", "acct-1"),
        ("home", "acct-2"),
    ] {
        store
            .create_key_in(name.to_string(), account.to_string())
            .await
            .unwrap();
    }
    let names_of = |path: &'static str| async move {
        let (status, body) = http_request(
            server.addr,
            "GET",
            path,
            &[("Authorization", &internal_auth())],
            None,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let listed: Value = serde_json::from_str(&body).expect("parse keys response");
        let mut names = listed["keys"]
            .as_array()
            .expect("keys is array")
            .iter()
            .map(|key| key["name"].as_str().expect("key name").to_string())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };

    assert_eq!(names_of("/admin/keys").await, ["home", "laptop", "server"]);
    assert_eq!(
        names_of("/admin/keys?account_id=acct-1").await,
        ["laptop", "server"]
    );
    assert_eq!(names_of("/admin/keys?account_id=acct-2").await, ["home"]);
    assert_eq!(
        names_of("/admin/keys?account_id=nobody").await,
        Vec::<String>::new()
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn an_account_takes_over_the_keys_and_routing_settings_of_another() {
    let store = new_store();
    let server = spawn_server(Arc::clone(&store)).await;
    // What a relay from before accounts kept is in the account `relay`.
    let (old_key, old_secret) = store
        .create_key_in("from-before".to_string(), "relay".to_string())
        .await
        .unwrap();
    let (revoked_key, _) = store
        .create_key_in("revoked-before".to_string(), "relay".to_string())
        .await
        .unwrap();
    store.revoke_key(&revoked_key.id).await.unwrap();
    let (_, bystander_secret) = store
        .create_key_in("bystander".to_string(), "acct-9".to_string())
        .await
        .unwrap();
    let (status, body) = http_request(
        server.addr,
        "PUT",
        "/admin/routing?account_id=relay",
        &[
            ("Authorization", &internal_auth()),
            ("Content-Type", "application/json"),
        ],
        Some(r#"{"config":{"expose_debug_headers":true}}"#),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    let transfer = |from: &'static str, to: &'static str, auth: String| async move {
        http_request(
            server.addr,
            "POST",
            "/admin/accounts/transfer",
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            Some(&json!({"from_account_id": from, "to_account_id": to}).to_string()),
        )
        .await
    };

    // Only the dashboard's secret moves things between accounts.
    let (status, _) = transfer("relay", "first", format!("Bearer {old_secret}")).await;
    assert_eq!(status, 403);
    let (status, _) = transfer("relay", "relay", internal_auth()).await;
    assert_eq!(status, 400);
    let (status, _) = transfer("relay", "not an account", internal_auth()).await;
    assert_eq!(status, 400);

    let (status, body) = transfer("relay", "first", internal_auth()).await;
    assert_eq!(status, 200, "{body}");
    let moved: Value = serde_json::from_str(&body).expect("parse transfer response");
    assert_eq!(moved["keys_moved"], json!([old_key.id]));
    assert_eq!(moved["routing_moved"], true);
    // This relay keeps no virtual models, so there is nothing of them to report.
    assert!(moved.get("fleet").is_none(), "{moved}");

    // The key still works, and now acts for the account that took over.
    let (status, body) = http_request(
        server.addr,
        "GET",
        "/v1/routing",
        &[("Authorization", &format!("Bearer {old_secret}"))],
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let routing: Value = serde_json::from_str(&body).expect("parse routing state");
    assert_eq!(routing["config"]["expose_debug_headers"], true, "{routing}");
    let keys = store.list_keys().await.unwrap();
    let account_of = |name: &str| {
        keys.iter()
            .find(|key| key.name == name)
            .map(|key| key.account_id.clone())
            .expect("key is listed")
    };
    assert_eq!(account_of("from-before"), "first");
    assert_eq!(account_of("bystander"), "acct-9");
    // A revoked key is nobody's to take over.
    assert_eq!(account_of("revoked-before"), "relay");

    // The account that handed over has no settings of its own left, and
    // another account's are untouched.
    let (status, body) = http_request(
        server.addr,
        "GET",
        "/admin/routing?account_id=relay",
        &[("Authorization", &internal_auth())],
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let left: Value = serde_json::from_str(&body).expect("parse routing state");
    assert_ne!(left["config"]["expose_debug_headers"], true, "{left}");
    let (status, body) = http_request(
        server.addr,
        "GET",
        "/v1/routing",
        &[("Authorization", &format!("Bearer {bystander_secret}"))],
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let bystander: Value = serde_json::from_str(&body).expect("parse routing state");
    assert_ne!(
        bystander["config"]["expose_debug_headers"], true,
        "{bystander}"
    );

    // Handing over again moves nothing.
    let (status, body) = transfer("relay", "first", internal_auth()).await;
    assert_eq!(status, 200, "{body}");
    let again: Value = serde_json::from_str(&body).expect("parse transfer response");
    assert_eq!(again["keys_moved"], json!([]));
    assert_eq!(again["routing_moved"], false);
}

#[tokio::test]
async fn admin_list_keys_returns_metadata_without_secrets() {
    let store = new_store();
    store
        .create_key_in("key-one".to_string(), "acct-1".to_string())
        .await
        .unwrap();
    store
        .create_key_in("key-two".to_string(), "acct-1".to_string())
        .await
        .unwrap();

    let server = spawn_server(store).await;

    let (status, body) = http_request(
        server.addr,
        "GET",
        "/admin/keys",
        &[("Authorization", &internal_auth())],
        None,
    )
    .await;

    assert_eq!(status, 200);
    let json: Value = serde_json::from_str(&body).expect("parse list keys response");
    let keys = json["keys"].as_array().expect("keys is array");
    assert_eq!(keys.len(), 2);

    for key in keys {
        assert!(key["id"].is_string());
        assert!(key["name"].is_string());
        assert!(key["prefix"].is_string());
        assert!(key["created_at"].is_number());
        // Every key says which account it is in.
        assert_eq!(key["account_id"], "acct-1");
        // Secret must never appear in list response
        assert!(key.get("secret").is_none() || key["secret"].is_null());
        assert!(key.get("hash").is_none() || key["hash"].is_null());
    }
}

#[tokio::test]
async fn admin_revoke_key_marks_key_as_revoked() {
    let store = new_store();
    let (metadata, _) = store
        .create_key_in("to-revoke".to_string(), "acct-1".to_string())
        .await
        .unwrap();

    let server = spawn_server(store).await;

    let (status, _) = http_request(
        server.addr,
        "DELETE",
        &format!("/admin/keys/{}", metadata.id),
        &[("Authorization", &internal_auth())],
        None,
    )
    .await;

    assert_eq!(status, 204);
}

#[tokio::test]
async fn admin_revoke_nonexistent_key_returns_404() {
    let store = new_store();
    let server = spawn_server(store).await;

    let (status, _) = http_request(
        server.addr,
        "DELETE",
        "/admin/keys/nonexistent-id",
        &[("Authorization", &internal_auth())],
        None,
    )
    .await;

    assert_eq!(status, 404);
}

// --- Client API key auth tests ---

#[tokio::test]
async fn no_route_serves_a_request_without_an_api_key() {
    let store = new_store();
    let server = spawn_server(store).await;

    let chat = r#"{"model": "test-model", "stream": false}"#;
    let routing = r#"{"config": {}}"#;
    for (method, path, body) in [
        ("GET", "/v1/models", None),
        ("GET", "/models", None),
        ("POST", "/v1/chat/completions", Some(chat)),
        ("POST", "/v1/messages", Some(chat)),
        ("POST", "/v1/responses", Some(chat)),
        ("GET", "/v1/routing", None),
        ("PUT", "/v1/routing", Some(routing)),
        ("GET", "/v1/routing/stats", None),
        // Paths the relay has no route for go to a worker, and need a key
        // as much.
        ("GET", "/props?model=test-model", None),
        ("POST", "/any/other/path", Some(chat)),
    ] {
        let (status, answer) = http_request(server.addr, method, path, &[], body).await;
        assert_eq!(status, 401, "{method} {path}: {answer}");
        let answer: Value = serde_json::from_str(&answer).expect("parse error response");
        assert_eq!(answer, auth_error("API key required"), "{method} {path}");

        // A key the relay does not know is no better, in either header a
        // client may send one in.
        for headers in [
            [("Authorization", "Bearer mr_live_invalid_key_here")],
            [("x-api-key", "mr_live_invalid_key_here")],
        ] {
            let (status, answer) = http_request(server.addr, method, path, &headers, body).await;
            assert_eq!(status, 401, "{method} {path} with {headers:?}: {answer}");
            let answer: Value = serde_json::from_str(&answer).expect("parse error response");
            assert_eq!(
                answer,
                auth_error("Invalid API key"),
                "{method} {path} with {headers:?}"
            );
        }
    }
}

#[tokio::test]
async fn v1_route_returns_401_without_api_key() {
    let store = new_store();
    let server = spawn_server(store).await;

    let (status, body) = http_request(
        server.addr,
        "POST",
        "/v1/chat/completions",
        &[],
        Some(r#"{"model": "test-model", "stream": false}"#),
    )
    .await;

    assert_eq!(status, 401);
    let json: Value = serde_json::from_str(&body).expect("parse error response");
    assert_eq!(json["error"]["type"], "auth_error");
    assert_eq!(json["error"]["message"], "API key required");
}

#[tokio::test]
async fn v1_route_returns_401_with_unknown_api_key() {
    let store = new_store();
    let server = spawn_server(store).await;

    let (status, body) = http_request(
        server.addr,
        "POST",
        "/v1/chat/completions",
        &[("Authorization", "Bearer mr_live_invalid_key_here")],
        Some(r#"{"model": "test-model", "stream": false}"#),
    )
    .await;

    assert_eq!(status, 401);
    let json: Value = serde_json::from_str(&body).expect("parse error response");
    assert_eq!(json["error"]["type"], "auth_error");
    assert_eq!(json["error"]["message"], "Invalid API key");
}

#[tokio::test]
async fn v1_route_accepts_valid_api_key() {
    let store = new_store();
    let (_, secret) = store
        .create_key_in("valid-key".to_string(), "acct-1".to_string())
        .await
        .unwrap();

    let server = spawn_server(store).await;

    // With a valid key, we should pass auth and get 503 (no workers), not
    // 401, whichever header the key comes in.
    let bearer = format!("Bearer {secret}");
    for headers in [
        [("Authorization", bearer.as_str())],
        [("x-api-key", secret.as_str())],
    ] {
        let (status, _) = http_request(
            server.addr,
            "POST",
            "/v1/chat/completions",
            &headers,
            Some(r#"{"model": "test-model", "stream": false}"#),
        )
        .await;

        assert_eq!(
            status, 503,
            "should get 503 (no workers) after passing auth, not 401: {headers:?}"
        );
    }
}

#[tokio::test]
async fn v1_routing_answers_only_to_api_keys_and_keeps_to_the_keys_account() {
    let store = new_store();
    let first = testing::key_in(&store, "acct-1").await;
    let second = testing::key_in(&store, "acct-2").await;
    let server = spawn_server(store).await;
    let round_robin = r#"{"config": {"default_policy": {"strategy": "round_robin"}}}"#;

    // The internal secret is for `/admin/*`. Under `/v1` it is a key the
    // relay does not know.
    for (method, path, body) in [
        ("GET", "/v1/routing", None),
        ("PUT", "/v1/routing", Some(round_robin)),
        ("POST", "/v1/routing", Some(round_robin)),
        ("GET", "/v1/routing/stats", None),
        ("GET", "/v1/models", None),
    ] {
        let (status, answer) = http_request(
            server.addr,
            method,
            path,
            &[("Authorization", &internal_auth())],
            body,
        )
        .await;
        assert_eq!(status, 401, "{method} {path}: {answer}");
        let answer: Value = serde_json::from_str(&answer).expect("parse error response");
        assert_eq!(answer, auth_error("Invalid API key"), "{method} {path}");
    }

    // A key saves routing settings for its own account.
    let (status, saved) = http_request(
        server.addr,
        "PUT",
        "/v1/routing",
        &[("Authorization", &format!("Bearer {first}"))],
        Some(round_robin),
    )
    .await;
    assert_eq!(status, 200, "{saved}");

    // The other account has saved none and has the built-in default:
    // nothing reaches it from the first, by its key or as `/admin` sees it.
    for (key, account, strategy) in [
        (&first, "acct-1", "round_robin"),
        (&second, "acct-2", "prefix_aware"),
    ] {
        let (status, own) = http_request(
            server.addr,
            "GET",
            "/v1/routing",
            &[("Authorization", &format!("Bearer {key}"))],
            None,
        )
        .await;
        assert_eq!(status, 200, "{account}: {own}");
        let own: Value = serde_json::from_str(&own).expect("parse routing state");
        assert_eq!(
            own["config"]["default_policy"]["strategy"], strategy,
            "{account}"
        );

        let (status, named) = http_request(
            server.addr,
            "GET",
            &format!("/admin/routing?account_id={account}"),
            &[("Authorization", &internal_auth())],
            None,
        )
        .await;
        assert_eq!(status, 200, "{account}: {named}");
        let named: Value = serde_json::from_str(&named).expect("parse routing state");
        assert_eq!(named["config"], own["config"], "{account}");
    }
}

#[tokio::test]
async fn revoked_key_returns_401_on_v1_routes() {
    let store = new_store();
    let (metadata, secret) = store
        .create_key_in("will-revoke".to_string(), "acct-1".to_string())
        .await
        .unwrap();
    store.revoke_key(&metadata.id).await.unwrap();

    let server = spawn_server(store).await;

    let (status, _) = http_request(
        server.addr,
        "POST",
        "/v1/chat/completions",
        &[("Authorization", &format!("Bearer {secret}"))],
        Some(r#"{"model": "test-model", "stream": false}"#),
    )
    .await;

    assert_eq!(status, 401, "revoked key should be rejected");
}

#[tokio::test]
async fn messages_route_enforces_api_key_auth() {
    let store = new_store();
    let server = spawn_server(store).await;

    let (status, _) = http_request(
        server.addr,
        "POST",
        "/v1/messages",
        &[],
        Some(r#"{"model": "claude-3", "stream": false}"#),
    )
    .await;

    assert_eq!(status, 401);
}

#[tokio::test]
async fn responses_route_enforces_api_key_auth() {
    let store = new_store();
    let server = spawn_server(store).await;

    let (status, _) = http_request(
        server.addr,
        "POST",
        "/v1/responses",
        &[],
        Some(r#"{"model": "gpt-4o", "stream": false}"#),
    )
    .await;

    assert_eq!(status, 401);
}
