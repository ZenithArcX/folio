//! Sprint 3 / Ticket 1.3 — `GET /api/sync`
//!
//! Delta sync: returns hourly logs (optionally filtered by `updated_at`), plus
//! ideas, books and Digital Wellbeing rows, along with the server clock.

use axum::{
    extract::{Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, NaiveDate, SecondsFormat, Timelike, Utc};
use serde::{Deserialize, Serialize, Serializer};
use sqlx::{FromRow, SqlitePool};

use crate::auth::extract_user_id;
use crate::ingest::ApiError;

// ---------------------------------------------------------------------------
// Query parameters
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct SyncQuery {
    /// RFC3339 UTC timestamp; only rows touched at/after it are returned.
    #[serde(default)]
    pub since: Option<String>,
    /// `YYYY-MM-DD`; restricts the date-scoped tables to a single day.
    #[serde(default)]
    pub log_date: Option<String>,
}

// ---------------------------------------------------------------------------
// Response rows
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, FromRow)]
pub struct HourlyLogRow {
    pub id: i64,
    pub log_date: String,
    pub hour_slot: i64,
    pub raw_text: String,
    pub activity: String,
    pub category: String,
    pub focus_score: i64,
    pub distraction_mins: i64,
    pub energy_level: Option<i64>,
    /// Stored as INTEGER; emitted as a JSON bool.
    #[serde(serialize_with = "serialize_needs_review")]
    pub needs_review: i64,
    pub updated_at: String,
}

#[derive(Debug, Serialize, FromRow)]
pub struct IdeaRow {
    pub id: i64,
    pub created_at: String,
    pub title: String,
    pub raw_idea: String,
    pub tags: String,
    pub status: String,
}

#[derive(Debug, Serialize, FromRow)]
pub struct BookRow {
    pub id: i64,
    pub log_date: String,
    pub book_title: String,
    pub pages_read: i64,
    pub key_takeaway: String,
}

#[derive(Debug, Serialize, FromRow)]
pub struct WellbeingAppRow {
    pub id: i64,
    pub log_date: String,
    pub app_name: String,
    pub minutes: i64,
    pub category: String,
}

#[derive(Debug, Serialize)]
pub struct SyncResponse {
    pub server_time: String,
    pub hourly_logs: Vec<HourlyLogRow>,
    pub ideas: Vec<IdeaRow>,
    pub books: Vec<BookRow>,
    pub wellbeing_apps: Vec<WellbeingAppRow>,
}

fn serialize_needs_review<S>(value: &i64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_bool(*value != 0)
}

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

pub async fn get_sync(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    Query(params): Query<SyncQuery>,
) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    match handle(pool, user_id, params).await {
        Ok(json) => json.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn handle(
    pool: SqlitePool,
    user_id: String,
    params: SyncQuery,
) -> Result<Json<SyncResponse>, ApiError> {
    let since = normalize_since(params.since.as_deref())?;
    let log_date = normalize_log_date(params.log_date.as_deref())?;

    let hourly_logs: Vec<HourlyLogRow> = sqlx::query_as(
        "SELECT id, log_date, hour_slot, raw_text, activity, category, focus_score,
                distraction_mins, energy_level, needs_review, updated_at
         FROM hourly_logs
         WHERE user_id = ?1
           AND (?2 IS NULL OR updated_at >= ?2)
           AND (?3 IS NULL OR log_date = ?3)
         ORDER BY log_date DESC, hour_slot DESC",
    )
    .bind(user_id.as_str())
    .bind(since.as_deref())
    .bind(log_date.as_deref())
    .fetch_all(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load hourly_logs: {err}")))?;

    let ideas: Vec<IdeaRow> = sqlx::query_as(
        "SELECT id, created_at, title, raw_idea, tags, status
         FROM ideas
         WHERE user_id = ?1
           AND (?2 IS NULL OR created_at >= ?2)
         ORDER BY id DESC",
    )
    .bind(user_id.as_str())
    .bind(since.as_deref())
    .fetch_all(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load ideas: {err}")))?;

    let books: Vec<BookRow> = sqlx::query_as(
        "SELECT id, log_date, book_title, pages_read, key_takeaway
         FROM books
         WHERE user_id = ?1
           AND (?2 IS NULL OR log_date = ?2)
         ORDER BY log_date DESC, id DESC",
    )
    .bind(user_id.as_str())
    .bind(log_date.as_deref())
    .fetch_all(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load books: {err}")))?;

    let wellbeing_apps: Vec<WellbeingAppRow> = sqlx::query_as(
        "SELECT id, log_date, app_name, minutes, category
         FROM wellbeing_apps
         WHERE user_id = ?1
           AND (?2 IS NULL OR log_date = ?2)
         ORDER BY log_date DESC, app_name ASC",
    )
    .bind(user_id.as_str())
    .bind(log_date.as_deref())
    .fetch_all(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load wellbeing_apps: {err}")))?;

    Ok(Json(SyncResponse {
        server_time: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        hourly_logs,
        ideas,
        books,
        wellbeing_apps,
    }))
}

// ---------------------------------------------------------------------------
// Input normalisation
//
// `updated_at` / `created_at` are written as whole-second `...Z` RFC3339, so a
// comparable `since` is produced by dropping sub-second precision and
// forcing the UTC `Z` suffix.
// ---------------------------------------------------------------------------

fn normalize_since(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let raw = match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(raw) => raw,
        None => return Ok(None),
    };

    let parsed = DateTime::parse_from_rfc3339(raw).map_err(|_| {
        ApiError::bad_request(
            "`since` must be an RFC3339 timestamp, e.g. 2024-05-01T10:00:00Z",
        )
    })?;

    let utc = parsed.with_timezone(&Utc);
    let whole_seconds = utc.with_nanosecond(0).unwrap_or(utc);

    Ok(Some(
        whole_seconds.to_rfc3339_opts(SecondsFormat::Secs, true),
    ))
}

fn normalize_log_date(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let raw = match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(raw) => raw,
        None => return Ok(None),
    };

    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map(|date| Some(date.format("%Y-%m-%d").to_string()))
        .map_err(|_| ApiError::bad_request("`log_date` must be in YYYY-MM-DD format"))
}
