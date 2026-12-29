//! The runtimes: what image each needs, how its model is fetched, and
//! the command that serves it.
//!
//! Everything here is pure. A [`RuntimePlan`] is the part of the boot script
//! that differs between runtimes; [`crate::bootstrap`] wraps it in the part
//! that does not.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use modelrelay_protocol::fleet_api::{RuntimeKind, VirtualModelSpec};
use modelrelay_protocol::words::quote_word;
use sha2::{Digest, Sha256};

use crate::dockerfile::parse_dockerfile;
use crate::shell::quote;
use crate::source::{ModelSource, parse_source};

/// The most files a model may carry.
const MAX_FILES: usize = 16;
/// The most additional model aliases or `LoRA` modules a single virtual model may serve.
const MAX_EXTRA_MODELS: usize = 32;
/// The most a model's files may come to together. They travel in the boot
/// script of every machine rented for it.
const MAX_FILES_BYTES: usize = 512 * 1024;
/// The most the fields a model sets for the relay's model list may come to,
/// as JSON. They are sent with every listing.
const MAX_METADATA_BYTES: usize = 16 * 1024;

/// Default image for vLLM.
pub const VLLM_IMAGE: &str = "vllm/vllm-openai:latest";
/// Default image for `SGLang`.
pub const SGLANG_IMAGE: &str = "lmsysorg/sglang:latest";
/// Default image for llama.cpp.
pub const LLAMA_CPP_IMAGE: &str = "ghcr.io/ggml-org/llama.cpp:server-cuda";

/// NInfer-all CUDA 13.4, Linux amd64, upstream revision 3e1c3bce02b5.
pub const NINFER_IMAGE: &str = "ghcr.io/iamwavecut/ninfer-all@sha256:91bc6507b775cdb515a730f0bdef4ad3f0ed7fdd50eb473b1a32642f527b13d2";
/// CUDA base for Basalt's Linux release.
pub const BASALT_IMAGE: &str = "nvidia/cuda:13.0.2-runtime-ubuntu24.04";
/// NVIDIA's release image includes the `trtllm-serve` command.
pub const TENSORRT_LLM_IMAGE: &str = "nvcr.io/nvidia/tensorrt-llm/release:1.3.0";

/// Store the defaults so placement, manual launches and warm reuse all
/// see the same constraints as the model owner.
pub(crate) fn apply_machine_defaults(spec: &mut VirtualModelSpec) {
    let need = &mut spec.constraints;
    if spec.runtime == RuntimeKind::Basalt
        || (matches!(spec.runtime, RuntimeKind::TensorRtLlm | RuntimeKind::Ninfer)
            && spec.image.is_none())
    {
        need.min_cuda_version.get_or_insert_with(|| "13.0".into());
    }
    if spec.runtime == RuntimeKind::Basalt && need.gpu_models.is_empty() {
        need.gpu_models = [
            "RTX 5090",
            "RTX 5080",
            "RTX 5070",
            "RTX 5060",
            "RTX 5050",
            "RTX PRO 6000 Blackwell",
            "RTX PRO 5000 Blackwell",
            "RTX PRO 4500 Blackwell",
            "RTX PRO 4000 Blackwell",
        ]
        .map(String::from)
        .into();
    }
}

/// Requests a runtime is sent at once when the owner sets no limit.
#[must_use]
pub const fn default_concurrency(runtime: RuntimeKind) -> u32 {
    match runtime {
        RuntimeKind::Vllm | RuntimeKind::Sglang | RuntimeKind::TensorRtLlm => 16,
        RuntimeKind::Basalt | RuntimeKind::Ninfer => 1,
        RuntimeKind::LlamaCpp | RuntimeKind::Dockerfile => 4,
    }
}

pub(crate) fn max_concurrency(spec: &VirtualModelSpec) -> u32 {
    spec.scaling
        .max_concurrency
        .unwrap_or_else(|| default_concurrency(spec.runtime))
}

/// How to serve one virtual model on a rented machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePlan {
    /// The container image to rent.
    pub image: String,
    /// Bash that fetches the model. It may set `MR_MODEL_PATH`.
    pub prepare: String,
    /// Bash that replays a Dockerfile's build steps. Empty otherwise.
    pub setup: String,
    /// The bash command line that starts the server.
    pub command: String,
    /// The port the server listens on, on localhost.
    pub port: u16,
    /// The path polled to learn the server is ready.
    pub health_path: String,
    /// Take any answer below 500 as ready, not only a 2xx. For servers the
    /// fleet knows nothing about.
    pub health_lenient: bool,
    /// Requests the worker sends the server at once.
    pub max_concurrency: u32,
    /// Environment exported before the server starts.
    pub env: BTreeMap<String, String>,
    /// Files written to the machine, by name, before the server starts.
    pub files: BTreeMap<String, String>,
    /// Things the owner should know that did not stop registration.
    pub warnings: Vec<String>,
}

/// Checks a spec and plans its runtime.
///
/// # Errors
///
/// Returns a sentence for the owner when the spec cannot be served.
pub fn plan(spec: &VirtualModelSpec) -> Result<RuntimePlan, String> {
    validate_fields(spec)?;
    validate_metadata(spec)?;
    let source = parse_source(&spec.source)?;
    let mut plan = match spec.runtime {
        RuntimeKind::Vllm => vllm(spec, &source)?,
        RuntimeKind::Sglang => sglang(spec, &source)?,
        RuntimeKind::LlamaCpp => llama_cpp(spec, &source)?,
        RuntimeKind::Ninfer => ninfer::plan(spec, &source)?,
        RuntimeKind::Basalt => basalt(spec, &source)?,
        RuntimeKind::TensorRtLlm => tensorrt_llm(spec, &source)?,
        RuntimeKind::Dockerfile => dockerfile(spec, &source)?,
    };
    if let ModelSource::HuggingFace {
        repo, file: None, ..
    } = &source
        && matches!(spec.runtime, RuntimeKind::Vllm | RuntimeKind::Sglang)
        && !repo.contains("--")
        && !owner_sets(spec, &["--download-dir"])
    {
        let cache = quote(&format!("models--{}", repo.replace('/', "--")));
        plan.prepare
            .insert_str(0, &format!("mr_reuse_hub_blobs {cache}\n"));
    }
    for arg in &spec.args {
        let _ = write!(plan.command, " {}", quote_word(arg));
    }
    if spec.runtime != RuntimeKind::Dockerfile {
        if let Some(theirs) = owner_value(spec, &["--port"])
            && theirs.parse::<u16>().ok() != Some(plan.port)
        {
            plan.warnings.push(format!(
                "The arguments set --port, but the relay looks for the server on port {}. \
                 Set the model's port instead and leave --port out.",
                plan.port
            ));
        }
        let name = match spec.runtime {
            RuntimeKind::LlamaCpp => ["--alias", "-a"].as_slice(),
            RuntimeKind::Ninfer => ["--model-id"].as_slice(),
            RuntimeKind::Basalt => ["--alias"].as_slice(),
            _ => ["--served-model-name"].as_slice(),
        };
        if owner_sets(spec, name) {
            plan.warnings.push(format!(
                "The arguments set {} themselves. Requests reach the server asking for `{}`, \
                 so it has to answer to that name.",
                name[0], spec.model_id
            ));
        }
    }
    plan.env.clone_from(&spec.env);
    plan.files.clone_from(&spec.files);
    if let Some(path) = &spec.health_path {
        plan.health_path.clone_from(path);
        plan.health_lenient = false;
    }
    Ok(plan)
}

/// The value the owner's arguments give one of `flags`, when they set it:
/// `--flag value`, `--flag=value`, or either with underscores for the
/// dashes, as vLLM and `SGLang` also accept. `Some("")` when the flag comes
/// last or bare.
fn owner_value<'a>(spec: &'a VirtualModelSpec, flags: &[&str]) -> Option<&'a str> {
    let mut found = None;
    for (at, arg) in spec.args.iter().enumerate() {
        if !arg.starts_with('-') {
            continue;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        let name = if name.starts_with("--") {
            name.replace('_', "-")
        } else {
            name.to_string()
        };
        if flags
            .iter()
            .any(|flag| *flag == name || (flag.contains('_') && flag.replace('_', "-") == name))
        {
            // The last one given is the one the server goes by.
            found = Some(inline.unwrap_or_else(|| {
                spec.args
                    .get(at + 1)
                    .filter(|next| !next.starts_with("--"))
                    .map_or("", String::as_str)
            }));
        }
    }
    found
}

/// Whether the owner's arguments set one of `flags` themselves. The relay
/// then leaves its own out: the owner's word is the one that counts.
fn owner_sets(spec: &VirtualModelSpec, flags: &[&str]) -> bool {
    owner_value(spec, flags).is_some()
}

/// Adds ` flag value` to a command unless the owner's arguments set the
/// flag, under any of its names, themselves.
fn relay_flag(command: &mut String, spec: &VirtualModelSpec, names: &[&str], value: &str) {
    if !owner_sets(spec, names) {
        let _ = write!(command, " {} {value}", names[0]);
    }
}

/// The context length a model is configured to serve one request with, in
/// tokens, when its configuration says: the owner's own argument for it
/// when that is a plain number, else `context_length`.
///
/// `None` leaves it to the model and the machine: vLLM then serves as much
/// as fits the GPU it lands on, and the figure is known once an instance
/// has served.
#[must_use]
pub fn configured_context(spec: &VirtualModelSpec) -> Option<u32> {
    let flags: &[&str] = match spec.runtime {
        RuntimeKind::Vllm => &["--max-model-len"],
        RuntimeKind::Sglang => &["--context-length"],
        RuntimeKind::LlamaCpp => &["--ctx-size", "-c"],
        RuntimeKind::Basalt | RuntimeKind::Ninfer => &["--max-context"],
        RuntimeKind::TensorRtLlm => &["--max-seq-len"],
        RuntimeKind::Dockerfile => &[],
    };
    let Some(given) = owner_value(spec, flags) else {
        return spec.context_length;
    };
    let given = given.parse::<u32>().ok().filter(|tokens| *tokens > 0)?;
    if spec.runtime != RuntimeKind::LlamaCpp {
        return Some(given);
    }
    // llama.cpp shares the figure it is given among its slots.
    let slots = match owner_value(spec, &["--parallel", "-np"]) {
        Some(slots) => slots.parse::<u32>().ok().filter(|slots| *slots > 0)?,
        None => max_concurrency(spec),
    };
    Some(given / slots.max(1)).filter(|tokens| *tokens > 0)
}

/// A short hash of everything about a spec that a running instance was
/// started with. When it changes, instances started under the old one are
/// replaced.
#[must_use]
pub fn fingerprint(spec: &VirtualModelSpec) -> String {
    let mut parts = vec![
        serde_json::json!(spec.runtime),
        serde_json::json!(spec.source.trim()),
        serde_json::json!(spec.dockerfile),
        serde_json::json!(spec.image),
        serde_json::json!(spec.args),
        serde_json::json!(spec.env),
        serde_json::json!(spec.files),
        serde_json::json!(spec.port),
        serde_json::json!(spec.health_path),
        serde_json::json!(spec.context_length),
        serde_json::json!(spec.constraints.gpu_count),
        serde_json::json!(spec.scaling.max_concurrency),
    ];
    // Preserve exact historical hashes for single-model specs without aliases or LoRAs.
    if !spec.additional_models.is_empty() || !spec.lora_modules.is_empty() {
        parts.push(serde_json::json!(spec.additional_models));
        parts.push(serde_json::json!(spec.lora_modules));
    }
    if let Some(min_cuda) = spec.constraints.min_cuda_version.as_deref() {
        parts.push(serde_json::json!(min_cuda));
    }
    let digest = Sha256::digest(serde_json::Value::Array(parts).to_string().as_bytes());
    digest.iter().take(8).fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn short_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    digest.iter().take(8).fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// Whether a model's scaling settings are ones the fleet can keep to.
fn validate_scaling(spec: &VirtualModelSpec) -> Result<(), String> {
    let scaling = &spec.scaling;
    if !(1..=64).contains(&scaling.max_instances) {
        return Err("the most instances must be between 1 and 64".to_string());
    }
    if scaling.min_instances > scaling.max_instances {
        return Err("the fewest instances cannot exceed the most".to_string());
    }
    if !(30..=604_800).contains(&scaling.idle_timeout_secs) {
        return Err("the idle timeout must be between 30 seconds and 7 days".to_string());
    }
    if scaling.scale_up_sustain_secs > 7200 {
        return Err("scale_up_sustain_secs must be between 0 and 7200 seconds".to_string());
    }
    if !(10..=7200).contains(&scaling.cold_start_timeout_secs) {
        return Err("the cold start timeout must be between 10 seconds and 2 hours".to_string());
    }
    if !(300..=21_600).contains(&scaling.boot_timeout_secs) {
        return Err("the boot timeout must be between 5 minutes and 6 hours".to_string());
    }
    if scaling.hedge_after_secs != 0 && !(60..=7200).contains(&scaling.hedge_after_secs) {
        return Err(
            "the wait before a second machine must be between 1 minute and 2 hours, or 0 for never"
                .to_string(),
        );
    }
    if scaling.boot_hedge_after_secs != 0 && !(60..=3600).contains(&scaling.boot_hedge_after_secs) {
        return Err(
            "the boot hedge wait must be between 1 minute and 1 hour, or 0 for never".to_string(),
        );
    }
    let limit = max_concurrency(spec);
    if !(1..=4096).contains(&limit) {
        return Err("the concurrency must be between 1 and 4096".to_string());
    }
    if scaling
        .scale_up_at_concurrency
        .is_some_and(|threshold| !(1..=limit).contains(&threshold))
    {
        return Err(format!(
            "scale_up_at_concurrency must be between 1 and {limit} (max_concurrency)"
        ));
    }
    Ok(())
}

fn validate_fields(spec: &VirtualModelSpec) -> Result<(), String> {
    validate_model_id(&spec.model_id)?;
    if let Some(image) = &spec.image {
        if spec.runtime == RuntimeKind::Dockerfile {
            return Err(
                "the image comes from the Dockerfile's FROM line; leave `image` unset".to_string(),
            );
        }
        let ok = !image.is_empty()
            && image.len() <= 255
            && image
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._/:@-".contains(c));
        if !ok {
            return Err(format!("`{image}` is not a valid image name"));
        }
    }
    for (name, value) in &spec.env {
        let mut chars = name.chars();
        let ok = chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !ok {
            return Err(format!("`{name}` is not a valid environment variable name"));
        }
        if name.starts_with("MR_") {
            return Err(format!("`{name}`: names starting with MR_ are reserved"));
        }
        if value.contains('\0') {
            return Err(format!("the value of `{name}` contains a NUL byte"));
        }
    }
    if spec.args.iter().any(|arg| arg.contains('\0')) {
        return Err("arguments must not contain a NUL byte".to_string());
    }
    validate_files(spec)?;
    validate_extra_models(spec)?;
    if spec.port == Some(0) {
        return Err("the port must be between 1 and 65535".to_string());
    }
    if let Some(path) = &spec.health_path {
        let ok = path.starts_with('/')
            && path.len() <= 200
            && path
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._~/?=&%-".contains(c));
        if !ok {
            return Err("the health path must look like `/health`".to_string());
        }
    }
    if spec.context_length == Some(0) {
        return Err("the context length must be at least 1".to_string());
    }
    let need = &spec.constraints;
    if !(1..=16).contains(&need.gpu_count) {
        return Err("the GPU count must be between 1 and 16".to_string());
    }
    if !(1..=1024).contains(&need.min_vram_gb) {
        return Err("the GPU memory must be between 1 and 1024 GB".to_string());
    }
    if !(1..=512).contains(&need.min_cpu_cores) {
        return Err("the CPU cores must be between 1 and 512".to_string());
    }
    if !(1..=4096).contains(&need.min_ram_gb) {
        return Err("the memory must be between 1 and 4096 GB".to_string());
    }
    if !(20..=4000).contains(&need.disk_gb) {
        return Err("the disk must be between 20 and 4000 GB".to_string());
    }
    if need
        .max_hourly_usd
        .is_some_and(|price| !price.is_finite() || price <= 0.0)
    {
        return Err("the price limit must be above zero".to_string());
    }
    if need.regions.iter().any(|region| region.trim().is_empty()) {
        return Err("region names must not be blank".to_string());
    }
    if let Some(min_cuda) = need.min_cuda_version.as_deref()
        && modelrelay_protocol::fleet_api::parse_cuda_version(min_cuda).is_none()
    {
        return Err(format!(
            "`{min_cuda}` is not a valid minimum CUDA version (use e.g. `12.8` or `13.0`)"
        ));
    }
    validate_scaling(spec)?;
    Ok(())
}

/// Checks a model ID: what clients put in a request's `model` field.
///
/// # Errors
///
/// Returns a sentence for the owner when the ID cannot be used.
pub fn validate_model_id(model_id: &str) -> Result<(), String> {
    if model_id.is_empty() || model_id.len() > 200 {
        return Err("the model ID must be 1 to 200 characters".to_string());
    }
    let ok = model_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.:/@+".contains(c));
    if !ok || model_id.starts_with('/') || model_id.ends_with('/') || model_id.contains("//") {
        return Err(
            "the model ID may use letters, digits and - _ . : / @ +, and cannot start or end with /"
                .to_string(),
        );
    }
    if model_id == "*" {
        return Err("`*` is not a model ID".to_string());
    }
    Ok(())
}

/// Checks the names and sizes of a model's files.
fn validate_files(spec: &VirtualModelSpec) -> Result<(), String> {
    if spec.files.len() > MAX_FILES {
        return Err(format!("a model may have at most {MAX_FILES} files"));
    }
    let mut total = 0;
    for (name, content) in &spec.files {
        let ok = !name.is_empty()
            && name.len() <= 100
            && !name.starts_with('.')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if !ok {
            return Err(format!(
                "`{name}` is not a valid file name: use letters, digits, dots, dashes and \
                 underscores, and do not start with a dot"
            ));
        }
        if content.contains('\0') {
            return Err(format!("the file `{name}` contains a NUL byte"));
        }
        total += content.len();
    }
    if total > MAX_FILES_BYTES {
        return Err(format!(
            "the model's files come to more than {} KiB together",
            MAX_FILES_BYTES / 1024
        ));
    }
    Ok(())
}

/// Checks `additional_models` and `lora_modules`.
fn validate_extra_models(spec: &VirtualModelSpec) -> Result<(), String> {
    if spec.additional_models.len() > MAX_EXTRA_MODELS {
        return Err(format!(
            "a virtual model may declare at most {MAX_EXTRA_MODELS} additional models"
        ));
    }
    if spec.lora_modules.len() > MAX_EXTRA_MODELS {
        return Err(format!(
            "a virtual model may declare at most {MAX_EXTRA_MODELS} LoRA modules"
        ));
    }
    if !spec.lora_modules.is_empty() && spec.runtime != RuntimeKind::Vllm {
        return Err("`lora_modules` is only supported for the vLLM runtime".to_string());
    }
    let mut seen = std::collections::HashSet::new();
    seen.insert(spec.model_id.as_str());
    for raw in &spec.additional_models {
        let id = raw.trim();
        validate_model_id(id)?;
        if !seen.insert(id) {
            return Err(format!(
                "additional model `{id}` duplicates another model ID in this virtual model"
            ));
        }
    }
    for (raw_name, raw_source) in &spec.lora_modules {
        let name = raw_name.trim();
        validate_model_id(name)?;
        if name == spec.model_id {
            return Err(format!(
                "LoRA module `{name}` cannot reuse the base `model_id`; give the base model its own `model_id`"
            ));
        }
        if !seen.insert(name) {
            return Err(format!(
                "LoRA module `{name}` duplicates another model ID in this virtual model"
            ));
        }
        match parse_source(raw_source)? {
            ModelSource::Url(_)
            | ModelSource::HuggingFace {
                file: None,
                quant: None,
                revision: None,
                ..
            } => {}
            ModelSource::None => {
                return Err(format!(
                    "LoRA module `{name}` needs a source URL or Hugging Face repo"
                ));
            }
            ModelSource::HuggingFace { .. } => {
                return Err(format!(
                    "LoRA module `{name}` must be a URL or plain Hugging Face repo (`org/repo`)"
                ));
            }
        }
    }
    Ok(())
}

/// Checks the fields a model sets for the relay's model list.
fn validate_metadata(spec: &VirtualModelSpec) -> Result<(), String> {
    for name in ["id", "object", "virtual_model"] {
        if spec.metadata.contains_key(name) {
            return Err(format!(
                "`{name}` is the relay's to set in the model list: leave it out of `metadata`"
            ));
        }
    }
    if spec.metadata.keys().any(String::is_empty) {
        return Err("a field in `metadata` has no name".to_string());
    }
    let size = serde_json::to_string(&spec.metadata).map_or(usize::MAX, |json| json.len());
    if size > MAX_METADATA_BYTES {
        return Err(format!(
            "`metadata` comes to more than {} KiB",
            MAX_METADATA_BYTES / 1024
        ));
    }
    Ok(())
}

fn empty_plan(spec: &VirtualModelSpec, image: &str, port: u16) -> RuntimePlan {
    RuntimePlan {
        image: spec.image.clone().unwrap_or_else(|| image.to_string()),
        prepare: String::new(),
        setup: String::new(),
        command: String::new(),
        port: spec.port.unwrap_or(port),
        health_path: "/health".to_string(),
        health_lenient: false,
        max_concurrency: max_concurrency(spec),
        env: BTreeMap::new(),
        files: BTreeMap::new(),
        warnings: Vec::new(),
    }
}

fn full_commit(revision: &str) -> bool {
    revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Prepare an explicit model URL or Hub file for this runtime.
fn download(spec: &VirtualModelSpec, source: &ModelSource) -> String {
    let url = quote(&source.download_url().unwrap_or_default());
    if matches!(source, ModelSource::Url(_))
        && spec.env.is_empty()
        && match spec.runtime {
            RuntimeKind::Vllm => spec.image.is_none() && spec.args.is_empty(),
            RuntimeKind::Sglang => sglang_builtin_loader(spec),
            RuntimeKind::LlamaCpp
            | RuntimeKind::Dockerfile
            | RuntimeKind::Basalt
            | RuntimeKind::Ninfer
            | RuntimeKind::TensorRtLlm => false,
        }
    {
        return format!("mr_download_model {url} '' safetensors-export\n");
    }
    // Only native GGUF loaders can read a pinned Hub snapshot in place.
    if matches!(spec.runtime, RuntimeKind::Vllm | RuntimeKind::LlamaCpp)
        && let ModelSource::HuggingFace {
            repo,
            revision: Some(revision),
            file: Some(file),
            ..
        } = source
        && full_commit(revision)
        && !repo.contains("--")
        && file.to_ascii_lowercase().ends_with(".gguf")
        && !file.contains(['%', '?', '#', '\\'])
        && file.split('/').all(|part| !matches!(part, "" | "." | ".."))
    {
        let snapshot = format!(
            "models--{}/snapshots/{}/{}",
            repo.replace('/', "--"),
            revision.to_ascii_lowercase(),
            file
        );
        return format!("mr_download_model {url} {}\n", quote(&snapshot));
    }
    format!("mr_download_model {url}\n")
}

fn vllm(spec: &VirtualModelSpec, source: &ModelSource) -> Result<RuntimePlan, String> {
    let mut plan = empty_plan(spec, VLLM_IMAGE, 8000);
    let mut revision = None;
    let model = match source {
        ModelSource::None => {
            return Err("vLLM needs a source: a Hugging Face path or a URL".to_string());
        }
        ModelSource::HuggingFace { quant: Some(_), .. } => {
            return Err(
                "a quantization tag (`repo:Q4_K_M`) is for llama.cpp; give vLLM a repository or a file"
                    .to_string(),
            );
        }
        ModelSource::HuggingFace {
            repo,
            revision: rev,
            file: None,
            ..
        } => {
            revision.clone_from(rev);
            quote(repo)
        }
        other => {
            plan.prepare = download(spec, other);
            plan.prepare.push_str("mr_require_model_dir gguf\n");
            if spec.lora_modules.is_empty() {
                "\"$MR_MODEL_PATH\"".to_string()
            } else {
                plan.prepare
                    .push_str("MR_BASE_MODEL_PATH=\"$MR_MODEL_PATH\"\n");
                "\"$MR_BASE_MODEL_PATH\"".to_string()
            }
        }
    };
    let mut lora_args = Vec::with_capacity(spec.lora_modules.len());
    for (idx, (name, raw_src)) in spec.lora_modules.iter().enumerate() {
        let name = name.trim();
        match parse_source(raw_src)? {
            ModelSource::Url(url) => {
                let key = short_hash(url.trim());
                let _ = writeln!(
                    plan.prepare,
                    "mr_download_lora {} {}",
                    quote(&url),
                    quote(&key)
                );
                let _ = writeln!(plan.prepare, "MR_LORA_{idx}=\"$MR_LORA_PATH\"");
                lora_args.push(format!("{}=\"$MR_LORA_{idx}\"", quote(name)));
            }
            ModelSource::HuggingFace { repo, .. } => {
                lora_args.push(quote(&format!("{name}={repo}")));
            }
            ModelSource::None => unreachable!("validated in validate_extra_models"),
        }
    }
    let port = plan.port.to_string();
    let command = &mut plan.command;
    *command = format!("vllm serve {model}");
    relay_flag(
        command,
        spec,
        &["--served-model-name"],
        &quote(&spec.model_id),
    );
    relay_flag(command, spec, &["--host"], "127.0.0.1");
    relay_flag(command, spec, &["--port"], &port);
    if let Some(revision) = revision {
        relay_flag(command, spec, &["--revision"], &quote(&revision));
    }
    if let Some(context) = spec.context_length {
        relay_flag(command, spec, &["--max-model-len"], &context.to_string());
    } else if spec.image.is_none() {
        // Left to itself vLLM refuses to start unless a request as long as
        // the model's whole context fits in the GPU's memory, and many
        // models declare far more than a rented GPU holds. `auto` serves the
        // longest context that fits. An image the owner chose may be too
        // old to know the word, so only the default image is told.
        relay_flag(command, spec, &["--max-model-len"], "auto");
    }
    if spec.constraints.gpu_count > 1 {
        relay_flag(
            command,
            spec,
            &["--tensor-parallel-size", "-tp"],
            &spec.constraints.gpu_count.to_string(),
        );
    }
    if !lora_args.is_empty() {
        if !owner_sets(spec, &["--enable-lora"]) {
            command.push_str(" --enable-lora");
        }
        relay_flag(
            command,
            spec,
            &["--max-loras"],
            &lora_args.len().to_string(),
        );
        if !owner_sets(spec, &["--lora-modules"]) {
            let _ = write!(command, " --lora-modules {}", lora_args.join(" "));
        }
    }
    Ok(plan)
}

/// Whether the relay can use the built-in `SGLang` loader's file selection.
fn sglang_builtin_loader(spec: &VirtualModelSpec) -> bool {
    if spec.image.is_some() || spec.env.contains_key("SGLANG_USE_MODELSCOPE") {
        return false;
    }
    if spec.args.is_empty() {
        return true;
    }
    // With tuned arguments, preserve the local snapshot for external model
    // implementations which may open more files than the built-in loader.
    if spec.env.keys().any(|name| {
        name.starts_with("SGLANG_EXTERNAL_")
            || matches!(name.as_str(), "SGLANG_PLUGINS" | "PYTHONPATH")
    }) {
        return false;
    }
    // Each option below takes a single value and leaves artifact selection
    // to the loader. Keep unknown options on the full-snapshot path.
    let mut words = spec.args.iter().map(String::as_str);
    while let Some(word) = words.next() {
        let mut parts = word.splitn(2, '=');
        let flag = parts.next().unwrap_or_default();
        if !matches!(
            flag,
            "--tool-call-parser"
                | "--reasoning-parser"
                | "--mem-fraction-static"
                | "--chunked-prefill-size"
                | "--context-length"
                | "--max-running-requests"
                | "--tensor-parallel-size"
                | "--tp-size"
                | "--tp"
        ) {
            return false;
        }
        let Some(value) = parts.next().or_else(|| words.next()) else {
            return false;
        };
        if value.is_empty()
            || (value.starts_with('-') && !(flag == "--chunked-prefill-size" && value == "-1"))
        {
            return false;
        }
    }
    true
}

/// Bootstrap step that sets `MR_REVISION` to the commit of a moving ref.
fn resolve_hub_revision(repo: &str, revision: &str) -> String {
    // The config's cache path contains its commit. Fetching one named file
    // avoids listing the repo and records the ref for offline starts. Some
    // snapshot layouts omit a root config.
    format!(
        r#"mr_phase downloading 'resolving the model revision'
MR_REVISION=$(python3 - {} {} <<'MR_RESOLVE_REVISION'
import sys
from pathlib import Path
from huggingface_hub import hf_hub_download
from huggingface_hub.utils import EntryNotFoundError
repo, revision = sys.argv[1:]
try:
    snapshot = Path(hf_hub_download(repo, "config.json", revision=revision)).parent
except EntryNotFoundError:
    from huggingface_hub import snapshot_download
    snapshot = Path(snapshot_download(repo, revision=revision, allow_patterns=["config.json"]))
print(snapshot.name)
MR_RESOLVE_REVISION
) || mr_fail {}
"#,
        quote(repo),
        quote(revision),
        quote(&format!("could not resolve {repo} at revision {revision}")),
    )
}

fn sglang(spec: &VirtualModelSpec, source: &ModelSource) -> Result<RuntimePlan, String> {
    let mut plan = empty_plan(spec, SGLANG_IMAGE, 30000);
    let mut native_revision = None;
    let model = match source {
        ModelSource::None => {
            return Err("SGLang needs a source: a Hugging Face path or a URL".to_string());
        }
        ModelSource::HuggingFace { quant: Some(_), .. } => {
            return Err(
                "a quantization tag (`repo:Q4_K_M`) is for llama.cpp; give SGLang a repository"
                    .to_string(),
            );
        }
        ModelSource::HuggingFace {
            repo,
            revision: None,
            file: None,
            ..
        } => quote(repo),
        ModelSource::HuggingFace {
            repo,
            revision: Some(revision),
            file: None,
            ..
        } if sglang_builtin_loader(spec) => {
            // The default server applies --revision to its tokenizer, config
            // and selected weights. Pre-fetching the entire repository also
            // transfers training artifacts and alternative checkpoints.
            native_revision = if full_commit(revision) {
                Some(quote(revision))
            } else {
                plan.prepare = resolve_hub_revision(repo, revision);
                Some("\"$MR_REVISION\"".to_string())
            };
            quote(repo)
        }
        ModelSource::HuggingFace {
            repo,
            revision: Some(revision),
            file: None,
            ..
        } => {
            // Custom images, other arguments or model hubs may rely on local files.
            plan.prepare = format!(
                "mr_phase downloading {label}\n\
                 MR_MODEL_PATH=$(python3 -c 'import sys; from huggingface_hub import snapshot_download; \
                 print(snapshot_download(repo_id=sys.argv[1], revision=sys.argv[2]))' {repo} {revision}) \
                 || mr_fail {failure}\n",
                label = quote(&format!("{repo}@{revision}")),
                repo = quote(repo),
                revision = quote(revision),
                failure = quote(&format!("could not download {repo} at revision {revision}")),
            );
            "\"$MR_MODEL_PATH\"".to_string()
        }
        other => {
            plan.prepare = download(spec, other);
            plan.prepare.push_str("mr_require_model_dir\n");
            "\"$MR_MODEL_PATH\"".to_string()
        }
    };
    let port = plan.port.to_string();
    let command = &mut plan.command;
    *command = format!("python3 -m sglang.launch_server --model-path {model}");
    if let Some(revision) = native_revision {
        relay_flag(command, spec, &["--revision"], &revision);
    }
    relay_flag(
        command,
        spec,
        &["--served-model-name"],
        &quote(&spec.model_id),
    );
    relay_flag(command, spec, &["--host"], "127.0.0.1");
    relay_flag(command, spec, &["--port"], &port);
    if let Some(context) = spec.context_length {
        relay_flag(command, spec, &["--context-length"], &context.to_string());
    }
    if spec.constraints.gpu_count > 1 {
        relay_flag(
            command,
            spec,
            &["--tensor-parallel-size", "--tp-size", "--tp"],
            &spec.constraints.gpu_count.to_string(),
        );
    }
    Ok(plan)
}

fn llama_cpp(spec: &VirtualModelSpec, source: &ModelSource) -> Result<RuntimePlan, String> {
    let mut plan = empty_plan(spec, LLAMA_CPP_IMAGE, 8080);
    let slots = plan.max_concurrency;
    let model = match source {
        ModelSource::None => {
            return Err(
                "llama.cpp needs a source: a Hugging Face GGUF repository, a GGUF file, or a URL"
                    .to_string(),
            );
        }
        ModelSource::HuggingFace {
            revision: Some(_),
            file: None,
            ..
        } => {
            return Err(
                "to pin a revision for llama.cpp, name the file too: `org/repo/model.gguf@revision`"
                    .to_string(),
            );
        }
        // llama.cpp fetches a repository itself and picks the quantization.
        ModelSource::HuggingFace {
            repo,
            file: None,
            quant,
            ..
        } => {
            let reference = quant
                .as_ref()
                .map_or_else(|| repo.clone(), |quant| format!("{repo}:{quant}"));
            format!("-hf {}", quote(&reference))
        }
        other => {
            plan.prepare = download(spec, other);
            plan.prepare.push_str("mr_pick_gguf\n");
            "-m \"$MR_MODEL_PATH\"".to_string()
        }
    };
    let port = plan.port.to_string();
    let command = &mut plan.command;
    *command = format!("\"$(command -v llama-server || echo /app/llama-server)\" {model}");
    relay_flag(command, spec, &["--alias", "-a"], &quote(&spec.model_id));
    relay_flag(command, spec, &["--host"], "127.0.0.1");
    relay_flag(command, spec, &["--port"], &port);
    relay_flag(command, spec, &["--parallel", "-np"], &slots.to_string());
    if let Some(context) = spec.context_length {
        // llama.cpp shares one context among its slots.
        relay_flag(
            command,
            spec,
            &["--ctx-size", "-c"],
            &(u64::from(context) * u64::from(slots)).to_string(),
        );
    }
    Ok(plan)
}

mod ninfer;

// The upstream Basalt image is built locally. Install its pinned release
// and locked Python environment on the CUDA runtime image instead.
const BASALT_SETUP: &str = r#"
mr_phase installing "installing Basalt 0.11.0"
mr_basalt_install() {
    local name="$1" url="$2" hash="$3"
    mr_fetch "$url" "$MR_DATA/$name.tar.gz" &&
        echo "$hash  $MR_DATA/$name.tar.gz" | sha256sum -c - &&
        tar -xzf "$MR_DATA/$name.tar.gz" -C "$MR_DATA"
}
mr_basalt_install basalt-0.11.0 https://github.com/jesdga95/basalt/releases/download/v0.11.0/basalt-v0.11.0-linux-x64.tar.gz 393250d0c20e77e64867fb1edc11b9703d5d31d4ea129343b500070515854fdc ||
    mr_fail "could not install the verified Basalt release"
mr_basalt_install uv-0.14.0 https://github.com/astral-sh/uv/releases/download/0.14.0/uv-x86_64-unknown-linux-gnu.tar.gz 5ef099434875a9c9178db4c6d058b829f9b0619aaf9258ee38dec848acc216b9 ||
    mr_fail "could not install uv for Basalt"
cd "$MR_DATA/basalt-v0.11.0-linux-x64" &&
    "$MR_DATA/uv-x86_64-unknown-linux-gnu/uv" sync --frozen --no-dev --python 3.12 ||
    mr_fail "could not install Basalt's Python environment"
export PATH="$PWD/bin:$PATH"
"#;

fn basalt(spec: &VirtualModelSpec, source: &ModelSource) -> Result<RuntimePlan, String> {
    let mut plan = empty_plan(spec, BASALT_IMAGE, 8080);
    let url = source.download_url().filter(|url| {
        url.split(['?', '#']).next().is_some_and(|path| path.ends_with(".basalt"))
    }).ok_or("Basalt needs a single .basalt pack: org/repo/model.basalt@revision or an HTTPS file URL")?;
    if spec
        .constraints
        .min_cuda_version
        .as_deref()
        .and_then(modelrelay_protocol::fleet_api::parse_cuda_version)
        .is_some_and(|v| v < (13, 0))
    {
        return Err("Basalt requires CUDA 13.0 or newer on an RTX Blackwell GPU".into());
    }
    if plan.max_concurrency > 64 {
        return Err("Basalt supports at most 64 concurrent requests".into());
    }
    if owner_sets(spec, &["--config", "--model"]) {
        return Err("Basalt uses the pack in source. Leave --config and --model unset".into());
    }
    plan.prepare = format!(
        r#"if command -v nvidia-smi >/dev/null 2>&1; then
    mr_caps=$(nvidia-smi --query-gpu=compute_cap --format=csv,noheader,nounits)
    if echo "$mr_caps" | grep -qvE '^12[.]0[[:space:]]*$'; then
        mr_fail "Basalt requires an RTX Blackwell GPU (compute capability 12.0)"
    fi
fi
mr_download_model {}
mr_require_basalt
"#,
        quote(&url)
    );
    if spec.image.is_none() {
        BASALT_SETUP.clone_into(&mut plan.setup);
    }
    let command = &mut plan.command;
    *command = r#"basalt serve --model "$MR_MODEL_PATH""#.to_string();
    relay_flag(command, spec, &["--alias"], &quote(&spec.model_id));
    relay_flag(command, spec, &["--host"], "127.0.0.1");
    relay_flag(command, spec, &["--port"], &plan.port.to_string());
    // Basalt otherwise returns HTTP 200 even before weights have loaded.
    relay_flag(command, spec, &["--health-loading"], "503");
    if let Some(context) = spec.context_length {
        relay_flag(command, spec, &["--max-context"], &context.to_string());
    }
    if plan.max_concurrency > 1 {
        relay_flag(
            command,
            spec,
            &["--max-running"],
            &plan.max_concurrency.to_string(),
        );
    }
    if spec.constraints.gpu_count > 1 {
        let devices = (0..spec.constraints.gpu_count)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");
        if !owner_sets(spec, &["--gpu"]) {
            relay_flag(command, spec, &["--gpu"], &devices);
            relay_flag(command, spec, &["--gpu-mode"], "split");
        }
    }
    Ok(plan)
}

fn tensorrt_llm(spec: &VirtualModelSpec, source: &ModelSource) -> Result<RuntimePlan, String> {
    let mut plan = empty_plan(spec, TENSORRT_LLM_IMAGE, 8000);
    let (model, revision) =
        match source {
            ModelSource::HuggingFace {
                repo,
                revision,
                file: None,
                quant: None,
            } => (quote(repo), revision.as_deref()),
            ModelSource::Url(_) | ModelSource::HuggingFace { file: Some(_), .. } => {
                if source.download_url().is_some_and(|url| {
                    url.split(['?', '#'])
                        .next()
                        .is_some_and(|path| path.to_ascii_lowercase().ends_with(".gguf"))
                }) {
                    return Err("TensorRT-LLM needs a model directory, not a GGUF file".into());
                }
                plan.prepare = download(spec, source);
                plan.prepare.push_str("mr_require_model_dir\n");
                (r#""$MR_MODEL_PATH""#.to_string(), None)
            }
            _ => return Err(
                "TensorRT-LLM needs a Hugging Face repo or a URL to a model directory or archive"
                    .into(),
            ),
        };
    let command = &mut plan.command;
    *command = format!("trtllm-serve serve {model}");
    if !owner_sets(spec, &["--telemetry", "--no-telemetry"]) {
        command.push_str(" --no-telemetry");
    }
    relay_flag(
        command,
        spec,
        &["--served_model_name"],
        &quote(&spec.model_id),
    );
    relay_flag(command, spec, &["--host"], "127.0.0.1");
    relay_flag(command, spec, &["--port"], &plan.port.to_string());
    if let Some(revision) = revision {
        relay_flag(
            command,
            spec,
            &["--hf_revision", "--revision"],
            &quote(revision),
        );
    }
    if let Some(context) = spec.context_length {
        relay_flag(command, spec, &["--max_seq_len"], &context.to_string());
    }
    relay_flag(
        command,
        spec,
        &["--max_batch_size"],
        &plan.max_concurrency.to_string(),
    );
    if spec.constraints.gpu_count > 1 {
        relay_flag(
            command,
            spec,
            &["--tp_size", "--tensor_parallel_size"],
            &spec.constraints.gpu_count.to_string(),
        );
    }
    Ok(plan)
}

fn dockerfile(spec: &VirtualModelSpec, source: &ModelSource) -> Result<RuntimePlan, String> {
    let text = spec
        .dockerfile
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "the Dockerfile runtime needs a Dockerfile".to_string())?;
    if text.len() > 64 * 1024 {
        return Err("the Dockerfile is larger than 64 KB".to_string());
    }
    let parsed = parse_dockerfile(text)?;
    let command = parsed.command.ok_or_else(|| {
        "the Dockerfile needs a CMD or ENTRYPOINT that starts the server".to_string()
    })?;
    let mut plan = empty_plan(spec, &parsed.image, parsed.port.unwrap_or(8000));
    plan.image = parsed.image;
    plan.setup = parsed.setup;
    plan.command = command;
    plan.warnings = parsed.warnings;
    // Nothing is known about this server, so any answer means it is up.
    plan.health_path = "/".to_string();
    plan.health_lenient = true;
    match source {
        ModelSource::None => {}
        // The server pulls the repository itself; it is told which.
        ModelSource::HuggingFace {
            repo,
            revision,
            file: None,
            quant,
        } => {
            let _ = writeln!(plan.prepare, "export MR_MODEL_REPO={}", quote(repo));
            if let Some(revision) = revision {
                let _ = writeln!(plan.prepare, "export MR_MODEL_REVISION={}", quote(revision));
            }
            if let Some(quant) = quant {
                let _ = writeln!(plan.prepare, "export MR_MODEL_QUANT={}", quote(quant));
            }
        }
        other => {
            plan.prepare = download(spec, other);
            plan.prepare.push_str("export MR_MODEL_PATH\n");
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn spec(runtime: RuntimeKind, source: &str) -> VirtualModelSpec {
        serde_json::from_value(serde_json::json!({
            "model_id": "acme/chat",
            "runtime": runtime,
            "source": source,
        }))
        .expect("spec")
    }

    #[test]
    fn basalt_serves_one_verified_pack_with_explicit_readiness() {
        let mut model = spec(RuntimeKind::Basalt, "org/model/model.basalt@v1");
        apply_machine_defaults(&mut model);
        assert_eq!(model.constraints.min_cuda_version.as_deref(), Some("13.0"));
        assert!(model.constraints.gpu_models.iter().any(|g| g == "RTX 5090"));
        let basic = plan(&model).expect("valid Basalt pack");
        assert_eq!(basic.max_concurrency, 1);
        assert_eq!(basic.image, BASALT_IMAGE);
        assert!(
            basic
                .prepare
                .contains("https://huggingface.co/org/model/resolve/v1/model.basalt")
        );
        assert!(basic.prepare.contains("mr_require_basalt"));
        assert!(basic.setup.contains("sha256sum -c"));
        assert!(basic.setup.contains("sync --frozen"));
        assert_eq!(basic.health_path, "/health");
        assert!(!basic.health_lenient);
        assert_eq!(
            basic.command,
            r#"basalt serve --model "$MR_MODEL_PATH" --alias 'acme/chat' --host 127.0.0.1 --port 8080 --health-loading 503"#
        );

        model.scaling.max_concurrency = Some(4);
        model.context_length = Some(8192);
        model.constraints.gpu_count = 2;
        model.constraints.gpu_models = vec!["RTX 5080".into()];
        model.constraints.min_cuda_version = Some("13.1".into());
        model.image = Some("private/basalt:1".into());
        apply_machine_defaults(&mut model);
        assert_eq!(model.constraints.gpu_models, ["RTX 5080"]);
        assert_eq!(model.constraints.min_cuda_version.as_deref(), Some("13.1"));
        let custom = plan(&model).expect("custom Basalt");
        assert_eq!(custom.image, "private/basalt:1");
        assert_eq!(custom.setup, "");
        assert!(
            custom
                .command
                .ends_with("--max-context 8192 --max-running 4 --gpu 0,1 --gpu-mode split")
        );
        model.args = vec![
            "--max-context=4096".into(),
            "--gpu-mode".into(),
            "pool".into(),
        ];
        let command = plan(&model).expect("owner flags").command;
        assert_eq!(configured_context(&model), Some(4096));
        assert_eq!(command.matches("--max-context").count(), 1);
        assert_eq!(command.matches("--gpu-mode").count(), 1);
    }

    #[test]
    fn basalt_refuses_invalid_sources_and_unsupported_limits_before_renting() {
        for source in [
            "",
            "org/model",
            "org/model:Q4_K_M",
            "org/model/model.gguf",
            "https://example.com/model/",
        ] {
            assert!(
                plan(&spec(RuntimeKind::Basalt, source)).is_err(),
                "{source}"
            );
        }
        let mut model = spec(
            RuntimeKind::Basalt,
            "https://example.com/m.basalt?token=abc",
        );
        assert!(plan(&model).is_ok());
        model.constraints.min_cuda_version = Some("12.8".into());
        assert!(plan(&model).unwrap_err().contains("CUDA 13"));
        model.constraints.min_cuda_version = None;
        model.scaling.max_concurrency = Some(65);
        assert!(plan(&model).unwrap_err().contains("64"));
    }

    #[test]
    fn tensorrt_llm_uses_the_revision_batch_and_tensor_parallel_limits() {
        let mut model = spec(RuntimeKind::TensorRtLlm, "org/chat@v2");
        model.context_length = Some(32768);
        model.constraints.gpu_count = 2;
        apply_machine_defaults(&mut model);
        assert_eq!(model.constraints.min_cuda_version.as_deref(), Some("13.0"));
        let base = plan(&model).expect("valid model");
        assert_eq!(base.image, TENSORRT_LLM_IMAGE);
        assert_eq!(base.max_concurrency, 16);
        assert_eq!(
            base.command,
            "trtllm-serve serve 'org/chat' --no-telemetry --served_model_name 'acme/chat' --host 127.0.0.1 --port 8000 --hf_revision 'v2' --max_seq_len 32768 --max_batch_size 16 --tp_size 2"
        );
        model.args = [
            "--revision",
            "v3",
            "--tensor_parallel_size=1",
            "--max_seq_len=8192",
            "--max_batch_size",
            "4",
        ]
        .map(String::from)
        .into();
        let command = plan(&model).expect("owner flags").command;
        assert!(!command.contains("--tp_size"));
        assert!(!command.contains("--hf_revision"));
        assert_eq!(command.matches("--max_seq_len").count(), 1);
        assert_eq!(command.matches("--max_batch_size").count(), 1);
        assert_eq!(configured_context(&model), Some(8192));
    }

    #[test]
    fn tensorrt_llm_accepts_downloads_that_produce_model_directories() {
        for source in [
            "",
            "org/model:Q4_K_M",
            "org/model/m.gguf",
            "https://example.com/m.GGUF?key=42",
        ] {
            assert!(
                plan(&spec(RuntimeKind::TensorRtLlm, source)).is_err(),
                "{source}"
            );
        }
        for source in ["https://example.com/export/", "org/model/weights.tar.gz@v3"] {
            let mut model = spec(RuntimeKind::TensorRtLlm, source);
            model.scaling.max_concurrency = Some(4);
            model.port = Some(9090);
            let runtime = plan(&model).expect("download");
            assert!(runtime.prepare.ends_with("mr_require_model_dir\n"));
            assert!(
                runtime
                    .command
                    .starts_with(r#"trtllm-serve serve "$MR_MODEL_PATH""#)
            );
            assert!(runtime.command.ends_with("--port 9090 --max_batch_size 4"));
        }
    }

    #[test]
    fn vllm_serves_a_repository() {
        let mut spec = spec(RuntimeKind::Vllm, "Qwen/Qwen3-8B@v2");
        spec.context_length = Some(32768);
        spec.constraints.gpu_count = 2;
        spec.args = vec!["--trust-remote-code".to_string()];
        let plan = plan(&spec).expect("plan");
        assert_eq!(plan.image, VLLM_IMAGE);
        assert_eq!(plan.port, 8000);
        assert_eq!(
            plan.command,
            "vllm serve 'Qwen/Qwen3-8B' --served-model-name 'acme/chat' --host 127.0.0.1 \
             --port 8000 --revision 'v2' --max-model-len 32768 --tensor-parallel-size 2 \
             --trust-remote-code"
        );
        assert_eq!(
            plan.prepare,
            "mr_reuse_hub_blobs 'models--Qwen--Qwen3-8B'\n"
        );
        assert_eq!(plan.max_concurrency, 16);
    }

    #[test]
    fn vllm_fits_its_context_to_the_gpu_unless_told_otherwise() {
        let command = |change: &dyn Fn(&mut VirtualModelSpec)| {
            let mut spec = spec(RuntimeKind::Vllm, "org/model");
            change(&mut spec);
            plan(&spec).expect("plan").command
        };
        let left_alone = command(&|_| {});
        assert!(
            left_alone.ends_with("--port 8000 --max-model-len auto"),
            "{left_alone}"
        );

        let sized = command(&|spec| spec.context_length = Some(8192));
        assert!(sized.contains("--max-model-len 8192"), "{sized}");
        assert!(!sized.contains("auto"), "{sized}");

        // The owner's own argument is not contradicted.
        let argued = command(&|spec| {
            spec.args = vec!["--max-model-len".to_string(), "4k".to_string()];
        });
        assert!(!argued.contains("--max-model-len auto"), "{argued}");

        // An image of the owner's choosing may predate `auto`.
        let pinned = command(&|spec| spec.image = Some("vllm/vllm-openai:v0.6.0".to_string()));
        assert!(!pinned.contains("--max-model-len"), "{pinned}");
    }

    #[test]
    fn vllm_serves_a_checkpoint_url() {
        let plan = plan(&spec(
            RuntimeKind::Vllm,
            "https://ckpt.example.com/run-7/step-900.tar.gz?sig=a'b",
        ))
        .expect("plan");
        assert_eq!(
            plan.prepare,
            "mr_download_model 'https://ckpt.example.com/run-7/step-900.tar.gz?sig=a'\\''b' '' safetensors-export\n\
             mr_require_model_dir gguf\n"
        );
        assert!(plan.command.starts_with("vllm serve \"$MR_MODEL_PATH\" "));
    }

    #[test]
    fn sglang_pins_the_native_loader_and_preserves_custom_snapshot_loads() {
        let commit = "a1b2c3d4".repeat(5);
        let mut model = spec(RuntimeKind::Sglang, &format!("org/model@{commit}"));
        let pinned = plan(&model).expect("plan");
        assert_eq!(pinned.prepare, "mr_reuse_hub_blobs 'models--org--model'\n");
        assert!(
            pinned
                .command
                .contains(&format!("--model-path 'org/model' --revision '{commit}'"))
        );
        assert_eq!(pinned.port, 30000);

        model.source = "org/model@abc123".into();
        let tagged = plan(&model).expect("plan");
        assert!(tagged.prepare.contains("allow_patterns=[\"config.json\"]"));
        assert!(tagged.command.contains("--revision \"$MR_REVISION\""));

        model.image = Some("custom/sglang:v1".into());
        let custom = plan(&model).expect("plan");
        assert!(custom.prepare.contains("snapshot_download"));
        assert!(custom.prepare.contains("'org/model' 'abc123'"));
        assert!(custom.command.contains("--model-path \"$MR_MODEL_PATH\""));
        assert!(!custom.command.contains("--revision"));
        model.image = None;
        model.args = vec!["--tokenizer-path=org/other".into()];
        assert!(plan(&model).unwrap().prepare.contains("snapshot_download"));

        let plain = plan(&spec(RuntimeKind::Sglang, "org/model")).expect("plan");
        assert!(plain.command.contains("--model-path 'org/model'"));
        assert_eq!(plain.prepare, pinned.prepare);
        model.args = vec!["--download-dir=/my/cache".into()];
        assert!(!plan(&model).unwrap().prepare.contains("mr_reuse_hub_blobs"));
    }

    #[test]
    fn sglang_serving_options_keep_native_revisions_and_the_owners_arguments() {
        let commit = "abcd".repeat(10);
        let source = format!("org/model@{commit}");
        let args = [
            "--tool-call-parser",
            "qwen3_coder",
            "--mem-fraction-static",
            "0.85",
        ];
        let mut model = with_args(RuntimeKind::Sglang, &source, &args);
        let pinned = plan(&model).unwrap();
        assert!(!pinned.prepare.contains("snapshot_download"));
        assert!(
            pinned
                .command
                .contains(&format!("--model-path 'org/model' --revision '{commit}'"))
        );
        assert!(pinned.command.ends_with(&args.join(" ")));

        model.source = "org/model@release".into();
        model
            .args
            .extend(["--tp=2", "--chunked-prefill-size", "-1"].map(String::from));
        let tagged = plan(&model).unwrap();
        assert!(
            tagged
                .prepare
                .contains("hf_hub_download(repo, \"config.json\", revision=revision)")
        );
        assert!(tagged.command.contains("--revision \"$MR_REVISION\""));
        assert!(tagged.command.ends_with("--tp=2 --chunked-prefill-size -1"));

        for extra in [
            &["--load-format", "pt"][..],
            &["--tokenizer-path=org/other"],
            &["--revision", "other"],
            &["--future-option"],
            &["--context-length", "--config"],
            &["--tp="],
            &["unexpected"],
        ] {
            let mut custom = model.clone();
            custom.args.extend(extra.iter().map(ToString::to_string));
            assert!(
                plan(&custom)
                    .unwrap()
                    .command
                    .contains("--model-path \"$MR_MODEL_PATH\""),
                "{extra:?}"
            );
        }
        for env in [
            "SGLANG_USE_MODELSCOPE",
            "SGLANG_EXTERNAL_MODEL_PACKAGE",
            "SGLANG_PLUGINS",
            "PYTHONPATH",
        ] {
            model.env.insert(env.into(), "custom".into());
            assert!(
                plan(&model)
                    .unwrap()
                    .command
                    .contains("--model-path \"$MR_MODEL_PATH\""),
                "{env}"
            );
            model.env.remove(env);
        }
        model.image = Some("custom/sglang:v1".into());
        assert!(
            plan(&model)
                .unwrap()
                .command
                .contains("--model-path \"$MR_MODEL_PATH\"")
        );
    }

    #[test]
    fn only_native_gguf_loaders_get_an_immutable_hub_file_key() {
        let commit = "a1b2c3d4".repeat(5);
        let source = format!("org/model/weights/Chat.gguf@{commit}");
        let key = format!("'models--org--model/snapshots/{commit}/weights/Chat.gguf'");
        for runtime in [RuntimeKind::Vllm, RuntimeKind::LlamaCpp] {
            let pinned = plan(&spec(runtime, &source)).unwrap();
            assert!(pinned.prepare.contains(&key));
            for other in [
                "org/model/weights/Chat.gguf@main".to_string(),
                "org/model/weights/Chat.gguf@a1b2c3d4".to_string(),
                format!("https://huggingface.co/org/model/resolve/{commit}/../Chat.gguf"),
                format!("org/model/weights/encoded%2Fname.gguf@{commit}"),
                format!("org/model/weights/archive.tar@{commit}"),
            ] {
                assert!(
                    !plan(&spec(runtime, &other))
                        .unwrap()
                        .prepare
                        .contains("snapshots/")
                );
            }
        }
        assert!(
            !plan(&spec(RuntimeKind::Sglang, &source))
                .unwrap()
                .prepare
                .contains(&key)
        );
    }

    #[test]
    fn llama_cpp_takes_repos_quants_files_and_urls() {
        let quant =
            plan(&spec(RuntimeKind::LlamaCpp, "unsloth/Qwen3-8B-GGUF:Q5_K_M")).expect("plan");
        assert_eq!(quant.image, LLAMA_CPP_IMAGE);
        assert!(quant.command.contains("-hf 'unsloth/Qwen3-8B-GGUF:Q5_K_M'"));
        assert!(quant.command.contains("--alias 'acme/chat'"));
        assert!(quant.command.contains("--parallel 4"));

        let file = plan(&spec(RuntimeKind::LlamaCpp, "org/repo/q/model.gguf")).expect("plan");
        assert!(file.prepare.contains(
            "mr_download_model 'https://huggingface.co/org/repo/resolve/main/q/model.gguf'"
        ));
        assert!(file.command.contains("-m \"$MR_MODEL_PATH\""));

        let mut sized = spec(RuntimeKind::LlamaCpp, "https://example.com/m.gguf");
        sized.context_length = Some(8192);
        sized.scaling.max_concurrency = Some(2);
        let sized = plan(&sized).expect("plan");
        assert!(sized.command.contains("--parallel 2 --ctx-size 16384"));
        assert_eq!(sized.max_concurrency, 2);

        assert!(plan(&spec(RuntimeKind::LlamaCpp, "org/repo@v1")).is_err());
        assert!(plan(&spec(RuntimeKind::LlamaCpp, "")).is_err());
    }

    #[test]
    fn dockerfile_runtime_uses_its_own_image_and_command() {
        let mut spec = spec(RuntimeKind::Dockerfile, "");
        spec.dockerfile = Some(
            "FROM python:3.12\nRUN pip install flask\nEXPOSE 5000\nCMD [\"python3\", \"app.py\"]\n"
                .to_string(),
        );
        let plan = plan(&spec).expect("plan");
        assert_eq!(plan.image, "python:3.12");
        assert_eq!(plan.port, 5000);
        assert_eq!(plan.command, "'python3' 'app.py'");
        assert!(plan.health_lenient);
        assert_eq!(plan.health_path, "/");
        assert!(plan.setup.contains("pip install flask"));

        spec.health_path = Some("/ready".to_string());
        spec.port = Some(9000);
        spec.source = "org/whisper".to_string();
        let tuned = super::plan(&spec).expect("plan");
        assert!(!tuned.health_lenient);
        assert_eq!(tuned.port, 9000);
        assert_eq!(tuned.prepare, "export MR_MODEL_REPO='org/whisper'\n");

        spec.dockerfile = Some("FROM python:3.12\nRUN true\n".to_string());
        assert!(super::plan(&spec).expect_err("no command").contains("CMD"));
        spec.dockerfile = None;
        assert!(super::plan(&spec).is_err());
    }

    #[test]
    fn bad_fields_are_refused() {
        let mut bad = spec(RuntimeKind::Vllm, "org/model");
        bad.model_id = "has space".to_string();
        assert!(plan(&bad).is_err());

        let mut bad = spec(RuntimeKind::Vllm, "org/model");
        bad.env.insert("MR_TOKEN".to_string(), "x".to_string());
        assert!(plan(&bad).is_err());

        let mut bad = spec(RuntimeKind::Vllm, "org/model");
        bad.env.insert("1BAD".to_string(), "x".to_string());
        assert!(plan(&bad).is_err());

        let mut bad = spec(RuntimeKind::Vllm, "org/model");
        bad.scaling.min_instances = 3;
        assert!(plan(&bad).is_err());

        let mut bad = spec(RuntimeKind::Vllm, "org/model");
        bad.image = Some("bad image".to_string());
        assert!(plan(&bad).is_err());

        assert!(plan(&spec(RuntimeKind::Vllm, "org/model:Q4")).is_err());
    }

    #[test]
    fn scale_up_threshold_respects_the_worker_limit_without_changing_it() {
        let mut m = spec(RuntimeKind::Vllm, "org/model");
        for threshold in [0, 17] {
            m.scaling.scale_up_at_concurrency = Some(threshold);
            assert!(plan(&m).unwrap_err().contains("scale_up_at_concurrency"));
        }
        m.scaling.scale_up_at_concurrency = Some(16);
        assert_eq!(plan(&m).unwrap().max_concurrency, 16);

        m.scaling.max_concurrency = Some(4);
        assert!(plan(&m).is_err());
        m.scaling.scale_up_at_concurrency = Some(3);
        let configured = plan(&m).unwrap();
        assert_eq!(configured.max_concurrency, 4);
        let print = fingerprint(&m);
        m.scaling.scale_up_at_concurrency = None;
        assert_eq!(plan(&m).unwrap(), configured);
        assert_eq!(fingerprint(&m), print);
    }

    #[test]
    fn the_configured_context_is_what_the_server_is_started_with() {
        let context = |runtime, args: &[&str], length: Option<u32>| {
            let mut spec = with_args(runtime, "org/model", args);
            spec.context_length = length;
            configured_context(&spec)
        };
        // The setting, for every runtime: a Dockerfile's server is told it
        // too, and the owner says what it does with it.
        for runtime in RuntimeKind::ALL {
            assert_eq!(context(runtime, &[], Some(32768)), Some(32768));
            assert_eq!(context(runtime, &[], None), None, "left to the model");
        }
        // The owner's own argument is the one the server goes by.
        assert_eq!(
            context(RuntimeKind::Vllm, &["--max-model-len", "65536"], Some(8192)),
            Some(65536)
        );
        assert_eq!(
            context(RuntimeKind::Vllm, &["--max_model_len=65536"], None),
            Some(65536)
        );
        assert_eq!(
            context(RuntimeKind::Sglang, &["--context-length", "4096"], None),
            Some(4096)
        );
        // An argument that is no plain number says nothing the relay can
        // repeat: not the setting it replaces either.
        for word in ["auto", "-1", "64k", "0"] {
            assert_eq!(
                context(RuntimeKind::Vllm, &["--max-model-len", word], Some(8192)),
                None,
                "{word}"
            );
        }
        // Another runtime's argument is not this one's.
        assert_eq!(
            context(
                RuntimeKind::Sglang,
                &["--max-model-len", "65536"],
                Some(8192)
            ),
            Some(8192)
        );
        // llama.cpp shares what it is given among its slots: four unless
        // the model or the arguments say otherwise.
        let llama = |args: &[&str]| context(RuntimeKind::LlamaCpp, args, None);
        assert_eq!(llama(&["--ctx-size", "32768"]), Some(8192));
        assert_eq!(llama(&["-c", "32768", "-np", "2"]), Some(16384));
        assert_eq!(llama(&["-c", "32768", "--parallel", "auto"]), None);
        assert_eq!(llama(&["-c", "0"]), None, "0 is the model's own");
        let mut wide = with_args(RuntimeKind::LlamaCpp, "org/model", &["-c", "32768"]);
        wide.scaling.max_concurrency = Some(8);
        assert_eq!(configured_context(&wide), Some(4096));
    }

    #[test]
    fn what_the_model_list_is_to_say_is_checked_and_restarts_nothing() {
        let with = |metadata: serde_json::Value| {
            let mut spec = spec(RuntimeKind::Vllm, "org/model");
            spec.metadata = metadata.as_object().cloned().expect("an object");
            spec
        };
        let plain = spec(RuntimeKind::Vllm, "org/model");
        let told = with(serde_json::json!({
            "reasoning": true,
            "input_modalities": ["text", "image"],
            "context_length": 100_000,
        }));
        plan(&told).expect("any field may be set");
        assert_eq!(
            fingerprint(&told),
            fingerprint(&plain),
            "a machine serves the same whatever the list says of it"
        );
        for name in ["id", "object", "virtual_model"] {
            let reason = plan(&with(serde_json::json!({name: "x"}))).expect_err(name);
            assert!(reason.contains("the relay's to set"), "{reason}");
        }
        let reason = plan(&with(serde_json::json!({"": 1}))).expect_err("no name");
        assert!(reason.contains("has no name"), "{reason}");
        let reason =
            plan(&with(serde_json::json!({"notes": "x".repeat(17 * 1024)}))).expect_err("size");
        assert!(reason.contains("more than 16 KiB"), "{reason}");
    }

    #[test]
    fn fingerprint_tracks_what_an_instance_was_started_with() {
        let base = spec(RuntimeKind::Vllm, "org/model");
        let mut same = base.clone();
        same.scaling.idle_timeout_secs = 99;
        same.constraints.min_vram_gb = 48;
        assert_eq!(fingerprint(&base), fingerprint(&same));

        let mut changed = base.clone();
        changed.source = "org/model@v2".to_string();
        assert_ne!(fingerprint(&base), fingerprint(&changed));
        assert_eq!(fingerprint(&base).len(), 16);

        let mut filed = base.clone();
        filed.files = BTreeMap::from([("chat.jinja".to_string(), "{{ messages }}".to_string())]);
        assert_ne!(fingerprint(&base), fingerprint(&filed));
    }

    fn with_args(runtime: RuntimeKind, source: &str, args: &[&str]) -> VirtualModelSpec {
        let mut spec = spec(runtime, source);
        spec.args = args.iter().map(ToString::to_string).collect();
        spec
    }

    #[test]
    fn any_argument_reaches_the_server_as_the_word_it_was_given() {
        let spec = with_args(
            RuntimeKind::Vllm,
            "org/model",
            &[
                "--enable-auto-tool-choice",
                "--tool-call-parser",
                "hermes",
                "--chat-template",
                "{% for m in messages %}{{ m['content'] }}\n{% endfor %}",
                "--override-generation-config",
                r#"{"temperature": 0.6}"#,
                "$(reboot)",
                "",
            ],
        );
        let plan = plan(&spec).expect("plan");
        assert!(
            plan.command.ends_with(
                "--max-model-len auto --enable-auto-tool-choice --tool-call-parser hermes \
                 --chat-template '{% for m in messages %}{{ m['\\''content'\\''] }}\n{% endfor %}' \
                 --override-generation-config '{\"temperature\": 0.6}' '$(reboot)' ''"
            ),
            "{}",
            plan.command
        );
        // What bash makes of the command is the owner's words again.
        let seen = bash_words(&plan.command);
        assert_eq!(seen[seen.len() - spec.args.len()..], spec.args[..]);
    }

    /// The words bash splits a command line into, without running it.
    fn bash_words(command: &str) -> Vec<String> {
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "set -- {command}; for word in \"$@\"; do printf '%s\\0' \"$word\"; done"
            ))
            .output()
            .expect("bash is needed for this test");
        assert!(output.status.success());
        let mut words = String::from_utf8(output.stdout)
            .expect("utf-8")
            .split('\0')
            .map(str::to_string)
            .collect::<Vec<_>>();
        words.pop();
        words
    }

    #[test]
    fn an_option_the_owner_sets_is_left_to_the_owner() {
        // Every flag the relay would set for vLLM, set by the owner instead.
        let mut theirs = with_args(
            RuntimeKind::Vllm,
            "org/model@abc",
            &[
                "--served-model-name",
                "acme/chat",
                "other-name",
                "--host=0.0.0.0",
                "--revision",
                "def",
                "--max_model_len=4096",
                "-tp",
                "4",
            ],
        );
        theirs.constraints.gpu_count = 2;
        theirs.context_length = Some(8192);
        let command = plan(&theirs).expect("plan").command;
        assert_eq!(
            command,
            "vllm serve 'org/model' --port 8000 --served-model-name acme/chat other-name \
             --host=0.0.0.0 --revision def --max_model_len=4096 -tp 4"
        );

        let sglang = with_args(
            RuntimeKind::Sglang,
            "org/model",
            &["--tp-size", "2", "--context-length=4096", "--port", "30000"],
        );
        let mut sglang = sglang;
        sglang.constraints.gpu_count = 2;
        sglang.context_length = Some(8192);
        let planned = plan(&sglang).expect("plan");
        assert_eq!(
            planned.command,
            "python3 -m sglang.launch_server --model-path 'org/model' --served-model-name 'acme/chat' \
             --host 127.0.0.1 --tp-size 2 --context-length=4096 --port 30000"
        );
        // The port is the one the relay looks on, so there is nothing to say.
        assert!(planned.warnings.is_empty(), "{:?}", planned.warnings);

        let mut llama = with_args(
            RuntimeKind::LlamaCpp,
            "org/model-GGUF",
            &["-c", "0", "-np", "2", "-a", "acme/chat", "--jinja"],
        );
        llama.context_length = Some(8192);
        let planned = plan(&llama).expect("plan");
        assert!(
            planned.command.ends_with(
                "-hf 'org/model-GGUF' --host 127.0.0.1 --port 8080 -c 0 -np 2 -a acme/chat --jinja"
            ),
            "{}",
            planned.command
        );
    }

    #[test]
    fn arguments_that_would_hide_the_server_from_the_relay_are_warned_about() {
        let moved = plan(&with_args(
            RuntimeKind::Vllm,
            "org/model",
            &["--port", "9000"],
        ))
        .expect("plan");
        assert!(moved.command.ends_with("--max-model-len auto --port 9000"));
        assert_eq!(moved.warnings.len(), 1);
        assert!(
            moved.warnings[0].contains("looks for the server on port 8000"),
            "{:?}",
            moved.warnings
        );

        // With the model's own port set to match, the two agree.
        let mut matched = with_args(RuntimeKind::Vllm, "org/model", &["--port=9000"]);
        matched.port = Some(9000);
        assert_eq!(plan(&matched).expect("plan").warnings, [] as [String; 0]);

        let renamed = plan(&with_args(
            RuntimeKind::LlamaCpp,
            "org/model-GGUF",
            &["--alias", "something-else"],
        ))
        .expect("plan");
        assert!(
            renamed.warnings[0].contains("asking for `acme/chat`"),
            "{:?}",
            renamed.warnings
        );

        // A Dockerfile's server is the owner's own; nothing is assumed of it.
        let mut own = with_args(RuntimeKind::Dockerfile, "", &["--port", "9000"]);
        own.dockerfile = Some("FROM python:3.12\nCMD [\"serve\"]".to_string());
        let planned = plan(&own).expect("plan");
        assert_eq!(planned.command, "'serve' --port 9000");
        assert!(planned.warnings.is_empty(), "{:?}", planned.warnings);
    }

    #[test]
    fn files_are_checked_and_carried_to_the_plan() {
        let with_files = |files: &[(&str, &str)]| {
            let mut spec = spec(RuntimeKind::Vllm, "org/model");
            spec.files = files
                .iter()
                .map(|(name, content)| ((*name).to_string(), (*content).to_string()))
                .collect();
            plan(&spec)
        };
        let planned = with_files(&[
            ("chat-template.jinja", "{{ messages }}\n"),
            ("parser_plugin.py", "import vllm\n"),
        ])
        .expect("plan");
        assert_eq!(planned.files.len(), 2);
        assert_eq!(planned.files["chat-template.jinja"], "{{ messages }}\n");

        for name in [
            "",
            ".hidden",
            "..",
            "a/b",
            "a b",
            "naïve.txt",
            &"x".repeat(101),
        ] {
            let refused = with_files(&[(name, "x")]).expect_err("refused");
            assert!(
                refused.contains("not a valid file name"),
                "{name}: {refused}"
            );
        }
        assert!(
            with_files(&[("a.txt", "a\0b")])
                .expect_err("refused")
                .contains("NUL")
        );
        let big = "x".repeat(300 * 1024);
        assert!(with_files(&[("a.txt", &big)]).is_ok());
        assert!(
            with_files(&[("a.txt", &big), ("b.txt", &big)])
                .expect_err("refused")
                .contains("more than 512 KiB")
        );
        let many = (0..17)
            .map(|n| (format!("f{n}"), "x".to_string()))
            .collect::<Vec<_>>();
        let many = many
            .iter()
            .map(|(name, content)| (name.as_str(), content.as_str()))
            .collect::<Vec<_>>();
        assert!(
            with_files(&many)
                .expect_err("refused")
                .contains("at most 16 files")
        );
    }

    #[test]
    fn an_argument_may_span_lines_but_not_hold_a_nul() {
        let lines = with_args(RuntimeKind::Vllm, "org/model", &["--stop", "a\nb"]);
        assert!(
            plan(&lines)
                .expect("plan")
                .command
                .ends_with("--stop 'a\nb'")
        );
        let nul = with_args(RuntimeKind::Vllm, "org/model", &["a\0b"]);
        assert!(plan(&nul).expect_err("refused").contains("NUL"));
    }

    #[test]
    fn vllm_lora_modules_and_additional_models_plan_and_validate() {
        let mut base_only = spec(RuntimeKind::Vllm, "thinkingmachines/Inkling-2-Mini");
        base_only.model_id = "aex-studio-inkling".to_string();
        let fp_base = fingerprint(&base_only);

        let mut bundle = base_only.clone();
        bundle.lora_modules = BTreeMap::from([
            (
                "aex-director-v3".to_string(),
                "https://cdn.example.com/loras/director/".to_string(),
            ),
            (
                "aex-scene-craft-v5".to_string(),
                "org/scene-craft-lora".to_string(),
            ),
        ]);
        bundle.additional_models = vec!["aex-base-alias".to_string()];

        assert_ne!(fingerprint(&bundle), fp_base);
        assert_eq!(
            bundle.served_models(),
            vec![
                "aex-studio-inkling",
                "aex-base-alias",
                "aex-director-v3",
                "aex-scene-craft-v5",
            ]
        );

        let planned = plan(&bundle).expect("bundle plan");
        assert!(
            planned
                .prepare
                .contains("mr_download_lora 'https://cdn.example.com/loras/director/'"),
            "{}",
            planned.prepare
        );
        assert!(planned.prepare.contains("MR_LORA_0=\"$MR_LORA_PATH\""));
        assert!(
            planned.command.contains("--enable-lora"),
            "{}",
            planned.command
        );
        assert!(
            planned.command.contains("--max-loras 2"),
            "{}",
            planned.command
        );
        assert!(
            planned
                .command
                .contains("--lora-modules 'aex-director-v3'=\"$MR_LORA_0\" 'aex-scene-craft-v5=org/scene-craft-lora'"),
            "{}",
            planned.command
        );

        // Non-vLLM runtime rejects lora_modules.
        let mut bad_rt = spec(RuntimeKind::Sglang, "org/model");
        bad_rt
            .lora_modules
            .insert("lora-a".to_string(), "org/lora".to_string());
        assert!(
            plan(&bad_rt)
                .expect_err("refused")
                .contains("only supported for the vLLM runtime")
        );

        // LoRA name colliding with base model_id is rejected.
        let mut clash = base_only.clone();
        clash
            .lora_modules
            .insert("aex-studio-inkling".to_string(), "org/lora".to_string());
        assert!(
            plan(&clash)
                .expect_err("refused")
                .contains("cannot reuse the base")
        );
    }
}
