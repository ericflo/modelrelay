//! End-to-end HTTP tests for the workload telemetry snapshot, SSE demand
//! wake stream, imperative fleet controls, and agent status reporting.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use modelrelay_fleet::cloud::mock::MockConnector;
use modelrelay_fleet::{Fleet, FleetConfig, MemoryFleetStore, SecretBox};
use modelrelay_protocol::RegisterMessage;
use modelrelay_protocol::fleet_api::{
    AgenticOrchestratorConfig, CloudKind, FleetSettings, InstanceState, InstanceView,
    LaunchInstanceRequest, OrchestratorMode,
};
use modelrelay_protocol::workload_api::{
    AgentHistoryItem, AgentHistoryResponse, AgentStateKind, AgentStatusReport, AgentStatusView,
    AgentTurnSummary, AgentUsageSummary, AgenticAccountsResponse, DemandEventKind,
    WorkloadModelKind, WorkloadSnapshot, WorkloadStreamEvent,
};
use modelrelay_server::{
    CoreRelay, FleetHttpOptions, INTERNAL_AGENT_HEADER, ProxyHttpApp, ProxyServerCore,
    WorkerSocketApp, testing,
};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::time::timeout;

struct TestRelay {
    addr: SocketAddr,
    core: Arc<Mutex<ProxyServerCore>>,
    clouds: MockConnector,
    http: reqwest::Client,
    key: String,
}

impl TestRelay {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let core = Arc::new(Mutex::new(ProxyServerCore::new()));
        let clouds = MockConnector::new();
        let (keys, key) = testing::account_key().await;
        let fleet = Fleet::open(
            FleetConfig {
                public_url: Some(format!("http://{addr}")),
                ephemeral: false,
                tick: Duration::from_millis(40),
                listing_secs: 0,
                ..FleetConfig::default()
            },
            Arc::new(MemoryFleetStore::new()),
            Arc::new(clouds.clone()),
            SecretBox::new(Some("test-passphrase")),
            Arc::new(CoreRelay::new(Arc::clone(&core))),
        )
        .await
        .expect("fleet");
        core.lock().await.set_demand_notifier(fleet.waker());
        let app = ProxyHttpApp::new(Arc::clone(&core))
            .with_models_provider("local")
            .with_worker_socket_app(WorkerSocketApp::new(Arc::clone(&core)))
            .with_internal_secret(Some("internal-secret".to_string()))
            .with_api_key_store(keys)
            .with_fleet(Arc::clone(&fleet), FleetHttpOptions::default());
        tokio::spawn(fleet.run(std::future::pending()));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app.router()).await;
        });
        Self {
            addr,
            core,
            clouds,
            http: reqwest::Client::new(),
            key,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn workload_snapshot_demand_stream_and_imperative_fleet_controls_work_end_to_end() {
    let relay = TestRelay::start().await;
    let runpod = relay.clouds.cloud(CloudKind::Runpod);
    runpod.set_offers(vec![runpod.offer("rp-4090-1", "RTX 4090", 24, 0.42)]);

    // Store RunPod key.
    let resp = relay
        .http
        .put(relay.url("/v1/fleet/credentials/runpod"))
        .bearer_auth(&relay.key)
        .json(&json!({ "api_key": "rpa_test_key_123456", "enabled": true }))
        .send()
        .await
        .expect("put cred");
    assert!(resp.status().is_success(), "cred status {}", resp.status());

    // Register a virtual model.
    let resp = relay
        .http
        .post(relay.url("/v1/virtual-models"))
        .bearer_auth(&relay.key)
        .json(&json!({
            "model_id": "acme/coder",
            "type": "vllm",
            "source": "Qwen/Qwen2.5-Coder-7B-Instruct",
            "constraints": { "min_vram_gb": 24 },
            "scaling": { "cold_start_timeout_secs": 300, "max_instances": 3, "scale_up_at_concurrency": 12, "scale_up_sustain_secs": 60 }
        }))
        .send()
        .await
        .expect("create virtual model");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    // Switch account into Agentic orchestrator mode.
    let resp = relay
        .http
        .put(relay.url("/v1/fleet/settings"))
        .bearer_auth(&relay.key)
        .json(&FleetSettings {
            enabled: true,
            max_instances: 3,
            max_hourly_usd: 5.0,
            max_instance_hourly_usd: 2.0,
            daily_budget_usd: Some(25.0),
            orchestrator_mode: OrchestratorMode::Agentic,
            agentic: Some(AgenticOrchestratorConfig {
                model_id: Some("local/brain".to_string()),
                thinking_level: Some("medium".to_string()),
                poll_interval_secs: 150,
                on_demand_cooldown_secs: 15,
                instructions: Some("Prefer RunPod for coder workloads".to_string()),
                auto_bootstrap_agent_model: true,
            }),
            ..FleetSettings::default()
        })
        .send()
        .await
        .expect("put settings");
    assert!(resp.status().is_success(), "settings {}", resp.status());

    // Register a real local worker + unified pool so all three model kinds appear in catalog.
    {
        let mut core = relay.core.lock().await;
        core.register_worker_for_owner(
            "local",
            RegisterMessage {
                worker_name: "home-box".to_string(),
                models: vec!["local/brain".to_string()],
                max_concurrent: 2,
                current_load: Some(0),
                protocol_version: None,
                endpoint_prefixes: Vec::new(),
                model_metadata: std::collections::BTreeMap::new(),
                max_ws_message_bytes: None,
            },
            testing::ACCOUNT.to_string(),
        );
        core.set_routing_config_for_owner(
            testing::ACCOUNT.to_string(),
            modelrelay_protocol::admin_api::TenantRoutingConfig {
                groups: vec![modelrelay_protocol::admin_api::ModelRoutingGroupConfig {
                    id: "pool-1".to_string(),
                    name: "Hybrid Pool".to_string(),
                    mode: modelrelay_protocol::admin_api::ModelGroupMode::UnifiedPool,
                    pool_model_id: Some("acme/hybrid".to_string()),
                    targets: vec![modelrelay_protocol::admin_api::ModelGroupTarget {
                        worker_name: None,
                        model_id: "acme/coder".to_string(),
                    }],
                    policy: modelrelay_protocol::admin_api::RoutingPolicyConfig::default(),
                }],
                ..Default::default()
            },
        );
    }

    // Subscribe to the real-time SSE demand stream.
    let mut sse_resp = relay
        .http
        .get(relay.url("/v1/workload/events"))
        .bearer_auth(&relay.key)
        .send()
        .await
        .expect("connect sse");
    assert!(sse_resp.status().is_success());

    // Send a client request to the cold virtual model in the background; it should
    // queue (agentic mode doesn't auto-launch) and emit a `cold_virtual_model` SSE demand event.
    let client_req_http = relay.http.clone();
    let client_req_url = relay.url("/v1/chat/completions");
    let client_req_key = relay.key.clone();
    let pending_client = tokio::spawn(async move {
        let _ = client_req_http
            .post(client_req_url)
            .bearer_auth(client_req_key)
            .json(&json!({
                "model": "acme/coder",
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .send()
            .await;
    });

    // Read SSE until we receive the Demand event.
    let mut buf = String::new();
    let demand_event: WorkloadStreamEvent = timeout(Duration::from_secs(5), async {
        loop {
            let chunk = sse_resp
                .chunk()
                .await
                .expect("sse bytes")
                .expect("sse chunk");
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = buf.find("\n\n") {
                let frame = buf[..pos].to_string();
                buf.drain(..pos + 2);
                for line in frame.lines() {
                    if let Some(data) = line.strip_prefix("data:") {
                        let parsed: WorkloadStreamEvent =
                            serde_json::from_str(data.trim()).expect("valid event json");
                        return parsed;
                    }
                }
            }
        }
    })
    .await
    .expect("received sse demand event");

    match demand_event {
        WorkloadStreamEvent::Demand(ev) => {
            assert_eq!(ev.model_id, "acme/coder");
            assert_eq!(ev.kind, DemandEventKind::ColdVirtualModel);
            assert!(ev.is_virtual_model);
            assert_eq!(ev.queue_depth_for_model, 1);
        }
        other => panic!("expected Demand event, got {other:?}"),
    }

    // Internal-agent tagged requests must NOT emit recursive demand events.
    let internal_req_http = relay.http.clone();
    let internal_req_url = relay.url("/v1/chat/completions");
    let internal_req_key = relay.key.clone();
    let pending_internal = tokio::spawn(async move {
        let _ = internal_req_http
            .post(internal_req_url)
            .bearer_auth(internal_req_key)
            .header(INTERNAL_AGENT_HEADER, "1")
            .json(&json!({
                "model": "acme/coder",
                "messages": [{"role": "user", "content": "internal ping"}]
            }))
            .send()
            .await;
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    // Sample queue depths to verify rolling stats reflect live queues.
    relay.core.lock().await.sample_workload_telemetry();

    // Fetch comprehensive workload snapshot.
    let snapshot: WorkloadSnapshot = relay
        .http
        .get(relay.url("/v1/workload/snapshot"))
        .bearer_auth(&relay.key)
        .send()
        .await
        .expect("snapshot")
        .json()
        .await
        .expect("parse snapshot");
    assert_eq!(
        snapshot.fleet_settings.orchestrator_mode,
        OrchestratorMode::Agentic
    );
    assert_eq!(snapshot.system_windows.len(), 3);
    assert_eq!(snapshot.system_windows[0].window_secs, 150);
    assert!(snapshot.system_windows[0].queue_depth.max.unwrap_or(0.0) >= 1.0);
    assert!(
        snapshot
            .model_catalog
            .iter()
            .any(|m| m.model_id == "acme/coder" && m.kind == WorkloadModelKind::Virtual)
    );
    assert!(
        snapshot
            .model_catalog
            .iter()
            .any(|m| m.model_id == "local/brain" && m.kind == WorkloadModelKind::Real)
    );
    assert!(
        snapshot
            .model_catalog
            .iter()
            .any(|m| m.model_id == "acme/hybrid" && m.kind == WorkloadModelKind::Grouped)
    );

    // Agent imperatively launches an instance on demand!
    let launched: InstanceView = relay
        .http
        .post(relay.url("/v1/fleet/instances"))
        .bearer_auth(&relay.key)
        .header(INTERNAL_AGENT_HEADER, "1")
        .json(&LaunchInstanceRequest {
            autoscale: false,
            model_id: "acme/coder".to_string(),
            cloud: Some(CloudKind::Runpod),
            gpu_models: None,
            max_hourly_usd: Some(0.50),
            offer_id: Some("rp-4090-1".to_string()),
            reason: Some("spinning up on demand for queued coder request".to_string()),
            hedge_for: None,
            replaces: None,
            reuse_standby: true,
        })
        .send()
        .await
        .expect("launch instance")
        .json()
        .await
        .expect("parse launched instance");
    assert_eq!(launched.model_id, "acme/coder");

    // The agent's ordinary header opts in even on older agent versions and
    // even if the request body claims otherwise. The cold start still worked.
    let extra = relay
        .http
        .post(relay.url("/v1/fleet/instances"))
        .bearer_auth(&relay.key)
        .header(INTERNAL_AGENT_HEADER, "1")
        .json(&json!({"model_id":"acme/coder","autoscale":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(extra.status(), reqwest::StatusCode::CONFLICT);
    assert!(extra.text().await.unwrap().contains("sustained demand"));
    assert_eq!(launched.cloud, Some(CloudKind::Runpod));

    // Agent inspects the instance and then drains/ends it.
    let fetched: InstanceView = relay
        .http
        .get(relay.url(&format!("/v1/fleet/instances/{}", launched.id)))
        .bearer_auth(&relay.key)
        .send()
        .await
        .expect("get instance")
        .json()
        .await
        .expect("parse instance");
    assert_eq!(fetched.id, launched.id);

    let drained: InstanceView = relay
        .http
        .post(relay.url(&format!("/v1/fleet/instances/{}/drain", launched.id)))
        .bearer_auth(&relay.key)
        .json(&json!({ "reason": "test complete" }))
        .send()
        .await
        .expect("drain instance")
        .json()
        .await
        .expect("parse drained instance");
    assert!(matches!(
        drained.state,
        InstanceState::Draining | InstanceState::Terminating | InstanceState::Terminated
    ));

    // Agent posts a heartbeat + turn report, and dashboard/API reads it back.
    let report = AgentStatusReport {
        agent_instance_id: "agent-test-1".to_string(),
        state: AgentStateKind::Idle,
        model_id: Some("local/brain".to_string()),
        thinking_level: Some("medium".to_string()),
        session_id: Some("root".to_string()),
        total_turns: 4,
        compactions: 1,
        next_poll_at: Some(1_800_000_150),
        last_heartbeat_at: 0,
        last_error: None,
        usage: AgentUsageSummary {
            input_tokens: 12000,
            output_tokens: 900,
            cache_read_tokens: 9500,
            cache_write_tokens: 500,
            total_cost_usd: 0.0,
        },
        notes: vec!["RunPod 4090 boots in ~90s".to_string()],
        recent_turns: vec![AgentTurnSummary {
            turn_id: "turn-4".to_string(),
            started_at: 1_800_000_000,
            finished_at: 1_800_000_003,
            trigger_kind: "on_demand".to_string(),
            trigger_summary: "acme/coder cold_virtual_model".to_string(),
            model_id: "local/brain".to_string(),
            tool_calls: Vec::new(),
            decision_summary: "Launched 1x RTX 4090 on RunPod".to_string(),
            thinking_summary: Some(
                "Queue rising on acme/coder; RunPod 4090 is cheapest.".to_string(),
            ),
            error: None,
            input_tokens: 3000,
            output_tokens: 200,
            cache_read_tokens: 2500,
            reasoning_tokens: 140,
        }],
    };
    let report_resp = relay
        .http
        .post(relay.url("/v1/workload/agent/report"))
        .bearer_auth(&relay.key)
        .json(&report)
        .send()
        .await
        .expect("post report");
    assert_eq!(report_resp.status(), reqwest::StatusCode::NO_CONTENT);

    let status: AgentStatusView = relay
        .http
        .get(relay.url("/v1/workload/agent/status"))
        .bearer_auth(&relay.key)
        .send()
        .await
        .expect("get agent status")
        .json()
        .await
        .expect("parse status");
    assert!(status.connected);
    assert_eq!(status.orchestrator_mode, OrchestratorMode::Agentic);
    assert_eq!(status.report.as_ref().unwrap().total_turns, 4);
    assert_eq!(status.report.as_ref().unwrap().compactions, 1);

    // Manual trigger emits a ManualTrigger SSE event.
    let trig_resp = relay
        .http
        .post(relay.url("/v1/workload/agent/trigger"))
        .bearer_auth(&relay.key)
        .json(&json!({ "reason": "operator clicked run now" }))
        .send()
        .await
        .expect("post trigger");
    assert_eq!(trig_resp.status(), reqwest::StatusCode::ACCEPTED);

    let trigger_event: WorkloadStreamEvent = timeout(Duration::from_secs(5), async {
        loop {
            let chunk = sse_resp
                .chunk()
                .await
                .expect("sse bytes")
                .expect("sse chunk");
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = buf.find("\n\n") {
                let frame = buf[..pos].to_string();
                buf.drain(..pos + 2);
                for line in frame.lines() {
                    if let Some(data) = line.strip_prefix("data:") {
                        let parsed: WorkloadStreamEvent =
                            serde_json::from_str(data.trim()).expect("valid event json");
                        return parsed;
                    }
                }
            }
        }
    })
    .await
    .expect("received manual trigger event");

    match trigger_event {
        WorkloadStreamEvent::ManualTrigger { reason, .. } => {
            assert_eq!(reason, "operator clicked run now");
        }
        other => panic!(
            "expected ManualTrigger (and NOT a recursive demand event from internal agent), got {other:?}"
        ),
    }

    // Multi-account admin endpoints for the hosted epsilon modelrelay-agent pod:
    // 1. Unauthorized caller is rejected.
    let unauth = relay
        .http
        .get(relay.url("/admin/workload/accounts"))
        .send()
        .await
        .expect("unauth");
    assert_eq!(unauth.status(), reqwest::StatusCode::FORBIDDEN);

    // 2. Discover active agentic accounts using internal secret.
    let accounts_resp: AgenticAccountsResponse = relay
        .http
        .get(relay.url("/admin/workload/accounts"))
        .bearer_auth("internal-secret")
        .send()
        .await
        .expect("agentic accounts")
        .json()
        .await
        .expect("parse accounts");
    assert_eq!(accounts_resp.data.len(), 1);
    let acct_id = accounts_resp.data[0].account_id.clone();
    assert_eq!(
        accounts_resp.data[0].model_id.as_deref(),
        Some("local/brain")
    );

    // 3. Hosted daemon heartbeat marks hosted_agent_online = true.
    let hb = relay
        .http
        .post(relay.url("/admin/workload/agent/daemon-heartbeat"))
        .bearer_auth("internal-secret")
        .send()
        .await
        .expect("daemon hb");
    assert_eq!(hb.status(), reqwest::StatusCode::NO_CONTENT);

    let status2: AgentStatusView = relay
        .http
        .get(relay.url("/v1/workload/agent/status"))
        .bearer_auth(&relay.key)
        .send()
        .await
        .expect("status2")
        .json()
        .await
        .expect("parse status2");
    assert!(status2.hosted_agent_online);

    // 3b. History listing and single-item detail work via /v1 and /admin.
    let history: AgentHistoryResponse = relay
        .http
        .get(relay.url("/v1/workload/agent/history?limit=10&trigger=on_demand&q=RunPod"))
        .bearer_auth(&relay.key)
        .send()
        .await
        .expect("history list")
        .json()
        .await
        .expect("parse history list");
    assert_eq!(history.items.len(), 1);
    assert_eq!(history.items[0].reasoning_tokens, 140);
    assert!(
        history.items[0]
            .thinking_preview
            .as_deref()
            .unwrap_or("")
            .contains("RunPod 4090")
    );

    let detail: AgentHistoryItem = relay
        .http
        .get(relay.url(&format!(
            "/admin/workload/agent/history/{}?account_id={acct_id}",
            history.items[0].id
        )))
        .bearer_auth("internal-secret")
        .send()
        .await
        .expect("history detail")
        .json()
        .await
        .expect("parse history detail");
    assert_eq!(detail.id, history.items[0].id);
    assert_eq!(
        detail.steps[0].thinking.as_deref(),
        Some("Queue rising on acme/coder; RunPod 4090 is cheapest.")
    );

    // 4. Admin-scoped model listing works without raw user API keys.
    let admin_models: serde_json::Value = relay
        .http
        .get(relay.url(&format!("/admin/inference/{acct_id}/v1/models")))
        .bearer_auth("internal-secret")
        .send()
        .await
        .expect("admin models")
        .json()
        .await
        .expect("parse admin models");
    let model_ids: Vec<&str> = admin_models["data"]
        .as_array()
        .expect("data array")
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(model_ids.contains(&"local/brain"));
    assert!(model_ids.contains(&"acme/coder"));

    // 5. All-accounts SSE stream receives events for any account.
    let mut all_sse = relay
        .http
        .get(relay.url("/admin/workload/events?scope=all"))
        .bearer_auth("internal-secret")
        .send()
        .await
        .expect("all sse");
    assert_eq!(all_sse.status(), reqwest::StatusCode::OK);
    let _ = relay
        .http
        .post(relay.url(&format!(
            "/admin/workload/agent/trigger?account_id={acct_id}"
        )))
        .bearer_auth("internal-secret")
        .json(&json!({ "reason": "global stream check" }))
        .send()
        .await
        .expect("admin trigger");
    let global_event: WorkloadStreamEvent = timeout(Duration::from_secs(5), async {
        let mut gbuf = String::new();
        loop {
            let chunk = all_sse.chunk().await.expect("bytes").expect("chunk");
            gbuf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = gbuf.find("\n\n") {
                let frame = gbuf[..pos].to_string();
                gbuf.drain(..pos + 2);
                for line in frame.lines() {
                    if let Some(data) = line.strip_prefix("data:") {
                        return serde_json::from_str(data.trim()).expect("valid json");
                    }
                }
            }
        }
    })
    .await
    .expect("received global sse event");
    match global_event {
        WorkloadStreamEvent::ManualTrigger {
            account_id, reason, ..
        } => {
            assert_eq!(account_id, acct_id);
            assert_eq!(reason, "global stream check");
        }
        other => panic!("expected ManualTrigger on global stream, got {other:?}"),
    }

    pending_client.abort();
    pending_internal.abort();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn fleet_http_reuse_endpoints_reallocate_standby_and_reload_report() {
    let relay = TestRelay::start().await;
    let runpod = relay.clouds.cloud(CloudKind::Runpod);
    runpod.set_offers(vec![runpod.offer("rp-4090-1", "RTX 4090", 24, 0.42)]);

    // Store RunPod key and two vLLM virtual models.
    let resp = relay
        .http
        .put(relay.url("/v1/fleet/credentials/runpod"))
        .bearer_auth(&relay.key)
        .json(&json!({ "api_key": "rpa_test_key_123456", "enabled": true }))
        .send()
        .await
        .expect("put cred");
    assert!(resp.status().is_success());

    for (id, src) in [
        ("acme/a", "Qwen/Qwen2.5-7B-Instruct"),
        ("acme/b", "Qwen/Qwen2.5-Coder-7B-Instruct"),
    ] {
        let resp = relay
            .http
            .post(relay.url("/v1/virtual-models"))
            .bearer_auth(&relay.key)
            .json(&json!({
                "model_id": id,
                "type": "vllm",
                "source": src,
                "constraints": { "min_vram_gb": 24 }
            }))
            .send()
            .await
            .expect("create model");
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    }

    // Round-trip warm spare settings via PUT/GET /v1/fleet/settings.
    let put_settings = relay
        .http
        .put(relay.url("/v1/fleet/settings"))
        .bearer_auth(&relay.key)
        .json(&FleetSettings {
            enabled: true,
            max_instances: 2,
            reuse_instances: true,
            warm_spare_max_instances: 2,
            warm_spare_ttl_secs: 450,
            orchestrator_mode: OrchestratorMode::Agentic,
            ..FleetSettings::default()
        })
        .send()
        .await
        .expect("put settings");
    assert_eq!(put_settings.status(), reqwest::StatusCode::OK);
    let saved: FleetSettings = put_settings.json().await.expect("settings json");
    assert!(saved.reuse_instances);
    assert_eq!(saved.warm_spare_max_instances, 2);
    assert_eq!(saved.warm_spare_ttl_secs, 450);

    // Launch instance on acme/a and fetch bootstrap to transition it to Booting (generation 1).
    let launched: InstanceView = relay
        .http
        .post(relay.url("/v1/fleet/instances"))
        .bearer_auth(&relay.key)
        .json(&LaunchInstanceRequest {
            autoscale: false,
            model_id: "acme/a".to_string(),
            cloud: Some(CloudKind::Runpod),
            gpu_models: None,
            max_hourly_usd: None,
            offer_id: Some("rp-4090-1".to_string()),
            reason: Some("http reuse test".to_string()),
            hedge_for: None,
            replaces: None,
            reuse_standby: true,
        })
        .send()
        .await
        .expect("launch")
        .json()
        .await
        .expect("parse launch");

    let boot_token = runpod.launches()[0]
        .1
        .script
        .lines()
        .find_map(|line| line.strip_prefix("T='").and_then(|r| r.strip_suffix('\'')))
        .expect("boot token")
        .to_string();

    let stage2_resp = relay
        .http
        .get(relay.url("/v1/fleet/bootstrap"))
        .bearer_auth(&boot_token)
        .send()
        .await
        .expect("bootstrap");
    assert_eq!(stage2_resp.status(), reqwest::StatusCode::OK);

    // Park in warm standby via POST /v1/fleet/instances/{id}/standby.
    let standby_resp = relay
        .http
        .post(relay.url(&format!("/v1/fleet/instances/{}/standby", launched.id)))
        .bearer_auth(&relay.key)
        .json(&json!({ "reason": "park for next model" }))
        .send()
        .await
        .expect("standby");
    assert_eq!(standby_resp.status(), reqwest::StatusCode::ACCEPTED);
    let parked: InstanceView = standby_resp.json().await.expect("standby json");
    assert_eq!(parked.state, InstanceState::Standby);
    assert_eq!(parked.model_id, "");

    // Reporting stale generation 1 returns "reload" over HTTP!
    let report_resp = relay
        .http
        .post(relay.url("/v1/fleet/report"))
        .bearer_auth(&boot_token)
        .header("content-type", "application/x-www-form-urlencoded")
        .body("phase=loading&detail=old+gen&log=&generation=1&cuda_major=12&vram_gb=24&gpu_count=1")
        .send()
        .await
        .expect("report");
    assert_eq!(report_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(report_resp.text().await.expect("body"), "reload");

    // Reallocate to acme/b via POST /v1/fleet/instances/{id}/reallocate.
    let realloc_resp = relay
        .http
        .post(relay.url(&format!("/v1/fleet/instances/{}/reallocate", launched.id)))
        .bearer_auth(&relay.key)
        .json(&json!({
            "model_id": "acme/b",
            "allow_reimage": true,
            "reason": "switch via HTTP"
        }))
        .send()
        .await
        .expect("reallocate");
    assert_eq!(realloc_resp.status(), reqwest::StatusCode::ACCEPTED);
    let switched: InstanceView = realloc_resp.json().await.expect("reallocate json");
    assert_eq!(switched.id, launched.id);
    assert_eq!(switched.model_id, "acme/b");
    assert_eq!(switched.state, InstanceState::Booting);
    assert_eq!(switched.repurposes, 1);
    assert_eq!(runpod.launches().len(), 1, "still only one cloud rental");
}
