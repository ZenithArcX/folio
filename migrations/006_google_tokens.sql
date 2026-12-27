-- Access tokens minted in the browser by Google Identity Services.
--
-- Read-only Calendar events and Tasks, plus Drive appdata for backups. One row
-- per user: refreshed tokens replace the old one, and src/google.rs deletes the
-- row when Google reports the token expired. The token never leaves the server
-- after POST /api/google/token, so it is not readable from page JavaScript.

CREATE TABLE IF NOT EXISTS google_tokens (
    user_id      TEXT PRIMARY KEY,
    access_token TEXT NOT NULL,
    expires_at   INTEGER NOT NULL,
    scope        TEXT
);
