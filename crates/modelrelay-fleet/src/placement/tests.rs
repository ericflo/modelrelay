use super::*;
use crate::cloud::mock::MockCloud;
use serde_json::json;

impl StartupHistory {
    fn peer(&self, offers: &VecDeque<Offer>, aside: &[CloudKind], explore: bool) -> usize {
        self.choice(offers, aside, explore, None).0
    }
}

const NOW: u64 = WEEK + 10_000;

fn offer(cloud: CloudKind, id: &str, vram: u32) -> Offer {
    MockCloud::new(cloud).offer(id, &format!("GPU-{vram}"), vram, 0.3)
}

fn boot(offer: &Offer, ago: u64, seconds: u64) -> InstanceRecord {
    serde_json::from_value(json!({
        "id": "i", "owner": "a", "model_id":"m", "runtime":"vllm",
        "fingerprint":"f", "name":"machine", "token_hash":"h", "state":"terminated",
        "created_at": NOW - ago, "rented_at": NOW - ago + 10,
        "rent_requested_at": NOW - ago, "contact_at": NOW - ago + 12, "ready_at": NOW - ago + seconds,
        "offer_key": offer.cooldown_key(), "gpu": offer.gpu, "vram_gb": offer.vram_gb,
        "image_request": profile("f").image_request, "gpu_count": 1,
        "cloud": offer.cloud, "offer_tier": offer.trust
    }))
    .unwrap()
}

fn profile(fingerprint: &str) -> StartupProfile<'_> {
    StartupProfile {
        fingerprint,
        runtime: RuntimeKind::Vllm,
        image_request: ImageRequest {
            image: "test/vllm:1".into(),
            min_cpu_cores: 4,
            min_ram_gb: 16,
            disk_gb: 80,
        },
        gpu_count: 1,
        min_driver_cuda: None,
    }
}

fn read(records: &[InstanceRecord]) -> StartupHistory {
    StartupHistory::read(
        records.iter(),
        &("a".into(), "m".into()),
        &profile("f"),
        NOW,
        Some(600),
    )
}

#[test]
fn an_untried_host_can_win_on_download_speed_within_the_selected_quote_and_hardware() {
    for cloud in [CloudKind::Vast, CloudKind::Clore, CloudKind::Lium] {
        let mut slower = offer(cloud, "a", 16);
        slower.download_mbps = Some(500);
        let mut faster = offer(cloud, "b", 16);
        faster.download_mbps = Some(1000);
        let choices = |a: &Offer, b: &Offer| VecDeque::from([a.clone(), b.clone()]);
        let eligible = choices(&slower, &faster);
        for explore in [false, true] {
            assert_eq!(
                read(&[]).choice(&eligible, &[], explore, None),
                (1, "reported_host_download")
            );
            let measured = read(&[boot(&faster, 900, 80)]);
            assert_eq!(measured.peer(&eligible, &[], explore), 0);
            let mut rotate = eligible.clone();
            rotate.push_back(offer(CloudKind::Runpod, "elsewhere", 16));
            assert_eq!(measured.peer(&rotate, &[], explore), 2);
        }
        for rate in [None, Some(0), Some(999)] {
            let mut candidate = faster.clone();
            candidate.download_mbps = rate;
            assert_eq!(read(&[]).peer(&choices(&slower, &candidate), &[], false), 0);
        }
        for field in [
            "price", "fee", "gpu", "count", "vram", "tier", "host", "cloud",
        ] {
            let mut candidate = faster.clone();
            match field {
                "price" => candidate.hourly_usd += 0.01,
                "fee" => candidate.fixed_usd += 0.01,
                "gpu" => candidate.gpu = "another GPU".into(),
                "count" => candidate.gpu_count += 1,
                "vram" => candidate.vram_gb += 8,
                "tier" => candidate.trust = Some("another tier".into()),
                "host" => candidate.host = None,
                "cloud" => candidate.cloud = CloudKind::Runpod,
                _ => unreachable!(),
            }
            assert_eq!(
                read(&[]).peer(&choices(&slower, &candidate), &[], false),
                0,
                "{field}"
            );
        }
        slower.download_mbps = None;
        assert_eq!(read(&[]).peer(&choices(&slower, &faster), &[], false), 0);
    }
}

#[test]
fn placement_balances_providers_and_right_sizes_inside_the_price_ceiling() {
    let a = offer(CloudKind::Vast, "large", 48);
    let b = offer(CloudKind::Runpod, "small", 16);
    let c = offer(CloudKind::Clore, "other", 16);
    let mut hourly = offer(CloudKind::Lium, "more-per-hour", 8);
    hourly.hourly_usd += 0.001;
    let mut fee = offer(CloudKind::Lium, "more-up-front", 8);
    fee.fixed_usd += 0.001;
    let offers = VecDeque::from([a, hourly, fee, b.clone(), c]);
    for explore in [true, false] {
        assert_eq!(read(&[]).peer(&offers, &[], explore), 3);
        let history = read(&[boot(&b, 1200, 80)]);
        assert_eq!(history.peer(&offers, &[], explore), 4);
        assert_ne!(history.peer(&offers, &[CloudKind::Clore], explore), 4);
    }
}

#[test]
fn comparable_boots_can_win_on_speed_and_exploration_returns_to_other_providers() {
    let a = offer(CloudKind::Vast, "smaller", 16);
    let b = offer(CloudKind::Runpod, "larger", 48);
    let offers = VecDeque::from([a.clone(), b.clone()]);
    let mut records = vec![];
    for ago in [8000, 6000, 4000] {
        records.push(boot(&a, ago, 210));
        records.push(boot(&b, ago - 1000, 70));
    }
    // An outlier, and a new listing for the same card on a different host.
    records.push(boot(&b, 2000, 600));
    let mut relisted = offers.clone();
    relisted[1].host = Some("new".into());
    let history = read(&records);
    assert_eq!(history.peer(&relisted, &[], false), 1);
    assert_eq!(
        history.peer(&offers, &[], true),
        1,
        "fresh evidence of a slow start"
    );
    let older = StartupHistory::read(
        records.iter(),
        &("a".into(), "m".into()),
        &profile("f"),
        NOW + DAY,
        Some(600),
    );
    assert_eq!(older.peer(&offers, &[], true), 0, "recheck older timings");
    for record in &mut records {
        record.ready_at = record.rent_requested_at.map(|at| at + 73);
    }
    // Timings within the noise margin let the smaller GPU serve.
    assert_eq!(read(&records).peer(&offers, &[], false), 0);
}

#[test]
fn repeated_launches_learn_the_fast_card_while_sampling_other_clouds_at_the_same_cost() {
    let mut premium = offer(CloudKind::Lium, "premium", 48);
    premium.hourly_usd += 0.01;
    let offers = VecDeque::from([
        offer(CloudKind::Vast, "large", 48),
        offer(CloudKind::Runpod, "small", 16),
        offer(CloudKind::Clore, "middle", 24),
        premium,
    ]);
    let boot_secs = [300, 180, 60];
    let mut history = vec![];
    let mut recent = [0; 3];
    for step in 0..100 {
        let now = NOW + step * 3600;
        let learned = StartupHistory::read(
            history.iter(),
            &("a".into(), "m".into()),
            &profile("f"),
            now,
            Some(600),
        );
        let selected = learned.peer(&offers, &[], step % 5 == 4);
        assert!(selected < boot_secs.len(), "a premium was selected");
        let mut record = boot(&offers[selected], 1000, boot_secs[selected]);
        record.rent_requested_at = Some(now);
        record.rented_at = Some(now + 10);
        record.contact_at = Some(now + 12);
        record.ready_at = Some(now + boot_secs[selected]);
        history.push(record);
        if step >= 60 {
            recent[selected] += 1;
        }
    }
    assert!(recent.iter().all(|count| *count > 0), "{recent:?}");
    assert!(recent[2] >= 32, "{recent:?}");
}

#[test]
fn relisted_cards_keep_separate_histories_for_vllm_sglang_and_service_tier() {
    use modelrelay_protocol::fleet_api::VirtualModelSpec;

    let fingerprint = |runtime| {
        let spec: VirtualModelSpec = serde_json::from_value(json!({
            "model_id": "m", "type": runtime, "source": "org/model"
        }))
        .unwrap();
        crate::runtime::fingerprint(&spec)
    };
    let vllm = fingerprint("vllm");
    let sglang = fingerprint("sglang");
    let mut community = offer(CloudKind::Runpod, "community", 24);
    community.trust = Some("community".into());
    let mut secure = offer(CloudKind::Runpod, "secure", 24);
    secure.trust = Some("secure".into());
    let mut records = vec![];
    for ago in [7000, 6000, 5000, 4000, 3000] {
        for (runtime, config, a, b) in [
            (RuntimeKind::Vllm, &vllm, 80, 220),
            (RuntimeKind::Sglang, &sglang, 300, 95),
        ] {
            for (offer, secs) in [(&community, a), (&secure, b)] {
                let mut r = boot(offer, ago, secs);
                r.fingerprint.clone_from(config);
                r.runtime = runtime;
                records.push(r);
            }
        }
    }
    community.host = Some("new-community".into());
    secure.host = Some("new-secure".into());
    let quotes = VecDeque::from([community, secure]);
    let key = ("a".into(), "m".into());
    for (runtime, fingerprint, expected) in [
        (RuntimeKind::Vllm, &vllm, 0),
        (RuntimeKind::Sglang, &sglang, 1),
    ] {
        let config = StartupProfile {
            runtime,
            ..profile(fingerprint)
        };
        let history = StartupHistory::read(records.iter(), &key, &config, NOW, Some(600));
        assert_eq!(history.peer(&quotes, &[], false), expected);
    }
}

#[test]
fn a_relisted_host_uses_only_boots_on_comparable_hardware_to_price_a_premium() {
    let cheap = offer(CloudKind::Vast, "machine", 24);
    let sibling = offer(CloudKind::Vast, "other-machine", 24);
    let mut premium = offer(CloudKind::Runpod, "premium", 48);
    premium.hourly_usd += 0.02;
    let quotes = VecDeque::from([cheap.clone(), premium.clone()]);
    for field in ["gpu", "vram", "tier", "missing tier"] {
        let mut previous = cheap.clone();
        match field {
            "gpu" => previous.gpu = "different GPU".into(),
            "vram" => previous.vram_gb = 48,
            "tier" => previous.trust = Some("datacenter".into()),
            "missing tier" => previous.trust = None,
            _ => unreachable!(),
        }
        let rows: Vec<_> = [900, 1800, 2700, 3600, 2 * DAY, 3 * DAY]
            .into_iter()
            .flat_map(|ago| {
                [(&previous, 620), (&sibling, 75), (&premium, 90)].map(|(o, secs)| {
                    let mut r = boot(o, ago, secs);
                    r.ended_at = r.ready_at.map(|t| t + 600);
                    r
                })
            })
            .collect();
        let history = read(&rows);
        let mut relisted = previous.clone();
        relisted.id = "new-ask".into();
        assert_eq!(history.prediction(0, &relisted).ready_secs, 620, "{field}");
        assert_eq!(history.prediction(0, &cheap).ready_secs, 75, "{field}");
        for explore in [false, true] {
            assert_eq!(history.peer(&quotes, &[], explore), 0, "{field}");
        }
    }
}

#[test]
fn timing_samples_expire_and_are_private_to_this_model_configuration() {
    let a = offer(CloudKind::Vast, "a", 16);
    let valid = boot(&a, 1000, 50);
    let mut legacy = valid.clone();
    legacy.rent_requested_at = None;
    let mut other_owner = valid.clone();
    other_owner.owner = "other".into();
    let mut other_model = valid.clone();
    other_model.model_id = "other".into();
    let mut changed = valid.clone();
    changed.fingerprint = "old".into();
    let mut incomplete = valid.clone();
    incomplete.ready_at = None;
    let mut skew = valid.clone();
    skew.ready_at = Some(1);
    let history = read(&[
        boot(&a, WEEK + 100, 500),
        valid,
        legacy,
        other_owner,
        other_model,
        changed,
        incomplete,
        skew,
    ]);
    assert_eq!(history.all.timings.seconds, [40, 50]);
    assert_eq!(history.all.median(), None);
}

#[test]
fn changed_launch_requirements_cannot_fund_a_premium_or_predict_a_deadline() {
    let cheap = offer(CloudKind::Vast, "cheap", 24);
    let mut premium = offer(CloudKind::Runpod, "premium", 48);
    premium.hourly_usd += 0.01;
    let quotes = VecDeque::from([cheap.clone(), premium.clone()]);
    let rows: Vec<_> = (0..5)
        .flat_map(|n| {
            [
                boot(&cheap, 8000 + 600 * n, 600),
                boot(&premium, 7000 + 600 * n, 70),
            ]
        })
        .collect();
    let same = read(&rows);
    assert!(same.has_deadline_history());
    assert_eq!(
        same.choice(&quotes, &[], false, Some(120)),
        (1, "observed_startup_savings")
    );
    for changed in [
        "runtime", "count", "image", "cpu", "ram", "disk", "driver", "legacy",
    ] {
        let mut previous = rows.clone();
        for row in &mut previous {
            let resources = row.image_request.as_mut().unwrap();
            match changed {
                "runtime" => row.runtime = RuntimeKind::Sglang,
                "count" => row.gpu_count = 2,
                "image" => resources.image = "test/vllm:older".into(),
                "cpu" => resources.min_cpu_cores = 8,
                "ram" => resources.min_ram_gb = 64,
                "disk" => resources.disk_gb = 160,
                "driver" => row.min_driver_cuda = Some(12),
                "legacy" => row.image_request = None,
                _ => unreachable!(),
            }
            row.ended_at = row.ready_at.map(|ready| ready + 5000);
        }
        let history = read(&previous);
        assert!(!history.has_deadline_history(), "{changed}");
        assert_eq!(history.all.timings.bounds.len(), 0, "{changed}");
        assert_eq!(history.clouds.len(), 2, "usage still counts for {changed}");
        assert_eq!(history.service_secs, Some(5000), "{changed}");
        for explore in [true, false] {
            assert_eq!(
                history.choice(&quotes, &[], explore, Some(120)).0,
                0,
                "{changed}"
            );
        }
    }
}

#[test]
fn equivalent_runpod_allocations_keep_their_startup_history() {
    let machine = offer(CloudKind::Runpod, "community", 24);
    let mut current = profile("f");
    current.gpu_count = 2;
    current.min_driver_cuda = Some(13);
    current.image_request.min_cpu_cores = 8;
    current.image_request.min_ram_gb = 18;
    current.image_request.disk_gb = 20;
    let mut row = boot(&machine, 1000, 60);
    row.gpu_count = 2;
    row.min_driver_cuda = Some(13);
    let earlier = row.image_request.as_mut().unwrap();
    earlier.min_cpu_cores = 7;
    earlier.min_ram_gb = 17;
    earlier.disk_gb = 15;
    let history = |r: &InstanceRecord| {
        StartupHistory::read(
            std::iter::once(r),
            &("a".into(), "m".into()),
            &current,
            NOW,
            Some(600),
        )
    };
    assert_eq!(history(&row).all.timings.seconds, [60]);
    row.min_driver_cuda = None;
    assert_eq!(history(&row).all.timings.seconds.len(), 0);
    row.image_request = Some(current.image_request.clone());
    for cloud in [CloudKind::Clore, CloudKind::Lium] {
        row.cloud = Some(cloud);
        row.min_driver_cuda = None;
        assert_eq!(history(&row).all.timings.seconds.len(), 0);
        row.min_driver_cuda = Some(13);
        assert_eq!(history(&row).all.timings.seconds, [60]);
    }
    row.cloud = Some(CloudKind::Salad);
    row.min_driver_cuda = None;
    assert_eq!(
        history(&row).all.timings.seconds,
        [60],
        "Salad uses the same host request after the model learns a driver minimum"
    );
}

#[test]
fn recovered_cheap_host_displaces_a_premium_at_the_same_model_settings() {
    let cheap = offer(CloudKind::Vast, "cheap", 24);
    let mut premium = offer(CloudKind::Runpod, "premium", 48);
    premium.hourly_usd += 0.02;
    let quotes = VecDeque::from([cheap.clone(), premium.clone()]);
    let ended = |offer: &Offer, ago, seconds| {
        let mut row = boot(offer, ago, seconds);
        row.ended_at = row.ready_at.map(|at| at + 600);
        row
    };
    let mut rows: Vec<_> = (0..24)
        .flat_map(|n| {
            let ago = 2 * DAY + n * 900;
            [ended(&cheap, ago, 600), ended(&premium, ago, 65)]
        })
        .collect();
    for n in 1..=4 {
        rows.extend([ended(&cheap, n * 900, 75), ended(&premium, n * 900, 280)]);
    }
    let mut pending = boot(&cheap, 120, 70);
    pending.ready_at = None;
    rows.push(pending);
    assert_eq!(
        read(&rows).choice(&quotes, &[], false, None),
        (1, "observed_startup_savings"),
        "with four outcomes the week's evidence still applies"
    );
    // rented_at is ten seconds after the request. The exact day boundary counts.
    rows.extend([ended(&cheap, DAY + 10, 75), ended(&premium, DAY + 10, 280)]);
    for _ in 0..2 {
        let history = read(&rows);
        for explore in [true, false] {
            assert_eq!(history.peer(&quotes, &[], explore), 0);
        }
        let estimate = history.prediction(0, &cheap);
        assert_eq!(estimate.ready_secs, 75);
        assert_eq!(estimate.evidence.unwrap().billed_bounds, [63; 5]);
        assert_eq!(history.prediction(1, &premium).ready_secs, 280);
        rows.reverse(); // Rental IDs do not imply time order.
    }
}

#[test]
fn stable_boots_pool_the_week_until_the_paid_portion_changes() {
    let machine = offer(CloudKind::Salad, "pooled", 24);
    let mut rows = vec![boot(&machine, 2 * DAY, 200); 16];
    for n in 0..5 {
        rows.push(boot(&machine, 1000 + n * 600, 201 + n));
    }
    let samples = |rows: &[InstanceRecord]| {
        let history = read(rows);
        history
            .prediction(0, &machine)
            .evidence
            .unwrap()
            .billed_bounds
            .clone()
    };
    assert_eq!(samples(&rows).len(), 21);
    // Queue time grows while total time to readiness stays steady.
    for row in &mut rows[16..] {
        row.contact_at = row.ready_at.map(|at| at - 3);
    }
    assert_eq!(samples(&rows), [3; 5]);
}

#[test]
fn recent_censored_boots_follow_the_card_while_sparse_hosts_keep_the_week() {
    let old = offer(CloudKind::Vast, "old-host", 24);
    let new = offer(CloudKind::Vast, "new-host", 24);
    let mut rows = vec![boot(&old, 2 * DAY, 60); 12];
    for n in 0..5 {
        let host = offer(CloudKind::Vast, &format!("host-{n}"), 24);
        let mut r = boot(&host, 900 + n * 500, 400);
        r.ending_at = r.ready_at.take();
        r.failed = n < 3;
        if !r.failed {
            r.end_reason = Some("another machine was ready first".into());
        }
        rows.push(r);
    }
    let history = read(&rows);
    let card = history.prediction(0, &new);
    let evidence = card.evidence.unwrap();
    assert!(card.frequently_failed);
    assert_eq!(evidence.timings.upper_quartile(), None);
    assert_eq!(evidence.timings.bounds, [400; 5]);
    assert_eq!(evidence.failures, 3);
    assert_eq!(history.prediction(1, &old).ready_secs, 60);
}

#[test]
fn a_higher_rate_has_to_pay_for_itself_through_the_serving_window() {
    let cheap = offer(CloudKind::Vast, "low", 16);
    let mut fast = offer(CloudKind::Salad, "fast", 16);
    fast.hourly_usd = 0.306;
    let quotes = VecDeque::from([cheap.clone(), fast.clone()]);
    let mut records = vec![];
    for ago in [3500, 3000, 2500, 2000, 1500] {
        let a = boot(&cheap, ago, 520);
        let b = boot(&fast, ago, 65);
        records.extend([a, b]);
    }
    let key = ("a".into(), "m".into());
    let winner = |floor| {
        StartupHistory::read(records.iter(), &key, &profile("f"), NOW, floor).peer(
            &quotes,
            &[],
            false,
        )
    };
    assert_eq!(winner(Some(600)), 1);
    assert_eq!(winner(Some(DAY)), 0);
    assert_eq!(
        winner(None),
        0,
        "a continuously rented model keeps the lower rate"
    );
    let mut long = boot(&cheap, DAY + 3600, 60);
    long.ended_at = Some(NOW - 1200);
    records.push(long);
    assert_eq!(
        read(&records).peer(&quotes, &[], false),
        0,
        "recent long-lived use counts"
    );
}

#[test]
fn ordinary_fast_boots_keep_the_cheaper_rate_on_every_exploration_turn() {
    let mut quotes = VecDeque::from([
        offer(CloudKind::Clore, "cheap", 16),
        offer(CloudKind::Vast, "peer", 16),
        offer(CloudKind::Runpod, "secure", 48),
    ]);
    quotes[1].hourly_usd += 0.001;
    quotes[2].hourly_usd += 0.01;
    let key = ("a".into(), "m".into());
    let mut records = vec![];
    for step in 0..120 {
        let now = NOW + step * 3600;
        let history = StartupHistory::read(records.iter(), &key, &profile("f"), now, Some(600));
        assert_eq!(history.peer(&quotes, &[], true), 0);
        let mut record = boot(&quotes[0], 1000, 60);
        record.rent_requested_at = Some(now);
        record.rented_at = Some(now + 2);
        record.contact_at = Some(now + 10);
        record.ready_at = Some(now + 50 + step % 20);
        record.ended_at = Some(now + 660);
        records.push(record);
    }
}

#[test]
fn a_proven_faster_card_can_repay_a_wider_price_gap_or_an_entry_fee() {
    let cheap = offer(CloudKind::Vast, "cheap", 16);
    let mut other = offer(CloudKind::Runpod, "other", 24);
    let records = vec![boot(&cheap, 3500, 1400); 5];
    for (hourly, fee) in [(0.36, 0.0), (0.29, 0.04)] {
        other.hourly_usd = hourly;
        other.fixed_usd = fee;
        let quotes = VecDeque::from([cheap.clone(), other.clone()]);
        assert_eq!(read(&records).peer(&quotes, &[], true), 0);
        let mut trained = records.clone();
        trained.extend(vec![boot(&other, 2300, 100); 5]);
        assert_eq!(
            read(&trained).choice(&quotes, &[], false, None),
            (1, "observed_startup_savings")
        );
    }
    // Even a cheap hourly rate cannot amortize this fee on a short rental.
    other.hourly_usd = 0.01;
    other.fixed_usd = 0.30;
    let mut trained = records;
    trained.extend(vec![boot(&other, 2300, 100); 5]);
    assert_eq!(
        read(&trained).peer(&VecDeque::from([cheap, other]), &[], false),
        0
    );
}

#[test]
fn time_before_rental_confirmation_or_container_contact_cannot_finance_a_rate_increase() {
    let cheap = offer(CloudKind::Vast, "cheap", 16);
    let mut fast = offer(CloudKind::Salad, "fast", 16);
    fast.hourly_usd += 0.003;
    let offers = VecDeque::from([cheap.clone(), fast.clone()]);
    let mut records = vec![];
    for ago in [5000, 4000, 3000, 2000, 1000] {
        let mut delayed = boot(&cheap, ago, 520);
        delayed.rented_at = delayed.ready_at.map(|at| at - 1);
        records.push(delayed);
    }
    assert_eq!(read(&records).peer(&offers, &[], true), 0);
    records.extend(vec![boot(&fast, 1200, 65); 5]);
    assert_eq!(read(&records).peer(&offers, &[], false), 0);
    for record in &mut records[..5] {
        record.rented_at = record.rent_requested_at;
        record.contact_at = record.ready_at.map(|at| at - 1);
    }
    assert_eq!(read(&records).peer(&offers, &[], false), 0);
    for record in &mut records[..5] {
        record.contact_at = None;
    }
    assert_eq!(read(&records).peer(&offers, &[], false), 0);
}

#[test]
fn five_fast_failures_do_not_look_like_five_fast_boots() {
    let broken = offer(CloudKind::Vast, "broken", 16);
    let working = offer(CloudKind::Lium, "working", 24);
    let quotes = VecDeque::from([broken.clone(), working.clone()]);
    let mut records = vec![];
    for ago in [6000, 5000, 4000, 3000, 2000] {
        let mut failure = boot(&broken, ago, 12);
        failure.ending_at = failure.ready_at.take();
        failure.failed = true;
        records.extend([failure, boot(&working, ago, 95)]);
    }
    let history = read(&records);
    assert_eq!(history.prediction(0, &broken).ready_secs, 107);
    for explore in [false, true] {
        assert_eq!(history.peer(&quotes, &[], explore), 1);
    }
    // An immediate failure falls inside the five-second timing margin.
    for failure in records.iter_mut().filter(|r| r.failed) {
        failure.rented_at = failure.rent_requested_at;
        failure.contact_at = None;
        failure.ending_at = failure.rent_requested_at.map(|at| at + 1);
    }
    let history = read(&records);
    for explore in [false, true] {
        assert_eq!(history.peer(&quotes, &[], explore), 1);
    }
}

#[test]
fn two_immediate_failures_pause_trials_of_a_higher_quote() {
    let cheap = offer(CloudKind::Vast, "cheap", 16);
    let mut trial = offer(CloudKind::Runpod, "trial", 16);
    trial.hourly_usd += 0.001;
    let offers = VecDeque::from([cheap.clone(), trial.clone()]);
    let mut records = vec![boot(&cheap, 2500, 620); 5];
    assert_eq!(read(&records).peer(&offers, &[], true), 1);
    for ago in [1900, 1700] {
        let mut r = boot(&trial, ago, 15);
        r.failed = true;
        r.ending_at = r.ready_at.take();
        records.push(r);
    }
    assert_eq!(read(&records).peer(&offers, &[], true), 0);
}

#[test]
fn early_infrastructure_failures_miss_the_queue_deadline_but_cancellations_are_uncertain() {
    let small = offer(CloudKind::Vast, "small", 16);
    let steady = offer(CloudKind::Runpod, "steady", 24);
    let quotes = VecDeque::from([small.clone(), steady.clone()]);
    let mut rows = Vec::new();
    for i in 0..20 {
        let ago = 5000 + i * 300;
        let mut r = boot(
            &small,
            ago,
            match i {
                0..8 => 35,
                8..14 => 20,
                _ => 116,
            },
        );
        if (8..14).contains(&i) {
            r.failed = true;
            r.ending_at = r.ready_at.take();
        }
        rows.extend([r, boot(&steady, ago, 100)]);
    }
    let choose = |rows: &[InstanceRecord], offers: &VecDeque<Offer>, deadline| {
        read(rows).choice(offers, &[], false, deadline)
    };
    assert_eq!(choose(&rows, &quotes, None).0, 0);
    assert_eq!(
        choose(&rows, &quotes, Some(110)),
        (1, "observed_deadline_readiness")
    );
    assert_eq!(choose(&rows, &quotes, Some(100)).0, 0);
    assert_eq!(choose(&rows, &quotes, Some(120)).0, 0);
    for fee in [false, true] {
        let mut more = quotes.clone();
        if fee {
            more[1].fixed_usd += 0.01;
        } else {
            more[1].hourly_usd += 0.01;
        }
        assert_eq!(choose(&rows, &more, Some(110)).0, 0);
    }
    for reason in ["no longer needed", "another machine was ready first"] {
        let mut cancelled = rows.clone();
        for r in cancelled.iter_mut().filter(|r| r.failed) {
            r.failed = false;
            r.end_reason = Some(reason.into());
        }
        assert_eq!(choose(&cancelled, &quotes, Some(110)).0, 0);
    }
    for reason in [
        crate::planner::BOOT_TIMEOUT,
        crate::planner::NO_FIRST_CONTACT,
        crate::planner::LOST_BOOT_REPORTS,
    ] {
        let mut timed_out = rows.clone();
        for r in timed_out.iter_mut().filter(|r| r.failed) {
            r.end_reason = Some(reason.into());
        }
        assert_eq!(choose(&timed_out, &quotes, Some(110)).0, 0);
    }
    // A hardware failure after readiness cannot undo an on-time boot.
    for r in rows.iter_mut().filter(|r| r.ready_at.is_some()) {
        r.failed = true;
        r.ending_at = r.ready_at.map(|at| at + 600);
    }
    assert_eq!(choose(&rows, &quotes, Some(110)).0, 1);
}

#[test]
fn waiting_request_breaks_equal_quote_ties_with_recent_deadline_outcomes() {
    let small = offer(CloudKind::Vast, "small", 16);
    let reliable = offer(CloudKind::Clore, "peer", 24);
    let quotes = VecDeque::from([small.clone(), reliable.clone()]);
    let rows: Vec<_> = (0..8)
        .flat_map(|n| {
            [
                boot(&small, 4000 + n * 1000, 910),
                boot(&reliable, 4000 + n * 1000, 865),
            ]
        })
        .collect();
    let pick = |rows: &[InstanceRecord], quotes: &VecDeque<Offer>, remaining| {
        read(rows).choice(quotes, &[], false, remaining)
    };
    assert_eq!(
        pick(&rows, &quotes, Some(900)),
        (1, "observed_deadline_readiness")
    );
    for remaining in [None, Some(800), Some(1200)] {
        assert_eq!(pick(&rows, &quotes, remaining).0, 0);
    }
    assert_eq!(read(&rows).choice(&quotes, &[], true, Some(900)).0, 0);
    let mut overlap = rows.clone();
    for [small, reliable] in overlap.as_chunks_mut::<2>().0.iter_mut().take(3) {
        small.ready_at = Some(small.created_at + 880);
        reliable.ready_at = Some(reliable.created_at + 910);
    }
    assert_eq!(pick(&overlap, &quotes, Some(900)).0, 0);
    for fee in [false, true] {
        let mut priced = quotes.clone();
        if fee {
            priced[1].fixed_usd += 0.01;
        } else {
            priced[1].hourly_usd += 0.01;
        }
        assert_eq!(pick(&rows, &priced, Some(900)).0, 0);
    }

    // Even with post-contact progress, a boot reclaimed when demand vanished
    // only proves how long it had yet to serve at cancellation.
    let mut interrupted = rows.clone();
    for r in interrupted.iter_mut().step_by(2) {
        r.ending_at = r.ready_at.take();
        r.end_reason = Some("no longer needed".into());
    }
    assert_eq!(pick(&interrupted, &quotes, Some(900)).0, 1);
    for r in interrupted.iter_mut().step_by(2) {
        r.ending_at = Some(r.created_at + 880);
        r.ended_at = Some(r.created_at + 930);
    }
    assert_eq!(pick(&interrupted, &quotes, Some(900)).0, 0);
    let mut uncertain = rows.clone();
    for r in uncertain.iter_mut().skip(1).step_by(2).take(5) {
        r.ending_at = Some(r.created_at + 200);
        r.ready_at = None;
        r.end_reason = Some("another machine was ready first".into());
    }
    assert_ne!(
        pick(&uncertain, &quotes, Some(900)).1,
        "observed_deadline_readiness"
    );
    let mut stale = rows;
    for r in &mut stale {
        r.rented_at = r.rented_at.map(|at| at - DAY);
        r.rent_requested_at = r.rent_requested_at.map(|at| at - DAY);
        r.ready_at = r.ready_at.map(|at| at - DAY);
    }
    assert_eq!(pick(&stale, &quotes, Some(900)).0, 0);
}

#[test]
fn replay_placement_with_queue_deadlines_and_a_recovering_provider() {
    let market = VecDeque::from([
        offer(CloudKind::Vast, "v", 16),
        offer(CloudKind::Lium, "l", 24),
        offer(CloudKind::Runpod, "r", 24),
    ]);
    let key = ("a".into(), "m".into());
    for runtime in [RuntimeKind::Vllm, RuntimeKind::Sglang] {
        let config = StartupProfile {
            runtime,
            ..profile("f")
        };
        let (wait, slow, recovered, alternatives, spread) = match runtime {
            RuntimeKind::Vllm => (900, 915, 844, [865, 870], 13),
            _ => (300, 302, 278, [285, 289], 7),
        };
        let mut results = Vec::new();
        for use_deadline in [false, true] {
            let mut rows = Vec::new();
            let (mut misses, mut seconds, mut shares) = (0, 0, [0; 3]);
            for n in 0..192u64 {
                let now = NOW + 1800 * n;
                let history = StartupHistory::read(rows.iter(), &key, &config, now, Some(600));
                let (i, _) = history.choice(&market, &[], n % 5 == 1, use_deadline.then_some(wait));
                let sample = match i {
                    0 if n < 128 => slow,
                    0 => recovered,
                    _ => alternatives[i - 1],
                } + (5 * n + i as u64 * 3) % spread;
                misses += u32::from(sample >= wait);
                seconds += sample;
                shares[i] += 1;
                let mut r = boot(&market[i], 2000, sample);
                r.runtime = runtime;
                r.created_at = now;
                r.rent_requested_at = Some(now);
                r.rented_at = Some(now + 2);
                r.contact_at = Some(now + 50);
                r.ready_at = Some(now + sample);
                r.ended_at = Some(now + sample + 600);
                rows.push(r);
            }
            eprintln!(
                "{runtime:?} deadline={use_deadline} misses={misses}/192 total startup seconds={seconds} rentals={shares:?}"
            );
            results.push((misses, seconds, shares));
        }
        assert!(results[1].0 < results[0].0);
        assert!(results[1].1 < results[0].1);
        assert!(results[1].2.iter().all(|&count| count >= 5));
    }
}

// Independent cold requests. Only the outcomes of rented machines enter history.
// The small GPU sometimes fails before its deadline, requiring a second rental.
fn replay_early_failures(runtime: RuntimeKind, use_deadline: bool) -> (usize, u64, [usize; 3]) {
    let machines = [
        offer(CloudKind::Vast, "small", 16),
        offer(CloudKind::Runpod, "steady", 24),
        offer(CloudKind::Lium, "steady", 24),
    ];
    let scale = if runtime == RuntimeKind::Vllm { 1 } else { 2 };
    let config = StartupProfile {
        runtime,
        ..profile("f")
    };
    let key = ("a".into(), "m".into());
    let mut rows = Vec::new();
    let mut rents = [0; 3];
    let record = |rows: &mut Vec<InstanceRecord>, i: usize, at, seq: usize| {
        // The 20 observations include a long-tail stall and six terminal failures.
        let slot = seq * 7 % 20;
        let (seconds, failed) = match (i, slot) {
            (0, 0..8) => (35, false),
            (0, 8..14) => (20, true),
            (0, 19) => (900, false),
            (0, _) => (116, false),
            _ => (100, false),
        };
        let secs = seconds * scale;
        let mut row = boot(&machines[i], 3000, secs);
        row.runtime = runtime;
        row.created_at = at;
        row.rent_requested_at = Some(at);
        row.rented_at = Some(at);
        row.contact_at = Some(at + 2);
        row.ready_at = (!failed).then_some(at + secs);
        row.ending_at = Some(at + secs + if failed { 0 } else { 600 });
        row.ended_at = row.ending_at;
        row.failed = failed;
        rows.push(row);
        (secs, failed)
    };
    for seq in 0..20 {
        let at = NOW - (21 - seq as u64) * 1800;
        for i in 0..3 {
            record(&mut rows, i, at, seq);
        }
    }
    let (mut on_time, mut startup_secs) = (0, 0);
    for n in 0..160 {
        let at = NOW + n * 3000;
        // Supply alternates between two reliable peers at the same price.
        let peer = if n % 2 == 0 { 1 } else { 2 };
        let offers = VecDeque::from([machines[0].clone(), machines[peer].clone()]);
        let history = StartupHistory::read(rows.iter(), &key, &config, at, Some(600));
        let budget = 110 * scale;
        let (picked, _) = history.choice(&offers, &[], n % 5 == 4, use_deadline.then_some(budget));
        let i = if picked == 0 { 0 } else { peer };
        let (mut secs, failed) = record(&mut rows, i, at, rents[i]);
        rents[i] += 1;
        if failed {
            secs += record(&mut rows, peer, at + secs, rents[peer]).0;
            rents[peer] += 1;
        }
        on_time += usize::from(secs < budget);
        startup_secs += secs;
    }
    (on_time, startup_secs, rents)
}

#[test]
fn deadline_placement_accounts_for_replacement_rentals_after_early_failures() {
    let replays = [RuntimeKind::Vllm, RuntimeKind::Sglang].map(|runtime| {
        let ordinary = replay_early_failures(runtime, false);
        let deadline = replay_early_failures(runtime, true);
        eprintln!("{runtime:?} (on-time/160, startup GPU-seconds, rentals) ordinary={ordinary:?} deadline={deadline:?}");
        (ordinary, deadline)
    });
    for (ordinary, deadline) in replays {
        assert!(deadline.0 > ordinary.0);
        assert!(deadline.1 < ordinary.1);
        assert!(deadline.2.iter().all(|&n| n > 0));
    }
}

#[test]
fn a_failed_boot_or_a_lost_race_is_only_a_lower_bound() {
    let a = offer(CloudKind::Vast, "small", 16);
    let mut records = vec![boot(&a, 6000, 100); 4];
    let mut lost = boot(&a, 3000, 100);
    lost.ready_at = None;
    lost.end_reason = Some("another machine was ready first".into());
    lost.ending_at = Some(NOW - 2400);
    records.push(lost.clone());
    let history = read(&records);
    assert_eq!(history.all.timings.bounds, [100, 100, 100, 100, 600]);
    assert_eq!(history.all.timings.upper_quartile(), Some(100));
    lost.end_reason = None;
    lost.failed = true;
    lost.ending_at = Some(NOW - 2000);
    records.push(lost.clone());
    assert_eq!(read(&records).all.timings.upper_quartile(), None);
    lost.model_fault = true;
    records.push(lost);
    assert_eq!(read(&records).all.timings.bounds.len(), 6);
}

#[test]
fn price_probes_preserve_fees_limits_and_fallback_order() {
    let a = offer(CloudKind::Vast, "cheap", 16);
    let mut b = offer(CloudKind::Salad, "unseen", 16);
    b.hourly_usd = 0.305;
    let mut fee = offer(CloudKind::Clore, "with-fee", 16);
    fee.fixed_usd = 0.004;
    let mut premium = offer(CloudKind::Runpod, "premium", 48);
    premium.hourly_usd = 0.40;
    let mut offers = VecDeque::from([a.clone(), fee.clone(), b.clone(), premium.clone()]);
    let history = read(&[]);
    assert_eq!(history.peer(&offers, &[], true), 0);
    let history = read(&vec![boot(&a, 1500, 600); 5]);
    assert_eq!(
        history.peer(&offers, &[], false),
        2,
        "repeated five-minute stalls justify a bounded probe"
    );
    assert_eq!(history.peer(&offers, &[CloudKind::Salad], true), 0);
    assert_eq!(
        history.take(&mut offers, &[], true, None),
        Some((b, "repeated_slow_starts"))
    );
    assert_eq!(offers, [a, fee, premium]);
}

#[derive(Clone, Copy, Debug)]
enum ReplayPolicy {
    Previous,
    Cheapest,
    Learned,
}

#[derive(Default)]
struct Invoice {
    ready: Vec<u64>,
    dollars: f64,
    shares: [usize; 6],
}

// With distinct quotes the previous policy's exact-price tie breaker never
// ran. Reproduce its provider and trust multipliers for this baseline.
fn previous_quote(o: &Offer) -> f64 {
    effective_price(o)
        * if o.cloud == CloudKind::Salad {
            1.5
        } else {
            1.0
        }
        * match o.trust.as_deref() {
            Some("secure" | "datacenter") => 1.0,
            Some("verified") => 1.05,
            _ => 1.15,
        }
}

fn replay_market(vllm: bool, policy: ReplayPolicy) -> Invoice {
    let mut market = [
        offer(CloudKind::Vast, "least", 16),
        offer(CloudKind::Salad, "salad", 16),
        offer(CloudKind::Runpod, "community", 16),
        offer(CloudKind::Lium, "lium", 24),
        offer(CloudKind::Runpod, "secure", 48),
        offer(CloudKind::Clore, "order-fee", 24),
    ];
    let prices = [0.30, 0.301, 0.303, 0.305, 0.34, 0.27];
    for (i, o) in market.iter_mut().enumerate() {
        o.hourly_usd = prices[i];
        o.trust = Some(if i == 4 { "secure" } else { "community" }.into());
    }
    market[5].fixed_usd = 0.10;
    let key = ("a".into(), "m".into());
    let fingerprint = if vllm { "vllm-config" } else { "sglang-config" };
    let mut records = Vec::new();
    let config = StartupProfile {
        runtime: if vllm {
            RuntimeKind::Vllm
        } else {
            RuntimeKind::Sglang
        },
        ..profile(fingerprint)
    };
    let mut result = Invoice::default();
    for n in 0..240_u64 {
        let now = NOW + n * 3600;
        // Independent stock losses. The cheapest host recovers for the final third.
        let mut offers: Vec<_> = market
            .iter()
            .enumerate()
            .filter(|(i, _)| match i {
                0 => n % 13 != 0,
                1 => n % 11 != 0,
                2 => n % 7 != 0,
                _ => true,
            })
            .map(|(_, o)| o.clone())
            .collect();
        offers.sort_by(|a, b| effective_price(a).total_cmp(&effective_price(b)));
        let mut offers = VecDeque::from(offers);
        let index = match policy {
            ReplayPolicy::Previous => {
                offers
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| previous_quote(a).total_cmp(&previous_quote(b)))
                    .unwrap()
                    .0
            }
            ReplayPolicy::Cheapest => 0,
            ReplayPolicy::Learned => {
                StartupHistory::read(records.iter(), &key, &config, now, Some(600)).peer(
                    &offers,
                    &[],
                    n % 5 == 4,
                )
            }
        };
        let selected = offers.remove(index).unwrap();
        let i = market.iter().position(|o| o.id == selected.id).unwrap();
        let normal = if vllm {
            [520, 68, 72, 71, 260, 120]
        } else {
            [390, 91, 85, 88, 225, 120]
        };
        let seconds = if i == 0 && n >= 160 { 60 } else { normal[i] } + n % 11;
        let seconds = if i == 0 && n < 160 && n % 5 == 0 {
            seconds + 600
        } else {
            seconds
        };
        let mut record = boot(&selected, 1000, seconds);
        record.fingerprint = fingerprint.into();
        record.runtime = config.runtime;
        record.rent_requested_at = Some(now);
        record.rented_at = Some(now);
        record.contact_at = Some(now + 15);
        record.ready_at = Some(now + seconds);
        record.ended_at = Some(now + seconds + 600);
        records.push(record);
        result.shares[i] += 1;
        result.ready.push(seconds);
        result.dollars += selected.fixed_usd
            + selected.hourly_usd * Duration::from_secs(600 + seconds).as_secs_f64() / 3600.0;
    }
    result
}

#[test]
fn mixed_price_markets_do_not_converge_on_the_premium_tier() {
    for vllm in [true, false] {
        let mut previous = replay_market(vllm, ReplayPolicy::Previous);
        let mut cheap = replay_market(vllm, ReplayPolicy::Cheapest);
        let mut learned = replay_market(vllm, ReplayPolicy::Learned);
        for (name, result) in [
            ("previous", &mut previous),
            ("cheapest", &mut cheap),
            ("learned", &mut learned),
        ] {
            result.ready.sort_unstable();
            eprintln!(
                "{} {name}: median={}s p95={}s total=${:.4} shares={:?}",
                if vllm { "vLLM" } else { "SGLang" },
                result.ready[119],
                result.ready[227],
                result.dollars,
                result.shares
            );
        }
        assert!(learned.dollars < cheap.dollars && learned.dollars < previous.dollars);
        assert!(learned.ready[119] < previous.ready[119] && learned.ready[119] < cheap.ready[119]);
        assert!(learned.ready[227] < cheap.ready[227] && learned.ready[227] < previous.ready[227]);
        assert_eq!(learned.shares[4..], [0, 0]);
        assert!(learned.shares[..4].iter().all(|n| *n >= 5));
    }
}

fn image_boot(offer: &Offer, ago: u64, contact: u64, load: u64) -> InstanceRecord {
    let mut r = boot(offer, ago, contact + load);
    r.model_id = "other-model".into();
    r.fingerprint = "other-config".into();
    r.image_request = Some(profile("").image_request);
    r.gpu_count = 1;
    let start = r.created_at;
    r.rented_at = Some(start);
    r.contact_at = Some(start + contact);
    r.ended_at = Some(start + contact + load + 10);
    r
}

#[test]
fn repeated_fast_contacts_follow_the_physical_host_within_an_equal_quote() {
    for runtime in [RuntimeKind::Vllm, RuntimeKind::Sglang] {
        let other = offer(CloudKind::Vast, "unseen", 16);
        let fast = offer(CloudKind::Vast, "host-42", 16);
        let mut relisted = fast.clone();
        relisted.id = "new-ask".into();
        let quotes = VecDeque::from([other.clone(), relisted]);
        let mut config = profile("f");
        config.runtime = runtime;
        config.image_request.image = match runtime {
            RuntimeKind::Sglang => crate::runtime::SGLANG_IMAGE,
            _ => crate::runtime::VLLM_IMAGE,
        }
        .into();
        let sample = |host: &Offer, age, seconds| {
            let mut row = image_boot(host, age, seconds, 60);
            row.runtime = runtime;
            row.image_request = Some(config.image_request.clone());
            row
        };
        let history = |rows: &[InstanceRecord]| {
            StartupHistory::read(
                rows.iter(),
                &("a".into(), "m".into()),
                &config,
                NOW,
                Some(600),
            )
        };
        let mut rows: Vec<_> = (0..12)
            .map(|n| {
                sample(
                    &offer(CloudKind::Vast, &format!("slow-{n}"), 16),
                    3000 + n,
                    420,
                )
            })
            .collect();
        rows.push(sample(&fast, 1800, 42));
        assert_eq!(history(&rows).peer(&quotes, &[], false), 0);
        for age in [1800, 4000] {
            let mut insufficient = rows.clone();
            insufficient.push(sample(&fast, age, 45));
            assert_eq!(history(&insufficient).peer(&quotes, &[], false), 0);
        }
        rows.push(sample(&fast, 950, 45));
        rows.reverse();
        assert_eq!(
            history(&rows).choice(&quotes, &[], false, None),
            (1, "observed_host_contact")
        );
        assert_eq!(history(&rows).peer(&quotes, &[], true), 0);

        // Exactly the same observations cannot establish machine identity
        // on a provider where an offer names a hardware class.
        let pooled_rows: Vec<_> = rows
            .iter()
            .cloned()
            .map(|mut r| {
                r.cloud = Some(CloudKind::Runpod);
                r.offer_key = r.offer_key.map(|k| k.replace("vast:", "runpod:"));
                r
            })
            .collect();
        let mut pooled_quotes = quotes.clone();
        for q in &mut pooled_quotes {
            q.cloud = CloudKind::Runpod;
        }
        assert_eq!(history(&pooled_rows).peer(&pooled_quotes, &[], false), 0);

        for field in ["hourly", "fee", "tier", "vram", "count", "host", "gpu"] {
            let mut changed = quotes.clone();
            match field {
                "hourly" => changed[1].hourly_usd += 0.001,
                "fee" => changed[1].fixed_usd += 0.001,
                "tier" => changed[1].trust = Some("community".into()),
                "vram" => changed[1].vram_gb += 8,
                "count" => changed[1].gpu_count += 1,
                "host" => changed[1].host = None,
                _ => changed[1].gpu = "different GPU".into(),
            }
            assert_eq!(history(&rows).peer(&changed, &[], false), 0, "{field}");
        }
        let mut recovered = rows.clone();
        recovered.push(sample(&other, 500, 40));
        assert_eq!(history(&recovered).peer(&quotes, &[], false), 0);
        let mut lost = sample(&fast, 510, 45);
        lost.ready_at = None;
        lost.contact_at = None;
        lost.ending_at = Some(lost.created_at + 200);
        lost.end_reason = Some("another machine was ready first".into());
        rows.push(lost);
        assert_eq!(history(&rows).peer(&quotes, &[], false), 0);
    }
}

#[test]
fn first_launch_transfers_only_comparable_image_contact_times_at_the_same_quote() {
    let slow = offer(CloudKind::Runpod, "a", 16);
    let quick = offer(CloudKind::Runpod, "b", 16);
    let quotes = VecDeque::from([slow.clone(), quick.clone()]);
    let records = (0..5)
        .flat_map(|n| {
            [
                image_boot(&slow, 1600 + n * 60, 300, 30),
                image_boot(&quick, 1600 + n * 60, 35, 900),
            ]
        })
        .collect::<Vec<_>>();
    for explore in [true, false] {
        assert_eq!(
            read(&records).choice(&quotes, &[], explore, None),
            (1, "observed_image_contact")
        );
    }
    let mut pricier = quotes.clone();
    pricier[1].hourly_usd += 0.0001;
    assert_eq!(read(&records).peer(&pricier, &[], false), 0);
    pricier[1].hourly_usd = quick.hourly_usd;
    pricier[1].fixed_usd += 0.001;
    assert_eq!(read(&records).peer(&pricier, &[], true), 0);

    // Each change makes the fast host's observations inapplicable, including
    // the older store schema where the image that was requested is unknown.
    for changed in [
        "account", "image", "runtime", "count", "tier", "legacy", "expired", "cpu", "ram", "disk",
    ] {
        let mut history = records.clone();
        for r in history.iter_mut().skip(1).step_by(2) {
            match changed {
                "account" => r.owner = "other".into(),
                "image" => r.image_request.as_mut().unwrap().image = "test/vllm:2".into(),
                "cpu" => r.image_request.as_mut().unwrap().min_cpu_cores = 8,
                "ram" => r.image_request.as_mut().unwrap().min_ram_gb = 32,
                "disk" => r.image_request.as_mut().unwrap().disk_gb = 320,
                "runtime" => r.runtime = RuntimeKind::Sglang,
                "count" => r.gpu_count = 2,
                "tier" => r.offer_tier = Some("community".into()),
                "legacy" => r.image_request = None,
                "expired" => r.rented_at = Some(NOW - DAY - 1),
                _ => unreachable!(),
            }
        }
        assert_eq!(read(&history).peer(&quotes, &[], false), 0, "{changed}");
    }

    // The image phase cannot overrule fresh observed end-to-end boots of the target.
    let mut history = records;
    history.extend((0..4).flat_map(|n| {
        [
            boot(&slow, 1200 + n * 30, 110),
            boot(&quick, 840 + n * 30, 340),
        ]
    }));
    assert_eq!(read(&history).peer(&quotes, &[], false), 0);
}

#[test]
fn image_history_handles_lost_races_churn_and_recovery() {
    let slow = offer(CloudKind::Vast, "a", 16);
    let fast = offer(CloudKind::Runpod, "b", 24);
    let quotes = VecDeque::from([slow.clone(), fast.clone()]);
    let mut records: Vec<_> = (0..5)
        .flat_map(|n| {
            [
                image_boot(&slow, 23_000 + n * 120, 230, 10),
                image_boot(&fast, 22_950 + n * 120, 28, 10),
            ]
        })
        .collect();
    // A relisting gets that card, provider and tier's timing.
    let mut relisted = quotes.clone();
    relisted[1].host = Some("new-host".into());
    assert_eq!(read(&records).peer(&relisted, &[], false), 1);
    // An exploratory launch can revisit a class after a sustained gap.
    assert_eq!(read(&records).peer(&quotes, &[], true), 0);

    // A fresh success on the historically slow provider can reopen ordinary traffic.
    let mut recovered = records.clone();
    recovered.push(image_boot(&slow, 300, 33, 20));
    assert_eq!(read(&recovered).peer(&quotes, &[], false), 0);
    // Conversely, stop recommending the challenger after a new observed stall.
    let mut stalled = records.clone();
    stalled.push(image_boot(&fast, 500, 300, 10));
    assert_eq!(read(&stalled).peer(&quotes, &[], false), 0);
    for n in 0..3 {
        let mut lost = image_boot(&fast, 560 + n * 60, 10, 10);
        lost.contact_at = None;
        lost.ready_at = None;
        lost.end_reason = Some("another machine was ready first".into());
        lost.ending_at = Some(lost.created_at + 140);
        records.push(lost);
    }
    assert_eq!(
        read(&records).peer(&quotes, &[], false),
        0,
        "short losing races are censored"
    );
}

/// Only the rental selected by each policy becomes evidence for its next launch.
#[test]
fn new_models_across_providers_learn_image_delays_from_ordinary_traffic() {
    let market = [
        offer(CloudKind::Vast, "v", 16),
        offer(CloudKind::Runpod, "r", 16),
        offer(CloudKind::Salad, "s", 16),
        offer(CloudKind::Lium, "l", 16),
    ];
    let mut premium = offer(CloudKind::Runpod, "premium", 48);
    premium.hourly_usd = 0.42;
    for runtime in [RuntimeKind::Vllm, RuntimeKind::Sglang] {
        let mut results = vec![];
        for shared_image in [false, true] {
            let mut rows = vec![];
            let mut times = vec![];
            let mut counts = [0_u32; 4];
            for n in 0..240_u64 {
                let now = NOW + n * 600;
                let target = ("a".into(), format!("new-{n}"));
                let config = StartupProfile {
                    image_request: ImageRequest {
                        image: (if runtime == RuntimeKind::Vllm {
                            crate::runtime::VLLM_IMAGE
                        } else {
                            crate::runtime::SGLANG_IMAGE
                        })
                        .into(),
                        ..profile("").image_request
                    },
                    runtime,
                    ..profile("new")
                };
                let mut quotes: VecDeque<_> = market
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !(n + *i as u64 * 3).is_multiple_of(11))
                    .map(|(_, o)| o.clone())
                    .collect();
                quotes.push_back(premium.clone());
                let history = StartupHistory::read(rows.iter(), &target, &config, now, Some(600));
                let (chosen, _) = history.take(&mut quotes, &[], n % 5 == 1, None).unwrap();
                let i = market
                    .iter()
                    .position(|o| o.id == chosen.id)
                    .expect("eligible equal quote");
                let contact = match runtime {
                    RuntimeKind::Vllm => [if n < 144 { 350 } else { 56 }, 62, 53, 68][i],
                    _ => [57, 69, if n < 144 { 315 } else { 63 }, 61][i],
                } + (n * 11 + i as u64 * 17) % 19;
                let load = 45 + n % 21;
                let mut record = image_boot(&chosen, 1000, contact, load);
                record.model_id = target.1;
                record.runtime = runtime;
                record.image_request = shared_image.then_some(config.image_request);
                record.created_at = now;
                record.rent_requested_at = Some(now);
                record.rented_at = Some(now);
                record.contact_at = Some(now + contact);
                record.ready_at = Some(now + contact + load);
                record.ended_at = Some(now + contact + load + 600);
                rows.push(record);
                counts[i] += 1;
                times.push(contact + load);
            }
            times.sort_unstable();
            let sum: u64 = times.iter().sum();
            eprintln!(
                "{runtime:?} share_image={shared_image} launches={} p50={}s p95={}s sum={}s hosts={counts:?}",
                times.len(),
                times[119],
                times[227],
                sum
            );
            assert!(counts.iter().all(|n| *n >= 5));
            results.push((sum, times[227]));
        }
        assert!(
            results[1].0 < results[0].0 && results[1].1 < results[0].1,
            "{runtime:?}: {results:?}"
        );
    }
}

#[test]
fn target_model_can_learn_that_a_slow_image_host_loads_its_weights_faster() {
    let fast_load = offer(CloudKind::Vast, "slow-contact-fast-load", 16);
    let fast_contact = offer(CloudKind::Runpod, "fast-contact-slow-load", 24);
    let quotes = VecDeque::from([fast_load.clone(), fast_contact.clone()]);
    let mut rows: Vec<_> = (0..6)
        .flat_map(|step| {
            [
                image_boot(&fast_load, 1700 + step * 60, 180, 60),
                image_boot(&fast_contact, 1650 + step * 60, 25, 60),
            ]
        })
        .collect();
    let mut choices = vec![];
    for step in 0..24 {
        let now = NOW + step * 600;
        let history = StartupHistory::read(
            rows.iter(),
            &("a".into(), "m".into()),
            &profile("f"),
            now,
            Some(600),
        );
        let selected = history.peer(&quotes, &[], step % 5 == 4);
        choices.push(selected);
        let (contact, load) = if selected == 0 { (180, 10) } else { (25, 430) };
        let mut record = boot(&quotes[selected], 500, contact + load);
        record.gpu_count = 1;
        record.image_request = Some(profile("").image_request);
        record.created_at = now;
        record.rent_requested_at = Some(now);
        record.rented_at = Some(now);
        record.contact_at = Some(now + contact);
        record.ready_at = Some(now + contact + load);
        record.ended_at = Some(now + contact + load + 30);
        rows.push(record);
    }
    assert_eq!(&choices[..3], &[1, 1, 1]);
    assert!(
        choices[15..].iter().all(|selected| *selected == 0),
        "{choices:?}"
    );
}

fn racing_primary(machine: &Offer, start: u64, runtime: RuntimeKind) -> InstanceRecord {
    let mut primary = boot(machine, 500, 100);
    primary.id = format!("primary-{start}");
    primary.runtime = runtime;
    primary.hourly_usd = machine.hourly_usd;
    primary.created_at = start;
    primary.rented_at = Some(start);
    primary.rent_requested_at = Some(start);
    primary.contact_at = None;
    primary.ready_at = None;
    primary.state = modelrelay_protocol::fleet_api::InstanceState::Provisioning;
    primary
}

/// Persist only what a two-machine race reveals. A loser has no ready time.
fn record_race(
    history: &mut std::collections::BTreeMap<String, InstanceRecord>,
    mut primary: InstanceRecord,
    backup: &Offer,
    start: u64,
    primary_remaining: u64,
    backup_secs: u64,
) {
    let mut second = racing_primary(backup, start, primary.runtime);
    second.id = format!("backup-{}", primary.id);
    second.hedge_for = Some(primary.id.clone());
    let finish = start + primary_remaining.min(backup_secs);
    let (winner, loser) = if backup_secs <= primary_remaining {
        (&mut second, &mut primary)
    } else {
        (&mut primary, &mut second)
    };
    winner.contact_at = Some(finish - 1);
    winner.ready_at = Some(finish);
    winner.ending_at = Some(finish + 600);
    loser.ending_at = Some(finish);
    loser.end_reason = Some("another machine was ready first".into());
    for mut r in [primary, second] {
        r.state = modelrelay_protocol::fleet_api::InstanceState::Terminated;
        r.ended_at = r.ending_at;
        history.insert(r.id.clone(), r);
    }
}

#[test]
fn backup_comparisons_respect_the_quote_primary_and_retry_order() {
    let first = offer(CloudKind::Vast, "primary", 16);
    let a = offer(CloudKind::Salad, "slow", 16);
    let b = offer(CloudKind::Runpod, "fast", 24);
    let profile = profile("f");
    let current = racing_primary(&first, NOW - 60, RuntimeKind::Vllm);
    let mut rows = std::collections::BTreeMap::new();
    for i in 0..10 {
        let start = NOW - 2000 + i * 80;
        let primary = racing_primary(&first, start - 60, current.runtime);
        let (machine, secs) = if i % 2 == 0 { (&a, 400) } else { (&b, 40) };
        record_race(&mut rows, primary, machine, start, 230, secs);
    }
    let choose = |rows: &std::collections::BTreeMap<String, InstanceRecord>,
                  current: &InstanceRecord,
                  challenger: Offer,
                  aside: &[CloudKind]| {
        let history = HedgeHistory::read(rows, current, &profile, NOW).unwrap();
        let mut offers = VecDeque::from([a.clone(), challenger]);
        let (picked, reason) = history.take(&mut offers, aside, false).unwrap();
        assert_eq!(offers.len(), 1);
        (picked.id, reason)
    };
    assert_eq!(
        choose(&rows, &current, b.clone(), &[]),
        (b.id.clone(), "observed_hedge_race")
    );
    assert_eq!(choose(&rows, &current, b.clone(), &[b.cloud]).0, a.id);
    let mut fee = b.clone();
    fee.fixed_usd += 0.0001;
    assert_eq!(choose(&rows, &current, fee, &[]).0, a.id);
    let mut premium = b.clone();
    premium.hourly_usd += 0.001;
    assert_eq!(choose(&rows, &current, premium, &[]).0, a.id);
    let mut same_cloud = b.clone();
    same_cloud.cloud = first.cloud;
    assert_eq!(choose(&rows, &current, same_cloud, &[]).0, a.id);
    let mut cheaper_primary = current.clone();
    cheaper_primary.hourly_usd -= 0.01;
    assert_eq!(choose(&rows, &cheaper_primary, b.clone(), &[]).0, a.id);

    // Neither leg may import another tenant, runtime, primary class or stall age.
    for changed in [
        "owner", "runtime", "model", "tier", "age", "image", "driver", "old", "contact", "missing",
    ] {
        let mut wrong = rows.clone();
        for r in wrong.values_mut() {
            if r.hedge_for.is_some() {
                continue;
            }
            match changed {
                "owner" => r.owner = "other".into(),
                "runtime" => r.runtime = RuntimeKind::Sglang,
                "model" => r.fingerprint = "changed".into(),
                "tier" => r.offer_tier = None,
                "age" => r.rented_at = r.rented_at.map(|at| at - 300),
                "image" => r.image_request = None,
                "driver" => r.min_driver_cuda = Some(13),
                "old" => (),
                "contact" => r.contact_at = r.rented_at,
                "missing" => r.rented_at = None,
                _ => unreachable!(),
            }
        }
        if changed == "old" {
            for r in wrong.values_mut().filter(|r| r.hedge_for.is_some()) {
                r.rent_requested_at = Some(NOW - DAY - 1);
            }
        }
        assert_eq!(
            choose(&wrong, &current, b.clone(), &[]).0,
            a.id,
            "{changed}"
        );
    }
    let mut different_driver = rows.clone();
    for r in different_driver
        .values_mut()
        .filter(|r| r.cloud == Some(b.cloud))
    {
        r.min_driver_cuda = Some(13);
    }
    assert_eq!(choose(&different_driver, &current, b.clone(), &[]).0, a.id);
    // Repeated fast primary recoveries never certify an inert backup.
    let mut recovered = rows.clone();
    for r in recovered.values_mut().filter(|r| r.cloud == Some(b.cloud)) {
        r.ready_at = None;
    }
    assert_eq!(choose(&recovered, &current, b.clone(), &[]).0, a.id);
    let history = HedgeHistory::read(&rows, &current, &profile, NOW).unwrap();
    let mut retry = VecDeque::from([a.clone(), b]);
    assert_eq!(
        history.take(&mut retry, &[], false).unwrap().1,
        "observed_hedge_race"
    );
    assert_eq!(history.take(&mut retry, &[], false).unwrap().0.id, a.id);
    assert!(history.take(&mut retry, &[], false).is_none());
}

#[test]
fn backup_market_learns_correlated_stalls_and_counts_both_rentals() {
    let incumbent = offer(CloudKind::Clore, "primary", 24);
    let backups = [
        offer(CloudKind::Runpod, "a", 16),
        offer(CloudKind::Vast, "b", 16),
        offer(CloudKind::Lium, "c", 24),
        offer(CloudKind::Salad, "d", 24),
    ];
    let mut premium = offer(CloudKind::Runpod, "premium", 48);
    premium.hourly_usd += 0.01;
    for runtime in [RuntimeKind::Vllm, RuntimeKind::Sglang] {
        let profile = StartupProfile {
            runtime,
            ..profile("f")
        };
        for equal in [false, true] {
            let mut results = vec![];
            for learn in [false, true] {
                let mut rows = std::collections::BTreeMap::new();
                let mut counts = [0; 4];
                let mut waits = Vec::new();
                let mut billed_secs = 0;
                for step in 0..240_u64 {
                    let now = NOW + step * 600;
                    let primary = racing_primary(&incumbent, now - 120, runtime);
                    let mut quotes: Vec<_> = backups
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| {
                            // Inventory sometimes leaves just one equal-price supplier.
                            // Both policies learn only from the backup actually rented.
                            if step % 20 < 4 {
                                *i as u64 == step % 20
                            } else {
                                !(step + 3 * *i as u64).is_multiple_of(11)
                            }
                        })
                        .map(|(_, o)| o.clone())
                        .chain([premium.clone()])
                        .collect();
                    crate::cloud::rank::rank_hedge(&mut quotes, incumbent.cloud, 120);
                    let mut quotes = VecDeque::from(quotes);
                    let picked = if learn {
                        HedgeHistory::read(&rows, &primary, &profile, now)
                            .unwrap()
                            .take(&mut quotes, &[], step % 5 == 2)
                            .unwrap()
                            .0
                    } else {
                        quotes.pop_front().unwrap()
                    };
                    let i = backups
                        .iter()
                        .position(|o| o.id == picked.id)
                        .expect("same-priced backup");
                    counts[i] += 1;
                    let backup_time = if equal {
                        75
                    } else {
                        match runtime {
                            RuntimeKind::Vllm => [if step < 150 { 295 } else { 69 }, 82, 62, 76][i],
                            _ => [if step < 150 { 262 } else { 83 }, 68, 81, 57][i],
                        }
                    } + step * 13 % 17;
                    let residual = if step % 7 == 0 {
                        25
                    } else {
                        245 + step * 3 % 41
                    };
                    let overlap = residual.min(backup_time);
                    waits.push(120 + overlap);
                    billed_secs += 120 + 2 * overlap + 600;
                    record_race(&mut rows, primary, &picked, now, residual, backup_time);
                }
                waits.sort_unstable();
                eprintln!(
                    "{runtime:?} equal={equal} learn={learn} p50={}s p95={}s billed_seconds={billed_secs} backups={counts:?}",
                    waits[119], waits[227]
                );
                if learn {
                    assert!(counts.iter().all(|n| *n >= 5));
                }
                results.push((waits[227], billed_secs));
            }
            if equal {
                assert_eq!(results[0], results[1]);
            } else {
                assert!(
                    results[1].0 < results[0].0 && results[1].1 < results[0].1,
                    "{results:?}"
                );
            }
        }
    }
}

#[test]
fn a_fast_incumbent_backup_needs_comparable_evidence_to_share_traffic() {
    let primary = offer(CloudKind::Clore, "stalled", 16);
    let good = offer(CloudKind::Runpod, "known", 16);
    let peer = offer(CloudKind::Vast, "peer", 16);
    let current = racing_primary(&primary, NOW - 120, RuntimeKind::Vllm);
    let mut rows = std::collections::BTreeMap::new();
    let choose = |rows: &std::collections::BTreeMap<String, InstanceRecord>| {
        let mut quotes = VecDeque::from([good.clone(), peer.clone()]);
        HedgeHistory::read(rows, &current, &profile("f"), NOW)
            .unwrap()
            .take(&mut quotes, &[], true)
            .unwrap()
            .0
            .id
    };
    for n in 0..5 {
        let at = NOW - 1000 - n * 180;
        record_race(
            &mut rows,
            racing_primary(&primary, at - 120, current.runtime),
            &good,
            at,
            260,
            55,
        );
    }
    assert_eq!(
        choose(&rows),
        good.id,
        "an unknown peer cannot prolong a healthy race"
    );
    for n in 0..5 {
        let at = NOW - 1100 - n * 180;
        record_race(
            &mut rows,
            racing_primary(&primary, at - 120, current.runtime),
            &peer,
            at,
            260,
            55,
        );
    }
    assert_eq!(
        choose(&rows),
        peer.id,
        "both proven backups can receive traffic"
    );
}
