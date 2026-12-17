//! Adding up what the fleet has spent.
//!
//! Spend is an estimate: each instance's rate times the time it was rented,
//! plus any one-time fee. The clouds' own invoices are the truth; this is
//! what the fleet can know without waiting for them.

use std::collections::BTreeMap;

use modelrelay_protocol::fleet_api::{InstanceState, SpendBucket, SpendSummary};

use crate::state::InstanceRecord;

const DAY: u64 = 86_400;

/// Unix seconds of the midnight (UTC) at or before `now`.
#[must_use]
pub const fn midnight(now: u64) -> u64 {
    now - now % DAY
}

/// The UTC date of a Unix time, as `YYYY-MM-DD`.
#[must_use]
pub fn date(unix: u64) -> String {
    // Howard Hinnant's days-to-civil algorithm.
    let days = unix / DAY + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Dollars the instances cost since midnight UTC.
#[must_use]
pub fn spent_today<'a>(instances: impl Iterator<Item = &'a InstanceRecord>, now: u64) -> f64 {
    let from = midnight(now);
    instances
        .map(|instance| instance.cost_between(from, u64::MAX, now))
        .sum()
}

/// Sums up a set of instances.
#[must_use]
pub fn summarize(instances: &[&InstanceRecord], now: u64) -> SpendSummary {
    let today = midnight(now);
    let window = |from: u64| -> f64 {
        instances
            .iter()
            .map(|instance| instance.cost_between(from, u64::MAX, now))
            .sum()
    };

    let mut by_cloud: BTreeMap<String, SpendBucket> = BTreeMap::new();
    let mut by_model: BTreeMap<String, SpendBucket> = BTreeMap::new();
    let mut current_hourly_usd = 0.0;
    let mut active_instances = 0;
    let mut total_launches = 0;
    let mut failed_launches = 0;
    for instance in instances {
        total_launches += 1;
        failed_launches += u32::from(instance.failed);
        if instance.state != InstanceState::Terminated {
            active_instances += 1;
            if instance.rented_at.is_some() && instance.ended_at.is_none() {
                current_hourly_usd += instance.hourly_usd;
            }
        }
        let usd = instance.cost(now);
        #[allow(clippy::cast_precision_loss)]
        let hours = instance.billed_secs(0, u64::MAX, now) as f64 / 3600.0;
        let cloud = instance
            .cloud
            .map_or_else(|| "none".to_string(), |cloud| cloud.as_str().to_string());
        let cloud_bucket = by_cloud
            .entry(cloud.clone())
            .or_insert_with(|| SpendBucket {
                key: cloud,
                usd: 0.0,
                instance_hours: 0.0,
                launches: 0,
            });
        cloud_bucket.usd += usd;
        cloud_bucket.instance_hours += hours;
        cloud_bucket.launches += 1;

        attribute_by_model(instance, now, usd, hours, &mut by_model);
    }

    let daily = (0..14_u64)
        .rev()
        .map(|back| {
            let from = today.saturating_sub(back * DAY);
            let to = from + DAY;
            let mut bucket = SpendBucket {
                key: date(from),
                usd: 0.0,
                instance_hours: 0.0,
                launches: 0,
            };
            for instance in instances {
                bucket.usd += instance.cost_between(from, to, now);
                #[allow(clippy::cast_precision_loss)]
                let hours = instance.billed_secs(from, to, now) as f64 / 3600.0;
                bucket.instance_hours += hours;
                bucket.launches += u32::from((from..to).contains(&instance.created_at));
            }
            bucket
        })
        .collect();

    let by_usd = |map: BTreeMap<String, SpendBucket>| {
        let mut buckets = map.into_values().collect::<Vec<_>>();
        buckets.sort_by(|a, b| b.usd.total_cmp(&a.usd).then_with(|| a.key.cmp(&b.key)));
        buckets
    };
    SpendSummary {
        today_usd: window(today),
        last_7d_usd: window(now.saturating_sub(7 * DAY)),
        last_30d_usd: window(now.saturating_sub(30 * DAY)),
        total_usd: window(0),
        current_hourly_usd,
        active_instances,
        total_launches,
        failed_launches,
        by_cloud: by_usd(by_cloud),
        by_model: by_usd(by_model),
        daily,
    }
}

/// Bucket name for spend accrued while a rented GPU lingered in warm standby.
pub const WARM_SPARE_BUCKET: &str = "warm_spare";

fn span_bucket_key(model_id: Option<&str>) -> String {
    match model_id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => WARM_SPARE_BUCKET.to_string(),
    }
}

fn attribute_by_model(
    instance: &InstanceRecord,
    now: u64,
    total_usd: f64,
    total_hours: f64,
    by_model: &mut BTreeMap<String, SpendBucket>,
) {
    if instance.assignments.is_empty() {
        let key = span_bucket_key(Some(instance.model_id.as_str()));
        let bucket = by_model.entry(key.clone()).or_insert_with(|| SpendBucket {
            key,
            usd: 0.0,
            instance_hours: 0.0,
            launches: 0,
        });
        bucket.usd += total_usd;
        bucket.instance_hours += total_hours;
        bucket.launches += 1;
        return;
    }

    let Some(rented) = instance.rented_at else {
        let key = span_bucket_key(
            instance
                .assignments
                .first()
                .and_then(|span| span.model_id.as_deref())
                .or(Some(instance.model_id.as_str())),
        );
        let bucket = by_model.entry(key.clone()).or_insert_with(|| SpendBucket {
            key,
            usd: 0.0,
            instance_hours: 0.0,
            launches: 0,
        });
        bucket.launches += 1;
        return;
    };

    let end = instance.ended_at.unwrap_or(now).max(rented);
    let count = instance.assignments.len();
    for (idx, span) in instance.assignments.iter().enumerate() {
        let start = if idx == 0 {
            rented
        } else {
            span.from.clamp(rented, end)
        };
        let finish = if idx + 1 < count {
            instance.assignments[idx + 1].from.clamp(start, end)
        } else {
            end
        };
        let secs = finish.saturating_sub(start);
        let is_first = idx == 0;
        if secs == 0 && !is_first {
            continue;
        }
        #[allow(clippy::cast_precision_loss)]
        let hours = secs as f64 / 3600.0;
        let fixed = if is_first { instance.fixed_usd } else { 0.0 };
        let usd = instance.hourly_usd.mul_add(hours, fixed);
        let key = span_bucket_key(span.model_id.as_deref());
        let bucket = by_model.entry(key.clone()).or_insert_with(|| SpendBucket {
            key,
            usd: 0.0,
            instance_hours: 0.0,
            launches: 0,
        });
        bucket.usd += usd;
        bucket.instance_hours += hours;
        if is_first {
            bucket.launches += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use modelrelay_protocol::fleet_api::CloudKind;

    use super::*;

    fn instance(id: &str, model: &str, rented_at: u64, ended_at: Option<u64>) -> InstanceRecord {
        let mut record: InstanceRecord = serde_json::from_value(serde_json::json!({
            "id": id,
            "owner": null,
            "model_id": model,
            "runtime": "vllm",
            "fingerprint": "f",
            "name": id,
            "token_hash": "h",
            "state": if ended_at.is_some() { "terminated" } else { "ready" },
            "created_at": rented_at,
        }))
        .expect("instance");
        record.cloud = Some(CloudKind::Runpod);
        record.rented_at = Some(rented_at);
        record.ended_at = ended_at;
        record.hourly_usd = 1.0;
        record
    }

    #[test]
    fn dates_are_utc_calendar_dates() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(951_782_400), "2000-02-29");
        assert_eq!(date(1_796_808_101), "2026-12-09");
        assert_eq!(date(1_798_761_599), "2026-12-31");
        assert_eq!(date(1_798_761_600), "2027-01-01");
    }

    #[test]
    fn summary_splits_spend_by_window_cloud_and_model() {
        let now = 1_796_808_101; // 2026-12-09 09:21:41 UTC
        let today = midnight(now);
        let instances = [
            // Ran two hours yesterday.
            instance("old", "a", today - 10 * 3600, Some(today - 8 * 3600)),
            // Running for the last hour.
            instance("live", "b", now - 3600, None),
        ];
        let mut failed = instance("failed", "b", now - 600, Some(now - 600));
        failed.failed = true;
        failed.rented_at = None;
        let all = [instances[0].clone(), instances[1].clone(), failed];
        let summary = summarize(&all.iter().collect::<Vec<_>>(), now);
        assert!((summary.today_usd - 1.0).abs() < 1e-9);
        assert!((summary.last_7d_usd - 3.0).abs() < 1e-9);
        assert!((summary.total_usd - 3.0).abs() < 1e-9);
        assert!((summary.current_hourly_usd - 1.0).abs() < 1e-9);
        assert_eq!(summary.active_instances, 1);
        assert_eq!(summary.total_launches, 3);
        assert_eq!(summary.failed_launches, 1);
        assert_eq!(summary.by_model[0].key, "a");
        assert_eq!(summary.by_model[1].launches, 2);
        assert_eq!(summary.daily.len(), 14);
        assert_eq!(summary.daily[13].key, "2026-12-09");
        assert!((summary.daily[12].usd - 2.0).abs() < 1e-9);
        assert!((spent_today(all.iter(), now) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn summary_splits_repurposed_instance_spend_across_assignments() {
        let now = 1_796_808_101;
        let rented = now - 3600;
        let mut reused = instance("reused", "model-b", rented, Some(now));
        reused.hourly_usd = 2.0;
        reused.fixed_usd = 0.5;
        reused.start_assignment(Some("model-a".to_string()), rented);
        reused.start_assignment(None, rented + 1800);
        reused.start_assignment(Some("model-b".to_string()), rented + 2700);
        reused.close_current_assignment(now);

        let summary = summarize(&[&reused], now);
        assert!((summary.total_usd - 2.5).abs() < 1e-9);
        assert_eq!(summary.total_launches, 1);

        let by_key: BTreeMap<&str, &SpendBucket> = summary
            .by_model
            .iter()
            .map(|b| (b.key.as_str(), b))
            .collect();
        // Model A: 0.5h @ $2/h + $0.50 fixed = $1.50, 1 launch
        assert!((by_key["model-a"].usd - 1.5).abs() < 1e-9);
        assert!((by_key["model-a"].instance_hours - 0.5).abs() < 1e-9);
        assert_eq!(by_key["model-a"].launches, 1);
        // Warm spare: 0.25h @ $2/h = $0.50, 0 launches
        assert!((by_key[WARM_SPARE_BUCKET].usd - 0.5).abs() < 1e-9);
        assert!((by_key[WARM_SPARE_BUCKET].instance_hours - 0.25).abs() < 1e-9);
        assert_eq!(by_key[WARM_SPARE_BUCKET].launches, 0);
        // Model B: 0.25h @ $2/h = $0.50, 0 launches (reused existing rental)
        assert!((by_key["model-b"].usd - 0.5).abs() < 1e-9);
        assert!((by_key["model-b"].instance_hours - 0.25).abs() < 1e-9);
        assert_eq!(by_key["model-b"].launches, 0);

        let model_sum: f64 = summary.by_model.iter().map(|b| b.usd).sum();
        assert!((model_sum - summary.total_usd).abs() < 1e-9);
    }
}
