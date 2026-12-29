//! NInfer-all expects a single positional artifact. Its context limit is
//! per request, even when several slots share a pool of KV pages.
use std::fmt::Write as _;

use super::{
    ModelSource, NINFER_IMAGE, RuntimePlan, VirtualModelSpec, download, empty_plan, owner_sets,
    owner_value, quote, relay_flag,
};

const MUSE_INPUT: &str = concat!(
    "https://huggingface.co/unsloth/Muse-Glimmer-1.5-30B-GGUF/resolve/",
    "3fd47b689ebdc2e160b537717cae869a85e1811a/Muse-Glimmer-1.5-30B-UD-IQ4_XS.gguf"
);

const STOCK_BINARY: &str = "/opt/ninfer/multi/ninfer-serve";
const STOCK_CHECK: &str = r#"if command -v nvidia-smi >/dev/null 2>&1; then
  mr_caps=$(nvidia-smi --query-gpu=compute_cap --format=csv,noheader)
  if echo "$mr_caps" | grep -qvE '^(7[.]5|8[.][069]|12[.]0)[[:space:]]*$'; then
    mr_fail "the NInfer CUDA 13.4 image requires SM 75, 80, 86, 89 or 120"
  fi
fi
"#;

fn validate_options(spec: &VirtualModelSpec, concurrency: u32) -> Result<(), String> {
    let gpus = spec.constraints.gpu_count;
    if gpus > 8 {
        return Err("NInfer supports at most eight GPUs per pipeline.".into());
    }
    if let Some(device) = owner_value(spec, &["--device"])
        && (gpus != 1 || device != "0")
    {
        return Err("Use --device 0 on one GPU, or --devices with the requested GPU count.".into());
    }
    if let Some(devices) = owner_value(spec, &["--devices"]) {
        let mut order = devices
            .split(',')
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "NInfer --devices expects comma-separated GPU indices.".to_string())?;
        order.sort_unstable();
        if gpus < 2 || !order.into_iter().eq(0..gpus) {
            return Err(
                "NInfer --devices must list each rented GPU exactly once, starting from index 0."
                    .into(),
            );
        }
    }
    if owner_sets(
        spec,
        &[
            "--config",
            "--model",
            "--models-dir",
            "--models-preset",
            "--copies",
            "--api-key",
            "--memory-plan",
            "--help",
            "--version",
            "--model-id",
            "--host",
            "--port",
            "--max-concurrency",
        ],
    ) {
        return Err("Set NInfer's model ID, source, port and concurrency in the model fields. Omit config files, routing, authentication and non-serving options.".into());
    }
    if owner_value(spec, &["--max-context"]).is_some_and(|v| !matches!(v.parse::<u32>(), Ok(1..))) {
        return Err("NInfer --max-context must be a positive number of tokens.".into());
    }
    let drafting = owner_value(spec, &["--spec"]);
    if concurrency > 64 || (concurrency > 8 && !matches!(drafting, Some("none" | "mtp"))) {
        return Err("NInfer supports 1–8 requests with a block drafter. For 9–64 set --spec none or --spec mtp.".into());
    }
    if let Some(hash) = spec.env.get("NINFER_SHA256")
        && (hash.len() != 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return Err("NINFER_SHA256 must contain exactly 64 hexadecimal digits.".into());
    }
    Ok(())
}

pub(super) fn plan(spec: &VirtualModelSpec, source: &ModelSource) -> Result<RuntimePlan, String> {
    let mut plan = empty_plan(spec, NINFER_IMAGE, 8080);
    let stock = plan.image == NINFER_IMAGE;
    let url = source.download_url().unwrap_or_default();
    let muse = url == MUSE_INPUT;
    if !muse
        && !url
            .split(['?', '#'])
            .next()
            .is_some_and(|p| p.ends_with(".ninfer"))
    {
        return Err("NInfer needs a single .ninfer file (org/repo/model.ninfer@revision or a direct URL) or the pinned Muse Glimmer 4090 preset.".into());
    }
    if stock
        && spec
            .constraints
            .min_cuda_version
            .as_deref()
            .and_then(modelrelay_protocol::fleet_api::parse_cuda_version)
            .is_some_and(|v| v < (13, 0))
    {
        return Err("The stock NInfer image needs a CUDA 13.0 or newer driver.".into());
    }
    validate_options(spec, plan.max_concurrency)?;
    let gpus = spec.constraints.gpu_count;
    if stock {
        plan.prepare.push_str(STOCK_CHECK);
    }
    if muse {
        if spec.env.contains_key("NINFER_SHA256") {
            return Err("NINFER_SHA256 applies to prebuilt files. The Muse converter verifies its own inputs and output.".into());
        }
        if !stock {
            return Err("Use the stock NInfer image to build Muse Glimmer from GGUF, or supply a prepared .ninfer file.".into());
        }
        if spec.constraints.disk_gb < 48 {
            return Err("Building the NInfer Muse pack needs at least 48 GB of disk for inputs, tools and output.".into());
        }
        let _ = writeln!(plan.prepare, "mr_muse_url={}", quote(MUSE_INPUT));
        plan.prepare.push_str(include_str!("ninfer_muse.sh"));
    } else {
        plan.prepare.push_str(&download(spec, source));
    }
    plan.prepare.push_str("mr_require_ninfer\n");
    let binary = if stock { STOCK_BINARY } else { "ninfer-serve" };
    let command = &mut plan.command;
    *command = format!(
        r#"{binary} "$MR_MODEL_PATH" --model-id {} --host 127.0.0.1 --port {} --max-concurrency {}"#,
        quote(&spec.model_id),
        plan.port,
        plan.max_concurrency
    );
    if !owner_sets(spec, &["--webui", "--no-webui"]) {
        command.push_str(" --no-webui");
    }
    if let Some(context) = spec.context_length {
        relay_flag(command, spec, &["--max-context"], &context.to_string());
    }
    if gpus > 1 && !owner_sets(spec, &["--devices"]) {
        let devices = (0..gpus)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        relay_flag(command, spec, &["--devices"], &devices);
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use crate::runtime::{
        NINFER_IMAGE, apply_machine_defaults, configured_context, plan, tests::spec,
    };
    use modelrelay_protocol::fleet_api::RuntimeKind;

    #[test]
    fn native_artifact_uses_a_single_server_and_per_request_context() {
        let mut model = spec(RuntimeKind::Ninfer, "org/repo/chat.ninfer@release");
        apply_machine_defaults(&mut model);
        assert_eq!(model.constraints.min_cuda_version.as_deref(), Some("13.0"));
        let basic = plan(&model).unwrap();
        assert_eq!(basic.image, NINFER_IMAGE);
        assert_eq!(basic.health_path, "/health");
        assert!(!basic.health_lenient);
        assert_eq!(basic.max_concurrency, 1);
        assert!(
            basic
                .prepare
                .contains("https://huggingface.co/org/repo/resolve/release/chat.ninfer")
        );
        assert!(basic.prepare.contains("mr_require_ninfer"));
        assert!(!basic.prepare.contains("tools.convert"));
        assert_eq!(
            basic.command,
            r#"/opt/ninfer/multi/ninfer-serve "$MR_MODEL_PATH" --model-id 'acme/chat' --host 127.0.0.1 --port 8080 --max-concurrency 1 --no-webui"#
        );

        model.scaling.max_concurrency = Some(4);
        model.context_length = Some(262_144);
        model.constraints.gpu_count = 2;
        model.port = Some(8088);
        let multi = plan(&model).unwrap();
        assert!(multi.command.contains(
            "--port 8088 --max-concurrency 4 --no-webui --max-context 262144 --devices 0,1"
        ));
        assert_eq!(configured_context(&model), Some(262_144));
        model.args = ["--max-context", "8192", "--devices", "1,0"]
            .map(str::to_string)
            .to_vec();
        let custom = plan(&model).unwrap();
        assert_eq!(custom.command.matches("--devices").count(), 1);
        assert_eq!(custom.command.matches("--max-context").count(), 1);
        assert_eq!(configured_context(&model), Some(8192));
    }

    #[test]
    fn custom_image_handles_a_signed_url_and_deliberate_large_batch() {
        let mut model = spec(
            RuntimeKind::Ninfer,
            "https://example.com/model.ninfer?sig=a",
        );
        model.image = Some("example/ninfer:1".into());
        apply_machine_defaults(&mut model);
        assert!(model.constraints.min_cuda_version.is_none());
        model.scaling.max_concurrency = Some(16);
        assert!(plan(&model).is_err());
        model.args = vec!["--spec".into(), "none".into()];
        model.env.insert("NINFER_SHA256".into(), "01".repeat(32));
        let custom = plan(&model).unwrap();
        assert!(custom.command.starts_with("ninfer-serve "));
        assert!(custom.command.contains("--max-concurrency 16"));
        assert!(custom.prepare.contains("model.ninfer?sig=a"));
        assert!(!custom.prepare.contains("compute_cap"));
        model.scaling.max_concurrency = Some(65);
        assert!(plan(&model).is_err());
    }

    #[test]
    fn incompatible_settings_are_rejected_before_renting() {
        for source in [
            "org/repo",
            "org/repo/x.gguf",
            "https://example.com/x.ninfer.zip",
        ] {
            assert!(plan(&spec(RuntimeKind::Ninfer, source)).is_err());
        }
        let mut model = spec(RuntimeKind::Ninfer, "org/repo/x.ninfer");
        for flag in [
            "--max-concurrency=8",
            "--config",
            "--copies",
            "--model-id",
            "--port",
            "--max-context=0",
            "--devices=0,1",
            "--device=2",
        ] {
            model.args = vec![flag.into()];
            assert!(plan(&model).is_err(), "{flag}");
        }
        model.constraints.gpu_count = 2;
        for flag in ["--devices=1,1", "--devices=0,2", "--device=0"] {
            model.args = vec![flag.into()];
            assert!(plan(&model).is_err(), "{flag}");
        }
        model.args.clear();
        model.constraints.min_cuda_version = Some("12.9".into());
        assert!(plan(&model).is_err());
        model.constraints.min_cuda_version = None;
        model.env.insert("NINFER_SHA256".into(), "xx".repeat(32));
        assert!(plan(&model).is_err());
    }

    #[test]
    fn only_the_pinned_muse_recipe_can_build_from_gguf() {
        let mut model = spec(
            RuntimeKind::Ninfer,
            "unsloth/Muse-Glimmer-1.5-30B-GGUF/Muse-Glimmer-1.5-30B-UD-IQ4_XS.gguf@3fd47b689ebdc2e160b537717cae869a85e1811a",
        );
        model.constraints.disk_gb = 64;
        let muse = plan(&model).unwrap();
        assert!(muse.prepare.contains("--recipe muse_glimmer_gguf"));
        assert!(muse.prepare.contains("--components text,vision,dflash2"));
        assert!(muse.prepare.contains("mr_require_ninfer"));
        model.constraints.disk_gb = 32;
        assert!(plan(&model).is_err());
        model.constraints.disk_gb = 64;
        model.source = model.source.replace("UD-IQ4_XS", "Q4_K_M");
        assert!(plan(&model).is_err());
    }
}
