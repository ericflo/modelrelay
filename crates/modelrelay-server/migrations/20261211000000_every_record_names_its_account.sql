-- Every API key is in an account, and a relay has no account of its own.
--
-- 0.1.15 kept a key that was placed in the relay's own account with no
-- account at all. Such a key is put in the account named 'relay', an account
-- like any other: the one that holds what a relay kept for itself before
-- every account had a name, until the first account registered on the
-- dashboard takes it over.
UPDATE server_api_keys SET account_id = 'relay' WHERE account_id IS NULL;

ALTER TABLE server_api_keys ALTER COLUMN account_id SET NOT NULL;

-- Routing settings that belonged to no account were stored under an empty
-- name. They go to the same account.
DELETE FROM server_routing_configs
    WHERE owner_scope = ''
      AND EXISTS (SELECT 1 FROM server_routing_configs WHERE owner_scope = 'relay');
UPDATE server_routing_configs SET owner_scope = 'relay' WHERE owner_scope = '';
