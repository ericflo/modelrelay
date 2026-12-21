//! Matching and ranking rented GPU instances for dynamic reuse across virtual
//! models.
//!
//! A rented GPU instance can be repurposed in two ways:
//! - [`ReuseMode::InPlace`]: same container image and compatible filesystem
//!   setup, so the stage-2 supervisor stops the previous model server, frees
//!   VRAM, and reloads into the target model while preserving the worker binary
//!   and on-disk weight caches.
//! - [`ReuseMode::Reimage`]: different container image (or incompatible
//!   Dockerfile setup), replaced in place via the cloud provider's container
//!   update API without ending the rental.

use std::cmp::Reverse;
use std::fmt::Write as _;

use modelrelay_protocol::fleet_api::{CloudKind, FleetSettings, InstanceState, VirtualModelSpec};
use sha2::{Digest, Sha256};

use crate::cloud::caps_of;
use crate::cloud::rank::gpu_name_reason;
use crate::runtime::RuntimePlan;
use crate::source::{ModelSource, parse_source};
use crate::state::InstanceRecord;

/// Minimum remaining lifetime a time-capped rental must have before it is worth
/// repurposing to a new model (1 hour).
pub const MIN_REMAINING_RENTAL_SECS: u64 = 3600;

/// Default maximum rental duration in hours for clouds that rent with a 24h
/// hard backstop when the offer did not report a shorter cap.
const DEFAULT_BACKSTOP_HOURS: u32 = 24;

/// How an existing rented GPU instance can be repurposed for a target model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReuseMode {
    /// Same container image and compatible setup: reload in place inside the
    /// running container, keeping the downloaded worker binary and disk caches.
    InPlace,
    /// Different container image (or incompatible Dockerfile setup): replace
    /// the container image on the same rental via the cloud's reimage API.
    Reimage,
}

impl ReuseMode {
    /// Short label for logs and fleet events.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InPlace => "in_place",
            Self::Reimage => "reimage",
        }
    }
}

/// Deterministic cache identity for a virtual model's weight source, used to
/// prefer instances that already have the model's weights on disk.
#[must_use]
pub fn source_cache_key(spec: &VirtualModelSpec) -> Option<String> {
    match parse_source(&spec.source).ok()? {
        ModelSource::None => None,
        ModelSource::HuggingFace {
            repo,
            revision,
            file,
            quant,
        } => {
            let mut key = format!("hf:{repo}");
            if let Some(rev) = revision {
                let _ = write!(key, "@{rev}");
            }
            if let Some(file) = file {
                let _ = write!(key, "/{file}");
            }
            if let Some(quant) = quant {
                let _ = write!(key, ":{quant}");
            }
            Some(key)
        }
        ModelSource::Url(url) => Some(format!("url:{}", short_sha256(url.trim()))),
    }
}

/// Filesystem-safe subdirectory name under `$MR_DATA/models/` for isolating
/// URL/file downloads per source so models reused on one machine never clobber
/// each other's downloaded weights.
#[must_use]
pub fn url_cache_dir_key(spec: &VirtualModelSpec) -> Option<String> {
    match parse_source(&spec.source).ok()? {
        ModelSource::Url(url) => Some(short_sha256(url.trim())),
        ModelSource::HuggingFace {
            repo,
            revision,
            file: Some(file),
            ..
        } => {
            let raw = format!(
                "hf-file:{repo}@{}/{file}",
                revision.as_deref().unwrap_or("main")
            );
            Some(short_sha256(&raw))
        }
        ModelSource::None | ModelSource::HuggingFace { file: None, .. } => None,
    }
}

/// Hash of Dockerfile setup commands (plus any bundled `files` and `env` they
/// consume) baked into a container filesystem, or `None` for runtimes with no
/// container-mutating setup steps.
#[must_use]
pub fn setup_hash(spec: &VirtualModelSpec, plan: &RuntimePlan) -> Option<String> {
    let setup = plan.setup.trim();
    if setup.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(setup.as_bytes());
    hasher.update(b"\0env\0");
    for (k, v) in &plan.env {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(b"\0files\0");
    for (name, content) in &spec.files {
        hasher.update(name.as_bytes());
        hasher.update(b"\0");
        hasher.update(content.as_bytes());
        hasher.update(b"\0");
    }
    let digest = hasher.finalize();
    Some(digest.iter().take(8).fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    }))
}

/// Seconds remaining before a time-capped rental expires on its cloud, if the
/// rental has a known upper bound.
#[must_use]
pub fn remaining_rental_secs(instance: &InstanceRecord, now: u64) -> Option<u64> {
    let rented = instance.rented_at?;
    let cap_hours = instance.max_hours.or(match instance.cloud {
        Some(CloudKind::Lium | CloudKind::Clore) => Some(DEFAULT_BACKSTOP_HOURS),
        _ => None,
    })?;
    let expires_at = rented.saturating_add(u64::from(cap_hours).saturating_mul(3600));
    Some(expires_at.saturating_sub(now))
}

/// Whether the cloud preserves `$MR_DATA` persistent volume weights across an
/// in-place container image swap.
#[must_use]
pub const fn persists_cache_across_reimage(cloud: CloudKind) -> bool {
    matches!(cloud, CloudKind::Runpod)
}

fn check_cuda_compat(
    instance: &InstanceRecord,
    target: &VirtualModelSpec,
    min_driver_cuda: Option<u32>,
) -> Result<(), &'static str> {
    let required_cuda = match (
        min_driver_cuda.map(|major| (major, 0)),
        target
            .constraints
            .min_cuda_version
            .as_deref()
            .and_then(modelrelay_protocol::fleet_api::parse_cuda_version),
    ) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let Some((need_major, need_minor)) = required_cuda else {
        return Ok(());
    };
    let reported = instance
        .reported_cuda_version
        .as_deref()
        .and_then(modelrelay_protocol::fleet_api::parse_cuda_version);
    match reported {
        Some(have) if have < (need_major, need_minor) => {
            Err("NVIDIA driver is too old for target model")
        }
        Some(_) => Ok(()),
        None => match instance.reported_cuda_major {
            Some(have_major) if have_major < need_major => {
                Err("NVIDIA driver is too old for target model")
            }
            Some(have_major) if have_major == need_major && need_minor > 0 => {
                Err("NVIDIA driver minor version is unverified for target model")
            }
            None if need_minor > 0 || instance.min_driver_cuda.is_none_or(|m| m < need_major) => {
                Err("NVIDIA driver version is unverified for target model")
            }
            _ => Ok(()),
        },
    }
}

/// Checks whether `instance` can be repurposed to serve `target`, returning the
/// required [`ReuseMode`] or a human-readable reason why it cannot.
///
/// # Errors
///
/// Returns a concise reason describing the first constraint that prevents reuse.
pub fn check_reuse(
    instance: &InstanceRecord,
    target: &VirtualModelSpec,
    target_plan: &RuntimePlan,
    settings: &FleetSettings,
    min_driver_cuda: Option<u32>,
    allow_reimage: bool,
    now: u64,
) -> Result<ReuseMode, &'static str> {
    if matches!(
        instance.state,
        InstanceState::Requested | InstanceState::Terminating | InstanceState::Terminated
    ) {
        return Err("instance is not reusable in its current state");
    }
    let (Some(cloud), Some(_)) = (instance.cloud, instance.cloud_instance_id.as_deref()) else {
        return Err("instance has no active cloud rental");
    };
    if instance.contact_at.is_none() {
        return Err("instance has not confirmed healthy contact");
    }
    if !target.constraints.clouds.is_empty() && !target.constraints.clouds.contains(&cloud) {
        return Err("cloud is not allowed by target model");
    }
    if !target.constraints.allows_region(instance.region.as_deref()) {
        return Err("region is not allowed by target model");
    }
    if instance.gpu_count != target.constraints.gpu_count {
        return Err("wrong number of GPUs");
    }
    let Some(vram_gb) = instance.effective_vram_gb() else {
        return Err("unknown GPU memory");
    };
    if vram_gb < target.constraints.min_vram_gb {
        return Err("too little GPU memory");
    }
    match instance.gpu.as_deref() {
        Some(gpu) => {
            if let Some(reason) = gpu_name_reason(gpu, &target.constraints.gpu_models) {
                return Err(reason);
            }
        }
        None if !target.constraints.gpu_models.is_empty() => {
            return Err("unknown GPU model");
        }
        None => {}
    }
    if instance
        .effective_cpu_cores()
        .is_some_and(|cores| cores < target.constraints.min_cpu_cores)
    {
        return Err("too few CPU cores");
    }
    if instance
        .effective_ram_gb()
        .is_some_and(|ram| ram < target.constraints.min_ram_gb)
    {
        return Err("too little memory");
    }
    if instance
        .effective_disk_gb()
        .is_some_and(|disk| disk < target.constraints.disk_gb)
    {
        return Err("too little disk space");
    }
    let price_cap = target
        .constraints
        .max_hourly_usd
        .unwrap_or(settings.max_instance_hourly_usd)
        .min(settings.max_instance_hourly_usd)
        .min(settings.max_hourly_usd);
    if instance.hourly_usd > price_cap {
        return Err("above the model's hourly price limit");
    }
    check_cuda_compat(instance, target, min_driver_cuda)?;
    if remaining_rental_secs(instance, now).is_some_and(|rem| rem < MIN_REMAINING_RENTAL_SECS) {
        return Err("rental expires too soon");
    }

    let same_image = instance
        .current_image()
        .is_some_and(|image| image == target_plan.image);
    let target_setup = setup_hash(target, target_plan);
    let setup_compatible = instance.setup_hash.is_none() || instance.setup_hash == target_setup;

    if same_image && setup_compatible && instance.supports_reload {
        return Ok(ReuseMode::InPlace);
    }
    if allow_reimage
        && caps_of(cloud).reimage
        && (instance.supports_reload || instance.boot_token_sealed.is_some())
    {
        return Ok(ReuseMode::Reimage);
    }
    if !same_image {
        Err("different container image and cloud does not support in-place reimage")
    } else if !setup_compatible {
        Err("incompatible Dockerfile setup and cloud does not support in-place reimage")
    } else {
        Err("instance does not support in-place reload")
    }
}

/// Whether `instance` already has `target`'s weights cached on disk and that
/// cache will survive `mode`.
#[must_use]
pub fn has_warm_cache(
    instance: &InstanceRecord,
    target: &VirtualModelSpec,
    mode: ReuseMode,
) -> bool {
    let survives = match mode {
        ReuseMode::InPlace => true,
        ReuseMode::Reimage => instance.cloud.is_some_and(persists_cache_across_reimage),
    };
    if !survives {
        return false;
    }
    let source_hit = source_cache_key(target)
        .is_some_and(|key| instance.cached_sources.iter().any(|cached| cached == &key));
    source_hit
        || instance
            .cached_models
            .iter()
            .any(|cached| cached == &target.model_id)
}

/// Filters and ranks candidate instances for repurposing to `target`, best
/// first:
/// 1. [`ReuseMode::InPlace`] ahead of [`ReuseMode::Reimage`].
/// 2. Instances with the target model's weights already cached on disk.
/// 3. Instances that most recently served the target model.
/// 4. Smallest fitting GPU VRAM (saving larger cards for larger models).
/// 5. Lowest hourly cost.
/// 6. Most recently parked standby (letting older spares reach TTL naturally).
#[must_use]
pub fn rank_reusable<'a>(
    candidates: impl IntoIterator<Item = &'a InstanceRecord>,
    target: &VirtualModelSpec,
    target_plan: &RuntimePlan,
    settings: &FleetSettings,
    min_driver_cuda: Option<u32>,
    allow_reimage: bool,
    now: u64,
) -> Vec<(&'a InstanceRecord, ReuseMode)> {
    let mut fit = candidates
        .into_iter()
        .filter_map(|instance| {
            let mode = check_reuse(
                instance,
                target,
                target_plan,
                settings,
                min_driver_cuda,
                allow_reimage,
                now,
            )
            .ok()?;
            let cache_hit = has_warm_cache(instance, target, mode);
            Some((instance, mode, cache_hit))
        })
        .collect::<Vec<_>>();
    fit.sort_by(|(a, a_mode, a_cache), (b, b_mode, b_cache)| {
        a_mode
            .cmp(b_mode)
            .then_with(|| (!*a_cache).cmp(&(!*b_cache)))
            .then_with(|| {
                (a.last_model_id.as_deref() != Some(target.model_id.as_str()))
                    .cmp(&(b.last_model_id.as_deref() != Some(target.model_id.as_str())))
            })
            .then_with(|| {
                a.effective_vram_gb()
                    .unwrap_or(u32::MAX)
                    .cmp(&b.effective_vram_gb().unwrap_or(u32::MAX))
            })
            .then_with(|| a.hourly_usd.total_cmp(&b.hourly_usd))
            .then_with(|| {
                Reverse(a.standby_since.unwrap_or(0)).cmp(&Reverse(b.standby_since.unwrap_or(0)))
            })
            .then_with(|| a.id.cmp(&b.id))
    });
    fit.into_iter().map(|(i, mode, _)| (i, mode)).collect()
}

fn short_sha256(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().take(8).fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

#[cfg(test)]
mod tests {
    use modelrelay_protocol::fleet_api::RuntimeKind;

    use super::*;
    use crate::runtime::{VLLM_IMAGE, plan};
    use crate::state::ImageRequest;

    fn spec(model_id: &str, runtime: RuntimeKind, source: &str) -> VirtualModelSpec {
        serde_json::from_value(serde_json::json!({
            "model_id": model_id,
            "runtime": runtime,
            "source": source,
        }))
        .expect("spec")
    }

    fn standby_instance(
        id: &str,
        cloud: CloudKind,
        gpu: &str,
        vram_gb: u32,
        hourly: f64,
    ) -> InstanceRecord {
        let mut record: InstanceRecord = serde_json::from_value(serde_json::json!({
            "id": id,
            "owner": "acct",
            "model_id": "",
            "runtime": "vllm",
            "fingerprint": "f",
            "name": format!("mr-{id}"),
            "token_hash": "h",
            "state": "standby",
            "created_at": 1000,
        }))
        .expect("instance");
        record.cloud = Some(cloud);
        record.cloud_instance_id = Some(format!("cloud-{id}"));
        record.gpu = Some(gpu.to_string());
        record.gpu_count = 1;
        record.vram_gb = Some(vram_gb);
        record.cpu_cores = Some(8);
        record.ram_gb = Some(32);
        record.disk_gb = Some(100);
        record.hourly_usd = hourly;
        record.rented_at = Some(1000);
        record.contact_at = Some(1050);
        record.standby_since = Some(2000);
        record.supports_reload = true;
        record.image_request = Some(ImageRequest {
            image: VLLM_IMAGE.to_string(),
            min_cpu_cores: 4,
            min_ram_gb: 16,
            disk_gb: 80,
        });
        record
    }

    #[test]
    fn same_image_prefers_in_place_and_different_image_uses_reimage_when_supported() {
        let target_vllm = spec("m-vllm", RuntimeKind::Vllm, "org/model-b");
        let plan_vllm = plan(&target_vllm).unwrap();
        let target_sglang = spec("m-sglang", RuntimeKind::Sglang, "org/model-c");
        let plan_sglang = plan(&target_sglang).unwrap();
        let settings = FleetSettings::default();

        let rp = standby_instance("rp", CloudKind::Runpod, "RTX 4090", 24, 0.5);
        assert_eq!(
            check_reuse(&rp, &target_vllm, &plan_vllm, &settings, None, true, 3000),
            Ok(ReuseMode::InPlace)
        );
        assert_eq!(
            check_reuse(
                &rp,
                &target_sglang,
                &plan_sglang,
                &settings,
                None,
                true,
                3000
            ),
            Ok(ReuseMode::Reimage)
        );
        assert!(
            check_reuse(
                &rp,
                &target_sglang,
                &plan_sglang,
                &settings,
                None,
                false,
                3000
            )
            .is_err()
        );

        // Vast cannot reimage, only in-place reload on the same image.
        let vast = standby_instance("vast", CloudKind::Vast, "RTX 4090", 24, 0.4);
        assert_eq!(
            check_reuse(&vast, &target_vllm, &plan_vllm, &settings, None, true, 3000),
            Ok(ReuseMode::InPlace)
        );
        assert!(
            check_reuse(
                &vast,
                &target_sglang,
                &plan_sglang,
                &settings,
                None,
                true,
                3000
            )
            .is_err()
        );
    }

    #[test]
    fn reuse_respects_the_target_region_even_with_matching_hardware() {
        let mut target = spec("chat", RuntimeKind::Vllm, "org/chat");
        target.constraints.regions = vec!["US".to_string()];
        let plan = plan(&target).unwrap();
        let settings = FleetSettings::default();
        let mut spare = standby_instance("vast", CloudKind::Vast, "RTX 4090", 24, 0.4);
        for region in [None, Some("CA"), Some("US-WEST")] {
            spare.region = region.map(str::to_string);
            assert_eq!(
                check_reuse(&spare, &target, &plan, &settings, None, true, 3000),
                Err("region is not allowed by target model")
            );
        }
        spare.region = Some("US".into());
        assert_eq!(
            check_reuse(&spare, &target, &plan, &settings, None, true, 3000),
            Ok(ReuseMode::InPlace)
        );
    }

    #[test]
    fn enforces_vram_gpu_model_price_cuda_and_remaining_time() {
        let mut target = spec("big", RuntimeKind::Vllm, "org/big");
        target.constraints.min_vram_gb = 48;
        target.constraints.gpu_models = vec!["A100".to_string()];
        target.constraints.max_hourly_usd = Some(1.5);
        let target_plan = plan(&target).unwrap();
        let settings = FleetSettings::default();

        let small = standby_instance("small", CloudKind::Runpod, "RTX 4090", 24, 0.5);
        assert_eq!(
            check_reuse(&small, &target, &target_plan, &settings, None, true, 3000),
            Err("too little GPU memory")
        );

        let wrong_card = standby_instance("a6000", CloudKind::Runpod, "RTX A6000", 48, 0.9);
        assert_eq!(
            check_reuse(
                &wrong_card,
                &target,
                &target_plan,
                &settings,
                None,
                true,
                3000
            ),
            Err("not a requested GPU model")
        );

        let pricey = standby_instance("pricey", CloudKind::Runpod, "A100 80GB", 80, 2.0);
        assert_eq!(
            check_reuse(&pricey, &target, &target_plan, &settings, None, true, 3000),
            Err("above the model's hourly price limit")
        );

        let mut old_driver = standby_instance("old", CloudKind::Runpod, "A100 80GB", 80, 1.2);
        old_driver.reported_cuda_major = Some(12);
        assert_eq!(
            check_reuse(
                &old_driver,
                &target,
                &target_plan,
                &settings,
                Some(13),
                true,
                3000
            ),
            Err("NVIDIA driver is too old for target model")
        );

        let mut expiring = standby_instance("lium", CloudKind::Lium, "A100 80GB", 80, 1.2);
        expiring.reported_cuda_major = Some(13);
        // Lium has a 24h backstop; at 23.5h only 1800s remain (< 1h).
        let near_end = 1000 + 23 * 3600 + 1800;
        assert_eq!(
            check_reuse(
                &expiring,
                &target,
                &target_plan,
                &settings,
                Some(13),
                true,
                near_end
            ),
            Err("rental expires too soon")
        );
        assert_eq!(
            check_reuse(
                &expiring,
                &target,
                &target_plan,
                &settings,
                Some(13),
                true,
                3000
            ),
            Ok(ReuseMode::InPlace)
        );
    }

    #[test]
    fn ranks_in_place_and_cache_hit_and_smallest_fitting_vram_first() {
        let target = spec("m-b", RuntimeKind::Vllm, "org/model-b");
        let target_plan = plan(&target).unwrap();
        let settings = FleetSettings::default();

        let mut reimage_candidate =
            standby_instance("reimage", CloudKind::Runpod, "RTX 4090", 24, 0.3);
        reimage_candidate.image_request.as_mut().unwrap().image = "lmsysorg/sglang:latest".into();

        let big_no_cache = standby_instance("big", CloudKind::Runpod, "A100 80GB", 80, 0.4);
        let small_no_cache = standby_instance("small", CloudKind::Runpod, "RTX 4090", 24, 0.5);
        let mut cached = standby_instance("cached", CloudKind::Runpod, "A40", 48, 0.7);
        cached.record_cached_model(source_cache_key(&target).as_deref(), "m-b");

        let ranked = rank_reusable(
            [&reimage_candidate, &big_no_cache, &small_no_cache, &cached],
            &target,
            &target_plan,
            &settings,
            None,
            true,
            3000,
        );
        let ids: Vec<&str> = ranked.iter().map(|(i, _)| i.id.as_str()).collect();
        assert_eq!(ids, vec!["cached", "small", "big", "reimage"]);
        assert_eq!(ranked[0].1, ReuseMode::InPlace);
        assert_eq!(ranked[3].1, ReuseMode::Reimage);
    }

    #[test]
    fn dockerfile_run_setup_hash_distinguishes_bundled_install_files() {
        let mut a: VirtualModelSpec = serde_json::from_value(serde_json::json!({
            "model_id": "kinora",
            "type": "dockerfile",
            "dockerfile": "FROM python:3.12-slim\nENV ENGINE=kinora\nRUN python3 /tmp/mr-files/install.py\nCMD [\"python3\", \"/tmp/mr-files/server.py\"]",
            "files": { "install.py": "print('install kinora')" }
        }))
        .expect("spec a");
        let mut b = a.clone();
        b.model_id = "lumora".to_string();
        b.dockerfile = Some(
            "FROM python:3.12-slim\nENV ENGINE=lumora\nRUN python3 /tmp/mr-files/install.py\nCMD [\"python3\", \"/tmp/mr-files/server.py\"]"
                .to_string(),
        );
        b.files.insert(
            "install.py".to_string(),
            "print('install lumora')".to_string(),
        );

        let plan_a = plan(&a).unwrap();
        let plan_b = plan(&b).unwrap();
        let hash_a = setup_hash(&a, &plan_a);
        let hash_b = setup_hash(&b, &plan_b);
        assert!(hash_a.is_some());
        assert_ne!(hash_a, hash_b);

        let mut inst = standby_instance("rp-1", CloudKind::Runpod, "RTX 4090", 24, 0.4);
        inst.image_request.as_mut().unwrap().image = "python:3.12-slim".to_string();
        inst.setup_hash = hash_a;

        let settings = FleetSettings::default();
        assert_eq!(
            check_reuse(&inst, &a, &plan_a, &settings, None, true, 3000),
            Ok(ReuseMode::InPlace)
        );
        assert_eq!(
            check_reuse(&inst, &b, &plan_b, &settings, None, true, 3000),
            Ok(ReuseMode::Reimage)
        );
        a.files.clear();
        assert_ne!(setup_hash(&a, &plan_a), inst.setup_hash);
    }
}
