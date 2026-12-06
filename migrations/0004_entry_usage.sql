CREATE TABLE IF NOT EXISTS entry_usage (
    entry_id       INTEGER PRIMARY KEY REFERENCES entries(id) ON DELETE CASCADE,
    open_count     INTEGER NOT NULL DEFAULT 0,
    last_opened_ms INTEGER NOT NULL
) STRICT;
