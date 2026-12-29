//! The fleet: a loop that keeps rented GPUs matched to demand.
//!
//! Each tick observes (the relay's queue and workers, the clouds' listings),
//! orients (merges what it saw into its records), decides ([`planner::plan`],
//! a pure function), and acts (rents, drains, ends). Everything a cloud can
//! do behind the fleet's back shows up as an observation on a later tick, so
//! no step has to succeed for the loop to stay correct: it only has to be
//! tried again.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::future::{FutureExt, join_all};
use modelrelay_protocol::fleet_api::{
    CloudKind, CredentialCheck, CredentialProvider, FleetSettings, InstanceState, InstanceView,
    ResourceConstraints,
};
use modelrelay_protocol::workload_api::FleetWakeKind;
use serde_json::Value;
use tokio::sync::{Mutex, Notify};

use crate::bootstrap::{self, BootSpec, StandbySpec};
use crate::cloud::rank::{rank, rank_hedge};
use crate::cloud::{
    Cloud, CloudConnector, CloudError, CloudSecret, Launch, Need, OPTIONAL_QUOTE_WAIT, Offer,
    RENT_ATTEMPTS, RankCandidates, Rental, RentalState, StockKey, caps_of, rents_hosts,
};
use crate::diagnose::LOG_TAIL_CHARS;
use crate::driver;
use crate::hosts;
use crate::placement::{HedgeHistory, StartupHistory, StartupProfile};
use crate::planner::{self, Action, Outlook, PlannerConfig, World};
use crate::reuse::{self, ReuseMode};
use crate::runtime::{self, fingerprint};
use crate::secrets::{SecretBox, random_hex, sha256_hex};
use crate::spend::spent_today;
use crate::state::{
    AssignmentSpan, CredentialRecord, DrainTarget, EventRecord, ImageRequest, InstanceRecord,
    ModelKey, ModelNote, ModelRecord, RemoteView, Scope, SettingsRecord, WarmLeaseRecord,
    WorkerLoad, scoped_key,
};
use crate::store::{FleetStore, RecordKind, StoreError, StoredRecord};

/// How long one read-only cloud call may take.
const CLOUD_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a rental call may take. Some clouds poll before they answer.
const RENT_TIMEOUT: Duration = Duration::from_secs(180);
/// Lines of history kept.
const MAX_EVENTS: usize = 2000;
/// Ended instances kept as history.
const MAX_HISTORY: usize = 3000;
/// How long an offer that was just taken by someone else is skipped.
const OFFER_COOLDOWN_SECS: u64 = 600;
/// Rentals in a row that a cloud may fail to start for a model before the
/// cloud is set aside for it.
const CLOUD_STRIKES: u32 = 2;
/// How long a cloud stays set aside for a model it keeps failing to start.
const CLOUD_SET_ASIDE_SECS: u64 = 1800;
/// How long a cloud is skipped after it refuses the fleet's key.
const AUTH_COOLDOWN_SECS: u64 = 600;
/// How long a cloud is skipped after any other error.
const ERROR_COOLDOWN_SECS: u64 = 60;
/// How long a rental that has ended may linger in a listing before it
/// counts as a stray.
const STRAY_GRACE_SECS: u64 = 180;

/// The part of a listing a provider refused before accepting a rental.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum OfferMiss {
    Listing,
    Count(u32),
    Ask(u64),
    PartialNode { refused_as_whole: Option<u32> },
}

impl OfferMiss {
    fn excludes(self, offer: &Offer) -> bool {
        match self {
            Self::Listing => true,
            Self::Count(count) => offer.gpu_count == count,
            Self::Ask(bits) => offer.ask.unwrap_or(offer.hourly_usd).to_bits() == bits,
            Self::PartialNode { refused_as_whole } => {
                offer.host_gpu_count != Some(offer.gpu_count)
                    || refused_as_whole == Some(offer.gpu_count)
            }
        }
    }
}

type StockCooldowns = HashMap<StockKey, HashMap<OfferMiss, u64>>;

/// Apply the rent endpoint's newer rate only to a fresh listing that still carries
/// the exact refused ask. A changed catalog price takes precedence.
fn update_stale_ask(candidate: &mut Offer, refused: &Offer, live_rate: f64) {
    if candidate.cloud == refused.cloud
        && candidate.id == refused.id
        && candidate.ask == refused.ask
        && refused.ask.is_some_and(|old| live_rate > old)
    {
        candidate.ask = Some(live_rate);
        candidate.hourly_usd = live_rate * f64::from(candidate.gpu_count);
    }
}

/// Look for stock that appeared after an affordable quote was taken.
/// All working markets share one read deadline and the replacement price ceilings.
async fn replacement_quotes(
    clients: &HashMap<CloudKind, Arc<dyn Cloud>>,
    need: &Need,
    gpu_models: &[String],
    affordable: &RankCandidates<'_>,
    refused_at: tokio::time::Instant,
    deadline: tokio::time::Instant,
) -> Vec<Offer> {
    let batches = join_all(clients.iter().map(|(&cloud, client)| async move {
        client.discard_offer_reads_before(refused_at);
        match client
            .launch_offers(need, gpu_models, deadline, affordable)
            .await
        {
            Ok(mut offers) => {
                offers.retain(|o| o.cloud == cloud);
                offers
            }
            Err(error) => {
                tracing::debug!(%cloud, %error, "replacement quote lookup failed");
                Vec::new()
            }
        }
    }))
    .await;
    affordable(batches.into_iter().flatten().collect()).await
}

/// How the fleet is set up.
#[derive(Debug, Clone)]
pub struct FleetConfig {
    /// The URL instances use to reach this relay. Without one nothing is rented.
    pub public_url: Option<String>,
    /// True when the store forgets everything on a restart. Nothing is
    /// rented then: a restart would lose track of machines that keep billing.
    pub ephemeral: bool,
    /// Where instances download `modelrelay-worker`, in order of preference.
    pub worker_urls: Vec<String>,
    /// The longest the loop sleeps between ticks.
    pub tick: Duration,
    /// Seconds between listings of a cloud that has live instances.
    pub listing_secs: u64,
    /// Seconds between sweeps of a cloud for rentals the fleet lost track of.
    pub sweep_secs: u64,
    /// Seconds an instance waits without reaching the relay before it ends itself.
    pub deadman_secs: u64,
    /// The planner's patience.
    pub planner: PlannerConfig,
    /// Hugging Face's base URL, for checking tokens.
    pub hf_url: String,
}

impl Default for FleetConfig {
    fn default() -> Self {
        Self {
            public_url: None,
            ephemeral: false,
            worker_urls: DEFAULT_WORKER_URLS.map(str::to_string).to_vec(),
            tick: Duration::from_secs(5),
            listing_secs: 30,
            sweep_secs: 600,
            deadman_secs: 1800,
            planner: PlannerConfig::default(),
            hf_url: "https://huggingface.co".to_string(),
        }
    }
}

/// The key prefix of the stored markers for retired scopes.
pub(crate) const RETIRED_PREFIX: &str = "retired:";

/// What every join token starts with. A join token is the one secret an
/// instance holds: it fetches the boot script, reports progress, and
/// connects the instance's worker.
pub const JOIN_TOKEN_PREFIX: &str = "mrj_";

/// The released worker binaries instances download when their image has no
/// `modelrelay-worker`, in order of preference. The statically linked build
/// comes first because it runs in any Linux image, where the other needs a
/// recent glibc; and the relay's own release comes before the latest one, so
/// a worker matches its relay whatever "latest" points at. An instance takes
/// the first one that runs.
pub const DEFAULT_WORKER_URLS: [&str; 4] = [
    concat!(
        "https://github.com/ericflo/modelrelay/releases/download/v",
        env!("CARGO_PKG_VERSION"),
        "/modelrelay-worker-linux-amd64-musl"
    ),
    "https://github.com/ericflo/modelrelay/releases/latest/download/modelrelay-worker-linux-amd64-musl",
    concat!(
        "https://github.com/ericflo/modelrelay/releases/download/v",
        env!("CARGO_PKG_VERSION"),
        "/modelrelay-worker-linux-amd64"
    ),
    "https://github.com/ericflo/modelrelay/releases/latest/download/modelrelay-worker-linux-amd64",
];

/// What the fleet sees of the relay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayView {
    /// Requests waiting in the queue for each virtual model.
    pub queued: HashMap<ModelKey, u32>,
    /// Connected managed workers, by instance ID.
    pub workers: HashMap<String, WorkerLoad>,
    /// Subset of the queue attributable to the orchestrator itself.
    pub agent_queued: HashMap<ModelKey, u32>,
}

/// How the relay should treat requests for one virtual model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// The scope the model belongs to.
    pub owner: Scope,
    /// The model ID.
    pub model_id: String,
    /// How long a request may wait in the queue for an instance to boot.
    pub queue_timeout_secs: u64,
    /// Total demand that should wake the fleet on dispatch. Only the primary
    /// route carries the threshold shared by all IDs the model serves.
    pub wake_at_demand: Option<u32>,
    /// When set, refuse requests at once with this reason unless a worker
    /// is already serving the model.
    pub block: Option<String>,
    /// Whether to show the model in the relay's model list.
    pub listed: bool,
    /// Whether an instance is rented or booting for it: one on its way that
    /// does not serve yet.
    pub starting: bool,
    /// What the list says of it.
    pub listing: Listing,
}

/// What the relay's model list says of a virtual model, whether or not an
/// instance is serving it: a client sets itself up from the list, and most
/// often reads it while the model is cold.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// The fields its owner set. Listed over the same field from anywhere
    /// else.
    pub set: serde_json::Map<String, Value>,
    /// What its server said of it the last time one ran as the model is
    /// configured now. Listed while no worker serving it says for itself.
    pub last: Option<serde_json::Map<String, Value>>,
    /// The context length it is configured with, in tokens. Listed when
    /// nothing above gives one.
    pub context_length: Option<u32>,
}

/// The relay, as the fleet needs it. The server implements this over its core.
#[async_trait]
pub trait Relay: Send + Sync {
    /// What is waiting and who is connected.
    async fn observe(&self) -> RelayView;
    /// A fleet decision became due between requests.
    async fn wake_agent(&self, _key: ModelKey, _kind: FleetWakeKind) {}
    /// Time left on the earliest unexpired queued request for this model.
    async fn remaining_wait(&self, _key: &ModelKey) -> Option<Duration> {
        None
    }
    /// Replaces the set of virtual models the relay holds requests for.
    async fn publish(&self, routes: Vec<Route>);
    /// Stops new requests going to an instance's worker; those in flight finish.
    async fn drain(&self, instance_id: &str, timeout: Duration);
    /// Drops an instance's worker now.
    async fn disconnect(&self, instance_id: &str);
}

/// What a join token lets a connecting worker do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerGrant {
    /// The instance the worker runs on.
    pub instance_id: String,
    /// The scope it serves.
    pub owner: Scope,
    /// The primary virtual model ID.
    pub model_id: String,
    /// Every model ID this instance is authorized to serve (always starts with
    /// `model_id`, followed by any `additional_models` and `lora_modules` keys).
    pub served_models: Vec<String>,
}

/// What the relay tells an instance in reply to a progress report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportDirective {
    /// Keep running the current assignment generation.
    Ok,
    /// Stop the current model server and worker, preserve disk caches, and
    /// fetch the updated stage-2 script for a new model or warm standby.
    Reload,
    /// End the cloud rental and exit.
    Terminate,
}

impl ReportDirective {
    /// Wire text returned in the body of `POST /v1/fleet/report`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Reload => "reload",
            Self::Terminate => "terminate",
        }
    }
}

/// An instance's report on itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// The step it is on.
    pub phase: String,
    /// Detail for the step.
    pub detail: String,
    /// The end of its log.
    pub log: String,
    /// The cloud's ID for the rental, as seen from inside.
    pub cloud_id: String,
    /// Assignment generation the container's stage-2 supervisor is running.
    pub generation: Option<u64>,
    /// CUDA driver major version observed on the machine.
    pub cuda_major: Option<u32>,
    /// Full `"major.minor"` CUDA driver version observed on the machine.
    pub cuda_version: Option<String>,
    /// Per-GPU VRAM in GB observed on the machine.
    pub vram_gb: Option<u32>,
    /// Number of GPUs observed on the machine.
    pub gpu_count: Option<u32>,
}

/// A change to write through to the store.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Write {
    Put(RecordKind, String, Value),
    Delete(RecordKind, String),
}

/// The fleet's memory. Guarded by one lock, never held across a cloud call.
#[derive(Debug, Default)]
pub(crate) struct Inner {
    pub(crate) fleet_id: String,
    /// Scopes closed for good, whose keys and limits are deleted once the
    /// last thing rented with them has ended.
    pub(crate) retired: BTreeSet<String>,
    pub(crate) models: BTreeMap<ModelKey, ModelRecord>,
    pub(crate) credentials: BTreeMap<(Scope, CredentialProvider), CredentialRecord>,
    pub(crate) settings: HashMap<Scope, FleetSettings>,
    pub(crate) instances: BTreeMap<String, InstanceRecord>,
    pub(crate) leases: BTreeMap<(Scope, String), WarmLeaseRecord>,
    pub(crate) tokens: HashMap<String, String>,
    pub(crate) worker_tokens: HashMap<String, String>,
    pub(crate) events: VecDeque<EventRecord>,
    pub(crate) next_event_id: u64,
    pub(crate) notes: HashMap<ModelKey, ModelNote>,
    pub(crate) outlooks: HashMap<ModelKey, Outlook>,
    pub(crate) queued: HashMap<ModelKey, u32>,
    stock_cooldowns: HashMap<Scope, StockCooldowns>,
    pub(crate) cloud_cooldowns: HashMap<(Scope, CloudKind), u64>,
    /// Per model and cloud: rentals in a row that ended before the instance
    /// ever called home, and the time until which the cloud is set aside.
    pub(crate) cloud_strikes: HashMap<(ModelKey, CloudKind), (u32, u64)>,
    pub(crate) listed_at: HashMap<(Scope, CloudKind), u64>,
    pub(crate) list_failed_at: HashMap<(Scope, CloudKind), u64>,
    pub(crate) started_at: u64,
    pub(crate) pending: Vec<Write>,
}

impl Inner {
    /// Emit an edge once, rearming when the condition clears. A larger
    /// shortfall or another matured replica is a new decision.
    fn record_outlooks(&mut self, outlooks: Vec<Outlook>) -> Vec<(ModelKey, FleetWakeKind)> {
        let mut next = HashMap::with_capacity(outlooks.len());
        let mut wakes = Vec::new();
        let empty = planner::AgentAdvice::default();
        for outlook in outlooks {
            let previous = self
                .outlooks
                .get(&outlook.key)
                .map_or(&empty, |old| &old.agent);
            for kind in outlook.agent.wakes_since(previous) {
                wakes.push((outlook.key.clone(), kind));
            }
            let note = self.notes.entry(outlook.key.clone()).or_default();
            note.scale_up = outlook.status.scale_up;
            note.surplus_since = outlook.surplus_since;
            note.ready_surplus_since
                .clone_from(&outlook.ready_surplus_since);
            next.insert(outlook.key.clone(), outlook);
        }
        self.outlooks = next;
        wakes
    }

    /// Takes in one stored record. A record that is not filed under the
    /// account it names is saved again where it belongs, and its old kind
    /// and key are returned for the caller to delete.
    fn read_record(&mut self, record: StoredRecord) -> Option<(RecordKind, String)> {
        match record.kind {
            RecordKind::Meta => {
                if record.key == "fleet_id"
                    && let Some(id) = record.value.as_str()
                {
                    self.fleet_id = id.to_string();
                } else if let Some(owner) = record.key.strip_prefix(RETIRED_PREFIX) {
                    self.retired.insert(owner.to_string());
                }
            }
            RecordKind::Model => {
                let model = serde_json::from_value::<ModelRecord>(record.value).ok()?;
                let key = model.key();
                let misplaced = record.key != scoped_key(&key.0, &key.1);
                if misplaced {
                    self.save_model_record(&model);
                }
                self.models.insert(key, model);
                return misplaced.then_some((RecordKind::Model, record.key));
            }
            RecordKind::Credential => {
                let credential = serde_json::from_value::<CredentialRecord>(record.value).ok()?;
                let key = (credential.owner.clone(), credential.provider);
                let misplaced = record.key != scoped_key(&key.0, key.1.as_str());
                self.credentials.insert(key.clone(), credential);
                if misplaced {
                    self.save_credential(&key);
                }
                return misplaced.then_some((RecordKind::Credential, record.key));
            }
            RecordKind::Settings => {
                let settings = serde_json::from_value::<SettingsRecord>(record.value).ok()?;
                let owner = settings.owner.clone();
                let misplaced = record.key != scoped_key(&owner, "");
                self.settings.insert(settings.owner, settings.settings);
                if misplaced {
                    self.save_settings(&owner);
                }
                return misplaced.then_some((RecordKind::Settings, record.key));
            }
            RecordKind::Instance => {
                let instance = serde_json::from_value::<InstanceRecord>(record.value).ok()?;
                self.tokens
                    .insert(instance.token_hash.clone(), instance.id.clone());
                if let Some(worker_hash) = instance.effective_worker_token_hash() {
                    self.worker_tokens
                        .insert(worker_hash.to_string(), instance.id.clone());
                }
                self.instances.insert(instance.id.clone(), instance);
            }
            RecordKind::Event => {
                let event = serde_json::from_value::<EventRecord>(record.value).ok()?;
                self.events.push_back(event);
            }
            RecordKind::Lease => {
                let lease = serde_json::from_value::<WarmLeaseRecord>(record.value).ok()?;
                let key = (lease.owner.clone(), lease.lease_id.clone());
                let misplaced = record.key != scoped_key(&key.0, &key.1);
                if misplaced {
                    self.save_lease_record(&lease);
                }
                self.leases.insert(key, lease);
                return misplaced.then_some((RecordKind::Lease, record.key));
            }
        }
        None
    }

    pub(crate) fn save_model(&mut self, key: &ModelKey) {
        if let Some(record) = self.models.get(key).cloned() {
            self.save_model_record(&record);
        }
    }

    fn save_model_record(&mut self, record: &ModelRecord) {
        if let Ok(value) = serde_json::to_value(record) {
            self.pending.push(Write::Put(
                RecordKind::Model,
                scoped_key(&record.owner, &record.spec.model_id),
                value,
            ));
        }
    }

    pub(crate) fn save_credential(&mut self, key: &(Scope, CredentialProvider)) {
        if let Some(record) = self.credentials.get(key)
            && let Ok(value) = serde_json::to_value(record)
        {
            self.pending.push(Write::Put(
                RecordKind::Credential,
                scoped_key(&key.0, key.1.as_str()),
                value,
            ));
        }
    }

    pub(crate) fn save_settings(&mut self, owner: &Scope) {
        if let Some(settings) = self.settings.get(owner)
            && let Ok(value) = serde_json::to_value(SettingsRecord {
                owner: owner.clone(),
                settings: settings.clone(),
            })
        {
            self.pending.push(Write::Put(
                RecordKind::Settings,
                scoped_key(owner, ""),
                value,
            ));
        }
    }

    pub(crate) fn save_instance(&mut self, id: &str) {
        if let Some(record) = self.instances.get(id)
            && let Ok(value) = serde_json::to_value(record)
        {
            self.pending
                .push(Write::Put(RecordKind::Instance, id.to_string(), value));
        }
    }

    pub(crate) fn save_lease(&mut self, key: &(Scope, String)) {
        if let Some(record) = self.leases.get(key).cloned() {
            self.save_lease_record(&record);
        }
    }

    fn save_lease_record(&mut self, record: &WarmLeaseRecord) {
        if let Ok(value) = serde_json::to_value(record) {
            self.pending.push(Write::Put(
                RecordKind::Lease,
                scoped_key(&record.owner, &record.lease_id),
                value,
            ));
        }
    }

    /// Removes expired warm leases from memory and queues their deletion from
    /// the backing store.
    pub(crate) fn prune_expired_leases(&mut self, now: u64) {
        let expired: Vec<(Scope, String)> = self
            .leases
            .iter()
            .filter(|(_, lease)| lease.expires_at <= now)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            if let Some(lease) = self.leases.remove(&key) {
                self.pending
                    .push(Write::Delete(RecordKind::Lease, scoped_key(&key.0, &key.1)));
                self.event(
                    now,
                    &lease.owner,
                    "lease_expired",
                    lease.models.first().map(String::as_str),
                    None,
                    format!(
                        "warm lease {} expired (models: {})",
                        lease.lease_id,
                        lease.models.join(", ")
                    ),
                );
            }
        }
    }

    /// Effective per-model minimum warm instance counts from active leases.
    pub(crate) fn active_leased_minimums(&self, now: u64) -> HashMap<ModelKey, u32> {
        let mut out: HashMap<ModelKey, u32> = HashMap::new();
        for lease in self.leases.values() {
            if lease.expires_at <= now {
                continue;
            }
            for model_id in &lease.models {
                let key = (lease.owner.clone(), model_id.clone());
                if let Some(model) = self.models.get(&key)
                    && model.spec.enabled
                {
                    let floor = lease.min_instances.min(model.spec.scaling.max_instances);
                    let entry = out.entry(key).or_insert(0);
                    *entry = (*entry).max(floor);
                }
            }
        }
        out
    }

    /// Adds a line of history.
    pub(crate) fn event(
        &mut self,
        now: u64,
        owner: &Scope,
        kind: &str,
        model_id: Option<&str>,
        instance: Option<&InstanceRecord>,
        message: String,
    ) {
        let record = EventRecord {
            id: self.next_event_id,
            at: now,
            owner: owner.clone(),
            kind: kind.to_string(),
            model_id: model_id
                .map(str::to_string)
                .or_else(|| instance.map(|instance| instance.model_id.clone())),
            instance_id: instance.map(|instance| instance.id.clone()),
            cloud: instance.and_then(|instance| instance.cloud),
            message,
        };
        self.next_event_id += 1;
        tracing::info!(
            kind = %record.kind,
            model = record.model_id.as_deref().unwrap_or(""),
            instance = record.instance_id.as_deref().unwrap_or(""),
            "fleet: {}",
            record.message
        );
        if let Ok(value) = serde_json::to_value(&record) {
            self.pending
                .push(Write::Put(RecordKind::Event, event_key(record.id), value));
        }
        self.events.push_back(record);
        while self.events.len() > MAX_EVENTS {
            if let Some(old) = self.events.pop_front() {
                self.pending
                    .push(Write::Delete(RecordKind::Event, event_key(old.id)));
            }
        }
    }

    pub(crate) fn settings_for(&self, owner: &Scope) -> FleetSettings {
        self.settings.get(owner).cloned().unwrap_or_default()
    }

    /// Instances that have not ended.
    pub(crate) fn live(&self) -> impl Iterator<Item = &InstanceRecord> {
        self.instances
            .values()
            .filter(|instance| instance.state != InstanceState::Terminated)
    }

    /// The clouds a scope holds an enabled key for.
    pub(crate) fn usable_clouds(&self, owner: &Scope) -> Vec<CloudKind> {
        self.credentials
            .iter()
            .filter(|((scope, _), record)| scope == owner && record.enabled)
            .filter_map(|((_, provider), _)| provider.cloud())
            .collect()
    }

    /// Records a failed launch or a failed instance against its model, and
    /// pushes back the next try. With `hold` there is no next try until the
    /// model changes: another machine would fail the same way.
    fn note_failure(&mut self, key: &ModelKey, reason: &str, now: u64, hold: bool) {
        let note = self.notes.entry(key.clone()).or_default();
        note.failures += 1;
        note.last_error = Some(reason.to_string());
        if hold {
            note.hold = Some(reason.to_string());
        }
        let backoff = (30_u64 << note.failures.saturating_sub(1).min(5)).min(600);
        note.retry_at = now + backoff;
        // After a few in a row, stop making callers wait on each new try.
        if note.failures >= 3 {
            note.blocked_until = Some(now + backoff);
        }
    }

    /// Says so when the end of an instance sets its host aside: the instance
    /// failed there, or was let go before it ever called home after long
    /// enough to have. The record itself is read off the stored instances
    /// ([`hosts::track`]), so it outlives this process.
    fn note_host(&mut self, instance: &InstanceRecord, now: u64) {
        let Some(host) = instance.offer_key.as_deref() else {
            return;
        };
        let struck =
            (instance.failed && !instance.model_fault) || hosts::was_slow_to_start(instance);
        if !struck || instance.rented_at.is_none() {
            return;
        }
        let workload = hosts::PoolWorkload::from_instance(instance);
        let records = self
            .instances
            .values()
            .filter(|i| i.offer_key.as_deref() == Some(host));
        let Some(record) = hosts::track_for(records, workload.as_ref(), now).remove(host) else {
            return;
        };
        let Some(until) = record.set_aside_until.filter(|until| *until > now) else {
            return;
        };
        let cloud = instance.cloud.map_or("the cloud", CloudKind::title);
        let subject = if instance.cloud.is_some_and(rents_hosts) {
            format!("the host on {cloud}")
        } else {
            format!("this GPU class on {cloud} for this model configuration and rental request")
        };
        let why = if instance.contact_at.is_none() {
            "never called home"
        } else {
            "failed"
        };
        let count = match record.strikes {
            0 | 1 => String::new(),
            strikes => format!(", its {} bad start in a row", hosts::ordinal(strikes)),
        };
        self.event(
            now,
            &instance.owner,
            "host_set_aside",
            None,
            Some(instance),
            format!(
                "instance {} {why}{count}: {subject} is not rented again for {}",
                instance.id,
                hosts::span(until - now),
            ),
        );
    }

    /// Counts a rental that ended before its instance ever called home
    /// against the cloud it was on. A cloud that does this to a model twice
    /// running is set aside for it: its other hosts are likely to do the
    /// same, and each try costs the caller minutes.
    fn strike(&mut self, instance: &InstanceRecord, now: u64) {
        let Some(cloud) = instance.cloud.filter(|_| instance.contact_at.is_none()) else {
            return;
        };
        let strikes = self
            .cloud_strikes
            .entry((instance.model_key(), cloud))
            .or_default();
        strikes.0 += 1;
        if strikes.0 < CLOUD_STRIKES {
            return;
        }
        *strikes = (0, now + CLOUD_SET_ASIDE_SECS);
        self.event(
            now,
            &instance.owner,
            "cloud_set_aside",
            Some(&instance.model_id),
            None,
            format!(
                "{} is tried last for {} for the next {}: {CLOUD_STRIKES} rentals in a row \
                 ended there before starting",
                cloud.title(),
                instance.model_id,
                duration_text(CLOUD_SET_ASIDE_SECS)
            ),
        );
    }

    /// Resolves a primary model ID or any served alias / `LoRA` model ID in
    /// `owner` to the canonical `(owner, primary_model_id)` key.
    pub(crate) fn resolve_model_key(&self, owner: &Scope, model_id: &str) -> Option<ModelKey> {
        let direct = (owner.clone(), model_id.to_string());
        if self.models.contains_key(&direct) {
            return Some(direct);
        }
        self.models
            .iter()
            .find(|((scope, _), record)| {
                scope == owner
                    && (record
                        .spec
                        .additional_models
                        .iter()
                        .any(|alias| alias == model_id)
                        || record.spec.lora_modules.contains_key(model_id))
            })
            .map(|(key, _)| key.clone())
    }

    fn routes(&self, halt: Option<&str>) -> Vec<Route> {
        // Count capacity on the way as well as serving, so the relay only
        // wakes us at the next threshold while a new machine boots.
        let mut capacity = HashMap::<ModelKey, (u32, bool)>::new();
        for instance in self.live() {
            let key = if instance.state.is_capacity() {
                instance.model_key()
            } else if instance.state == InstanceState::Draining
                && let Some(target_model) = instance.reassign_target()
            {
                (instance.owner.clone(), target_model.to_string())
            } else {
                continue;
            };
            let (count, starting) = capacity.entry(key).or_default();
            *count += 1;
            *starting |= instance.state != InstanceState::Ready;
        }
        let mut routes = Vec::with_capacity(self.models.len());
        for model in self.models.values() {
            let key = model.key();
            let block = self
                .outlooks
                .get(&key)
                .and_then(|outlook| outlook.block.clone())
                .or_else(|| {
                    (!model.spec.enabled).then(|| "this virtual model is disabled".to_string())
                })
                .or_else(|| {
                    // Until the first plan covers a new model, only what
                    // is known for certain blocks it.
                    halt.filter(|_| !self.outlooks.contains_key(&key))
                        .map(str::to_string)
                });
            let listing = model.listing();
            let (count, is_starting) = capacity.get(&key).copied().unwrap_or_default();
            let scaling = &model.spec.scaling;
            let wake_at_demand = scaling
                .scale_up_at_concurrency
                .filter(|_| {
                    // Timed models notify the agent on maturity instead of
                    // on every brief crossing of the threshold.
                    scaling.scale_up_sustain_secs == 0
                        && model.spec.enabled
                        && (1..scaling.max_instances).contains(&count)
                        && self.settings.get(&model.owner).is_none_or(|s| s.enabled)
                })
                .map(|at| count.saturating_mul(at));
            for served_id in model.spec.served_models() {
                routes.push(Route {
                    owner: model.owner.clone(),
                    wake_at_demand: wake_at_demand.filter(|_| served_id == model.spec.model_id),
                    model_id: served_id,
                    queue_timeout_secs: model.spec.scaling.cold_start_timeout_secs,
                    block: block.clone(),
                    listed: model.spec.enabled,
                    starting: is_starting,
                    listing: listing.clone(),
                });
            }
        }
        routes
    }
}

pub(crate) fn event_key(id: u64) -> String {
    format!("{id:020}")
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Cloud clients by account, each with a stamp of the credential it was
/// built from.
type ClientCache = HashMap<(Scope, CloudKind), (String, Arc<dyn Cloud>)>;

/// The fleet. Make one with [`Fleet::open`], run it with [`Fleet::run`].
pub struct Fleet {
    pub(crate) config: FleetConfig,
    pub(crate) store: Arc<dyn FleetStore>,
    pub(crate) connector: Arc<dyn CloudConnector>,
    pub(crate) secrets: SecretBox,
    pub(crate) relay: Arc<dyn Relay>,
    pub(crate) state: Mutex<Inner>,
    pub(crate) http: reqwest::Client,
    clients: Mutex<ClientCache>,
    ticking: Mutex<()>,
    waker: Arc<Notify>,
    clock: Clock,
}

impl std::fmt::Debug for Fleet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fleet")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

fn system_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Options for launching one GPU instance for a virtual model.
#[derive(Debug, Clone)]
pub(crate) struct LaunchOptions {
    pub(crate) autoscale: bool,
    pub(crate) price_cap: f64,
    pub(crate) hedge_for: Option<String>,
    pub(crate) replaces: Option<String>,
    pub(crate) cloud: Option<CloudKind>,
    pub(crate) gpu_models: Option<Vec<String>>,
    pub(crate) offer_id: Option<String>,
    pub(crate) reason: Option<String>,
}

impl Fleet {
    /// Rank fresh quotes after excluding failed hosts and the specific stock this
    /// account recently tried to rent. The price sort runs outside the fleet lock.
    pub(crate) async fn rank_offers(
        &self,
        owner: &Scope,
        offers: Vec<Offer>,
        need: &Need,
        constraints: &ResourceConstraints,
        beside: Option<&str>,
        workload: Option<&hosts::PoolWorkload<'_>>,
    ) -> Vec<Offer> {
        let now = self.now();
        let (mut avoid, misses) = {
            let mut inner = self.state.lock().await;
            inner.stock_cooldowns.retain(|_, misses| {
                misses.retain(|_, allocations| {
                    allocations.retain(|_, until| now < *until);
                    !allocations.is_empty()
                });
                !misses.is_empty()
            });
            let hosts = hosts::track_for(inner.instances.values(), workload, now)
                .into_iter()
                .filter(|(_, record)| record.set_aside(now))
                .map(|(host, _)| host)
                .collect::<BTreeSet<_>>();
            (hosts, inner.stock_cooldowns.get(owner).cloned())
        };
        avoid.extend(beside.map(str::to_owned));
        rank(offers, need, &constraints.gpu_models, &|offer| {
            !constraints.allows_region(offer.region.as_deref())
                || (!avoid.is_empty() && avoid.contains(&offer.cooldown_key()))
                || misses
                    .as_ref()
                    .and_then(|keys| keys.get(&offer.stock_key(need)))
                    .is_some_and(|allocations| allocations.keys().any(|miss| miss.excludes(offer)))
        })
    }

    /// Loads the fleet's records from `store`.
    ///
    /// # Errors
    ///
    /// Returns the store's error when the records cannot be read.
    pub async fn open(
        config: FleetConfig,
        store: Arc<dyn FleetStore>,
        connector: Arc<dyn CloudConnector>,
        secrets: SecretBox,
        relay: Arc<dyn Relay>,
    ) -> Result<Arc<Self>, StoreError> {
        Self::open_with_clock(
            config,
            store,
            connector,
            secrets,
            relay,
            Arc::new(system_now),
        )
        .await
    }

    /// Like [`Fleet::open`], with a clock the caller controls. For tests.
    ///
    /// # Errors
    ///
    /// Returns the store's error when the records cannot be read.
    pub async fn open_with_clock(
        config: FleetConfig,
        store: Arc<dyn FleetStore>,
        connector: Arc<dyn CloudConnector>,
        secrets: SecretBox,
        relay: Arc<dyn Relay>,
        clock: Clock,
    ) -> Result<Arc<Self>, StoreError> {
        let mut inner = Inner {
            started_at: clock(),
            ..Inner::default()
        };
        // Records a release before accounts filed under no account. They are
        // read into the account that holds what such a relay had, and filed
        // again under it.
        let mut misfiled: Vec<(RecordKind, String)> = Vec::new();
        for record in store.load().await? {
            misfiled.extend(inner.read_record(record));
        }
        inner.events.make_contiguous().sort_by_key(|event| event.id);
        inner.next_event_id = inner.events.back().map_or(1, |event| event.id + 1);
        for write in std::mem::take(&mut inner.pending) {
            if let Write::Put(kind, key, value) = write {
                store.put(kind, &key, &value).await?;
            }
        }
        for (kind, key) in misfiled {
            store.delete(kind, &key).await?;
        }
        if inner.fleet_id.is_empty() {
            inner.fleet_id = random_hex(4);
            store
                .put(
                    RecordKind::Meta,
                    "fleet_id",
                    &Value::String(inner.fleet_id.clone()),
                )
                .await?;
        }
        let fleet = Arc::new(Self {
            config,
            store,
            connector,
            secrets,
            relay,
            state: Mutex::new(inner),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            clients: Mutex::new(HashMap::new()),
            ticking: Mutex::new(()),
            waker: Arc::new(Notify::new()),
            clock,
        });
        fleet.publish().await;
        Ok(fleet)
    }

    /// Unix seconds now.
    pub(crate) fn now(&self) -> u64 {
        (self.clock)()
    }

    /// A handle that makes the loop tick now instead of at its next interval.
    /// The relay rings it when a request queues or reaches a scale-up threshold.
    #[must_use]
    pub fn waker(&self) -> Arc<Notify> {
        Arc::clone(&self.waker)
    }

    /// Makes the loop tick soon.
    pub fn wake(&self) {
        self.waker.notify_one();
    }

    /// Why nothing can be rented at all, when that is so.
    #[must_use]
    pub fn halt(&self) -> Option<&'static str> {
        if self.config.public_url.is_none() {
            return Some(
                "the relay has no public URL; set MODELRELAY_PUBLIC_URL so instances can reach it",
            );
        }
        self.config.ephemeral.then_some(
            "the relay keeps fleet state in memory only; set DATABASE_URL or \
             MODELRELAY_FLEET_STATE so rentals are not lost track of on a restart",
        )
    }

    /// Runs `change` on the fleet's memory, then writes what it changed
    /// through to the store.
    pub(crate) async fn with<R>(&self, change: impl FnOnce(&mut Inner) -> R) -> R {
        let (result, writes) = {
            let mut inner = self.state.lock().await;
            let result = change(&mut inner);
            (result, std::mem::take(&mut inner.pending))
        };
        for write in writes {
            let outcome = match &write {
                Write::Put(kind, key, value) => self.store.put(*kind, key, value).await,
                Write::Delete(kind, key) => self.store.delete(*kind, key).await,
            };
            if let Err(error) = outcome {
                tracing::error!(%error, "fleet: could not write to the store");
            }
        }
        result
    }

    /// Tells the relay which models to hold requests for.
    pub(crate) async fn publish(&self) {
        let halt = self.halt();
        let routes = self.state.lock().await.routes(halt);
        self.relay.publish(routes).await;
    }

    /// A client for one scope's account on one cloud. Clients are kept, so
    /// each one's rate limiting sees every call.
    pub(crate) async fn client(
        &self,
        owner: &Scope,
        cloud: CloudKind,
    ) -> Result<Arc<dyn Cloud>, String> {
        let record = self
            .state
            .lock()
            .await
            .credentials
            .get(&(owner.clone(), cloud.into()))
            .cloned()
            .ok_or_else(|| format!("no {} key is stored", cloud.title()))?;
        let stamp = format!(
            "{}|{}|{}",
            record.secret,
            record.organization.as_deref().unwrap_or(""),
            record.project.as_deref().unwrap_or("")
        );
        let key = (owner.clone(), cloud);
        let mut clients = self.clients.lock().await;
        if let Some((known, client)) = clients.get(&key)
            && *known == stamp
        {
            return Ok(Arc::clone(client));
        }
        let secret = CloudSecret {
            api_key: self.secrets.open(&record.secret)?,
            organization: record.organization,
            project: record.project,
        };
        let client = self
            .connector
            .connect(cloud, &secret)
            .map_err(|error| error.to_string())?;
        clients.insert(key, (stamp, Arc::clone(&client)));
        Ok(client)
    }

    /// Runs the loop until `shutdown` resolves. Instances are left running:
    /// a relay that restarts finds them again.
    pub async fn run(self: Arc<Self>, shutdown: impl Future<Output = ()> + Send) {
        tokio::pin!(shutdown);
        let mut next_wake = tokio::time::Instant::now();
        loop {
            self.tick().await;
            tokio::select! {
                () = &mut shutdown => return,
                () = async {
                    // During a burst, leave the notification pending so
                    // further arrivals share the same pass. An idle loop
                    // can take the first notification immediately.
                    if next_wake > tokio::time::Instant::now() {
                        tokio::time::sleep_until(next_wake).await;
                    }
                    self.waker.notified().await;
                } => {
                    next_wake = tokio::time::Instant::now() + Duration::from_millis(250);
                }
                () = tokio::time::sleep(self.config.tick) => {}
            }
        }
    }

    /// One pass of the loop: observe, orient, decide, act.
    pub async fn tick(&self) {
        let _ticking = self.ticking.lock().await;
        let now = self.now();

        // Observe.
        let view = self.relay.observe().await;
        let targets = self.state.lock().await.listing_targets(now, &self.config);
        let listings = join_all(targets.into_iter().map(|(owner, cloud)| async move {
            let result = match self.client(&owner, cloud).await {
                Ok(client) => match tokio::time::timeout(CLOUD_TIMEOUT, client.rentals()).await {
                    Ok(result) => result.map_err(|error| error.to_string()),
                    Err(_) => Err("the cloud did not answer in time".to_string()),
                },
                Err(error) => Err(error),
            };
            (owner, cloud, result)
        }))
        .await;

        // Orient and decide.
        let halt = self.halt();
        let (actions, strays, wakes) = self
            .with(|inner| {
                inner.prune_expired_leases(now);
                inner.absorb_relay(&view, now);
                let strays = inner.absorb_listings(listings, now);
                let models = inner.models.values().cloned().collect::<Vec<_>>();
                let instances = inner.live().cloned().collect::<Vec<_>>();
                let leased_minimums = inner.active_leased_minimums(now);
                let mut clouds: HashMap<Scope, Vec<CloudKind>> = HashMap::new();
                let mut spent: HashMap<Scope, f64> = HashMap::new();
                let mut driver_floors: HashMap<ModelKey, u32> = HashMap::new();
                for model in &models {
                    if !clouds.contains_key(&model.owner) {
                        clouds.insert(model.owner.clone(), inner.usable_clouds(&model.owner));
                        let mine = inner
                            .instances
                            .values()
                            .filter(|instance| instance.owner == model.owner);
                        spent.insert(model.owner.clone(), spent_today(mine, now));
                    }
                    let key = model.key();
                    let fp = fingerprint(&model.spec);
                    let plan_image = runtime::plan(&model.spec).ok().map(|p| p.image);
                    if let Some(floor) =
                        driver::floor(inner.instances.values().filter(|instance| {
                            instance.owner == key.0
                                && instance.model_id == key.1
                                && instance.fingerprint == fp
                                && plan_image.as_ref().is_none_or(|image| {
                                    instance
                                        .image_request
                                        .as_ref()
                                        .is_none_or(|req| &req.image == image)
                                })
                        }))
                    {
                        driver_floors.insert(key, floor);
                    }
                }
                let plan = planner::plan(&World {
                    now,
                    started_at: inner.started_at,
                    config: &self.config.planner,
                    halt,
                    models: &models,
                    instances: &instances,
                    notes: &inner.notes,
                    queued: &inner.queued,
                    settings: &inner.settings,
                    clouds: &clouds,
                    spent_today: &spent,
                    driver_floors: &driver_floors,
                    leased_minimums: &leased_minimums,
                });
                let wakes = inner.record_outlooks(plan.outlooks);
                inner.notes.retain(|key, _| inner.models.contains_key(key));
                inner
                    .cloud_strikes
                    .retain(|(key, _), _| inner.models.contains_key(key));
                inner.forget_retired(now);
                inner.prune_history();
                (plan.actions, strays, wakes)
            })
            .await;

        // Act.
        for (key, kind) in wakes {
            self.relay.wake_agent(key, kind).await;
        }
        for action in actions {
            self.act(action).await;
        }
        for (owner, cloud, rental) in strays {
            self.end_stray(&owner, cloud, &rental).await;
        }
        self.publish().await;
    }

    async fn act(&self, action: Action) {
        let now = self.now();
        match action {
            Action::Ready { instance_id } => {
                self.with(|inner| inner.mark_ready(&instance_id, now)).await;
            }
            Action::Drain {
                instance_id,
                reason,
            } => {
                let (draining, _) = self
                    .with(|inner| {
                        inner.mark_draining_with_target(
                            &instance_id,
                            &reason,
                            DrainTarget::Terminate,
                            now,
                        )
                    })
                    .await;
                if draining {
                    let timeout = Duration::from_secs(self.config.planner.drain_secs);
                    self.relay.drain(&instance_id, timeout).await;
                }
            }
            Action::DrainForReuse {
                instance_id,
                target,
                reason,
            } => {
                let (started_drain, idle_now) = self
                    .with(|inner| {
                        inner.mark_draining_with_target(&instance_id, &reason, target, now)
                    })
                    .await;
                if started_drain {
                    let timeout = Duration::from_secs(self.config.planner.drain_secs);
                    self.relay.drain(&instance_id, timeout).await;
                }
                if idle_now {
                    self.wake();
                }
            }
            Action::Standby {
                instance_id,
                reason,
            } => {
                self.enter_standby(&instance_id, &reason).await;
            }
            Action::Repurpose {
                instance_id,
                key,
                mode,
                reason,
            } => {
                if let Err(error) = self
                    .repurpose(&instance_id, key, mode, &reason, false)
                    .await
                {
                    tracing::warn!(instance = %instance_id, %error, "fleet: repurpose failed");
                }
            }
            Action::End {
                instance_id,
                reason,
                failed,
                hold,
            } => self.end(&instance_id, &reason, failed, hold).await,
            Action::RetryEnd { instance_id } => self.try_end(&instance_id).await,
            Action::Close { instance_id } => {
                self.with(|inner| inner.close(&instance_id, now)).await;
            }
            Action::Launch {
                key,
                price_cap,
                hedge_for,
                replaces,
            } => self.launch(key, price_cap, hedge_for, replaces).await,
        }
    }

    /// Starts ending an instance: its worker is dropped and its cloud is
    /// asked to end the rental. The record closes once a listing agrees.
    pub(crate) async fn end(&self, instance_id: &str, reason: &str, failed: bool, hold: bool) {
        let now = self.now();
        let started = self
            .with(|inner| {
                let Some(instance) = inner.instances.get_mut(instance_id) else {
                    return false;
                };
                if matches!(
                    instance.state,
                    InstanceState::Terminating | InstanceState::Terminated
                ) {
                    return false;
                }
                instance.state = InstanceState::Terminating;
                instance.ending_at = Some(now);
                instance.drain_target = None;
                instance.standby_since = None;
                instance.failed = failed;
                // A failure of the model's own making says nothing against
                // the host it happened on.
                instance.model_fault = failed && hold;
                if failed || instance.end_reason.is_none() {
                    instance.end_reason = Some(reason.to_string());
                }
                let old_worker_hash = instance.worker_token_hash.take();
                let token_hash = instance.token_hash.clone();
                instance.worker_token_sealed = None;
                let instance = instance.clone();
                if let Some(hash) = old_worker_hash {
                    inner.worker_tokens.remove(&hash);
                }
                inner.worker_tokens.remove(&token_hash);
                if failed && !instance.model_id.is_empty() {
                    inner.note_failure(&instance.model_key(), reason, now, hold);
                    inner.strike(&instance, now);
                }
                inner.note_host(&instance, now);
                let kind = if failed { "failed" } else { "ending" };
                let event_model = (!instance.model_id.is_empty())
                    .then_some(instance.model_id.as_str())
                    .or(instance.last_model_id.as_deref());
                inner.event(
                    now,
                    &instance.owner,
                    kind,
                    event_model,
                    Some(&instance),
                    format!("ending instance {}: {reason}", instance.id),
                );
                inner.save_instance(instance_id);
                true
            })
            .await;
        if started {
            self.relay.disconnect(instance_id).await;
            self.try_end(instance_id).await;
        }
    }

    /// Unloads an instance's current model and parks the rented GPU in warm
    /// standby awaiting reuse by another virtual model.
    pub(crate) async fn enter_standby(&self, instance_id: &str, reason: &str) -> bool {
        let now = self.now();
        let entered = self
            .with(|inner| {
                let Some(instance) = inner.instances.get_mut(instance_id) else {
                    return false;
                };
                if matches!(
                    instance.state,
                    InstanceState::Standby | InstanceState::Terminating | InstanceState::Terminated
                ) {
                    return false;
                }
                let old_worker_hash = instance.worker_token_hash.take();
                let token_hash = instance.token_hash.clone();
                instance.worker_token_sealed = None;
                let previous_model = (!instance.model_id.is_empty())
                    .then(|| std::mem::take(&mut instance.model_id))
                    .or_else(|| instance.last_model_id.clone());
                instance.last_model_id.clone_from(&previous_model);
                instance.state = InstanceState::Standby;
                instance.generation = instance.generation.saturating_add(1);
                instance.standby_since = Some(now);
                instance.drain_target = None;
                instance.draining_at = None;
                instance.end_reason = None;
                instance.ready_at = None;
                instance.worker = None;
                instance.worker_lost_at = None;
                instance.last_report_at = Some(now);
                instance.phase = Some("standby".to_string());
                instance.detail = Some("warm spare awaiting assignment".to_string());
                instance.start_assignment(None, now);
                let snapshot = instance.clone();
                if let Some(hash) = old_worker_hash {
                    inner.worker_tokens.remove(&hash);
                }
                inner.worker_tokens.remove(&token_hash);
                inner.event(
                    now,
                    &snapshot.owner,
                    "standby",
                    previous_model.as_deref(),
                    Some(&snapshot),
                    format!(
                        "parked instance {} ({}) in warm standby: {reason}",
                        snapshot.id,
                        snapshot.gpu.as_deref().unwrap_or("GPU"),
                    ),
                );
                inner.save_instance(instance_id);
                true
            })
            .await;
        if entered {
            self.relay.disconnect(instance_id).await;
        }
        entered
    }

    /// Dynamically repurposes an existing live GPU instance to serve `key`,
    /// either in-place inside its container or by swapping its container image
    /// on the cloud without ending the rental.
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn repurpose(
        &self,
        instance_id: &str,
        key: ModelKey,
        mode: ReuseMode,
        reason: &str,
        autoscale: bool,
    ) -> Result<InstanceView, String> {
        struct ReimagePrep {
            owner: Scope,
            cloud: CloudKind,
            rental_id: String,
            aux: Option<String>,
            boot_token_sealed: String,
            name: String,
            prev_image_request: Option<ImageRequest>,
            prev_setup_hash: Option<String>,
            prev_supports_reload: bool,
            need: Need,
        }

        let now = self.now();
        let Some(public_url) = self.config.public_url.clone() else {
            return Err("the relay has no public URL configured".to_string());
        };
        let target_model = {
            let inner = self.state.lock().await;
            inner
                .models
                .get(&key)
                .cloned()
                .ok_or_else(|| format!("there is no virtual model named {}", key.1))?
        };
        let target_plan = runtime::plan(&target_model.spec)?;
        let target_fp = fingerprint(&target_model.spec);
        let target_setup = reuse::setup_hash(&target_model.spec, &target_plan);
        let new_worker_token = format!("{JOIN_TOKEN_PREFIX}{}", random_hex(24));
        let new_worker_hash = sha256_hex(&new_worker_token);
        let new_worker_sealed = self.secrets.seal(&new_worker_token);

        let fresh = if autoscale && target_model.spec.scaling.scale_up_sustain_secs > 0 {
            Some(self.relay.observe().await)
        } else {
            None
        };
        let prep: Result<(InstanceView, Option<ReimagePrep>), String> = self
            .with(|inner| {
                if autoscale {
                    inner.check_scale_up(&key, now, None, None, fresh.as_ref())?;
                }
                let Some(instance) = inner.instances.get_mut(instance_id) else {
                    return Err(format!("there is no instance {instance_id}"));
                };
                if matches!(
                    instance.state,
                    InstanceState::Terminating | InstanceState::Terminated
                ) {
                    return Err(format!(
                        "instance {instance_id} is already {}",
                        instance.state.as_str()
                    ));
                }
                if instance.owner != key.0 {
                    return Err("instance belongs to a different account".to_string());
                }
                let reimage_prep = if mode == ReuseMode::Reimage {
                    let (Some(cloud), Some(rental_id)) =
                        (instance.cloud, instance.cloud_instance_id.clone())
                    else {
                        return Err("instance has no active cloud rental to reimage".to_string());
                    };
                    let Some(boot_token_sealed) = instance.boot_token_sealed.clone() else {
                        return Err(
                            "instance has no stored bootstrap token for cloud reimage".to_string()
                        );
                    };
                    let need = Need {
                        gpu_count: target_model.spec.constraints.gpu_count,
                        min_vram_gb: target_model.spec.constraints.min_vram_gb,
                        min_cpu_cores: target_model.spec.constraints.min_cpu_cores,
                        min_ram_gb: target_model.spec.constraints.min_ram_gb,
                        disk_gb: target_model.spec.constraints.disk_gb,
                        max_hourly_usd: instance.hourly_usd.max(0.01),
                        min_driver_cuda: None,
                        min_cuda_version: target_model.spec.constraints.min_cuda_version.clone(),
                    };
                    Some(ReimagePrep {
                        owner: instance.owner.clone(),
                        cloud,
                        rental_id,
                        aux: instance.cloud_aux.clone(),
                        boot_token_sealed,
                        name: instance.name.clone(),
                        prev_image_request: instance.image_request.clone(),
                        prev_setup_hash: instance.setup_hash.clone(),
                        prev_supports_reload: instance.supports_reload,
                        need,
                    })
                } else {
                    None
                };

                let old_worker_hash = instance.worker_token_hash.take();
                let perm_token_hash = instance.token_hash.clone();
                if !instance.model_id.is_empty() && instance.model_id != key.1 {
                    instance.last_model_id = Some(instance.model_id.clone());
                }
                instance.model_id.clone_from(&key.1);
                instance.runtime = target_model.spec.runtime;
                instance.fingerprint.clone_from(&target_fp);
                instance.generation = instance.generation.saturating_add(1);
                instance.repurposes = instance.repurposes.saturating_add(1);
                instance.worker_token_hash = Some(new_worker_hash.clone());
                instance.worker_token_sealed = Some(new_worker_sealed.clone());
                instance.assigned_at = Some(now);
                instance.standby_since = None;
                instance.drain_target = None;
                instance.draining_at = None;
                instance.end_reason = None;
                instance.ready_at = None;
                instance.worker = None;
                instance.worker_lost_at = None;
                instance.hedge_for = None;
                instance.replaces = None;
                instance.last_report_at = Some(now);
                instance.start_assignment(Some(key.1.clone()), now);

                match mode {
                    ReuseMode::InPlace => {
                        instance.state = InstanceState::Booting;
                        instance.phase = Some("reloading".to_string());
                        instance.detail = Some(format!("repurposing in place for {}", key.1));
                        if target_setup.is_some() {
                            instance.setup_hash.clone_from(&target_setup);
                        }
                    }
                    ReuseMode::Reimage => {
                        instance.state = InstanceState::Provisioning;
                        instance.phase = Some("reimaging".to_string());
                        instance.detail = Some(format!(
                            "replacing container image with {} for {}",
                            target_plan.image, key.1
                        ));
                        let req = instance.image_request.get_or_insert_with(|| ImageRequest {
                            image: target_plan.image.clone(),
                            min_cpu_cores: target_model.spec.constraints.min_cpu_cores,
                            min_ram_gb: target_model.spec.constraints.min_ram_gb,
                            disk_gb: target_model.spec.constraints.disk_gb,
                        });
                        req.image.clone_from(&target_plan.image);
                        instance.setup_hash.clone_from(&target_setup);
                        if let Some(cloud) = instance.cloud
                            && !reuse::persists_cache_across_reimage(cloud)
                        {
                            instance.clear_disk_cache();
                        }
                    }
                }
                let view = instance.view(now);
                let snapshot = instance.clone();
                if let Some(hash) = old_worker_hash {
                    inner.worker_tokens.remove(&hash);
                }
                inner.worker_tokens.remove(&perm_token_hash);
                inner
                    .worker_tokens
                    .insert(new_worker_hash.clone(), instance_id.to_string());
                let kind = match mode {
                    ReuseMode::InPlace => "repurposed",
                    ReuseMode::Reimage => "reimaging",
                };
                inner.event(
                    now,
                    &snapshot.owner,
                    kind,
                    Some(&key.1),
                    Some(&snapshot),
                    format!(
                        "{} instance {} ({}) for {}: {reason}",
                        match mode {
                            ReuseMode::InPlace => "repurposing",
                            ReuseMode::Reimage => "reimaging",
                        },
                        snapshot.id,
                        snapshot.gpu.as_deref().unwrap_or("GPU"),
                        key.1,
                    ),
                );
                inner.save_instance(instance_id);
                Ok((view, reimage_prep))
            })
            .await;

        let (view, reimage_prep) = prep?;
        self.relay.disconnect(instance_id).await;

        let Some(reimage) = reimage_prep else {
            return Ok(view);
        };

        // Perform the cloud in-place image replacement outside the fleet lock.
        let boot_token = self.secrets.open(&reimage.boot_token_sealed)?;
        let launch = Launch {
            name: reimage.name,
            image: target_plan.image.clone(),
            script: bootstrap::stage1(&public_url, &boot_token, instance_id),
            env: BTreeMap::new(),
            need: reimage.need,
        };
        let outcome = match self.client(&reimage.owner, reimage.cloud).await {
            Ok(client) => tokio::time::timeout(
                RENT_TIMEOUT,
                client.reimage(&reimage.rental_id, reimage.aux.as_deref(), &launch),
            )
            .await
            .unwrap_or_else(|_| {
                Err(CloudError::Ambiguous(
                    "the cloud did not answer in time".to_string(),
                ))
            }),
            Err(error) => Err(CloudError::Rejected(error)),
        };

        let done_at = self.now();
        match outcome {
            Ok(rental) => {
                let updated = self
                    .with(|inner| {
                        let instance = inner.instances.get_mut(instance_id)?;
                        if rental.aux.is_some() {
                            instance.cloud_aux = rental.aux;
                        }
                        instance.assigned_at = Some(done_at);
                        let snapshot = instance.clone();
                        inner.event(
                            done_at,
                            &snapshot.owner,
                            "repurposed",
                            Some(&key.1),
                            Some(&snapshot),
                            format!(
                                "replaced container image on instance {} ({}) with {} for {}",
                                snapshot.id,
                                reimage.cloud.title(),
                                target_plan.image,
                                key.1
                            ),
                        );
                        inner.save_instance(instance_id);
                        Some(snapshot.view(done_at))
                    })
                    .await;
                Ok(updated.unwrap_or(view))
            }
            Err(CloudError::Ambiguous(detail)) => {
                self.with(|inner| {
                    if let Some(instance) = inner.instances.get(instance_id).cloned() {
                        inner.event(
                            done_at,
                            &instance.owner,
                            "reimage_unknown",
                            Some(&key.1),
                            Some(&instance),
                            format!(
                                "{} did not confirm image swap on instance {} ({detail}); waiting for container contact",
                                reimage.cloud.title(),
                                instance.id
                            ),
                        );
                    }
                })
                .await;
                Ok(view)
            }
            Err(CloudError::NoRoom(detail)) => {
                let msg = format!(
                    "{} no longer has rental {} during image swap: {detail}",
                    reimage.cloud.title(),
                    reimage.rental_id
                );
                self.end(instance_id, &msg, true, false).await;
                Err(msg)
            }
            Err(error) => {
                let msg = format!(
                    "could not replace image on {} for instance {}: {error}",
                    reimage.cloud.title(),
                    instance_id
                );
                // The existing container is untouched; restore its image/setup metadata
                // and park it in warm standby if reloadable so the rented GPU is not wasted.
                self.with(|inner| {
                    if let Some(instance) = inner.instances.get_mut(instance_id) {
                        let old_hash = instance.worker_token_hash.take();
                        instance.worker_token_sealed = None;
                        instance.image_request = reimage.prev_image_request;
                        instance.setup_hash = reimage.prev_setup_hash;
                        instance.repurposes = instance.repurposes.saturating_sub(1);
                        instance.model_id.clear();
                        instance.state = InstanceState::Standby;
                        instance.generation = instance.generation.saturating_add(1);
                        instance.standby_since = Some(done_at);
                        instance.phase = Some("standby".to_string());
                        instance.detail =
                            Some("reimage failed; returned to warm standby".to_string());
                        instance.start_assignment(None, done_at);
                        let snapshot = instance.clone();
                        if let Some(hash) = old_hash {
                            inner.worker_tokens.remove(&hash);
                        }
                        inner.event(
                            done_at,
                            &snapshot.owner,
                            "reimage_failed",
                            Some(&key.1),
                            Some(&snapshot),
                            msg.clone(),
                        );
                        inner.save_instance(instance_id);
                    }
                })
                .await;
                if !reimage.prev_supports_reload {
                    self.end(instance_id, &msg, true, false).await;
                }
                Err(msg)
            }
        }
    }

    /// Asks the cloud to end an instance's rental.
    async fn try_end(&self, instance_id: &str) {
        let now = self.now();
        let target = self
            .with(|inner| {
                let instance = inner.instances.get_mut(instance_id)?;
                instance.end_tried_at = Some(now);
                match (instance.cloud, instance.cloud_instance_id.clone()) {
                    (Some(cloud), Some(rental)) => Some(Some((
                        instance.owner.clone(),
                        cloud,
                        rental,
                        instance.cloud_aux.clone(),
                    ))),
                    _ => Some(None),
                }
            })
            .await;
        let Some(target) = target else { return };
        let Some((owner, cloud, rental, aux)) = target else {
            // Nothing was ever rented, so there is nothing to wait for.
            self.with(|inner| inner.close(instance_id, now)).await;
            return;
        };
        let outcome = match self.client(&owner, cloud).await {
            Ok(client) => {
                match tokio::time::timeout(CLOUD_TIMEOUT, client.end(&rental, aux.as_deref())).await
                {
                    Ok(result) => result.map_err(|error| error.to_string()),
                    Err(_) => Err("the cloud did not answer in time".to_string()),
                }
            }
            Err(error) => Err(error),
        };
        self.with(|inner| {
            let Some(instance) = inner.instances.get_mut(instance_id) else {
                return;
            };
            match outcome {
                Ok(()) => {
                    if instance.ended_at.is_none() {
                        instance.ended_at = Some(now);
                        instance.end_failures = 0;
                        inner.save_instance(instance_id);
                    }
                }
                Err(error) => {
                    instance.end_failures += 1;
                    // Say so at once, then only now and then: this is
                    // retried every few seconds for as long as it takes.
                    if instance.end_failures == 1 || instance.end_failures % 40 == 0 {
                        let instance = instance.clone();
                        inner.event(
                            now,
                            &instance.owner,
                            "end_failed",
                            None,
                            Some(&instance),
                            format!(
                                "could not end instance {} on {} (try {}): {error}. It may still be billing.",
                                instance.id,
                                cloud.title(),
                                instance.end_failures
                            ),
                        );
                    }
                }
            }
        })
        .await;
    }

    /// Ends a rental that carries this fleet's name but matches no live record.
    async fn end_stray(&self, owner: &Scope, cloud: CloudKind, rental: &Rental) {
        let now = self.now();
        let outcome = match self.client(owner, cloud).await {
            Ok(client) => {
                tokio::time::timeout(CLOUD_TIMEOUT, client.end(&rental.id, rental.aux.as_deref()))
                    .await
                    .map_or_else(
                        |_| Err("the cloud did not answer in time".to_string()),
                        |result| result.map_err(|error| error.to_string()),
                    )
            }
            Err(error) => Err(error),
        };
        let name = rental.name.as_deref().unwrap_or(&rental.id).to_string();
        self.with(|inner| {
            let message = match outcome {
                Ok(()) => format!(
                    "ended {name} on {}: it carried this fleet's name but matched no live instance",
                    cloud.title()
                ),
                Err(error) => format!(
                    "found {name} on {} with no matching instance, and could not end it: {error}",
                    cloud.title()
                ),
            };
            inner.event(now, owner, "stray", None, None, message);
        })
        .await;
    }

    /// Rents one instance for a model: asks every usable cloud what it has,
    /// ranks the answers together, and takes the best that will have it.
    ///
    /// With `hedge_for` it is rented beside an instance that is slow to
    /// start: on another host, and on another cloud if one has a machine.
    /// With `replaces` it takes over from an instance that serves a
    /// configuration the model no longer has.
    async fn launch(
        &self,
        key: ModelKey,
        price_cap: f64,
        hedge_for: Option<String>,
        replaces: Option<String>,
    ) {
        let _ = self
            .launch_with_options(
                key,
                LaunchOptions {
                    autoscale: false,
                    price_cap,
                    hedge_for,
                    replaces,
                    cloud: None,
                    gpu_models: None,
                    offer_id: None,
                    reason: None,
                },
            )
            .await;
    }

    /// Rents one instance for a model with optional cloud, GPU, offer, and
    /// audit-reason overrides. Returns the live [`InstanceView`] once the
    /// cloud accepts (or the rental is awaiting reconciliation).
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn launch_with_options(
        &self,
        key: ModelKey,
        options: LaunchOptions,
    ) -> Result<InstanceView, String> {
        let LaunchOptions {
            autoscale,
            price_cap,
            hedge_for,
            replaces,
            cloud: preferred_cloud,
            gpu_models: override_gpu_models,
            offer_id: preferred_offer_id,
            reason: launch_reason,
        } = options;
        let now = self.now();
        let Some(public_url) = self.config.public_url.clone() else {
            return Err("the relay has no public URL configured".to_string());
        };
        let prepared = self
            .with(|inner| {
                let model = inner.models.get(&key)?.clone();
                let settings = inner.settings_for(&key.0);
                let committed = inner
                    .live()
                    .filter(|instance| {
                        instance.owner == key.0 && instance.state != InstanceState::Terminating
                    })
                    .map(|instance| instance.hourly_usd)
                    .sum::<f64>();
                let cap = price_cap.min(settings.max_hourly_usd - committed);
                let wanted = &model.spec.constraints.clouds;
                let clouds = inner
                    .usable_clouds(&key.0)
                    .into_iter()
                    .filter(|cloud| wanted.is_empty() || wanted.contains(cloud))
                    .filter(|cloud| preferred_cloud.is_none_or(|picked| *cloud == picked))
                    .filter(|cloud| {
                        inner
                            .cloud_cooldowns
                            .get(&(key.0.clone(), *cloud))
                            .is_none_or(|until| now >= *until)
                    })
                    // Nothing is rented where the last listing failed: the
                    // fleet could not watch an instance there.
                    .filter(|cloud| !inner.list_failed_at.contains_key(&(key.0.clone(), *cloud)))
                    .collect::<Vec<_>>();
                // The instance this one is rented beside, which is slow to
                // start: its host is no place for a second try.
                let beside = hedge_for
                    .as_deref()
                    .and_then(|id| inner.instances.get(id))
                    .map(|slow| (slow.offer_key.clone(), slow.cloud));
                let aside = clouds
                    .iter()
                    .copied()
                    .filter(|cloud| {
                        inner
                            .cloud_strikes
                            .get(&(key.clone(), *cloud))
                            .is_some_and(|(_, until)| now < *until)
                    })
                    .collect::<Vec<_>>();
                let (beside_host, slow_cloud) = beside.unwrap_or_default();
                Some((
                    model,
                    cap,
                    clouds,
                    beside_host,
                    aside,
                    slow_cloud,
                    inner.fleet_id.clone(),
                ))
            })
            .await;
        let Some((model, cap, clouds, beside_host, aside, slow_cloud, fleet_id)) = prepared else {
            return Err(format!("there is no virtual model named {}", key.1));
        };
        let spec = &model.spec;
        if cap < 0.01 {
            let msg = "the scope's hourly spending limit is reached".to_string();
            self.fail_launch(&key, msg.clone()).await;
            return Err(msg);
        }
        let plan = match runtime::plan(spec) {
            Ok(plan) => plan,
            Err(reason) => {
                self.fail_launch(&key, reason.clone()).await;
                return Err(reason);
            }
        };
        let mut constraints = spec.constraints.clone();
        if let Some(gpus) = override_gpu_models.filter(|models| !models.is_empty()) {
            constraints.gpu_models = gpus;
        }
        let fingerprint = fingerprint(spec);
        let driver = {
            let inner = self.state.lock().await;
            driver::floor(inner.instances.values().filter(|instance| {
                instance.owner == key.0
                    && instance.model_id == key.1
                    && instance.fingerprint == fingerprint
                    && instance
                        .image_request
                        .as_ref()
                        .is_none_or(|req| req.image == plan.image)
            }))
        };
        let need = Need {
            gpu_count: spec.constraints.gpu_count,
            min_vram_gb: spec.constraints.min_vram_gb,
            min_cpu_cores: spec.constraints.min_cpu_cores,
            min_ram_gb: spec.constraints.min_ram_gb,
            disk_gb: spec.constraints.disk_gb,
            max_hourly_usd: cap,
            min_driver_cuda: driver,
            min_cuda_version: spec.constraints.min_cuda_version.clone(),
        };
        let clouds = clouds
            .into_iter()
            .filter(|cloud| need.gpu_count == 1 || caps_of(*cloud).multi_gpu)
            .collect::<Vec<_>>();
        if clouds.is_empty() {
            let reason = "every usable cloud is being skipped after errors, \
                          or cannot rent this many GPUs in one instance"
                .to_string();
            self.fail_launch(&key, reason.clone()).await;
            return Err(reason);
        }

        // Ask every cloud at once.
        let owner = &key.0;
        let need_ref = &need;
        let gpu_models_ref = &constraints.gpu_models;
        let profile = StartupProfile {
            fingerprint: &fingerprint,
            runtime: spec.runtime,
            gpu_count: need.gpu_count,
            min_driver_cuda: need.min_driver_cuda,
            image_request: crate::state::ImageRequest {
                image: plan.image.clone(),
                min_cpu_cores: need.min_cpu_cores,
                min_ram_gb: need.min_ram_gb,
                disk_gb: need.disk_gb,
            },
        };
        let workload = hosts::PoolWorkload {
            owner,
            model: &key.1,
            fingerprint: &fingerprint,
            gpu_count: need.gpu_count,
            resources: &profile.image_request,
            min_driver_cuda: need.min_driver_cuda,
        };
        let rank = |offers| {
            self.rank_offers(
                owner,
                offers,
                need_ref,
                &constraints,
                beside_host.as_deref(),
                Some(&workload),
            )
            .boxed()
        };
        let instance_id = random_hex(6);
        let lookup_start = std::time::Instant::now();
        let answers = join_all(clouds.iter().map(|cloud| async move {
            let (answer, client) = match self.client(owner, *cloud).await {
                Ok(client) => {
                    let answer = client
                        .launch_offers(
                            need_ref,
                            gpu_models_ref,
                            tokio::time::Instant::now() + CLOUD_TIMEOUT,
                            &rank,
                        )
                        .await;
                    // A partial catalog can supply a fresh quote if another rental is refused.
                    let can_refresh =
                        matches!(answer, Ok(_) | Err(CloudError::IncompleteCatalog(_)));
                    (answer, can_refresh.then_some(client))
                }
                Err(error) => (Err(CloudError::Rejected(error)), None),
            };
            (*cloud, answer, client, lookup_start.elapsed())
        }))
        .await;
        let mut clients: HashMap<CloudKind, Arc<dyn Cloud>> = HashMap::new();
        let mut offers = Vec::new();
        let mut problems = Vec::new();
        for (cloud, answer, client, elapsed) in answers {
            tracing::info!(
                %instance_id, model = %key.1, %cloud,
                offer_lookup_ms = elapsed.as_millis(),
                returned_offers = answer.as_ref().ok().map(Vec::len),
                success = answer.is_ok(),
                "virtual model offer lookup"
            );
            if let Some(client) = client {
                clients.insert(cloud, client);
            }
            match answer {
                Ok(found) => {
                    offers.extend(found.into_iter().filter(|offer| offer.cloud == cloud));
                }
                Err(error) => {
                    problems.push(format!("{}: {error}", cloud.title()));
                    self.cloud_trouble(owner, cloud, &error).await;
                }
            }
        }
        // A machine rented beside a slow one goes to another cloud when one
        // has a machine at a like price: what slows one host of a cloud
        // often slows its neighbours.
        let preferred_offer_ref = preferred_offer_id.as_deref();
        let prioritize = |mut ranked: Vec<Offer>| {
            if let Some(slow_cloud) = slow_cloud {
                rank_hedge(&mut ranked, slow_cloud, spec.scaling.hedge_after_secs);
            }
            // A cloud set aside for this model is tried only after the others.
            ranked.sort_by_key(|offer| aside.contains(&offer.cloud));
            VecDeque::from(ranked)
        };
        let mut ranked = prioritize(rank(offers).await);
        // An explicit selection must never silently switch to another quote.
        // In particular a different host can be in a different country.
        if let Some(id) = preferred_offer_ref {
            ranked.retain(|offer| offer.id == id);
            if ranked.len() != 1 {
                return Err("selected offer is unavailable or ambiguous, refresh offers and select a specific cloud and offer".to_string());
            }
        }
        if ranked.is_empty() {
            let searched = clouds
                .iter()
                .map(|cloud| cloud.title())
                .collect::<Vec<_>>()
                .join(", ");
            let mut reason =
                format!("no cloud has a matching machine under ${cap:.2}/h (asked {searched})");
            if let Some(major) = need.min_driver_cuda {
                reason = format!(
                    "{reason}; where a cloud can filter by NVIDIA driver, only one for \
                     CUDA {major} or later will do, since the model's server found an older one \
                     too old"
                );
            }
            if !problems.is_empty() {
                reason = format!("{reason}; {}", problems.join("; "));
            }
            self.fail_launch(&key, reason.clone()).await;
            return Err(reason);
        }

        // Write the instance down before any money is spent, so a crash
        // between here and the cloud's answer leaves a record to reconcile.
        let token = format!("{JOIN_TOKEN_PREFIX}{}", random_hex(24));
        let token_hash = sha256_hex(&token);
        let boot_token_sealed = self.secrets.seal(&token);
        let initial_setup_hash = reuse::setup_hash(&model.spec, &plan);
        let name = format!("mr-{fleet_id}-{instance_id}");
        let launch = Launch {
            name: name.clone(),
            image: plan.image.clone(),
            script: bootstrap::stage1(&public_url, &token, &instance_id),
            env: BTreeMap::new(),
            need: need.clone(),
        };
        let fresh = if autoscale && spec.scaling.scale_up_sustain_secs > 0 {
            Some(self.relay.observe().await)
        } else {
            None
        };
        self.with(|inner| {
            // Searching the marketplaces may take time. Recheck under the
            // same lock that reserves capacity, including competing launches.
            if autoscale {
                inner.check_scale_up(
                    &key,
                    self.now(),
                    hedge_for.as_deref(),
                    replaces.as_deref(),
                    fresh.as_ref(),
                )?;
            }
            let record = InstanceRecord {
                id: instance_id.clone(),
                owner: key.0.clone(),
                model_id: key.1.clone(),
                runtime: spec.runtime,
                fingerprint: fingerprint.clone(),
                image_request: Some(profile.image_request.clone()),
                min_driver_cuda: None,
                name,
                token_hash: token_hash.clone(),
                cloud: None,
                cloud_instance_id: None,
                cloud_aux: None,
                offer_key: None,
                state: InstanceState::Requested,
                phase: None,
                detail: None,
                gpu: None,
                gpu_count: need.gpu_count,
                vram_gb: None,
                region: None,
                offer_tier: None,
                hourly_usd: 0.0,
                fixed_usd: 0.0,
                created_at: now,
                rent_requested_at: None,
                rented_at: None,
                contact_at: None,
                ready_at: None,
                draining_at: None,
                ending_at: None,
                ended_at: None,
                end_reason: None,
                failed: false,
                model_fault: false,
                hedge_for: hedge_for.clone(),
                replaces: replaces.clone(),
                generation: 1,
                supports_reload: true,
                boot_token_sealed: Some(boot_token_sealed),
                worker_token_sealed: None,
                worker_token_hash: Some(token_hash.clone()),
                last_model_id: None,
                drain_target: None,
                assigned_at: Some(now),
                initial_ready_at: None,
                standby_since: None,
                repurposes: 0,
                cpu_cores: None,
                ram_gb: None,
                disk_gb: Some(need.disk_gb),
                max_hours: None,
                reported_cuda_major: None,
                reported_cuda_version: None,
                reported_vram_gb: None,
                setup_hash: initial_setup_hash,
                cached_sources: Vec::new(),
                cached_models: Vec::new(),
                assignments: vec![AssignmentSpan {
                    model_id: Some(key.1.clone()),
                    from: now,
                    to: None,
                }],
                last_report_at: None,
                last_report_generation: None,
                log_tail: None,
                remote: None,
                missing: 0,
                worker: None,
                worker_lost_at: None,
                end_tried_at: None,
                end_failures: 0,
            };
            if let Some(reason) = launch_reason.as_deref() {
                inner.event(
                    now,
                    &key.0,
                    "launch_requested",
                    Some(&key.1),
                    Some(&record),
                    format!(
                        "launch requested for {} (instance {}): {reason}",
                        key.1, record.id
                    ),
                );
            }
            inner
                .tokens
                .insert(record.token_hash.clone(), record.id.clone());
            inner
                .worker_tokens
                .insert(record.token_hash.clone(), record.id.clone());
            inner.instances.insert(record.id.clone(), record);
            inner.save_instance(&instance_id);
            Ok::<_, String>(())
        })
        .await?;

        // A refresh can introduce the first choice between two machines.
        // Read startup history once, when there is a choice to make.
        let mut read_history = Some(async {
            let inner = self.state.lock().await;
            if let Some(id) = &hedge_for {
                let backup = inner.instances.get(id).and_then(|primary| {
                    HedgeHistory::read(&inner.instances, primary, &profile, self.now())
                });
                (None, backup)
            } else {
                (
                    Some(StartupHistory::read(
                        inner.instances.values(),
                        &key,
                        &profile,
                        now,
                        (spec.scaling.min_instances == 0).then_some(spec.scaling.idle_timeout_secs),
                    )),
                    None,
                )
            }
        });
        let (mut history, mut hedge_history) = (None, None);
        let explicit_offer_pin = preferred_offer_id.is_some();
        let explore = !explicit_offer_pin && rand::random_ratio(1, 5);
        let mut last_error = "no offer could be rented".to_string();
        let mut missed = HashSet::new();
        let mut refreshed_empty_market = false;
        let mut original_fallbacks: Option<HashSet<StockKey>> = None;
        for attempt in 1..=RENT_ATTEMPTS {
            // If new bargains also sell out, leave a try for a known fallback.
            if attempt == RENT_ATTEMPTS
                && let Some(fallbacks) = &original_fallbacks
            {
                let original = |o: &Offer| fallbacks.contains(&o.stock_key(&need));
                if ranked.iter().any(original) {
                    ranked.retain(original);
                }
            }
            let Some(front) = ranked.front() else { break };
            if ranked.len() > 1
                && let Some(read) = read_history.take()
            {
                (history, hedge_history) = read.await;
            }
            let first_ranked_cloud = front.cloud;
            let first_ranked_hourly = front.hourly_usd;
            let first_ranked_fee = front.fixed_usd;
            let remaining_wait_secs = if !explore
                && !explicit_offer_pin
                && ranked.len() > 1
                && history
                    .as_ref()
                    .is_some_and(StartupHistory::has_deadline_history)
            {
                self.remaining_wait_for_spec(&key.0, spec)
                    .await
                    .map(|d| d.as_secs())
            } else {
                None
            };
            let next = if preferred_offer_ref.is_some_and(|target_id| front.id == target_id) {
                ranked
                    .pop_front()
                    .map(|offer| (offer, "explicit_offer_selection"))
            } else if let Some(backup) = &hedge_history {
                backup.take(&mut ranked, &aside, explore)
            } else if let Some(history) = &history {
                history.take(&mut ranked, &aside, explore, remaining_wait_secs)
            } else {
                ranked.pop_front().map(|o| {
                    (
                        o,
                        if hedge_for.is_some() {
                            "backup_race"
                        } else {
                            "only_offer"
                        },
                    )
                })
            };
            let Some((offer, placement_reason)) = next else {
                break;
            };
            if let Some(fallbacks) = &mut original_fallbacks
                && fallbacks.contains(&offer.stock_key(&need))
            {
                fallbacks.clear();
            }
            tracing::info!(
                %instance_id, model = %key.1, runtime = ?spec.runtime, %first_ranked_cloud, first_ranked_hourly, first_ranked_fee, remaining_wait_secs,
                cloud = %offer.cloud, gpu = %offer.gpu, vram_gb = offer.vram_gb,
                tier = offer.trust.as_deref(), reported_download_mbps = offer.download_mbps,
                hourly_usd = offer.hourly_usd, fixed_usd = offer.fixed_usd,
                placement_reason, hedge = hedge_for.is_some(),
                "virtual model placement"
            );
            let client = &clients[&offer.cloud];
            let requested_at = self.now();
            self.with(|inner| inner.aim(&instance_id, &offer, need.min_driver_cuda, requested_at))
                .await;
            let outcome = tokio::time::timeout(RENT_TIMEOUT, client.rent(&offer, &launch))
                .await
                .unwrap_or_else(|_| {
                    Err(CloudError::Ambiguous(
                        "the cloud did not answer in time".to_string(),
                    ))
                });
            let rented_at = self.now();
            match outcome {
                Ok(rental) => {
                    let view = self
                        .with(|inner| {
                            inner.rented(&instance_id, &offer, &rental, rented_at);
                            inner
                                .instances
                                .get(&instance_id)
                                .map(|instance| instance.view(rented_at))
                        })
                        .await;
                    return view
                        .ok_or_else(|| "instance record disappeared after rental".to_string());
                }
                // The request may have gone through. Renting elsewhere now
                // could pay for two machines, so wait for a listing, or for
                // the instance itself to call home, to say which it was.
                Err(CloudError::Ambiguous(detail) | CloudError::Decode(detail)) => {
                    let view = self
                        .with(|inner| {
                            let instance = inner.instances.get(&instance_id)?.clone();
                            inner.event(
                                rented_at,
                                &instance.owner,
                                "rent_unknown",
                                None,
                                Some(&instance),
                                format!(
                                    "{} did not say whether instance {} was rented ({detail}); waiting to find out",
                                    offer.cloud.title(),
                                    instance.id
                                ),
                            );
                            Some(instance.view(rented_at))
                        })
                        .await;
                    return view.ok_or_else(|| {
                        format!(
                            "{} did not say whether instance {instance_id} was rented ({detail})",
                            offer.cloud.title()
                        )
                    });
                }
                Err(
                    error @ (CloudError::NoRoom(_)
                    | CloudError::PriceChanged { .. }
                    | CloudError::GpuCountUnavailable(_)
                    | CloudError::WholeNodeOnly(_)
                    | CloudError::ImageRejected(_)),
                ) => {
                    let refused_at = tokio::time::Instant::now();
                    last_error = format!("{}: {error}", offer.cloud.title());
                    if matches!(error, CloudError::ImageRejected(_)) {
                        // Another executor would refuse the same image. Refresh other
                        // clouds and leave this stock available to later launches.
                        ranked.retain(|remaining| remaining.cloud != offer.cloud);
                        clients.remove(&offer.cloud);
                    } else {
                        let miss = offer.stock_key(&need);
                        let rejected = match error {
                            CloudError::PriceChanged { .. } => {
                                OfferMiss::Ask(offer.ask.unwrap_or(offer.hourly_usd).to_bits())
                            }
                            CloudError::GpuCountUnavailable(_) => OfferMiss::Count(need.gpu_count),
                            CloudError::WholeNodeOnly(_) => OfferMiss::PartialNode {
                                // Inventory can misreport even the refused allocation as whole.
                                refused_as_whole: offer
                                    .host_gpu_count
                                    .filter(|&n| n == need.gpu_count),
                            },
                            _ => OfferMiss::Listing,
                        };
                        ranked.retain(|o| o.stock_key(&need) != miss);
                        if !matches!(rejected, OfferMiss::Ask(_)) {
                            // The GPU count stays the same throughout this launch.
                            missed.insert(miss.clone());
                        }
                        self.state
                            .lock()
                            .await
                            .stock_cooldowns
                            .entry(owner.clone())
                            .or_default()
                            .entry(miss)
                            .or_default()
                            .insert(rejected, rented_at + OFFER_COOLDOWN_SECS);
                    }
                    if explicit_offer_pin || attempt == RENT_ATTEMPTS || clients.is_empty() {
                        break;
                    }
                    let exhausted = ranked.is_empty();
                    if exhausted {
                        if refreshed_empty_market {
                            break;
                        }
                        refreshed_empty_market = true;
                    } else {
                        // A cheaper hourly rate can repay a larger entry fee.
                        // Check again only if every remaining quote is strictly
                        // costlier at every positive rental duration.
                        let all_costlier = ranked.iter().all(|o| {
                            o.hourly_usd >= offer.hourly_usd
                                && o.fixed_usd >= offer.fixed_usd
                                && (o.hourly_usd > offer.hourly_usd
                                    || o.fixed_usd > offer.fixed_usd)
                        });
                        if !all_costlier
                            || original_fallbacks.is_some()
                            || hedge_for.is_some()
                            || attempt + 1 == RENT_ATTEMPTS
                        {
                            continue;
                        }
                        original_fallbacks =
                            Some(ranked.iter().map(|o| o.stock_key(&need)).collect());
                    }
                    // Leave time to try a known fallback if the lookup is slow.
                    let reserve = if exhausted {
                        Duration::ZERO
                    } else {
                        OPTIONAL_QUOTE_WAIT
                    };
                    let wait = self
                        .remaining_wait_for_spec(&key.0, spec)
                        .await
                        .map_or(OPTIONAL_QUOTE_WAIT, |left| {
                            left.saturating_sub(reserve).min(OPTIONAL_QUOTE_WAIT)
                        });
                    if wait.is_zero() {
                        continue;
                    }
                    let fallback_hourly =
                        ranked.iter().map(|o| o.hourly_usd).min_by(f64::total_cmp);
                    let (ceiling, fee_limit, live_rate) = if let CloudError::PriceChanged {
                        usd_per_gpu_hour,
                        ..
                    } = &error
                    {
                        let rate = usd_per_gpu_hour
                            .as_ref()
                            .and_then(serde_json::Number::as_f64);
                        let live_total = rate
                            .map(|price| price * f64::from(offer.gpu_count))
                            .filter(|price| price.is_finite() && *price > offer.hourly_usd);
                        (fallback_hourly.or(live_total), offer.fixed_usd, rate)
                    } else {
                        // A lost bargain is no longer rentable. A fresh quote at or
                        // below both fallback minima costs no more at any duration.
                        let fallback_fee =
                            ranked.iter().map(|o| o.fixed_usd).min_by(f64::total_cmp);
                        (
                            Some(fallback_hourly.unwrap_or(offer.hourly_usd)),
                            fallback_fee.unwrap_or(offer.fixed_usd),
                            None,
                        )
                    };
                    let mut hourly_limit = ceiling
                        .unwrap_or(need.max_hourly_usd)
                        .min(need.max_hourly_usd);
                    let refresh_need = Need {
                        max_hourly_usd: hourly_limit,
                        ..need.clone()
                    };
                    let affordable = |mut offers: Vec<Offer>| {
                        offers.retain_mut(|candidate| {
                            if let Some(rate) = live_rate {
                                update_stale_ask(candidate, &offer, rate);
                            }
                            candidate.hourly_usd <= hourly_limit
                                && candidate.fixed_usd <= fee_limit
                                && !missed.contains(&candidate.stock_key(&refresh_need))
                        });
                        rank(offers)
                    };
                    let lookup_start = tokio::time::Instant::now();
                    let mut fresh = replacement_quotes(
                        &clients,
                        &refresh_need,
                        gpu_models_ref,
                        &affordable,
                        refused_at,
                        lookup_start + wait,
                    )
                    .await;
                    if ceiling.is_none() {
                        let stock = offer.stock_key(&need);
                        hourly_limit = fresh
                            .iter()
                            .filter(|o| o.stock_key(&need) == stock)
                            .map(|o| o.hourly_usd)
                            .min_by(f64::total_cmp)
                            .unwrap_or(offer.hourly_usd);
                        fresh.retain(|o| o.hourly_usd <= hourly_limit);
                    }
                    tracing::info!(%instance_id, model = %key.1, lost_cloud = %offer.cloud,
                        hourly_limit, fee_limit,
                        refresh_ms = lookup_start.elapsed().as_millis(),
                        known_fallbacks = ranked.len(), replacement_offers = fresh.len(), "virtual model stock refresh");
                    if exhausted {
                        ranked = prioritize(fresh);
                    } else if !fresh.is_empty() {
                        // A fresh quote supersedes an older price for the same stock.
                        let updated: HashSet<_> =
                            fresh.iter().map(|o| o.stock_key(&need)).collect();
                        fresh.extend(
                            ranked
                                .drain(..)
                                .filter(|o| !updated.contains(&o.stock_key(&need))),
                        );
                        ranked = prioritize(rank(fresh).await);
                    }
                }
                Err(error) => {
                    last_error = format!("{}: {error}", offer.cloud.title());
                    ranked.retain(|remaining| remaining.cloud != offer.cloud);
                    clients.remove(&offer.cloud);
                    self.cloud_trouble(owner, offer.cloud, &error).await;
                }
            }
        }

        // Nothing was rented: close the record as a failed launch.
        let reason = format!("no machine could be rented ({last_error})");
        self.with(|inner| {
            if let Some(instance) = inner.instances.get_mut(&instance_id) {
                instance.state = InstanceState::Terminated;
                instance.failed = true;
                instance.end_reason = Some(format!("no machine could be rented: {last_error}"));
                inner.save_instance(&instance_id);
            }
        })
        .await;
        self.fail_launch(&key, reason.clone()).await;
        Err(reason)
    }

    /// Records that no instance could be started for a model this round.
    async fn fail_launch(&self, key: &ModelKey, reason: String) {
        let now = self.now();
        self.with(|inner| {
            inner.note_failure(key, &reason, now, false);
            inner.event(
                now,
                &key.0,
                "launch_failed",
                Some(&key.1),
                None,
                format!("could not start an instance for {}: {reason}", key.1),
            );
        })
        .await;
    }

    /// Skips a cloud for a while after it errors, and records a refused key
    /// on the credential so the owner sees it.
    async fn cloud_trouble(&self, owner: &Scope, cloud: CloudKind, error: &CloudError) {
        if matches!(error, CloudError::IncompleteCatalog(_)) {
            return;
        }
        let now = self.now();
        let refused = matches!(error, CloudError::Auth(_));
        let pause = if refused {
            AUTH_COOLDOWN_SECS
        } else {
            ERROR_COOLDOWN_SECS
        };
        self.with(|inner| {
            inner
                .cloud_cooldowns
                .insert((owner.clone(), cloud), now + pause);
            if refused {
                let key = (owner.clone(), CredentialProvider::from(cloud));
                if let Some(credential) = inner.credentials.get_mut(&key) {
                    credential.last_check = Some(CredentialCheck {
                        ok: false,
                        message: error.to_string(),
                        balance_usd: None,
                        checked_at: now,
                    });
                    inner.save_credential(&key);
                }
            }
        })
        .await;
    }

    /// Stage 2 for the instance that holds `token`, or a script that ends
    /// the instance when it should not be running. `None` when the token is
    /// not one of this fleet's.
    pub async fn bootstrap(&self, token: &str) -> Option<String> {
        self.bootstrap_with_cloud_id(token, None).await
    }

    /// Fetch stage 2 and record the provider ID reported by stage 1. An
    /// empty ID is a boot report from a container whose provider ID is unknown.
    pub async fn bootstrap_with_cloud_id(
        &self,
        token: &str,
        cloud_id: Option<&str>,
    ) -> Option<String> {
        let now = self.now();
        let hash = sha256_hex(token);
        let found = self
            .with(|inner| {
                let id = inner.tokens.get(&hash)?.clone();
                let directive = inner.call_home(&id, now, cloud_id.unwrap_or_default(), None);
                let alive = directive != ReportDirective::Terminate;
                let instance = inner.instances.get(&id)?.clone();
                let model = (!instance.model_id.is_empty())
                    .then(|| inner.models.get(&instance.model_key()).cloned())
                    .flatten();
                let hf = inner
                    .credentials
                    .get(&(instance.owner.clone(), CredentialProvider::Huggingface))
                    .filter(|credential| credential.enabled)
                    .map(|credential| credential.secret.clone());
                Some((alive, instance, model, hf))
            })
            .await;
        let (alive, instance, model, hf) = found?;
        self.wake();
        let public_url = self.config.public_url.as_deref()?;
        if !alive {
            return Some(bootstrap::goodbye());
        }
        if instance.state == InstanceState::Standby {
            return Some(bootstrap::stage2_standby(&StandbySpec {
                relay_url: public_url,
                token,
                instance_id: &instance.id,
                generation: instance.generation,
                deadman_secs: self.config.deadman_secs,
            }));
        }
        let model = model.filter(|model| model.spec.enabled);
        let Some(model) = model else {
            return Some(bootstrap::goodbye());
        };
        let Ok(plan) = runtime::plan(&model.spec) else {
            return Some(bootstrap::goodbye());
        };
        let hf_token = hf.and_then(|sealed| self.secrets.open(&sealed).ok());
        let worker_token = instance
            .worker_token_sealed
            .as_deref()
            .and_then(|sealed| self.secrets.open(sealed).ok());
        let source_cache_key = reuse::url_cache_dir_key(&model.spec);
        let served_models = model.spec.served_models();
        Some(bootstrap::stage2_for_bootstrap(
            &BootSpec {
                relay_url: public_url,
                token,
                worker_token: worker_token.as_deref(),
                instance_id: &instance.id,
                model_id: &instance.model_id,
                served_models: &served_models,
                generation: instance.generation,
                source_cache_key: source_cache_key.as_deref(),
                plan: &plan,
                hf_token: hf_token.as_deref(),
                worker_urls: &self.config.worker_urls,
                deadman_secs: self.config.deadman_secs,
                gpu_count: model.spec.constraints.gpu_count,
                min_vram_gb: model.spec.constraints.min_vram_gb,
                min_cuda_version: model.spec.constraints.min_cuda_version.as_deref(),
            },
            cloud_id.is_some(),
        ))
    }

    /// Takes an instance's report and returns the directive it should act on
    /// (`Ok`, `Reload`, or `Terminate`), or `None` when the token is not one
    /// of this fleet's.
    pub async fn report(&self, token: &str, report: Report) -> Option<ReportDirective> {
        let now = self.now();
        let hash = sha256_hex(token);
        let (directive, changed) = self
            .with(|inner| {
                let id = inner.tokens.get(&hash)?.clone();
                let before = inner
                    .instances
                    .get(&id)
                    .map(|instance| (instance.state, instance.phase.clone()));
                let directive = inner.call_home(&id, now, &report.cloud_id, Some(&report));
                let after = inner
                    .instances
                    .get(&id)
                    .map(|instance| (instance.state, instance.phase.clone()));
                Some((directive, before != after))
            })
            .await?;
        if changed {
            self.wake();
        }
        Some(directive)
    }

    /// Whether `token` belongs to a live non-terminating instance of this
    /// fleet (used to authorize instance-scoped downloads such as the worker
    /// binary even after a per-assignment worker token rotation).
    pub async fn authorize_instance(&self, token: &str) -> bool {
        let hash = sha256_hex(token);
        let inner = self.state.lock().await;
        let Some(id) = inner.tokens.get(&hash) else {
            return false;
        };
        inner.instances.get(id).is_some_and(|instance| {
            instance.state.is_live() && instance.state != InstanceState::Terminating
        })
    }

    /// What the worker presenting `token` may do, when it may connect.
    pub async fn authorize_worker(&self, token: &str) -> Option<WorkerGrant> {
        let hash = sha256_hex(token);
        let inner = self.state.lock().await;
        let id = inner
            .worker_tokens
            .get(&hash)
            .or_else(|| inner.tokens.get(&hash))?;
        let instance = inner.instances.get(id)?;
        if instance.effective_worker_token_hash() != Some(hash.as_str()) {
            return None;
        }
        let serving = matches!(
            instance.state,
            InstanceState::Provisioning | InstanceState::Booting | InstanceState::Ready
        );
        let model = inner
            .models
            .get(&instance.model_key())
            .filter(|model| model.spec.enabled)?;
        let served_models = model.spec.served_models();
        serving.then(|| WorkerGrant {
            instance_id: instance.id.clone(),
            owner: instance.owner.clone(),
            model_id: instance.model_id.clone(),
            served_models,
        })
    }

    /// Earliest unexpired queue deadline across every model ID served by `spec`.
    async fn remaining_wait_for_spec(
        &self,
        owner: &Scope,
        spec: &modelrelay_protocol::fleet_api::VirtualModelSpec,
    ) -> Option<Duration> {
        let mut earliest: Option<Duration> = None;
        for served_id in spec.served_models() {
            let key = (owner.clone(), served_id);
            if let Some(wait) = self.relay.remaining_wait(&key).await {
                earliest = Some(earliest.map_or(wait, |prev| prev.min(wait)));
            }
        }
        earliest
    }
}

impl Inner {
    /// Which accounts to list this tick: those with instances the fleet is
    /// watching, and now and then every account, to catch strays.
    fn listing_targets(&self, now: u64, config: &FleetConfig) -> Vec<(Scope, CloudKind)> {
        self.credentials
            .keys()
            .filter_map(|(owner, provider)| Some((owner.clone(), provider.cloud()?)))
            .filter(|(owner, cloud)| {
                let watching = self
                    .live()
                    .any(|instance| instance.owner == *owner && instance.cloud == Some(*cloud));
                let every = if watching {
                    config.listing_secs
                } else if caps_of(*cloud).named {
                    config.sweep_secs
                } else {
                    return false;
                };
                self.listed_at
                    .get(&(owner.clone(), *cloud))
                    .is_none_or(|at| now.saturating_sub(*at) >= every)
            })
            .collect()
    }

    /// Merges what the relay sees into the instance records.
    fn absorb_relay(&mut self, view: &RelayView, now: u64) {
        let mut aggregated: HashMap<ModelKey, u32> = HashMap::with_capacity(view.queued.len());
        for ((owner, model_id), waiting) in &view.queued {
            if *waiting == 0 {
                continue;
            }
            let target = self
                .resolve_model_key(owner, model_id)
                .unwrap_or_else(|| (owner.clone(), model_id.clone()));
            let entry = aggregated.entry(target).or_insert(0);
            *entry = entry.saturating_add(*waiting);
        }
        self.queued = aggregated;
        for note in self.notes.values_mut() {
            note.agent_queued = 0;
        }
        for ((owner, id), count) in &view.agent_queued {
            if let Some(key) = self.resolve_model_key(owner, id) {
                let note = self.notes.entry(key).or_default();
                note.agent_queued = note.agent_queued.saturating_add(*count);
            }
        }
        let mut said = Vec::new();
        for instance in self.instances.values_mut() {
            if instance.state == InstanceState::Terminated {
                continue;
            }
            instance.worker = view.workers.get(&instance.id).cloned();
            if let Some(worker) = &instance.worker {
                instance.worker_lost_at = None;
                if let Some(listing) = &worker.listing {
                    said.push((instance.model_key(), &instance.fingerprint, listing));
                }
            } else if instance.state == InstanceState::Ready {
                instance.worker_lost_at.get_or_insert(now);
            }
            if let Some(worker) = &instance.worker
                && !instance.model_id.is_empty()
            {
                let note = self.notes.entry(instance.model_key()).or_default();
                if worker.in_flight > worker.agent_in_flight {
                    note.last_request_at = Some(now);
                } else if let Some(at) = worker.last_client_at {
                    note.last_request_at = note.last_request_at.max(Some(at));
                }
            }
        }
        let mut learned = Vec::new();
        for (key, fingerprint, listing) in said {
            if let Some(model) = self.models.get_mut(&key)
                && model.learn(fingerprint, listing, now)
            {
                learned.push(key);
            }
        }
        for key in learned {
            self.save_model(&key);
        }
        for (key, waiting) in &self.queued {
            if *waiting > self.notes.get(key).map_or(0, |n| n.agent_queued)
                && self.models.contains_key(key)
            {
                self.notes.entry(key.clone()).or_default().last_request_at = Some(now);
            }
        }
    }

    /// Merges cloud listings into the instance records, and returns rentals
    /// that carry this fleet's name but belong to no live instance.
    fn absorb_listings(
        &mut self,
        listings: Vec<(Scope, CloudKind, Result<Vec<Rental>, String>)>,
        now: u64,
    ) -> Vec<(Scope, CloudKind, Rental)> {
        let mut strays = Vec::new();
        let prefix = format!("mr-{}-", self.fleet_id);
        for (owner, cloud, result) in listings {
            let account = (owner.clone(), cloud);
            let rentals = match result {
                Ok(rentals) => rentals,
                Err(error) => {
                    // Say so, but not on every tick.
                    let quiet = self
                        .list_failed_at
                        .get(&account)
                        .is_some_and(|at| now.saturating_sub(*at) < 600);
                    if !quiet {
                        self.list_failed_at.insert(account, now);
                        self.event(
                            now,
                            &owner,
                            "list_failed",
                            None,
                            None,
                            format!("could not list rentals on {}: {error}", cloud.title()),
                        );
                    }
                    continue;
                }
            };
            self.listed_at.insert(account.clone(), now);
            self.list_failed_at.remove(&account);

            self.merge_listing(&owner, cloud, &rentals, now);

            if !caps_of(cloud).named {
                continue;
            }
            for rental in rentals {
                let Some(name) = rental
                    .name
                    .as_deref()
                    .filter(|name| name.starts_with(&prefix))
                else {
                    continue;
                };
                if rental.state == RentalState::Gone {
                    continue;
                }
                let owned = self.instances.values().any(|instance| {
                    instance.name == name
                        && (instance.state != InstanceState::Terminated
                            || instance
                                .ended_at
                                .or(instance.ending_at)
                                .is_some_and(|at| now.saturating_sub(at) < STRAY_GRACE_SECS))
                });
                if !owned {
                    strays.push((owner.clone(), cloud, rental));
                }
            }
        }
        strays
    }

    /// Updates the instances rented from one account with what its listing
    /// says, and adopts rentals whose outcome was unknown.
    fn merge_listing(&mut self, owner: &Scope, cloud: CloudKind, rentals: &[Rental], now: u64) {
        let ids = self
            .instances
            .values()
            .filter(|instance| instance.owner == *owner && instance.cloud == Some(cloud))
            .filter(|instance| instance.state != InstanceState::Terminated)
            .map(|instance| instance.id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            let Some(instance) = self.instances.get_mut(&id) else {
                continue;
            };
            let found = match &instance.cloud_instance_id {
                Some(rental_id) => rentals.iter().find(|rental| rental.id == *rental_id),
                // A rental whose outcome was unknown is found by name.
                None => rentals.iter().find(|rental| {
                    rental.name.as_deref() == Some(instance.name.as_str())
                        && rental.state != RentalState::Gone
                }),
            };
            let Some(rental) = found else {
                if instance.cloud_instance_id.is_some() {
                    instance.missing += 1;
                    instance.remote = None;
                }
                continue;
            };
            instance.missing = 0;
            instance.remote = Some(RemoteView {
                state: rental.state,
                status: rental.status.clone(),
            });
            let mut changed = false;
            if instance.cloud_instance_id.is_none() {
                instance.cloud_instance_id = Some(rental.id.clone());
                instance.cloud_aux.clone_from(&rental.aux);
                instance.rented_at.get_or_insert(instance.created_at);
                if instance.state == InstanceState::Requested {
                    instance.state = InstanceState::Provisioning;
                }
                changed = true;
            }
            if instance.state == InstanceState::Provisioning && rental.detail.is_some() {
                instance.detail.clone_from(&rental.detail);
            }
            if changed {
                let instance = instance.clone();
                self.event(
                    now,
                    owner,
                    "adopted",
                    None,
                    Some(&instance),
                    format!(
                        "found instance {} on {} after its rental went unanswered",
                        instance.id,
                        cloud.title()
                    ),
                );
                self.save_instance(&id);
            }
        }
    }

    /// Handles a call from an instance: its first contact moves it to
    /// booting, and a report updates what it says it is doing. Returns the
    /// directive the container supervisor should follow.
    #[allow(clippy::too_many_lines)]
    fn call_home(
        &mut self,
        id: &str,
        now: u64,
        cloud_id: &str,
        report: Option<&Report>,
    ) -> ReportDirective {
        let Some(instance) = self.instances.get_mut(id) else {
            return ReportDirective::Terminate;
        };
        if matches!(
            instance.state,
            InstanceState::Terminating | InstanceState::Terminated
        ) {
            // A rental thought lost has turned up, alive. Learn its ID so
            // the cloud can be told to end it.
            if instance.cloud_instance_id.is_none()
                && valid_cloud_id(cloud_id)
                && instance.cloud.is_some()
            {
                instance.cloud_instance_id = Some(cloud_id.to_string());
                instance.state = InstanceState::Terminating;
                instance.rented_at.get_or_insert(instance.created_at);
                instance.ended_at = None;
                self.save_instance(id);
            }
            return ReportDirective::Terminate;
        }
        let mut changed = false;
        let mut started = None;
        instance.last_report_at = Some(now);
        if instance.contact_at.is_none() {
            instance.contact_at = Some(now);
            changed = true;
            if !instance.model_id.is_empty() {
                started = instance.cloud.map(|cloud| (instance.model_key(), cloud));
            }
        }
        if instance.cloud_instance_id.is_none() && valid_cloud_id(cloud_id) {
            instance.cloud_instance_id = Some(cloud_id.to_string());
            changed = true;
        }
        if let Some(report) = report {
            if report.generation.is_some() && !instance.supports_reload {
                instance.supports_reload = true;
                changed = true;
            }
            if let Some(cuda) = report.cuda_major.filter(|&v| v > 0)
                && instance.reported_cuda_major != Some(cuda)
            {
                instance.reported_cuda_major = Some(cuda);
                changed = true;
            }
            if let Some(ref cuda_ver) = report.cuda_version
                && modelrelay_protocol::fleet_api::parse_cuda_version(cuda_ver).is_some()
                && instance.reported_cuda_version.as_deref() != Some(cuda_ver.as_str())
            {
                instance.reported_cuda_version = Some(cuda_ver.clone());
                changed = true;
            }
            if let Some(vram) = report.vram_gb.filter(|&v| v > 0)
                && instance.reported_vram_gb != Some(vram)
            {
                instance.reported_vram_gb = Some(vram);
                changed = true;
            }
            if let Some(count) = report.gpu_count.filter(|&v| v > 0)
                && instance.gpu_count == 0
            {
                instance.gpu_count = count;
                changed = true;
            }
            instance.last_report_generation = report.generation;
            // If the container is still running an older generation than the
            // relay's current assignment (e.g. just moved to Standby or
            // repurposed to a new model), instruct it to reload without letting
            // the stale generation overwrite current phase/detail/logs.
            let reported_gen = report.generation.unwrap_or(1);
            let stale_gen = reported_gen < instance.generation
                || (instance.state == InstanceState::Standby && report.phase != "standby");
            if stale_gen {
                if changed {
                    self.save_instance(id);
                }
                return ReportDirective::Reload;
            }
        }
        if matches!(
            instance.state,
            InstanceState::Requested | InstanceState::Provisioning
        ) {
            instance.state = InstanceState::Booting;
            instance.rented_at.get_or_insert(instance.created_at);
            instance.phase = Some("boot".to_string());
            instance.detail = Some("the container is up".to_string());
            changed = true;
        }
        if let Some(report) = report {
            let phase = clip(&report.phase, 40);
            if !phase.is_empty() && instance.phase.as_deref() != Some(phase.as_str()) {
                instance.phase = Some(phase);
                changed = true;
            }
            let detail = clip(&report.detail, 300);
            instance.detail = (!detail.is_empty()).then_some(detail);
            let log = clip_tail(&report.log, LOG_TAIL_CHARS);
            instance.log_tail = (!log.is_empty()).then_some(log);
        }
        // The cloud has started this one, so its run of failures is over.
        if let Some(key) = started {
            self.cloud_strikes.remove(&key);
        }
        if changed {
            self.save_instance(id);
        }
        ReportDirective::Ok
    }

    /// Records which offer a launch is about to try.
    fn aim(&mut self, id: &str, offer: &Offer, min_driver_cuda: Option<u32>, now: u64) {
        if let Some(instance) = self.instances.get_mut(id) {
            instance.rent_requested_at = Some(now);
            instance.cloud = Some(offer.cloud);
            instance.min_driver_cuda =
                min_driver_cuda.filter(|_| crate::cloud::filters_driver(offer.cloud));
            instance.offer_key = Some(offer.cooldown_key());
            instance.gpu = Some(offer.gpu.clone());
            instance.gpu_count = offer.gpu_count;
            instance.vram_gb = Some(offer.vram_gb);
            instance.cpu_cores = offer.cpu_cores;
            instance.ram_gb = offer.ram_gb;
            instance.max_hours = offer.max_hours;
            instance.region.clone_from(&offer.region);
            instance.offer_tier.clone_from(&offer.trust);
            instance.hourly_usd = offer.hourly_usd;
            instance.fixed_usd = offer.fixed_usd;
            self.save_instance(id);
        }
    }

    fn rented(&mut self, id: &str, offer: &Offer, rental: &Rental, now: u64) {
        let Some(instance) = self.instances.get_mut(id) else {
            return;
        };
        instance.cloud_instance_id = Some(rental.id.clone());
        instance.cloud_aux.clone_from(&rental.aux);
        instance.rented_at = Some(now);
        instance.assigned_at = Some(now);
        // The instance may have called home before the cloud answered.
        if instance.state == InstanceState::Requested {
            instance.state = InstanceState::Provisioning;
        }
        let instance = instance.clone();
        self.event(
            now,
            &instance.owner,
            "rented",
            None,
            Some(&instance),
            format!(
                "rented {} on {} at ${:.3}/h for {} (instance {}){}",
                offer.gpu_label(),
                offer.cloud.title(),
                offer.hourly_usd,
                instance.model_id,
                instance.id,
                match (&instance.hedge_for, &instance.replaces) {
                    (Some(slow), _) => format!(
                        ", beside instance {slow}, which has not called home; whichever serves first is kept"
                    ),
                    (None, Some(old)) => format!(
                        ", to take over from instance {old}, which serves the model as it was until this one serves"
                    ),
                    (None, None) => String::new(),
                },
            ),
        );
        self.save_instance(id);
    }

    fn mark_ready(&mut self, id: &str, now: u64) {
        let source_key = self
            .instances
            .get(id)
            .and_then(|instance| self.models.get(&instance.model_key()))
            .and_then(|model| reuse::source_cache_key(&model.spec));
        let Some(instance) = self.instances.get_mut(id) else {
            return;
        };
        if instance.state != InstanceState::Booting {
            return;
        }
        instance.state = InstanceState::Ready;
        instance.ready_at = Some(now);
        instance.initial_ready_at.get_or_insert(now);
        instance.phase = Some("ready".to_string());
        instance.detail = None;
        let model_id_copy = instance.model_id.clone();
        instance.record_cached_model(source_key.as_deref(), &model_id_copy);
        let instance = instance.clone();
        let note = self.notes.entry(instance.model_key()).or_default();
        note.failures = 0;
        note.retry_at = 0;
        note.last_error = None;
        note.blocked_until = None;
        note.hold = None;
        let took = now.saturating_sub(
            instance
                .assignment_started_at()
                .unwrap_or(instance.created_at),
        );
        let since_label = if instance.repurposes > 0 {
            "after reassignment"
        } else {
            "after rental"
        };
        self.event(
            now,
            &instance.owner,
            "ready",
            None,
            Some(&instance),
            format!(
                "instance {} is serving {} ({} {since_label})",
                instance.id,
                instance.model_id,
                duration_text(took)
            ),
        );
        self.save_instance(id);
    }

    pub(crate) fn mark_draining_with_target(
        &mut self,
        id: &str,
        reason: &str,
        target: DrainTarget,
        now: u64,
    ) -> (bool, bool) {
        let Some(instance) = self.instances.get_mut(id) else {
            return (false, false);
        };
        let idle = instance
            .worker
            .as_ref()
            .is_none_or(|worker| worker.in_flight == 0);
        let started_drain = match instance.state {
            InstanceState::Ready => {
                instance.state = InstanceState::Draining;
                instance.draining_at = Some(now);
                true
            }
            InstanceState::Draining => false,
            _ => return (false, false),
        };
        let changed = started_drain
            || instance.drain_target.as_ref() != Some(&target)
            || instance.end_reason.as_deref() != Some(reason);
        instance.end_reason = Some(reason.to_string());
        instance.drain_target = Some(target);
        if changed {
            let snapshot = instance.clone();
            self.event(
                now,
                &snapshot.owner,
                "draining",
                None,
                Some(&snapshot),
                format!("draining instance {}: {reason}", snapshot.id),
            );
            self.save_instance(id);
        }
        (started_drain, idle)
    }

    /// Closes an instance's record: the cloud agrees it is gone, or nothing
    /// was ever rented.
    pub(crate) fn close(&mut self, id: &str, now: u64) {
        let Some(instance) = self.instances.get_mut(id) else {
            return;
        };
        if instance.state == InstanceState::Terminated {
            return;
        }
        instance.state = InstanceState::Terminated;
        if instance.rented_at.is_some() {
            instance.ended_at.get_or_insert(now);
        }
        let close_at = instance.ended_at.unwrap_or(now);
        instance.close_current_assignment(close_at);
        let old_worker_hash = instance.worker_token_hash.take();
        let token_hash = instance.token_hash.clone();
        instance.worker_token_sealed = None;
        instance.drain_target = None;
        instance.standby_since = None;
        instance.worker = None;
        instance.remote = None;
        let instance = instance.clone();
        if let Some(hash) = old_worker_hash {
            self.worker_tokens.remove(&hash);
        }
        self.worker_tokens.remove(&token_hash);
        let ran = instance
            .rented_at
            .map_or(0, |at| instance.ended_at.unwrap_or(now).saturating_sub(at));
        let event_model = (!instance.model_id.is_empty())
            .then_some(instance.model_id.as_str())
            .or(instance.last_model_id.as_deref());
        self.event(
            now,
            &instance.owner,
            "ended",
            event_model,
            Some(&instance),
            format!(
                "instance {} ended after {}, about ${:.2}: {}",
                instance.id,
                duration_text(ran),
                instance.cost(now),
                instance
                    .end_reason
                    .as_deref()
                    .unwrap_or("no reason recorded")
            ),
        );
        self.save_instance(id);
    }

    /// Drops the oldest ended instances once there are too many.
    /// Deletes the keys and limits of retired scopes that have nothing left
    /// alive. Until then the keys are needed to end what they rented.
    fn forget_retired(&mut self, now: u64) {
        let done = self
            .retired
            .iter()
            .filter(|owner| !self.live().any(|instance| instance.owner == **owner))
            .cloned()
            .collect::<Vec<_>>();
        for owner in done {
            let scope = owner.clone();
            let keys = self
                .credentials
                .keys()
                .filter(|(holder, _)| *holder == scope)
                .cloned()
                .collect::<Vec<_>>();
            for key in keys {
                self.credentials.remove(&key);
                self.pending.push(Write::Delete(
                    RecordKind::Credential,
                    scoped_key(&key.0, key.1.as_str()),
                ));
            }
            if self.settings.remove(&scope).is_some() {
                self.pending
                    .push(Write::Delete(RecordKind::Settings, scoped_key(&scope, "")));
            }
            self.pending.push(Write::Delete(
                RecordKind::Meta,
                format!("{RETIRED_PREFIX}{owner}"),
            ));
            self.retired.remove(&owner);
            self.event(
                now,
                &scope,
                "scope_closed",
                None,
                None,
                "the scope's stored cloud keys and limits were deleted".to_string(),
            );
        }
    }

    fn prune_history(&mut self) {
        let mut ended = self
            .instances
            .values()
            .filter(|instance| instance.state == InstanceState::Terminated)
            .map(|instance| {
                (
                    instance.ended_at.unwrap_or(instance.created_at),
                    instance.id.clone(),
                )
            })
            .collect::<Vec<_>>();
        if ended.len() <= MAX_HISTORY {
            return;
        }
        ended.sort();
        let excess = ended.len() - MAX_HISTORY;
        for (_, id) in ended.into_iter().take(excess) {
            if let Some(instance) = self.instances.remove(&id) {
                self.tokens.remove(&instance.token_hash);
                if let Some(hash) = &instance.worker_token_hash {
                    self.worker_tokens.remove(hash);
                }
                self.worker_tokens.remove(&instance.token_hash);
                self.pending.push(Write::Delete(RecordKind::Instance, id));
            }
        }
    }
}

/// Whether text an instance sent could be a cloud's rental ID.
fn valid_cloud_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 80
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The first `limit` characters of `text`, without control characters.
fn clip(text: &str, limit: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(limit)
        .collect::<String>()
        .trim()
        .to_string()
}

/// The last `limit` characters of `text`, keeping line breaks.
fn clip_tail(text: &str, limit: usize) -> String {
    let clean = text
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect::<Vec<_>>();
    clean[clean.len().saturating_sub(limit)..]
        .iter()
        .collect::<String>()
        .trim()
        .to_string()
}

/// A duration as people say it: `"45s"`, `"12m"`, `"3h 5m"`.
#[must_use]
pub fn duration_text(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        _ => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
    }
}
