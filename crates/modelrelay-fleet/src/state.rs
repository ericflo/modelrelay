//! The fleet's records: what it stores, and how each is shown.

use modelrelay_protocol::admin_api::stored_account;
use modelrelay_protocol::fleet_api::{
    CloudKind, CredentialCheck, CredentialProvider, FleetEventView, FleetSettings, InstanceState,
    InstanceView, RuntimeKind, ScaleUpStatus, VirtualModelSpec, WarmLeaseView,
};
use serde::{Deserialize, Serialize};

use crate::cloud::{RentalState, filters_driver, per_gpu_host_minima};

/// Who owns a record: an account, by its ID. Every record belongs to exactly
/// one account, and nothing is kept for no account.
pub type Scope = String;

/// A virtual model's identity: its account and its model ID.
pub type ModelKey = (Scope, String);

/// The store key for a record that belongs to an account.
#[must_use]
pub fn scoped_key(owner: &Scope, id: &str) -> String {
    serde_json::json!([owner, id]).to_string()
}

/// A registered virtual model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRecord {
    /// The account it belongs to.
    #[serde(
        default = "stored_account::unnamed",
        deserialize_with = "stored_account::deserialize"
    )]
    pub owner: Scope,
    /// What was registered.
    pub spec: VirtualModelSpec,
    /// Unix seconds when it was first registered.
    pub created_at: u64,
    /// Unix seconds when it last changed.
    pub updated_at: u64,
    /// What its server last said of it. See [`Reported`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported: Option<Reported>,
}

/// What a model's server said of the model in its own model list, the last
/// time an instance served it. The relay's model list says the same while
/// no instance serves, so the model is described alike cold and warm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reported {
    /// The configuration it was said under ([`crate::runtime::fingerprint`]).
    /// Under another, it says nothing of the model.
    pub fingerprint: String,
    /// Unix seconds when it was taken down.
    pub at: u64,
    /// The fields, less those that belong to one run of the server.
    pub fields: serde_json::Map<String, serde_json::Value>,
}

/// Fields of a server's model list that belong to one run of the server,
/// or to one asking: they say nothing of the model once that run is over.
const PASSING_FIELDS: [&str; 7] = [
    "id",
    "object",
    "created",
    "permission",
    "status",
    "state",
    "virtual_model",
];

/// The least time between two rewrites of what a model's server says, for
/// a server whose answer never comes out the same twice.
const RELEARN_SECS: u64 = 300;

impl ModelRecord {
    /// Takes down what an instance's server says of the model, for the
    /// relay's model list to say while no instance serves. Returns whether
    /// the record changed and is to be saved.
    ///
    /// Only an instance started as the model is configured now is heard: one
    /// still serving the model as it was says nothing of the model as it is.
    pub(crate) fn learn(
        &mut self,
        fingerprint: &str,
        listing: &serde_json::Map<String, serde_json::Value>,
        now: u64,
    ) -> bool {
        if fingerprint != crate::runtime::fingerprint(&self.spec) {
            return false;
        }
        let fields = listing
            .iter()
            .filter(|(name, _)| !PASSING_FIELDS.contains(&name.as_str()))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<serde_json::Map<_, _>>();
        if fields.is_empty() {
            return false;
        }
        if let Some(known) = &self.reported
            && known.fingerprint == fingerprint
            && (known.fields == fields || now < known.at.saturating_add(RELEARN_SECS))
        {
            return false;
        }
        self.reported = Some(Reported {
            fingerprint: fingerprint.to_string(),
            at: now,
            fields,
        });
        true
    }

    /// What the relay's model list says of the model.
    #[must_use]
    pub fn listing(&self) -> crate::fleet::Listing {
        let fingerprint = crate::runtime::fingerprint(&self.spec);
        crate::fleet::Listing {
            set: self.spec.metadata.clone(),
            last: self
                .reported
                .as_ref()
                .filter(|reported| reported.fingerprint == fingerprint)
                .map(|reported| reported.fields.clone()),
            context_length: crate::runtime::configured_context(&self.spec),
        }
    }

    /// Its identity.
    #[must_use]
    pub fn key(&self) -> ModelKey {
        (self.owner.clone(), self.spec.model_id.clone())
    }
}

/// A stored credential. The secret is sealed.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct CredentialRecord {
    /// The account it belongs to.
    #[serde(
        default = "stored_account::unnamed",
        deserialize_with = "stored_account::deserialize"
    )]
    pub owner: Scope,
    /// Which provider it is for.
    pub provider: CredentialProvider,
    /// The secret, as [`crate::secrets::SecretBox::seal`] returned it.
    pub secret: String,
    /// The last four characters of the secret.
    pub hint: String,
    /// `SaladCloud` organization name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    /// `SaladCloud` project name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Whether the fleet may use it.
    pub enabled: bool,
    /// Unix seconds when it was last saved.
    pub updated_at: u64,
    /// The most recent verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check: Option<CredentialCheck>,
}

impl std::fmt::Debug for CredentialRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialRecord")
            .field("owner", &self.owner)
            .field("provider", &self.provider)
            .field("secret", &"<redacted>")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

/// An account's spending limits, as stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsRecord {
    /// The account they apply to.
    #[serde(
        default = "stored_account::unnamed",
        deserialize_with = "stored_account::deserialize"
    )]
    pub owner: Scope,
    /// The limits.
    pub settings: FleetSettings,
}

/// What the cloud last said about an instance's rental.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteView {
    /// Its state.
    pub state: RentalState,
    /// The cloud's own word for the state.
    pub status: String,
}

/// The managed worker of an instance, as the relay sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerLoad {
    /// The relay's ID for the worker.
    pub worker_id: String,
    /// Requests it is serving.
    pub in_flight: u32,
    /// Subset of in-flight requests from the orchestrator.
    pub agent_in_flight: u32,
    /// Latest client dispatch even if it finished between observations.
    pub last_client_at: Option<u64>,
    /// Whether the relay has stopped sending it new requests.
    pub draining: bool,
    /// What it says of the model it serves: the model's entry in its
    /// server's own model list, when the server has one.
    pub listing: Option<serde_json::Map<String, serde_json::Value>>,
}

impl WorkerLoad {
    pub(crate) fn scaling_load(&self, agentic: bool) -> u32 {
        if agentic {
            self.in_flight.saturating_sub(self.agent_in_flight)
        } else {
            self.in_flight
        }
    }
}

/// Container image and capacity requested from the scheduler before the container starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRequest {
    /// Container image reference sent to the provider.
    pub image: String,
    /// Requested CPU cores.
    pub min_cpu_cores: u32,
    /// Requested system RAM in GB.
    pub min_ram_gb: u32,
    /// Requested disk space in GB.
    pub disk_gb: u32,
}

const fn default_true_flag() -> bool {
    true
}

const fn default_generation() -> u64 {
    1
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_one_u64(value: &u64) -> bool {
    *value == 1
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

/// What happens to an instance once its in-flight requests finish draining.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DrainTarget {
    /// End the cloud rental.
    Terminate,
    /// Unload the model and hold the GPU warm in [`InstanceState::Standby`].
    Standby,
    /// Repurpose the instance directly to another virtual model (or reload an
    /// updated configuration of the same model) without ending the cloud rental.
    Reassign {
        /// Target virtual model ID.
        model_id: String,
        /// Allow replacing the container image in place on clouds that support
        /// it when the target model uses a different Docker image.
        #[serde(default = "default_true_flag")]
        allow_reimage: bool,
    },
}

/// One period during which a rented instance was assigned to a virtual model
/// (or parked in warm standby), for attributing spend across repurposed rentals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignmentSpan {
    /// Virtual model ID served during this span, or `None` for warm standby.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Unix seconds when this assignment started.
    pub from: u64,
    /// Unix seconds when this assignment ended (`None` while current).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<u64>,
}

/// One rented instance, live or historical.
///
/// The fields after `failed` are what the fleet observed this run. They are
/// not stored: after a restart they are observed again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceRecord {
    /// The fleet's ID for it.
    pub id: String,
    /// The account that pays for it.
    #[serde(
        default = "stored_account::unnamed",
        deserialize_with = "stored_account::deserialize"
    )]
    pub owner: Scope,
    /// The virtual model it serves.
    pub model_id: String,
    /// The runtime it runs.
    pub runtime: RuntimeKind,
    /// The spec fingerprint it was started under.
    pub fingerprint: String,
    /// The image and scheduler resources actually requested at launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_request: Option<ImageRequest>,
    /// Minimum CUDA driver major used to select the provider's rental.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_driver_cuda: Option<u32>,
    /// The name it carries on the cloud.
    pub name: String,
    /// SHA-256 of its join token.
    pub token_hash: String,
    /// The cloud it is rented from, once one is being asked.
    #[serde(default)]
    pub cloud: Option<CloudKind>,
    /// The cloud's ID for the rental.
    #[serde(default)]
    pub cloud_instance_id: Option<String>,
    /// A second handle the cloud needs at cleanup.
    #[serde(default)]
    pub cloud_aux: Option<String>,
    /// The offer's cooldown key, to avoid the same host after a failure.
    #[serde(default)]
    pub offer_key: Option<String>,
    /// Where it is in its life.
    pub state: InstanceState,
    /// The bootstrap script's word for what it is doing.
    #[serde(default)]
    pub phase: Option<String>,
    /// Detail for the phase.
    #[serde(default)]
    pub detail: Option<String>,
    /// The GPU.
    #[serde(default)]
    pub gpu: Option<String>,
    /// Number of GPUs.
    #[serde(default)]
    pub gpu_count: u32,
    /// Memory of each GPU, in GB.
    #[serde(default)]
    pub vram_gb: Option<u32>,
    /// Where the machine is.
    #[serde(default)]
    pub region: Option<String>,
    /// The listing's service tier, for comparing like rentals on the same cloud.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_tier: Option<String>,
    /// Dollars an hour.
    #[serde(default)]
    pub hourly_usd: f64,
    /// One-time dollars charged at rental.
    #[serde(default)]
    pub fixed_usd: f64,
    /// Unix seconds when the fleet decided to launch it.
    pub created_at: u64,
    /// Unix seconds just before asking for the selected rental.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rent_requested_at: Option<u64>,
    /// Unix seconds when the cloud accepted the rental.
    #[serde(default)]
    pub rented_at: Option<u64>,
    /// Unix seconds when the instance first reached the relay.
    #[serde(default)]
    pub contact_at: Option<u64>,
    /// Unix seconds when its worker first connected.
    #[serde(default)]
    pub ready_at: Option<u64>,
    /// Unix seconds when draining began.
    #[serde(default)]
    pub draining_at: Option<u64>,
    /// Unix seconds when the cloud was first asked to end it.
    #[serde(default)]
    pub ending_at: Option<u64>,
    /// Unix seconds when the cloud accepted the request to end it.
    #[serde(default)]
    pub ended_at: Option<u64>,
    /// Why it ended, or is ending.
    #[serde(default)]
    pub end_reason: Option<String>,
    /// True when it ended without doing its job.
    #[serde(default)]
    pub failed: bool,
    /// True when it failed in a way another machine would too: the fault is
    /// the model's, and says nothing against the host.
    #[serde(default)]
    pub model_fault: bool,
    /// The instance this one was rented beside, because that one was slow
    /// to start. Whichever of the two serves first is kept.
    #[serde(default)]
    pub hedge_for: Option<String>,
    /// The instance this one takes over from, when that one serves a
    /// configuration the model no longer has.
    #[serde(default)]
    pub replaces: Option<String>,
    /// Monotonically increasing assignment generation for this rental (starts
    /// at `1`; incremented each time the instance enters standby or is
    /// repurposed to another model or updated config).
    #[serde(default = "default_generation", skip_serializing_if = "is_one_u64")]
    pub generation: u64,
    /// True when the instance's stage-2 supervisor supports in-container
    /// `"reload"` directives (standby and in-place model switching).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_reload: bool,
    /// Sealed permanent instance bootstrap/report token (`MR_TOKEN`), kept so
    /// clouds that support in-place image swaps can re-provision the container
    /// under the same instance identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_token_sealed: Option<String>,
    /// Sealed per-assignment worker join token (`MR_WORKER_TOKEN`) for
    /// repurposed generations (`generation >= 2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_token_sealed: Option<String>,
    /// SHA-256 of the active per-assignment worker join token. On generation 1
    /// this defaults to `token_hash`; cleared while in warm standby and rotated
    /// on every repurpose so a departing model's worker cannot reconnect as the
    /// new model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_token_hash: Option<String>,
    /// Last virtual model served before entering warm standby or switching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model_id: Option<String>,
    /// What to do once draining completes (`None` means terminate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_target: Option<DrainTarget>,
    /// Unix seconds when the current model assignment began (used for boot
    /// timeouts after repurposing so a long-lived rental does not time out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_at: Option<u64>,
    /// Unix seconds when the instance first became ready on its initial cold
    /// boot (never overwritten on repurpose, so cold-start placement history
    /// stays accurate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_ready_at: Option<u64>,
    /// Unix seconds when the instance entered warm standby.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standby_since: Option<u64>,
    /// Number of times this rented instance was repurposed without ending the
    /// underlying cloud rental.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub repurposes: u32,
    /// Actual rented CPU cores, when known from the offer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,
    /// Actual rented system memory in GB, when known from the offer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_gb: Option<u32>,
    /// Actual rented disk space in GB, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gb: Option<u32>,
    /// Maximum rental duration in hours advertised by the provider, if capped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_hours: Option<u32>,
    /// CUDA driver major version observed by the bootstrap script on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_cuda_major: Option<u32>,
    /// Full `"major.minor"` CUDA driver version observed on the host (e.g. `"12.8"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_cuda_version: Option<String>,
    /// Per-GPU VRAM in GB observed by the bootstrap script on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_vram_gb: Option<u32>,
    /// Hash of Dockerfile setup instructions baked into the running container
    /// (for Dockerfile runtimes; `None` for stock runtime images).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_hash: Option<String>,
    /// Cache keys of model weight sources downloaded onto this instance's disk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cached_sources: Vec<String>,
    /// Virtual model IDs whose weights have been cached on this instance's disk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cached_models: Vec<String>,
    /// Chronological spans of models (or warm standby) served by this rental.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<AssignmentSpan>,

    /// Unix seconds of its last report.
    #[serde(skip)]
    pub last_report_at: Option<u64>,
    /// Assignment generation of its last report, when reported.
    #[serde(skip)]
    pub last_report_generation: Option<u64>,
    /// The end of its boot log.
    #[serde(skip)]
    pub log_tail: Option<String>,
    /// What the cloud last said about it.
    #[serde(skip)]
    pub remote: Option<RemoteView>,
    /// Listings in a row that did not include it.
    #[serde(skip)]
    pub missing: u32,
    /// Its worker, when connected.
    #[serde(skip)]
    pub worker: Option<WorkerLoad>,
    /// Unix seconds since which a ready instance has had no worker.
    #[serde(skip)]
    pub worker_lost_at: Option<u64>,
    /// Unix seconds of the last attempt to end it.
    #[serde(skip)]
    pub end_tried_at: Option<u64>,
    /// Attempts to end it that the cloud refused.
    #[serde(skip)]
    pub end_failures: u32,
}

impl InstanceRecord {
    /// The model it serves.
    #[must_use]
    pub fn model_key(&self) -> ModelKey {
        (self.owner.clone(), self.model_id.clone())
    }

    /// Container image currently loaded on this instance, when known.
    #[must_use]
    pub fn current_image(&self) -> Option<&str> {
        self.image_request.as_ref().map(|req| req.image.as_str())
    }

    /// Observed per-GPU VRAM when reported, falling back to the cloud quote.
    #[must_use]
    pub const fn effective_vram_gb(&self) -> Option<u32> {
        match self.reported_vram_gb {
            Some(vram) => Some(vram),
            None => self.vram_gb,
        }
    }

    /// Actual rented CPU cores, falling back to the launch request minimum.
    #[must_use]
    pub fn effective_cpu_cores(&self) -> Option<u32> {
        self.cpu_cores
            .or_else(|| self.image_request.as_ref().map(|req| req.min_cpu_cores))
    }

    /// Actual rented system memory in GB, falling back to the launch request minimum.
    #[must_use]
    pub fn effective_ram_gb(&self) -> Option<u32> {
        self.ram_gb
            .or_else(|| self.image_request.as_ref().map(|req| req.min_ram_gb))
    }

    /// Actual rented disk space in GB, falling back to the launch request.
    #[must_use]
    pub fn effective_disk_gb(&self) -> Option<u32> {
        self.disk_gb
            .or_else(|| self.image_request.as_ref().map(|req| req.disk_gb))
    }

    /// SHA-256 of the worker join token currently authorized for this instance.
    ///
    /// Returns `None` while the instance is parked in warm standby or no longer
    /// live, and uses the rotated `worker_token_hash` after repurposing.
    #[must_use]
    pub fn effective_worker_token_hash(&self) -> Option<&str> {
        if !self.state.is_live() || self.state == InstanceState::Standby {
            return None;
        }
        if let Some(hash) = self.worker_token_hash.as_deref() {
            return Some(hash);
        }
        (self.generation <= 1).then_some(self.token_hash.as_str())
    }

    /// Unix seconds when the current assignment started, falling back to the
    /// initial rental time for generation 1.
    #[must_use]
    pub const fn assignment_started_at(&self) -> Option<u64> {
        match self.assigned_at {
            Some(at) => Some(at),
            None => self.rented_at,
        }
    }

    /// Unix seconds when the instance first became ready on its original cold
    /// boot (unaffected by later repurposing).
    #[must_use]
    pub const fn cold_ready_at(&self) -> Option<u64> {
        if self.initial_ready_at.is_some() {
            self.initial_ready_at
        } else if self.repurposes == 0 {
            self.ready_at
        } else {
            None
        }
    }

    /// Target virtual model ID when draining for direct reassignment.
    #[must_use]
    pub fn reassign_target(&self) -> Option<&str> {
        match &self.drain_target {
            Some(DrainTarget::Reassign { model_id, .. }) => Some(model_id.as_str()),
            _ => None,
        }
    }

    /// Closes the latest open assignment span at `now`.
    pub fn close_current_assignment(&mut self, now: u64) {
        if let Some(last) = self.assignments.last_mut()
            && last.to.is_none()
        {
            last.to = Some(now.max(last.from));
        }
    }

    /// Starts a new assignment span (closing any previous open span at `now`).
    pub fn start_assignment(&mut self, model_id: Option<String>, now: u64) {
        self.close_current_assignment(now);
        self.assignments.push(AssignmentSpan {
            model_id,
            from: now,
            to: None,
        });
    }

    /// Records that a model's weights are now cached on this instance's disk.
    pub fn record_cached_model(&mut self, source_key: Option<&str>, model_id: &str) {
        if let Some(key) = source_key
            && !key.is_empty()
            && !self.cached_sources.iter().any(|existing| existing == key)
        {
            self.cached_sources.push(key.to_string());
        }
        if !model_id.is_empty()
            && !self
                .cached_models
                .iter()
                .any(|existing| existing == model_id)
        {
            self.cached_models.push(model_id.to_string());
        }
    }

    /// Clears cached disk weight metadata (e.g. after a cloud reimage that
    /// replaces ephemeral container storage).
    pub fn clear_disk_cache(&mut self) {
        self.cached_sources.clear();
        self.cached_models.clear();
    }

    /// Whether this provider received comparable image and host requirements.
    pub(crate) fn matches_launch_request(
        &self,
        resources: &ImageRequest,
        gpu_count: u32,
        min_driver_cuda: Option<u32>,
    ) -> bool {
        let Some(previous) = &self.image_request else {
            return false;
        };
        if self.gpu_count != gpu_count
            || (self.cloud.is_some_and(filters_driver) && self.min_driver_cuda != min_driver_cuda)
        {
            return false;
        }
        if self.cloud == Some(CloudKind::Runpod) {
            let per_gpu =
                |r: &ImageRequest| per_gpu_host_minima(gpu_count, r.min_cpu_cores, r.min_ram_gb);
            previous.image == resources.image
                && previous.disk_gb.max(20) == resources.disk_gb.max(20)
                && per_gpu(previous) == per_gpu(resources)
        } else {
            previous == resources
        }
    }

    /// The seconds it was billed for within `[from, to)`.
    #[must_use]
    pub fn billed_secs(&self, from: u64, to: u64, now: u64) -> u64 {
        let Some(start) = self.rented_at else {
            return 0;
        };
        let end = self.ended_at.unwrap_or(now);
        end.min(to).saturating_sub(start.max(from))
    }

    /// Dollars it cost within `[from, to)`. The one-time fee counts in the
    /// window the rental began in.
    #[must_use]
    pub fn cost_between(&self, from: u64, to: u64, now: u64) -> f64 {
        let Some(start) = self.rented_at else {
            return 0.0;
        };
        #[allow(clippy::cast_precision_loss)]
        let hours = self.billed_secs(from, to, now) as f64 / 3600.0;
        let fixed = if start >= from && start < to {
            self.fixed_usd
        } else {
            0.0
        };
        self.hourly_usd.mul_add(hours, fixed)
    }

    /// Dollars it has cost so far.
    #[must_use]
    pub fn cost(&self, now: u64) -> f64 {
        self.cost_between(0, u64::MAX, now)
    }

    /// The record as the API shows it.
    #[must_use]
    pub fn view(&self, now: u64) -> InstanceView {
        InstanceView {
            id: self.id.clone(),
            account_id: self.owner.clone(),
            model_id: self.model_id.clone(),
            runtime: self.runtime,
            image: self.current_image().map(str::to_string),
            last_model_id: self.last_model_id.clone(),
            reassign_to: self.reassign_target().map(str::to_string),
            standby_since: self.standby_since,
            repurposes: self.repurposes,
            cached_models: self.cached_models.clone(),
            cloud: self.cloud,
            cloud_instance_id: self.cloud_instance_id.clone(),
            name: self.name.clone(),
            state: self.state,
            phase: self.phase.clone(),
            detail: self.detail.clone(),
            gpu: self.gpu.clone(),
            gpu_count: self.gpu_count,
            vram_gb: self.vram_gb,
            reported_cuda_version: self
                .reported_cuda_version
                .clone()
                .or_else(|| self.reported_cuda_major.map(|major| format!("{major}.x"))),
            region: self.region.clone(),
            hourly_usd: self.hourly_usd,
            fixed_usd: self.fixed_usd,
            cost_usd: self.cost(now),
            created_at: self.created_at,
            rented_at: self.rented_at,
            ready_at: self.ready_at,
            ended_at: self.ended_at,
            end_reason: self.end_reason.clone(),
            failed: self.failed,
            worker_id: self.worker.as_ref().map(|worker| worker.worker_id.clone()),
            in_flight: self.worker.as_ref().map_or(0, |worker| worker.in_flight),
            outdated: false,
            log_tail: self.log_tail.clone(),
        }
    }
}

/// A line of the fleet's history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    /// A number that only grows.
    pub id: u64,
    /// Unix seconds.
    pub at: u64,
    /// The account it concerns.
    #[serde(
        default = "stored_account::unnamed",
        deserialize_with = "stored_account::deserialize"
    )]
    pub owner: Scope,
    /// A short machine-readable name, such as `"rented"`.
    pub kind: String,
    /// The virtual model it concerns.
    #[serde(default)]
    pub model_id: Option<String>,
    /// The instance it concerns.
    #[serde(default)]
    pub instance_id: Option<String>,
    /// The cloud it concerns.
    #[serde(default)]
    pub cloud: Option<CloudKind>,
    /// A sentence for people.
    pub message: String,
}

impl EventRecord {
    /// The record as the API shows it.
    #[must_use]
    pub fn view(&self) -> FleetEventView {
        FleetEventView {
            id: self.id,
            at: self.at,
            account_id: self.owner.clone(),
            kind: self.kind.clone(),
            model_id: self.model_id.clone(),
            instance_id: self.instance_id.clone(),
            cloud: self.cloud,
            message: self.message.clone(),
        }
    }
}

/// A stored TTL-bounded warm lease holding one or more virtual models warm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarmLeaseRecord {
    /// Unique lease identifier within `owner`.
    pub lease_id: String,
    /// Owning account ID.
    #[serde(
        default = "stored_account::unnamed",
        deserialize_with = "stored_account::deserialize"
    )]
    pub owner: Scope,
    /// Deduplicated model IDs originally requested by the caller.
    #[serde(default)]
    pub requested_models: Vec<String>,
    /// Canonical owning virtual model IDs held warm by this lease.
    pub models: Vec<String>,
    /// Requested model IDs that did not resolve to an enabled virtual model.
    #[serde(default)]
    pub unresolved_models: Vec<String>,
    /// Minimum warm instances requested per model.
    pub min_instances: u32,
    /// TTL in seconds requested at last upsert/renewal.
    pub ttl_secs: u64,
    /// Unix seconds when first created.
    pub created_at: u64,
    /// Unix seconds when last created/renewed.
    pub updated_at: u64,
    /// Unix seconds when this lease expires.
    pub expires_at: u64,
    /// Optional caller-supplied label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl WarmLeaseRecord {
    /// The lease as shown by the API at time `now`.
    #[must_use]
    pub fn view(&self, now: u64) -> WarmLeaseView {
        WarmLeaseView {
            lease_id: self.lease_id.clone(),
            account_id: self.owner.clone(),
            requested_models: self.requested_models.clone(),
            models: self.models.clone(),
            unresolved_models: self.unresolved_models.clone(),
            min_instances: self.min_instances,
            ttl_secs: self.ttl_secs,
            created_at: self.created_at,
            updated_at: self.updated_at,
            expires_at: self.expires_at,
            remaining_secs: self.expires_at.saturating_sub(now),
            reason: self.reason.clone(),
        }
    }
}

/// What the fleet remembers about a model between ticks. Not stored: after a
/// restart it starts fresh.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelNote {
    /// Internal inference still needs a slot and can bootstrap a cold brain,
    /// but cannot create further agent decisions.
    pub agent_queued: u32,
    /// Last tick's observation of demand for one more replica.
    pub scale_up: Option<ScaleUpStatus>,
    /// Unix seconds when a request last waited on or ran on the model.
    pub last_request_at: Option<u64>,
    /// Unix seconds since which it has had more instances than it needs.
    pub surplus_since: Option<u64>,
    /// In agentic mode, when each ready replica count above the target
    /// became surplus. Index n tracks the capacity provided by replica n + 1.
    pub ready_surplus_since: Vec<Option<u64>>,
    /// Launches in a row that failed.
    pub failures: u32,
    /// Unix seconds before which no new launch is tried.
    pub retry_at: u64,
    /// The latest failure, for the owner.
    pub last_error: Option<String>,
    /// Unix seconds until which requests are refused at once instead of queued.
    pub blocked_until: Option<u64>,
    /// A failure only the model's owner can remove. While it stands nothing
    /// is launched for the model; changing the model clears it.
    pub hold: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn instance(id: &str) -> InstanceRecord {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "owner": null,
            "model_id": "acme/chat",
            "runtime": "vllm",
            "fingerprint": "f",
            "name": format!("mr-test-{id}"),
            "token_hash": "h",
            "state": "requested",
            "created_at": 1000,
        }))
        .expect("instance")
    }

    fn model() -> ModelRecord {
        ModelRecord {
            owner: "acct".to_string(),
            spec: serde_json::from_value(serde_json::json!({
                "model_id": "acme/chat",
                "runtime": RuntimeKind::Vllm,
                "source": "org/model",
            }))
            .expect("spec"),
            created_at: 0,
            updated_at: 0,
            reported: None,
        }
    }

    fn fields(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        match value {
            serde_json::Value::Object(fields) => fields,
            other => panic!("not an object: {other}"),
        }
    }

    #[test]
    fn what_a_server_says_of_its_model_is_kept_less_what_belongs_to_one_run() {
        let mut model = model();
        let now = crate::runtime::fingerprint(&model.spec);
        assert_eq!(model.listing().last, None);

        let said = fields(serde_json::json!({
            "id": "acme/chat",
            "object": "model",
            "created": 1_765_000_000,
            "owned_by": "vllm",
            "root": "org/model",
            "max_model_len": 98304,
            "permission": [{"id": "modelperm-1", "created": 1_765_000_000}],
            "status": {"value": "loaded"},
            "state": "loaded",
        }));
        assert!(model.learn(&now, &said, 1000), "new: to be saved");
        let kept = fields(serde_json::json!({
            "owned_by": "vllm",
            "root": "org/model",
            "max_model_len": 98304,
        }));
        assert_eq!(model.listing().last, Some(kept.clone()));

        // vLLM stamps its list with the time and a new ID on every asking:
        // none of that is a change, and nothing is written for it.
        let mut again = said.clone();
        again.insert("created".to_string(), 1_765_000_030.into());
        again.insert("permission".to_string(), serde_json::json!([{"id": "x"}]));
        assert!(!model.learn(&now, &again, 1030));
        assert_eq!(model.reported.as_ref().map(|said| said.at), Some(1000));

        // A server that says nothing lasting teaches nothing, and what was
        // known stays.
        assert!(!model.learn(&now, &fields(serde_json::json!({"id": "acme/chat"})), 2000));
        assert_eq!(model.listing().last, Some(kept));
    }

    #[test]
    fn a_server_whose_answer_keeps_changing_is_written_down_now_and_then() {
        let mut model = model();
        let now = crate::runtime::fingerprint(&model.spec);
        let said = |load: u32| fields(serde_json::json!({"max_model_len": 4096, "load": load}));
        assert!(model.learn(&now, &said(1), 1000));
        assert!(!model.learn(&now, &said(2), 1005));
        assert!(!model.learn(&now, &said(3), 1000 + RELEARN_SECS - 1));
        assert!(model.learn(&now, &said(4), 1000 + RELEARN_SECS));
        assert_eq!(model.listing().last, Some(said(4)));
    }

    #[test]
    fn what_a_server_said_speaks_only_for_the_configuration_it_ran_under() {
        let mut model = model();
        let was = crate::runtime::fingerprint(&model.spec);
        let said = fields(serde_json::json!({"max_model_len": 196_608}));
        assert!(model.learn(&was, &said, 1000));

        // The owner doubles the context. The machine still serving the
        // model as it was is not heard on the model as it is.
        model.spec.context_length = Some(393_216);
        let listing = model.listing();
        assert_eq!(listing.last, None);
        assert_eq!(listing.context_length, Some(393_216));
        assert!(!model.learn(&was, &said, 5000));
        assert_eq!(model.listing().last, None);

        // Its replacement is, at once.
        let now = crate::runtime::fingerprint(&model.spec);
        let says = fields(serde_json::json!({"max_model_len": 393_216}));
        assert!(model.learn(&now, &says, 5001));
        assert_eq!(model.listing().last, Some(says.clone()));

        // The old machine, still serving beside it, does not talk over it.
        assert!(!model.learn(&was, &said, 9000));
        assert_eq!(model.listing().last, Some(says));

        // A change that restarts nothing leaves what was said standing:
        // what the owner sets for the list is given beside it.
        model.spec.scaling.idle_timeout_secs = 60;
        model.spec.metadata = fields(serde_json::json!({"reasoning": true}));
        let listing = model.listing();
        assert_eq!(
            listing.last,
            Some(fields(serde_json::json!({"max_model_len": 393_216})))
        );
        assert_eq!(listing.set, fields(serde_json::json!({"reasoning": true})));
    }

    #[test]
    fn a_model_stored_before_anything_was_kept_of_its_server_still_loads() {
        let stored = serde_json::json!({
            "owner": "acct",
            "spec": {"model_id": "m", "runtime": "vllm", "source": "org/model"},
            "created_at": 1,
            "updated_at": 2,
        });
        let model: ModelRecord = serde_json::from_value(stored).expect("record");
        assert_eq!(model.reported, None);
        assert!(model.spec.metadata.is_empty());
        // And is written back with neither, for a relay of before to read.
        let written = serde_json::to_value(&model).expect("json");
        assert_eq!(written.get("reported"), None, "{written}");
        assert_eq!(written["spec"].get("metadata"), None, "{written}");
    }

    #[test]
    fn cost_is_rate_times_time_plus_the_fee() {
        let mut record = instance("i-1");
        assert!(record.cost(5000).abs() < 1e-9);
        record.rented_at = Some(1000);
        record.hourly_usd = 0.72;
        record.fixed_usd = 0.10;
        assert!((record.cost(1000 + 1800) - 0.46).abs() < 1e-9);
        record.ended_at = Some(1000 + 3600);
        assert!((record.cost(999_999) - 0.82).abs() < 1e-9);
    }

    #[test]
    fn cost_splits_across_windows() {
        let mut record = instance("i-1");
        record.rented_at = Some(1000);
        record.ended_at = Some(1000 + 7200);
        record.hourly_usd = 1.0;
        record.fixed_usd = 0.5;
        let first = record.cost_between(0, 1000 + 3600, 99_999);
        let second = record.cost_between(1000 + 3600, u64::MAX, 99_999);
        assert!((first - 1.5).abs() < 1e-9);
        assert!((second - 1.0).abs() < 1e-9);
    }

    #[test]
    fn observed_fields_are_not_stored() {
        let mut record = instance("i-1");
        record.log_tail = Some("secret log".to_string());
        record.missing = 3;
        let stored = serde_json::to_value(&record).expect("json");
        assert!(stored.get("log_tail").is_none());
        let back: InstanceRecord = serde_json::from_value(stored).expect("back");
        assert_eq!(back.missing, 0);
    }

    #[test]
    fn scoped_keys_do_not_collide() {
        assert_ne!(
            scoped_key(&"a".to_string(), "b"),
            scoped_key(&"a\",\"b".to_string(), "")
        );
        assert_eq!(scoped_key(&"k".to_string(), "m"), "[\"k\",\"m\"]");
    }

    #[test]
    fn a_record_from_before_accounts_is_read_into_the_account_that_holds_them() {
        let model: ModelRecord = serde_json::from_value(serde_json::json!({
            "owner": null,
            "spec": { "model_id": "m", "runtime": "vllm", "source": "org/model" },
            "created_at": 1,
            "updated_at": 1,
        }))
        .expect("a record with no account");
        assert_eq!(model.owner, "relay");
        let settings: SettingsRecord = serde_json::from_value(serde_json::json!({
            "settings": FleetSettings::default(),
        }))
        .expect("a record that leaves the account out");
        assert_eq!(settings.owner, "relay");
    }
}
