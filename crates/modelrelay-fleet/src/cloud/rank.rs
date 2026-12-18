//! Choosing among offers: which are fit, and in what order to try them.

use super::{Need, Offer};
use modelrelay_protocol::fleet_api::CloudKind;

/// Countries the fleet does not rent in.
pub(super) const BLOCKED_REGIONS: [&str; 9] =
    ["CN", "HK", "MO", "RU", "BY", "IR", "KP", "CU", "SY"];

/// Cards that are too old, too small, or not what they claim, unless the
/// owner asks for them by name.
const UNFIT_GPU_WORDS: [&str; 15] = [
    "GTX", "TITAN", "QUADRO", "LAPTOP", "MOBILE", "MIG", "P100", "V100", "K80", "M60", "P40",
    "P104", "RADEON", "AMD", "INTEL",
];

/// Why an offer cannot be used, or `None` when it can.
#[must_use]
pub fn unfit_reason(offer: &Offer, need: &Need, gpu_models: &[String]) -> Option<&'static str> {
    if !offer.hourly_usd.is_finite() || offer.hourly_usd <= 0.0 {
        return Some("no usable price");
    }
    if !offer.fixed_usd.is_finite() || offer.fixed_usd < 0.0 {
        return Some("no usable one-time fee");
    }
    if offer.hourly_usd > need.max_hourly_usd {
        return Some("above the price limit");
    }
    if offer.gpu_count != need.gpu_count {
        return Some("wrong number of GPUs");
    }
    if offer.vram_gb < need.min_vram_gb {
        return Some("too little GPU memory");
    }
    if offer
        .cpu_cores
        .is_some_and(|cores| cores < need.min_cpu_cores)
    {
        return Some("too few CPU cores");
    }
    if offer.ram_gb.is_some_and(|ram| ram < need.min_ram_gb) {
        return Some("too little memory");
    }
    if offer
        .region
        .as_deref()
        .is_some_and(|region| BLOCKED_REGIONS.contains(&region.to_ascii_uppercase().as_str()))
    {
        return Some("blocked region");
    }
    gpu_name_reason(&offer.gpu, gpu_models)
}

/// A name excluded for one host is also excluded for every listing of the same GPU.
pub(crate) fn gpu_name_reason(gpu: &str, gpu_models: &[String]) -> Option<&'static str> {
    let name = normalize(gpu);
    if gpu_models.is_empty() {
        if is_unfit_gpu(&name) {
            return Some("unfit GPU");
        }
    } else if !gpu_models
        .iter()
        .map(|wanted| normalize(wanted))
        .any(|wanted| !wanted.is_empty() && name.contains(&wanted))
    {
        return Some("not a requested GPU model");
    }
    None
}

/// Uppercases and drops spaces, so `"rtx4090"` matches `"RTX 4090"`.
fn normalize(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
        .flat_map(char::to_uppercase)
        .collect()
}

fn is_unfit_gpu(normalized: &str) -> bool {
    if UNFIT_GPU_WORDS.iter().any(|word| normalized.contains(word)) {
        return true;
    }
    // RTX 2000 Ada and 2000E Ada are workstation GPUs with the same
    // numeric prefix as the older GeForce 20-series.
    let legacy_rtx = normalized.contains("RTX20")
        && !normalized.contains("RTX2000ADA")
        && !normalized.contains("RTX2000EADA");
    legacy_rtx
        || normalized.starts_with("QRTX")
        || matches!(normalized, "T4" | "TESLAT4" | "P4" | "TESLAP4")
}

/// The quoted cost of a first hour, including one-time charges.
#[must_use]
pub fn effective_price(offer: &Offer) -> f64 {
    offer.hourly_usd + offer.fixed_usd
}

/// Price the first interval of a backup race, including the whole entry fee.
/// Favor an independent cloud within 50% of both the race quote and hourly rate.
pub(crate) fn rank_hedge(offers: &mut [Offer], slow_cloud: CloudKind, hedge_secs: u64) {
    let hours = std::time::Duration::from_secs(hedge_secs.clamp(1, 3600)).as_secs_f64() / 3600.0;
    let cost = |o: &Offer| o.fixed_usd + o.hourly_usd * hours;
    offers.sort_by(|a, b| cost(a).total_cmp(&cost(b)));
    if let Some(first) = offers.first() {
        let ceiling = cost(first) * 1.5;
        let hourly_ceiling = first.hourly_usd * 1.5;
        offers.sort_by_key(|o| {
            o.cloud == slow_cloud || cost(o) > ceiling || o.hourly_usd > hourly_ceiling
        });
    }
}

/// Keeps the fit offers that are not cooling down, best first.
#[must_use]
pub fn rank(
    offers: Vec<Offer>,
    need: &Need,
    gpu_models: &[String],
    cooling_down: &dyn Fn(&Offer) -> bool,
) -> Vec<Offer> {
    let mut fit = offers
        .into_iter()
        .filter(|offer| unfit_reason(offer, need, gpu_models).is_none() && !cooling_down(offer))
        .collect::<Vec<_>>();
    fit.sort_by(|a, b| {
        effective_price(a)
            .total_cmp(&effective_price(b))
            .then_with(|| a.hourly_usd.total_cmp(&b.hourly_usd))
            .then_with(|| a.vram_gb.cmp(&b.vram_gb))
            .then_with(|| a.cloud.cmp(&b.cloud))
            .then_with(|| a.id.cmp(&b.id))
    });
    fit
}

#[cfg(test)]
mod tests {
    use super::*;

    fn need() -> Need {
        Need {
            gpu_count: 1,
            min_vram_gb: 24,
            min_cpu_cores: 4,
            min_ram_gb: 16,
            disk_gb: 80,
            max_hourly_usd: 1.0,
            min_driver_cuda: None,
            min_cuda_version: None,
        }
    }

    fn offer(cloud: CloudKind, gpu: &str, vram: u32, price: f64) -> Offer {
        Offer {
            cloud,
            id: format!("{cloud}-{gpu}-{price}"),
            gpu: gpu.to_string(),
            gpu_count: 1,
            host_gpu_count: None,
            vram_gb: vram,
            cpu_cores: Some(8),
            ram_gb: Some(32),
            download_mbps: None,
            hourly_usd: price,
            fixed_usd: 0.0,
            region: Some("US".to_string()),
            trust: Some("secure".to_string()),
            availability: None,
            host: None,
            ask: None,
            max_hours: None,
        }
    }

    #[test]
    fn a_short_backup_race_includes_the_full_entry_fee() {
        let local = offer(CloudKind::Runpod, "RTX 4090", 24, 0.30);
        let mut fee = offer(CloudKind::Clore, "RTX 4090", 24, 0.20);
        fee.fixed_usd = 0.10;
        let independent = offer(CloudKind::Salad, "RTX 4090", 24, 0.32);
        let mut offers = [fee.clone(), local.clone(), independent.clone()];
        rank_hedge(&mut offers, CloudKind::Runpod, 420);
        assert_eq!(offers, [independent, local.clone(), fee.clone()]);
        let mut offers = [fee.clone(), local.clone()];
        rank_hedge(&mut offers, CloudKind::Runpod, 420);
        assert_eq!(offers, [local, fee]);
    }

    #[test]
    fn filters_by_need() {
        let fits = offer(CloudKind::Runpod, "RTX 4090", 24, 0.5);
        assert_eq!(unfit_reason(&fits, &need(), &[]), None);

        let small = offer(CloudKind::Runpod, "RTX 4080", 16, 0.3);
        assert_eq!(
            unfit_reason(&small, &need(), &[]),
            Some("too little GPU memory")
        );

        let pricey = offer(CloudKind::Runpod, "A100", 80, 1.9);
        assert_eq!(
            unfit_reason(&pricey, &need(), &[]),
            Some("above the price limit")
        );

        let mut blocked = offer(CloudKind::Vast, "RTX 4090", 24, 0.4);
        blocked.region = Some("ru".to_string());
        assert_eq!(unfit_reason(&blocked, &need(), &[]), Some("blocked region"));

        let mut weak = offer(CloudKind::Vast, "RTX 4090", 24, 0.4);
        weak.cpu_cores = Some(2);
        assert_eq!(unfit_reason(&weak, &need(), &[]), Some("too few CPU cores"));
    }

    #[test]
    fn old_cards_are_unfit_unless_asked_for() {
        let titan = offer(CloudKind::Vast, "TITAN RTX", 24, 0.2);
        assert_eq!(unfit_reason(&titan, &need(), &[]), Some("unfit GPU"));
        assert_eq!(
            unfit_reason(&titan, &need(), &["titan rtx".to_string()]),
            None
        );

        let mut low = need();
        low.min_vram_gb = 8;
        assert_eq!(
            unfit_reason(&offer(CloudKind::Vast, "RTX 2080 Ti", 11, 0.1), &low, &[]),
            Some("unfit GPU")
        );
        assert_eq!(
            unfit_reason(&offer(CloudKind::Vast, "T4", 16, 0.1), &low, &[]),
            Some("unfit GPU")
        );
        // A Quadro RTX 8000 has 48 GB and is of the 20-series' generation:
        // too old for what newer models are quantized with. Vast.ai lists
        // it without the word Quadro.
        let mut large = need();
        large.min_vram_gb = 48;
        for name in ["Q RTX 8000", "Quadro RTX 8000", "Q RTX 6000"] {
            assert_eq!(
                unfit_reason(&offer(CloudKind::Vast, name, 48, 0.28), &large, &[]),
                Some("unfit GPU"),
                "{name}"
            );
        }
        assert_eq!(
            unfit_reason(
                &offer(CloudKind::Vast, "Q RTX 8000", 48, 0.28),
                &large,
                &["Q RTX 8000".to_string()]
            ),
            None,
            "unless the owner names it"
        );
        // Its successors are not caught with it.
        for name in ["RTX A6000", "RTX 6000Ada", "RTX PRO 6000"] {
            assert_eq!(
                unfit_reason(&offer(CloudKind::Vast, name, 48, 0.5), &large, &[]),
                None,
                "{name}"
            );
        }
        // What Vast.ai lists as a "CMP 170HX" with 64 GB is a card with 64 GB
        // that serves a large model well: a name alone does not rule a card
        // out. What it has is checked on the machine itself.
        let mut large = need();
        large.min_vram_gb = 48;
        let listed = offer(CloudKind::Vast, "CMP 170HX", 64, 0.42);
        assert_eq!(unfit_reason(&listed, &large, &[]), None);
        // "T4" must not catch cards that merely contain it.
        assert_eq!(
            unfit_reason(&offer(CloudKind::Vast, "RTX 4000 Ada", 20, 0.1), &low, &[]),
            None
        );
    }

    #[test]
    fn desktop_rtx_2000_ada_can_compete_at_its_reported_capacity() {
        let small = Need {
            min_vram_gb: 16,
            ..need()
        };
        for name in [
            "RTX 2000Ada",
            "NVIDIA RTX 2000 Ada Generation",
            "RTX_2000E-Ada",
        ] {
            let ada = offer(CloudKind::Vast, name, 16, 0.21);
            assert_eq!(unfit_reason(&ada, &small, &[]), None, "{name}");
            assert_eq!(
                unfit_reason(&ada, &need(), &[]),
                Some("too little GPU memory")
            );
        }
        for name in [
            "RTX 2060 SUPER",
            "RTX 2080 Ti",
            "RTX 2000",
            "RTX 2000 Ada Laptop GPU",
        ] {
            assert_eq!(gpu_name_reason(name, &[]), Some("unfit GPU"), "{name}");
        }
    }

    #[test]
    fn model_allow_list_matches_loosely() {
        let card = offer(CloudKind::Runpod, "RTX 4090", 24, 0.5);
        assert_eq!(unfit_reason(&card, &need(), &["rtx4090".to_string()]), None);
        assert_eq!(
            unfit_reason(&card, &need(), &["A100".to_string()]),
            Some("not a requested GPU model")
        );
    }

    #[test]
    fn ranks_by_effective_price_and_skips_cooldowns() {
        let cheap_salad = offer(CloudKind::Salad, "RTX 4090", 24, 0.30);
        let runpod = offer(CloudKind::Runpod, "RTX 4090", 24, 0.40);
        let cooling = offer(CloudKind::Vast, "RTX 4090", 24, 0.10);
        let cooling_id = cooling.id.clone();
        let ranked = rank(
            vec![cheap_salad, runpod, cooling],
            &need(),
            &[],
            &|candidate| candidate.id == cooling_id,
        );
        assert_eq!(
            ranked.iter().map(|o| o.cloud).collect::<Vec<_>>(),
            vec![CloudKind::Salad, CloudKind::Runpod]
        );
    }

    #[test]
    fn fixed_fee_counts_toward_the_ranking() {
        let mut clore = offer(CloudKind::Clore, "RTX 4090", 24, 0.30);
        clore.fixed_usd = 0.10;
        clore.trust = Some("secure".to_string());
        let plain = offer(CloudKind::Runpod, "RTX 4090", 24, 0.35);
        let ranked = rank(vec![clore, plain], &need(), &[], &|_| false);
        assert_eq!(ranked[0].cloud, CloudKind::Runpod);
    }
}
