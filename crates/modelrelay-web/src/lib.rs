//! `ModelRelay` Web — the HTML the dashboard site shares.
//!
//! A library, with no program of its own: the page shell, the worker setup
//! and client integration pages, the dashboard's routing and virtual-model
//! panels, and the routes that serve the brand icons. `modelrelay-cloud`,
//! the dashboard site every relay runs, mounts all of it.

/// Shared HTML templates the dashboard site renders.
pub mod templates;

mod routes;

pub use routes::icon_routes;
