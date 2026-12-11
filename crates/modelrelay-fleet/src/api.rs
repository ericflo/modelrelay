//! What the HTTP layer asks of the fleet: registering virtual models,
//! storing cloud keys, and reading back instances, history and spend.

use std::time::Duration;

use futures_util::future::join_all;
use modelrelay_protocol::fleet_api::{
    CloudKind, CredentialCheck, CredentialInput, CredentialProvider, CredentialView,
    CredentialsResponse, FleetEventsResponse, FleetHealth, FleetSettings, FleetTransferReport,
    InstanceState, InstancesResponse, OfferView, OffersResponse, ResourceConstraints, SkippedCloud,
    SpendSummary, VirtualModelSpec, VirtualModelState, VirtualModelStatus, VirtualModelView,
    VirtualModelsResponse,
};

use crate::cloud::rank::rank;
use crate::cloud::{Need, caps_of};
use crate::fleet::{Fleet, Inner, RETIRED_PREFIX, Write, event_key};
use crate::runtime;
use crate::spend::summarize;
use crate::state::{CredentialRecord, EventRecord, InstanceRecord, ModelRecord, Scope, scoped_key};
use crate::store::RecordKind;

/// Most virtual models one account may register.
const MAX_MODELS_PER_SCOPE: usize = 500;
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
            last_error: halt.map(str::to_string),
            last_request_at: None,
        },
        |outlook| outlook.status.clone(),
    );
    // The plan is from the start of the last tick. What has been rented and
    // what has failed since then is newer.
    let mut status = status;
    let mine = inner
        .live()
        .filter(|instance| {
            instance.owner == record.owner && instance.model_id == record.spec.model_id
        })
        .filter(|instance| instance.state.is_capacity());
    let (mut ready, mut starting) = (0_u32, 0_u32);
    for instance in mine {
        if instance.state != InstanceState::Ready {
            starting += 1;
        } else if instance.worker.is_some() {
            ready += 1;
        }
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

    /// Changes an account's spending limits.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::BadRequest`] when a limit is out of range.
    pub async fn put_settings(
        &self,
        owner: &Scope,
        settings: FleetSettings,
    ) -> Result<FleetSettings, ApiError> {
        let money = |value: f64| value.is_finite() && (0.0..=1_000_000.0).contains(&value);
        if settings.max_instances > 1000 {
            return Err(ApiError::BadRequest(
                "the instance limit must be at most 1000".to_string(),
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
        let now = self.now();
        let saved = self
            .with(|inner| {
                inner.settings.insert(owner.clone(), settings.clone());
                inner.save_settings(owner);
                inner.event(
                    now,
                    owner,
                    "settings_saved",
                    None,
                    None,
                    format!(
                        "fleet limits set: {} instances, ${:.2}/h in all, ${:.2}/h each{}{}",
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
        self.wake();
        Ok(saved)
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
        self.end(instance_id, "ended by hand", false, false).await;
        self.wake();
        Ok(())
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
        let answers = join_all(asking.into_iter().map(|cloud| async move {
            let offers = match self.client(owner, cloud).await {
                Ok(client) => {
                    match tokio::time::timeout(
                        Duration::from_secs(45),
                        client.offers_for_model(need_ref, &constraints.gpu_models),
                    )
                    .await
                    {
                        Ok(result) => result.map_err(|error| error.to_string()),
                        Err(_) => Err("did not answer in time".to_string()),
                    }
                }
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
        // What would be rented: hosts set aside for a bad start are left out.
        let aside = self.state.lock().await.hosts_set_aside(self.now());
        let ranked = rank(offers, &need, &constraints.gpu_models, &|offer| {
            aside.contains(&offer.cooldown_key())
        });
        // A preview has constraints but no model. Apply the same preference
        // for a smaller fitting card without incorporating boot samples.
        OffersResponse {
            data: ranked
                .into_iter()
                .take(MAX_PREVIEW_OFFERS)
                .map(|offer| OfferView {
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
}
