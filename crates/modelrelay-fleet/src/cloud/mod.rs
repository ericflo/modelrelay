//! GPU clouds behind one interface.
//!
//! Every cloud here rents containers, not virtual machines: the fleet hands
//! over an image, an environment, and a start command, and gets back a
//! rental it can list and end. [`Cloud`] is that contract; the five modules
//! are the five providers, and [`mock`] is an in-memory cloud for tests.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use modelrelay_protocol::fleet_api::CloudKind;

mod clore;
mod http;
mod lium;
pub mod mock;
pub mod rank;
mod runpod;
mod salad;
mod vast;

pub use clore::Clore;
pub use lium::Lium;
pub use runpod::RunPod;
pub(crate) use runpod::per_gpu_host_minima;
pub use salad::Salad;
pub use vast::Vast;

/// Providers whose placement changes when the model has a minimum CUDA version.
pub(crate) const fn filters_driver(cloud: CloudKind) -> bool {
    matches!(
        cloud,
        CloudKind::Vast | CloudKind::Runpod | CloudKind::Clore | CloudKind::Lium
    )
}

/// The command every cloud runs to start an instance. The stage-1 script
/// travels base64-encoded in `MR_BOOT`; this unpacks and runs it. The shape
/// (one pipeline, one redirect, one `&&`) is what the stricter clouds'
/// command filters are known to accept.
pub const BOOT_COMMAND: &str =
    "echo $MR_BOOT | base64 -d > /tmp/mr-boot.sh && exec bash /tmp/mr-boot.sh";

/// The environment variable that carries the stage-1 script.
pub const BOOT_ENV: &str = "MR_BOOT";

/// How many offers a launch can try before leaving the next attempt to the fleet.
pub(crate) const RENT_ATTEMPTS: usize = 5;

/// Time to gather optional quotes once a usable machine is in hand.
pub(crate) const OPTIONAL_QUOTE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What a machine must have.
#[derive(Debug, Clone, PartialEq)]
pub struct Need {
    /// GPUs in the instance.
    pub gpu_count: u32,
    /// Memory of each GPU, in GB.
    pub min_vram_gb: u32,
    /// CPU cores for the whole instance.
    pub min_cpu_cores: u32,
    /// System memory for the whole instance, in GB.
    pub min_ram_gb: u32,
    /// Disk, in GB.
    pub disk_gb: u32,
    /// Highest all-in hourly price worth listing.
    pub max_hourly_usd: f64,
    /// The CUDA major version the machine's NVIDIA driver must reach, where
    /// the model's server has found an older one too old (see
    /// [`crate::driver`]). Applied where the provider can filter by driver.
    pub min_driver_cuda: Option<u32>,
    /// Optional explicit `"major.minor"` minimum CUDA version from model
    /// constraints (such as `"12.8"`). Combined with `min_driver_cuda`.
    pub min_cuda_version: Option<String>,
}

impl Need {
    /// Combined `(major, minor)` CUDA driver floor from both explicit model
    /// constraints and learned failure history.
    #[must_use]
    pub fn effective_min_cuda(&self) -> Option<(u32, u32)> {
        let learned = self.min_driver_cuda.map(|major| (major, 0));
        let explicit = self
            .min_cuda_version
            .as_deref()
            .and_then(modelrelay_protocol::fleet_api::parse_cuda_version);
        match (learned, explicit) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    /// Clore and Lium advertise CUDA support in their inventory. An absent
    /// version or a zero placeholder gives no reason to exclude that machine.
    fn excludes_reported_cuda(&self, listing: &serde_json::Value, field: &str) -> bool {
        self.effective_min_cuda().is_some_and(|(major, minor)| {
            let floor = f64::from(major) + f64::from(minor) / 10.0;
            http::num(listing, field)
                .is_some_and(|version| version >= 1.0 && version + 1e-6 < floor)
        })
    }
}

/// One machine a cloud says can be rented now.
#[derive(Debug, Clone, PartialEq)]
pub struct Offer {
    /// The cloud offering it.
    pub cloud: CloudKind,
    /// The cloud's own handle: a GPU type, an ask, an executor, a class, a server.
    pub id: String,
    /// The GPU without the maker's name, such as `"RTX 4090"`.
    pub gpu: String,
    /// GPUs in the instance.
    pub gpu_count: u32,
    /// Installed GPUs on this host, when the provider distinguishes a partial rental.
    pub host_gpu_count: Option<u32>,
    /// Memory of each GPU, in GB.
    pub vram_gb: u32,
    /// CPU cores, where the cloud says.
    pub cpu_cores: Option<u32>,
    /// System memory in GB, where the cloud says.
    pub ram_gb: Option<u32>,
    /// The physical host's reported internet download rate in megabits per second.
    pub download_mbps: Option<u32>,
    /// Dollars an hour for the whole instance, fees included.
    pub hourly_usd: f64,
    /// One-time dollars charged at rental.
    pub fixed_usd: f64,
    /// Country or data center, as the cloud says.
    pub region: Option<String>,
    /// The cloud's word for its hosts: secure, verified, datacenter, community.
    pub trust: Option<String>,
    /// The cloud's word for how many are free.
    pub availability: Option<String>,
    /// The physical host, where the cloud names it. Used for cooldowns.
    pub host: Option<String>,
    /// The cloud's own listed price in its own unit, which some clouds want
    /// echoed back at rental (Clore: dollars a day; Lium: dollars a GPU-hour).
    pub ask: Option<f64>,
    /// The longest the host lets one rental run, in hours, where it sets a limit.
    pub max_hours: Option<u32>,
}

/// The capacity a provider rejected before accepting a rental.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum StockKey {
    Listing(CloudKind, String),
    Runpod {
        id: String,
        tier: String,
        gpu: runpod::GpuRequirements,
        disk_gb: u32,
    },
}

impl Offer {
    pub(crate) fn stock_key(&self, need: &Need) -> StockKey {
        if self.cloud == CloudKind::Runpod {
            StockKey::Runpod {
                id: self.id.clone(),
                tier: self
                    .trust
                    .as_deref()
                    .unwrap_or("secure")
                    .to_ascii_lowercase(),
                gpu: need.into(),
                disk_gb: need.disk_gb.max(20),
            }
        } else {
            StockKey::Listing(self.cloud, self.id.clone())
        }
    }

    /// A key that identifies this offer across listings, for cooldowns.
    #[must_use]
    pub fn cooldown_key(&self) -> String {
        // Vast's ask numbers and machine numbers are independent ID spaces.
        if self.cloud == CloudKind::Vast && self.host.is_none() {
            return format!("vast:ask:{}", self.id);
        }
        format!(
            "{}:{}",
            self.cloud,
            self.host.as_deref().unwrap_or(&self.id)
        )
    }

    /// The GPU as shown to people: `"2x RTX 4090"` or `"RTX 4090"`.
    #[must_use]
    pub fn gpu_label(&self) -> String {
        if self.gpu_count > 1 {
            format!("{}x {}", self.gpu_count, self.gpu)
        } else {
            self.gpu.clone()
        }
    }
}

/// What to start on a rented machine.
#[derive(Debug, Clone, PartialEq)]
pub struct Launch {
    /// The rental's name on the cloud. Lowercase letters, digits and hyphens.
    pub name: String,
    /// The container image.
    pub image: String,
    /// The stage-1 bash script. Small: some clouds cap it near 4,000 characters.
    pub script: String,
    /// Extra, non-secret environment for the container.
    pub env: BTreeMap<String, String>,
    /// What the machine must have.
    pub need: Need,
}

/// Where a rental is in its life, in the fleet's own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RentalState {
    /// Accepted; the container is not up yet.
    Starting,
    /// The container is running.
    Running,
    /// Stopped, failed, or exited. It may still bill for disk.
    Stopped,
    /// Ended for good.
    Gone,
    /// The cloud used a word this client does not know.
    Unknown,
}

/// One rental on an account.
#[derive(Debug, Clone, PartialEq)]
pub struct Rental {
    /// The cloud's ID for it.
    pub id: String,
    /// The name it was rented under, where the cloud keeps one.
    pub name: Option<String>,
    /// Its state.
    pub state: RentalState,
    /// The cloud's own word for its state.
    pub status: String,
    /// Dollars an hour, as the cloud reports it now.
    pub hourly_usd: Option<f64>,
    /// What the cloud says it is doing, such as image pull progress.
    pub detail: Option<String>,
    /// A second handle some clouds need to clean up after the rental
    /// (Lium: the one-time template).
    pub aux: Option<String>,
}

/// What a cloud says about the account behind a key.
#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    /// Dollars left, where the cloud reports a balance.
    pub balance_usd: Option<f64>,
    /// A sentence for people.
    pub note: String,
}

/// What a cloud can and cannot do.
///
/// Every cloud here starts the fleet's script *instead of* the image's
/// `ENTRYPOINT`, each by its own means: `RunPod` and Salad take an entrypoint
/// override, Vast replaces it in its SSH launch mode, Lium takes one on the
/// template, and Clore swaps in its own entrypoint and runs the command
/// beside it. The Lium and Clore behaviour was confirmed by renting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct CloudCaps {
    /// Rentals carry the name they were launched with, so strays can be
    /// recognised in a listing.
    pub named: bool,
    /// One instance can hold several GPUs.
    pub multi_gpu: bool,
    /// A container can end its own rental from inside.
    pub self_end: bool,
    /// An existing rental's container image and start payload can be replaced
    /// in place without ending the cloud rental.
    pub reimage: bool,
}

/// Why a cloud call failed, sorted by what the fleet should do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudError {
    /// That offer is gone. The next offer may do.
    NoRoom(String),
    /// The provider refused this ask before accepting the rental. Inventory may have a new price.
    PriceChanged {
        /// The refusal reported by the provider.
        detail: String,
        /// Updated dollars per GPU-hour, when the rent endpoint supplies the new quote.
        usd_per_gpu_hour: Option<serde_json::Number>,
    },
    /// The executor refused this GPU count. A different count may still fit.
    GpuCountUnavailable(String),
    /// The executor allows rentals of the whole node only.
    WholeNodeOnly(String),
    /// This cloud cannot start the requested image. Its other machines would refuse it too.
    ImageRejected(String),
    /// The cloud refused the rental outright. Skip this cloud for now.
    Rejected(String),
    /// A paid call was sent and its outcome is unknown. Something may be
    /// running; do not rent again until a listing settles it.
    Ambiguous(String),
    /// The key was not accepted.
    Auth(String),
    /// The cloud answered with an error.
    Api {
        /// HTTP status.
        status: u16,
        /// The cloud's message.
        detail: String,
    },
    /// The request did not complete.
    Transport(String),
    /// The answer was not what this client expects.
    Decode(String),
    /// Part of the catalog failed and the part that answered had no fitting
    /// quote. Another request can still use the working catalog.
    IncompleteCatalog(String),
}

impl fmt::Display for CloudError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRoom(detail) => write!(f, "no room: {detail}"),
            Self::PriceChanged { detail, .. } => write!(f, "price changed: {detail}"),
            Self::GpuCountUnavailable(detail) => write!(f, "GPU count unavailable: {detail}"),
            Self::WholeNodeOnly(detail) => write!(f, "whole node required: {detail}"),
            Self::ImageRejected(detail) => write!(f, "image rejected: {detail}"),
            Self::Rejected(detail) => write!(f, "rejected: {detail}"),
            Self::Ambiguous(detail) => write!(f, "outcome unknown: {detail}"),
            Self::Auth(detail) => write!(f, "key not accepted: {detail}"),
            Self::Api { status, detail } => write!(f, "HTTP {status}: {detail}"),
            Self::Transport(detail) => write!(f, "request failed: {detail}"),
            Self::Decode(detail) => write!(f, "unexpected answer: {detail}"),
            Self::IncompleteCatalog(detail) => write!(f, "incomplete GPU catalog: {detail}"),
        }
    }
}

impl std::error::Error for CloudError {}

async fn by_quote_deadline<T>(
    deadline: tokio::time::Instant,
    read: impl Future<Output = Result<T, CloudError>>,
) -> Result<T, CloudError> {
    tokio::time::timeout_at(deadline, read)
        .await
        .map_err(|_| CloudError::Transport("the cloud did not answer in time".to_string()))?
}

/// Applies the current request's eligibility rules and orders the surviving
/// quotes by first-hour cost. A cloud can use this before sampling its catalog.
pub type RankCandidates<'a> =
    dyn Fn(Vec<Offer>) -> futures_util::future::BoxFuture<'a, Vec<Offer>> + Sync + 'a;

/// One GPU cloud account.
#[async_trait]
pub trait Cloud: Send + Sync {
    /// Which cloud this is.
    fn kind(&self) -> CloudKind;

    /// What it can do.
    fn caps(&self) -> CloudCaps;

    /// Machines that could be rented now and that the cloud says meet the
    /// need, priced all in. The caller still filters and ranks them.
    async fn offers(&self, need: &Need) -> Result<Vec<Offer>, CloudError>;

    /// Gives a cloud that samples only a few GPU classes the model's GPU
    /// constraints before it spends those checks. Clouds with full catalogs
    /// leave filtering to the caller's final ranking.
    async fn offers_for_model(
        &self,
        need: &Need,
        _gpu_models: &[String],
    ) -> Result<Vec<Offer>, CloudError> {
        self.offers(need).await
    }

    /// Compare quotes received by the caller's deadline. Providers with
    /// independent catalogs can retain a completed catalog if another times out.
    async fn offers_until(
        &self,
        need: &Need,
        gpu_models: &[String],
        deadline: tokio::time::Instant,
    ) -> Result<Vec<Offer>, CloudError> {
        by_quote_deadline(deadline, self.offers_for_model(need, gpu_models)).await
    }

    /// Look up quotes for placement. Clouds that check a subset of a catalog
    /// can rank candidates before spending stock checks on them. The fleet
    /// ranks all returned quotes again after the concurrent lookups finish.
    async fn placement_offers(
        &self,
        need: &Need,
        gpu_models: &[String],
        deadline: tokio::time::Instant,
        _rank: &RankCandidates<'_>,
    ) -> Result<Vec<Offer>, CloudError> {
        self.offers_until(need, gpu_models, deadline).await
    }

    /// Allow the next lookup to discover stock that appeared after a rental refusal on any
    /// participating cloud. Callers already waiting on older reads can finish them.
    fn discard_offer_reads_before(&self, _since: tokio::time::Instant) {}

    /// Quotes for a pending rental. A provider may finish early once only
    /// costlier stock checks remain. Previews can keep collecting alternatives.
    async fn launch_offers(
        &self,
        need: &Need,
        gpu_models: &[String],
        deadline: tokio::time::Instant,
        rank: &RankCandidates<'_>,
    ) -> Result<Vec<Offer>, CloudError> {
        self.placement_offers(need, gpu_models, deadline, rank)
            .await
    }

    /// Rents one machine. This call spends money and is never retried here.
    async fn rent(&self, offer: &Offer, launch: &Launch) -> Result<Rental, CloudError>;

    /// Replaces the container image and boot payload on an existing rental in
    /// place without ending it, reusing the rented GPU and any persistent
    /// storage or cached image layers.
    async fn reimage(
        &self,
        _rental_id: &str,
        _aux: Option<&str>,
        _launch: &Launch,
    ) -> Result<Rental, CloudError> {
        Err(CloudError::Rejected(format!(
            "{} does not support in-place image replacement",
            self.kind().title()
        )))
    }

    /// The rentals on the account. Ended ones may not be listed.
    async fn rentals(&self) -> Result<Vec<Rental>, CloudError>;

    /// Ends a rental for good. One that is already gone is not an error.
    async fn end(&self, rental_id: &str, aux: Option<&str>) -> Result<(), CloudError>;

    /// Asks, reading only, whether the key works.
    async fn check(&self) -> Result<Account, CloudError>;
}

/// The secret and settings for one cloud account.
#[derive(Clone, PartialEq, Eq)]
pub struct CloudSecret {
    /// The API key.
    pub api_key: String,
    /// `SaladCloud` organization name.
    pub organization: Option<String>,
    /// `SaladCloud` project name.
    pub project: Option<String>,
}

impl fmt::Debug for CloudSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloudSecret")
            .field("api_key", &"<redacted>")
            .field("organization", &self.organization)
            .field("project", &self.project)
            .finish()
    }
}

/// Turns a stored credential into a live client. The orchestrator only ever
/// reaches clouds through this, so tests swap in [`mock::MockConnector`].
pub trait CloudConnector: Send + Sync {
    /// Builds a client for `cloud` with `secret`.
    ///
    /// # Errors
    ///
    /// Returns [`CloudError::Rejected`] when the secret is missing a field
    /// the cloud needs.
    fn connect(&self, cloud: CloudKind, secret: &CloudSecret)
    -> Result<Arc<dyn Cloud>, CloudError>;
}

/// Base URLs of the five clouds' APIs. Tests point these at a local server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudEndpoints {
    /// `RunPod` REST API.
    pub runpod: String,
    /// Vast.ai console API (the host; paths carry `/api/v0`).
    pub vast: String,
    /// Lium API.
    pub lium: String,
    /// `SaladCloud` public API.
    pub salad: String,
    /// Clore.ai API.
    pub clore: String,
}

impl Default for CloudEndpoints {
    fn default() -> Self {
        Self {
            runpod: "https://api.runpod.io/v2".to_string(),
            vast: "https://console.vast.ai".to_string(),
            lium: "https://lium.io/api".to_string(),
            salad: "https://api.salad.com/api/public".to_string(),
            clore: "https://api.clore.ai/v1".to_string(),
        }
    }
}

/// The real connector: builds HTTP clients for the five clouds.
#[derive(Debug, Clone)]
pub struct HttpConnector {
    client: reqwest::Client,
    endpoints: CloudEndpoints,
}

impl HttpConnector {
    /// A connector for the clouds' production APIs.
    #[must_use]
    pub fn new() -> Self {
        Self::with_endpoints(CloudEndpoints::default())
    }

    /// A connector that talks to the given base URLs.
    #[must_use]
    pub fn with_endpoints(endpoints: CloudEndpoints) -> Self {
        Self {
            client: http::build_client(),
            endpoints,
        }
    }
}

impl Default for HttpConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl CloudConnector for HttpConnector {
    fn connect(
        &self,
        cloud: CloudKind,
        secret: &CloudSecret,
    ) -> Result<Arc<dyn Cloud>, CloudError> {
        let key = secret.api_key.trim();
        if key.is_empty() {
            return Err(CloudError::Rejected("no API key is stored".to_string()));
        }
        let client = self.client.clone();
        Ok(match cloud {
            CloudKind::Runpod => Arc::new(RunPod::new(client, &self.endpoints.runpod, key)),
            CloudKind::Vast => Arc::new(Vast::new(client, &self.endpoints.vast, key)),
            CloudKind::Lium => Arc::new(Lium::new(client, &self.endpoints.lium, key)),
            CloudKind::Clore => Arc::new(Clore::new(client, &self.endpoints.clore, key)),
            CloudKind::Salad => {
                let organization = secret
                    .organization
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                let project = secret
                    .project
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                let (Some(organization), Some(project)) = (organization, project) else {
                    return Err(CloudError::Rejected(
                        "SaladCloud needs an organization and a project".to_string(),
                    ));
                };
                Arc::new(Salad::new(
                    client,
                    &self.endpoints.salad,
                    key,
                    organization,
                    project,
                ))
            }
        })
    }
}

/// What each cloud can do, without needing a client. Used to explain why a
/// cloud is skipped before any key is checked.
#[must_use]
pub const fn caps_of(cloud: CloudKind) -> CloudCaps {
    match cloud {
        CloudKind::Runpod => CloudCaps {
            named: true,
            multi_gpu: true,
            self_end: true,
            reimage: true,
        },
        CloudKind::Vast => CloudCaps {
            named: true,
            multi_gpu: true,
            self_end: true,
            reimage: false,
        },
        CloudKind::Lium => CloudCaps {
            named: true,
            multi_gpu: true,
            self_end: false,
            reimage: true,
        },
        CloudKind::Salad => CloudCaps {
            named: true,
            multi_gpu: false,
            self_end: false,
            reimage: true,
        },
        CloudKind::Clore => CloudCaps {
            named: false,
            multi_gpu: true,
            self_end: false,
            reimage: false,
        },
    }
}

/// Whether an offer on the cloud is one physical machine, so that what
/// happened on it last time says what will happen next time. `RunPod` and
/// Salad rent a kind of machine, and the next one may be any of that kind.
#[must_use]
pub const fn rents_hosts(cloud: CloudKind) -> bool {
    matches!(cloud, CloudKind::Vast | CloudKind::Lium | CloudKind::Clore)
}

/// A fresh ed25519 public key in OpenSSH form. Lium and Clore want one at
/// rental. The fleet never logs in to an instance, so the private half is
/// thrown away and nobody can.
pub(crate) fn throwaway_ssh_key() -> Result<String, CloudError> {
    use base64::Engine as _;
    use ring::signature::KeyPair as _;

    let failed = || CloudError::Rejected("could not generate an SSH key".to_string());
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| failed())?;
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| failed())?;
    let public = pair.public_key().as_ref();
    let kind = b"ssh-ed25519";
    let mut blob = Vec::with_capacity(8 + kind.len() + public.len());
    for part in [kind.as_slice(), public] {
        let length = u32::try_from(part.len()).unwrap_or(u32::MAX);
        blob.extend_from_slice(&length.to_be_bytes());
        blob.extend_from_slice(part);
    }
    Ok(format!(
        "ssh-ed25519 {} modelrelay-fleet",
        base64::engine::general_purpose::STANDARD.encode(blob)
    ))
}

/// Strips the maker's name from a GPU: `"NVIDIA GeForce RTX 4090"` becomes
/// `"RTX 4090"`.
#[must_use]
pub fn short_gpu(name: &str) -> String {
    let mut rest = name.trim();
    for prefix in ["NVIDIA ", "Nvidia ", "nvidia ", "GeForce ", "Geforce "] {
        if let Some(stripped) = rest.strip_prefix(prefix) {
            rest = stripped.trim_start();
        }
    }
    rest.replace('_', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_gpu_strips_makers() {
        assert_eq!(short_gpu("NVIDIA GeForce RTX 4090"), "RTX 4090");
        assert_eq!(short_gpu("GeForce RTX 3090"), "RTX 3090");
        assert_eq!(short_gpu("NVIDIA A100 80GB PCIe"), "A100 80GB PCIe");
        assert_eq!(short_gpu("RTX_5090"), "RTX 5090");
    }

    #[test]
    fn salad_needs_organization_and_project() {
        let connector = HttpConnector::new();
        let secret = CloudSecret {
            api_key: "key".to_string(),
            organization: Some("org".to_string()),
            project: None,
        };
        assert!(matches!(
            connector.connect(CloudKind::Salad, &secret),
            Err(CloudError::Rejected(_))
        ));
    }

    #[test]
    fn ssh_key_is_openssh_ed25519() {
        let key = throwaway_ssh_key().expect("key");
        let mut parts = key.split(' ');
        assert_eq!(parts.next(), Some("ssh-ed25519"));
        // "AAAAC3NzaC1lZDI1NTE5" is the base64 of the length-prefixed key type.
        assert!(
            parts
                .next()
                .is_some_and(|blob| blob.starts_with("AAAAC3NzaC1lZDI1NTE5"))
        );
    }

    #[test]
    fn secret_debug_is_redacted() {
        let secret = CloudSecret {
            api_key: "top-secret".to_string(),
            organization: None,
            project: None,
        };
        assert!(!format!("{secret:?}").contains("top-secret"));
    }
}
