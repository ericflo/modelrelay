//! What the HTTP layer asks of the fleet: registering virtual models,
//! storing cloud keys, and reading back instances, history and spend.

use std::time::Duration;

use futures_util::future::{FutureExt, join_all};
use modelrelay_protocol::fleet_api::{
    CloudKind, CredentialCheck, CredentialInput, CredentialProvider, CredentialView,
    CredentialsResponse, FleetEventsResponse, FleetHealth, FleetSettings, FleetTransferReport,
    InstanceState, InstanceView, InstancesResponse, LaunchInstanceRequest, OfferView,
    OffersResponse, OrchestratorMode, ReallocateInstanceRequest, ResourceConstraints, SkippedCloud,
    SpendSummary, VirtualModelSpec, VirtualModelState, VirtualModelStatus, VirtualModelView,
    VirtualModelsResponse, WarmLeaseRequest, WarmLeaseView, WarmLeasesResponse,
};
use modelrelay_protocol::workload_api::{
    AgenticAccountEntry, CloudStrikeView, FleetWakeKind, HostCooldownView, ModelNoteView,
};

use crate::cloud::{Need, caps_of};
use crate::driver;
use crate::fleet::{Fleet, Inner, LaunchOptions, RETIRED_PREFIX, RelayView, Write, event_key};
use crate::hosts;
use crate::reuse;
use crate::runtime;
use crate::secrets::random_hex;
use crate::spend::{spent_today, summarize};
use crate::state::{
    CredentialRecord, DrainTarget, EventRecord, InstanceRecord, ModelKey, ModelRecord, Scope,
    WarmLeaseRecord, scoped_key,
};
use crate::store::RecordKind;

/// Most virtual models one account may register.
const MAX_MODELS_PER_SCOPE: usize = 500;
/// Most active warm leases one account may hold simultaneously.
const MAX_LEASES_PER_SCOPE: usize = 64;
/// Shortest allowed warm lease TTL, in seconds.
const MIN_WARM_LEASE_TTL_SECS: u64 = 30;
/// Longest allowed warm lease TTL, in seconds (1 hour; callers renew while active).
const MAX_WARM_LEASE_TTL_SECS: u64 = 3600;
/// Maximum `min_instances` one warm lease may request per model.
const MAX_WARM_LEASE_MIN_INSTANCES: u32 = 8;
/// Offers shown in a preview.
const MAX_PREVIEW_OFFERS: usize = 30;

/// Which accounts a read covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scopes {
    /// One account.
    One(Scope),
    /// Every account. For the admin.
    All,
}

impl Scopes {
    fn covers(&self, owner: &Scope) -> bool {
        match self {
            Self::All => true,
            Self::One(scope) => scope == owner,
        }
    }
}

/// Why a request to the fleet was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// The request itself is wrong.
    BadRequest(String),
    /// There is no such thing.
    NotFound(String),
    /// The request conflicts with what exists.
    Conflict(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(message) | Self::NotFound(message) | Self::Conflict(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for ApiError {}

fn provider_note(provider: CredentialProvider) -> Option<String> {
    let note = match provider {
        CredentialProvider::Runpod | CredentialProvider::Vast => return None,
        CredentialProvider::Lium => {
            "Lium ends every rental after 24 hours at most; a model kept warm is replaced then."
        }
        CredentialProvider::Salad => {
            "Needs an organization and a project. Rents one GPU per instance, on machines that can be reclaimed."
        }
        CredentialProvider::Clore => {
            "Charges about $0.10 per rental on top of the hourly rate, and ends every rental after 24 hours at most."
        }
        CredentialProvider::Huggingface => {
            "Given to instances as HF_TOKEN, for gated and private models. Not a GPU cloud."
        }
    };
    Some(note.to_string())
}

fn credential_view(
    provider: CredentialProvider,
    record: Option<&CredentialRecord>,
) -> CredentialView {
    CredentialView {
        provider,
        title: provider.title().to_string(),
        configured: record.is_some(),
        enabled: record.is_some_and(|record| record.enabled),
        key_hint: record.map(|record| record.hint.clone()),
        organization: record.and_then(|record| record.organization.clone()),
        project: record.and_then(|record| record.project.clone()),
        updated_at: record.map(|record| record.updated_at),
        last_check: record.and_then(|record| record.last_check.clone()),
        note: provider_note(provider),
    }
}

/// The last four characters of a key, or nothing for a key too short to
/// show any of.
fn key_hint(key: &str) -> String {
    let chars = key.chars().collect::<Vec<_>>();
    if chars.len() < 12 {
        return "…".to_string();
    }
    format!("…{}", chars[chars.len() - 4..].iter().collect::<String>())
}

fn clean(text: Option<String>) -> Option<String> {
    text.map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

impl Inner {
    /// One successful observation authorizes at most one additional replica.
    /// Count reservations and incoming reassignments even between fleet ticks.
    pub(crate) fn check_scale_up(
        &self,
        key: &ModelKey,
        now: u64,
        hedge_for: Option<&str>,
        replaces: Option<&str>,
        fresh: Option<&RelayView>,
    ) -> Result<(), String> {
        let model = self
            .models
            .get(key)
            .ok_or_else(|| format!("unknown model {}", key.1))?;
        let scaling = &model.spec.scaling;
        if scaling.scale_up_sustain_secs == 0 {
            return Ok(());
        }
        let mut have = 0;
        let mut busy = 0_u32;
        let agentic = self
            .settings
            .get(&key.0)
            .is_some_and(|s| s.orchestrator_mode == OrchestratorMode::Agentic);
        let mut racing_boot = false;
        for i in self.live().filter(|i| i.owner == key.0) {
            if i.model_id == key.1 && i.state.is_capacity() {
                have += 1;
                if let Some(worker) = fresh.and_then(|view| view.workers.get(&i.id))
                    && !worker.draining
                {
                    busy = busy.saturating_add(worker.scaling_load(agentic));
                }
                if replaces == Some(&i.id) && i.fingerprint != runtime::fingerprint(&model.spec) {
                    return Ok(());
                }
                if hedge_for == Some(&i.id) {
                    let wait = match i.state {
                        InstanceState::Provisioning => scaling.hedge_after_secs,
                        InstanceState::Booting => scaling.boot_hedge_after_secs,
                        _ => 0,
                    };
                    racing_boot = wait > 0
                        && i.assignment_started_at()
                            .is_some_and(|start| now.saturating_sub(start) >= wait);
                }
            } else if i.state == InstanceState::Draining && i.reassign_target() == Some(&key.1) {
                have += 1;
            }
        }
        let leased = self
            .active_leased_minimums(now)
            .get(key)
            .copied()
            .unwrap_or(0);
        if have < scaling.min_instances.max(leased).max(1) || (have == 1 && racing_boot) {
            return Ok(());
        }
        let observed = self.outlooks.get(key).map(|outlook| &outlook.status);
        if have < scaling.max_instances
            && let Some(s) = observed
            && s.instances_ready + s.instances_starting == have
            && let Some(up) = s.scale_up.filter(|up| up.eligible)
        {
            if let Some(view) = fresh {
                let queued = model
                    .spec
                    .served_models()
                    .into_iter()
                    .map(|id| {
                        let served = (key.0.clone(), id);
                        let all = view.queued.get(&served).copied().unwrap_or(0);
                        if agentic {
                            all.saturating_sub(view.agent_queued.get(&served).copied().unwrap_or(0))
                        } else {
                            all
                        }
                    })
                    .fold(0_u32, u32::saturating_add);
                if queued.saturating_add(busy) < up.required_demand {
                    return Err(format!(
                        "demand for {} fell below the scale-up threshold",
                        key.1
                    ));
                }
            }
            return Ok(());
        }
        Err(format!(
            "{} is not eligible for another replica. Check the model's current scale_up status and wait for sustained demand.",
            key.1
        ))
    }
}

fn model_view(inner: &Inner, record: &ModelRecord, halt: Option<&str>) -> VirtualModelView {
    let status = inner.outlooks.get(&record.key()).map_or_else(
        || VirtualModelStatus {
            state: if !record.spec.enabled {
                VirtualModelState::Disabled
            } else if halt.is_some() {
                VirtualModelState::Blocked
            } else {
                VirtualModelState::Cold
            },
            instances_ready: 0,
            instances_starting: 0,
            queued_requests: 0,
            waiting_for_slot: false,
            in_flight_requests: 0,
            scale_up: None,
            scale_down: None,
            last_error: halt.map(str::to_string),
            last_request_at: None,
        },
        |outlook| outlook.status.clone(),
    );
    // The plan is from the start of the last tick. What has been rented and
    // what has failed since then is newer.
    let mut status = status;
    let (mut ready, mut starting) = (0_u32, 0_u32);
    for instance in inner
        .live()
        .filter(|instance| instance.owner == record.owner)
    {
        if instance.model_id == record.spec.model_id && instance.state.is_capacity() {
            if instance.state != InstanceState::Ready {
                starting += 1;
            } else if instance.worker.is_some() {
                ready += 1;
            }
        } else if instance.state == InstanceState::Draining
            && instance.reassign_target() == Some(record.spec.model_id.as_str())
        {
            starting += 1;
        }
    }
    if ready != status.instances_ready || starting != status.instances_starting {
        status.scale_up = None;
    }
    if ready != status.instances_ready {
        // A launch or drain since the last observation invalidates its advice.
        status.scale_down = None;
    }
    status.instances_ready = ready;
    status.instances_starting = starting;
    status.queued_requests = inner.queued.get(&record.key()).copied().unwrap_or(0);
    status.waiting_for_slot &= ready == 0 && starting == 0 && status.queued_requests > 0;
    status.state = match status.state {
        VirtualModelState::Disabled | VirtualModelState::Blocked => status.state,
        _ if ready > 0 => VirtualModelState::Ready,
        _ if starting > 0 => VirtualModelState::Starting,
        _ => VirtualModelState::Cold,
    };
    if status.last_error.is_none() {
        status.last_error = inner
            .notes
            .get(&record.key())
            .and_then(|note| note.last_error.clone());
    }
    let (mut warnings, command) = match runtime::plan(&record.spec) {
        Ok(plan) => (plan.warnings, Some(plan.command)),
        Err(problem) => (vec![problem], None),
    };
    if inner.usable_clouds(&record.owner).is_empty() {
        warnings.push(
            "No GPU cloud key is stored for this account yet, so nothing can be rented for it."
                .to_string(),
        );
    }
    VirtualModelView {
        spec: record.spec.clone(),
        account_id: record.owner.clone(),
        created_at: record.created_at,
        updated_at: record.updated_at,
        status,
        warnings,
        command,
    }
}

/// The provider whose key a transfer from `from` to `to` would leave
/// behind while instances rented with it are alive. A machine is ended with
/// the key that rented it, so that key has to be the one the account keeps.
fn key_left_behind(
    inner: &Inner,
    secrets: &crate::secrets::SecretBox,
    from: &Scope,
    to: &Scope,
) -> Option<CredentialProvider> {
    CredentialProvider::ALL.into_iter().find(|provider| {
        let (Some(moving), Some(staying), Some(cloud)) = (
            inner.credentials.get(&(from.clone(), *provider)),
            inner.credentials.get(&(to.clone(), *provider)),
            provider.cloud(),
        ) else {
            return false;
        };
        let rented = inner
            .live()
            .any(|instance| instance.owner == *from && instance.cloud == Some(cloud));
        let same = matches!(
            (secrets.open(&moving.secret), secrets.open(&staying.secret)),
            (Ok(moving), Ok(staying)) if moving == staying
        );
        rented && !same
    })
}

/// Moves `from`'s virtual models to `to`. Where both have one of the same
/// name, the one saved most recently is kept.
fn move_models(inner: &mut Inner, from: &Scope, to: &Scope, report: &mut FleetTransferReport) {
    let models = inner
        .models
        .keys()
        .filter(|(holder, _)| holder == from)
        .cloned()
        .collect::<Vec<_>>();
    for key in models {
        let Some(mut record) = inner.models.remove(&key) else {
            continue;
        };
        inner
            .pending
            .push(Write::Delete(RecordKind::Model, scoped_key(from, &key.1)));
        let theirs = (to.clone(), key.1.clone());
        for stale in [&key, &theirs] {
            inner.notes.remove(stale);
            inner.outlooks.remove(stale);
            inner.queued.remove(stale);
            inner.cloud_strikes.retain(|(model, _), _| model != stale);
        }
        match inner.models.get(&theirs) {
            Some(existing) if existing.updated_at >= record.updated_at => {
                report.models_kept.push(key.1);
                continue;
            }
            Some(_) => report.models_replaced.push(key.1),
            None => report.models_moved.push(key.1),
        }
        record.owner.clone_from(to);
        inner.models.insert(theirs.clone(), record);
        inner.save_model(&theirs);
    }
}

/// Moves `from`'s cloud keys to `to`, which keeps its own where it has one
/// for the same provider.
fn move_credentials(inner: &mut Inner, from: &Scope, to: &Scope, report: &mut FleetTransferReport) {
    for provider in CredentialProvider::ALL {
        let Some(mut record) = inner.credentials.remove(&(from.clone(), provider)) else {
            continue;
        };
        inner.pending.push(Write::Delete(
            RecordKind::Credential,
            scoped_key(from, provider.as_str()),
        ));
        let theirs = (to.clone(), provider);
        if inner.credentials.contains_key(&theirs) {
            report.credentials_kept.push(provider);
            continue;
        }
        record.owner.clone_from(to);
        inner.credentials.insert(theirs.clone(), record);
        inner.save_credential(&theirs);
        report.credentials_moved.push(provider);
    }
}

/// Moves `from`'s limits to `to`, unless `to` has saved its own.
fn move_settings(inner: &mut Inner, from: &Scope, to: &Scope, report: &mut FleetTransferReport) {
    let Some(settings) = inner.settings.remove(from) else {
        return;
    };
    inner
        .pending
        .push(Write::Delete(RecordKind::Settings, scoped_key(from, "")));
    if !inner.settings.contains_key(to) {
        inner.settings.insert(to.clone(), settings);
        inner.save_settings(to);
        report.settings_moved = true;
    }
}

/// Makes `from`'s instances and history `to`'s. The instances keep running.
fn move_instances_and_history(
    inner: &mut Inner,
    from: &Scope,
    to: &Scope,
    report: &mut FleetTransferReport,
) {
    let instances = inner
        .instances
        .values()
        .filter(|instance| instance.owner == *from)
        .map(|instance| instance.id.clone())
        .collect::<Vec<_>>();
    for id in instances {
        if let Some(instance) = inner.instances.get_mut(&id) {
            instance.owner.clone_from(to);
            if instance.state != InstanceState::Terminated {
                report.instances_moved.push(id.clone());
            }
        }
        inner.save_instance(&id);
    }
    let mut history = Vec::new();
    for event in &mut inner.events {
        if event.owner == *from {
            event.owner.clone_from(to);
            if let Ok(value) = serde_json::to_value(&*event) {
                history.push(Write::Put(RecordKind::Event, event_key(event.id), value));
            }
        }
    }
    inner.pending.extend(history);
}

impl Fleet {
    /// Whether the fleet can rent at all.
    #[must_use]
    pub fn health(&self) -> FleetHealth {
        let halt = self.halt();
        FleetHealth {
            enabled: halt.is_none(),
            reason: halt.map(str::to_string),
        }
    }

    /// The virtual models in `scopes`.
    pub async fn list_models(&self, scopes: &Scopes) -> VirtualModelsResponse {
        let halt = self.halt();
        let inner = self.state.lock().await;
        VirtualModelsResponse {
            data: inner
                .models
                .values()
                .filter(|model| scopes.covers(&model.owner))
                .map(|model| model_view(&inner, model, halt))
                .collect(),
            fleet: self.health(),
        }
    }

    /// One virtual model.
    pub async fn get_model(&self, owner: &Scope, model_id: &str) -> Option<VirtualModelView> {
        let inner = self.state.lock().await;
        inner
            .models
            .get(&(owner.clone(), model_id.to_string()))
            .map(|model| model_view(&inner, model, self.halt()))
    }

    /// Registers a virtual model, or replaces one. With `create`, a model
    /// that already exists is a conflict.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::BadRequest`] when the spec cannot be served, and
    /// [`ApiError::Conflict`] when `create` is set and the model exists.
    pub async fn put_model(
        &self,
        owner: &Scope,
        mut spec: VirtualModelSpec,
        create: bool,
    ) -> Result<VirtualModelView, ApiError> {
        spec.model_id = spec.model_id.trim().to_string();
        spec.source = spec.source.trim().to_string();
        runtime::apply_machine_defaults(&mut spec);
        spec.additional_models = spec
            .additional_models
            .into_iter()
            .map(|id| id.trim().to_string())
            .collect();
        spec.lora_modules = spec
            .lora_modules
            .into_iter()
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect();
        runtime::plan(&spec).map_err(ApiError::BadRequest)?;
        let now = self.now();
        let halt = self.halt();
        let view = self
            .with(|inner| {
                let key = (owner.clone(), spec.model_id.clone());
                let existing = inner.models.get(&key);
                if create && existing.is_some() {
                    return Err(ApiError::Conflict(format!(
                        "a virtual model named {} already exists",
                        spec.model_id
                    )));
                }
                let candidate_served = spec.served_models();
                for (other_key, other) in &inner.models {
                    if other_key.0 != *owner || *other_key == key {
                        continue;
                    }
                    let other_served = other.spec.served_models();
                    if let Some(clash) = candidate_served
                        .iter()
                        .find(|id| other_served.iter().any(|o| o == *id))
                    {
                        return Err(ApiError::Conflict(format!(
                            "model ID `{clash}` is already served by virtual model `{}`",
                            other.spec.model_id
                        )));
                    }
                }
                let mine = inner
                    .models
                    .keys()
                    .filter(|(scope, _)| scope == owner)
                    .count();
                if existing.is_none() && mine >= MAX_MODELS_PER_SCOPE {
                    return Err(ApiError::BadRequest(format!(
                        "an account may register at most {MAX_MODELS_PER_SCOPE} virtual models"
                    )));
                }
                let created = existing.is_none();
                let record = ModelRecord {
                    owner: owner.clone(),
                    created_at: existing.map_or(now, |model| model.created_at),
                    updated_at: now,
                    // Kept through a change: it speaks only for the
                    // configuration it was said under.
                    reported: existing.and_then(|model| model.reported.clone()),
                    spec,
                };
                let message = format!(
                    "{} virtual model {} ({})",
                    if created { "registered" } else { "updated" },
                    record.spec.model_id,
                    record.spec.runtime.title()
                );
                inner.models.insert(key.clone(), record);
                inner.save_model(&key);
                // A change may clear whatever was holding the model back.
                inner.notes.remove(&key);
                inner.outlooks.remove(&key);
                inner.cloud_strikes.retain(|(model, _), _| *model != key);
                let kind = if created {
                    "model_registered"
                } else {
                    "model_updated"
                };
                inner.event(now, owner, kind, Some(&key.1), None, message);
                Ok(model_view(inner, &inner.models[&key], halt))
            })
            .await?;
        self.publish().await;
        self.wake();
        Ok(view)
    }

    /// Removes a virtual model. Its instances are drained and ended.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::NotFound`] when there is no such model.
    pub async fn delete_model(&self, owner: &Scope, model_id: &str) -> Result<(), ApiError> {
        let now = self.now();
        self.with(|inner| {
            let key = (owner.clone(), model_id.to_string());
            if inner.models.remove(&key).is_none() {
                return Err(ApiError::NotFound(format!(
                    "there is no virtual model named {model_id}"
                )));
            }
            inner.pending.push(Write::Delete(
                RecordKind::Model,
                scoped_key(owner, model_id),
            ));
            inner.notes.remove(&key);
            inner.outlooks.remove(&key);
            inner.event(
                now,
                owner,
                "model_deleted",
                Some(model_id),
                None,
                format!("deleted virtual model {model_id}"),
            );
            Ok(())
        })
        .await?;
        self.publish().await;
        self.wake();
        Ok(())
    }

    /// Closes an account for good, as when an API key that was an account
    /// of its own is revoked. Its virtual models are removed, which ends its
    /// instances; its cloud keys and limits are deleted once nothing rented
    /// with them is alive. Returns how many models were removed.
    pub async fn retire_scope(&self, owner: &Scope) -> usize {
        let name = owner.clone();
        let now = self.now();
        let removed = self
            .with(|inner| {
                let keys = inner
                    .models
                    .keys()
                    .filter(|(holder, _)| holder == owner)
                    .cloned()
                    .collect::<Vec<_>>();
                let holds_anything = !keys.is_empty()
                    || inner.settings.contains_key(owner)
                    || inner.credentials.keys().any(|(holder, _)| holder == owner)
                    || inner.live().any(|instance| instance.owner == *owner);
                if !holds_anything {
                    return 0;
                }
                for key in &keys {
                    inner.models.remove(key);
                    inner.pending.push(Write::Delete(
                        RecordKind::Model,
                        scoped_key(owner, &key.1),
                    ));
                    inner.notes.remove(key);
                    inner.outlooks.remove(key);
                }
                let lease_keys = inner
                    .leases
                    .keys()
                    .filter(|(holder, _)| holder == owner)
                    .cloned()
                    .collect::<Vec<_>>();
                for lease_key in lease_keys {
                    inner.leases.remove(&lease_key);
                    inner.pending.push(Write::Delete(
                        RecordKind::Lease,
                        scoped_key(&lease_key.0, &lease_key.1),
                    ));
                }
                inner.pending.push(Write::Put(
                    RecordKind::Meta,
                    format!("{RETIRED_PREFIX}{name}"),
                    serde_json::Value::Bool(true),
                ));
                inner.retired.insert(name);
                inner.event(
                    now,
                    owner,
                    "scope_retired",
                    None,
                    None,
                    format!(
                        "the account was closed: {} virtual model(s) removed, its instances are being ended",
                        keys.len()
                    ),
                );
                keys.len()
            })
            .await;
        self.publish().await;
        self.wake();
        removed
    }

    /// Turns renting off for an account, as when its last API key is
    /// revoked: with no key nothing can ask for its models, so nothing
    /// should stay rented for them. What the account registered and stored
    /// is kept, and renting stays off until its owner turns it back on.
    /// Returns whether anything changed.
    pub async fn switch_off(&self, owner: &Scope, why: &str) -> bool {
        let now = self.now();
        let changed = self
            .with(|inner| {
                let holds_anything = inner.models.keys().any(|(holder, _)| holder == owner)
                    || inner.live().any(|instance| instance.owner == *owner);
                let mut settings = inner.settings_for(owner);
                if !holds_anything || !settings.enabled {
                    return false;
                }
                settings.enabled = false;
                inner.settings.insert(owner.clone(), settings);
                inner.save_settings(owner);
                inner.event(
                    now,
                    owner,
                    "renting_off",
                    None,
                    None,
                    format!("renting was turned off: {why}"),
                );
                true
            })
            .await;
        if changed {
            self.wake();
        }
        changed
    }

    /// How many virtual models each account has registered.
    pub async fn model_counts(&self) -> std::collections::BTreeMap<Scope, usize> {
        let inner = self.state.lock().await;
        let mut counts = std::collections::BTreeMap::new();
        for (owner, _) in inner.models.keys() {
            *counts.entry(owner.clone()).or_insert(0) += 1;
        }
        counts
    }

    /// Moves everything the fleet holds for the account `from` to the
    /// account `to`: virtual models, cloud keys, limits, instances and
    /// history.
    ///
    /// Where both hold the same thing, a virtual model is kept as it was
    /// saved most recently, and the account keeps its own cloud keys and
    /// its own limits. Instances keep running and serve the account.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::Conflict`] when either account was closed, or
    /// when instances are alive that were rented with a cloud key the
    /// account would not keep: without that key the fleet could not end
    /// them.
    pub async fn transfer(
        &self,
        from: &Scope,
        to: &Scope,
    ) -> Result<FleetTransferReport, ApiError> {
        if from == to {
            return Ok(FleetTransferReport::default());
        }
        let to_scope = to.clone();
        let now = self.now();
        let report = self
            .with(|inner| {
                if inner.retired.contains(to) {
                    return Err(ApiError::Conflict(format!(
                        "the account {to} was closed and cannot take anything over"
                    )));
                }
                if inner.retired.contains(from) {
                    return Err(ApiError::Conflict(
                        "that account was closed, and what it held is being removed".to_string(),
                    ));
                }
                if let Some(provider) = key_left_behind(inner, &self.secrets, from, &to_scope) {
                    return Err(ApiError::Conflict(format!(
                        "instances rented with the {title} key that would be left behind are \
                         still alive, and the account has a different {title} key: end them \
                         first",
                        title = provider.title()
                    )));
                }

                let mut report = FleetTransferReport::default();
                move_models(inner, from, &to_scope, &mut report);
                move_credentials(inner, from, &to_scope, &mut report);
                move_settings(inner, from, &to_scope, &mut report);
                move_instances_and_history(inner, from, &to_scope, &mut report);
                inner
                    .cloud_cooldowns
                    .retain(|(holder, _), _| holder != from);
                inner.listed_at.retain(|(holder, _), _| holder != from);
                inner.list_failed_at.retain(|(holder, _), _| holder != from);

                if !report.is_empty() {
                    let count = report.models_moved.len() + report.models_replaced.len();
                    inner.event(
                        now,
                        &to_scope,
                        "account_took_over",
                        None,
                        None,
                        format!(
                            "took over what the account {from} held: {count} virtual \
                             model(s), {} cloud key(s), {} running instance(s)",
                            report.credentials_moved.len(),
                            report.instances_moved.len()
                        ),
                    );
                }
                Ok(report)
            })
            .await?;
        if !report.is_empty() {
            self.publish().await;
            self.wake();
        }
        Ok(report)
    }

    /// Every credential slot of an account, stored or not. Secrets are never returned.
    pub async fn list_credentials(&self, owner: &Scope) -> CredentialsResponse {
        let inner = self.state.lock().await;
        CredentialsResponse {
            data: CredentialProvider::ALL
                .into_iter()
                .map(|provider| {
                    credential_view(provider, inner.credentials.get(&(owner.clone(), provider)))
                })
                .collect(),
        }
    }

    /// Stores a credential, or changes one. Leaving the key out keeps the
    /// stored key and changes the rest.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::BadRequest`] when a needed field is missing.
    pub async fn put_credential(
        &self,
        owner: &Scope,
        provider: CredentialProvider,
        input: CredentialInput,
    ) -> Result<CredentialView, ApiError> {
        let now = self.now();
        let api_key = match input.api_key.as_deref().map(str::trim) {
            Some("") => return Err(ApiError::BadRequest("the API key is empty".to_string())),
            Some(key) if key.len() > 4096 || key.chars().any(char::is_whitespace) => {
                return Err(ApiError::BadRequest(
                    "the API key must be one word of at most 4096 characters".to_string(),
                ));
            }
            other => other.map(str::to_string),
        };
        let view = self
            .with(|inner| {
                let key = (owner.clone(), provider);
                let existing = inner.credentials.get(&key).cloned();
                let (secret, hint, replaced) = match (&api_key, &existing) {
                    (Some(plain), _) => (self.secrets.seal(plain), key_hint(plain), true),
                    (None, Some(existing)) => {
                        (existing.secret.clone(), existing.hint.clone(), false)
                    }
                    (None, None) => {
                        return Err(ApiError::BadRequest("an API key is required".to_string()));
                    }
                };
                let earlier = existing.as_ref();
                let organization = clean(input.organization)
                    .or_else(|| earlier.and_then(|record| record.organization.clone()));
                let project = clean(input.project)
                    .or_else(|| earlier.and_then(|record| record.project.clone()));
                if provider == CredentialProvider::Salad
                    && (organization.is_none() || project.is_none())
                {
                    return Err(ApiError::BadRequest(
                        "SaladCloud needs an organization and a project".to_string(),
                    ));
                }
                let record = CredentialRecord {
                    owner: owner.clone(),
                    provider,
                    secret,
                    hint,
                    organization,
                    project,
                    enabled: input.enabled,
                    updated_at: now,
                    last_check: earlier
                        .filter(|_| !replaced)
                        .and_then(|record| record.last_check.clone()),
                };
                inner.credentials.insert(key.clone(), record);
                inner.save_credential(&key);
                if let Some(cloud) = provider.cloud() {
                    inner.cloud_cooldowns.remove(&(owner.clone(), cloud));
                }
                inner.event(
                    now,
                    owner,
                    "credential_saved",
                    None,
                    None,
                    format!("saved the {} key", provider.title()),
                );
                Ok(credential_view(provider, inner.credentials.get(&key)))
            })
            .await?;
        self.wake();
        Ok(view)
    }

    /// Removes a credential.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::Conflict`] while instances rented with it are
    /// alive: without the key the fleet could not end them.
    pub async fn delete_credential(
        &self,
        owner: &Scope,
        provider: CredentialProvider,
    ) -> Result<(), ApiError> {
        let now = self.now();
        self.with(|inner| {
            let key = (owner.clone(), provider);
            if !inner.credentials.contains_key(&key) {
                return Err(ApiError::NotFound(format!(
                    "no {} key is stored",
                    provider.title()
                )));
            }
            let in_use = provider.cloud().is_some_and(|cloud| {
                inner
                    .live()
                    .any(|instance| instance.owner == *owner && instance.cloud == Some(cloud))
            });
            if in_use {
                return Err(ApiError::Conflict(format!(
                    "instances rented with the {} key are still alive; end them first, or disable the key instead",
                    provider.title()
                )));
            }
            inner.credentials.remove(&key);
            inner.pending.push(Write::Delete(
                RecordKind::Credential,
                scoped_key(owner, provider.as_str()),
            ));
            inner.event(
                now,
                owner,
                "credential_deleted",
                None,
                None,
                format!("deleted the {} key", provider.title()),
            );
            Ok(())
        })
        .await
    }

    /// Asks the provider whether a stored key works, and remembers the answer.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::NotFound`] when no key is stored.
    pub async fn verify_credential(
        &self,
        owner: &Scope,
        provider: CredentialProvider,
    ) -> Result<CredentialView, ApiError> {
        let key = (owner.clone(), provider);
        let record = self
            .state
            .lock()
            .await
            .credentials
            .get(&key)
            .cloned()
            .ok_or_else(|| ApiError::NotFound(format!("no {} key is stored", provider.title())))?;
        let (ok, message, balance_usd) = match provider.cloud() {
            Some(cloud) => match self.client(owner, cloud).await {
                Ok(client) => {
                    match tokio::time::timeout(Duration::from_secs(45), client.check()).await {
                        Ok(Ok(account)) => (true, account.note, account.balance_usd),
                        Ok(Err(error)) => (false, error.to_string(), None),
                        Err(_) => (false, "the cloud did not answer in time".to_string(), None),
                    }
                }
                Err(error) => (false, error, None),
            },
            None => match self.secrets.open(&record.secret) {
                Ok(token) => self.check_hugging_face(&token).await,
                Err(error) => (false, error, None),
            },
        };
        let now = self.now();
        Ok(self
            .with(|inner| {
                if let Some(credential) = inner.credentials.get_mut(&key) {
                    credential.last_check = Some(CredentialCheck {
                        ok,
                        message,
                        balance_usd,
                        checked_at: now,
                    });
                    inner.save_credential(&key);
                }
                credential_view(provider, inner.credentials.get(&key))
            })
            .await)
    }

    async fn check_hugging_face(&self, token: &str) -> (bool, String, Option<f64>) {
        let url = format!("{}/api/whoami-v2", self.config.hf_url.trim_end_matches('/'));
        match self.http.get(url).bearer_auth(token).send().await {
            Ok(response) if response.status().is_success() => {
                let name = response
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|body| body.get("name")?.as_str().map(str::to_string));
                let message = name.map_or_else(
                    || "Token accepted.".to_string(),
                    |name| format!("Token accepted for {name}."),
                );
                (true, message, None)
            }
            Ok(response) => (
                false,
                format!("Hugging Face answered HTTP {}", response.status().as_u16()),
                None,
            ),
            Err(error) => (
                false,
                format!("could not reach Hugging Face: {error}"),
                None,
            ),
        }
    }

    /// An account's spending limits.
    pub async fn settings(&self, owner: &Scope) -> FleetSettings {
        self.state.lock().await.settings_for(owner)
    }

    /// Recover current fleet decisions on SSE subscription or overflow. Old
    /// manual commands and already resolved decisions must never be replayed.
    pub async fn pending_agent_wakes(&self, scopes: &Scopes) -> Vec<(ModelKey, FleetWakeKind)> {
        let inner = self.state.lock().await;
        inner
            .outlooks
            .iter()
            .filter(|((owner, _), _)| {
                scopes.covers(owner)
                    && inner.settings.get(owner).is_some_and(|s| {
                        s.enabled && s.orchestrator_mode == OrchestratorMode::Agentic
                    })
            })
            .flat_map(|(key, outlook)| {
                outlook
                    .agent
                    .wakes_since(&crate::planner::AgentAdvice::default())
                    .into_iter()
                    .map(|kind| (key.clone(), kind))
            })
            .collect()
    }

    /// Lists every account currently configured in [`OrchestratorMode::Agentic`],
    /// used by the multi-account hosted `modelrelay-agent` service to hydrate
    /// active Postgres-backed `pi-durable` sessions on startup.
    pub async fn agentic_accounts(&self) -> Vec<AgenticAccountEntry> {
        let inner = self.state.lock().await;
        let mut out: Vec<AgenticAccountEntry> = inner
            .settings
            .iter()
            .filter(|(_, s)| s.orchestrator_mode == OrchestratorMode::Agentic)
            .map(|(account_id, s)| AgenticAccountEntry {
                account_id: account_id.clone(),
                orchestrator_mode: s.orchestrator_mode,
                model_id: s.agentic.as_ref().and_then(|cfg| cfg.model_id.clone()),
            })
            .collect();
        out.sort_by(|a, b| a.account_id.cmp(&b.account_id));
        out
    }

    /// Changes an account's spending limits and orchestration settings.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::BadRequest`] when a limit or agentic setting is out of range.
    #[allow(clippy::too_many_lines)]
    pub async fn put_settings(
        &self,
        owner: &Scope,
        mut settings: FleetSettings,
    ) -> Result<FleetSettings, ApiError> {
        let money = |value: f64| value.is_finite() && (0.0..=1_000_000.0).contains(&value);
        if settings.max_instances > 1000 {
            return Err(ApiError::BadRequest(
                "the instance limit must be at most 1000".to_string(),
            ));
        }
        if settings.warm_spare_max_instances > 1000 {
            return Err(ApiError::BadRequest(
                "warm_spare_max_instances must be at most 1000".to_string(),
            ));
        }
        if settings.warm_spare_ttl_secs > 604_800 {
            return Err(ApiError::BadRequest(
                "warm_spare_ttl_secs must be at most 604800 seconds (7 days)".to_string(),
            ));
        }
        if !money(settings.max_hourly_usd)
            || !money(settings.max_instance_hourly_usd)
            || settings
                .daily_budget_usd
                .is_some_and(|budget| !money(budget))
        {
            return Err(ApiError::BadRequest(
                "spending limits must be dollar amounts of zero or more".to_string(),
            ));
        }
        if let Some(agentic) = settings.agentic.as_mut() {
            agentic.model_id = clean(agentic.model_id.take());
            agentic.thinking_level =
                clean(agentic.thinking_level.take()).map(|lvl| lvl.to_ascii_lowercase());
            agentic.instructions = clean(agentic.instructions.take());
            if agentic.on_demand_cooldown_secs > 3600 {
                return Err(ApiError::BadRequest(
                    "agentic on_demand_cooldown_secs must be at most 3600 seconds".to_string(),
                ));
            }
            if let Some(level) = agentic.thinking_level.as_deref()
                && !matches!(
                    level,
                    "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
                )
            {
                return Err(ApiError::BadRequest(format!(
                    "unknown thinking_level `{level}`; expected one of off, minimal, low, medium, high, xhigh, max"
                )));
            }
            if agentic
                .instructions
                .as_ref()
                .is_some_and(|text| text.len() > 16 * 1024)
            {
                return Err(ApiError::BadRequest(
                    "agentic instructions must be at most 16 KiB".to_string(),
                ));
            }
        }
        let now = self.now();
        let saved = self
            .with(|inner| {
                inner.settings.insert(owner.clone(), settings.clone());
                inner.save_settings(owner);
                let mode_note = match settings.orchestrator_mode {
                    OrchestratorMode::Deterministic => String::new(),
                    OrchestratorMode::Agentic => {
                        let model = settings
                            .agentic
                            .as_ref()
                            .and_then(|cfg| cfg.model_id.as_deref())
                            .unwrap_or("unset");
                        format!("; orchestrator=agentic (model: {model})")
                    }
                };
                let spare_note = if !settings.reuse_instances {
                    "; instance reuse off".to_string()
                } else if settings.warm_spare_max_instances == 0 || settings.warm_spare_ttl_secs == 0
                {
                    "; warm spares off".to_string()
                } else {
                    format!(
                        "; warm spares up to {} for {}s",
                        settings.warm_spare_max_instances, settings.warm_spare_ttl_secs
                    )
                };
                inner.event(
                    now,
                    owner,
                    "settings_saved",
                    None,
                    None,
                    format!(
                        "fleet limits set: {} instances, ${:.2}/h in all, ${:.2}/h each{}{}{spare_note}{mode_note}",
                        settings.max_instances,
                        settings.max_hourly_usd,
                        settings.max_instance_hourly_usd,
                        settings
                            .daily_budget_usd
                            .map_or_else(String::new, |budget| format!(", ${budget:.2} a day")),
                        if settings.enabled {
                            ""
                        } else {
                            "; renting is off"
                        }
                    ),
                );
                settings
            })
            .await;
        self.publish().await;
        self.wake();
        Ok(saved)
    }

    /// Imperatively spins up one GPU instance for a registered virtual model,
    /// enforcing every account spending limit and kill switch. Used by both
    /// operators and the optional `pi-durable` agentic workload manager.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::BadRequest`] for invalid launch parameters,
    /// [`ApiError::NotFound`] when the virtual model does not exist, and
    /// [`ApiError::Conflict`] when fleet limits, kill switches, or cloud stock
    /// prevent launching.
    #[allow(clippy::too_many_lines)]
    pub async fn launch_manual(
        &self,
        owner: &Scope,
        req: LaunchInstanceRequest,
    ) -> Result<InstanceView, ApiError> {
        enum LaunchDecision {
            ReuseSpare {
                instance_id: String,
                mode: reuse::ReuseMode,
            },
            RentFresh {
                price_cap: f64,
                hedge_for: Option<String>,
                replaces: Option<String>,
            },
        }

        let model_id = req.model_id.trim().to_string();
        if model_id.is_empty() {
            return Err(ApiError::BadRequest("model_id is required".to_string()));
        }
        if let Some(cap) = req.max_hourly_usd
            && (!cap.is_finite() || cap < 0.01)
        {
            return Err(ApiError::BadRequest(
                "max_hourly_usd must be a finite dollar amount of at least 0.01".to_string(),
            ));
        }
        if let Some(reason) = self.halt() {
            return Err(ApiError::Conflict(reason.to_string()));
        }
        let now = self.now();
        let offer_id = clean(req.offer_id);
        let reason_text = clean(req.reason);

        let (key, decision) = {
            let inner = self.state.lock().await;
            let key = inner.resolve_model_key(owner, &model_id).ok_or_else(|| {
                ApiError::NotFound(format!("there is no virtual model named {model_id}"))
            })?;
            let model_id = key.1.clone();
            let model = inner.models.get(&key).ok_or_else(|| {
                ApiError::NotFound(format!("there is no virtual model named {model_id}"))
            })?;
            let settings = inner.settings_for(owner);
            if !settings.enabled {
                return Err(ApiError::Conflict(
                    "renting is turned off for this account".to_string(),
                ));
            }
            if !model.spec.enabled {
                return Err(ApiError::Conflict(format!(
                    "virtual model {model_id} is disabled"
                )));
            }
            if let Some(budget) = settings.daily_budget_usd {
                let mine = inner
                    .instances
                    .values()
                    .filter(|instance| instance.owner == *owner);
                if spent_today(mine, now) >= budget {
                    return Err(ApiError::Conflict(
                        "today's spending budget is used up".to_string(),
                    ));
                }
            }
            if let Some(cloud) = req.cloud {
                if !model.spec.constraints.clouds.is_empty()
                    && !model.spec.constraints.clouds.contains(&cloud)
                {
                    return Err(ApiError::BadRequest(format!(
                        "{} is not among the clouds allowed for {model_id}",
                        cloud.title()
                    )));
                }
                if !inner.usable_clouds(owner).contains(&cloud) {
                    return Err(ApiError::BadRequest(format!(
                        "no enabled {} credential is configured for this account",
                        cloud.title()
                    )));
                }
            }
            // A launch may narrow the model's substring filters, never replace
            // them with an unrelated card, including when claiming standby.
            let allowed = &model.spec.constraints.gpu_models;
            if !allowed.is_empty()
                && let Some(gpus) = &req.gpu_models
                && gpus
                    .iter()
                    .any(|gpu| crate::cloud::rank::gpu_name_reason(gpu, allowed).is_some())
            {
                return Err(ApiError::BadRequest(format!(
                    "requested GPUs must match the GPU allow-list for {model_id}"
                )));
            }
            if let Some(ref target) = req.hedge_for
                && !inner.instances.get(target).is_some_and(|i| {
                    i.owner == *owner && i.model_id == model_id && i.state.is_live()
                })
            {
                return Err(ApiError::BadRequest(format!(
                    "hedge_for instance {target} is not a live instance of {model_id}"
                )));
            }
            if let Some(ref target) = req.replaces
                && !inner.instances.get(target).is_some_and(|i| {
                    i.owner == *owner && i.model_id == model_id && i.state.is_live()
                })
            {
                return Err(ApiError::BadRequest(format!(
                    "replaces instance {target} is not a live instance of {model_id}"
                )));
            }

            if req.autoscale {
                inner
                    .check_scale_up(
                        &key,
                        now,
                        req.hedge_for.as_deref(),
                        req.replaces.as_deref(),
                        None,
                    )
                    .map_err(ApiError::Conflict)?;
            }
            // When allowed, claim a compatible warm Standby spare before
            // renting a new GPU (uses no extra slot or hourly budget).
            let reusable_spare = if req.reuse_standby
                && settings.reuse_instances
                && offer_id.is_none()
                && req.hedge_for.is_none()
                && let Ok(target_plan) = runtime::plan(&model.spec)
            {
                let mut effective_spec = model.spec.clone();
                if let Some(cloud) = req.cloud {
                    effective_spec.constraints.clouds = vec![cloud];
                }
                if let Some(ref gpus) = req.gpu_models
                    && !gpus.is_empty()
                {
                    effective_spec.constraints.gpu_models.clone_from(gpus);
                }
                if let Some(cap) = req.max_hourly_usd {
                    effective_spec.constraints.max_hourly_usd = Some(
                        effective_spec
                            .constraints
                            .max_hourly_usd
                            .map_or(cap, |existing| existing.min(cap)),
                    );
                }
                let fp = runtime::fingerprint(&model.spec);
                let driver_floor = driver::floor(inner.instances.values().filter(|instance| {
                    instance.owner == key.0
                        && instance.model_id == key.1
                        && instance.fingerprint == fp
                        && instance
                            .image_request
                            .as_ref()
                            .is_none_or(|r| r.image == target_plan.image)
                }));
                let spares = inner
                    .live()
                    .filter(|i| i.owner == *owner && i.state == InstanceState::Standby);
                reuse::rank_reusable(
                    spares,
                    &effective_spec,
                    &target_plan,
                    &settings,
                    driver_floor,
                    true,
                    now,
                )
                .into_iter()
                .next()
                .map(|(inst, mode)| (inst.id.clone(), mode))
            } else {
                None
            };

            if let Some((instance_id, mode)) = reusable_spare {
                (key, LaunchDecision::ReuseSpare { instance_id, mode })
            } else {
                let live_active = inner
                    .live()
                    .filter(|instance| {
                        instance.owner == *owner && instance.state != InstanceState::Terminating
                    })
                    .collect::<Vec<_>>();
                let active_count = u32::try_from(live_active.len()).unwrap_or(u32::MAX);
                if active_count >= settings.max_instances {
                    return Err(ApiError::Conflict(format!(
                        "the account's instance limit ({}) is reached",
                        settings.max_instances
                    )));
                }
                let committed_hourly = live_active
                    .iter()
                    .map(|instance| instance.hourly_usd)
                    .sum::<f64>();
                let remaining_hourly = settings.max_hourly_usd - committed_hourly;
                if remaining_hourly < 0.01 {
                    return Err(ApiError::Conflict(
                        "the account's hourly spending limit is reached".to_string(),
                    ));
                }
                let per_instance = model
                    .spec
                    .constraints
                    .max_hourly_usd
                    .unwrap_or(settings.max_instance_hourly_usd)
                    .min(settings.max_instance_hourly_usd);
                let requested_cap = req.max_hourly_usd.unwrap_or(per_instance);
                let cap = requested_cap.min(per_instance).min(remaining_hourly);
                if cap < 0.01 {
                    return Err(ApiError::Conflict(
                        "no hourly spending headroom remains for another instance".to_string(),
                    ));
                }
                let decision = LaunchDecision::RentFresh {
                    price_cap: cap,
                    hedge_for: req.hedge_for,
                    replaces: req.replaces,
                };
                (key, decision)
            }
        };

        let result = match decision {
            LaunchDecision::ReuseSpare { instance_id, mode } => {
                let why = reason_text.unwrap_or_else(|| {
                    format!("claimed warm standby instance ({})", mode.as_str())
                });
                self.repurpose(&instance_id, key, mode, &why, req.autoscale)
                    .await
                    .map_err(ApiError::Conflict)?
            }
            LaunchDecision::RentFresh {
                price_cap,
                hedge_for,
                replaces,
            } => self
                .launch_with_options(
                    key,
                    LaunchOptions {
                        autoscale: req.autoscale,
                        price_cap,
                        hedge_for,
                        replaces,
                        cloud: req.cloud,
                        gpu_models: req.gpu_models,
                        offer_id,
                        reason: reason_text,
                    },
                )
                .await
                .map_err(ApiError::Conflict)?,
        };
        self.publish().await;
        self.wake();
        Ok(result)
    }

    /// Dynamically reallocates an existing live GPU instance to another
    /// registered virtual model (or reloads its current model's updated
    /// configuration) without ending the cloud rental.
    ///
    /// If the instance is idle or in warm standby, repurposing begins
    /// immediately; if it is currently serving in-flight requests, it enters
    /// graceful draining and repurposes as soon as those requests complete.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::BadRequest`] when `model_id` is empty,
    /// [`ApiError::NotFound`] when the instance or model does not exist, and
    /// [`ApiError::Conflict`] when the instance cannot safely serve the target
    /// model (incompatible hardware/image/limits/state).
    #[allow(clippy::too_many_lines)]
    pub async fn reallocate_instance(
        &self,
        scopes: &Scopes,
        instance_id: &str,
        req: ReallocateInstanceRequest,
    ) -> Result<InstanceView, ApiError> {
        enum ReallocStep {
            RepurposeNow {
                key: crate::state::ModelKey,
                mode: reuse::ReuseMode,
            },
            DrainFirst {
                needs_relay_drain: bool,
            },
        }

        let target_model_id = req.model_id.trim().to_string();
        if target_model_id.is_empty() {
            return Err(ApiError::BadRequest("model_id is required".to_string()));
        }
        if let Some(reason) = self.halt() {
            return Err(ApiError::Conflict(reason.to_string()));
        }
        let now = self.now();
        let why = req
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("reallocated by operator")
            .to_string();

        let fresh = if req.autoscale {
            Some(self.relay.observe().await)
        } else {
            None
        };
        let step = self
            .with(|inner| {
                let Some(instance) = inner
                    .instances
                    .get(instance_id)
                    .filter(|instance| scopes.covers(&instance.owner))
                    .cloned()
                else {
                    return Err(ApiError::NotFound(format!(
                        "there is no instance {instance_id}"
                    )));
                };
                if !matches!(
                    instance.state,
                    InstanceState::Standby
                        | InstanceState::Ready
                        | InstanceState::Draining
                        | InstanceState::Booting
                ) {
                    return Err(ApiError::Conflict(format!(
                        "instance {instance_id} cannot be reallocated while {}",
                        instance.state.as_str()
                    )));
                }
                let owner = instance.owner.clone();
                let settings = inner.settings_for(&owner);
                if !settings.enabled {
                    return Err(ApiError::Conflict(
                        "renting is turned off for this account".to_string(),
                    ));
                }
                if let Some(budget) = settings.daily_budget_usd {
                    let mine = inner.instances.values().filter(|i| i.owner == owner);
                    if spent_today(mine, now) >= budget {
                        return Err(ApiError::Conflict(
                            "today's spending budget is used up".to_string(),
                        ));
                    }
                }
                let key = inner
                    .resolve_model_key(&owner, &target_model_id)
                    .ok_or_else(|| {
                        ApiError::NotFound(format!(
                            "there is no virtual model named {target_model_id}"
                        ))
                    })?;
                let target_model_id = key.1.clone();
                let model = inner.models.get(&key).cloned().ok_or_else(|| {
                    ApiError::NotFound(format!(
                        "there is no virtual model named {target_model_id}"
                    ))
                })?;
                if !model.spec.enabled {
                    return Err(ApiError::Conflict(format!(
                        "virtual model {target_model_id} is disabled"
                    )));
                }
                if req.autoscale {
                    inner.check_scale_up(&key, now, None, None, fresh.as_ref()).map_err(ApiError::Conflict)?;
                }
                let target_plan = runtime::plan(&model.spec).map_err(ApiError::BadRequest)?;
                let fp = runtime::fingerprint(&model.spec);
                let driver_floor = driver::floor(inner.instances.values().filter(|i| {
                    i.owner == key.0
                        && i.model_id == key.1
                        && i.fingerprint == fp
                        && i.image_request
                            .as_ref()
                            .is_none_or(|r| r.image == target_plan.image)
                }));
                let mode = reuse::check_reuse(
                    &instance,
                    &model.spec,
                    &target_plan,
                    &settings,
                    driver_floor,
                    req.allow_reimage,
                    now,
                )
                .map_err(|reason| {
                    ApiError::Conflict(format!(
                        "instance {instance_id} cannot be reallocated to {target_model_id}: {reason}"
                    ))
                })?;
                let in_flight = instance.worker.as_ref().map_or(0, |w| w.in_flight);
                if matches!(
                    instance.state,
                    InstanceState::Standby | InstanceState::Booting
                ) || in_flight == 0
                {
                    Ok(ReallocStep::RepurposeNow { key, mode })
                } else {
                    let (started_drain, _) = inner.mark_draining_with_target(
                        instance_id,
                        &why,
                        DrainTarget::Reassign {
                            model_id: target_model_id.clone(),
                            allow_reimage: req.allow_reimage,
                        },
                        now,
                    );
                    Ok(ReallocStep::DrainFirst {
                        needs_relay_drain: started_drain,
                    })
                }
            })
            .await?;

        let view = match step {
            ReallocStep::RepurposeNow { key, mode } => self
                .repurpose(instance_id, key, mode, &why, req.autoscale)
                .await
                .map_err(ApiError::Conflict)?,
            ReallocStep::DrainFirst { needs_relay_drain } => {
                if needs_relay_drain {
                    let timeout = Duration::from_secs(self.config.planner.drain_secs);
                    self.relay.drain(instance_id, timeout).await;
                }
                self.get_instance(scopes, instance_id)
                    .await
                    .ok_or_else(|| {
                        ApiError::NotFound(format!("there is no instance {instance_id}"))
                    })?
            }
        };
        self.publish().await;
        self.wake();
        Ok(view)
    }

    /// Unloads an instance's current model and parks the rented GPU in warm
    /// standby awaiting reuse before its standby TTL expires.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::NotFound`] when no such instance exists in `scopes`,
    /// or [`ApiError::Conflict`] when warm standby is disabled or the instance
    /// cannot enter standby in its current state.
    pub async fn park_instance_standby(
        &self,
        scopes: &Scopes,
        instance_id: &str,
        reason: Option<&str>,
    ) -> Result<InstanceView, ApiError> {
        enum StandbyStep {
            AlreadyStandby,
            EnterNow,
            DrainFirst { needs_relay_drain: bool },
        }

        let now = self.now();
        let why = reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("parked in warm standby by operator");

        let step = self
            .with(|inner| {
                let Some(instance) = inner
                    .instances
                    .get(instance_id)
                    .filter(|instance| scopes.covers(&instance.owner))
                    .cloned()
                else {
                    return Err(ApiError::NotFound(format!(
                        "there is no instance {instance_id}"
                    )));
                };
                if instance.state == InstanceState::Standby {
                    return Ok(StandbyStep::AlreadyStandby);
                }
                let settings = inner.settings_for(&instance.owner);
                if !settings.enabled {
                    return Err(ApiError::Conflict(
                        "renting is turned off for this account".to_string(),
                    ));
                }
                if !settings.reuse_instances
                    || settings.warm_spare_max_instances == 0
                    || settings.warm_spare_ttl_secs == 0
                {
                    return Err(ApiError::Conflict(
                        "warm standby is disabled in fleet settings".to_string(),
                    ));
                }
                if !instance.supports_reload || instance.contact_at.is_none() {
                    return Err(ApiError::Conflict(format!(
                        "instance {instance_id} does not support warm standby reload"
                    )));
                }
                if !matches!(
                    instance.state,
                    InstanceState::Ready | InstanceState::Draining | InstanceState::Booting
                ) {
                    return Err(ApiError::Conflict(format!(
                        "instance {instance_id} cannot enter warm standby while {}",
                        instance.state.as_str()
                    )));
                }
                let in_flight = instance.worker.as_ref().map_or(0, |w| w.in_flight);
                if instance.state == InstanceState::Booting || in_flight == 0 {
                    Ok(StandbyStep::EnterNow)
                } else {
                    let (started_drain, _) = inner.mark_draining_with_target(
                        instance_id,
                        why,
                        DrainTarget::Standby,
                        now,
                    );
                    Ok(StandbyStep::DrainFirst {
                        needs_relay_drain: started_drain,
                    })
                }
            })
            .await?;

        match step {
            StandbyStep::AlreadyStandby => {}
            StandbyStep::EnterNow => {
                self.enter_standby(instance_id, why).await;
            }
            StandbyStep::DrainFirst { needs_relay_drain } => {
                if needs_relay_drain {
                    let timeout = Duration::from_secs(self.config.planner.drain_secs);
                    self.relay.drain(instance_id, timeout).await;
                }
            }
        }
        self.publish().await;
        self.wake();
        self.get_instance(scopes, instance_id)
            .await
            .ok_or_else(|| ApiError::NotFound(format!("there is no instance {instance_id}")))
    }

    /// One instance in `scopes`, live or historical.
    pub async fn get_instance(&self, scopes: &Scopes, instance_id: &str) -> Option<InstanceView> {
        let now = self.now();
        let inner = self.state.lock().await;
        let instance = inner
            .instances
            .get(instance_id)
            .filter(|instance| scopes.covers(&instance.owner))?;
        let mut view = instance.view(now);
        view.outdated = instance.state == InstanceState::Ready
            && inner
                .models
                .get(&instance.model_key())
                .is_some_and(|model| runtime::fingerprint(&model.spec) != instance.fingerprint);
        Some(view)
    }

    /// Gracefully spins down an instance: if it is serving, drains its worker
    /// so in-flight requests finish before termination; if it is still
    /// starting, ends it cleanly right away.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::NotFound`] when no such instance exists in `scopes`,
    /// or [`ApiError::Conflict`] when the instance is already terminating/ended.
    pub async fn drain_instance(
        &self,
        scopes: &Scopes,
        instance_id: &str,
        reason: Option<&str>,
    ) -> Result<InstanceView, ApiError> {
        let now = self.now();
        let state = {
            let inner = self.state.lock().await;
            let Some(instance) = inner
                .instances
                .get(instance_id)
                .filter(|instance| scopes.covers(&instance.owner))
            else {
                return Err(ApiError::NotFound(format!(
                    "there is no instance {instance_id}"
                )));
            };
            instance.state
        };
        let why = reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("drained by operator");
        match state {
            InstanceState::Terminating | InstanceState::Terminated => {
                return Err(ApiError::Conflict(format!(
                    "instance {instance_id} is already {}",
                    state.as_str()
                )));
            }
            InstanceState::Ready => {
                let (draining, _) = self
                    .with(|inner| {
                        inner.mark_draining_with_target(
                            instance_id,
                            why,
                            DrainTarget::Terminate,
                            now,
                        )
                    })
                    .await;
                if draining {
                    let timeout = Duration::from_secs(self.config.planner.drain_secs);
                    self.relay.drain(instance_id, timeout).await;
                }
            }
            InstanceState::Draining => {
                self.with(|inner| {
                    inner.mark_draining_with_target(instance_id, why, DrainTarget::Terminate, now)
                })
                .await;
            }
            InstanceState::Requested
            | InstanceState::Provisioning
            | InstanceState::Booting
            | InstanceState::Standby => {
                self.end(instance_id, why, false, false).await;
            }
        }
        self.wake();
        self.get_instance(scopes, instance_id)
            .await
            .ok_or_else(|| ApiError::NotFound(format!("there is no instance {instance_id}")))
    }

    /// Instances in `scopes`: every live one, then up to `limit` ended ones,
    /// newest first.
    pub async fn list_instances(
        &self,
        scopes: &Scopes,
        include_ended: bool,
        limit: usize,
    ) -> InstancesResponse {
        let now = self.now();
        let inner = self.state.lock().await;
        let when = |instance: &InstanceRecord| instance.ended_at.unwrap_or(instance.created_at);
        let (mut live, mut history): (Vec<_>, Vec<_>) = inner
            .instances
            .values()
            .filter(|instance| scopes.covers(&instance.owner))
            .partition(|instance| instance.state != InstanceState::Terminated);
        live.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        history.sort_by(|a, b| when(b).cmp(&when(a)).then_with(|| a.id.cmp(&b.id)));
        let ended = if include_ended { limit } else { 0 };
        InstancesResponse {
            data: live
                .into_iter()
                .chain(history.into_iter().take(ended))
                .map(|instance| {
                    let mut view = instance.view(now);
                    view.outdated = instance.state == InstanceState::Ready
                        && inner
                            .models
                            .get(&instance.model_key())
                            .is_some_and(|model| {
                                runtime::fingerprint(&model.spec) != instance.fingerprint
                            });
                    view
                })
                .collect(),
        }
    }

    /// Ends an instance by hand.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::NotFound`] when there is no such instance in `scopes`.
    pub async fn end_instance(&self, scopes: &Scopes, instance_id: &str) -> Result<(), ApiError> {
        self.end_instance_with_reason(scopes, instance_id, None)
            .await
    }

    /// Ends an instance immediately, recording an optional audit `reason`.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::NotFound`] when there is no such instance in `scopes`.
    pub async fn end_instance_with_reason(
        &self,
        scopes: &Scopes,
        instance_id: &str,
        reason: Option<&str>,
    ) -> Result<(), ApiError> {
        let known = self
            .state
            .lock()
            .await
            .instances
            .get(instance_id)
            .is_some_and(|instance| scopes.covers(&instance.owner));
        if !known {
            return Err(ApiError::NotFound(format!(
                "there is no instance {instance_id}"
            )));
        }
        let why = reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("ended by hand");
        self.end(instance_id, why, false, false).await;
        self.wake();
        Ok(())
    }

    /// Clears failure backoffs, holds, and cloud strikes for a virtual model.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::NotFound`] when no such virtual model exists for `owner`.
    pub async fn clear_model_hold(
        &self,
        owner: &Scope,
        model_id: &str,
    ) -> Result<VirtualModelView, ApiError> {
        let now = self.now();
        let halt = self.halt();
        let key = (owner.clone(), model_id.trim().to_string());
        let view = self
            .with(|inner| {
                if !inner.models.contains_key(&key) {
                    return Err(ApiError::NotFound(format!(
                        "there is no virtual model named {}",
                        key.1
                    )));
                }
                inner.notes.remove(&key);
                inner.outlooks.remove(&key);
                inner.cloud_strikes.retain(|(model, _), _| *model != key);
                inner.event(
                    now,
                    owner,
                    "model_hold_cleared",
                    Some(&key.1),
                    None,
                    format!("cleared backoffs and holds for virtual model {}", key.1),
                );
                Ok(model_view(inner, &inner.models[&key], halt))
            })
            .await?;
        self.publish().await;
        self.wake();
        Ok(view)
    }

    /// Active host and GPU-class cooldowns for an account, computed from rental history.
    pub async fn host_cooldowns(&self, owner: &Scope) -> Vec<HostCooldownView> {
        let now = self.now();
        let inner = self.state.lock().await;
        let mut cooldowns = hosts::track_for(
            inner
                .instances
                .values()
                .filter(|instance| instance.owner == *owner),
            None,
            now,
        )
        .into_iter()
        .filter_map(|(offer_key, record)| {
            let until = record.set_aside_until.filter(|&until| until > now)?;
            Some(HostCooldownView {
                offer_key,
                strikes: record.strikes,
                set_aside_until: until,
                remaining_secs: until.saturating_sub(now),
            })
        })
        .collect::<Vec<_>>();
        cooldowns.sort_by(|a, b| a.offer_key.cmp(&b.offer_key));
        cooldowns
    }

    /// Active per-model cloud strikes and cooldowns for an account.
    pub async fn cloud_strikes(&self, owner: &Scope) -> Vec<CloudStrikeView> {
        let now = self.now();
        let inner = self.state.lock().await;
        let mut out = inner
            .cloud_strikes
            .iter()
            .filter(|(((scope, _), _), (strikes, until))| {
                scope == owner && (*strikes > 0 || *until > now)
            })
            .map(
                |(((_, model_id), cloud), (strikes, until))| CloudStrikeView {
                    model_id: model_id.clone(),
                    cloud: *cloud,
                    strikes: *strikes,
                    set_aside_until: *until,
                    remaining_secs: until.saturating_sub(now),
                },
            )
            .collect::<Vec<_>>();
        out.sort_by(|a, b| {
            a.model_id
                .cmp(&b.model_id)
                .then_with(|| a.cloud.cmp(&b.cloud))
        });
        out
    }

    /// Per-model transient notes (backoffs, errors, holds, and learned CUDA floor).
    pub async fn model_notes(&self, owner: &Scope) -> Vec<ModelNoteView> {
        let inner = self.state.lock().await;
        inner
            .models
            .values()
            .filter(|model| model.owner == *owner)
            .map(|model| {
                let key = model.key();
                let note = inner.notes.get(&key);
                let fp = runtime::fingerprint(&model.spec);
                let plan_image = runtime::plan(&model.spec).ok().map(|p| p.image);
                let min_driver_cuda = driver::floor(inner.instances.values().filter(|instance| {
                    instance.owner == key.0
                        && instance.model_id == key.1
                        && instance.fingerprint == fp
                        && plan_image.as_ref().is_none_or(|image| {
                            instance
                                .image_request
                                .as_ref()
                                .is_none_or(|req| &req.image == image)
                        })
                }));
                ModelNoteView {
                    model_id: key.1,
                    last_request_at: note.and_then(|n| n.last_request_at),
                    failures: note.map_or(0, |n| n.failures),
                    retry_at: note.map_or(0, |n| n.retry_at),
                    last_error: note.and_then(|n| n.last_error.clone()),
                    blocked_until: note.and_then(|n| n.blocked_until),
                    hold: note.and_then(|n| n.hold.clone()),
                    min_driver_cuda,
                }
            })
            .collect()
    }

    /// The fleet's history in `scopes`, newest first.
    pub async fn events(&self, scopes: &Scopes, limit: usize) -> FleetEventsResponse {
        let inner = self.state.lock().await;
        FleetEventsResponse {
            data: inner
                .events
                .iter()
                .rev()
                .filter(|event| scopes.covers(&event.owner))
                .take(limit)
                .map(EventRecord::view)
                .collect(),
        }
    }

    /// What the fleet has spent in `scopes`.
    pub async fn spend(&self, scopes: &Scopes) -> SpendSummary {
        let now = self.now();
        let inner = self.state.lock().await;
        let covered = inner
            .instances
            .values()
            .filter(|instance| scopes.covers(&instance.owner))
            .collect::<Vec<_>>();
        summarize(&covered, now)
    }

    /// What could be rented right now for some constraints, best first, and
    /// why each cloud that was not asked was skipped. Rents nothing.
    pub async fn offers(&self, owner: &Scope, constraints: &ResourceConstraints) -> OffersResponse {
        let (usable, stored, settings) = {
            let inner = self.state.lock().await;
            let stored = inner
                .credentials
                .keys()
                .filter(|(scope, _)| scope == owner)
                .filter_map(|(_, provider)| provider.cloud())
                .collect::<Vec<_>>();
            (
                inner.usable_clouds(owner),
                stored,
                inner.settings_for(owner),
            )
        };
        let need = Need {
            gpu_count: constraints.gpu_count.max(1),
            min_vram_gb: constraints.min_vram_gb,
            min_cpu_cores: constraints.min_cpu_cores,
            min_ram_gb: constraints.min_ram_gb,
            disk_gb: constraints.disk_gb,
            max_hourly_usd: constraints
                .max_hourly_usd
                .unwrap_or(settings.max_instance_hourly_usd),
            // These are constraints, not a model: no server has found a
            // driver too old for them.
            min_driver_cuda: None,
            min_cuda_version: constraints.min_cuda_version.clone(),
        };
        let mut skipped = Vec::new();
        let mut asking = Vec::new();
        for cloud in CloudKind::ALL {
            let reason = if !constraints.clouds.is_empty() && !constraints.clouds.contains(&cloud) {
                Some("not among the clouds these constraints allow")
            } else if !stored.contains(&cloud) {
                Some("no key is stored")
            } else if !usable.contains(&cloud) {
                Some("the key is disabled")
            } else if need.gpu_count > 1 && !caps_of(cloud).multi_gpu {
                Some("rents one GPU per instance")
            } else {
                None
            };
            match reason {
                Some(reason) => skipped.push(SkippedCloud {
                    cloud,
                    reason: reason.to_string(),
                }),
                None => asking.push(cloud),
            }
        }
        let need_ref = &need;
        let rank = |offers| {
            self.rank_offers(owner, offers, need_ref, constraints, None, None)
                .boxed()
        };
        let answers = join_all(asking.into_iter().map(|cloud| async move {
            let offers = match self.client(owner, cloud).await {
                Ok(client) => client
                    .placement_offers(
                        need_ref,
                        &constraints.gpu_models,
                        tokio::time::Instant::now() + Duration::from_secs(45),
                        &rank,
                    )
                    .await
                    .map_err(|error| error.to_string()),
                Err(error) => Err(error),
            };
            (cloud, offers)
        }))
        .await;
        let mut offers = Vec::new();
        for (cloud, answer) in answers {
            match answer {
                Ok(found) => offers.extend(found),
                Err(reason) => skipped.push(SkippedCloud { cloud, reason }),
            }
        }
        let ranked = rank(offers).await;
        // A preview has constraints but no model. Apply the same preference
        // for a smaller fitting card without incorporating boot samples.
        OffersResponse {
            data: ranked
                .into_iter()
                .take(MAX_PREVIEW_OFFERS)
                .map(|offer| OfferView {
                    offer_id: Some(offer.id),
                    cloud: offer.cloud,
                    gpu: offer.gpu,
                    gpu_count: offer.gpu_count,
                    vram_gb: offer.vram_gb,
                    cpu_cores: offer.cpu_cores,
                    ram_gb: offer.ram_gb,
                    hourly_usd: offer.hourly_usd,
                    fixed_usd: offer.fixed_usd,
                    region: offer.region,
                    trust: offer.trust,
                    availability: offer.availability,
                })
                .collect(),
            skipped,
        }
    }

    /// Lists active (non-expired) warm leases in `scopes`.
    pub async fn list_warm_leases(&self, scopes: &Scopes) -> WarmLeasesResponse {
        let now = self.now();
        let data = self
            .with(|inner| {
                inner.prune_expired_leases(now);
                inner
                    .leases
                    .values()
                    .filter(|lease| scopes.covers(&lease.owner) && lease.expires_at > now)
                    .map(|lease| lease.view(now))
                    .collect::<Vec<_>>()
            })
            .await;
        WarmLeasesResponse { data }
    }

    /// Active warm leases for one account (used in workload snapshots).
    pub async fn warm_leases_for(&self, owner: &Scope) -> Vec<WarmLeaseView> {
        self.list_warm_leases(&Scopes::One(owner.clone()))
            .await
            .data
    }

    /// Creates or renews a TTL-bounded warm lease for `owner`.
    ///
    /// Returns `(lease_view, cold_models)` where `cold_models` lists canonical
    /// enabled virtual model IDs covered by the lease that currently have fewer
    /// ready+starting instances than the leased floor (so callers such as the
    /// agentic workload hub can wake the orchestrator immediately).
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::BadRequest`] when the request fails validation, or
    /// [`ApiError::Conflict`] when the account holds too many active leases.
    #[allow(clippy::too_many_lines)]
    pub async fn upsert_warm_lease(
        &self,
        owner: &Scope,
        req: WarmLeaseRequest,
    ) -> Result<(WarmLeaseView, Vec<String>), ApiError> {
        if !(MIN_WARM_LEASE_TTL_SECS..=MAX_WARM_LEASE_TTL_SECS).contains(&req.ttl_secs) {
            return Err(ApiError::BadRequest(format!(
                "ttl_secs must be between {MIN_WARM_LEASE_TTL_SECS} and {MAX_WARM_LEASE_TTL_SECS}"
            )));
        }
        if !(1..=MAX_WARM_LEASE_MIN_INSTANCES).contains(&req.min_instances) {
            return Err(ApiError::BadRequest(format!(
                "min_instances must be between 1 and {MAX_WARM_LEASE_MIN_INSTANCES}"
            )));
        }
        let mut requested_models = Vec::new();
        for raw in req.models {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !requested_models.iter().any(|m| m == trimmed) {
                requested_models.push(trimmed.to_string());
            }
        }
        if requested_models.is_empty() {
            return Err(ApiError::BadRequest(
                "models must include at least one model ID".to_string(),
            ));
        }
        if requested_models.len() > 64 {
            return Err(ApiError::BadRequest(
                "a warm lease may name at most 64 models".to_string(),
            ));
        }
        let lease_id = match clean(req.lease_id) {
            Some(id) => {
                let ok = id.len() <= 128
                    && id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_.:/".contains(c));
                if !ok {
                    return Err(ApiError::BadRequest(
                        "lease_id may use letters, digits, and - _ . : / (max 128 chars)"
                            .to_string(),
                    ));
                }
                id
            }
            None => format!("wl_{}", random_hex(8)),
        };
        let reason = clean(req.reason).map(|text| {
            if text.len() > 240 {
                text.chars().take(240).collect()
            } else {
                text
            }
        });
        let now = self.now();
        let (view, cold_models) = self
            .with(|inner| {
                inner.prune_expired_leases(now);
                let key = (owner.clone(), lease_id.clone());
                let existing = inner.leases.get(&key).cloned();
                if existing.is_none() {
                    let active_for_owner = inner
                        .leases
                        .keys()
                        .filter(|(scope, _)| scope == owner)
                        .count();
                    if active_for_owner >= MAX_LEASES_PER_SCOPE {
                        return Err(ApiError::Conflict(format!(
                            "an account may hold at most {MAX_LEASES_PER_SCOPE} active warm leases"
                        )));
                    }
                }
                let mut resolved_models = Vec::new();
                let mut unresolved_models = Vec::new();
                for req_model in &requested_models {
                    if let Some(model_key) = inner.resolve_model_key(owner, req_model)
                        && inner
                            .models
                            .get(&model_key)
                            .is_some_and(|model| model.spec.enabled)
                    {
                        if !resolved_models.iter().any(|m| m == &model_key.1) {
                            resolved_models.push(model_key.1);
                        }
                    } else {
                        unresolved_models.push(req_model.clone());
                    }
                }
                let record = WarmLeaseRecord {
                    lease_id: lease_id.clone(),
                    owner: owner.clone(),
                    requested_models,
                    models: resolved_models.clone(),
                    unresolved_models,
                    min_instances: req.min_instances,
                    ttl_secs: req.ttl_secs,
                    created_at: existing.as_ref().map_or(now, |prev| prev.created_at),
                    updated_at: now,
                    expires_at: now.saturating_add(req.ttl_secs),
                    reason,
                };
                let view = record.view(now);
                inner.leases.insert(key.clone(), record);
                inner.save_lease(&key);
                if existing.is_none() {
                    inner.event(
                        now,
                        owner,
                        "lease_created",
                        resolved_models.first().map(String::as_str),
                        None,
                        format!(
                            "warm lease {} created for {}s (models: {})",
                            lease_id,
                            req.ttl_secs,
                            if resolved_models.is_empty() {
                                "none".to_string()
                            } else {
                                resolved_models.join(", ")
                            }
                        ),
                    );
                }
                let mut cold_models = Vec::new();
                for canonical_id in &resolved_models {
                    let model_key = (owner.clone(), canonical_id.clone());
                    let Some(model) = inner.models.get(&model_key) else {
                        continue;
                    };
                    let target = req.min_instances.min(model.spec.scaling.max_instances);
                    let current = inner
                        .live()
                        .filter(|inst| {
                            inst.owner == *owner
                                && ((inst.model_id == *canonical_id && inst.state.is_capacity())
                                    || (inst.state == InstanceState::Draining
                                        && inst.reassign_target() == Some(canonical_id.as_str())))
                        })
                        .count();
                    if u32::try_from(current).unwrap_or(u32::MAX) < target {
                        cold_models.push(canonical_id.clone());
                    }
                }
                Ok((view, cold_models))
            })
            .await?;
        self.wake();
        Ok((view, cold_models))
    }

    /// Releases an active warm lease early.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::NotFound`] when no such lease exists for `owner`.
    pub async fn delete_warm_lease(&self, owner: &Scope, lease_id: &str) -> Result<(), ApiError> {
        let lease_id = lease_id.trim();
        let now = self.now();
        self.with(|inner| {
            let key = (owner.clone(), lease_id.to_string());
            let Some(removed) = inner.leases.remove(&key) else {
                return Err(ApiError::NotFound(format!(
                    "there is no warm lease named {lease_id}"
                )));
            };
            inner.pending.push(Write::Delete(
                RecordKind::Lease,
                scoped_key(owner, lease_id),
            ));
            inner.event(
                now,
                owner,
                "lease_released",
                removed.models.first().map(String::as_str),
                None,
                format!(
                    "warm lease {} released (models: {})",
                    lease_id,
                    if removed.models.is_empty() {
                        "none".to_string()
                    } else {
                        removed.models.join(", ")
                    }
                ),
            );
            Ok(())
        })
        .await?;
        self.wake();
        Ok(())
    }
}
