-- The account an API key belongs to. Everything the relay keeps belongs to
-- one account and is reached only by that account's keys. Every key is in
-- exactly one account. NULL here is the relay's own account, named `relay`
-- wherever an account is named: the one its admin token and worker secret
-- act for. A key is in it only when it was put there by that name.
ALTER TABLE server_api_keys ADD COLUMN IF NOT EXISTS account_id TEXT;

-- Releases before accounts kept what a key registered under the key's own
-- ID, apart from every other key. Each of those keys becomes the one key of
-- an account with that ID, so it reaches exactly what it did and nothing
-- changes hands in the upgrade.
UPDATE server_api_keys SET account_id = id::text WHERE account_id IS NULL;

CREATE INDEX IF NOT EXISTS idx_server_api_keys_account
    ON server_api_keys(account_id) WHERE revoked_at IS NULL;
