//! Wire types for virtual models and the GPU fleet that serves them.
//!
//! A *virtual model* is a model ID with no worker behind it until a request
//! arrives. The relay then rents a GPU from a configured cloud, boots the
//! chosen runtime there, and attaches a managed worker to the model's
//! channel. These structs are the request and response bodies of the
//! `/v1/virtual-models`, `/v1/fleet/*`, `/admin/virtual-models`, and
//! `/admin/fleet/*` endpoints, shared by the server, the dashboards, and the
//! cloud control plane.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// The software that serves a virtual model once its instance is up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    /// vLLM's OpenAI-compatible server.
    Vllm,
    /// `SGLang`'s OpenAI-compatible server.
    Sglang,
    /// llama.cpp's `llama-server`, for GGUF files and quantizations.
    #[serde(alias = "llamacpp", alias = "llama.cpp")]
    LlamaCpp,
    /// NInfer-all's native OpenAI-compatible server.
    Ninfer,
    /// Basalt for single-file packs on Blackwell RTX GPUs.
    Basalt,
    /// NVIDIA TensorRT-LLM's OpenAI-compatible server.
    #[serde(rename = "tensorrt_llm", alias = "tensorrt-llm", alias = "trtllm")]
    TensorRtLlm,
    /// A user-supplied Dockerfile, replayed at boot inside its base image.
    Dockerfile,
}

impl RuntimeKind {
    /// Every runtime, in display order.
    pub const ALL: [Self; 7] = [
        Self::Vllm,
        Self::Sglang,
        Self::LlamaCpp,
        Self::Ninfer,
        Self::Basalt,
        Self::TensorRtLlm,
        Self::Dockerfile,
    ];

    /// The wire name used by the fleet API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vllm => "vllm",
            Self::Sglang => "sglang",
            Self::LlamaCpp => "llama_cpp",
            Self::Ninfer => "ninfer",
            Self::Basalt => "basalt",
            Self::TensorRtLlm => "tensorrt_llm",
            Self::Dockerfile => "dockerfile",
        }
    }

    /// A human-readable name for dashboards.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Vllm => "vLLM",
            Self::Sglang => "SGLang",
            Self::LlamaCpp => "llama.cpp",
            Self::Ninfer => "NInfer",
            Self::Basalt => "Basalt",
            Self::TensorRtLlm => "TensorRT-LLM",
            Self::Dockerfile => "Dockerfile",
        }
    }
}

impl fmt::Display for RuntimeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A GPU cloud the fleet can rent instances from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudKind {
    /// `RunPod`.
    Runpod,
    /// Vast.ai.
    Vast,
    /// Lium.
    Lium,
    /// `SaladCloud`.
    Salad,
    /// Clore.ai.
    Clore,
}

impl CloudKind {
    /// Every cloud, in the order the fleet asks them.
    pub const ALL: [Self; 5] = [
        Self::Runpod,
        Self::Vast,
        Self::Lium,
        Self::Salad,
        Self::Clore,
    ];

    /// The wire name (`"runpod"`, `"vast"`, `"lium"`, `"salad"`, `"clore"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Runpod => "runpod",
            Self::Vast => "vast",
            Self::Lium => "lium",
            Self::Salad => "salad",
            Self::Clore => "clore",
        }
    }

    /// A human-readable name for dashboards.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Runpod => "RunPod",
            Self::Vast => "Vast.ai",
            Self::Lium => "Lium",
            Self::Salad => "SaladCloud",
            Self::Clore => "Clore.ai",
        }
    }
}

impl fmt::Display for CloudKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CloudKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|cloud| cloud.as_str() == value.trim().to_ascii_lowercase())
            .ok_or_else(|| format!("unknown GPU cloud `{value}`"))
    }
}

/// An account the fleet holds a secret for: a GPU cloud, or Hugging Face for
/// gated model downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialProvider {
    /// `RunPod` API key.
    Runpod,
    /// Vast.ai API key.
    Vast,
    /// Lium API key.
    Lium,
    /// `SaladCloud` API key (also needs an organization and a project).
    Salad,
    /// Clore.ai API key.
    Clore,
    /// Hugging Face access token, exported to instances as `HF_TOKEN`.
    Huggingface,
}

impl CredentialProvider {
    /// Every provider, clouds first.
    pub const ALL: [Self; 6] = [
        Self::Runpod,
        Self::Vast,
        Self::Lium,
        Self::Salad,
        Self::Clore,
        Self::Huggingface,
    ];

    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Runpod => "runpod",
            Self::Vast => "vast",
            Self::Lium => "lium",
            Self::Salad => "salad",
            Self::Clore => "clore",
            Self::Huggingface => "huggingface",
        }
    }

    /// A human-readable name for dashboards.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Huggingface => "Hugging Face",
            other => match other.cloud() {
                Some(cloud) => cloud.title(),
                None => "",
            },
        }
    }

    /// The GPU cloud this credential rents from, if it is one.
    #[must_use]
    pub const fn cloud(self) -> Option<CloudKind> {
        match self {
            Self::Runpod => Some(CloudKind::Runpod),
            Self::Vast => Some(CloudKind::Vast),
            Self::Lium => Some(CloudKind::Lium),
            Self::Salad => Some(CloudKind::Salad),
            Self::Clore => Some(CloudKind::Clore),
            Self::Huggingface => None,
        }
    }
}

impl From<CloudKind> for CredentialProvider {
    fn from(cloud: CloudKind) -> Self {
        match cloud {
            CloudKind::Runpod => Self::Runpod,
            CloudKind::Vast => Self::Vast,
            CloudKind::Lium => Self::Lium,
            CloudKind::Salad => Self::Salad,
            CloudKind::Clore => Self::Clore,
        }
    }
}

impl fmt::Display for CredentialProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CredentialProvider {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|provider| provider.as_str() == value.trim().to_ascii_lowercase())
            .ok_or_else(|| format!("unknown credential provider `{value}`"))
    }
}

const fn default_true() -> bool {
    true
}

const fn default_gpu_count() -> u32 {
    1
}

const fn default_min_vram_gb() -> u32 {
    24
}

const fn default_min_cpu_cores() -> u32 {
    4
}

const fn default_min_ram_gb() -> u32 {
    16
}

const fn default_disk_gb() -> u32 {
    80
}

/// What a machine must have to serve a virtual model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceConstraints {
    /// Number of GPUs in one instance.
    #[serde(default = "default_gpu_count")]
    pub gpu_count: u32,
    /// Minimum memory of each GPU, in GB.
    #[serde(default = "default_min_vram_gb")]
    pub min_vram_gb: u32,
    /// Optional allow-list of GPU names (case-insensitive substrings such as
    /// `"RTX 4090"` or `"A100"`). Empty accepts any fit NVIDIA card.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_models: Vec<String>,
    /// Minimum CPU cores.
    #[serde(default = "default_min_cpu_cores")]
    pub min_cpu_cores: u32,
    /// Minimum system memory, in GB.
    #[serde(default = "default_min_ram_gb")]
    pub min_ram_gb: u32,
    /// Disk to request, in GB. Must hold the image and the model weights.
    #[serde(default = "default_disk_gb")]
    pub disk_gb: u32,
    /// Highest all-in price to pay for one instance, in dollars an hour.
    /// Unset falls back to the account's `max_instance_hourly_usd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_hourly_usd: Option<f64>,
    /// Clouds this model may rent from. Empty means every cloud with a key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clouds: Vec<CloudKind>,
    /// Only accept these provider-reported regions (case-insensitive exact
    /// labels). An empty list imposes no additional placement restriction.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<String>,
    /// Optional minimum CUDA driver version required by the model binary or
    /// container (e.g. `"12.8"` or `"13.0"`). Passed to cloud placement filters
    /// and verified on the rented host before downloading weights.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_cuda_version: Option<String>,
}

/// Parses a `"major"` or `"major.minor"` CUDA driver version string (such as
/// `"12"`, `"12.8"`, or `"13.0"`) into `(major, minor)`.
#[must_use]
pub fn parse_cuda_version(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (major_str, minor_str) = match trimmed.split_once('.') {
        Some((maj, min)) => (maj, Some(min)),
        None => (trimmed, None),
    };
    if major_str.is_empty() || !major_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let major: u32 = major_str.parse().ok()?;
    if !(10..=25).contains(&major) {
        return None;
    }
    let minor = match minor_str {
        None => 0,
        Some(min) => {
            if min.is_empty() || min.len() > 2 || !min.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let val: u32 = min.parse().ok()?;
            if val > 9 {
                return None;
            }
            val
        }
    };
    Some((major, minor))
}

impl ResourceConstraints {
    /// Unknown locations cannot satisfy an explicit region requirement.
    #[must_use]
    pub fn allows_region(&self, region: Option<&str>) -> bool {
        self.regions.is_empty()
            || region.is_some_and(|reported| {
                !reported.trim().is_empty()
                    && self
                        .regions
                        .iter()
                        .any(|allowed| allowed.trim().eq_ignore_ascii_case(reported.trim()))
            })
    }
}

impl Default for ResourceConstraints {
    fn default() -> Self {
        Self {
            gpu_count: default_gpu_count(),
            min_vram_gb: default_min_vram_gb(),
            gpu_models: Vec::new(),
            min_cpu_cores: default_min_cpu_cores(),
            min_ram_gb: default_min_ram_gb(),
            disk_gb: default_disk_gb(),
            max_hourly_usd: None,
            clouds: Vec::new(),
            regions: Vec::new(),
            min_cuda_version: None,
        }
    }
}

const fn default_max_instances() -> u32 {
    1
}

const fn default_idle_timeout_secs() -> u64 {
    600
}

const fn default_cold_start_timeout_secs() -> u64 {
    900
}

const fn default_boot_timeout_secs() -> u64 {
    2400
}

const fn default_hedge_after_secs() -> u64 {
    420
}

/// How many instances a virtual model may run, and when they come and go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScalingPolicy {
    /// Instances kept running with no demand. Zero means scale to zero.
    #[serde(default)]
    pub min_instances: u32,
    /// Most instances this model may run at once.
    #[serde(default = "default_max_instances")]
    pub max_instances: u32,
    /// Seconds of spare capacity before the spare instances are ended.
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    /// Hard limit on requests one instance serves at a time. Unset uses the
    /// runtime's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<u32>,
    /// Start another instance when queued and in-flight requests reach this
    /// many per instance, counting instances already starting. Unset waits
    /// until demand exceeds the hard limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_up_at_concurrency: Option<u32>,
    /// Seconds demand must stay high before adding each replica. Zero keeps
    /// immediate scaling. Cold starts and minimums do not wait.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub scale_up_sustain_secs: u32,
    /// Seconds a request may wait in the queue for an instance to boot.
    /// Zero keeps the relay's ordinary queue timeout.
    #[serde(default = "default_cold_start_timeout_secs")]
    pub cold_start_timeout_secs: u64,
    /// Seconds an instance may take from rental to a connected worker before
    /// it is ended as failed.
    #[serde(default = "default_boot_timeout_secs")]
    pub boot_timeout_secs: u64,
    /// Seconds an instance may go from its rental without calling home
    /// before a second one is rented on another host, while a request waits
    /// and nothing serves. Whichever serves first is kept and the other is
    /// ended. A healthy host has pulled the image and called home well
    /// within this. Zero never rents a second.
    #[serde(default = "default_hedge_after_secs")]
    pub hedge_after_secs: u64,
    /// Optional seconds an instance may stay in `Booting` (after calling home,
    /// e.g. during a slow weight download) before a second host is raced while
    /// demand or an active warm lease waits and nothing serves. Zero disables
    /// post-contact boot hedging.
    #[serde(default)]
    pub boot_hedge_after_secs: u64,
}

impl Default for ScalingPolicy {
    fn default() -> Self {
        Self {
            min_instances: 0,
            max_instances: default_max_instances(),
            idle_timeout_secs: default_idle_timeout_secs(),
            max_concurrency: None,
            scale_up_at_concurrency: None,
            scale_up_sustain_secs: 0,
            cold_start_timeout_secs: default_cold_start_timeout_secs(),
            boot_timeout_secs: default_boot_timeout_secs(),
            hedge_after_secs: default_hedge_after_secs(),
            boot_hedge_after_secs: 0,
        }
    }
}

/// Where a virtual model's `files` are written on its machine.
pub const MODEL_FILES_DIR: &str = "/tmp/mr-files";

/// A virtual model as its owner registers it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VirtualModelSpec {
    /// The model ID clients put in the `model` field. Any name is allowed.
    pub model_id: String,
    /// The runtime that serves it.
    #[serde(alias = "type")]
    pub runtime: RuntimeKind,
    /// Where the weights come from: a Hugging Face path (`org/repo`), or an
    /// `http(s)` URL to a model file or archive. Anything that does not parse
    /// as an `http(s)` URL is treated as a Hugging Face path. Optional for
    /// the Dockerfile runtime, which receives it as `MODELRELAY_MODEL_SOURCE`.
    #[serde(default)]
    pub source: String,
    /// The Dockerfile text, for the Dockerfile runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
    /// Container image to use instead of the runtime's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Arguments for the runtime's server command, each handed to the
    /// server as one word exactly as given. Any option the server takes may
    /// be set here, and one the relay would set itself is left to the owner.
    /// Accepted as a list of words or as one string typed as on a command
    /// line ([`crate::words::split_words`]); always returned as a list.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "crate::words::words_or_line"
    )]
    pub args: Vec<String>,
    /// Extra environment variables for the server process.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Text files written to the machine before the server starts, by name,
    /// for options that take a file: a chat template, a configuration file.
    /// Each is at [`MODEL_FILES_DIR`]`/<name>`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
    /// Port the server listens on. Only the Dockerfile runtime needs it; the
    /// others have a fixed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Path that answers 200 once the server is ready. Only the Dockerfile
    /// runtime needs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_path: Option<String>,
    /// Context length to configure, in tokens. Unset uses the model's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u32>,
    /// Fields to put in the model's entry in the relay's model list
    /// (`GET /v1/models`), each as given, for what a client cannot learn
    /// from the server itself: that the model reasons, that it takes
    /// images. A field set here is listed over the same field from anywhere
    /// else. Changing them restarts nothing.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub metadata: serde_json::Map<String, serde_json::Value>,
    /// Additional model IDs served by the same instance alongside `model_id`
    /// (for multi-model containers or model aliases). Demand for any listed
    /// model wakes, routes to, and keeps warm the same virtual model's
    /// instances.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_models: Vec<String>,
    /// Named `LoRA` adapters (`model_id -> source`) loaded on the same vLLM
    /// instance via `--enable-lora --lora-modules`. Each source may be an
    /// `http(s)` directory/archive URL or a Hugging Face repo path. Every
    /// adapter key is automatically advertised and routed as a served model ID
    /// alongside `model_id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lora_modules: BTreeMap<String, String>,
    /// What a machine must have.
    #[serde(default)]
    pub constraints: ResourceConstraints,
    /// How many instances, and when.
    #[serde(default)]
    pub scaling: ScalingPolicy,
    /// A disabled model keeps its registration but rents nothing.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl VirtualModelSpec {
    /// Every model ID this virtual model's instances serve: its primary
    /// `model_id`, any `additional_models`, and any `lora_modules` keys,
    /// deduplicated in stable order with `model_id` first.
    #[must_use]
    pub fn served_models(&self) -> Vec<String> {
        let mut out =
            Vec::with_capacity(1 + self.additional_models.len() + self.lora_modules.len());
        out.push(self.model_id.clone());
        for id in &self.additional_models {
            let trimmed = id.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        }
        for id in self.lora_modules.keys() {
            let trimmed = id.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        }
        out
    }
}

/// What the fleet is doing for a virtual model right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VirtualModelState {
    /// No instances and no demand. Costs nothing.
    Cold,
    /// Instances are being rented or are booting.
    Starting,
    /// At least one instance is serving.
    Ready,
    /// Demand exists but the fleet cannot rent for it; see `last_error`.
    Blocked,
    /// The owner disabled it.
    Disabled,
}

/// Observed pressure for the next replica, shared by all IDs of a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScaleUpStatus {
    /// Queued plus serving requests, excluding workers that are draining.
    pub demand: u32,
    /// Total demand required at the current number of ready and starting instances.
    pub required_demand: u32,
    /// Unix seconds when this observation period expires, absent below threshold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eligible_at: Option<u64>,
    /// True only after the fleet has observed the full period.
    pub eligible: bool,
}

/// Advice for the agent about surplus ready replicas. The last replica has
/// its own idle policy and is never included here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScaleDownStatus {
    /// Ready instances to retain at the current demand and warm minimum.
    pub keep_ready: u32,
    /// Extra instances above that target for at least the idle timeout.
    pub eligible: u32,
    /// Unix seconds when another extra instance qualifies if demand stays low.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_at: Option<u64>,
}

/// Live status of a virtual model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualModelStatus {
    /// The summary state.
    pub state: VirtualModelState,
    /// Instances with a connected worker.
    pub instances_ready: u32,
    /// Instances rented or booting.
    pub instances_starting: u32,
    /// Requests waiting in the queue for this model.
    pub queued_requests: u32,
    /// Queued demand can start a rental when another model frees an account slot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting_for_slot: bool,
    /// Requests being served by this model's instances.
    pub in_flight_requests: u32,
    /// Scale-up observation for a model with a nonzero sustain period.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_up: Option<ScaleUpStatus>,
    /// Sustained spare capacity observed by the fleet in agentic mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_down: Option<ScaleDownStatus>,
    /// Why the last launch failed, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Unix seconds of the most recent request for this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_request_at: Option<u64>,
}

/// A registered virtual model with its account and live status.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VirtualModelView {
    /// The registration.
    #[serde(flatten)]
    pub spec: VirtualModelSpec,
    /// The account it belongs to, by its ID.
    #[serde(
        default = "crate::admin_api::stored_account::unnamed",
        alias = "owner_scope",
        deserialize_with = "crate::admin_api::stored_account::deserialize"
    )]
    pub account_id: String,
    /// Unix seconds when it was first registered.
    pub created_at: u64,
    /// Unix seconds when it was last changed.
    pub updated_at: u64,
    /// What the fleet is doing for it.
    pub status: VirtualModelStatus,
    /// Problems with the registration that do not stop it from being saved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The command line that starts the server on a rented machine, with
    /// the owner's arguments in place. Read-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// Response body for listing virtual models.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VirtualModelsResponse {
    /// The account's models.
    pub data: Vec<VirtualModelView>,
    /// Whether the fleet can rent, and if not, why.
    pub fleet: FleetHealth,
}

/// Whether the orchestrator is able to rent instances at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetHealth {
    /// True when the reconcile loop is running.
    pub enabled: bool,
    /// Why it is not, when it is not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Request body for `PUT …/fleet/credentials/{provider}`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialInput {
    /// The secret. Omit it to change the other fields and keep the stored one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// `SaladCloud` organization name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    /// `SaladCloud` project name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// A disabled credential is kept but never rented with.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl fmt::Debug for CredentialInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialInput")
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("organization", &self.organization)
            .field("project", &self.project)
            .field("enabled", &self.enabled)
            .finish()
    }
}

/// The result of asking a provider whether a stored key works.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CredentialCheck {
    /// Whether the provider accepted the key.
    pub ok: bool,
    /// The provider's answer, or the error.
    pub message: String,
    /// The account balance in dollars, where the provider reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance_usd: Option<f64>,
    /// Unix seconds when the check ran.
    pub checked_at: u64,
}

/// A credential slot as the API shows it. The secret is never returned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CredentialView {
    /// Which account this is.
    pub provider: CredentialProvider,
    /// Display name of the provider.
    pub title: String,
    /// Whether a secret is stored.
    pub configured: bool,
    /// Whether the fleet may use it.
    pub enabled: bool,
    /// The last four characters of the secret, to tell keys apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_hint: Option<String>,
    /// `SaladCloud` organization name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    /// `SaladCloud` project name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Unix seconds when it was last saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<u64>,
    /// The most recent verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check: Option<CredentialCheck>,
    /// Why the fleet will not rent from this cloud for some runtimes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Response body for listing credentials.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CredentialsResponse {
    /// One entry per provider, configured or not.
    pub data: Vec<CredentialView>,
}

const fn default_fleet_max_instances() -> u32 {
    8
}

const fn default_fleet_max_hourly_usd() -> f64 {
    10.0
}

const fn default_max_instance_hourly_usd() -> f64 {
    4.0
}

const fn default_agent_poll_interval_secs() -> u64 {
    150
}

const fn default_agent_on_demand_cooldown_secs() -> u64 {
    15
}

const fn default_warm_spare_max_instances() -> u32 {
    1
}

const fn default_warm_spare_ttl_secs() -> u64 {
    300
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

/// Which workload manager orchestrates GPU rentals for an account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrchestratorMode {
    /// Built-in deterministic scaling and placement loop.
    #[default]
    Deterministic,
    /// Optional agentic workload manager powered by `pi-durable` and a
    /// `ModelRelay`-hosted LLM. Safety reconciliation and kill switches still run
    /// in the relay, while scaling and placement decisions are made by the agent.
    Agentic,
}

impl OrchestratorMode {
    /// The wire name (`"deterministic"` or `"agentic"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deterministic => "deterministic",
            Self::Agentic => "agentic",
        }
    }
}

impl fmt::Display for OrchestratorMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Configuration for the optional `pi-durable` agentic workload manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgenticOrchestratorConfig {
    /// `ModelRelay`-hosted model ID used by the workload manager agent
    /// (virtual model, real worker model, or unified pool / grouped model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Optional thinking/reasoning level passed to the selected model
    /// (`"off"`, `"minimal"`, `"low"`, `"medium"`, `"high"`, `"xhigh"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    /// Periodic polling cadence in seconds (default 150 = 2m 30s).
    #[serde(default = "default_agent_poll_interval_secs")]
    pub poll_interval_secs: u64,
    /// Minimum seconds between repeated on-demand triggers for the same model
    /// so request bursts coalesce cleanly (default 15s).
    #[serde(default = "default_agent_on_demand_cooldown_secs")]
    pub on_demand_cooldown_secs: u64,
    /// Optional operator instructions appended to the agent's system prompt
    /// (e.g. cloud preferences, cost goals, SLA priorities).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// When `true` (default), if the agent's own selected model is a cold
    /// virtual model with zero instances, the relay automatically launches one
    /// instance so the agent can wake up without deadlocking.
    #[serde(default = "default_true")]
    pub auto_bootstrap_agent_model: bool,
}

impl Default for AgenticOrchestratorConfig {
    fn default() -> Self {
        Self {
            model_id: None,
            thinking_level: None,
            poll_interval_secs: default_agent_poll_interval_secs(),
            on_demand_cooldown_secs: default_agent_on_demand_cooldown_secs(),
            instructions: None,
            auto_bootstrap_agent_model: true,
        }
    }
}

/// Spending limits and orchestration mode for one account. The fleet refuses to rent past them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetSettings {
    /// Master switch. When off, nothing new is rented for the account.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Most instances alive at once across all the account's models.
    #[serde(default = "default_fleet_max_instances")]
    pub max_instances: u32,
    /// Highest combined hourly rate of all live instances, in dollars.
    #[serde(default = "default_fleet_max_hourly_usd")]
    pub max_hourly_usd: f64,
    /// Highest price for any one instance, in dollars an hour, for models
    /// that do not set their own.
    #[serde(default = "default_max_instance_hourly_usd")]
    pub max_instance_hourly_usd: f64,
    /// Dollars the account may spend in one UTC day. Unset means no daily cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_budget_usd: Option<f64>,
    /// Whether idle and surplus rented instances may be reused across virtual
    /// models (in-place or via cloud image swap) and dynamically reallocated as
    /// request volumes shift.
    #[serde(default = "default_true")]
    pub reuse_instances: bool,
    /// Maximum number of healthy rented instances kept lingering in warm
    /// standby awaiting reuse across the account's virtual models. `0` disables
    /// standby parking while still allowing direct cross-model reallocation.
    #[serde(default = "default_warm_spare_max_instances")]
    pub warm_spare_max_instances: u32,
    /// Seconds an unassigned warm spare may linger in standby before its rental
    /// is ended. `0` ends idle instances immediately rather than parking them.
    #[serde(default = "default_warm_spare_ttl_secs")]
    pub warm_spare_ttl_secs: u64,
    /// Which workload manager orchestrates GPU rentals for this account.
    #[serde(default)]
    pub orchestrator_mode: OrchestratorMode,
    /// Settings for the optional `pi-durable` agentic workload manager.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agentic: Option<AgenticOrchestratorConfig>,
}

impl Default for FleetSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_instances: default_fleet_max_instances(),
            max_hourly_usd: default_fleet_max_hourly_usd(),
            max_instance_hourly_usd: default_max_instance_hourly_usd(),
            daily_budget_usd: None,
            reuse_instances: true,
            warm_spare_max_instances: default_warm_spare_max_instances(),
            warm_spare_ttl_secs: default_warm_spare_ttl_secs(),
            orchestrator_mode: OrchestratorMode::Deterministic,
            agentic: None,
        }
    }
}

/// Request body for `POST …/fleet/instances` to imperatively spin up an
/// instance for a virtual model (on demand or pre-emptively).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaunchInstanceRequest {
    /// Automatic orchestrators set this to enforce the model's scale-up window.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub autoscale: bool,
    /// Registered virtual model ID to launch an instance for.
    pub model_id: String,
    /// Optional specific GPU cloud to rent from (must be allowed by the model
    /// and have an enabled credential).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<CloudKind>,
    /// Optional narrower GPU allow-list for this launch (e.g. `["RTX 4090"]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_models: Option<Vec<String>>,
    /// Optional hourly price ceiling, bounded by model and account limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_hourly_usd: Option<f64>,
    /// Only rent this exact offer. A stale or refused offer requires a new selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_id: Option<String>,
    /// Human-readable reason logged in the fleet event history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional live instance ID to race against on a different host/cloud.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hedge_for: Option<String>,
    /// Optional outdated live instance ID this launch is replacing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
    /// When `true` (default), claim and repurpose a compatible warm standby
    /// instance before renting a fresh cloud GPU (ignored when `offer_id` or
    /// `hedge_for` pins a new rental).
    #[serde(default = "default_true")]
    pub reuse_standby: bool,
}

/// Request body for `POST …/fleet/instances/{id}/reallocate` to dynamically
/// repurpose an existing live GPU instance to another registered virtual model
/// (or reload its current model's updated configuration) without ending the
/// cloud rental.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReallocateInstanceRequest {
    /// Apply the target's automatic scale-up window before moving a GPU.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub autoscale: bool,
    /// Registered virtual model ID to assign to this instance.
    pub model_id: String,
    /// Allow replacing the container image in place on clouds that support it
    /// when the target model uses a different Docker image. Defaults to `true`.
    #[serde(default = "default_true")]
    pub allow_reimage: bool,
    /// Human-readable reason logged in the fleet event history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Request body for draining or ending an instance with an audit reason.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceActionRequest {
    /// Human-readable reason logged in the fleet event history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Request body for `POST …/fleet/models/clear-hold` to clear failure backoffs
/// and configuration holds on a virtual model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearModelHoldRequest {
    /// Virtual model ID whose backoff/hold should be cleared.
    pub model_id: String,
}

/// Where a rented instance is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    /// Recorded, and a cloud is being asked for a machine.
    Requested,
    /// Rented. The cloud is pulling the image and starting the container.
    Provisioning,
    /// The bootstrap script is running: downloading weights, loading the model.
    Booting,
    /// The managed worker is connected and serving.
    Ready,
    /// Rented GPU kept warm with no model loaded, ready for rapid reassignment
    /// to a compatible virtual model before its standby TTL expires.
    Standby,
    /// No new requests are sent to it; in-flight ones are finishing.
    Draining,
    /// The cloud has been asked to end it, and has not confirmed.
    Terminating,
    /// Ended. The record is kept as history.
    Terminated,
}

impl InstanceState {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Provisioning => "provisioning",
            Self::Booting => "booting",
            Self::Ready => "ready",
            Self::Standby => "standby",
            Self::Draining => "draining",
            Self::Terminating => "terminating",
            Self::Terminated => "terminated",
        }
    }

    /// True while the instance may still be billed.
    #[must_use]
    pub const fn is_live(self) -> bool {
        !matches!(self, Self::Terminated)
    }

    /// True while the instance counts as capacity for its model: it serves,
    /// or is on its way to serving.
    #[must_use]
    pub const fn is_capacity(self) -> bool {
        matches!(
            self,
            Self::Requested | Self::Provisioning | Self::Booting | Self::Ready
        )
    }

    /// True while the instance is parked in the account's warm spare pool.
    #[must_use]
    pub const fn is_standby(self) -> bool {
        matches!(self, Self::Standby)
    }
}

impl fmt::Display for InstanceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One rented instance, live or historical.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceView {
    /// The fleet's own ID for it.
    pub id: String,
    /// The account that pays for it.
    #[serde(
        default = "crate::admin_api::stored_account::unnamed",
        alias = "owner_scope",
        deserialize_with = "crate::admin_api::stored_account::deserialize"
    )]
    pub account_id: String,
    /// The virtual model it serves (empty when unassigned in warm `standby`).
    pub model_id: String,
    /// The runtime it runs.
    pub runtime: RuntimeKind,
    /// Container image currently loaded on this instance, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The last virtual model this instance served (shown in warm standby or
    /// after reallocation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model_id: Option<String>,
    /// Target virtual model this instance will switch to once draining finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reassign_to: Option<String>,
    /// Unix seconds when this instance entered warm standby.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standby_since: Option<u64>,
    /// Number of times this rented instance was repurposed without ending the
    /// underlying cloud rental.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub repurposes: u32,
    /// Virtual models whose weights have been cached on this instance's disk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cached_models: Vec<String>,
    /// The cloud it is rented from, once one is chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<CloudKind>,
    /// The cloud's own ID for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_instance_id: Option<String>,
    /// The name it carries on the cloud.
    pub name: String,
    /// Where it is in its life.
    pub state: InstanceState,
    /// The bootstrap script's own word for what it is doing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// Detail for the phase, such as download progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The GPU, such as `"RTX 4090"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<String>,
    /// Number of GPUs.
    pub gpu_count: u32,
    /// Memory of each GPU, in GB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_gb: Option<u32>,
    /// CUDA driver version reported by the cloud listing or host probe, when known (e.g. `"12.8"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_cuda_version: Option<String>,
    /// Where the machine is, as the cloud says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// The all-in rate, in dollars an hour.
    pub hourly_usd: f64,
    /// One-time fees charged at rental.
    pub fixed_usd: f64,
    /// What it has cost so far, estimated from the rate and time rented.
    pub cost_usd: f64,
    /// Unix seconds when the fleet decided to launch it.
    pub created_at: u64,
    /// Unix seconds when the cloud accepted the rental.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rented_at: Option<u64>,
    /// Unix seconds when its worker first connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_at: Option<u64>,
    /// Unix seconds when it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    /// Why it ended, or is ending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
    /// True when it ended without ever serving, or was lost while serving.
    pub failed: bool,
    /// The relay worker ID of its connected worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    /// Requests it is serving now.
    pub in_flight: u32,
    /// True when it serves the model as it was before the model's last
    /// change. It serves on until an instance of the model as it is now does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outdated: bool,
    /// The last lines of its boot log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<String>,
}

/// Response body for listing instances.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstancesResponse {
    /// Instances, newest first.
    pub data: Vec<InstanceView>,
}

/// One line of the fleet's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetEventView {
    /// Monotonic ID within this relay.
    pub id: u64,
    /// Unix seconds when it happened.
    pub at: u64,
    /// The account it belongs to.
    #[serde(
        default = "crate::admin_api::stored_account::unnamed",
        alias = "owner_scope",
        deserialize_with = "crate::admin_api::stored_account::deserialize"
    )]
    pub account_id: String,
    /// What happened, such as `"instance_rented"` or `"launch_failed"`.
    pub kind: String,
    /// The virtual model involved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// The instance involved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// The cloud involved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<CloudKind>,
    /// A sentence for people.
    pub message: String,
}

/// Response body for listing events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetEventsResponse {
    /// Events, newest first.
    pub data: Vec<FleetEventView>,
}

/// Request body for `POST /admin/fleet/transfer`: moves everything the fleet
/// holds for one account to another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetTransferRequest {
    /// The account to move from.
    pub from_account_id: String,
    /// The account to move to.
    pub to_account_id: String,
}

/// What a transfer moved, and what it left because the account it moved to
/// already had its own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetTransferReport {
    /// Virtual models that moved.
    pub models_moved: Vec<String>,
    /// Virtual models both accounts had, where the one that moved was saved
    /// more recently and replaced the other.
    pub models_replaced: Vec<String>,
    /// Virtual models both accounts had, where the one already there was
    /// saved more recently and was kept.
    pub models_kept: Vec<String>,
    /// Cloud keys that moved.
    pub credentials_moved: Vec<CredentialProvider>,
    /// Cloud keys that did not move, because the account already had one
    /// for the same provider.
    pub credentials_kept: Vec<CredentialProvider>,
    /// Whether the spending limits moved. They do not when the account had
    /// saved its own.
    pub settings_moved: bool,
    /// Rented instances that moved with their models and kept running.
    pub instances_moved: Vec<String>,
}

impl FleetTransferReport {
    /// Whether nothing moved and nothing was left.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Spend grouped under one key (a cloud, a model, or a day).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpendBucket {
    /// The cloud name, model ID, or `YYYY-MM-DD` date.
    pub key: String,
    /// Dollars.
    pub usd: f64,
    /// Instance-hours rented.
    pub instance_hours: f64,
    /// Instances launched.
    pub launches: u32,
}

/// What the fleet has spent, estimated from rates and rental time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpendSummary {
    /// Dollars spent since midnight UTC.
    pub today_usd: f64,
    /// Dollars spent in the last 7 days.
    pub last_7d_usd: f64,
    /// Dollars spent in the last 30 days.
    pub last_30d_usd: f64,
    /// Dollars spent since records began.
    pub total_usd: f64,
    /// Combined hourly rate of every live instance.
    pub current_hourly_usd: f64,
    /// Instances alive now.
    pub active_instances: u32,
    /// Instances ever launched.
    pub total_launches: u32,
    /// Instances that ended as failed.
    pub failed_launches: u32,
    /// Spend by cloud.
    pub by_cloud: Vec<SpendBucket>,
    /// Spend by virtual model.
    pub by_model: Vec<SpendBucket>,
    /// Spend by UTC day, oldest first, for the last 30 days.
    pub daily: Vec<SpendBucket>,
}

/// One rentable machine, as shown in an offer preview.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OfferView {
    /// Provider-specific offer/listing identifier, which may be passed back to
    /// [`LaunchInstanceRequest::offer_id`] to target this quote directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_id: Option<String>,
    /// The cloud offering it.
    pub cloud: CloudKind,
    /// The GPU, such as `"RTX 4090"`.
    pub gpu: String,
    /// Number of GPUs.
    pub gpu_count: u32,
    /// Memory of each GPU, in GB.
    pub vram_gb: u32,
    /// CPU cores, where the cloud says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,
    /// System memory in GB, where the cloud says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_gb: Option<u32>,
    /// All-in dollars an hour.
    pub hourly_usd: f64,
    /// One-time fees at rental.
    pub fixed_usd: f64,
    /// Where it is, as the cloud says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// The cloud's word for its hosts: secure, verified, community.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<String>,
    /// The cloud's word for how many are free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<String>,
}

/// A cloud the fleet did not ask, or could not use, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedCloud {
    /// The cloud.
    pub cloud: CloudKind,
    /// Why it contributed no offers.
    pub reason: String,
}

/// Response body for an offer preview: what the fleet would choose from
/// right now for a given virtual model, best first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OffersResponse {
    /// Fit offers, in the order the fleet would try them.
    pub data: Vec<OfferView>,
    /// Clouds that contributed nothing.
    pub skipped: Vec<SkippedCloud>,
}

const fn default_warm_lease_ttl_secs() -> u64 {
    900
}

const fn default_warm_lease_min_instances() -> u32 {
    1
}

/// Request body to create or renew a TTL-bounded warm lease (`POST /v1/fleet/leases`).
///
/// A warm lease pre-warms every listed virtual model in parallel and protects
/// their instances from idle eviction and idle donor reallocation until the
/// lease is explicitly released (`DELETE /v1/fleet/leases/{lease_id}`) or its
/// TTL expires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarmLeaseRequest {
    /// Optional caller-chosen lease ID for idempotent creation and renewal.
    /// Omit to let the relay generate one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
    /// Virtual model IDs (primary IDs or served aliases/`LoRA` names) to hold warm.
    pub models: Vec<String>,
    /// Seconds from now until the lease expires (30..=3600, default 900).
    #[serde(default = "default_warm_lease_ttl_secs")]
    pub ttl_secs: u64,
    /// Minimum warm instances to hold per resolved virtual model (1..=8, default 1).
    #[serde(default = "default_warm_lease_min_instances")]
    pub min_instances: u32,
    /// Optional human-readable label (e.g. session ID or job name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Active TTL-bounded warm lease held by an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarmLeaseView {
    /// Unique lease identifier within the account.
    pub lease_id: String,
    /// Owning account ID.
    pub account_id: String,
    /// Deduplicated model IDs originally requested by the caller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_models: Vec<String>,
    /// Canonical owning virtual model IDs held warm by this lease.
    pub models: Vec<String>,
    /// Requested model IDs that did not match an enabled virtual model (e.g.
    /// self-hosted or external models).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_models: Vec<String>,
    /// Minimum warm instances held per virtual model (capped by each model's `max_instances`).
    pub min_instances: u32,
    /// Requested TTL in seconds.
    pub ttl_secs: u64,
    /// Unix seconds when the lease was first created.
    pub created_at: u64,
    /// Unix seconds when the lease was last created or renewed.
    pub updated_at: u64,
    /// Unix seconds when the lease automatically expires if not renewed.
    pub expires_at: u64,
    /// Seconds remaining until expiry at response time.
    pub remaining_secs: u64,
    /// Optional caller-supplied label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Response body listing active warm leases for an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarmLeasesResponse {
    /// Active (non-expired) warm leases.
    pub data: Vec<WarmLeaseView>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_accepts_type_alias_and_fills_defaults() {
        let spec: VirtualModelSpec = serde_json::from_str(
            r#"{"model_id":"my-checkpoint","type":"vllm","source":"org/repo"}"#,
        )
        .expect("spec parses");
        assert_eq!(spec.runtime, RuntimeKind::Vllm);
        assert_eq!(spec.constraints.gpu_count, 1);
        assert_eq!(spec.constraints.min_vram_gb, 24);
        assert_eq!(spec.scaling.max_instances, 1);
        assert_eq!(spec.scaling.min_instances, 0);
        assert_eq!(spec.scaling.scale_up_at_concurrency, None);
        assert!(
            serde_json::to_value(&spec.scaling)
                .unwrap()
                .get("scale_up_at_concurrency")
                .is_none()
        );
        assert!(spec.enabled);
    }

    #[test]
    fn runtime_wire_names_round_trip() {
        for runtime in RuntimeKind::ALL {
            let wire = serde_json::json!(runtime);
            assert_eq!(wire, runtime.as_str());
            assert_eq!(
                serde_json::from_value::<RuntimeKind>(wire).unwrap(),
                runtime
            );
            assert_ne!(runtime.title(), "");
        }
        for raw in ["tensorrt-llm", "trtllm"] {
            let value = serde_json::json!(raw);
            assert_eq!(
                serde_json::from_value::<RuntimeKind>(value).unwrap(),
                RuntimeKind::TensorRtLlm
            );
        }
    }

    #[test]
    fn runtime_kind_accepts_llama_cpp_spellings() {
        for raw in ["\"llama_cpp\"", "\"llamacpp\"", "\"llama.cpp\""] {
            let kind: RuntimeKind = serde_json::from_str(raw).expect("kind parses");
            assert_eq!(kind, RuntimeKind::LlamaCpp);
        }
    }

    #[test]
    fn credential_provider_round_trips_and_maps_to_cloud() {
        for provider in CredentialProvider::ALL {
            assert_eq!(
                provider.as_str().parse::<CredentialProvider>(),
                Ok(provider)
            );
        }
        assert_eq!(CredentialProvider::Huggingface.cloud(), None);
        assert_eq!(
            CredentialProvider::from(CloudKind::Salad).cloud(),
            Some(CloudKind::Salad)
        );
    }

    #[test]
    fn credential_input_debug_never_prints_the_secret() {
        let input = CredentialInput {
            api_key: Some("super-secret".to_string()),
            organization: None,
            project: None,
            enabled: true,
        };
        assert!(!format!("{input:?}").contains("super-secret"));
    }
}
