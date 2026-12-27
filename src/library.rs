//! Manual Library entries.
//!
//! `POST /api/ideas`  free-form idea      -> `ideas`
//! `POST /api/books`  reading update      -> `books`
//!
//! Both handlers are scoped to the authenticated `user_id` and honour an
//! optional `log_date` (`YYYY-MM-DD`), defaulting to today in Asia/Kolkata.
//! `books` stores that date directly; `ideas` has no `log_date` column, so a
//! backdated idea is stamped inside the chosen Kolkata day (see
//! [`idea_created_at`]).

use axum::{
    extract::{rejection::JsonRejection, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::Value;
use sqlx::SqlitePool;

use crate::auth::extract_user_id;
use crate::ingest::{resolve_log_date, truncate_chars, ApiError};
use crate::sync::{BookRow, IdeaRow};

/// Longest title stored for an idea.
const IDEA_TITLE_CHARS: usize = 200;

/// Longest book title stored.
const BOOK_TITLE_CHARS: usize = 200;

// ---------------------------------------------------------------------------
// `POST /api/ideas`
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub(crate) struct CreateIdeaRequest {
    /// Optional headline; derived from `raw_idea` when blank.
    #[serde(default)]
    title: Option<String>,
    /// The idea body (or the whole text when `title` is omitted).
    #[serde(default)]
    raw_idea: Option<String>,
    /// Optional comma-separated tags.
    #[serde(default)]
    tags: Option<String>,
    /// Optional `YYYY-MM-DD`; defaults to today in Asia/Kolkata.
    #[serde(default)]
    log_date: Option<String>,
}

pub(crate) async fn post_idea(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    payload: Result<Json<CreateIdeaRequest>, JsonRejection>,
) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    match handle_idea(pool, user_id, payload).await {
        Ok(json) => json.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn handle_idea(
    pool: SqlitePool,
    user_id: String,
    payload: Result<Json<CreateIdeaRequest>, JsonRejection>,
) -> Result<Json<IdeaRow>, ApiError> {
    let Json(req) = payload.map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;

    let provided_title = req.title.as_deref().map(str::trim).unwrap_or("");
    let provided_body = req.raw_idea.as_deref().map(str::trim).unwrap_or("");

    if provided_title.is_empty() && provided_body.is_empty() {
        return Err(ApiError::bad_request(
            "`raw_idea` must be a non-empty string",
        ));
    }

    let raw_idea = if provided_body.is_empty() {
        provided_title
    } else {
        provided_body
    };

    let title = if provided_title.is_empty() {
        truncate_chars(raw_idea, 80).to_string()
    } else {
        truncate_chars(provided_title, IDEA_TITLE_CHARS).to_string()
    };

    let log_date = resolve_log_date(req.log_date.as_deref())?;
    let created_at = idea_created_at(&log_date)?;
    let tags = req.tags.as_deref().map(str::trim).unwrap_or("");

    let inserted = sqlx::query(
        "INSERT INTO ideas (created_at, title, raw_idea, tags, status, user_id)
         VALUES (?1, ?2, ?3, ?4, 'seed', ?5)",
    )
    .bind(&created_at)
    .bind(&title)
    .bind(raw_idea)
    .bind(tags)
    .bind(user_id.as_str())
    .execute(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to insert idea: {err}")))?;

    let idea_id = inserted.last_insert_rowid();

    let row: IdeaRow = sqlx::query_as(
        "SELECT id, created_at, title, raw_idea, tags, status
         FROM ideas
         WHERE id = ?1 AND user_id = ?2",
    )
    .bind(idea_id)
    .bind(user_id.as_str())
    .fetch_one(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to read back idea {idea_id}: {err}")))?;

    Ok(Json(row))
}

/// Timestamp stored in `ideas.created_at`.
///
/// `ideas` has no `log_date` column: `GET /api/day` selects ideas whose
/// `created_at` falls inside the Kolkata day, so a backdated idea is stamped
/// 12:00 IST (06:30 UTC) on that date. Today's ideas keep the real clock so the
/// diary order stays truthful.
fn idea_created_at(log_date: &str) -> Result<String, ApiError> {
    let today = resolve_log_date(None)?;

    if log_date == today.as_str() {
        return Ok(Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true));
    }

    Ok(format!("{log_date}T06:30:00Z"))
}

// ---------------------------------------------------------------------------
// `POST /api/books`
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub(crate) struct CreateBookRequest {
    /// Required book title.
    #[serde(default)]
    book_title: Option<String>,
    /// Optional page count; numbers and numeric strings are both accepted.
    #[serde(default)]
    pages_read: Option<Value>,
    /// Optional takeaway / notes.
    #[serde(default)]
    key_takeaway: Option<String>,
    /// Optional `YYYY-MM-DD`; defaults to today in Asia/Kolkata.
    #[serde(default)]
    log_date: Option<String>,
}

pub(crate) async fn post_book(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    payload: Result<Json<CreateBookRequest>, JsonRejection>,
) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    match handle_book(pool, user_id, payload).await {
        Ok(json) => json.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn handle_book(
    pool: SqlitePool,
    user_id: String,
    payload: Result<Json<CreateBookRequest>, JsonRejection>,
) -> Result<Json<BookRow>, ApiError> {
    let Json(req) = payload.map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;

    let book_title = req.book_title.as_deref().map(str::trim).unwrap_or("");
    if book_title.is_empty() {
        return Err(ApiError::bad_request(
            "`book_title` must be a non-empty string",
        ));
    }

    let log_date = resolve_log_date(req.log_date.as_deref())?;
    let pages_read = pages_from(req.pages_read.as_ref()).unwrap_or(0);
    let takeaway = req.key_takeaway.as_deref().map(str::trim).unwrap_or("");

    let inserted = sqlx::query(
        "INSERT INTO books (log_date, book_title, pages_read, key_takeaway, user_id)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(&log_date)
    .bind(truncate_chars(book_title, BOOK_TITLE_CHARS))
    .bind(pages_read)
    .bind(takeaway)
    .bind(user_id.as_str())
    .execute(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to insert book: {err}")))?;

    let book_id = inserted.last_insert_rowid();

    let row: BookRow = sqlx::query_as(
        "SELECT id, log_date, book_title, pages_read, key_takeaway
         FROM books
         WHERE id = ?1 AND user_id = ?2",
    )
    .bind(book_id)
    .bind(user_id.as_str())
    .fetch_one(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to read back book {book_id}: {err}")))?;

    Ok(Json(row))
}

/// Coerces `pages_read` (number or numeric string) into a non-negative count.
fn pages_from(value: Option<&Value>) -> Option<i64> {
    let value = value?;

    let number = match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }?;

    Some(number.max(0))
}
