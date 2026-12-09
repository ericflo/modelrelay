//! `PostgreSQL` storage for the GPU fleet's records.
//!
//! The fleet keeps its state in memory and writes each change through to a
//! [`FleetStore`]; this one is a single table of JSON records, used whenever
//! the server runs with `DATABASE_URL`.

use async_trait::async_trait;
use modelrelay_fleet::{FleetStore, RecordKind, StoreError, StoredRecord};
use serde_json::Value;

/// The fleet's records in the `server_fleet_records` table.
#[derive(Debug, Clone)]
pub struct PostgresFleetStore {
    pool: sqlx::PgPool,
}

impl PostgresFleetStore {
    #[must_use]
    pub const fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }
}

fn failed(error: &sqlx::Error) -> StoreError {
    StoreError(error.to_string())
}

#[async_trait]
impl FleetStore for PostgresFleetStore {
    async fn load(&self) -> Result<Vec<StoredRecord>, StoreError> {
        let rows: Vec<(String, String, Value)> =
            sqlx::query_as("SELECT kind, key, body FROM server_fleet_records")
                .fetch_all(&self.pool)
                .await
                .map_err(|error| failed(&error))?;
        Ok(rows
            .into_iter()
            .filter_map(|(kind, key, value)| {
                // A kind this version does not know was written by a newer one.
                let kind = RecordKind::parse(&kind)?;
                Some(StoredRecord { kind, key, value })
            })
            .collect())
    }

    async fn put(&self, kind: RecordKind, key: &str, value: &Value) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO server_fleet_records (kind, key, body, updated_at) \
             VALUES ($1, $2, $3, now()) \
             ON CONFLICT (kind, key) \
             DO UPDATE SET body = EXCLUDED.body, updated_at = now()",
        )
        .bind(kind.as_str())
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await
        .map_err(|error| failed(&error))?;
        Ok(())
    }

    async fn delete(&self, kind: RecordKind, key: &str) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM server_fleet_records WHERE kind = $1 AND key = $2")
            .bind(kind.as_str())
            .bind(key)
            .execute(&self.pool)
            .await
            .map_err(|error| failed(&error))?;
        Ok(())
    }
}
