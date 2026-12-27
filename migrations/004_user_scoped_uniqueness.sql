-- Sprint 5 / multi-user isolation, part 2.
--
-- 003 added `user_id` but kept the original single-user UNIQUE constraints, so
-- a second account could not record the same hour or the same app on the same
-- day. SQLite cannot alter a UNIQUE constraint in place, so both tables are
-- rebuilt with a compound key that includes `user_id`.

CREATE TABLE hourly_logs_new (
    id               INTEGER PRIMARY KEY,
    log_date         TEXT    NOT NULL,
    hour_slot        INTEGER NOT NULL CHECK (hour_slot >= 0 AND hour_slot <= 23),
    raw_text         TEXT    NOT NULL,
    activity         TEXT    NOT NULL,
    category         TEXT    NOT NULL,
    focus_score      INTEGER NOT NULL CHECK (focus_score >= 1 AND focus_score <= 10),
    distraction_mins INTEGER NOT NULL DEFAULT 0,
    energy_level     INTEGER CHECK (energy_level >= 1 AND energy_level <= 10),
    needs_review     INTEGER NOT NULL DEFAULT 0,
    updated_at       TEXT    NOT NULL,
    user_id          TEXT    NOT NULL DEFAULT 'local',
    UNIQUE (user_id, log_date, hour_slot)
);

INSERT INTO hourly_logs_new (
    id, log_date, hour_slot, raw_text, activity, category,
    focus_score, distraction_mins, energy_level, needs_review, updated_at, user_id
)
SELECT
    id, log_date, hour_slot, raw_text, activity, category,
    focus_score, distraction_mins, energy_level, needs_review, updated_at, user_id
FROM hourly_logs;

DROP TABLE hourly_logs;
ALTER TABLE hourly_logs_new RENAME TO hourly_logs;

CREATE INDEX IF NOT EXISTS idx_hourly_logs_user_date
    ON hourly_logs (user_id, log_date);

CREATE TABLE wellbeing_apps_new (
    id       INTEGER PRIMARY KEY,
    log_date TEXT    NOT NULL,
    app_name TEXT    NOT NULL,
    minutes  INTEGER NOT NULL,
    category TEXT    NOT NULL DEFAULT 'other',
    user_id  TEXT    NOT NULL DEFAULT 'local',
    UNIQUE (user_id, log_date, app_name)
);

INSERT INTO wellbeing_apps_new (id, log_date, app_name, minutes, category, user_id)
SELECT id, log_date, app_name, minutes, category, user_id FROM wellbeing_apps;

DROP TABLE wellbeing_apps;
ALTER TABLE wellbeing_apps_new RENAME TO wellbeing_apps;

CREATE INDEX IF NOT EXISTS idx_wellbeing_apps_user_date
    ON wellbeing_apps (user_id, log_date);
