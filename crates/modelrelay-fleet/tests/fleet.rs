//! The fleet end to end, against an in-memory cloud and a stand-in relay.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use modelrelay_fleet::cloud::mock::{MockCloud, MockConnector, MockRent};
use modelrelay_fleet::cloud::{CloudError, RentalState};
use modelrelay_fleet::diagnose::SERVER_EXITED;
use modelrelay_fleet::{
    ApiError, FileFleetStore, Fleet, FleetConfig, FleetStore, MemoryFleetStore, RecordKind, Relay,
    RelayView, Report, ReportDirective, Route, Scope, Scopes, SecretBox, WorkerLoad,
};
use modelrelay_protocol::fleet_api::{
    CloudKind, CredentialInput, CredentialProvider, FleetSettings, InstanceState, InstanceView,
    ResourceConstraints, RuntimeKind, VirtualModelSpec, VirtualModelState,
};

use modelrelay_protocol::workload_api::FleetWakeKind;

const START: u64 = 1_800_000_000;

#[derive(Default)]
struct TestRelay {
    view: Mutex<RelayView>,
    observations: AtomicU64,
    wakes: Mutex<Vec<(modelrelay_fleet::ModelKey, FleetWakeKind)>>,
    remaining_wait: Mutex<Option<Duration>>,
    routes: Mutex<Vec<Route>>,
    drained: Mutex<Vec<String>>,
    disconnected: Mutex<Vec<String>>,
}

impl TestRelay {
    fn queue(&self, model: &str, waiting: u32) {
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .queued
            .insert((home(), model.to_string()), waiting);
    }

    fn connect(&self, instance_id: &str, in_flight: u32) {
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .workers
            .insert(
                instance_id.to_string(),
                WorkerLoad {
                    worker_id: format!("worker-{instance_id}"),
                    in_flight,
                    agent_in_flight: 0,
                    last_client_at: None,
                    draining: false,
                    listing: None,
                },
            );
    }

    fn serving_agent(&self, instance_id: &str) {
        let mut view = self.view.lock().unwrap();
        view.workers.get_mut(instance_id).unwrap().agent_in_flight = 1;
    }

    /// What the worker of `instance_id` says of its model from now on.
    fn says(&self, instance_id: &str, listing: &serde_json::Value) {
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .workers
            .get_mut(instance_id)
            .expect("a connected worker")
            .listing = listing.as_object().cloned();
    }

    fn route(&self, model: &str) -> Route {
        self.routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|route| route.model_id == model)
            .cloned()
            .expect("route")
    }
}

#[async_trait]
impl Relay for TestRelay {
    async fn wake_agent(&self, key: modelrelay_fleet::ModelKey, kind: FleetWakeKind) {
        self.wakes.lock().unwrap().push((key, kind));
    }

    async fn remaining_wait(&self, _key: &modelrelay_fleet::ModelKey) -> Option<Duration> {
        *self.remaining_wait.lock().unwrap()
    }

    async fn observe(&self) -> RelayView {
        self.observations.fetch_add(1, Ordering::Relaxed);
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn publish(&self, routes: Vec<Route>) {
        *self.routes.lock().unwrap_or_else(PoisonError::into_inner) = routes;
    }

    async fn drain(&self, instance_id: &str, _timeout: Duration) {
        self.drained
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(instance_id.to_string());
    }

    async fn disconnect(&self, instance_id: &str) {
        self.disconnected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(instance_id.to_string());
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .workers
            .remove(instance_id);
    }
}

struct Harness {
    fleet: Arc<Fleet>,
    relay: Arc<TestRelay>,
    clouds: MockConnector,
    clock: Arc<AtomicU64>,
}

impl Harness {
    async fn new() -> Self {
        Self::with_store(
            Arc::new(MemoryFleetStore::new()),
            Arc::new(AtomicU64::new(START)),
        )
        .await
    }

    async fn with_store(store: Arc<dyn FleetStore>, clock: Arc<AtomicU64>) -> Self {
        let relay = Arc::new(TestRelay::default());
        let clouds = MockConnector::new();
        let config = FleetConfig {
            public_url: Some("https://relay.example.com".to_string()),
            listing_secs: 0,
            sweep_secs: 0,
            ..FleetConfig::default()
        };
        let ticking = Arc::clone(&clock);
        let fleet = Fleet::open_with_clock(
            config,
            store,
            Arc::new(clouds.clone()),
            SecretBox::new(Some("test key")),
            Arc::clone(&relay) as Arc<dyn Relay>,
            Arc::new(move || ticking.load(Ordering::SeqCst)),
        )
        .await
        .expect("open");
        Self {
            fleet,
            relay,
            clouds,
            clock,
        }
    }

    fn advance(&self, secs: u64) {
        self.clock.fetch_add(secs, Ordering::SeqCst);
    }

    async fn key(&self, cloud: CloudKind) -> MockCloud {
        self.key_for(&home(), cloud).await
    }

    async fn key_for(&self, owner: &Scope, cloud: CloudKind) -> MockCloud {
        self.fleet
            .put_credential(
                owner,
                cloud.into(),
                CredentialInput {
                    api_key: Some(format!("{cloud}-key-0123456789")),
                    organization: Some("org".to_string()),
                    project: Some("project".to_string()),
                    enabled: true,
                },
            )
            .await
            .expect("credential");
        self.clouds.cloud(cloud)
    }

    async fn agentic(&self) {
        self.fleet
            .put_settings(
                &home(),
                FleetSettings {
                    orchestrator_mode: modelrelay_protocol::fleet_api::OrchestratorMode::Agentic,
                    ..FleetSettings::default()
                },
            )
            .await
            .unwrap();
    }

    async fn model(&self, id: &str) {
        self.fleet
            .put_model(&home(), spec(id), true)
            .await
            .expect("model");
    }

    async fn instances(&self) -> Vec<InstanceView> {
        self.fleet
            .list_instances(&Scopes::All, true, 100)
            .await
            .data
    }

    async fn only_instance(&self) -> InstanceView {
        let mut all = self.instances().await;
        assert_eq!(all.len(), 1, "{all:?}");
        all.remove(0)
    }
}

/// The account most of these tests work in.
fn home() -> String {
    "home".to_string()
}

fn spec(id: &str) -> VirtualModelSpec {
    serde_json::from_value(serde_json::json!({
        "model_id": id,
        "type": "vllm",
        "source": "org/model",
    }))
    .expect("spec")
}

/// The join token is only ever written into the stage-1 script.
fn token_of(cloud: &MockCloud, launch: usize) -> String {
    let (_, launched) = cloud.launches().into_iter().nth(launch).expect("launch");
    launched
        .script
        .lines()
        .find_map(|line| line.strip_prefix("T='"))
        .and_then(|rest| rest.strip_suffix('\''))
        .expect("token line")
        .to_string()
}

fn report(phase: &str) -> Report {
    Report {
        phase: phase.to_string(),
        ..Report::default()
    }
}

#[tokio::test(start_paused = true)]
async fn idle_fleet_starts_on_the_first_wake_and_coalesces_the_burst() {
    use futures_util::{FutureExt as _, poll};

    let h = Harness::new().await;
    let cloud = h.key(CloudKind::Runpod).await;
    cloud.set_offers(vec![cloud.offer("a", "RTX 4090", 24, 0.22)]);
    h.model("first").await;
    h.model("second").await;
    // The initial tick consumes the configuration. Start with an idle loop.
    let _ = h.fleet.waker().notified().now_or_never();
    let mut run = Box::pin(h.fleet.clone().run(std::future::pending()));
    assert!(poll!(&mut run).is_pending());
    assert_eq!(cloud.launches().len(), 0);

    h.relay.queue("first", 1);
    h.fleet.wake();
    assert!(poll!(&mut run).is_pending());
    assert_eq!(cloud.launches().len(), 1);

    h.relay.queue("second", 1);
    for _ in 0..10 {
        h.fleet.wake();
        assert!(poll!(&mut run).is_pending());
    }
    tokio::time::advance(Duration::from_millis(249)).await;
    assert!(poll!(&mut run).is_pending());
    assert_eq!(cloud.launches().len(), 1);
    tokio::time::advance(Duration::from_millis(2)).await;
    assert!(poll!(&mut run).is_pending());
    assert_eq!(cloud.launches().len(), 2);
    tokio::time::advance(Duration::from_millis(251)).await;
    assert!(poll!(&mut run).is_pending());
    assert_eq!(h.relay.observations.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn native_servers_place_compatible_gpus_and_pass_the_same_limit_to_the_worker() {
    for (runtime, source, expected_gpu, command, limit) in [
        (
            RuntimeKind::Ninfer,
            "org/repo/chat.ninfer@v1",
            "ada",
            "exec /opt/ninfer/multi/ninfer-serve",
            "--max-concurrency 4",
        ),
        (
            RuntimeKind::Basalt,
            "org/repo/chat.basalt@v1",
            "blackwell",
            "exec basalt serve",
            "--max-running 4",
        ),
        (
            RuntimeKind::TensorRtLlm,
            "org/repo@v1",
            "ada",
            "exec trtllm-serve serve",
            "--max_batch_size 4",
        ),
    ] {
        let h = Harness::new().await;
        let cloud = h.key(CloudKind::Runpod).await;
        cloud.set_offers(vec![
            cloud.offer("ada", "RTX 4090", 24, 0.22),
            cloud.offer("blackwell", "GeForce RTX 5090", 32, 0.40),
        ]);
        let mut model = spec("chat");
        model.runtime = runtime;
        model.source = source.into();
        model.scaling.max_concurrency = Some(4);
        h.fleet.put_model(&home(), model, true).await.unwrap();
        h.relay.queue("chat", 1);
        h.fleet.tick().await;
        let (offer, launch) = cloud.launches().remove(0);
        assert_eq!(offer.id, expected_gpu);
        assert_eq!(launch.need.effective_min_cuda(), Some((13, 0)));
        let script = h.fleet.bootstrap(&token_of(&cloud, 0)).await.unwrap();
        assert!(script.contains(command));
        assert!(script.contains(limit));
        assert!(script.contains("MR_CONCURRENCY=4"));
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_request_boots_an_instance_and_idleness_ends_it() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![
        runpod.offer("pricey", "RTX 4090", 24, 0.69),
        runpod.offer("cheap", "RTX 3090", 24, 0.22),
    ]);
    h.model("acme/chat").await;

    // Nothing is rented until a request waits.
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 0);
    assert_eq!(h.relay.route("acme/chat").queue_timeout_secs, 900);
    assert_eq!(h.relay.route("acme/chat").block, None);

    h.relay.queue("acme/chat", 1);
    h.fleet.tick().await;
    let (offer, launch) = runpod.launches().remove(0);
    assert_eq!(offer.id, "cheap", "the cheapest fit is taken");
    assert_eq!(launch.image, "vllm/vllm-openai:latest");
    assert!(launch.name.starts_with("mr-"));
    assert!(launch.script.contains("R='https://relay.example.com'"));
    let instance = h.only_instance().await;
    assert_eq!(instance.state, InstanceState::Provisioning);
    assert_eq!(instance.gpu.as_deref(), Some("RTX 3090"));
    assert!((instance.hourly_usd - 0.22).abs() < 1e-9);

    // While it boots, more ticks rent nothing more.
    h.advance(30);
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 1);

    // The instance calls home, and is given its stage 2.
    let token = token_of(&runpod, 0);
    let script = h.fleet.bootstrap(&token).await.expect("stage 2");
    assert!(script.contains("vllm serve 'org/model' --served-model-name 'acme/chat'"));
    assert!(script.contains(&format!("MR_TOKEN='{token}'")));
    assert_eq!(h.only_instance().await.state, InstanceState::Booting);
    assert_eq!(
        h.fleet.report(&token, report("loading")).await,
        Some(ReportDirective::Ok)
    );
    assert_eq!(h.only_instance().await.phase.as_deref(), Some("loading"));
    assert_eq!(h.fleet.bootstrap("mrj_wrong").await, None);
    assert_eq!(h.fleet.report("mrj_wrong", report("x")).await, None);

    // Its worker may connect, for that model only.
    let grant = h.fleet.authorize_worker(&token).await.expect("grant");
    assert_eq!(grant.model_id, "acme/chat");
    assert_eq!(grant.instance_id, instance.id);
    assert!(h.fleet.authorize_worker("mrj_wrong").await.is_none());

    h.relay.connect(&instance.id, 1);
    h.relay.queue("acme/chat", 0);
    h.advance(300);
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Ready);
    let model = h
        .fleet
        .get_model(&home(), "acme/chat")
        .await
        .expect("model");
    h.fleet.tick().await;
    let model_after = h
        .fleet
        .get_model(&home(), "acme/chat")
        .await
        .expect("model");
    assert!(
        model.status.state == VirtualModelState::Starting
            || model.status.state == VirtualModelState::Ready
    );
    assert_eq!(model_after.status.state, VirtualModelState::Ready);
    assert_eq!(model_after.status.in_flight_requests, 1);

    // The request finishes. The instance stays for the idle timeout, then goes.
    h.relay.connect(&instance.id, 0);
    h.fleet.tick().await;
    h.advance(599);
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Ready);
    h.advance(2);
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Draining);
    assert_eq!(
        *h.relay.drained.lock().expect("lock"),
        vec![instance.id.clone()]
    );
    h.fleet.tick().await;
    assert_eq!(runpod.ended().len(), 1, "the cloud was asked to end it");
    assert!(h.fleet.authorize_worker(&token).await.is_none());
    assert_eq!(
        h.fleet.report(&token, report("ready")).await,
        Some(ReportDirective::Terminate)
    );
    h.fleet.tick().await;
    let ended = h.only_instance().await;
    assert_eq!(ended.state, InstanceState::Terminated);
    assert_eq!(ended.end_reason.as_deref(), Some("idle"));
    assert!(!ended.failed);
    assert_eq!(runpod.live().len(), 0);

    // About fifteen minutes at $0.22/h.
    let spend = h.fleet.spend(&Scopes::All).await;
    assert!(
        spend.total_usd > 0.04 && spend.total_usd < 0.07,
        "{}",
        spend.total_usd
    );
    assert_eq!(spend.total_launches, 1);
    assert_eq!(spend.active_instances, 0);
    assert_eq!(spend.by_cloud[0].key, "runpod");
    let kinds = h
        .fleet
        .events(&Scopes::All, 50)
        .await
        .data
        .into_iter()
        .map(|event| event.kind)
        .collect::<Vec<_>>();
    for expected in ["rented", "ready", "draining", "ending", "ended"] {
        assert!(
            kinds.iter().any(|kind| kind == expected),
            "no {expected} in {kinds:?}"
        );
    }
}

#[tokio::test]
async fn a_cold_launch_takes_the_smallest_fitting_card_among_identical_quotes() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    let runpod = h.key(CloudKind::Runpod).await;
    vast.set_offers(vec![vast.offer("large", "A40", 48, 0.30)]);
    runpod.set_offers(vec![
        runpod.offer("small", "RTX 4080", 16, 0.20),
        runpod.offer("fit", "RTX 3090", 24, 0.30),
    ]);
    let preview = h
        .fleet
        .offers(&home(), &ResourceConstraints::default())
        .await;
    assert_eq!(preview.data[0].vram_gb, 24);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert_eq!(runpod.launches()[0].0.id, "fit");
    assert_eq!(vast.launches().len(), 0);
}

#[tokio::test]
async fn region_and_gpu_limits_apply_before_preview_and_during_manual_rental() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    let mut model = spec("chat");
    model.constraints.regions = vec!["US".into()];
    model.constraints.gpu_models = vec!["RTX PRO 6000".into(), "RTX 6000".into()];
    model.constraints.max_hourly_usd = Some(0.60);
    let mut offers = Vec::new();
    for n in 0..35 {
        let mut outside = vast.offer(&format!("other-{n}"), "RTX PRO 6000 WS", 96, 0.20);
        outside.region = Some("CA".into());
        offers.push(outside);
    }
    let mut unknown = vast.offer("unknown", "RTX PRO 6000 WS", 96, 0.25);
    unknown.region = None;
    offers.push(unknown);
    for (id, gpu, price) in [
        ("premium", "H200", 0.35),
        ("fit", "RTX PRO 6000 WS", 0.50),
        ("costly", "RTX PRO 6000 WS", 0.65),
    ] {
        let mut offer = vast.offer(id, gpu, 96, price);
        offer.region = Some("us".into());
        offers.push(offer);
    }
    vast.set_offers(offers);
    let preview = h.fleet.offers(&home(), &model.constraints).await;
    assert_eq!(preview.data.len(), 1);
    assert_eq!(preview.data[0].offer_id.as_deref(), Some("fit"));
    h.fleet.put_model(&home(), model, true).await.unwrap();
    let launch = |gpu: &str, id: Option<&str>| {
        serde_json::from_value(serde_json::json!({
            "model_id": "chat", "gpu_models": [gpu], "offer_id": id,
            "cloud": "vast", "max_hourly_usd": 2.0
        }))
        .unwrap()
    };
    for (gpu, id) in [
        ("H200", None),
        ("RTX", None),
        ("RTX PRO 6000", Some("other-0")),
        ("RTX PRO 6000", Some("costly")),
        ("RTX PRO 6000", Some("gone")),
    ] {
        assert!(
            h.fleet
                .launch_manual(&home(), launch(gpu, id))
                .await
                .is_err()
        );
    }
    assert_eq!(vast.launches().len(), 0);
    h.fleet
        .launch_manual(&home(), launch("RTX PRO 6000 WS", None))
        .await
        .unwrap();
    assert_eq!(vast.launches()[0].0.id, "fit");
}

#[tokio::test]
async fn a_refused_explicit_quote_never_rents_a_different_machine() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    vast.set_offers(vec![
        vast.offer("selected", "RTX 4090", 24, 0.45),
        vast.offer("cheap", "RTX 4090", 24, 0.35),
    ]);
    h.model("chat").await;
    vast.push_rent(MockRent::Fail(CloudError::NoRoom("taken".into())));
    let request = serde_json::from_value(serde_json::json!({
        "cloud": "vast", "model_id": "chat", "offer_id": "selected"
    }))
    .unwrap();
    assert!(h.fleet.launch_manual(&home(), request).await.is_err());
    assert_eq!(vast.launches().len(), 1);
    assert_eq!(vast.launches()[0].0.id, "selected");
}

#[tokio::test]
async fn the_best_offer_across_clouds_wins_and_taken_offers_are_skipped() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    let vast = h.key(CloudKind::Vast).await;
    runpod.set_offers(vec![runpod.offer("r1", "RTX 4090", 24, 0.60)]);
    vast.set_offers(vec![
        vast.offer("v1", "RTX 4090", 24, 0.30),
        vast.offer("v2", "RTX 4090", 24, 0.35),
        vast.offer("old", "GTX 1080 Ti", 24, 0.05),
        vast.offer("small", "RTX 4080", 16, 0.10),
    ]);
    vast.push_rent(MockRent::Fail(CloudError::NoRoom("taken".to_string())));
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;

    let tried = vast
        .launches()
        .iter()
        .map(|(offer, _)| offer.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(tried, vec!["v1", "v2"], "v1 was taken, so v2 is next");
    assert_eq!(runpod.launches().len(), 0);
    let instance = h.only_instance().await;
    assert_eq!(instance.cloud, Some(CloudKind::Vast));
    assert_eq!(instance.state, InstanceState::Provisioning);
}

#[tokio::test]
async fn a_refused_image_skips_the_provider_only_for_that_launch() {
    let h = Harness::new().await;
    let lium = h.key(CloudKind::Lium).await;
    lium.set_offers(vec![
        lium.offer("a", "RTX 3090", 24, 0.20),
        lium.offer("b", "RTX 3090", 24, 0.20),
    ]);
    lium.push_rent(MockRent::Fail(CloudError::ImageRejected(
        "private image".into(),
    )));
    let runpod = h.key(CloudKind::Runpod).await;
    let fallback = runpod.offer("card", "RTX 3090", 24, 0.21);
    let refreshed = runpod.offer("new", "RTX 3090", 24, 0.19);
    runpod.push_offers(vec![fallback.clone()]);
    runpod.set_offers(vec![refreshed.clone()]);
    h.model("first").await;
    h.relay.queue("first", 1);
    h.fleet.tick().await;
    assert_eq!(lium.launches().len(), 1);
    assert_eq!(runpod.live().len(), 1);
    assert_eq!(runpod.launches()[0].0, refreshed);

    runpod.set_offers(vec![fallback]);
    h.model("second").await;
    h.relay.queue("second", 1);
    h.fleet.tick().await;
    assert_eq!(lium.launches().len(), 2);
    assert_eq!(lium.live().len(), 1);
    assert_eq!(lium.launches()[0].0, lium.launches()[1].0);
}

#[tokio::test]
async fn lium_capacity_refusals_exclude_only_the_allocations_the_account_lost() {
    // The request for two GPUs can be refused even if stale inventory claims only two
    // are installed. Keep that exact misreported allocation off the next launch too.
    for (error, installed, one, whole, corrected_whole) in [
        (
            CloudError::GpuCountUnavailable("count".into()),
            4,
            true,
            true,
            false,
        ),
        (
            CloudError::WholeNodeOnly("split".into()),
            4,
            false,
            true,
            true,
        ),
        (
            CloudError::WholeNodeOnly("split".into()),
            2,
            false,
            true,
            false,
        ),
        (
            CloudError::NoRoom("node offline".into()),
            4,
            false,
            false,
            false,
        ),
    ] {
        let h = Harness::new().await;
        let lium = h.key(CloudKind::Lium).await;
        let other = "other".to_string();
        h.key_for(&other, CloudKind::Lium).await;
        let allocation = |id: &str, count, total| {
            let mut offer = lium.offer(id, "RTX 3090", 24, 0.20 * f64::from(count));
            offer.gpu_count = count;
            offer.host_gpu_count = total;
            offer
        };
        let mut model = spec("two");
        model.constraints.gpu_count = 2;
        h.fleet.put_model(&home(), model, true).await.unwrap();
        let two = allocation("shared", 2, Some(installed));
        lium.set_offers(vec![two.clone(), two]);
        lium.push_rent(MockRent::Fail(error));
        h.relay.queue("two", 1);
        h.fleet.tick().await;
        assert_eq!(
            lium.launches().len(),
            1,
            "duplicate and refreshed quotes are skipped"
        );

        for (count, total, eligible) in [
            (1, Some(4), one),
            (1, None, one),
            (2, Some(4), false),
            (4, Some(4), whole),
            (2, Some(2), corrected_whole),
        ] {
            let constraints = ResourceConstraints {
                gpu_count: count,
                ..ResourceConstraints::default()
            };
            lium.set_offers(vec![
                allocation("shared", count, total),
                allocation("other-node", count, total),
            ]);
            assert_eq!(
                h.fleet.offers(&home(), &constraints).await.data.len(),
                1 + usize::from(eligible)
            );
            assert_eq!(h.fleet.offers(&other, &constraints).await.data.len(), 2);
        }
        h.advance(600);
        lium.set_offers(vec![allocation("shared", 2, Some(4))]);
        let constraints = ResourceConstraints {
            gpu_count: 2,
            ..ResourceConstraints::default()
        };
        assert_eq!(h.fleet.offers(&home(), &constraints).await.data.len(), 1);
    }
}

#[tokio::test]
async fn a_runpod_capacity_miss_is_specific_to_account_tier_and_requested_resources() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    let other = "other".to_string();
    h.key_for(&other, CloudKind::Runpod).await;
    let mut model = spec("four");
    model.constraints.gpu_count = 4;
    model.constraints.min_cpu_cores = 7;
    let mut constraints = model.constraints.clone();
    h.fleet.put_model(&home(), model, true).await.unwrap();
    let mut community = runpod.offer("card", "RTX 3090", 24, 0.80);
    community.gpu_count = 4;
    community.trust = Some("community".into());
    runpod.set_offers(vec![community.clone()]);
    runpod.push_rent(MockRent::Fail(CloudError::NoRoom("no capacity".into())));
    h.relay.queue("four", 1);
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 1);
    let mut secure = community.clone();
    secure.trust = Some("secure".into());
    secure.hourly_usd = 1.20;
    runpod.set_offers(vec![community, secure]);

    // Both CPU totals ask for two vCPUs per GPU at the provider.
    constraints.min_cpu_cores = 8;
    let remaining = h.fleet.offers(&home(), &constraints).await.data;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].trust.as_deref(), Some("secure"));
    assert_eq!(h.fleet.offers(&other, &constraints).await.data.len(), 2);
    constraints.min_cpu_cores = 4;
    assert_eq!(h.fleet.offers(&home(), &constraints).await.data.len(), 2);
    constraints.min_cpu_cores = 8;
    h.advance(600);
    assert_eq!(h.fleet.offers(&home(), &constraints).await.data.len(), 2);
    assert_eq!(runpod.launches().len(), 1);
}

#[tokio::test]
async fn a_rejected_vast_listing_can_be_replaced_on_the_same_host() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    let mut ask = vast.offer("old-ask", "RTX 3090", 24, 0.25);
    ask.host = Some("machine".into());
    vast.set_offers(vec![ask.clone(), ask.clone()]);
    vast.push_rent(MockRent::Fail(CloudError::NoRoom("no_such_ask".into())));
    h.model("first").await;
    h.relay.queue("first", 1);
    h.fleet.tick().await;
    assert_eq!(vast.launches().len(), 1, "the duplicate is the same ask");
    let mut fresh = ask.clone();
    fresh.id = "new-ask".into();
    fresh.hourly_usd = 0.26;
    vast.set_offers(vec![ask, fresh]);
    h.model("second").await;
    h.relay.queue("second", 1);
    h.fleet.tick().await;
    let launches = vast.launches();
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[1].0.id, "new-ask");
}

#[tokio::test]
async fn losing_the_last_quote_refreshes_other_markets_within_both_price_limits() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    let runpod = h.key(CloudKind::Runpod).await;
    let mut gone = vast.offer("gone", "RTX 3090", 24, 0.21);
    gone.fixed_usd = 0.01;
    // The stale listing is still advertised after the rental was refused.
    vast.set_offers(vec![gone.clone()]);
    vast.push_rent(MockRent::Fail(CloudError::NoRoom("no_such_ask".into())));
    runpod.push_offers(vec![]);
    let mut costly_entry = runpod.offer("fee", "RTX 3090", 24, 0.10);
    costly_entry.fixed_usd = 0.02;
    let mut blocked = runpod.offer("blocked", "RTX 3090", 24, 0.12);
    blocked.region = Some("CN".into());
    let good = runpod.offer("new-stock", "RTX 3090", 24, 0.20);
    runpod.set_offers(vec![
        costly_entry,
        blocked,
        runpod.offer("premium", "A6000", 48, 0.22),
        runpod.offer("small", "RTX 4080", 16, 0.14),
        good.clone(),
    ]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;

    assert_eq!(vast.launches().len(), 1);
    assert_eq!(vast.live().len(), 0);
    assert_eq!(runpod.launches().len(), 1);
    assert_eq!(runpod.launches()[0].0, good);
    assert_eq!(token_of(&vast, 0), token_of(&runpod, 0));
    assert_eq!(h.only_instance().await.state, InstanceState::Provisioning);
}

#[tokio::test]
async fn a_repriced_fallback_competes_at_its_new_price() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    vast.set_offers(vec![vast.offer("gone", "RTX 3090", 24, 0.21)]);
    vast.push_rent(MockRent::Fail(CloudError::NoRoom("taken".into())));
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.push_offers(vec![runpod.offer("3090", "RTX 3090", 24, 0.34)]);
    let repriced = runpod.offer("3090", "RTX 3090", 24, 0.20);
    runpod.set_offers(vec![repriced.clone()]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 1);
    assert_eq!(runpod.launches()[0].0, repriced);
    assert_eq!(token_of(&vast, 0), token_of(&runpod, 0));
}

#[tokio::test]
async fn a_lium_price_change_competes_again_at_the_all_gpu_rate() {
    // Two GPUs at $0.18 each were refused. The fallback is $0.46/hour when the model permits it.
    for (listed, live, cap, winner) in [
        (0.18, Some(0.20), 0.50, Some((CloudKind::Lium, 0.40))),
        (0.21, Some(0.20), 0.50, Some((CloudKind::Lium, 0.42))),
        (0.21, None, 0.50, Some((CloudKind::Lium, 0.42))),
        (0.18, None, 0.50, Some((CloudKind::Runpod, 0.46))),
        (0.18, Some(0.24), 0.50, Some((CloudKind::Runpod, 0.46))),
        (0.18, Some(0.24), 0.45, None),
    ] {
        let h = Harness::new().await;
        let lium = h.key(CloudKind::Lium).await;
        let runpod = h.key(CloudKind::Runpod).await;
        let quote = |per_gpu| {
            let mut offer = lium.offer("shared", "RTX 3090", 24, 2.0 * per_gpu);
            offer.gpu_count = 2;
            offer.ask = Some(per_gpu);
            offer
        };
        lium.push_offers(vec![quote(0.18), quote(0.18)]);
        lium.set_offers(vec![quote(listed)]);
        lium.push_rent(MockRent::Fail(CloudError::PriceChanged {
            detail: "changed".into(),
            usd_per_gpu_hour: live.and_then(serde_json::Number::from_f64),
        }));
        let mut fallback = runpod.offer("fallback", "RTX A6000", 48, 0.46);
        fallback.gpu_count = 2;
        runpod.set_offers(vec![fallback]);
        let mut model = spec("two");
        model.constraints.gpu_count = 2;
        model.constraints.max_hourly_usd = Some(cap);
        h.fleet.put_model(&home(), model, true).await.unwrap();
        h.relay.queue("two", 1);
        h.fleet.tick().await;
        let instance = h.only_instance().await;
        assert_eq!(
            lium.live().len() + runpod.live().len(),
            usize::from(winner.is_some())
        );
        if let Some((cloud, rate)) = winner {
            assert_eq!(instance.cloud, Some(cloud));
            assert!((instance.hourly_usd - rate).abs() < 1e-9);
            if cloud == CloudKind::Lium {
                let attempts = lium.launches();
                assert_eq!(attempts.len(), 2);
                assert_eq!(attempts[1].0.ask, Some(rate / 2.0));
                assert_eq!(token_of(&lium, 0), token_of(&lium, 1));
            } else {
                assert_eq!(lium.launches().len(), 1);
            }
        } else {
            assert!(instance.failed);
            assert_eq!(lium.launches().len(), 1);
        }
    }
}

#[tokio::test]
async fn losing_the_only_ask_checks_other_clouds_within_the_confirmed_rate() {
    // A new listing for the refused executor can also establish the current rate.
    for (live, catalog, new_rate, expected) in [
        (Some(0.20), None, 0.19, Some(CloudKind::Vast)),
        (Some(0.20), None, 0.21, None),
        (None, Some(0.20), 0.19, Some(CloudKind::Vast)),
        (None, Some(0.20), 0.21, Some(CloudKind::Lium)),
        (None, None, 0.19, None),
    ] {
        let h = Harness::new().await;
        let lium = h.key(CloudKind::Lium).await;
        lium.push_offers(vec![lium.offer("gone", "RTX 3090", 24, 0.18)]);
        lium.set_offers(
            catalog
                .into_iter()
                .map(|rate| lium.offer("gone", "RTX 3090", 24, rate))
                .collect(),
        );
        lium.push_rent(MockRent::Fail(CloudError::PriceChanged {
            detail: "repriced".into(),
            usd_per_gpu_hour: live.and_then(serde_json::Number::from_f64),
        }));
        let vast = h.key(CloudKind::Vast).await;
        vast.push_offers(Vec::new());
        vast.set_offers(vec![vast.offer("new", "RTX 3090", 24, new_rate)]);
        h.model("chat").await;
        h.relay.queue("chat", 1);
        h.fleet.tick().await;
        let lium_wins = usize::from(expected == Some(CloudKind::Lium));
        assert_eq!(lium.launches().len(), 1 + lium_wins);
        assert_eq!(lium.live().len(), lium_wins);
        assert_eq!(
            vast.live().len(),
            usize::from(expected == Some(CloudKind::Vast))
        );
    }
}

#[tokio::test]
async fn a_refused_per_gpu_ask_expires_and_other_asks_remain_available() {
    let h = Harness::new().await;
    let lium = h.key(CloudKind::Lium).await;
    let other = "other".to_string();
    h.key_for(&other, CloudKind::Lium).await;
    let mut two = lium.offer("shared", "RTX 3090", 24, 0.36);
    two.gpu_count = 2;
    two.ask = Some(0.18);
    lium.set_offers(vec![two]);
    lium.push_rent(MockRent::Fail(CloudError::PriceChanged {
        detail: "changed".into(),
        usd_per_gpu_hour: None,
    }));
    let mut model = spec("two");
    model.constraints.gpu_count = 2;
    h.fleet.put_model(&home(), model, true).await.unwrap();
    h.relay.queue("two", 1);
    h.fleet.tick().await;
    assert_eq!(lium.launches().len(), 1);
    let constraints = ResourceConstraints::default();
    lium.set_offers(vec![
        lium.offer("shared", "RTX 3090", 24, 0.18),
        lium.offer("shared", "RTX 3090", 24, 0.20),
        lium.offer("neighbor", "RTX 3090", 24, 0.18),
    ]);
    assert_eq!(h.fleet.offers(&home(), &constraints).await.data.len(), 2);
    assert_eq!(h.fleet.offers(&other, &constraints).await.data.len(), 3);
    h.advance(600);
    assert_eq!(h.fleet.offers(&home(), &constraints).await.data.len(), 3);
}

#[tokio::test]
async fn new_bargains_leave_one_rental_attempt_for_a_known_fallback() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    vast.push_offers(vec![vast.offer("taken", "RTX 3090", 24, 0.21)]);
    vast.set_offers(
        (0..6)
            .map(|i| vast.offer(&format!("new-{i}"), "RTX 3090", 24, 0.20))
            .collect(),
    );
    for _ in 0..5 {
        vast.push_rent(MockRent::Fail(CloudError::NoRoom("taken".into())));
    }
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("fallback", "RTX A6000", 48, 0.34)]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert_eq!(vast.launches().len(), 4);
    assert_eq!(runpod.launches().len(), 1);
    assert_eq!(runpod.live().len(), 1);
}

#[tokio::test]
async fn a_stockout_compares_fresh_quotes_with_every_remaining_fallback() {
    for (hourly, entry, expected) in [
        (0.30, 0.01, "new"),
        (0.32, 0.01, "new"),
        (0.22, 0.02, "low-fee"),
        (0.33, 0.00, "low-fee"),
    ] {
        let h = Harness::new().await;
        let vast = h.key(CloudKind::Vast).await;
        let gone = vast.offer("gone", "RTX 3090", 24, 0.21);
        let mut low_fee = vast.offer("low-fee", "RTX A6000", 48, 0.34);
        low_fee.fixed_usd = 0.01;
        let mut low_rate = vast.offer("low-rate", "RTX A6000", 48, 0.32);
        low_rate.fixed_usd = 0.06;
        vast.set_offers(vec![gone, low_fee, low_rate]);
        vast.push_rent(MockRent::Fail(CloudError::NoRoom("taken".into())));
        let runpod = h.key(CloudKind::Runpod).await;
        runpod.push_offers(vec![]);
        let mut fresh = runpod.offer("new", "RTX 3090", 24, hourly);
        fresh.fixed_usd = entry;
        runpod.set_offers(vec![fresh]);
        h.model("m").await;
        h.relay.queue("m", 1);
        h.fleet.tick().await;
        let instance = h.only_instance().await;
        assert_eq!(instance.state, InstanceState::Provisioning);
        assert_eq!(vast.live().len() + runpod.live().len(), 1);
        let cloud = if expected == "new" { &runpod } else { &vast };
        assert_eq!(
            cloud.launches().last().unwrap().0.id,
            expected,
            "{hourly} / {entry}"
        );
    }
}

#[tokio::test]
async fn a_sold_out_premium_fallback_can_still_recover_at_its_own_price_ceiling() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    vast.set_offers(vec![
        vast.offer("taken", "RTX 3090", 24, 0.21),
        vast.offer("premium", "RTX A6000", 48, 0.34),
    ]);
    for _ in 0..2 {
        vast.push_rent(MockRent::Fail(CloudError::NoRoom("taken".into())));
    }
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.push_offers(vec![]);
    // The replacement appears only after the premium fallback also sells out.
    runpod.push_offers(vec![]);
    let good = runpod.offer("available", "RTX 3090", 24, 0.27);
    runpod.set_offers(vec![good.clone()]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert_eq!(vast.launches().len(), 2);
    assert_eq!(runpod.launches()[0].0, good);
    assert_eq!(token_of(&vast, 0), token_of(&runpod, 0));
}

#[tokio::test]
async fn tight_deadlines_and_price_tradeoffs_use_the_known_alternative_immediately() {
    // The second quote is either dearer in both charges with a short deadline,
    // identical, or trades a lower hourly rate for a higher entry fee.
    for (rate, fee, remaining) in [
        (0.34, 0.01, Some(Duration::from_millis(500))),
        (0.21, 0.0, None),
        (0.19, 0.04, None),
    ] {
        let h = Harness::new().await;
        *h.relay.remaining_wait.lock().unwrap() = remaining;
        let vast = h.key(CloudKind::Vast).await;
        let mut fallback = vast.offer("b", "RTX A6000", 48, rate);
        fallback.fixed_usd = fee;
        vast.set_offers(vec![
            vast.offer("a", "RTX 3090", 24, 0.21),
            fallback.clone(),
        ]);
        vast.push_rent(MockRent::Fail(CloudError::NoRoom("taken".into())));
        let runpod = h.key(CloudKind::Runpod).await;
        runpod.push_offers(vec![]);
        runpod.set_offers(vec![runpod.offer("new", "RTX 3090", 24, 0.10)]);
        h.model("m").await;
        h.relay.queue("m", 1);
        h.fleet.tick().await;
        assert_eq!(vast.launches().len(), 2);
        assert_eq!(vast.launches()[1].0, fallback);
        assert_eq!(runpod.launches().len(), 0);
    }
}

#[tokio::test]
async fn a_second_stockout_ends_the_refresh_in_the_same_launch() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    let gone = vast.offer("first", "RTX 3090", 24, 0.20);
    let mut relisted = gone.clone();
    relisted.id = "second".into();
    vast.push_offers(vec![gone.clone()]);
    vast.push_offers(vec![gone, relisted]);
    vast.set_offers(vec![vast.offer("third", "RTX 3090", 24, 0.20)]);
    for _ in 0..2 {
        vast.push_rent(MockRent::Fail(CloudError::NoRoom("taken".into())));
    }
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert_eq!(
        vast.launches()
            .iter()
            .map(|(o, _)| o.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert!(h.only_instance().await.failed);
    assert_eq!(vast.live().len(), 0);
    h.fleet.tick().await;
    assert_eq!(
        vast.launches().len(),
        2,
        "the ordinary backoff still applies"
    );
}

#[tokio::test]
async fn a_stock_refresh_excludes_price_increases_and_a_cloud_that_refused_the_rental() {
    let h = Harness::new().await;
    let denied = h.key(CloudKind::Runpod).await;
    denied.set_offers(vec![denied.offer("denied", "RTX 3090", 24, 0.10)]);
    denied.push_rent(MockRent::Fail(CloudError::Auth("key refused".into())));
    let vast = h.key(CloudKind::Vast).await;
    let lost = vast.offer("gone", "RTX 3090", 24, 0.21);
    let mut entry_fee = vast.offer("fee", "RTX 3090", 24, 0.12);
    entry_fee.fixed_usd = 0.01;
    vast.push_offers(vec![lost]);
    vast.set_offers(vec![entry_fee, vast.offer("premium", "A6000", 48, 0.22)]);
    vast.push_rent(MockRent::Fail(CloudError::NoRoom("taken".into())));
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert_eq!(denied.launches().len(), 1);
    assert_eq!(vast.launches().len(), 1);
    assert!(h.only_instance().await.failed);
}

#[tokio::test]
async fn a_refresh_only_uses_the_remaining_rental_attempts() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    let offers = |start, end| {
        (start..=end)
            .map(|i| vast.offer(&format!("ask-{i}"), "RTX 3090", 24, 0.20))
            .collect()
    };
    vast.push_offers(offers(1, 4));
    vast.set_offers(offers(5, 6));
    for _ in 0..5 {
        vast.push_rent(MockRent::Fail(CloudError::NoRoom("taken".into())));
    }
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert_eq!(vast.launches().len(), 5);
    assert!(h.only_instance().await.failed);
    assert_eq!(vast.live().len(), 0);
}

#[tokio::test]
async fn a_cold_vllm_request_rents_the_cheapest_fitting_card_across_tiers() {
    let h = Harness::new().await;
    let salad = h.key(CloudKind::Salad).await;
    let runpod = h.key(CloudKind::Runpod).await;
    let mut cheap = salad.offer("small", "RTX 4060 Ti", 16, 0.30);
    cheap.trust = Some("community".into());
    salad.set_offers(vec![cheap]);
    let mut premium = runpod.offer("large", "RTX A6000", 48, 0.34);
    premium.trust = Some("secure".into());
    runpod.set_offers(vec![premium]);
    let mut model = spec("small-vllm");
    model.constraints.min_vram_gb = 16;
    h.fleet.put_model(&home(), model, true).await.unwrap();
    h.relay.queue("small-vllm", 1);
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.cloud, Some(CloudKind::Salad));
    assert_eq!(salad.launches().len(), 1);
    assert_eq!(runpod.launches().len(), 0);
}

#[tokio::test]
async fn nothing_is_rented_on_an_account_that_cannot_be_listed() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    let vast = h.key(CloudKind::Vast).await;
    runpod.set_offers(vec![runpod.offer("r1", "RTX 4090", 24, 0.60)]);
    vast.set_offers(vec![vast.offer("v1", "RTX 4090", 24, 0.30)]);
    vast.set_rentals_error(Some(CloudError::Api {
        status: 410,
        detail: "this listing is deprecated".to_string(),
    }));
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;

    assert_eq!(
        vast.launches().len(),
        0,
        "cheaper, but it cannot be watched"
    );
    assert_eq!(h.only_instance().await.cloud, Some(CloudKind::Runpod));

    // Once the listing answers again the account is rented from as before.
    vast.set_rentals_error(None);
    h.model("n").await;
    h.relay.queue("n", 1);
    h.fleet.tick().await;
    assert_eq!(vast.launches().len(), 1);
}

#[tokio::test]
async fn an_unanswered_rental_is_found_by_name_not_rented_twice() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![
        runpod.offer("a", "RTX 4090", 24, 0.5),
        runpod.offer("b", "RTX 4090", 24, 0.6),
    ]);
    runpod.push_rent(MockRent::SucceedButReportAmbiguous);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert_eq!(
        runpod.launches().len(),
        1,
        "no second rental while one is unknown"
    );
    assert_eq!(h.only_instance().await.state, InstanceState::Requested);

    h.advance(10);
    h.fleet.tick().await;
    let instance = h.only_instance().await;
    assert_eq!(instance.state, InstanceState::Provisioning);
    assert_eq!(
        instance.cloud_instance_id,
        Some(runpod.live()[0].id.clone())
    );
    assert_eq!(runpod.launches().len(), 1);
}

#[tokio::test]
async fn an_unanswered_rental_on_a_cloud_without_names_is_found_when_it_calls_home() {
    let h = Harness::new().await;
    let clore = h.key(CloudKind::Clore).await;
    clore.set_offers(vec![clore.offer("42", "RTX 4090", 24, 0.2)]);
    clore.push_rent(MockRent::SucceedButReportAmbiguous);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    h.advance(10);
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Requested);

    let order = clore.live()[0].id.clone();
    let token = token_of(&clore, 0);
    let mut hello = report("boot");
    hello.cloud_id.clone_from(&order);
    assert_eq!(
        h.fleet.report(&token, hello).await,
        Some(ReportDirective::Ok)
    );
    let instance = h.only_instance().await;
    assert_eq!(instance.state, InstanceState::Booting);
    assert_eq!(instance.cloud_instance_id, Some(order.clone()));

    // Now it can be ended like any other.
    h.fleet
        .end_instance(&Scopes::All, &instance.id)
        .await
        .expect("end");
    assert_eq!(clore.ended(), vec![order]);
}

#[tokio::test]
async fn a_bootstrap_fetch_recovers_the_rental_id_and_retries_preserve_progress() {
    let h = Harness::new().await;
    let clore = h.key(CloudKind::Clore).await;
    clore.set_offers(vec![clore.offer("42", "RTX 4090", 24, 0.2)]);
    clore.push_rent(MockRent::SucceedButReportAmbiguous);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;

    let order = clore.live()[0].id.clone();
    let token = token_of(&clore, 0);
    assert!(h.only_instance().await.cloud_instance_id.is_none());
    h.fleet
        .bootstrap_with_cloud_id(&token, Some(&order))
        .await
        .expect("stage 2");
    let first = h.only_instance().await;
    assert_eq!(first.cloud_instance_id.as_ref(), Some(&order));
    assert_eq!(first.state, InstanceState::Booting);
    assert_eq!(first.detail.as_deref(), Some("the container is up"));

    let mut progress = report("loading");
    progress.detail = "loading weights".into();
    h.fleet.report(&token, progress).await;
    h.advance(2);
    h.fleet
        .bootstrap_with_cloud_id(&token, Some("another-id"))
        .await
        .expect("retry");
    let retried = h.only_instance().await;
    assert_eq!(retried.cloud_instance_id.as_ref(), Some(&order));
    assert_eq!(retried.phase.as_deref(), Some("loading"));
    assert_eq!(retried.detail.as_deref(), Some("loading weights"));
    h.fleet
        .end_instance(&Scopes::All, &first.id)
        .await
        .expect("end");
    assert_eq!(clore.ended(), vec![order]);
}

#[tokio::test]
async fn a_failed_boot_is_ended_and_replaced_after_a_pause() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![
        runpod.offer("a", "RTX 4090", 24, 0.5),
        runpod.offer("b", "RTX 4090", 24, 0.6),
    ]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    let token = token_of(&runpod, 0);
    h.fleet.bootstrap(&token).await.expect("stage 2");
    let mut failure = report("failed");
    failure.detail = "the GPU driver did not load".to_string();
    failure.log = "Traceback...\nNVML: driver not loaded".to_string();
    h.fleet.report(&token, failure).await;

    h.fleet.tick().await;
    let failed = h
        .instances()
        .await
        .into_iter()
        .find(|instance| instance.failed)
        .expect("failed instance");
    assert_eq!(
        failed.end_reason.as_deref(),
        Some("the GPU driver did not load")
    );
    assert_eq!(runpod.ended().len(), 1);
    assert_eq!(runpod.launches().len(), 1, "the retry waits out a pause");
    let model = h.fleet.get_model(&home(), "m").await.expect("model");
    assert_eq!(
        model.status.last_error.as_deref(),
        Some("the GPU driver did not load")
    );

    h.advance(31);
    h.fleet.tick().await;
    let launches = runpod.launches();
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[1].0.id, "b", "the host that failed is avoided");
}

/// The messages of the events of one kind, oldest first.
async fn events_of(h: &Harness, kind: &str) -> Vec<String> {
    let mut events = h.fleet.events(&Scopes::All, 500).await.data;
    events.sort_by_key(|event| event.id);
    events
        .into_iter()
        .filter(|event| event.kind == kind)
        .map(|event| event.message)
        .collect()
}

#[tokio::test]
async fn a_host_that_started_badly_is_remembered_across_a_restart_and_for_longer_each_time() {
    let path = std::env::temp_dir().join(format!(
        "modelrelay-fleet-hosts-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let clock = Arc::new(AtomicU64::new(START));
    let offers = |vast: &MockCloud| {
        vast.set_offers(vec![
            vast.offer("slow", "RTX A6000", 48, 0.42),
            vast.offer("sound", "RTX A6000", 48, 0.59),
        ]);
    };

    // The cheapest host never gets as far as calling home.
    {
        let store = Arc::new(FileFleetStore::open(&path).expect("store"));
        let h = Harness::with_store(store, Arc::clone(&clock)).await;
        let vast = h.key(CloudKind::Vast).await;
        offers(&vast);
        h.model("m").await;
        h.relay.queue("m", 1);
        h.fleet.tick().await;
        assert_eq!(
            vast.launches()[0].0.id,
            "slow",
            "the cheapest is tried first"
        );
        h.advance(1201);
        h.fleet.tick().await;
        assert!(h.only_instance().await.failed);
        assert_eq!(
            events_of(&h, "host_set_aside").await,
            vec![format!(
                "instance {} never called home: the host on Vast.ai is not rented again for 1 hour",
                h.only_instance().await.id
            )]
        );
    }

    // A new process, as after a deploy, minutes later: the host is still
    // the cheapest listed, and is passed over.
    let rent_again = |wait: u64| {
        let path = path.clone();
        let clock = Arc::clone(&clock);
        async move {
            let store = Arc::new(FileFleetStore::open(&path).expect("store"));
            let h = Harness::with_store(store, clock).await;
            let vast = h.clouds.cloud(CloudKind::Vast);
            offers(&vast);
            h.advance(wait);
            h.relay.queue("m", 1);
            h.fleet.tick().await;
            h.fleet.tick().await;
            let launched = vast.launches().remove(0).0.id;
            (h, vast, launched)
        }
    };
    let (h, _, launched) = rent_again(120).await;
    assert_eq!(launched, "sound", "the host that failed is remembered");
    // That one is ended by hand, to leave the model with nothing.
    let id = h
        .instances()
        .await
        .into_iter()
        .find(|instance| instance.state == InstanceState::Provisioning)
        .expect("instance")
        .id;
    h.fleet.end_instance(&Scopes::All, &id).await.expect("end");
    h.relay.queue("m", 0);
    h.fleet.tick().await;
    drop(h);

    // An hour on it is tried again, and is as slow as before: the second
    // time in a row costs it six hours, not one.
    let (h, vast, launched) = rent_again(3600).await;
    assert_eq!(
        launched, "slow",
        "after its hour the host gets another chance"
    );
    h.advance(1201);
    h.fleet.tick().await;
    let asides = events_of(&h, "host_set_aside").await;
    assert!(
        asides.last().is_some_and(|message| message.ends_with(
            "never called home, its 2nd bad start in a row: the host on Vast.ai is not rented again for 6 hours"
        )),
        "{asides:?}"
    );
    h.advance(2 * 3600);
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(
        vast.launches().last().expect("launch").0.id,
        "sound",
        "two hours on it is still set aside"
    );
    let _ = std::fs::remove_file(&path);
}

/// What vLLM prints on a machine whose NVIDIA driver is older than the CUDA
/// its `torch` was built with.
const DRIVER_TOO_OLD_LOG: &str = "[mr 11:45:50] loading: starting the model server\n\
    (EngineCore pid=412) ERROR 12-10 11:46:02 [core.py:1100] RuntimeError: The NVIDIA driver on \
    your system is too old (found version 12060). Please update your GPU driver by downloading \
    and installing a new version from the URL: http://www.nvidia.com/Download/index.aspx\n\
    (APIServer pid=405) RuntimeError: Engine core initialization failed. See root cause above. \
    Failed core proc(s): {}\n";

/// The driver the fleet asked `cloud` for each time it rented for `model`.
async fn drivers_asked(h: &Harness, cloud: &MockCloud, model: &str) -> Vec<Option<u32>> {
    let names = h
        .instances()
        .await
        .into_iter()
        .filter(|instance| instance.model_id == model)
        .map(|instance| instance.name)
        .collect::<Vec<_>>();
    cloud
        .launches()
        .into_iter()
        .filter(|(_, launch)| names.contains(&launch.name))
        .map(|(_, launch)| launch.need.min_driver_cuda)
        .collect()
}

#[tokio::test]
async fn a_model_whose_server_found_a_driver_too_old_is_rented_a_newer_one_from_then_on() {
    let path = std::env::temp_dir().join(format!(
        "modelrelay-fleet-driver-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let clock = Arc::new(AtomicU64::new(START));
    let offers = |vast: &MockCloud| {
        vast.set_offers(vec![
            vast.offer("old-driver", "RTX A6000", 48, 0.42),
            vast.offer("sound", "RTX A6000", 48, 0.59),
            vast.offer("spare", "RTX A6000", 48, 0.61),
        ]);
    };

    // The cheapest machine's server gets as far as the GPU, ten minutes in,
    // and finds the driver too old for it.
    let reason = {
        let store = Arc::new(FileFleetStore::open(&path).expect("store"));
        let h = Harness::with_store(store, Arc::clone(&clock)).await;
        let vast = h.key(CloudKind::Vast).await;
        offers(&vast);
        h.model("m").await;
        h.relay.queue("m", 1);
        h.fleet.tick().await;
        assert_eq!(vast.launches()[0].0.id, "old-driver");
        assert_eq!(
            drivers_asked(&h, &vast, "m").await,
            vec![None],
            "nothing is known of the model's server yet"
        );
        let token = token_of(&vast, 0);
        h.fleet.bootstrap(&token).await.expect("stage 2");
        let mut failure = report("failed");
        failure.detail = SERVER_EXITED.to_string();
        failure.log = DRIVER_TOO_OLD_LOG.to_string();
        h.fleet.report(&token, failure).await;
        h.fleet.tick().await;

        let failed = h.only_instance().await;
        assert!(failed.failed);
        let reason = failed.end_reason.expect("reason");
        assert!(
            reason.starts_with("the machine's NVIDIA driver is too old for the model's server")
                && reason.contains("(found version 12060)")
                && reason.contains("That driver is for CUDA 12.6")
                && reason.contains("short of CUDA 13 is no longer rented for this model"),
            "{reason}"
        );
        let model = h.fleet.get_model(&home(), "m").await.expect("model");
        assert_eq!(model.status.last_error.as_deref(), Some(reason.as_str()));
        assert_ne!(
            model.status.state,
            VirtualModelState::Blocked,
            "another machine serves the model: it is not held"
        );
        reason
    };

    // A new process, as after a deploy. What the server said is still known,
    // from the reason kept with the instance.
    let store = Arc::new(FileFleetStore::open(&path).expect("store"));
    let h = Harness::with_store(store, Arc::clone(&clock)).await;
    let vast = h.clouds.cloud(CloudKind::Vast);
    assert_eq!(h.only_instance().await.end_reason, Some(reason));

    // With nothing listed, the reason says what is being asked for.
    h.advance(31);
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    h.fleet.tick().await;
    let model = h.fleet.get_model(&home(), "m").await.expect("model");
    let waiting = model.status.last_error.expect("reason");
    assert!(
        waiting.starts_with("no cloud has a matching machine")
            && waiting.contains("only one for CUDA 13 or later will do"),
        "{waiting}"
    );

    offers(&vast);
    h.advance(601);
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(
        drivers_asked(&h, &vast, "m").await,
        vec![Some(13)],
        "the next machine is asked to have a driver for CUDA 13"
    );

    // Another model of the same account has shown no such need.
    h.model("other").await;
    h.relay.queue("other", 1);
    h.fleet.tick().await;
    assert_eq!(drivers_asked(&h, &vast, "other").await, vec![None]);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn a_runpod_driver_floor_reopens_the_cheap_pool_until_that_request_also_fails() {
    let store: Arc<dyn FleetStore> = Arc::new(MemoryFleetStore::new());
    let clock = Arc::new(AtomicU64::new(START));
    let list = |cloud: &MockCloud| {
        cloud.set_offers(vec![
            cloud.offer("cheap", "RTX 3090", 24, 0.22),
            cloud.offer("premium", "RTX A6000", 48, 0.70),
        ]);
    };
    {
        let h = Harness::with_store(Arc::clone(&store), Arc::clone(&clock)).await;
        let runpod = h.key(CloudKind::Runpod).await;
        list(&runpod);
        h.model("m").await;
        h.relay.queue("m", 1);
        for (index, expected_driver) in [None, Some(13)].into_iter().enumerate() {
            h.fleet.tick().await;
            let launches = runpod.launches();
            assert_eq!(launches[index].0.id, "cheap");
            assert_eq!(launches[index].1.need.min_driver_cuda, expected_driver);
            let token = token_of(&runpod, index);
            h.fleet.bootstrap(&token).await.expect("bootstrap");
            let mut failure = report("failed");
            failure.detail = SERVER_EXITED.into();
            failure.log = DRIVER_TOO_OLD_LOG.into();
            h.fleet.report(&token, failure).await;
            h.fleet.tick().await;
            h.advance(121);
        }
    }
    let h = Harness::with_store(store, clock).await;
    let runpod = h.clouds.cloud(CloudKind::Runpod);
    list(&runpod);
    let preview = h.fleet.offers(&home(), &spec("m").constraints).await;
    assert_eq!(preview.data[0].gpu, "RTX 3090");
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    h.fleet.tick().await;
    let launches = runpod.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].0.id, "premium");
    assert_eq!(launches[0].1.need.min_driver_cuda, Some(13));
}

#[tokio::test]
async fn a_new_serving_image_can_try_cheaper_drivers_again() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("first", "RTX 4090", 24, 0.35)]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    let token = token_of(&runpod, 0);
    h.fleet.bootstrap(&token).await.unwrap();
    let mut failure = report("failed");
    failure.detail = SERVER_EXITED.into();
    failure.log = DRIVER_TOO_OLD_LOG.into();
    h.fleet.report(&token, failure).await;
    h.fleet.tick().await;
    assert!(h.only_instance().await.failed);

    let mut changed = spec("m");
    changed.image = Some("vllm/vllm-openai:older".into());
    h.fleet.put_model(&home(), changed, false).await.unwrap();
    runpod.set_offers(vec![runpod.offer("second", "RTX 3090", 24, 0.16)]);
    h.advance(601);
    h.fleet.tick().await;
    assert_eq!(drivers_asked(&h, &runpod, "m").await, [None, None]);
}

#[tokio::test]
async fn an_instance_let_go_before_it_called_home_counts_against_its_host_when_it_had_long_enough()
{
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    vast.set_offers(vec![
        vast.offer("slow", "RTX A6000", 48, 0.42),
        vast.offer("sound", "RTX A6000", 48, 0.59),
    ]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert_eq!(vast.launches()[0].0.id, "slow");

    // Whoever asked gives up. A quarter of an hour in the machine is still
    // pulling its image, and its owner ends it. That is no failure, and it
    // says the same about the host.
    h.relay.queue("m", 0);
    h.advance(900);
    h.fleet.tick().await;
    let instance = h.only_instance().await;
    assert_eq!(instance.state, InstanceState::Provisioning);
    h.fleet
        .end_instance(&Scopes::All, &instance.id)
        .await
        .expect("end");
    assert_eq!(
        events_of(&h, "host_set_aside").await,
        vec![format!(
            "instance {} never called home: the host on Vast.ai is not rented again for 1 hour",
            instance.id
        )]
    );
    assert!(!h.only_instance().await.failed);

    h.relay.queue("m", 1);
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(
        vast.launches().last().expect("launch").0.id,
        "sound",
        "the next machine is another host"
    );
}

#[tokio::test]
async fn a_second_machine_is_rented_beside_a_slow_one_and_the_first_to_serve_is_kept() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    let runpod = h.key(CloudKind::Runpod).await;
    vast.set_offers(vec![
        vast.offer("slow", "RTX A6000", 48, 0.42),
        vast.offer("neighbour", "RTX A6000", 48, 0.45),
    ]);
    runpod.set_offers(vec![runpod.offer("elsewhere", "A40", 48, 0.59)]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert_eq!(
        vast.launches()[0].0.id,
        "slow",
        "the cheapest is tried first"
    );
    let slow = h.only_instance().await;

    // For seven minutes it is waited for.
    h.advance(419);
    h.fleet.tick().await;
    assert_eq!(h.instances().await.len(), 1);

    // It has still not called home, and a request is still waiting: a second
    // machine is rented, on another cloud though the same one has a cheaper.
    h.advance(1);
    h.fleet.tick().await;
    assert_eq!(vast.launches().len(), 1);
    assert_eq!(runpod.launches()[0].0.id, "elsewhere");
    let rented = events_of(&h, "rented").await;
    assert!(
        rented
            .last()
            .is_some_and(|message| message.ends_with(&format!(
                ", beside instance {}, which has not called home; whichever serves first is kept",
                slow.id
            ))),
        "{rented:?}"
    );
    let second = h
        .instances()
        .await
        .into_iter()
        .find(|instance| instance.id != slow.id)
        .expect("second");
    let model = h.fleet.get_model(&home(), "m").await.expect("model");
    assert_eq!(model.status.instances_starting, 2);

    // Two is the most: while both start, nothing more is rented.
    h.advance(120);
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(h.instances().await.len(), 2);
    assert_eq!(vast.ended(), Vec::<String>::new());

    // The second serves. The first is not waited for any longer, and its
    // host is remembered as slow.
    let token = token_of(&runpod, 0);
    h.fleet.bootstrap(&token).await.expect("stage 2");
    h.relay.connect(&second.id, 1);
    h.relay.queue("m", 0);
    h.advance(120);
    h.fleet.tick().await;
    h.fleet.tick().await;
    let all = h.instances().await;
    let state_of = |id: &str| {
        all.iter()
            .find(|instance| instance.id == id)
            .map(|instance| (instance.state, instance.failed, instance.end_reason.clone()))
            .expect("instance")
    };
    assert_eq!(state_of(&second.id).0, InstanceState::Ready);
    let (state, failed, reason) = state_of(&slow.id);
    assert!(
        matches!(
            state,
            InstanceState::Terminating | InstanceState::Terminated
        ),
        "{state:?}"
    );
    assert!(!failed);
    assert_eq!(reason.as_deref(), Some("another machine was ready first"));
    assert_eq!(vast.ended().len(), 1);
    assert_eq!(runpod.ended(), Vec::<String>::new());
    assert_eq!(
        events_of(&h, "host_set_aside").await,
        vec![format!(
            "instance {} never called home: the host on Vast.ai is not rented again for 1 hour",
            slow.id
        )]
    );
}

#[tokio::test]
async fn a_second_machine_stays_on_the_same_cloud_when_another_would_cost_much_more() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    let runpod = h.key(CloudKind::Runpod).await;
    vast.set_offers(vec![
        vast.offer("slow", "RTX A6000", 48, 0.42),
        vast.offer("neighbour", "RTX A6000", 48, 0.45),
    ]);
    // Twice the price of the neighbour: too much to pay for being elsewhere.
    runpod.set_offers(vec![runpod.offer("elsewhere", "A40", 48, 0.90)]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    h.advance(420);
    h.fleet.tick().await;
    let launches = vast.launches();
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[1].0.id, "neighbour", "never the slow host itself");
    assert_eq!(runpod.launches().len(), 0);
}

#[tokio::test]
async fn a_slow_machine_that_serves_first_after_all_is_the_one_kept() {
    let h = Harness::new().await;
    let vast = h.key(CloudKind::Vast).await;
    vast.set_offers(vec![
        vast.offer("first", "RTX A6000", 48, 0.42),
        vast.offer("second", "RTX A6000", 48, 0.45),
    ]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    let first = h.only_instance().await;
    h.advance(420);
    h.fleet.tick().await;
    assert_eq!(
        vast.launches()[1].0.id,
        "second",
        "with one cloud, the second machine is another host of it"
    );

    // The first was only slow: it calls home and serves before the second.
    let token = token_of(&vast, 0);
    h.fleet.bootstrap(&token).await.expect("stage 2");
    h.relay.connect(&first.id, 1);
    h.relay.queue("m", 0);
    h.advance(60);
    h.fleet.tick().await;
    h.fleet.tick().await;
    let all = h.instances().await;
    let second = all
        .iter()
        .find(|instance| instance.id != first.id)
        .expect("second");
    assert_eq!(
        all.iter()
            .find(|instance| instance.id == first.id)
            .expect("first")
            .state,
        InstanceState::Ready
    );
    assert_eq!(
        second.end_reason.as_deref(),
        Some("another machine was ready first")
    );
    assert!(!second.failed);
    // Ended a minute after it was rented, the second says nothing about
    // its host; and the first, which served, has nothing against its own.
    assert_eq!(events_of(&h, "host_set_aside").await, Vec::<String>::new());
}

#[tokio::test]
async fn a_model_keeps_the_machine_it_is_starting_when_its_caller_gives_up() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("a", "RTX 4090", 24, 0.5)]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    let instance = h.only_instance().await;

    // The request that asked for it gives up, and for longer than the idle
    // timeout nobody asks again.
    h.relay.queue("m", 0);
    h.fleet.tick().await;
    h.advance(700);
    h.fleet.tick().await;
    assert_eq!(
        h.only_instance().await.state,
        InstanceState::Provisioning,
        "the machine goes on starting"
    );
    assert_eq!(runpod.ended(), Vec::<String>::new());

    // It serves, and is there for the caller who asks again.
    let token = token_of(&runpod, 0);
    h.fleet.bootstrap(&token).await.expect("stage 2");
    h.relay.connect(&instance.id, 0);
    h.advance(200);
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Ready);
    h.advance(550);
    h.fleet.tick().await;
    assert_eq!(
        h.only_instance().await.state,
        InstanceState::Ready,
        "it has the idle timeout from when it began to serve"
    );

    // Nobody does, and it goes when any idle machine would.
    h.advance(100);
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Draining);
}

/// Brings a model's first machine up to serving, and returns it.
async fn serving(h: &Harness, cloud: &MockCloud, model: &str) -> InstanceView {
    h.relay.queue(model, 1);
    h.fleet.tick().await;
    let instance = h.only_instance().await;
    let token = token_of(cloud, 0);
    h.fleet.bootstrap(&token).await.expect("stage 2");
    h.relay.connect(&instance.id, 1);
    h.relay.queue(model, 0);
    h.advance(120);
    h.fleet.tick().await;
    h.fleet.tick().await;
    let instance = h.only_instance().await;
    assert_eq!(instance.state, InstanceState::Ready);
    instance
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_changed_model_is_served_as_it_was_until_its_replacement_serves() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("gpu", "RTX 4090", 24, 0.40)]);
    h.model("m").await;
    let old = serving(&h, &runpod, "m").await;

    // The owner raises the model's concurrency while it serves a request.
    let mut changed = spec("m");
    changed.scaling.max_concurrency = Some(12);
    h.fleet
        .put_model(&home(), changed, false)
        .await
        .expect("update");
    h.fleet.tick().await;
    h.fleet.tick().await;

    // The machine that serves is not touched, and requests are not refused.
    // Its replacement is rented beside it.
    assert_eq!(*h.relay.drained.lock().expect("lock"), Vec::<String>::new());
    assert_eq!(h.relay.route("m").block, None);
    let all = h.instances().await;
    assert_eq!(all.len(), 2, "{all:?}");
    let state_of = |all: &[InstanceView], id: &str| {
        all.iter()
            .find(|instance| instance.id == id)
            .map(|instance| instance.state)
            .expect("instance")
    };
    assert_eq!(state_of(&all, &old.id), InstanceState::Ready);
    let new = all
        .iter()
        .find(|instance| instance.id != old.id)
        .expect("replacement")
        .clone();
    assert_eq!(new.state, InstanceState::Provisioning);
    // The API says which of the two serves the model as it was.
    let outdated = all
        .iter()
        .filter(|instance| instance.outdated)
        .map(|instance| instance.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(outdated, vec![old.id.clone()]);
    assert_eq!(
        events_of(&h, "rented").await.last().map(String::as_str),
        Some(
            format!(
                "rented RTX 4090 on RunPod at $0.400/h for m (instance {}), to take over from \
                 instance {}, which serves the model as it was until this one serves",
                new.id, old.id
            )
            .as_str()
        )
    );
    let model = h.fleet.get_model(&home(), "m").await.expect("model");
    assert_eq!(model.status.state, VirtualModelState::Ready);
    assert_eq!(model.status.instances_ready, 1);
    assert_eq!(model.status.instances_starting, 1);

    // However long the replacement takes, the old one serves and nothing
    // more is rented.
    h.advance(900);
    let token = token_of(&runpod, 1);
    let script = h.fleet.bootstrap(&token).await.expect("stage 2");
    assert!(
        script.contains("MR_CONCURRENCY=12"),
        "the replacement starts as the model is now"
    );
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 2);
    assert_eq!(*h.relay.drained.lock().expect("lock"), Vec::<String>::new());
    assert_eq!(
        state_of(&h.instances().await, &old.id),
        InstanceState::Ready
    );

    // The replacement serves. The old one takes no new requests, finishes
    // the one it has, and is ended.
    h.relay.connect(&new.id, 0);
    h.advance(30);
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(*h.relay.drained.lock().expect("lock"), vec![old.id.clone()]);
    let all = h.instances().await;
    assert_eq!(state_of(&all, &new.id), InstanceState::Ready);
    assert_eq!(state_of(&all, &old.id), InstanceState::Draining);
    assert!(all.iter().all(|instance| !instance.outdated));
    h.relay.connect(&old.id, 0);
    h.fleet.tick().await;
    h.fleet.tick().await;
    let all = h.instances().await;
    let ended = all
        .iter()
        .find(|instance| instance.id == old.id)
        .expect("old");
    assert!(
        matches!(
            ended.state,
            InstanceState::Terminating | InstanceState::Terminated
        ),
        "{:?}",
        ended.state
    );
    assert!(!ended.failed);
    assert_eq!(
        ended.end_reason.as_deref(),
        Some("the virtual model's configuration changed")
    );
    assert_eq!(runpod.ended().len(), 1);
    assert_eq!(runpod.launches().len(), 2, "one replacement, no more");
}

#[tokio::test]
async fn a_change_that_cannot_start_does_not_take_down_what_serves() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("gpu", "RTX 4090", 24, 0.40)]);
    h.model("m").await;
    let old = serving(&h, &runpod, "m").await;

    // The owner asks for a context the GPU has no room for.
    let mut changed = spec("m");
    changed.context_length = Some(1_000_000);
    h.fleet
        .put_model(&home(), changed, false)
        .await
        .expect("update");
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 2);

    // The replacement downloads the weights and its server will not start.
    let token = token_of(&runpod, 1);
    h.fleet.bootstrap(&token).await.expect("stage 2");
    let failed = Report {
        phase: "failed".to_string(),
        detail: "the model server exited before it was ready".to_string(),
        log: "ValueError: To serve at least one request with the models's max seq len \
              (1000000), (30.52 GiB KV cache is needed, which is larger than the available KV \
              cache memory (0.89 GiB). Based on the available memory, the estimated maximum \
              model length is 29152."
            .to_string(),
        ..Report::default()
    };
    h.fleet.report(&token, failed).await;
    h.fleet.tick().await;
    h.advance(3600);
    h.fleet.tick().await;
    h.fleet.tick().await;

    // Nothing more is rented for a fault only the owner can put right, and
    // the machine that was serving still is.
    assert_eq!(runpod.launches().len(), 2);
    assert_eq!(*h.relay.drained.lock().expect("lock"), Vec::<String>::new());
    assert_eq!(h.relay.route("m").block, None);
    let all = h.instances().await;
    assert_eq!(
        all.iter()
            .find(|instance| instance.id == old.id)
            .expect("old")
            .state,
        InstanceState::Ready
    );
    let model = h.fleet.get_model(&home(), "m").await.expect("model");
    assert_eq!(model.status.state, VirtualModelState::Ready);
    let said = model.status.last_error.unwrap_or_default();
    assert!(said.contains("does not fit in the GPU memory"), "{said}");
}

#[tokio::test]
async fn a_failure_of_the_models_own_making_rents_nothing_more_until_it_changes() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![
        runpod.offer("a", "RTX 4090", 24, 0.5),
        runpod.offer("b", "RTX 4090", 24, 0.6),
    ]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    let token = token_of(&runpod, 0);
    h.fleet.bootstrap(&token).await.expect("stage 2");
    let mut failure = report("failed");
    failure.detail = modelrelay_fleet::diagnose::SERVER_EXITED.to_string();
    failure.log = "ValueError: The repository org/m contains custom code which must be executed \
                   to correctly load the model.\nPlease pass the argument \
                   `trust_remote_code=True` to allow custom code to be run."
        .to_string();
    h.fleet.report(&token, failure).await;
    h.fleet.tick().await;
    h.advance(1);
    h.fleet.tick().await;

    // The owner is told what to change, and so is anyone who asks for the model.
    let model = h.fleet.get_model(&home(), "m").await.expect("model");
    let reason = model.status.last_error.clone().expect("reason");
    assert!(reason.contains("--trust-remote-code"), "{reason}");
    assert_eq!(model.status.state, VirtualModelState::Blocked);
    assert_eq!(h.relay.route("m").block.as_deref(), Some(reason.as_str()));

    // However long requests keep coming, nothing more is rented.
    for _ in 0..4 {
        h.advance(601);
        h.fleet.tick().await;
    }
    assert_eq!(runpod.launches().len(), 1);
    assert_eq!(runpod.ended().len(), 1);

    // Changing the model is what starts it again, and on any host: the one
    // it failed on did nothing wrong.
    let mut changed = spec("m");
    changed.args = vec!["--trust-remote-code".to_string()];
    h.fleet
        .put_model(&home(), changed, false)
        .await
        .expect("update");
    h.fleet.tick().await;
    let launches = runpod.launches();
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[1].0.id, "a");
    assert_eq!(h.relay.route("m").block, None);
}

#[tokio::test]
async fn a_cloud_that_keeps_failing_to_start_a_model_is_tried_last() {
    let h = Harness::new().await;
    let lium = h.key(CloudKind::Lium).await;
    let runpod = h.key(CloudKind::Runpod).await;
    lium.set_offers(vec![
        lium.offer("a", "RTX 4090", 24, 0.20),
        lium.offer("b", "RTX 4090", 24, 0.21),
        lium.offer("c", "RTX 4090", 24, 0.22),
    ]);
    runpod.set_offers(vec![runpod.offer("r", "RTX 4090", 24, 0.60)]);
    h.model("m").await;
    h.relay.queue("m", 1);

    // Twice the cheaper cloud takes the rental and gives up on it before the
    // instance has started.
    for round in 1..=2 {
        h.fleet.tick().await;
        assert_eq!(lium.launches().len(), round);
        let rental = lium.live().pop().expect("a live rental");
        lium.set_rental_state(&rental.id, RentalState::Stopped);
        h.advance(31);
        h.fleet.tick().await;
        h.advance(121);
        h.fleet.tick().await;
    }

    // The third try goes elsewhere, though the first cloud is still cheaper.
    h.fleet.tick().await;
    assert_eq!(lium.launches().len(), 2);
    assert_eq!(runpod.launches().len(), 1);
    let events = h.fleet.events(&Scopes::All, 50).await.data;
    assert!(
        events
            .iter()
            .any(|event| event.kind == "cloud_set_aside" && event.message.contains("Lium")),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_model_with_no_way_to_start_refuses_requests_at_once() {
    let h = Harness::new().await;
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert_eq!(
        h.relay.route("m").block.as_deref(),
        Some("no GPU cloud key is configured")
    );
    let model = h.fleet.get_model(&home(), "m").await.expect("model");
    assert_eq!(model.status.state, VirtualModelState::Blocked);
    assert_ne!(model.warnings, Vec::<String>::new());

    // A key with nothing to offer: requests wait through the first tries,
    // and are refused once it keeps failing.
    let runpod = h.key(CloudKind::Runpod).await;
    h.fleet.tick().await;
    assert_eq!(h.relay.route("m").block, None);
    for _ in 0..3 {
        h.advance(601);
        h.fleet.tick().await;
    }
    h.advance(1);
    h.fleet.tick().await;
    let block = h.relay.route("m").block.expect("block");
    assert!(block.contains("no cloud has a matching machine"), "{block}");

    // When machines appear and the pause runs out, it starts.
    runpod.set_offers(vec![runpod.offer("a", "RTX 4090", 24, 0.5)]);
    h.advance(601);
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 1);
    assert_eq!(h.relay.route("m").block, None);
}

#[tokio::test]
async fn limits_cap_what_is_rented() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("a", "RTX 4090", 24, 0.80)]);
    h.fleet
        .put_settings(
            &home(),
            FleetSettings {
                max_instance_hourly_usd: 0.50,
                ..FleetSettings::default()
            },
        )
        .await
        .expect("settings");
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert!(
        runpod.launches().is_empty(),
        "$0.80 is over the $0.50 limit"
    );

    h.fleet
        .put_settings(&home(), FleetSettings::default())
        .await
        .expect("settings");
    h.advance(31);
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 1);

    assert!(matches!(
        h.fleet
            .put_settings(
                &home(),
                FleetSettings {
                    max_hourly_usd: f64::NAN,
                    ..FleetSettings::default()
                }
            )
            .await,
        Err(ApiError::BadRequest(_))
    ));
}

#[tokio::test]
async fn strays_with_the_fleets_name_are_ended_and_others_left_alone() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("a", "RTX 4090", 24, 0.5)]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    let mine = runpod.live()[0].clone();
    let fleet_prefix = mine.name.as_deref().expect("name")[..12].to_string();

    runpod.add_stray("stray-1", &format!("{fleet_prefix}deadbeef0000"));
    runpod.add_stray("other-1", "someone-elses-pod");
    runpod.add_stray("other-2", "mr-ffffffff-000000000000");
    h.advance(5);
    h.fleet.tick().await;
    assert_eq!(runpod.ended(), vec!["stray-1".to_string()]);
    let left = runpod
        .live()
        .into_iter()
        .map(|rental| rental.id)
        .collect::<Vec<_>>();
    assert!(left.contains(&mine.id) && left.contains(&"other-1".to_string()));
    assert!(left.contains(&"other-2".to_string()), "another fleet's pod");
}

#[tokio::test]
async fn what_the_cloud_reclaims_is_replaced() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![
        runpod.offer("a", "RTX 4090", 24, 0.5),
        runpod.offer("b", "RTX 4090", 24, 0.6),
    ]);
    let mut warm = spec("m");
    warm.scaling.min_instances = 1;
    h.fleet.put_model(&home(), warm, true).await.expect("model");
    h.fleet.tick().await;
    let first = h.only_instance().await;
    let token = token_of(&runpod, 0);
    h.fleet.bootstrap(&token).await.expect("stage 2");
    h.relay.connect(&first.id, 0);
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Ready);

    runpod.set_rental_state(
        first.cloud_instance_id.as_deref().expect("id"),
        RentalState::Stopped,
    );
    h.advance(5);
    h.fleet.tick().await;
    assert!(
        h.relay
            .disconnected
            .lock()
            .expect("lock")
            .contains(&first.id)
    );
    h.advance(31);
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 2, "kept warm, so replaced");
}

#[tokio::test]
async fn a_cloud_that_will_not_end_a_rental_is_asked_until_it_does() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("a", "RTX 4090", 24, 0.5)]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    let instance = h.only_instance().await;

    runpod.set_end_error(Some(CloudError::Api {
        status: 500,
        detail: "try later".to_string(),
    }));
    h.fleet.delete_model(&home(), "m").await.expect("delete");
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Terminating);
    assert_eq!(runpod.ended(), Vec::<String>::new());

    runpod.set_end_error(None);
    h.advance(31);
    h.fleet.tick().await;
    assert_eq!(
        runpod.ended(),
        vec![instance.cloud_instance_id.expect("id")]
    );
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Terminated);
}

#[tokio::test]
async fn state_survives_a_restart() {
    let path = std::env::temp_dir().join(format!(
        "modelrelay-fleet-restart-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let clock = Arc::new(AtomicU64::new(START));
    let (token, instance_id, rental_id) = {
        let store = Arc::new(FileFleetStore::open(&path).expect("store"));
        let h = Harness::with_store(store, Arc::clone(&clock)).await;
        let runpod = h.key(CloudKind::Runpod).await;
        runpod.set_offers(vec![runpod.offer("a", "RTX 4090", 24, 0.5)]);
        h.model("m").await;
        h.relay.queue("m", 1);
        h.fleet.tick().await;
        let instance = h.only_instance().await;
        (
            token_of(&runpod, 0),
            instance.id,
            instance.cloud_instance_id.expect("id"),
        )
    };
    let text = std::fs::read_to_string(&path).expect("file");
    assert!(
        !text.contains("runpod-key-0123456789"),
        "keys are sealed at rest"
    );
    assert!(!text.contains(&token), "join tokens are stored hashed");

    // A new process: the same records, a cloud that still has the rental.
    let store = Arc::new(FileFleetStore::open(&path).expect("store"));
    let h = Harness::with_store(store, clock).await;
    let runpod = h.clouds.cloud(CloudKind::Runpod);
    runpod.add_stray(&rental_id, &format!("mr-x-{instance_id}"));
    assert_eq!(h.fleet.list_models(&Scopes::All).await.data.len(), 1);
    assert_eq!(h.relay.route("m").queue_timeout_secs, 900);
    let instance = h.only_instance().await;
    assert_eq!(instance.id, instance_id);
    assert_eq!(instance.state, InstanceState::Provisioning);

    // The booting instance still gets its script, and its worker still connects.
    assert!(h.fleet.bootstrap(&token).await.is_some());
    h.relay.connect(&instance_id, 0);
    h.advance(5);
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Ready);
    assert!(runpod.launches().is_empty(), "nothing is rented again");
    let _ = std::fs::remove_file(&path);
}

/// A client reads the relay's model list to set itself up, most often while
/// the model has no machine. The list is told what the model's configuration
/// says, and what its server said when one last ran.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn what_a_machine_says_of_its_model_is_kept_for_the_model_list() {
    let path = std::env::temp_dir().join(format!(
        "modelrelay-fleet-listing-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let clock = Arc::new(AtomicU64::new(START));
    let said = serde_json::json!({
        "id": "m",
        "object": "model",
        "created": 1_765_000_000,
        "owned_by": "vllm",
        "max_model_len": 98304,
    });
    let kept = serde_json::json!({"owned_by": "vllm", "max_model_len": 98304})
        .as_object()
        .cloned();
    {
        let store = Arc::new(FileFleetStore::open(&path).expect("store"));
        let h = Harness::with_store(store, Arc::clone(&clock)).await;
        let runpod = h.key(CloudKind::Runpod).await;
        runpod.set_offers(vec![runpod.offer("gpu", "RTX 4090", 24, 0.40)]);

        // Before anything has served it, the list has only what the
        // configuration says: here nothing, the context being the model's own.
        h.model("m").await;
        let listing = h.relay.route("m").listing;
        assert_eq!(listing.context_length, None);
        assert_eq!(listing.last, None);
        assert!(listing.set.is_empty());

        // A machine serves it, and its server says how much it can take.
        let instance = serving(&h, &runpod, "m").await;
        h.relay.says(&instance.id, &said);
        h.fleet.tick().await;
        assert_eq!(h.relay.route("m").listing.last, kept);
        // Written down there and then, not at the model's next change.
        let stored = std::fs::read_to_string(&path).expect("file");
        assert!(stored.contains("max_model_len"), "{stored}");
        assert!(!stored.contains("1765000000"), "less the passing fields");

        // The owner says the rest, and shortens the idle time. Neither is a
        // change to what a machine runs: the one serving serves on, and what
        // it said stands.
        let mut told = spec("m");
        told.scaling.idle_timeout_secs = 60;
        told.metadata = serde_json::json!({"reasoning": true})
            .as_object()
            .cloned()
            .expect("fields");
        h.fleet
            .put_model(&home(), told, false)
            .await
            .expect("saved");
        assert_eq!(
            h.relay.route("m").listing.last,
            kept,
            "kept through the save itself, before the machine says it again"
        );
        h.fleet.tick().await;
        assert_eq!(h.only_instance().await.state, InstanceState::Ready);
        assert_eq!(runpod.launches().len(), 1, "nothing is rented for it");
        let listing = h.relay.route("m").listing;
        assert_eq!(listing.last, kept);
        assert_eq!(listing.set["reasoning"], true);
    }

    // A new process, and no machine: the list still has it.
    let store = Arc::new(FileFleetStore::open(&path).expect("store"));
    let h = Harness::with_store(store, clock).await;
    let listing = h.relay.route("m").listing;
    assert_eq!(listing.last, kept);
    assert_eq!(listing.set["reasoning"], true);

    // And keeps it through a save that changes nothing a machine runs, with
    // no machine there to say it again.
    let mut retold = spec("m");
    retold.scaling.idle_timeout_secs = 120;
    retold.metadata = serde_json::json!({"reasoning": false})
        .as_object()
        .cloned()
        .expect("fields");
    h.fleet
        .put_model(&home(), retold, false)
        .await
        .expect("saved");
    let listing = h.relay.route("m").listing;
    assert_eq!(listing.last, kept);
    assert_eq!(listing.set["reasoning"], false);

    // The owner sets a context length: another configuration, of which the
    // old machine said nothing. The list says what is configured.
    let mut sized = spec("m");
    sized.context_length = Some(32768);
    h.fleet
        .put_model(&home(), sized, false)
        .await
        .expect("saved");
    let listing = h.relay.route("m").listing;
    assert_eq!(listing.context_length, Some(32768));
    assert_eq!(listing.last, None);
    assert!(listing.set.is_empty(), "a field taken away is gone");
    let _ = std::fs::remove_file(&path);
}

/// The machine still serving a changed model serves it as it was. What it
/// says of itself is true of it and not of the model as configured.
#[tokio::test]
async fn a_machine_serving_a_model_as_it_was_is_not_heard_on_the_model_as_it_is() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("gpu", "RTX 4090", 24, 0.40)]);
    let mut first = spec("m");
    first.context_length = Some(196_608);
    h.fleet
        .put_model(&home(), first, true)
        .await
        .expect("model");
    let old = serving(&h, &runpod, "m").await;
    h.relay.says(
        &old.id,
        &serde_json::json!({"owned_by": "vllm", "max_model_len": 196_608}),
    );
    h.fleet.tick().await;
    assert!(h.relay.route("m").listing.last.is_some());

    let mut doubled = spec("m");
    doubled.context_length = Some(393_216);
    h.fleet
        .put_model(&home(), doubled, false)
        .await
        .expect("saved");
    h.fleet.tick().await;
    h.fleet.tick().await;
    let old = h
        .instances()
        .await
        .into_iter()
        .find(|instance| instance.id == old.id)
        .expect("the old machine");
    assert_eq!(old.state, InstanceState::Ready, "it serves on");
    let listing = h.relay.route("m").listing;
    assert_eq!(listing.context_length, Some(393_216));
    assert_eq!(listing.last, None, "{listing:?}");
}

/// The relay's model list says whether asking for a model would wait for a
/// whole cold start or for the rest of one. Whether a machine serves is the
/// relay's own to see; that one is on its way, only the fleet knows.
#[tokio::test]
async fn the_relay_is_told_when_a_machine_is_on_its_way() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("gpu", "RTX 4090", 24, 0.40)]);
    h.model("m").await;
    h.model("other").await;
    assert!(!h.relay.route("m").starting, "nothing is rented for it");

    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert!(h.relay.route("m").starting, "rented, and not serving yet");
    assert!(
        !h.relay.route("other").starting,
        "nor is one for another model"
    );

    let instance = h.only_instance().await;
    let token = token_of(&runpod, 0);
    h.fleet.bootstrap(&token).await.expect("stage 2");
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Booting);
    assert!(h.relay.route("m").starting, "booting");

    h.relay.connect(&instance.id, 1);
    h.relay.queue("m", 0);
    h.advance(120);
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Ready);
    assert!(!h.relay.route("m").starting, "it serves");
}

#[tokio::test]
async fn credentials_are_stored_sealed_and_shown_redacted() {
    let h = Harness::new().await;
    let listed = h.fleet.list_credentials(&home()).await.data;
    assert_eq!(listed.len(), CredentialProvider::ALL.len());
    assert!(listed.iter().all(|view| !view.configured));

    assert!(matches!(
        h.fleet
            .put_credential(
                &home(),
                CredentialProvider::Salad,
                CredentialInput {
                    api_key: Some("salad-key-abcdef123456".to_string()),
                    organization: None,
                    project: None,
                    enabled: true,
                },
            )
            .await,
        Err(ApiError::BadRequest(_))
    ));
    let view = h
        .fleet
        .put_credential(
            &home(),
            CredentialProvider::Runpod,
            CredentialInput {
                api_key: Some("rpa_SECRETSECRET1234".to_string()),
                organization: None,
                project: None,
                enabled: true,
            },
        )
        .await
        .expect("saved");
    assert_eq!(view.key_hint.as_deref(), Some("…1234"));
    assert!(!format!("{view:?}").contains("SECRETSECRET"));

    let checked = h
        .fleet
        .verify_credential(&home(), CredentialProvider::Runpod)
        .await
        .expect("checked");
    assert!(checked.last_check.expect("check").ok);

    // Changing a setting keeps the key; another scope sees nothing.
    let disabled = h
        .fleet
        .put_credential(
            &home(),
            CredentialProvider::Runpod,
            CredentialInput {
                api_key: None,
                organization: None,
                project: None,
                enabled: false,
            },
        )
        .await
        .expect("saved");
    assert!(disabled.configured && !disabled.enabled);
    assert_eq!(disabled.key_hint.as_deref(), Some("…1234"));
    let tenant = "tenant-1".to_string();
    assert!(
        h.fleet
            .list_credentials(&tenant)
            .await
            .data
            .iter()
            .all(|view| !view.configured)
    );

    h.fleet
        .delete_credential(&home(), CredentialProvider::Runpod)
        .await
        .expect("deleted");
    assert!(matches!(
        h.fleet
            .delete_credential(&home(), CredentialProvider::Runpod)
            .await,
        Err(ApiError::NotFound(_))
    ));
}

#[tokio::test]
async fn a_key_cannot_be_deleted_while_its_instances_live() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("a", "RTX 4090", 24, 0.5)]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    assert!(matches!(
        h.fleet
            .delete_credential(&home(), CredentialProvider::Runpod)
            .await,
        Err(ApiError::Conflict(_))
    ));
}

#[tokio::test]
async fn accounts_are_kept_apart() {
    let h = Harness::new().await;
    let tenant = "tenant-1".to_string();
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("a", "RTX 4090", 24, 0.5)]);
    h.fleet
        .put_model(&tenant, spec("mine"), true)
        .await
        .expect("model");
    assert!(matches!(
        h.fleet.put_model(&tenant, spec("mine"), true).await,
        Err(ApiError::Conflict(_))
    ));
    assert!(h.fleet.get_model(&home(), "mine").await.is_none());
    assert_eq!(
        h.fleet.list_models(&Scopes::One(home())).await.data.len(),
        0
    );
    assert_eq!(h.fleet.list_models(&Scopes::All).await.data.len(), 1);

    // The account has no cloud key of its own, and another's is not lent.
    h.relay
        .view
        .lock()
        .expect("lock")
        .queued
        .insert((tenant.clone(), "mine".to_string()), 1);
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 0);
    let view = h.fleet.get_model(&tenant, "mine").await.expect("model");
    assert_eq!(view.status.state, VirtualModelState::Blocked);
}

fn spec_from(id: &str, source: &str) -> VirtualModelSpec {
    serde_json::from_value(serde_json::json!({
        "model_id": id,
        "type": "vllm",
        "source": source,
    }))
    .expect("spec")
}

fn cloud_key(secret: &str) -> CredentialInput {
    CredentialInput {
        api_key: Some(secret.to_string()),
        organization: None,
        project: None,
        enabled: true,
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn what_an_account_takes_over_joins_what_it_had_and_is_still_there_after_a_restart() {
    let path = std::env::temp_dir().join(format!(
        "modelrelay-fleet-transfer-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let clock = Arc::new(AtomicU64::new(START));
    let key = "key-1".to_string();
    let account = "acct".to_string();
    let sources = |models: &[modelrelay_protocol::fleet_api::VirtualModelView]| {
        let mut found = models
            .iter()
            .map(|model| (model.spec.model_id.clone(), model.spec.source.clone()))
            .collect::<Vec<_>>();
        found.sort();
        found
    };
    {
        let store = Arc::new(FileFleetStore::open(&path).expect("store"));
        let h = Harness::with_store(store, Arc::clone(&clock)).await;
        let put = |owner: &String, id: &'static str, source: &'static str| {
            let (fleet, owner) = (Arc::clone(&h.fleet), owner.clone());
            async move {
                fleet
                    .put_model(&owner, spec_from(id, source), false)
                    .await
                    .expect("model");
            }
        };

        // The key holds a model of its own, one it saved before the
        // account saved the same, and one it saved after.
        put(&key, "mine", "org/key").await;
        put(&key, "older", "org/key").await;
        put(&account, "newer", "org/account").await;
        put(&account, "theirs", "org/account").await;
        h.advance(100);
        put(&account, "older", "org/account").await;
        put(&key, "newer", "org/key").await;

        // It holds two cloud keys, one for a cloud the account has its own
        // key for, and limits where the account has saved none.
        for (owner, provider, secret) in [
            (&key, CredentialProvider::Runpod, "runpod-key-0123456789"),
            (&key, CredentialProvider::Vast, "vast-key-of-the-key-01"),
            (&account, CredentialProvider::Vast, "vast-key-of-the-acct-1"),
        ] {
            h.fleet
                .put_credential(owner, provider, cloud_key(secret))
                .await
                .expect("credential");
        }
        let limits = FleetSettings {
            max_instances: 3,
            ..FleetSettings::default()
        };
        h.fleet.put_settings(&key, limits).await.expect("settings");

        let moved = h.fleet.transfer(&key, &account).await.expect("transfer");
        assert_eq!(moved.models_moved, ["mine"]);
        assert_eq!(moved.models_replaced, ["newer"]);
        assert_eq!(moved.models_kept, ["older"]);
        assert_eq!(moved.credentials_moved, [CredentialProvider::Runpod]);
        assert_eq!(moved.credentials_kept, [CredentialProvider::Vast]);
        assert!(moved.settings_moved);
        assert_eq!(moved.instances_moved, [] as [String; 0]);

        // Doing it again finds nothing to move.
        let again = h.fleet.transfer(&key, &account).await.expect("transfer");
        assert!(again.is_empty(), "{again:?}");
    }

    // A new process finds the account holding all of it, and the key nothing.
    let store = Arc::new(FileFleetStore::open(&path).expect("store"));
    let h = Harness::with_store(store, clock).await;
    let theirs = h
        .fleet
        .list_models(&Scopes::One(account.clone()))
        .await
        .data;
    assert_eq!(
        sources(&theirs),
        [
            ("mine".to_string(), "org/key".to_string()),
            ("newer".to_string(), "org/key".to_string()),
            ("older".to_string(), "org/account".to_string()),
            ("theirs".to_string(), "org/account".to_string()),
        ]
    );
    assert!(theirs.iter().all(|model| model.account_id == "acct"));
    assert_eq!(
        h.fleet.list_models(&Scopes::One(key.clone())).await.data,
        []
    );
    assert_eq!(h.fleet.list_models(&Scopes::All).await.data.len(), 4);
    let configured = |slots: modelrelay_protocol::fleet_api::CredentialsResponse| {
        slots
            .data
            .into_iter()
            .filter(|slot| slot.configured)
            .map(|slot| (slot.provider, slot.key_hint.unwrap_or_default()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        configured(h.fleet.list_credentials(&account).await),
        [
            (CredentialProvider::Runpod, "…6789".to_string()),
            (CredentialProvider::Vast, "…ct-1".to_string()),
        ],
        "the account keeps its own Vast key"
    );
    assert_eq!(configured(h.fleet.list_credentials(&key).await), []);
    assert_eq!(h.fleet.settings(&account).await.max_instances, 3);
    assert_eq!(
        h.fleet.settings(&key).await,
        FleetSettings::default(),
        "the key's limits went with it"
    );
    let history = h.fleet.events(&Scopes::One(account), 100).await.data;
    assert_eq!(history[0].kind, "account_took_over");
    assert!(
        history
            .iter()
            .any(|event| event.kind == "model_registered"
                && event.model_id.as_deref() == Some("mine")),
        "the key's history is the account's now: {history:?}"
    );
    assert_eq!(h.fleet.events(&Scopes::One(key), 100).await.data, []);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn an_instance_follows_its_model_to_the_account_unless_its_key_would_be_left_behind() {
    let h = Harness::new().await;
    let key = "key-1".to_string();
    let account = "acct".to_string();
    h.fleet
        .put_credential(
            &key,
            CredentialProvider::Runpod,
            cloud_key("runpod-key-0123456789"),
        )
        .await
        .expect("credential");
    let runpod = h.clouds.cloud(CloudKind::Runpod);
    runpod.set_offers(vec![runpod.offer("a", "RTX 4090", 24, 0.5)]);
    h.fleet
        .put_model(&key, spec("m"), true)
        .await
        .expect("model");
    h.relay
        .view
        .lock()
        .expect("lock")
        .queued
        .insert((key.clone(), "m".to_string()), 1);
    h.fleet.tick().await;
    let rented = h.only_instance().await;
    assert_eq!(rented.account_id, key);

    // The account has another RunPod key. The machine was rented with the
    // key's, and could not be ended without it: nothing moves.
    h.fleet
        .put_credential(
            &account,
            CredentialProvider::Runpod,
            cloud_key("another-runpod-key-01"),
        )
        .await
        .expect("credential");
    assert!(matches!(
        h.fleet.transfer(&key, &account).await,
        Err(ApiError::Conflict(_))
    ));
    assert_eq!(
        h.fleet
            .list_models(&Scopes::One(key.clone()))
            .await
            .data
            .len(),
        1
    );
    assert_eq!(h.only_instance().await.account_id, key);

    // With the same key on both sides the machine moves and keeps running.
    h.fleet
        .put_credential(
            &account,
            CredentialProvider::Runpod,
            cloud_key("runpod-key-0123456789"),
        )
        .await
        .expect("credential");
    let moved = h.fleet.transfer(&key, &account).await.expect("transfer");
    assert_eq!(moved.models_moved, ["m"]);
    assert_eq!(moved.credentials_kept, [CredentialProvider::Runpod]);
    assert_eq!(moved.instances_moved, std::slice::from_ref(&rented.id));
    h.relay.view.lock().expect("lock").queued.clear();
    h.relay
        .view
        .lock()
        .expect("lock")
        .queued
        .insert((account.clone(), "m".to_string()), 1);
    h.advance(5);
    h.fleet.tick().await;
    let instance = h.only_instance().await;
    assert_eq!(instance.id, rented.id);
    assert_eq!(instance.account_id, account);
    assert_ne!(instance.state, InstanceState::Terminated);
    assert_eq!(runpod.launches().len(), 1, "nothing more is rented");
    assert!(h.relay.drained.lock().expect("lock").is_empty());

    // An account that was closed takes nothing over.
    let gone = "gone".to_string();
    h.fleet
        .put_model(&gone, spec("old"), true)
        .await
        .expect("model");
    assert_eq!(h.fleet.retire_scope(&gone).await, 1);
    assert!(matches!(
        h.fleet.transfer(&account, &gone).await,
        Err(ApiError::Conflict(_))
    ));
}

#[tokio::test]
async fn what_a_relay_held_before_accounts_is_handed_to_an_account() {
    // As a release before accounts filed them: under no account at all.
    let store = Arc::new(MemoryFleetStore::new());
    store
        .put(
            RecordKind::Model,
            "[null,\"m\"]",
            &serde_json::json!({
                "owner": null,
                "spec": spec("m"),
                "created_at": START,
                "updated_at": START,
            }),
        )
        .await
        .expect("model");
    store
        .put(
            RecordKind::Settings,
            "[null,\"\"]",
            &serde_json::json!({
                "owner": null,
                "settings": FleetSettings { max_instances: 3, ..FleetSettings::default() },
            }),
        )
        .await
        .expect("limits");

    let h = Harness::with_store(
        Arc::clone(&store) as Arc<dyn FleetStore>,
        Arc::new(AtomicU64::new(START)),
    )
    .await;
    let held = modelrelay_protocol::admin_api::BEFORE_ACCOUNTS.to_string();
    let account = "acct".to_string();

    // It is read into one account, an account like any other, and filed
    // again under it, so nothing is left under no account.
    let listed = h.fleet.list_models(&Scopes::One(held.clone())).await.data;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].account_id, held);
    assert_eq!(h.fleet.settings(&held).await.max_instances, 3);
    let mut filed = store
        .load()
        .await
        .expect("load")
        .into_iter()
        .filter(|record| matches!(record.kind, RecordKind::Model | RecordKind::Settings))
        .map(|record| record.key)
        .collect::<Vec<_>>();
    filed.sort();
    assert_eq!(filed, ["[\"relay\",\"\"]", "[\"relay\",\"m\"]"]);

    // No other account sees it until it is handed over, and then only the
    // account it went to does.
    assert_eq!(
        h.fleet
            .list_models(&Scopes::One(account.clone()))
            .await
            .data,
        []
    );
    let moved = h.fleet.transfer(&held, &account).await.expect("transfer");
    assert_eq!(moved.models_moved, ["m"]);
    assert_eq!(h.fleet.list_models(&Scopes::One(held)).await.data, []);
    let theirs = h
        .fleet
        .list_models(&Scopes::One(account.clone()))
        .await
        .data;
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0].account_id, account);
    assert_eq!(h.fleet.settings(&account).await.max_instances, 3);
}

#[tokio::test]
async fn a_partial_catalog_miss_keeps_the_provider_in_the_next_price_comparison() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    let mut large = spec("large");
    large.runtime = RuntimeKind::Sglang;
    large.constraints.min_vram_gb = 80;
    h.fleet.put_model(&home(), large, true).await.unwrap();
    runpod.set_offers_error(Some(CloudError::IncompleteCatalog(
        "secure: unavailable".into(),
    )));
    h.relay.queue("large", 1);
    h.fleet.tick().await;
    let large = h.fleet.get_model(&home(), "large").await.unwrap();
    assert!(
        large
            .status
            .last_error
            .unwrap()
            .contains("secure: unavailable")
    );
    assert_eq!(runpod.launches().len(), 0);
    h.relay.queue("large", 0);

    runpod.set_offers_error(None);
    let mut small = runpod.offer("community-3090", "RTX 3090", 24, 0.19);
    small.trust = Some("community".into());
    runpod.set_offers(vec![small]);
    let vast = h.key(CloudKind::Vast).await;
    vast.set_offers(vec![vast.offer("large-card", "RTX A6000", 48, 0.55)]);
    h.model("small").await;
    h.relay.queue("small", 1);
    h.fleet.tick().await;
    assert_eq!(runpod.launches()[0].0.id, "community-3090");
    assert_eq!(vast.launches().len(), 0);

    vast.set_offers(vec![vast.offer("lower-quote", "RTX 3090", 24, 0.15)]);
    h.model("another").await;
    h.relay.queue("another", 1);
    h.fleet.tick().await;
    assert_eq!(vast.launches()[0].0.id, "lower-quote");
    assert_eq!(runpod.launches().len(), 1);
}

#[tokio::test]
async fn offers_can_be_previewed_without_renting() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![
        runpod.offer("a", "RTX 4090", 24, 0.5),
        runpod.offer("b", "A100", 80, 1.2),
    ]);
    let constraints: ResourceConstraints =
        serde_json::from_value(serde_json::json!({"min_vram_gb": 48})).expect("constraints");
    let preview = h.fleet.offers(&home(), &constraints).await;
    assert_eq!(preview.data.len(), 1);
    assert_eq!(preview.data[0].gpu, "A100");
    assert_eq!(preview.skipped.len(), 4);
    assert_eq!(runpod.launches().len(), 0);
}

#[tokio::test]
async fn bad_specs_are_refused_with_a_reason() {
    let h = Harness::new().await;
    let mut bad = spec("m");
    bad.source = String::new();
    match h.fleet.put_model(&home(), bad, true).await {
        Err(ApiError::BadRequest(reason)) => assert!(reason.contains("needs a source")),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(matches!(
        h.fleet.delete_model(&home(), "nope").await,
        Err(ApiError::NotFound(_))
    ));

    // The wait before a second machine: a minute at least, or never.
    let mut hasty = spec("m");
    hasty.scaling.hedge_after_secs = 20;
    match h.fleet.put_model(&home(), hasty, true).await {
        Err(ApiError::BadRequest(reason)) => {
            assert!(
                reason.contains("the wait before a second machine"),
                "{reason}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    let mut never = spec("m");
    never.scaling.hedge_after_secs = 0;
    h.fleet
        .put_model(&home(), never, true)
        .await
        .expect("0 means never");
    // A model stored before the setting existed has the default.
    assert_eq!(spec("old").scaling.hedge_after_secs, 420);

    // What the model list says of a model: anything but its name.
    let mut renamed = spec("m");
    renamed.metadata = serde_json::json!({"id": "another"})
        .as_object()
        .cloned()
        .expect("fields");
    match h.fleet.put_model(&home(), renamed, false).await {
        Err(ApiError::BadRequest(reason)) => {
            assert!(reason.contains("the relay's to set"), "{reason}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn an_instance_that_should_not_run_is_told_to_end_itself() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("a", "RTX 4090", 24, 0.5)]);
    h.model("m").await;
    h.relay.queue("m", 1);
    h.fleet.tick().await;
    let token = token_of(&runpod, 0);
    let instance = h.only_instance().await;
    h.fleet
        .end_instance(&Scopes::All, &instance.id)
        .await
        .expect("end");
    let script = h.fleet.bootstrap(&token).await.expect("script");
    assert!(script.contains("the relay has ended this instance"));
    assert!(!script.contains("vllm serve"));
}

#[tokio::test]
async fn closing_an_account_ends_its_instances_and_then_forgets_its_keys() {
    let h = Harness::new().await;
    let tenant = "key-1".to_string();
    h.fleet
        .put_credential(
            &tenant,
            CredentialProvider::Runpod,
            CredentialInput {
                api_key: Some("rpa_tenant_0123456789".to_string()),
                organization: None,
                project: None,
                enabled: true,
            },
        )
        .await
        .expect("credential");
    let runpod = h.clouds.cloud(CloudKind::Runpod);
    runpod.set_offers(vec![runpod.offer("a", "RTX 4090", 24, 0.5)]);
    let mut warm = spec("mine");
    warm.scaling.min_instances = 1;
    h.fleet.put_model(&tenant, warm, true).await.expect("model");
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 1);

    // The shared scope is never retired; an empty one has nothing to retire.
    assert_eq!(h.fleet.retire_scope(&"nobody".to_string()).await, 0);

    assert_eq!(h.fleet.retire_scope(&tenant).await, 1);
    assert!(h.fleet.get_model(&tenant, "mine").await.is_none());
    // The key is kept while it is needed to give the machine back.
    h.fleet.tick().await;
    assert_eq!(runpod.ended().len(), 1);
    let configured = |views: Vec<modelrelay_protocol::fleet_api::CredentialView>| {
        views.into_iter().filter(|view| view.configured).count()
    };
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Terminated);
    h.fleet.tick().await;
    assert_eq!(configured(h.fleet.list_credentials(&tenant).await.data), 0);
    assert_eq!(runpod.launches().len(), 1, "nothing is rented again");
}

#[tokio::test]
async fn a_new_vllm_model_uses_stored_image_timings_and_records_its_own_image() {
    let store = Arc::new(MemoryFleetStore::new());
    let image = "private.example/vllm:release";
    for (host, contact) in [("a-slow", 310), ("z-fast", 32)] {
        for n in 0..5 {
            let at = START - 1000 - n * 100;
            let id = format!("previous-{host}-{n}");
            let record = serde_json::json!({
                "id":id, "owner":home(), "model_id":"earlier", "runtime":"vllm", "fingerprint":"previous",
                "name":id, "token_hash":id, "image_request":{"image":image,"min_cpu_cores":4,"min_ram_gb":16,"disk_gb":80}, "state":"terminated",
                "cloud":"runpod", "offer_key":format!("runpod:{host}"), "gpu":"RTX 4090",
                "gpu_count":1, "vram_gb":24, "offer_tier":"secure", "created_at":at, "rented_at":at,
                "rent_requested_at":at, "contact_at":at+contact, "ready_at":at+contact+2,
                "ending_at":at+contact+10, "ended_at":at+contact+10,
            });
            store.put(RecordKind::Instance, &id, &record).await.unwrap();
        }
    }
    let h = Harness::with_store(store.clone(), Arc::new(AtomicU64::new(START))).await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![
        runpod.offer("a-slow", "RTX 4090", 24, 0.30),
        runpod.offer("z-fast", "RTX 4090", 24, 0.30),
    ]);
    let mut model = spec("first-launch");
    model.image = Some(image.into());
    h.fleet.put_model(&home(), model, true).await.unwrap();
    h.relay.queue("first-launch", 1);
    h.fleet.tick().await;
    let launches = runpod.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].0.id, "z-fast");
    let written = store
        .load()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.kind == RecordKind::Instance && r.value["model_id"] == "first-launch")
        .unwrap();
    assert_eq!(written.value["image_request"]["image"], launches[0].1.image);
}

#[tokio::test]
async fn agent_needs_a_fresh_sustained_window_for_each_extra_replica() {
    let h = Harness::new().await;
    let cloud = h.key(CloudKind::Runpod).await;
    cloud.set_offers(vec![
        cloud.offer("a", "RTX 4090", 24, 0.45),
        cloud.offer("b", "RTX 4090", 24, 0.45),
    ]);
    h.agentic().await;
    let mut chat = spec("chat");
    chat.additional_models.push("alias".into());
    chat.scaling.max_instances = 3;
    chat.scaling.max_concurrency = Some(16);
    chat.scaling.scale_up_at_concurrency = Some(12);
    chat.scaling.scale_up_sustain_secs = 60;
    h.fleet.put_model(&home(), chat, true).await.unwrap();
    let launch = async || {
        let request = serde_json::from_value(serde_json::json!({
            "model_id":"alias","autoscale":true
        }))
        .unwrap();
        h.fleet.launch_manual(&home(), request).await
    };
    let status = async || {
        h.fleet
            .get_model(&home(), "chat")
            .await
            .unwrap()
            .status
            .scale_up
    };
    let first = launch().await.unwrap();
    h.fleet.bootstrap(&token_of(&cloud, 0)).await.unwrap();
    h.relay.connect(&first.id, 11);
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(h.relay.route("chat").wake_at_demand, None);
    assert_eq!(status().await.unwrap().eligible_at, None);
    h.relay.queue("alias", 1);
    h.fleet.tick().await;
    let observed = status().await.unwrap();
    assert_eq!((observed.demand, observed.required_demand), (12, 12));
    assert_eq!(observed.eligible_at, Some(START + 60));
    h.advance(59);
    h.fleet.tick().await;
    assert!(matches!(launch().await, Err(ApiError::Conflict(_))));
    assert_eq!(cloud.launches().len(), 1);
    h.relay.queue("alias", 0);
    h.fleet.tick().await;
    h.advance(1);
    h.relay.connect(&first.id, 12);
    h.fleet.tick().await;
    assert_eq!(status().await.unwrap().eligible_at, Some(START + 120));
    assert_eq!(h.relay.wakes.lock().unwrap().len(), 0);

    h.advance(60);
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert!(status().await.unwrap().eligible);
    assert_eq!(
        *h.relay.wakes.lock().unwrap(),
        [((home(), "chat".to_owned()), FleetWakeKind::SustainedDemand)]
    );
    assert_eq!(cloud.launches().len(), 1, "the agent decides");
    // One of the twelve requests now belongs to the manager. Its own
    // inference must not qualify a launch between two observations.
    h.relay.serving_agent(&first.id);
    assert!(matches!(launch().await, Err(ApiError::Conflict(_))));
    // Demand fell after the agent received its briefing, before the next tick.
    h.relay.connect(&first.id, 11);
    assert!(
        matches!(launch().await, Err(ApiError::Conflict(reason)) if reason.contains("fell below"))
    );
    assert_eq!(cloud.launches().len(), 1);
    h.fleet.tick().await;
    h.relay.queue("alias", 1);
    h.fleet.tick().await;
    h.advance(60);
    h.fleet.tick().await;
    launch().await.unwrap();
    assert!(
        status().await.is_none(),
        "reservation invalidates prior advice"
    );
    assert!(matches!(launch().await, Err(ApiError::Conflict(_))));
    h.relay.queue("alias", 12);
    h.fleet.tick().await;
    assert_eq!(
        status().await.unwrap().eligible_at,
        None,
        "11 active plus 12 queued is below 24"
    );
    h.relay.queue("alias", 13);
    h.fleet.tick().await;
    let next = status().await.unwrap();
    assert_eq!(
        (next.required_demand, next.eligible_at),
        (24, Some(START + 240))
    );
    assert!(!next.eligible);
    assert_eq!(cloud.launches().len(), 2);
}

#[tokio::test]
async fn sustained_demand_applies_to_overflow_and_preserves_immediate_minimums() {
    let h = Harness::new().await;
    let cloud = h.key(CloudKind::Runpod).await;
    cloud.set_offers(vec![
        cloud.offer("a", "RTX 4090", 24, 0.45),
        cloud.offer("b", "RTX 4090", 24, 0.45),
    ]);
    let mut chat = spec("chat");
    chat.scaling.min_instances = 1;
    chat.scaling.max_instances = 3;
    chat.scaling.max_concurrency = Some(4);
    chat.scaling.scale_up_sustain_secs = 60;
    h.fleet.put_model(&home(), chat, true).await.unwrap();
    h.fleet.tick().await;
    assert_eq!(cloud.launches().len(), 1);
    h.relay.queue("chat", 5);
    h.fleet.tick().await;
    h.advance(59);
    h.fleet.tick().await;
    assert_eq!(cloud.launches().len(), 1);
    h.advance(1);
    h.fleet.tick().await;
    assert_eq!(cloud.launches().len(), 2);
    assert_eq!(h.relay.wakes.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn agent_edges_cover_lease_floors_expiry_and_last_replica_idle() {
    let h = Harness::new().await;
    let cloud = h.key(CloudKind::Runpod).await;
    cloud.set_offers(vec![cloud.offer("a", "RTX 4090", 24, 0.45)]);
    let mut chat = spec("chat");
    chat.scaling.max_instances = 2;
    chat.additional_models.push("alias".into());
    h.fleet.put_model(&home(), chat, true).await.unwrap();
    h.agentic().await;
    let key = (home(), "chat".to_owned());
    let signals = || h.relay.wakes.lock().unwrap().clone();
    for _ in 0..5 {
        h.advance(3600);
        h.fleet.tick().await;
    }
    assert_eq!(signals(), []);
    let lease = async |min| {
        let body = serde_json::from_value(serde_json::json!({
            "models": ["alias"], "min_instances": min, "ttl_secs": 1800, "lease_id": "a"
        }))
        .unwrap();
        h.fleet.upsert_warm_lease(&home(), body).await.unwrap();
        h.fleet.tick().await;
    };
    lease(1).await;
    lease(1).await;
    assert_eq!(signals(), [(key.clone(), FleetWakeKind::MinimumShortfall)]);
    assert_eq!(
        h.fleet
            .pending_agent_wakes(&Scopes::One("other".into()))
            .await,
        []
    );
    assert_eq!(
        h.fleet.pending_agent_wakes(&Scopes::One(home())).await,
        signals()
    );
    lease(2).await;
    assert_eq!(signals().len(), 2);
    lease(1).await;
    assert_eq!(signals().len(), 2);
    let request = serde_json::from_value(serde_json::json!({"model_id":"chat"})).unwrap();
    let instance = h.fleet.launch_manual(&home(), request).await.unwrap();
    h.fleet.bootstrap(&token_of(&cloud, 0)).await.unwrap();
    h.relay.connect(&instance.id, 0);
    h.fleet.tick().await;
    h.advance(1799);
    h.fleet.tick().await;
    assert_eq!(h.fleet.pending_agent_wakes(&Scopes::All).await, []);
    assert_eq!(signals().len(), 2, "lease pins the only replica");
    h.advance(1);
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(&signals()[2..], [(key.clone(), FleetWakeKind::ModelIdle)]);

    // Serving the decision itself must not arm another idle or scale-up wake.
    h.relay.connect(&instance.id, 1);
    h.relay.serving_agent(&instance.id);
    h.fleet.tick().await;
    h.relay.connect(&instance.id, 0);
    h.advance(3600);
    h.fleet.tick().await;
    assert_eq!(signals().len(), 3);
    // A real dispatch completed entirely between observations.
    h.relay
        .view
        .lock()
        .unwrap()
        .workers
        .get_mut(&instance.id)
        .unwrap()
        .last_client_at = Some(h.clock.load(Ordering::SeqCst));
    h.fleet.tick().await;
    h.advance(1199);
    h.fleet.tick().await;
    assert_eq!(signals().len(), 3);
    h.advance(1);
    h.fleet.tick().await;
    assert_eq!(&signals()[3..], [(key, FleetWakeKind::ModelIdle)]);
}

#[tokio::test]
async fn stalled_and_failed_boot_wake_only_with_waiting_demand() {
    let h = Harness::new().await;
    let cloud = h.key(CloudKind::Runpod).await;
    cloud.set_offers(vec![cloud.offer("a", "RTX 4090", 24, 0.45)]);
    h.model("m").await;
    h.agentic().await;
    let key = (home(), "m".to_owned());
    let request = serde_json::from_value(serde_json::json!({"model_id":"m"})).unwrap();
    let instance = h.fleet.launch_manual(&home(), request).await.unwrap();
    h.relay.queue("m", 1);
    h.advance(419);
    h.fleet.tick().await;
    h.advance(1);
    h.relay
        .view
        .lock()
        .unwrap()
        .agent_queued
        .insert(key.clone(), 1);
    h.fleet.tick().await;
    assert!(h.relay.wakes.lock().unwrap().is_empty());
    h.relay.view.lock().unwrap().agent_queued.clear();
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(
        *h.relay.wakes.lock().unwrap(),
        [(key.clone(), FleetWakeKind::StalledStart)]
    );
    cloud.set_rental_state(
        instance.cloud_instance_id.as_deref().unwrap(),
        RentalState::Stopped,
    );
    h.fleet.tick().await;
    h.advance(29);
    h.fleet.tick().await;
    assert_eq!(h.relay.wakes.lock().unwrap().len(), 1);
    h.advance(1);
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(
        &h.relay.wakes.lock().unwrap()[1..],
        [(key, FleetWakeKind::RetryReady)]
    );
    assert_eq!(cloud.launches().len(), 1);
    h.relay.queue("m", 0);
    h.fleet.tick().await;
    assert_eq!(h.fleet.pending_agent_wakes(&Scopes::All).await, []);
}

#[tokio::test]
async fn agent_sees_a_spare_after_a_full_timeout_below_the_concurrency_threshold() {
    let h = Harness::new().await;
    let cloud = h.key(CloudKind::Runpod).await;
    cloud.set_offers(vec![
        cloud.offer("a", "RTX 4090", 24, 0.45),
        cloud.offer("b", "RTX 4090", 24, 0.45),
    ]);
    h.agentic().await;
    let mut chat = spec("chat");
    chat.additional_models.push("alias".into());
    chat.scaling.max_instances = 2;
    chat.scaling.scale_up_at_concurrency = Some(3);
    h.fleet.put_model(&home(), chat, true).await.unwrap();
    let mut ids = Vec::new();
    for i in 0..2 {
        let request = serde_json::from_value(serde_json::json!({"model_id":"chat"})).unwrap();
        let instance = h.fleet.launch_manual(&home(), request).await.unwrap();
        h.fleet.bootstrap(&token_of(&cloud, i)).await.unwrap();
        h.relay.connect(&instance.id, 1);
        ids.push(instance.id);
    }
    h.fleet.tick().await; // Both ready.
    h.fleet.tick().await;
    let status = async || h.fleet.get_model(&home(), "chat").await.unwrap().status;
    assert_eq!(
        status().await.scale_down.unwrap().next_at,
        Some(START + 600)
    );

    h.advance(599);
    h.relay.queue("alias", 1);
    h.fleet.tick().await;
    assert!(status().await.scale_down.is_none());
    h.relay.queue("alias", 0);
    h.fleet.tick().await;
    h.advance(599);
    h.relay.connect(&ids[0], 0);
    h.relay.connect(&ids[1], 2);
    h.fleet.tick().await;
    assert_eq!(status().await.scale_down.unwrap().eligible, 0);
    h.advance(1);
    h.fleet.tick().await;
    let observed = status().await;
    assert_eq!(
        observed.instances_ready, 2,
        "the agent chooses when to drain"
    );
    assert_eq!(observed.scale_down.unwrap().eligible, 1);
    h.fleet.tick().await;
    assert_eq!(
        *h.relay.wakes.lock().unwrap(),
        [((home(), "chat".to_owned()), FleetWakeKind::SurplusReady)]
    );
    h.fleet
        .drain_instance(&Scopes::One(home()), &ids[0], None)
        .await
        .unwrap();
    assert!(
        status().await.scale_down.is_none(),
        "immediately forget stale advice"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn agentic_mode_uses_imperative_launch_and_drain_while_enforcing_limits() {
    use modelrelay_protocol::fleet_api::{
        AgenticOrchestratorConfig, LaunchInstanceRequest, OrchestratorMode,
    };

    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    let vast = h.key(CloudKind::Vast).await;
    runpod.set_offers(vec![
        runpod.offer("rp-4090", "RTX 4090", 24, 0.45),
        runpod.offer("rp-3090", "RTX 3090", 24, 0.25),
    ]);
    vast.set_offers(vec![vast.offer("vast-3090", "RTX 3090", 24, 0.20)]);
    h.model("acme/chat").await;

    h.fleet
        .put_settings(
            &home(),
            FleetSettings {
                max_instances: 1,
                max_hourly_usd: 1.0,
                max_instance_hourly_usd: 0.60,
                orchestrator_mode: OrchestratorMode::Agentic,
                agentic: Some(AgenticOrchestratorConfig {
                    model_id: Some("local/orchestrator".to_string()),
                    ..AgenticOrchestratorConfig::default()
                }),
                ..FleetSettings::default()
            },
        )
        .await
        .expect("agentic settings");

    // Demand arrives, but deterministic loop does NOT auto-launch in agentic mode.
    h.relay.queue("acme/chat", 2);
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 0);
    assert_eq!(vast.launches().len(), 0);

    // Agent explicitly chooses RunPod's RTX 4090 offer despite Vast being cheaper.
    let launched = h
        .fleet
        .launch_manual(
            &home(),
            LaunchInstanceRequest {
                autoscale: false,
                model_id: "acme/chat".to_string(),
                cloud: Some(CloudKind::Runpod),
                gpu_models: None,
                max_hourly_usd: Some(0.50),
                offer_id: Some("rp-4090".to_string()),
                reason: Some("on-demand burst requires fast 4090".to_string()),
                hedge_for: None,
                replaces: None,
                reuse_standby: true,
            },
        )
        .await
        .expect("manual launch succeeds");
    assert_eq!(launched.cloud, Some(CloudKind::Runpod));
    assert_eq!(launched.gpu.as_deref(), Some("RTX 4090"));
    assert_eq!(runpod.launches().len(), 1);
    assert_eq!(runpod.launches()[0].0.id, "rp-4090");

    // Second launch is refused by the server-side max_instances guardrail.
    let over_limit = h
        .fleet
        .launch_manual(
            &home(),
            LaunchInstanceRequest {
                autoscale: false,
                model_id: "acme/chat".to_string(),
                cloud: None,
                gpu_models: None,
                max_hourly_usd: None,
                offer_id: None,
                reason: Some("second instance".to_string()),
                hedge_for: None,
                replaces: None,
                reuse_standby: true,
            },
        )
        .await
        .expect_err("instance limit must be enforced");
    assert!(over_limit.to_string().contains("instance limit"));

    // Bring instance to Ready (stage 2 bootstrap -> Booting, then worker connects -> Ready)
    // and verify it is NOT auto-drained after idle timeout.
    let token = token_of(&runpod, 0);
    h.fleet.bootstrap(&token).await.expect("stage 2 bootstrap");
    h.relay.queue("acme/chat", 0);
    h.relay.connect(&launched.id, 0);
    h.fleet.tick().await;
    let ready = h
        .fleet
        .get_instance(&Scopes::One(home()), &launched.id)
        .await
        .expect("instance view");
    assert_eq!(ready.state, InstanceState::Ready);

    h.advance(3600);
    h.fleet.tick().await;
    assert_eq!(
        h.fleet
            .get_instance(&Scopes::One(home()), &launched.id)
            .await
            .unwrap()
            .state,
        InstanceState::Ready
    );

    // Agent explicitly drains the instance when the wave finishes.
    let draining = h
        .fleet
        .drain_instance(
            &Scopes::One(home()),
            &launched.id,
            Some("wave complete, queue quiet"),
        )
        .await
        .expect("drain succeeds");
    assert_eq!(draining.state, InstanceState::Draining);
    assert_eq!(
        draining.end_reason.as_deref(),
        Some("wave complete, queue quiet")
    );

    // Next safety tick sees 0 in-flight requests and terminates it on the cloud.
    h.fleet.tick().await;
    let ended = h
        .fleet
        .get_instance(&Scopes::One(home()), &launched.id)
        .await
        .expect("ended instance");
    assert!(matches!(
        ended.state,
        InstanceState::Terminating | InstanceState::Terminated
    ));
}

fn script_var(script: &str, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    script.lines().find_map(|line| {
        let val = line.strip_prefix(&prefix)?;
        let unquoted = val
            .strip_prefix('\'')
            .and_then(|rest| rest.strip_suffix('\''))
            .unwrap_or(val);
        Some(unquoted.to_string())
    })
}

fn sglang_spec(id: &str) -> VirtualModelSpec {
    serde_json::from_value(serde_json::json!({
        "model_id": id,
        "type": "sglang",
        "source": "org/sglang-model",
    }))
    .expect("sglang spec")
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn multi_model_warm_standby_repurpose_rotates_tokens_and_splits_spend() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("rp-4090", "RTX 4090", 24, 0.36)]);
    h.fleet
        .put_settings(
            &home(),
            FleetSettings {
                max_instances: 1,
                reuse_instances: true,
                warm_spare_max_instances: 1,
                warm_spare_ttl_secs: 600,
                ..FleetSettings::default()
            },
        )
        .await
        .expect("settings");

    let mut spec_a = spec("acme/a");
    spec_a.source = "org/model-a".to_string();
    let mut spec_b = spec("acme/b");
    spec_b.source = "org/model-b".to_string();
    h.fleet.put_model(&home(), spec_a, true).await.expect("a");
    h.fleet.put_model(&home(), spec_b, true).await.expect("b");

    // 1. Model A boots on a new RunPod GPU.
    h.relay.queue("acme/a", 1);
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 1);
    let inst_id = h.only_instance().await.id;
    let boot_token = token_of(&runpod, 0);
    let stage2_a = h.fleet.bootstrap(&boot_token).await.expect("stage 2 A");
    let worker_token_a = script_var(&stage2_a, "MR_WORKER_TOKEN").expect("worker token A");
    assert_eq!(script_var(&stage2_a, "MR_GENERATION").as_deref(), Some("1"));
    assert_eq!(worker_token_a, boot_token);
    assert!(h.fleet.authorize_instance(&boot_token).await);
    assert_eq!(
        h.fleet
            .authorize_worker(&worker_token_a)
            .await
            .expect("grant A")
            .model_id,
        "acme/a"
    );

    h.relay.connect(&inst_id, 0);
    h.relay.queue("acme/a", 0);
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Ready);

    // 2. Serve Model A for 10m + idle past idle_timeout -> transitions to Standby (NOT terminated!).
    h.advance(605);
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Draining);
    h.fleet.tick().await;
    let standby = h.only_instance().await;
    assert_eq!(standby.state, InstanceState::Standby);
    assert_eq!(standby.model_id, "");
    assert_eq!(standby.last_model_id.as_deref(), Some("acme/a"));
    assert!(
        runpod.ended().is_empty(),
        "GPU must stay rented as warm spare"
    );
    assert!(
        h.relay
            .disconnected
            .lock()
            .expect("lock")
            .contains(&inst_id),
        "entering Standby disconnects the previous worker"
    );
    assert!(
        h.fleet.authorize_worker(&worker_token_a).await.is_none(),
        "previous model worker token must be revoked on Standby"
    );

    // Stale generation-1 supervisor gets "reload" directive and fetches standby script.
    let mut r1 = report("ready");
    r1.generation = Some(1);
    assert_eq!(
        h.fleet.report(&boot_token, r1).await,
        Some(ReportDirective::Reload)
    );
    let standby_script = h
        .fleet
        .bootstrap(&boot_token)
        .await
        .expect("standby script");
    assert_eq!(
        script_var(&standby_script, "MR_GENERATION").as_deref(),
        Some("2")
    );
    assert!(standby_script.contains("stage 2 (warm standby)"));
    let mut r2 = report("standby");
    r2.generation = Some(2);
    assert_eq!(
        h.fleet.report(&boot_token, r2).await,
        Some(ReportDirective::Ok)
    );

    // Wait 120s in warm standby so warm_spare spend bucket accrues measurable spend.
    h.advance(120);

    // 3. Demand arrives on Model B -> claims warm spare InPlace even at max_instances == 1!
    h.relay.queue("acme/b", 1);
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 1, "no second cloud rental");
    assert_eq!(runpod.ended(), Vec::<String>::new());
    assert!(
        runpod.reimages().is_empty(),
        "same vLLM image -> InPlace reload"
    );

    let repurposed = h.only_instance().await;
    assert_eq!(repurposed.id, inst_id);
    assert_eq!(repurposed.state, InstanceState::Booting);
    assert_eq!(repurposed.model_id, "acme/b");
    assert_eq!(repurposed.repurposes, 1);

    // Standby supervisor reporting generation 2 receives Reload and fetches Model B stage-2.
    let mut r2_stale = report("standby");
    r2_stale.generation = Some(2);
    assert_eq!(
        h.fleet.report(&boot_token, r2_stale).await,
        Some(ReportDirective::Reload)
    );
    let stage2_b = h.fleet.bootstrap(&boot_token).await.expect("stage 2 B");
    assert_eq!(script_var(&stage2_b, "MR_GENERATION").as_deref(), Some("3"));
    assert!(stage2_b.contains("org/model-b"));
    let worker_token_b = script_var(&stage2_b, "MR_WORKER_TOKEN").expect("worker token B");
    assert_ne!(worker_token_b, worker_token_a);
    assert!(h.fleet.authorize_worker(&worker_token_a).await.is_none());
    assert_eq!(
        h.fleet
            .authorize_worker(&worker_token_b)
            .await
            .expect("grant B")
            .model_id,
        "acme/b"
    );
    assert!(
        h.fleet.authorize_instance(&boot_token).await,
        "boot token still authenticates worker binary fetch"
    );

    // Model B becomes Ready and serves for 300s.
    h.relay.connect(&inst_id, 0);
    h.relay.queue("acme/b", 0);
    h.fleet.tick().await;
    h.advance(300);
    h.fleet.tick().await;

    let ready_b = h.only_instance().await;
    assert_eq!(ready_b.state, InstanceState::Ready);
    assert!(ready_b.cached_models.contains(&"acme/a".to_string()));
    assert!(ready_b.cached_models.contains(&"acme/b".to_string()));

    // 4. Spend is split accurately across acme/a, warm_spare, and acme/b!
    let spend = h.fleet.spend(&Scopes::All).await;
    let bucket = |k: &str| {
        spend
            .by_model
            .iter()
            .find(|b| b.key == k)
            .map_or(0.0, |b| b.usd)
    };
    let a_usd = bucket("acme/a");
    let spare_usd = bucket("warm_spare");
    let b_usd = bucket("acme/b");
    assert!(a_usd > 0.05, "acme/a spend: {a_usd}");
    assert!(spare_usd > 0.01, "warm_spare spend: {spare_usd}");
    assert!(b_usd > 0.02, "acme/b spend: {b_usd}");
    assert!(
        ((a_usd + spare_usd + b_usd) - spend.total_usd).abs() < 1e-6,
        "partition must sum to total spend: {a_usd} + {spare_usd} + {b_usd} != {}",
        spend.total_usd
    );
}

#[tokio::test]
async fn cross_runtime_reimage_repurposes_without_ending_and_recovers_on_failure() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("rp-4090", "RTX 4090", 24, 0.40)]);
    h.fleet
        .put_settings(
            &home(),
            FleetSettings {
                max_instances: 1,
                reuse_instances: true,
                warm_spare_max_instances: 1,
                warm_spare_ttl_secs: 600,
                ..FleetSettings::default()
            },
        )
        .await
        .expect("settings");

    h.fleet
        .put_model(&home(), spec("acme/vllm"), true)
        .await
        .expect("vllm");
    h.fleet
        .put_model(&home(), sglang_spec("acme/sglang"), true)
        .await
        .expect("sglang");

    // Boot vLLM and park it in Standby.
    h.relay.queue("acme/vllm", 1);
    h.fleet.tick().await;
    let inst_id = h.only_instance().await.id;
    let boot_token = token_of(&runpod, 0);
    h.fleet.bootstrap(&boot_token).await.expect("stage 2");
    h.relay.connect(&inst_id, 0);
    h.relay.queue("acme/vllm", 0);
    h.fleet.tick().await;
    h.advance(605);
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Standby);

    // Inject a transient reimage error first -> instance must recover cleanly back to Standby.
    runpod.push_reimage(Err(CloudError::Api {
        status: 503,
        detail: "temporary runpod hiccup".to_string(),
    }));
    h.relay.queue("acme/sglang", 1);
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 1);
    assert_eq!(runpod.ended(), Vec::<String>::new());
    assert_eq!(
        h.only_instance().await.state,
        InstanceState::Standby,
        "failed reimage must roll back to Standby without terminating rental"
    );

    // Next tick succeeds via cloud.reimage() with SGLang's container image.
    h.advance(5);
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 1);
    assert_eq!(runpod.ended(), Vec::<String>::new());
    let reimages = runpod.reimages();
    assert_eq!(reimages.len(), 2);
    assert_eq!(reimages[1].1.image, "lmsysorg/sglang:latest");

    let sgl = h.only_instance().await;
    assert_eq!(sgl.state, InstanceState::Provisioning);
    assert_eq!(sgl.model_id, "acme/sglang");
    assert_eq!(sgl.repurposes, 1);
    assert!(
        sgl.cached_models.contains(&"acme/vllm".to_string()),
        "RunPod persistent volume preserves cached weights across reimage"
    );

    // Container comes up with new image, fetches SGLang stage-2, and serves.
    let sgl_stage2 = h.fleet.bootstrap(&boot_token).await.expect("sgl stage 2");
    assert!(sgl_stage2.contains("sglang.launch_server"));
    h.relay.connect(&inst_id, 0);
    h.relay.queue("acme/sglang", 0);
    h.fleet.tick().await;
    assert_eq!(h.only_instance().await.state, InstanceState::Ready);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn dynamic_load_shift_reallocates_gpus_across_models_under_max_instances() {
    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("rp-4090", "RTX 4090", 24, 0.40)]);
    h.fleet
        .put_settings(
            &home(),
            FleetSettings {
                max_instances: 2,
                reuse_instances: true,
                warm_spare_max_instances: 1,
                warm_spare_ttl_secs: 300,
                ..FleetSettings::default()
            },
        )
        .await
        .expect("settings");

    let mut a = spec("acme/a");
    a.scaling.max_instances = 2;
    a.scaling.max_concurrency = Some(4);
    let mut b = spec("acme/b");
    b.scaling.max_instances = 2;
    b.scaling.max_concurrency = Some(4);
    h.fleet.put_model(&home(), a, true).await.expect("a");
    h.fleet.put_model(&home(), b, true).await.expect("b");

    // 1. Heavy load on Model A launches 2 GPUs (1 per tick).
    h.relay.queue("acme/a", 8);
    h.fleet.tick().await;
    h.fleet.tick().await;
    assert_eq!(runpod.launches().len(), 2);
    let ids: Vec<String> = h.instances().await.into_iter().map(|i| i.id).collect();
    for (idx, id) in ids.iter().enumerate() {
        let tok = token_of(&runpod, idx);
        h.fleet.bootstrap(&tok).await.expect("stage 2");
        h.relay.connect(id, 4);
    }
    h.relay.queue("acme/a", 4);
    h.fleet.tick().await;
    assert!(
        h.instances()
            .await
            .iter()
            .all(|i| i.state == InstanceState::Ready && i.model_id == "acme/a")
    );

    // 2. Advance past REBALANCE_HOLD_SECS; demand surges on Model B while A stays busy.
    h.advance(150);
    h.relay.queue("acme/b", 8);
    h.fleet.tick().await;
    let after_shift = h.instances().await;
    let draining_for_b: Vec<&InstanceView> = after_shift
        .iter()
        .filter(|i| {
            i.state == InstanceState::Draining && i.reassign_to.as_deref() == Some("acme/b")
        })
        .collect();
    assert_eq!(
        draining_for_b.len(),
        1,
        "1 of 2 GPUs should shift to B: {after_shift:?}"
    );
    let shifted_id = draining_for_b[0].id.clone();

    // In-flight requests on shifted GPU finish -> transitions to Booting for acme/b!
    h.relay.connect(&shifted_id, 0);
    h.fleet.tick().await;
    let shifted = h
        .fleet
        .get_instance(&Scopes::One(home()), &shifted_id)
        .await
        .expect("shifted");
    assert_eq!(shifted.state, InstanceState::Booting);
    assert_eq!(shifted.model_id, "acme/b");
    assert_eq!(runpod.launches().len(), 2, "zero extra rentals");
    assert!(runpod.ended().is_empty(), "zero terminations");

    // Shifted GPU becomes ready for B.
    let tok_idx = ids.iter().position(|id| id == &shifted_id).expect("idx");
    h.fleet
        .bootstrap(&token_of(&runpod, tok_idx))
        .await
        .expect("stage 2 b");
    h.relay.connect(&shifted_id, 4);
    h.fleet.tick().await;

    // 3. Model A goes quiet while B still has heavy queue -> second GPU also shifts to B!
    let other_id = ids.iter().find(|id| *id != &shifted_id).unwrap().clone();
    h.relay.queue("acme/a", 0);
    h.relay.connect(&other_id, 0);
    h.fleet.tick().await; // records surplus_since on A
    h.advance(40); // past SURPLUS_REALLOC_GRACE_SECS
    h.fleet.tick().await; // drains other_id for B
    h.fleet.tick().await; // in_flight == 0 -> repurposes other_id for B
    let final_other = h
        .fleet
        .get_instance(&Scopes::One(home()), &other_id)
        .await
        .expect("other");
    assert_eq!(final_other.model_id, "acme/b");
    assert_eq!(final_other.state, InstanceState::Booting);
    assert_eq!(runpod.launches().len(), 2);
    assert_eq!(runpod.ended(), Vec::<String>::new());
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn manual_standby_reallocate_and_launch_reuse_standby_api() {
    use modelrelay_protocol::fleet_api::{
        LaunchInstanceRequest, OrchestratorMode, ReallocateInstanceRequest,
    };

    let h = Harness::new().await;
    let runpod = h.key(CloudKind::Runpod).await;
    runpod.set_offers(vec![runpod.offer("rp-4090", "RTX 4090", 24, 0.40)]);
    h.fleet
        .put_settings(
            &home(),
            FleetSettings {
                max_instances: 2,
                orchestrator_mode: OrchestratorMode::Agentic,
                ..FleetSettings::default()
            },
        )
        .await
        .expect("settings");
    h.model("acme/a").await;
    h.model("acme/b").await;

    let inst = h
        .fleet
        .launch_manual(
            &home(),
            LaunchInstanceRequest {
                autoscale: false,
                model_id: "acme/a".to_string(),
                cloud: None,
                gpu_models: None,
                max_hourly_usd: None,
                offer_id: None,
                reason: Some("initial".to_string()),
                hedge_for: None,
                replaces: None,
                reuse_standby: true,
            },
        )
        .await
        .expect("launch");
    let tok = token_of(&runpod, 0);
    h.fleet.bootstrap(&tok).await.expect("stage 2");
    h.relay.connect(&inst.id, 0);
    h.fleet.tick().await;

    // Park in Standby immediately (in_flight == 0).
    let parked = h
        .fleet
        .park_instance_standby(&Scopes::One(home()), &inst.id, Some("parked manually"))
        .await
        .expect("park standby");
    assert_eq!(parked.state, InstanceState::Standby);
    assert_eq!(parked.model_id, "");

    // Manual launch with reuse_standby: true claims the standby spare!
    let claimed = h
        .fleet
        .launch_manual(
            &home(),
            LaunchInstanceRequest {
                autoscale: false,
                model_id: "acme/b".to_string(),
                cloud: None,
                gpu_models: None,
                max_hourly_usd: None,
                offer_id: None,
                reason: Some("claim warm spare".to_string()),
                hedge_for: None,
                replaces: None,
                reuse_standby: true,
            },
        )
        .await
        .expect("claim");
    assert_eq!(claimed.id, inst.id);
    assert_eq!(claimed.model_id, "acme/b");
    assert_eq!(claimed.repurposes, 1);
    assert_eq!(runpod.launches().len(), 1);

    // Explicit manual reallocate back to acme/a while in-flight -> gracefully drains first.
    h.fleet.bootstrap(&tok).await.expect("stage 2 b");
    h.relay.connect(&inst.id, 2);
    h.fleet.tick().await;
    let draining = h
        .fleet
        .reallocate_instance(
            &Scopes::One(home()),
            &inst.id,
            ReallocateInstanceRequest {
                autoscale: false,
                model_id: "acme/a".to_string(),
                allow_reimage: true,
                reason: Some("shift back".to_string()),
            },
        )
        .await
        .expect("reallocate draining");
    assert_eq!(draining.state, InstanceState::Draining);
    assert_eq!(draining.reassign_to.as_deref(), Some("acme/a"));

    // Once requests finish, safety tick repurposes it to acme/a.
    h.relay.connect(&inst.id, 0);
    h.fleet.tick().await;
    let switched = h
        .fleet
        .get_instance(&Scopes::One(home()), &inst.id)
        .await
        .expect("switched");
    assert_eq!(switched.model_id, "acme/a");
    assert_eq!(switched.state, InstanceState::Booting);
    assert_eq!(switched.repurposes, 2);

    // Park again, then launch with reuse_standby: false -> cold launches a second GPU!
    h.fleet.bootstrap(&tok).await.expect("stage 2 a");
    h.relay.connect(&inst.id, 0);
    h.fleet.tick().await;
    h.fleet
        .park_instance_standby(&Scopes::One(home()), &inst.id, None)
        .await
        .expect("park 2");
    let fresh = h
        .fleet
        .launch_manual(
            &home(),
            LaunchInstanceRequest {
                autoscale: false,
                model_id: "acme/b".to_string(),
                cloud: None,
                gpu_models: None,
                max_hourly_usd: None,
                offer_id: None,
                reason: Some("force fresh box".to_string()),
                hedge_for: None,
                replaces: None,
                reuse_standby: false,
            },
        )
        .await
        .expect("fresh launch");
    assert_ne!(fresh.id, inst.id);
    assert_eq!(runpod.launches().len(), 2);
}
