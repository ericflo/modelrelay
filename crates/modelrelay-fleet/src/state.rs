//! The fleet's records: what it stores, and how each is shown.

use modelrelay_protocol::admin_api::stored_account;
use modelrelay_protocol::fleet_api::{
    CloudKind, CredentialCheck, CredentialProvider, FleetEventView, FleetSettings, InstanceState,
    InstanceView, RuntimeKind, VirtualModelSpec,
};
use serde::{Deserialize, Serialize};

use crate::cloud::RentalState;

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
}

impl ModelRecord {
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
    /// Whether the relay has stopped sending it new requests.
    pub draining: bool,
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
    /// Dollars an hour.
    #[serde(default)]
    pub hourly_usd: f64,
    /// One-time dollars charged at rental.
    #[serde(default)]
    pub fixed_usd: f64,
    /// Unix seconds when the fleet decided to launch it.
    pub created_at: u64,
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

    /// Unix seconds of its last report.
    #[serde(skip)]
    pub last_report_at: Option<u64>,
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
            cloud: self.cloud,
            cloud_instance_id: self.cloud_instance_id.clone(),
            name: self.name.clone(),
            state: self.state,
            phase: self.phase.clone(),
            detail: self.detail.clone(),
            gpu: self.gpu.clone(),
            gpu_count: self.gpu_count,
            vram_gb: self.vram_gb,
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

/// What the fleet remembers about a model between ticks. Not stored: after a
/// restart it starts fresh.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelNote {
    /// Unix seconds when a request last waited on or ran on the model.
    pub last_request_at: Option<u64>,
    /// Unix seconds since which it has had more instances than it needs.
    pub surplus_since: Option<u64>,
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
