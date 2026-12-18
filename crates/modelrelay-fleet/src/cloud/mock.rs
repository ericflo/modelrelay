//! An in-memory cloud for tests: scripted offers and rental outcomes, and a
//! record of everything the fleet asked of it.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use modelrelay_protocol::fleet_api::CloudKind;

use super::{
    Account, Cloud, CloudCaps, CloudConnector, CloudError, CloudSecret, Launch, Need, Offer,
    Rental, RentalState, caps_of,
};

/// What the next call to [`Cloud::rent`] should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockRent {
    /// Rent normally.
    Succeed,
    /// Fail with this error and rent nothing.
    Fail(CloudError),
    /// Rent the machine, but report the outcome as unknown.
    SucceedButReportAmbiguous,
}

#[derive(Debug, Default)]
struct MockState {
    offers: Vec<Offer>,
    offer_script: VecDeque<Vec<Offer>>,
    rentals: BTreeMap<String, Rental>,
    next_id: u64,
    rent_script: VecDeque<MockRent>,
    reimage_script: VecDeque<Result<(), CloudError>>,
    launches: Vec<(Offer, Launch)>,
    reimages: Vec<(String, Launch)>,
    ended: Vec<String>,
    offers_error: Option<CloudError>,
    rentals_error: Option<CloudError>,
    end_error: Option<CloudError>,
    check_error: Option<CloudError>,
}

/// A scriptable cloud. Clones share state.
#[derive(Debug, Clone)]
pub struct MockCloud {
    kind: CloudKind,
    state: Arc<Mutex<MockState>>,
}

impl MockCloud {
    /// An empty cloud that says it is `kind`.
    #[must_use]
    pub fn new(kind: CloudKind) -> Self {
        Self {
            kind,
            state: Arc::new(Mutex::new(MockState::default())),
        }
    }

    fn lock(&self) -> MutexGuard<'_, MockState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A plausible single-GPU offer on this cloud.
    #[must_use]
    pub fn offer(&self, id: &str, gpu: &str, vram_gb: u32, hourly_usd: f64) -> Offer {
        Offer {
            cloud: self.kind,
            id: id.to_string(),
            gpu: gpu.to_string(),
            gpu_count: 1,
            host_gpu_count: None,
            vram_gb,
            cpu_cores: Some(16),
            ram_gb: Some(64),
            download_mbps: None,
            hourly_usd,
            fixed_usd: 0.0,
            region: Some("US".to_string()),
            trust: Some("secure".to_string()),
            availability: Some("high".to_string()),
            host: Some(id.to_string()),
            ask: Some(hourly_usd),
            max_hours: None,
        }
    }

    /// Replaces what [`Cloud::offers`] returns.
    pub fn set_offers(&self, offers: Vec<Offer>) {
        self.lock().offers = offers;
    }

    /// Answers one upcoming search before resuming the standing offers.
    pub fn push_offers(&self, offers: Vec<Offer>) {
        self.lock().offer_script.push_back(offers);
    }

    /// Queues the outcome of an upcoming rental. Unscripted rentals succeed.
    pub fn push_rent(&self, outcome: MockRent) {
        self.lock().rent_script.push_back(outcome);
    }

    /// Queues the outcome of an upcoming [`Cloud::reimage`]. Unscripted calls succeed.
    pub fn push_reimage(&self, outcome: Result<(), CloudError>) {
        self.lock().reimage_script.push_back(outcome);
    }

    /// Makes [`Cloud::offers`] fail until cleared with `None`.
    pub fn set_offers_error(&self, error: Option<CloudError>) {
        self.lock().offers_error = error;
    }

    /// Makes [`Cloud::rentals`] fail until cleared with `None`.
    pub fn set_rentals_error(&self, error: Option<CloudError>) {
        self.lock().rentals_error = error;
    }

    /// Makes [`Cloud::end`] fail until cleared with `None`.
    pub fn set_end_error(&self, error: Option<CloudError>) {
        self.lock().end_error = error;
    }

    /// Makes [`Cloud::check`] fail until cleared with `None`.
    pub fn set_check_error(&self, error: Option<CloudError>) {
        self.lock().check_error = error;
    }

    /// Changes the state the cloud reports for a rental.
    pub fn set_rental_state(&self, rental_id: &str, state: RentalState) {
        if let Some(rental) = self.lock().rentals.get_mut(rental_id) {
            rental.state = state;
        }
    }

    /// Makes a rental vanish from listings, as if the cloud had reclaimed it.
    pub fn vanish(&self, rental_id: &str) {
        self.lock().rentals.remove(rental_id);
    }

    /// Adds a rental the fleet did not make, to stand in for a stray.
    pub fn add_stray(&self, rental_id: &str, name: &str) {
        self.lock().rentals.insert(
            rental_id.to_string(),
            Rental {
                id: rental_id.to_string(),
                name: Some(name.to_string()),
                state: RentalState::Running,
                status: "running".to_string(),
                hourly_usd: Some(1.0),
                detail: None,
                aux: None,
            },
        );
    }

    /// Every rental attempt that reached the cloud, in order.
    #[must_use]
    pub fn launches(&self) -> Vec<(Offer, Launch)> {
        self.lock().launches.clone()
    }

    /// Every in-place image replacement that reached the cloud, in order.
    #[must_use]
    pub fn reimages(&self) -> Vec<(String, Launch)> {
        self.lock().reimages.clone()
    }

    /// IDs passed to [`Cloud::end`], in order.
    #[must_use]
    pub fn ended(&self) -> Vec<String> {
        self.lock().ended.clone()
    }

    /// Rentals the cloud still lists.
    #[must_use]
    pub fn live(&self) -> Vec<Rental> {
        self.lock().rentals.values().cloned().collect()
    }
}

#[async_trait]
impl Cloud for MockCloud {
    fn kind(&self) -> CloudKind {
        self.kind
    }

    fn caps(&self) -> CloudCaps {
        caps_of(self.kind)
    }

    async fn offers(&self, _need: &Need) -> Result<Vec<Offer>, CloudError> {
        let mut state = self.lock();
        match &state.offers_error {
            Some(error) => Err(error.clone()),
            None => Ok(state
                .offer_script
                .pop_front()
                .unwrap_or_else(|| state.offers.clone())),
        }
    }

    async fn rent(&self, offer: &Offer, launch: &Launch) -> Result<Rental, CloudError> {
        let mut state = self.lock();
        state.launches.push((offer.clone(), launch.clone()));
        let outcome = state.rent_script.pop_front().unwrap_or(MockRent::Succeed);
        if let MockRent::Fail(error) = outcome {
            return Err(error);
        }
        state.next_id += 1;
        let rental = Rental {
            id: format!("{}-{}", self.kind, state.next_id),
            // Clore keeps no names, and neither does its stand-in.
            name: caps_of(self.kind).named.then(|| launch.name.clone()),
            state: RentalState::Starting,
            status: "starting".to_string(),
            hourly_usd: Some(offer.hourly_usd),
            detail: None,
            aux: None,
        };
        state.rentals.insert(rental.id.clone(), rental.clone());
        if outcome == MockRent::SucceedButReportAmbiguous {
            return Err(CloudError::Ambiguous(
                "the mock lost the answer".to_string(),
            ));
        }
        Ok(rental)
    }

    async fn reimage(
        &self,
        rental_id: &str,
        _aux: Option<&str>,
        launch: &Launch,
    ) -> Result<Rental, CloudError> {
        if !caps_of(self.kind).reimage {
            return Err(CloudError::Rejected(format!(
                "{} does not support in-place image replacement",
                self.kind.title()
            )));
        }
        let mut state = self.lock();
        state.reimages.push((rental_id.to_string(), launch.clone()));
        if let Some(Err(error)) = state.reimage_script.pop_front() {
            return Err(error);
        }
        state.next_id += 1;
        let next_aux = (self.kind == CloudKind::Lium).then(|| format!("tpl-{}", state.next_id));
        let Some(rental) = state.rentals.get_mut(rental_id) else {
            return Err(CloudError::NoRoom(format!(
                "rental `{rental_id}` not found"
            )));
        };
        rental.state = RentalState::Starting;
        rental.status = "reimaging".to_string();
        if next_aux.is_some() {
            rental.aux = next_aux;
        }
        Ok(rental.clone())
    }

    async fn rentals(&self) -> Result<Vec<Rental>, CloudError> {
        let state = self.lock();
        match &state.rentals_error {
            Some(error) => Err(error.clone()),
            None => Ok(state.rentals.values().cloned().collect()),
        }
    }

    async fn end(&self, rental_id: &str, _aux: Option<&str>) -> Result<(), CloudError> {
        let mut state = self.lock();
        if let Some(error) = &state.end_error {
            return Err(error.clone());
        }
        state.ended.push(rental_id.to_string());
        state.rentals.remove(rental_id);
        Ok(())
    }

    async fn check(&self) -> Result<Account, CloudError> {
        match &self.lock().check_error {
            Some(error) => Err(error.clone()),
            None => Ok(Account {
                balance_usd: Some(100.0),
                note: "Mock key accepted.".to_string(),
            }),
        }
    }
}

/// A connector that hands out [`MockCloud`]s instead of real clients.
#[derive(Debug, Clone, Default)]
pub struct MockConnector {
    clouds: Arc<Mutex<HashMap<CloudKind, MockCloud>>>,
}

impl MockConnector {
    /// A connector with no clouds yet; each is created on first use.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The mock for `kind`, shared with whatever the fleet connects to.
    #[must_use]
    pub fn cloud(&self, kind: CloudKind) -> MockCloud {
        self.clouds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(kind)
            .or_insert_with(|| MockCloud::new(kind))
            .clone()
    }
}

impl CloudConnector for MockConnector {
    fn connect(
        &self,
        cloud: CloudKind,
        secret: &CloudSecret,
    ) -> Result<Arc<dyn Cloud>, CloudError> {
        if secret.api_key.trim().is_empty() {
            return Err(CloudError::Rejected("no API key is stored".to_string()));
        }
        Ok(Arc::new(self.cloud(cloud)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(name: &str) -> Launch {
        Launch {
            name: name.to_string(),
            image: "image:latest".to_string(),
            script: "echo hi".to_string(),
            env: BTreeMap::new(),
            need: Need {
                gpu_count: 1,
                min_vram_gb: 24,
                min_cpu_cores: 4,
                min_ram_gb: 16,
                disk_gb: 80,
                max_hourly_usd: 2.0,
                min_driver_cuda: None,
                min_cuda_version: None,
            },
        }
    }

    #[tokio::test]
    async fn scripted_outcomes_play_in_order() {
        let cloud = MockCloud::new(CloudKind::Runpod);
        let offer = cloud.offer("gpu-a", "RTX 4090", 24, 0.5);
        cloud.push_rent(MockRent::Fail(CloudError::NoRoom("taken".to_string())));
        cloud.push_rent(MockRent::SucceedButReportAmbiguous);

        assert!(matches!(
            cloud.rent(&offer, &launch("mr-1")).await,
            Err(CloudError::NoRoom(_))
        ));
        assert_eq!(cloud.live(), Vec::<Rental>::new());

        assert!(matches!(
            cloud.rent(&offer, &launch("mr-2")).await,
            Err(CloudError::Ambiguous(_))
        ));
        assert_eq!(cloud.live().len(), 1);

        let rental = cloud.rent(&offer, &launch("mr-3")).await.expect("rented");
        assert_eq!(rental.name.as_deref(), Some("mr-3"));
        cloud.end(&rental.id, None).await.expect("ended");
        assert_eq!(cloud.ended(), vec![rental.id]);
        assert_eq!(cloud.launches().len(), 3);
    }

    #[tokio::test]
    async fn clore_stand_in_keeps_no_names() {
        let cloud = MockCloud::new(CloudKind::Clore);
        let offer = cloud.offer("42", "RTX 4090", 24, 0.2);
        let rental = cloud.rent(&offer, &launch("mr-1")).await.expect("rented");
        assert!(rental.name.is_none());
    }
}
