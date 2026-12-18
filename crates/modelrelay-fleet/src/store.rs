//! Where the fleet's records live.
//!
//! The fleet keeps its state in memory and writes every change through to a
//! [`FleetStore`]. A store is a small table of JSON records keyed by kind and
//! key, which is all the fleet needs: the in-memory and file stores are here,
//! and the server crate has one for Postgres.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The kinds of record the fleet stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    /// Fleet-wide values, such as the fleet's ID.
    Meta,
    /// A virtual model.
    Model,
    /// A cloud or Hugging Face credential.
    Credential,
    /// A scope's spending limits.
    Settings,
    /// A rented instance, live or historical.
    Instance,
    /// A line of the fleet's history.
    Event,
    /// A TTL-bounded client warm lease holding models warm.
    Lease,
}

impl RecordKind {
    /// Every kind.
    pub const ALL: [Self; 7] = [
        Self::Meta,
        Self::Model,
        Self::Credential,
        Self::Settings,
        Self::Instance,
        Self::Event,
        Self::Lease,
    ];

    /// The name the kind is stored under.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Meta => "meta",
            Self::Model => "model",
            Self::Credential => "credential",
            Self::Settings => "settings",
            Self::Instance => "instance",
            Self::Event => "event",
            Self::Lease => "lease",
        }
    }

    /// The kind stored under `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
}

/// One stored record.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredRecord {
    /// Its kind.
    pub kind: RecordKind,
    /// Its key, unique within the kind.
    pub key: String,
    /// Its body.
    pub value: Value,
}

/// A store failure, as a sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

/// A durable table of the fleet's records.
#[async_trait]
pub trait FleetStore: Send + Sync {
    /// Every record, in no particular order.
    async fn load(&self) -> Result<Vec<StoredRecord>, StoreError>;

    /// Writes a record, replacing any with the same kind and key.
    async fn put(&self, kind: RecordKind, key: &str, value: &Value) -> Result<(), StoreError>;

    /// Removes a record. One that is not there is not an error.
    async fn delete(&self, kind: RecordKind, key: &str) -> Result<(), StoreError>;
}

type Table = BTreeMap<RecordKind, BTreeMap<String, Value>>;

fn rows(table: &Table) -> Vec<StoredRecord> {
    table
        .iter()
        .flat_map(|(kind, records)| {
            records.iter().map(|(key, value)| StoredRecord {
                kind: *kind,
                key: key.clone(),
                value: value.clone(),
            })
        })
        .collect()
}

/// A store that forgets everything when the process ends.
#[derive(Debug, Default)]
pub struct MemoryFleetStore {
    table: Mutex<Table>,
}

impl MemoryFleetStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl FleetStore for MemoryFleetStore {
    async fn load(&self) -> Result<Vec<StoredRecord>, StoreError> {
        Ok(rows(
            &self.table.lock().unwrap_or_else(PoisonError::into_inner),
        ))
    }

    async fn put(&self, kind: RecordKind, key: &str, value: &Value) -> Result<(), StoreError> {
        self.table
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(kind)
            .or_default()
            .insert(key.to_string(), value.clone());
        Ok(())
    }

    async fn delete(&self, kind: RecordKind, key: &str) -> Result<(), StoreError> {
        if let Some(records) = self
            .table
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(&kind)
        {
            records.remove(key);
        }
        Ok(())
    }
}

/// A store in one JSON file, rewritten whole and swapped in on each change.
#[derive(Debug)]
pub struct FileFleetStore {
    path: PathBuf,
    table: tokio::sync::Mutex<Table>,
}

#[derive(Serialize, Deserialize)]
struct FileFormat {
    version: u32,
    records: BTreeMap<String, BTreeMap<String, Value>>,
}

impl FileFleetStore {
    /// Opens the store at `path`, reading it if it exists.
    ///
    /// # Errors
    ///
    /// Returns an error when the file exists and cannot be read or parsed.
    /// A file that is corrupt is never overwritten.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        let table = match std::fs::read_to_string(&path) {
            Ok(text) => {
                let file: FileFormat = serde_json::from_str(&text).map_err(|error| {
                    StoreError(format!("{} is not valid: {error}", path.display()))
                })?;
                file.records
                    .into_iter()
                    .filter_map(|(kind, records)| Some((RecordKind::parse(&kind)?, records)))
                    .collect()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Table::new(),
            Err(error) => {
                return Err(StoreError(format!(
                    "cannot read {}: {error}",
                    path.display()
                )));
            }
        };
        Ok(Self {
            path,
            table: tokio::sync::Mutex::new(table),
        })
    }

    async fn write(&self, table: &Table) -> Result<(), StoreError> {
        let file = FileFormat {
            version: 1,
            records: table
                .iter()
                .map(|(kind, records)| (kind.as_str().to_string(), records.clone()))
                .collect(),
        };
        let text = serde_json::to_string(&file)
            .map_err(|error| StoreError(format!("cannot encode the fleet state: {error}")))?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || write_atomically(&path, text.as_bytes()))
            .await
            .map_err(|error| StoreError(format!("the write task failed: {error}")))?
    }
}

/// Writes to a sibling file, then renames it over the target, so a crash
/// leaves either the old file or the new one. The file holds cloud keys, so
/// it is readable by its owner only.
fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    use std::io::Write as _;

    let failed =
        |error: std::io::Error| StoreError(format!("cannot write {}: {error}", path.display()));
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&temp).map_err(failed)?;
    file.write_all(bytes).map_err(failed)?;
    file.sync_all().map_err(failed)?;
    drop(file);
    std::fs::rename(&temp, path).map_err(failed)
}

#[async_trait]
impl FleetStore for FileFleetStore {
    async fn load(&self) -> Result<Vec<StoredRecord>, StoreError> {
        Ok(rows(&*self.table.lock().await))
    }

    async fn put(&self, kind: RecordKind, key: &str, value: &Value) -> Result<(), StoreError> {
        let mut table = self.table.lock().await;
        table
            .entry(kind)
            .or_default()
            .insert(key.to_string(), value.clone());
        self.write(&table).await
    }

    async fn delete(&self, kind: RecordKind, key: &str) -> Result<(), StoreError> {
        let mut table = self.table.lock().await;
        let removed = table
            .get_mut(&kind)
            .is_some_and(|records| records.remove(key).is_some());
        if removed {
            self.write(&table).await
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "modelrelay-fleet-{name}-{}-{}.json",
            std::process::id(),
            crate::secrets::random_hex(4)
        ))
    }

    #[tokio::test]
    async fn memory_store_puts_replaces_and_deletes() {
        let store = MemoryFleetStore::new();
        store
            .put(RecordKind::Model, "a", &json!(1))
            .await
            .expect("put");
        store
            .put(RecordKind::Model, "a", &json!(2))
            .await
            .expect("put");
        store
            .put(RecordKind::Event, "a", &json!(3))
            .await
            .expect("put");
        let mut loaded = store.load().await.expect("load");
        loaded.sort_by_key(|record| record.kind);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].value, json!(2));
        store.delete(RecordKind::Model, "a").await.expect("delete");
        store
            .delete(RecordKind::Model, "missing")
            .await
            .expect("delete");
        assert_eq!(store.load().await.expect("load").len(), 1);
    }

    #[tokio::test]
    async fn file_store_survives_reopening() {
        let path = temp_path("reopen");
        {
            let store = FileFleetStore::open(&path).expect("open");
            store
                .put(RecordKind::Instance, "i-1", &json!({"state": "ready"}))
                .await
                .expect("put");
            store
                .put(RecordKind::Meta, "fleet_id", &json!("abc"))
                .await
                .expect("put");
            store
                .delete(RecordKind::Meta, "fleet_id")
                .await
                .expect("delete");
        }
        let store = FileFleetStore::open(&path).expect("reopen");
        let loaded = store.load().await.expect("load");
        assert_eq!(
            loaded,
            vec![StoredRecord {
                kind: RecordKind::Instance,
                key: "i-1".to_string(),
                value: json!({"state": "ready"}),
            }]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_corrupt_file_is_refused_not_overwritten() {
        let path = temp_path("corrupt");
        std::fs::write(&path, "{ not json").expect("write");
        assert!(FileFleetStore::open(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "{ not json");
        let _ = std::fs::remove_file(&path);
    }
}
