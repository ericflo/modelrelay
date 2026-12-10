-- What an administrator decides for the whole site, one row per setting.
--
--   registration          'open' lets anyone make an account on /signup.
--                         Anything else, or no row, is closed: accounts are
--                         then made by an administrator. The first account
--                         can always be made, and is an administrator.
--   before_accounts_heir  The account that takes over what the relay kept
--                         before it had accounts. Set when the first account
--                         is made, removed once the relay has handed it over.
CREATE TABLE IF NOT EXISTS site_settings (
    name TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
