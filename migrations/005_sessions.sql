-- Persistent login sessions (survive `cargo run` restarts and act as the
-- revocation list for signed cookies).
--
-- `user_id` is TEXT, not INTEGER: Google's `sub` is a 21-digit identifier that
-- overflows i64, and every other table stores `user_id` as TEXT.
-- `expires_at` is a Unix timestamp in seconds (UTC).

CREATE TABLE IF NOT EXISTS sessions (
    token      TEXT PRIMARY KEY,
    user_id    TEXT    NOT NULL,
    expires_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sessions_user_id ON sessions (user_id);
CREATE INDEX IF NOT EXISTS idx_sessions_expires_at ON sessions (expires_at);
