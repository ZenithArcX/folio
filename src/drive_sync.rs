//! Per-user Google Drive `appDataFolder` JSON backup.
//!
//! `POST /api/drive/backup` gathers the caller's own rows, serialises them as
//! one compact JSON document and uploads it as `life_sys_backup.json` into the
//! user's private Drive application data folder (`drive.appdata` scope).
//!
//! Nothing is persisted server-side: the access token is used for the duration
//! of the request and then dropped, and screenshots are never included.

use std::sync::OnceLock;
use std::time::Duration;

use axum::{
    extract::{rejection::JsonRejection, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::auth::extract_user_id;
use crate::ingest::{truncate_chars, ApiError};
use crate::notes::NoteRow;
use crate::sync::{BookRow, HourlyLogRow, IdeaRow, WellbeingAppRow};

/// Name of the single backup document kept in `appDataFolder`.
const FILE_NAME: &str = "life_sys_backup.json";

/// MIME type of both the metadata part and the uploaded document.
const JSON_MIME: &str = "application/json";

const DRIVE_FILES_ENDPOINT: &str = "https://www.googleapis.com/drive/v3/files";
const DRIVE_UPLOAD_ENDPOINT: &str = "https://www.googleapis.com/upload/drive/v3/files";

/// Upper bound on a Google OAuth access token; anything longer is rejected.
const MAX_ACCESS_TOKEN_LEN: usize = 4096;

/// Per-request timeout applied to every Drive call.
const DRIVE_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Request / response bodies
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct BackupRequest {
    /// Google OAuth access token scoped to `drive.appdata`.
    pub access_token: String,
}

#[derive(Debug, Serialize)]
pub struct BackupResponse {
    pub status: &'static str,
    /// Drive id of the created or replaced `life_sys_backup.json`.
    pub file_id: String,
    /// Size of the uploaded document in bytes.
    pub bytes: u64,
}

// ---------------------------------------------------------------------------
// `POST /api/drive/backup`
// ---------------------------------------------------------------------------

pub async fn backup(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    payload: Result<Json<BackupRequest>, JsonRejection>,
) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    match handle_backup(pool, user_id, payload).await {
        Ok(json) => json.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn handle_backup(
    pool: SqlitePool,
    user_id: String,
    payload: Result<Json<BackupRequest>, JsonRejection>,
) -> Result<Json<BackupResponse>, ApiError> {
    let Json(req) = payload.map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;

    let access_token = req.access_token.trim();
    if access_token.is_empty() {
        return Err(ApiError::bad_request(
            "`access_token` must be a non-empty string",
        ));
    }
    if access_token.len() > MAX_ACCESS_TOKEN_LEN {
        return Err(ApiError::bad_request("`access_token` is too long"));
    }

    let document = collect_document(&pool, user_id.as_str()).await?;
    let body = serde_json::to_vec(&document)
        .map_err(|err| ApiError::internal(format!("failed to encode backup JSON: {err}")))?;

    let client = http_client()?;
    let existing_id = find_existing_file(client, access_token).await?;
    let file_id = upload_backup(client, access_token, existing_id.as_deref(), &body).await?;

    Ok(Json(BackupResponse {
        status: "ok",
        file_id,
        bytes: body.len() as u64,
    }))
}

/// Loads the caller's rows and shapes them into the backup document.
///
/// The column lists match the `FromRow` structs used by `notes.rs`, so the
/// decode here is guaranteed to succeed wherever `GET /api/day` succeeds.
async fn collect_document(pool: &SqlitePool, user_id: &str) -> Result<Value, ApiError> {
    let hourly_logs: Vec<HourlyLogRow> = sqlx::query_as(
        "SELECT id, log_date, hour_slot, raw_text, activity, category, focus_score,
                distraction_mins, energy_level, needs_review, updated_at
         FROM hourly_logs
         WHERE user_id = ?1
         ORDER BY log_date ASC, hour_slot ASC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load hourly_logs: {err}")))?;

    let ideas: Vec<IdeaRow> = sqlx::query_as(
        "SELECT id, created_at, title, raw_idea, tags, status
         FROM ideas
         WHERE user_id = ?1
         ORDER BY created_at ASC, id ASC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load ideas: {err}")))?;

    let books: Vec<BookRow> = sqlx::query_as(
        "SELECT id, log_date, book_title, pages_read, key_takeaway
         FROM books
         WHERE user_id = ?1
         ORDER BY log_date ASC, id ASC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load books: {err}")))?;

    let notes: Vec<NoteRow> = sqlx::query_as(
        "SELECT id, log_date, title, raw_content, summary, tags, is_memory, created_at, updated_at
         FROM notes
         WHERE user_id = ?1
         ORDER BY log_date ASC, id ASC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load notes: {err}")))?;

    let wellbeing_apps: Vec<WellbeingAppRow> = sqlx::query_as(
        "SELECT id, log_date, app_name, minutes, category
         FROM wellbeing_apps
         WHERE user_id = ?1
         ORDER BY log_date ASC, app_name ASC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load wellbeing_apps: {err}")))?;

    let generated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);

    Ok(json!({
        "schema_version": 1,
        "generated_at": generated_at,
        "hourly_logs": hourly_logs,
        "ideas": ideas,
        "books": books,
        "notes": notes,
        "wellbeing_apps": wellbeing_apps,
    }))
}

// ---------------------------------------------------------------------------
// Drive v3
// ---------------------------------------------------------------------------

/// Shared `reqwest` client; built once and reused across requests.
fn http_client() -> Result<&'static reqwest::Client, ApiError> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

    match CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(DRIVE_TIMEOUT)
            .build()
            .map_err(|err| err.to_string())
    }) {
        Ok(client) => Ok(client),
        Err(message) => Err(ApiError::internal(format!(
            "failed to build the HTTP client: {message}"
        ))),
    }
}

/// Looks for `life_sys_backup.json` in the caller's `appDataFolder`.
async fn find_existing_file(
    client: &reqwest::Client,
    access_token: &str,
) -> Result<Option<String>, ApiError> {
    let response = client
        .get(DRIVE_FILES_ENDPOINT)
        .query(&[
            ("spaces", "appDataFolder"),
            ("q", "name = 'life_sys_backup.json' and trashed = false"),
            ("fields", "files(id)"),
            ("pageSize", "1"),
        ])
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|err| ApiError::upstream(format!("Drive lookup failed: {err}")))?;

    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|err| ApiError::upstream(format!("Drive lookup body unreadable: {err}")))?;

    if !status.is_success() {
        return Err(ApiError::upstream(format!(
            "Drive lookup returned {status}: {}",
            truncate_chars(&text, 200)
        )));
    }

    let parsed: Value = serde_json::from_str(&text)
        .map_err(|err| ApiError::upstream(format!("Drive lookup returned unexpected JSON: {err}")))?;

    Ok(parsed
        .get("files")
        .and_then(Value::as_array)
        .and_then(|files| files.first())
        .and_then(|file| file.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string))
}

/// Creates or replaces the backup via a `multipart/related` upload.
///
/// `existing_id` selects a `PATCH` (replace contents) instead of a `POST`
/// (create in `appDataFolder`), so repeated backups never duplicate the file.
async fn upload_backup(
    client: &reqwest::Client,
    access_token: &str,
    existing_id: Option<&str>,
    body: &[u8],
) -> Result<String, ApiError> {
    let metadata = match existing_id {
        Some(_) => json!({
            "name": FILE_NAME,
            "mimeType": JSON_MIME,
        }),
        None => json!({
            "name": FILE_NAME,
            "mimeType": JSON_MIME,
            "parents": ["appDataFolder"],
        }),
    };

    let metadata_bytes = serde_json::to_vec(&metadata)
        .map_err(|err| ApiError::internal(format!("failed to encode upload metadata: {err}")))?;

    let boundary = unique_boundary(body);
    let multipart = encode_multipart(&boundary, &metadata_bytes, body);

    let url = match existing_id {
        Some(id) => format!("{DRIVE_UPLOAD_ENDPOINT}/{id}"),
        None => DRIVE_UPLOAD_ENDPOINT.to_string(),
    };

    let request = match existing_id {
        Some(_) => client.patch(&url),
        None => client.post(&url),
    };

    let response = request
        .query(&[("uploadType", "multipart"), ("fields", "id")])
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/related; boundary={boundary}"),
        )
        .bearer_auth(access_token)
        .body(multipart)
        .send()
        .await
        .map_err(|err| ApiError::upstream(format!("Drive upload failed: {err}")))?;

    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|err| ApiError::upstream(format!("Drive upload body unreadable: {err}")))?;

    if !status.is_success() {
        return Err(ApiError::upstream(format!(
            "Drive upload returned {status}: {}",
            truncate_chars(&text, 200)
        )));
    }

    let parsed: Value = serde_json::from_str(&text).map_err(|err| {
        ApiError::upstream(format!("Drive upload returned unexpected JSON: {err}"))
    })?;

    parsed
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ApiError::upstream("Drive upload response had no file id"))
}

/// Assembles the `multipart/related` payload Drive expects for `uploadType=multipart`.
fn encode_multipart(boundary: &str, metadata: &[u8], body: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(body.len() + metadata.len() + 256);

    payload.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    payload.extend_from_slice(b"Content-Type: application/json; charset=UTF-8\r\n\r\n");
    payload.extend_from_slice(metadata);
    payload.extend_from_slice(b"\r\n");

    payload.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    payload.extend_from_slice(b"Content-Type: application/json; charset=UTF-8\r\n\r\n");
    payload.extend_from_slice(body);
    payload.extend_from_slice(b"\r\n");

    payload.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    payload
}

/// Picks a multipart boundary that does not occur in `body`.
fn unique_boundary(body: &[u8]) -> String {
    let mut boundary = format!(
        "life_sys_backup_{}_{}",
        Utc::now().timestamp_millis(),
        std::process::id()
    );

    while contains_bytes(body, boundary.as_bytes()) {
        boundary.push('x');
    }

    boundary
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    needle.len() <= haystack.len() && haystack.windows(needle.len()).any(|window| window == needle)
}
