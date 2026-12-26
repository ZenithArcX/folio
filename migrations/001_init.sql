-- Sprint 1.1 initial schema

CREATE TABLE IF NOT EXISTS hourly_logs (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    log_date         TEXT    NOT NULL,
    hour_slot        INTEGER NOT NULL CHECK (hour_slot BETWEEN 0 AND 23),
    raw_text         TEXT    NOT NULL,
    activity         TEXT    NOT NULL,
    category         TEXT    NOT NULL,
    focus_score      INTEGER NOT NULL CHECK (focus_score BETWEEN 1 AND 10),
    distraction_mins INTEGER NOT NULL DEFAULT 0,
    energy_level     INTEGER CHECK (energy_level BETWEEN 1 AND 10),
    needs_review     INTEGER NOT NULL DEFAULT 0,
    updated_at       TEXT    NOT NULL,
    UNIQUE (log_date, hour_slot)
);

CREATE TABLE IF NOT EXISTS ideas (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at TEXT NOT NULL,
    title      TEXT NOT NULL,
    raw_idea   TEXT NOT NULL,
    tags       TEXT NOT NULL DEFAULT '',
    status     TEXT NOT NULL DEFAULT 'seed'
);

CREATE TABLE IF NOT EXISTS books (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    log_date     TEXT    NOT NULL,
    book_title   TEXT    NOT NULL,
    pages_read   INTEGER NOT NULL DEFAULT 0,
    key_takeaway TEXT    NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS wellbeing_apps (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    log_date TEXT    NOT NULL,
    app_name TEXT    NOT NULL,
    minutes  INTEGER NOT NULL,
    category TEXT    NOT NULL DEFAULT 'other',
    UNIQUE (log_date, app_name)
);
