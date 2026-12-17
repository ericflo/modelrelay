//! Virtual model orchestration for Model Relay.
//!
//! A virtual model is a model ID with no worker behind it until a request
//! arrives. This crate rents a GPU for it from a configured cloud, boots a
//! runtime there, and attaches a managed worker to the model's channel; when
//! demand goes away it ends the rental. See the crate README.

pub mod api;
pub mod bootstrap;
pub mod cloud;
pub mod diagnose;
pub mod dockerfile;
pub mod driver;
pub mod fleet;
pub mod hosts;
mod placement;
pub mod planner;
pub mod reuse;
pub mod runtime;
pub mod secrets;
pub mod shell;
pub mod source;
pub mod spend;
pub mod state;
pub mod store;

pub use api::{ApiError, Scopes};
pub use fleet::{
    DEFAULT_WORKER_URLS, Fleet, FleetConfig, JOIN_TOKEN_PREFIX, Listing, Relay, RelayView, Report,
    ReportDirective, Route, WorkerGrant,
};
pub use secrets::SecretBox;
pub use state::{ModelKey, Scope, WorkerLoad};
pub use store::{
    FileFleetStore, FleetStore, MemoryFleetStore, RecordKind, StoreError, StoredRecord,
};
