//! Talks to one GPU cloud with the fleet's own client, for checking a key or
//! debugging a cloud by hand.
//!
//! ```text
//! LIUM_API_KEY=... cargo run -p modelrelay-fleet --example probe -- check lium
//! ... -- offers lium [min_vram_gb] [gpu_count] [min_driver_cuda]
//! ... -- rentals lium
//! ... -- rent lium <offer_id> <image> <script_file> <name>     (spends money)
//! ... -- end lium <rental_id> [aux]
//! ```
//!
//! Keys come from `RUNPOD_API_KEY`, `VAST_API_KEY`, `LIUM_API_KEY`,
//! `CLORE_API_KEY`, and `SALAD_API_KEY` with `SALAD_ORG` and `SALAD_PROJECT`.

use std::collections::BTreeMap;

use modelrelay_fleet::cloud::rank::{rank, unfit_reason};
use modelrelay_fleet::cloud::{CloudConnector, CloudSecret, HttpConnector, Launch, Need};
use modelrelay_protocol::fleet_api::CloudKind;

fn secret_for(cloud: CloudKind) -> Result<CloudSecret, String> {
    let key_var = format!("{}_API_KEY", cloud.as_str().to_ascii_uppercase());
    let api_key = std::env::var(&key_var).map_err(|_| format!("set {key_var}"))?;
    Ok(CloudSecret {
        api_key,
        organization: std::env::var("SALAD_ORG").ok(),
        project: std::env::var("SALAD_PROJECT").ok(),
    })
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() -> Result<(), String> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let (Some(action), Some(cloud)) = (args.first(), args.get(1)) else {
        return Err("usage: probe <check|offers|rentals|rent|end> <cloud> [...]".to_string());
    };
    let kind: CloudKind = cloud.parse()?;
    let client = HttpConnector::new()
        .connect(kind, &secret_for(kind)?)
        .map_err(|error| error.to_string())?;
    let arg = |index: usize| args.get(index).map(String::as_str);
    let need = Need {
        gpu_count: arg(3).and_then(|v| v.parse().ok()).unwrap_or(1),
        min_vram_gb: arg(2).and_then(|v| v.parse().ok()).unwrap_or(24),
        min_cpu_cores: 4,
        min_ram_gb: 16,
        disk_gb: 80,
        max_hourly_usd: 4.0,
        min_driver_cuda: arg(4).and_then(|v| v.parse().ok()),
        min_cuda_version: None,
    };

    match action.as_str() {
        "check" => {
            let account = client.check().await.map_err(|error| error.to_string())?;
            println!("{}", account.note);
        }
        "offers" => {
            let offers = client
                .offers(&need)
                .await
                .map_err(|error| error.to_string())?;
            let total = offers.len();
            let unfit = offers
                .iter()
                .filter(|offer| unfit_reason(offer, &need, &[]).is_some())
                .count();
            let ranked = rank(offers, &need, &[], &|_| false);
            println!(
                "{total} offers, {unfit} unfit, {} fit; best first:",
                ranked.len()
            );
            for offer in ranked.iter().take(8) {
                println!(
                    "  ${:.3}/h +${:.2}  {:<22} {:>3} GB  cpu {:?} ram {:?}  {:?} {:?} {:?}  id {}",
                    offer.hourly_usd,
                    offer.fixed_usd,
                    offer.gpu_label(),
                    offer.vram_gb,
                    offer.cpu_cores,
                    offer.ram_gb,
                    offer.region,
                    offer.trust,
                    offer.availability,
                    offer.id,
                );
            }
        }
        "rentals" => {
            for rental in client.rentals().await.map_err(|error| error.to_string())? {
                println!(
                    "  {}  {:?}  {:?} ({})  ${:?}/h  {:?}",
                    rental.id,
                    rental.name,
                    rental.state,
                    rental.status,
                    rental.hourly_usd,
                    rental.detail
                );
            }
        }
        "rent" => {
            let (Some(offer_id), Some(image), Some(script_file), Some(name)) =
                (arg(2), arg(3), arg(4), arg(5))
            else {
                return Err(
                    "usage: probe rent <cloud> <offer_id> <image> <script_file> <name>".to_string(),
                );
            };
            let open = Need {
                min_vram_gb: 0,
                min_cpu_cores: 1,
                min_ram_gb: 1,
                disk_gb: 20,
                ..need
            };
            let offer = client
                .offers(&open)
                .await
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|offer| offer.id == offer_id)
                .ok_or_else(|| format!("offer {offer_id} is not listed"))?;
            let launch = Launch {
                name: name.to_string(),
                image: image.to_string(),
                script: std::fs::read_to_string(script_file).map_err(|error| error.to_string())?,
                env: BTreeMap::new(),
                need: open,
            };
            let rental = client
                .rent(&offer, &launch)
                .await
                .map_err(|error| error.to_string())?;
            println!(
                "rented {} ({:?}) aux {:?}",
                rental.id, rental.state, rental.aux
            );
        }
        "end" => {
            let Some(rental_id) = arg(2) else {
                return Err("usage: probe end <cloud> <rental_id> [aux]".to_string());
            };
            client
                .end(rental_id, arg(3))
                .await
                .map_err(|error| error.to_string())?;
            println!("ended {rental_id}");
        }
        other => return Err(format!("unknown action `{other}`")),
    }
    Ok(())
}
