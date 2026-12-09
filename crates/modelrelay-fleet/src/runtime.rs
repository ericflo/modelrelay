//! The four runtimes: what image each needs, how its model is fetched, and
//! the command that serves it.
//!
//! Everything here is pure. A [`RuntimePlan`] is the part of the boot script
//! that differs between runtimes; [`crate::bootstrap`] wraps it in the part
//! that does not.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use modelrelay_protocol::fleet_api::{RuntimeKind, VirtualModelSpec};
use sha2::{Digest, Sha256};

use crate::dockerfile::parse_dockerfile;
use crate::shell::quote;
use crate::source::{ModelSource, parse_source};

/// Default image for vLLM.
pub const VLLM_IMAGE: &str = "vllm/vllm-openai:latest";
/// Default image for `SGLang`.
pub const SGLANG_IMAGE: &str = "lmsysorg/sglang:latest";
/// Default image for llama.cpp.
pub const LLAMA_CPP_IMAGE: &str = "ghcr.io/ggml-org/llama.cpp:server-cuda";

/// Requests a runtime's server is sent at once when the owner sets no limit.
/// vLLM and `SGLang` batch; llama.cpp has a fixed number of slots; nothing is
/// known about a Dockerfile's server.
#[must_use]
pub const fn default_concurrency(runtime: RuntimeKind) -> u32 {
    match runtime {
        RuntimeKind::Vllm | RuntimeKind::Sglang => 16,
        RuntimeKind::LlamaCpp | RuntimeKind::Dockerfile => 4,
    }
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
    let source = parse_source(&spec.source)?;
    let mut plan = match spec.runtime {
        RuntimeKind::Vllm => vllm(spec, &source)?,
        RuntimeKind::Sglang => sglang(spec, &source)?,
        RuntimeKind::LlamaCpp => llama_cpp(spec, &source)?,
        RuntimeKind::Dockerfile => dockerfile(spec, &source)?,
    };
    for arg in &spec.args {
        let _ = write!(plan.command, " {}", quote(arg));
    }
    plan.env.clone_from(&spec.env);
    if let Some(path) = &spec.health_path {
        plan.health_path.clone_from(path);
        plan.health_lenient = false;
    }
    if let Some(limit) = spec.scaling.max_concurrency {
        plan.max_concurrency = limit;
    }
    Ok(plan)
}

/// A short hash of everything about a spec that a running instance was
/// started with. When it changes, instances started under the old one are
/// replaced.
#[must_use]
pub fn fingerprint(spec: &VirtualModelSpec) -> String {
    let parts = serde_json::json!([
        spec.runtime,
        spec.source.trim(),
        spec.dockerfile,
        spec.image,
        spec.args,
        spec.env,
        spec.port,
        spec.health_path,
        spec.context_length,
        spec.constraints.gpu_count,
        spec.scaling.max_concurrency,
    ]);
    let digest = Sha256::digest(parts.to_string().as_bytes());
    digest.iter().take(8).fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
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
    if spec.args.iter().any(|arg| arg.contains(['\0', '\n', '\r'])) {
        return Err("arguments must not contain line breaks".to_string());
    }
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
    if !(10..=7200).contains(&scaling.cold_start_timeout_secs) {
        return Err("the cold start timeout must be between 10 seconds and 2 hours".to_string());
    }
    if !(300..=21_600).contains(&scaling.boot_timeout_secs) {
        return Err("the boot timeout must be between 5 minutes and 6 hours".to_string());
    }
    if scaling
        .max_concurrency
        .is_some_and(|limit| !(1..=4096).contains(&limit))
    {
        return Err("the concurrency must be between 1 and 4096".to_string());
    }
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

fn empty_plan(spec: &VirtualModelSpec, image: &str, port: u16) -> RuntimePlan {
    RuntimePlan {
        image: spec.image.clone().unwrap_or_else(|| image.to_string()),
        prepare: String::new(),
        setup: String::new(),
        command: String::new(),
        port: spec.port.unwrap_or(port),
        health_path: "/health".to_string(),
        health_lenient: false,
        max_concurrency: default_concurrency(spec.runtime),
        env: BTreeMap::new(),
        warnings: Vec::new(),
    }
}

/// Bash that downloads a file or archive and sets `MR_MODEL_PATH`.
fn download(url: &str) -> String {
    format!("mr_download_model {}\n", quote(url))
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
            let url = other.download_url().unwrap_or_default();
            plan.prepare = download(&url);
            plan.prepare.push_str("mr_require_model_dir gguf\n");
            "\"$MR_MODEL_PATH\"".to_string()
        }
    };
    plan.command = format!(
        "vllm serve {model} --served-model-name {} --host 127.0.0.1 --port {}",
        quote(&spec.model_id),
        plan.port
    );
    if let Some(revision) = revision {
        let _ = write!(plan.command, " --revision {}", quote(&revision));
    }
    if let Some(context) = spec.context_length {
        let _ = write!(plan.command, " --max-model-len {context}");
    } else if spec.image.is_none()
        && !spec
            .args
            .iter()
            .any(|arg| arg.starts_with("--max-model-len"))
    {
        // Left to itself vLLM refuses to start unless a request as long as
        // the model's whole context fits in the GPU's memory, and many
        // models declare far more than a rented GPU holds. `auto` serves the
        // longest context that fits. An image the owner chose may be too
        // old to know the word, so only the default image is told.
        plan.command.push_str(" --max-model-len auto");
    }
    if spec.constraints.gpu_count > 1 {
        let _ = write!(
            plan.command,
            " --tensor-parallel-size {}",
            spec.constraints.gpu_count
        );
    }
    Ok(plan)
}

fn sglang(spec: &VirtualModelSpec, source: &ModelSource) -> Result<RuntimePlan, String> {
    let mut plan = empty_plan(spec, SGLANG_IMAGE, 30000);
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
        } => {
            // SGLang has no revision flag, so the snapshot is fetched first
            // with the Hugging Face library its image already carries.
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
            let url = other.download_url().unwrap_or_default();
            plan.prepare = download(&url);
            plan.prepare.push_str("mr_require_model_dir\n");
            "\"$MR_MODEL_PATH\"".to_string()
        }
    };
    plan.command = format!(
        "python3 -m sglang.launch_server --model-path {model} --served-model-name {} \
         --host 127.0.0.1 --port {}",
        quote(&spec.model_id),
        plan.port
    );
    if let Some(context) = spec.context_length {
        let _ = write!(plan.command, " --context-length {context}");
    }
    if spec.constraints.gpu_count > 1 {
        let _ = write!(
            plan.command,
            " --tensor-parallel-size {}",
            spec.constraints.gpu_count
        );
    }
    Ok(plan)
}

fn llama_cpp(spec: &VirtualModelSpec, source: &ModelSource) -> Result<RuntimePlan, String> {
    let mut plan = empty_plan(spec, LLAMA_CPP_IMAGE, 8080);
    let slots = spec.scaling.max_concurrency.unwrap_or(plan.max_concurrency);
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
            let url = other.download_url().unwrap_or_default();
            plan.prepare = download(&url);
            plan.prepare.push_str("mr_pick_gguf\n");
            "-m \"$MR_MODEL_PATH\"".to_string()
        }
    };
    plan.command = format!(
        "\"$(command -v llama-server || echo /app/llama-server)\" {model} --alias {} \
         --host 127.0.0.1 --port {} --parallel {slots}",
        quote(&spec.model_id),
        plan.port
    );
    if let Some(context) = spec.context_length {
        // llama.cpp shares one context among its slots.
        let _ = write!(
            plan.command,
            " --ctx-size {}",
            u64::from(context) * u64::from(slots)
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
            plan.prepare = download(&other.download_url().unwrap_or_default());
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
             '--trust-remote-code'"
        );
        assert_eq!(plan.prepare, "");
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
            "mr_download_model 'https://ckpt.example.com/run-7/step-900.tar.gz?sig=a'\\''b'\n\
             mr_require_model_dir gguf\n"
        );
        assert!(plan.command.starts_with("vllm serve \"$MR_MODEL_PATH\" "));
    }

    #[test]
    fn sglang_pins_revisions_by_snapshot() {
        let pinned = plan(&spec(RuntimeKind::Sglang, "org/model@abc123")).expect("plan");
        assert!(pinned.prepare.contains("snapshot_download"));
        assert!(pinned.prepare.contains("'org/model' 'abc123'"));
        assert!(pinned.command.contains("--model-path \"$MR_MODEL_PATH\""));
        assert_eq!(pinned.port, 30000);

        let plain = plan(&spec(RuntimeKind::Sglang, "org/model")).expect("plan");
        assert!(plain.command.contains("--model-path 'org/model'"));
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
    }
}
