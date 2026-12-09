-- The GPU fleet's state: virtual models, cloud keys (sealed), settings,
-- rented instances and the event log, one JSON record each.
CREATE TABLE IF NOT EXISTS server_fleet_records (
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    body JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (kind, key)
);
