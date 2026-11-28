-- The outcome of every paid model call: circuit breaking, accounts disabled for the day and health are all computed from here, and survive restarts.
CREATE TABLE provider_calls (id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL, model TEXT NOT NULL,
  error_kind TEXT,          -- NULL = success; otherwise same as jobs.error_kind
  created_at TEXT NOT NULL);
CREATE INDEX provider_calls_account ON provider_calls(account_id, created_at);
