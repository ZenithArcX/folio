-- Sprint 4 / Ticket 1.5 — free-form notes and memories

CREATE TABLE IF NOT EXISTS notes (
    id          INTEGER PRIMARY KEY,
    log_date    TEXT NOT NULL,
    title       TEXT NOT NULL DEFAULT '',
    raw_content TEXT NOT NULL,
    summary     TEXT NOT NULL DEFAULT '',
    tags        TEXT NOT NULL DEFAULT '',
    is_memory   INTEGER NOT NULL DEFAULT 0,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_notes_log_date ON notes (log_date);
CREATE INDEX IF NOT EXISTS idx_notes_created_at ON notes (created_at);
