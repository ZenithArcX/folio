CREATE TABLE IF NOT EXISTS users (
    user_id     TEXT PRIMARY KEY,
    email       TEXT NOT NULL,
    name        TEXT NOT NULL DEFAULT '',
    picture_url TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL,
    last_login  TEXT NOT NULL
);

ALTER TABLE hourly_logs    ADD COLUMN user_id TEXT NOT NULL DEFAULT 'local';
ALTER TABLE ideas          ADD COLUMN user_id TEXT NOT NULL DEFAULT 'local';
ALTER TABLE books          ADD COLUMN user_id TEXT NOT NULL DEFAULT 'local';
ALTER TABLE wellbeing_apps ADD COLUMN user_id TEXT NOT NULL DEFAULT 'local';
ALTER TABLE notes          ADD COLUMN user_id TEXT NOT NULL DEFAULT 'local';

CREATE INDEX IF NOT EXISTS idx_hourly_logs_user_date    ON hourly_logs(user_id, log_date);
CREATE INDEX IF NOT EXISTS idx_ideas_user_date          ON ideas(user_id, created_at);
CREATE INDEX IF NOT EXISTS idx_books_user_date          ON books(user_id, log_date);
CREATE INDEX IF NOT EXISTS idx_wellbeing_apps_user_date ON wellbeing_apps(user_id, log_date);
CREATE INDEX IF NOT EXISTS idx_notes_user_date          ON notes(user_id, log_date);
