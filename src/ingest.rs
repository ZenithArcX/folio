//! Sprint 2 / Ticket 1.2 — `POST /api/log`
//! Sprint 3 / Ticket 1.3 — `POST /api/wellbeing-screenshot`
//!
//! Free-form day notes / Digital Wellbeing screenshots -> Gemini structured
//! JSON extraction -> SQLite persistence.

use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::Duration;

use axum::{
    extract::{rejection::JsonRejection, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::auth::extract_user_id;

/// Asia/Kolkata is a fixed UTC+05:30 offset (no DST).
const KOLKATA_OFFSET_SECS: i64 = 19_800;

/// Used when `GEMINI_MODEL` is unset or blank.
const DEFAULT_MODEL: &str = "gemini-3.5-flash-lite";

const GEMINI_ENDPOINT: &str = "https://generativelanguage.googleapis.com/v1beta/models";

/// Upper bound for the TCP/TLS handshake with Gemini.
const UPSTREAM_CONNECT_TIMEOUT_SECS: u64 = 5;

/// Upper bound for a single Gemini request, including the response body.
const UPSTREAM_TIMEOUT_SECS: u64 = 25;

/// Delay before retry N: 250ms, then 750ms.
const RETRY_BACKOFF_MS: [u64; 2] = [250, 750];

/// One initial attempt plus one attempt per backoff entry.
const MAX_ATTEMPTS: usize = RETRY_BACKOFF_MS.len() + 1;

/// Longest error excerpt forwarded to logs or clients.
const ERROR_EXCERPT_CHARS: usize = 200;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Failure that always renders as `{ "error": "..." }`.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: message.into(),
        }
    }

    pub(crate) fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: message.into(),
        }
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.into(),
        }
    }

    pub(crate) fn upstream(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            message: message.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            tracing::error!(status = %self.status, "request failed: {}", self.message);
        } else {
            tracing::warn!(status = %self.status, "request rejected: {}", self.message);
        }

        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

// ---------------------------------------------------------------------------
// Request / response types (`POST /api/log`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct LogRequest {
    /// Required, non-empty free-form note about the day.
    pub text: String,
    /// Optional `YYYY-MM-DD`; defaults to today in Asia/Kolkata.
    #[serde(default)]
    pub log_date: Option<String>,
    /// Optional RFC3339 / ISO timestamp; defaults to now in Asia/Kolkata.
    #[serde(default)]
    pub current_local_time: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct LogResponse {
    pub log_date: String,
    pub upserted_hours: u32,
    pub ideas_added: u32,
    pub books_added: u32,
    pub summary: String,
}

// ---------------------------------------------------------------------------
// Request / response types (`POST /api/wellbeing-screenshot`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct WellbeingScreenshotRequest {
    /// Required, non-empty base64 payload (a `data:...;base64,` prefix is tolerated).
    pub image_base64: String,
    /// Optional MIME type; defaults to `image/png`.
    #[serde(default)]
    pub mime_type: Option<String>,
    /// Optional `YYYY-MM-DD`; defaults to today in Asia/Kolkata.
    #[serde(default)]
    pub log_date: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WellbeingAppEntry {
    #[serde(default)]
    pub app_name: String,
    #[serde(default, deserialize_with = "de_minutes")]
    pub minutes: u32,
    #[serde(default = "default_category")]
    pub category: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WellbeingPayload {
    #[serde(default)]
    pub apps: Vec<WellbeingAppEntry>,
}

#[derive(Debug, Serialize)]
pub struct WellbeingScreenshotResponse {
    pub log_date: String,
    pub apps_upserted: u32,
    pub apps: Vec<WellbeingAppEntry>,
}

// ---------------------------------------------------------------------------
// Extraction model (the shape Gemini is asked to return)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HourlyEntry {
    #[serde(deserialize_with = "de_hour_slot")]
    pub hour_slot: u8,
    #[serde(default)]
    pub activity: String,
    #[serde(default = "default_category")]
    pub category: String,
    #[serde(default = "default_focus_score", deserialize_with = "de_focus_score")]
    pub focus_score: u8,
    #[serde(default, deserialize_with = "de_distraction_mins")]
    pub distraction_mins: u32,
    #[serde(default, deserialize_with = "de_optional_energy")]
    pub energy_level: Option<u8>,
    #[serde(default)]
    pub needs_review: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdeaEntry {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub raw_idea: String,
    #[serde(default)]
    pub tags: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookEntry {
    #[serde(default)]
    pub book_title: String,
    #[serde(default, deserialize_with = "de_pages_read")]
    pub pages_read: u32,
    #[serde(default)]
    pub key_takeaway: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestPayload {
    #[serde(default)]
    pub hourly_logs: Vec<HourlyEntry>,
    #[serde(default)]
    pub ideas: Vec<IdeaEntry>,
    #[serde(default)]
    pub books: Vec<BookEntry>,
    #[serde(default)]
    pub summary: String,
}

// ---------------------------------------------------------------------------
// Lenient, clamping deserializers
//
// The model occasionally emits `"9"` instead of `9`, or drifts a focus score to
// 12. We coerce and clamp here so no value can ever violate the CHECK
// constraints declared in `migrations/001_init.sql`.
// ---------------------------------------------------------------------------

fn default_category() -> String {
    "other".to_string()
}

fn default_focus_score() -> u8 {
    5
}

fn value_to_i64<E>(value: &Value) -> Result<i64, E>
where
    E: serde::de::Error,
{
    match value {
        Value::Number(number) => number
            .as_i64()
            .ok_or_else(|| E::custom("expected an integer, got a non-integer number")),
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .map_err(|_| E::custom("expected an integer, got an unparsable string")),
        other => Err(E::custom(format!("expected an integer, got {other}"))),
    }
}

fn de_i64_flexible<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    value_to_i64::<D::Error>(&value)
}

fn de_hour_slot<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(de_i64_flexible(deserializer)?.clamp(0, 23) as u8)
}

fn de_focus_score<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(de_i64_flexible(deserializer)?.clamp(1, 10) as u8)
}

fn de_distraction_mins<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(de_i64_flexible(deserializer)?.clamp(0, i64::from(u32::MAX)) as u32)
}

fn de_minutes<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    de_distraction_mins(deserializer)
}

fn de_pages_read<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(de_i64_flexible(deserializer)?.clamp(0, i64::from(u32::MAX)) as u32)
}

fn de_optional_energy<'de, D>(deserializer: D) -> Result<Option<u8>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(value_to_i64::<D::Error>(&value)?.clamp(1, 10) as u8))
}

// ---------------------------------------------------------------------------
// Shared Gemini configuration
// ---------------------------------------------------------------------------

/// Resolves `(api_key, model)` from the environment.
pub(crate) fn gemini_config() -> Result<(String, String), ApiError> {
    let api_key = std::env::var("GEMINI_API_KEY")
        .map_err(|_| ApiError::internal("missing Gemini API key: set GEMINI_API_KEY"))?;
    let api_key = api_key.trim().to_string();
    if api_key.is_empty() {
        return Err(ApiError::internal(
            "GEMINI_API_KEY is configured but empty; set a real key",
        ));
    }

    let model = std::env::var("GEMINI_MODEL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());

    Ok((api_key, model))
}

// ---------------------------------------------------------------------------
// Handler — POST /api/log
// ---------------------------------------------------------------------------

pub async fn post_log(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    payload: Result<Json<LogRequest>, JsonRejection>,
) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    match handle(pool, user_id, payload).await {
        Ok(json) => json.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn handle(
    pool: SqlitePool,
    user_id: String,
    payload: Result<Json<LogRequest>, JsonRejection>,
) -> Result<Json<LogResponse>, ApiError> {
    let Json(req) = payload.map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;

    let text = req.text.trim();
    if text.is_empty() {
        return Err(ApiError::bad_request("`text` must be a non-empty string"));
    }

    let (log_date, local_time) = resolve_times(
        req.log_date.as_deref(),
        req.current_local_time.as_deref(),
    )?;

    let (api_key, model) = gemini_config()?;

    let payload = extract(&api_key, &model, &log_date, &local_time, text).await?;

    let (upserted_hours, ideas_added, books_added) =
        persist(&pool, &user_id, &log_date, text, &payload).await?;

    Ok(Json(LogResponse {
        log_date,
        upserted_hours,
        ideas_added,
        books_added,
        summary: payload.summary.trim().to_string(),
    }))
}

// ---------------------------------------------------------------------------
// Handler — POST /api/wellbeing-screenshot
// ---------------------------------------------------------------------------

pub async fn post_wellbeing_screenshot(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    payload: Result<Json<WellbeingScreenshotRequest>, JsonRejection>,
) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    match handle_wellbeing(pool, user_id, payload).await {
        Ok(json) => json.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn handle_wellbeing(
    pool: SqlitePool,
    user_id: String,
    payload: Result<Json<WellbeingScreenshotRequest>, JsonRejection>,
) -> Result<Json<WellbeingScreenshotResponse>, ApiError> {
    let Json(req) = payload.map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;

    let image_data = strip_data_url_prefix(req.image_base64.trim());
    if image_data.is_empty() {
        return Err(ApiError::bad_request(
            "`image_base64` must be a non-empty base64 string",
        ));
    }

    let mime_type = req
        .mime_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("image/png")
        .to_ascii_lowercase();

    if !mime_type.starts_with("image/") {
        return Err(ApiError::bad_request(
            "`mime_type` must be an image/* MIME type, e.g. image/png",
        ));
    }

    let log_date = resolve_log_date(req.log_date.as_deref())?;

    let (api_key, model) = gemini_config()?;

    let payload =
        extract_wellbeing(&api_key, &model, &log_date, &mime_type, image_data).await?;

    let (apps_upserted, apps) = persist_wellbeing(&pool, &user_id, &log_date, &payload).await?;

    Ok(Json(WellbeingScreenshotResponse {
        log_date,
        apps_upserted,
        apps,
    }))
}

// ---------------------------------------------------------------------------
// Asia/Kolkata time handling
// ---------------------------------------------------------------------------

/// Current wall-clock time in Asia/Kolkata, as a naive timestamp.
fn kolkata_now() -> NaiveDateTime {
    (Utc::now() + ChronoDuration::seconds(KOLKATA_OFFSET_SECS)).naive_utc()
}

/// Resolves `(log_date, local "HH:MM")`.
///
/// `log_date` defaults to the date of `current_local_time`, which itself
/// defaults to now in Asia/Kolkata.
fn resolve_times(
    log_date: Option<&str>,
    current_local_time: Option<&str>,
) -> Result<(String, String), ApiError> {
    let local_wall = match current_local_time.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) => parse_local_wall_clock(raw)?,
        None => kolkata_now(),
    };

    let resolved_date = match log_date.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) => NaiveDate::parse_from_str(raw, "%Y-%m-%d")
            .map_err(|_| ApiError::bad_request("`log_date` must be in YYYY-MM-DD format"))?,
        None => local_wall.date(),
    };

    Ok((
        resolved_date.format("%Y-%m-%d").to_string(),
        local_wall.format("%H:%M").to_string(),
    ))
}

/// `log_date` as `YYYY-MM-DD`, defaulting to today in Asia/Kolkata.
pub(crate) fn resolve_log_date(log_date: Option<&str>) -> Result<String, ApiError> {
    match log_date.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) => NaiveDate::parse_from_str(raw, "%Y-%m-%d")
            .map(|date| date.format("%Y-%m-%d").to_string())
            .map_err(|_| ApiError::bad_request("`log_date` must be in YYYY-MM-DD format")),
        None => Ok(kolkata_now().date().format("%Y-%m-%d").to_string()),
    }
}

/// Accepts RFC3339 (converted into Asia/Kolkata) or a naive
/// `YYYY-MM-DDTHH:MM[:SS]` value (already read as Kolkata local time).
fn parse_local_wall_clock(raw: &str) -> Result<NaiveDateTime, ApiError> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        let utc = parsed.with_timezone(&Utc);
        return Ok((utc + ChronoDuration::seconds(KOLKATA_OFFSET_SECS)).naive_utc());
    }

    const NAIVE_FORMATS: [&str; 4] = [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ];

    for format in NAIVE_FORMATS {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(raw, format) {
            return Ok(parsed);
        }
    }

    Err(ApiError::bad_request(
        "`current_local_time` must be RFC3339 or `YYYY-MM-DDTHH:MM[:SS]`",
    ))
}

// ---------------------------------------------------------------------------
// Shared HTTP client
// ---------------------------------------------------------------------------

static HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn http_client() -> Result<&'static reqwest::Client, ApiError> {
    if let Some(client) = HTTP_CLIENT.get() {
        return Ok(client);
    }

    let built = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(UPSTREAM_CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(UPSTREAM_TIMEOUT_SECS))
        .build()
        .map_err(|err| ApiError::internal(format!("failed to build HTTP client: {err}")))?;

    // A concurrent request may have won the race; either instance is fine.
    let _ = HTTP_CLIENT.set(built);

    HTTP_CLIENT
        .get()
        .ok_or_else(|| ApiError::internal("failed to initialise HTTP client"))
}

// ---------------------------------------------------------------------------
// Secret redaction
//
// The Gemini URL carries the API key as `?key=...`, and `reqwest::Error`
// renders that URL in its `Display` / `source` output. Every string that can
// reach a log line or an API response is therefore passed through
// `redact_secrets` first.
// ---------------------------------------------------------------------------

/// Replaces URL-like tokens (which may embed `?key=...`) with `[redacted]`.
fn redact_secrets(input: &str) -> String {
    let mut output = String::with_capacity(input.len());

    for (index, token) in input.split_whitespace().enumerate() {
        if index > 0 {
            output.push(' ');
        }

        let lowered = token.to_ascii_lowercase();
        if token.contains("://") || lowered.contains("key=") {
            output.push_str("[redacted]");
        } else {
            output.push_str(token);
        }
    }

    output
}

/// Describes a transport failure without ever echoing the request URL.
fn describe_transport_error(err: &reqwest::Error) -> String {
    let kind = if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connection error"
    } else if err.is_decode() {
        "decode error"
    } else if err.is_body() {
        "body error"
    } else if err.is_redirect() {
        "redirect error"
    } else {
        "transport error"
    };

    let mut detail = err.to_string();
    if let Some(source) = std::error::Error::source(err) {
        detail.push_str(": ");
        detail.push_str(&source.to_string());
    }

    let redacted = redact_secrets(truncate_chars(&detail, 180));

    if redacted.is_empty() {
        kind.to_string()
    } else {
        format!("{kind}: {redacted}")
    }
}

// ---------------------------------------------------------------------------
// Gemini call (shared by text extraction and screenshot OCR)
// ---------------------------------------------------------------------------

/// Status codes that indicate a transient upstream problem worth retrying.
fn is_retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

/// Sleeps for the backoff window associated with `attempt`.
async fn backoff(attempt: usize) {
    if let Some(delay_ms) = RETRY_BACKOFF_MS.get(attempt) {
        tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
    }
}

/// POSTs `body` to `models/{model}:generateContent` and returns the text of
/// the first candidate's parts.
///
/// Retries up to twice (250ms, then 750ms) on transport failures and on
/// 429/502/503/504. The request URL carries the API key in its query string,
/// so it is never logged and never included in an error string.
pub(crate) async fn call_gemini(
    api_key: &str,
    model: &str,
    body: Value,
) -> Result<String, ApiError> {
    let url = format!("{GEMINI_ENDPOINT}/{model}:generateContent");
    let client = http_client()?;

    let mut attempt: usize = 0;

    loop {
        let is_final_attempt = attempt + 1 >= MAX_ATTEMPTS;

        let sent = client
            .post(&url)
            .query(&[("key", api_key)])
            .json(&body)
            .send()
            .await;

        let response = match sent {
            Ok(response) => response,
            Err(err) => {
                let detail = describe_transport_error(&err);

                if is_final_attempt {
                    let message = format!(
                        "gemini request failed after {} attempts: {detail}",
                        attempt + 1
                    );
                    tracing::error!(attempt = attempt + 1, "{message}");
                    return Err(ApiError::upstream(message));
                }

                tracing::warn!(
                    attempt = attempt + 1,
                    "gemini request failed, retrying: {detail}"
                );
                backoff(attempt).await;
                attempt += 1;
                continue;
            }
        };

        let status = response.status();

        if status.is_success() {
            let raw_body = response.text().await.map_err(|err| {
                ApiError::upstream(format!(
                    "failed to read gemini response: {}",
                    describe_transport_error(&err)
                ))
            })?;
            return candidate_text(&raw_body);
        }

        if is_retryable_status(status) && !is_final_attempt {
            tracing::warn!(
                status = status.as_u16(),
                attempt = attempt + 1,
                "gemini returned a retryable status, retrying"
            );
            // Drain the body so the connection can go back to the pool.
            let _ = response.bytes().await;
            backoff(attempt).await;
            attempt += 1;
            continue;
        }

        let raw_body = match response.text().await {
            Ok(text) => text,
            Err(err) => describe_transport_error(&err),
        };
        let excerpt = redact_secrets(truncate_chars(&raw_body, ERROR_EXCERPT_CHARS));

        let message = format!("gemini returned HTTP {}: {excerpt}", status.as_u16());
        tracing::error!(
            status = status.as_u16(),
            attempt = attempt + 1,
            "{message}"
        );

        return Err(ApiError::upstream(message));
    }
}

/// Extracts the first candidate's text from a Gemini `generateContent` body.
fn candidate_text(raw_body: &str) -> Result<String, ApiError> {
    let envelope: Value = serde_json::from_str(raw_body)
        .map_err(|err| ApiError::upstream(format!("invalid gemini envelope JSON: {err}")))?;

    match collect_parts_text(&envelope) {
        Some(text) => Ok(text),
        None => {
            let reason = envelope
                .get("promptFeedback")
                .and_then(|feedback| feedback.get("blockReason"))
                .and_then(Value::as_str)
                .unwrap_or("no text parts in response");
            Err(ApiError::upstream(format!(
                "gemini returned no usable content ({reason})"
            )))
        }
    }
}

/// Concatenates every `text` part of the first candidate.
fn collect_parts_text(envelope: &Value) -> Option<String> {
    let parts = envelope
        .get("candidates")?
        .as_array()?
        .first()?
        .get("content")?
        .get("parts")?
        .as_array()?;

    let mut collected = String::new();
    for part in parts {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            collected.push_str(text);
        }
    }

    if collected.trim().is_empty() {
        None
    } else {
        Some(collected)
    }
}

/// Defensively strips ``` / ```json fences the model may still emit.
pub(crate) fn strip_code_fences(input: &str) -> &str {
    let mut text = input.trim();

    if let Some(rest) = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```JSON"))
        .or_else(|| text.strip_prefix("```"))
    {
        text = rest;
    }

    if let Some(rest) = text.strip_suffix("```") {
        text = rest;
    }

    text.trim()
}

/// Tolerates clients that send a full `data:image/png;base64,...` URL.
fn strip_data_url_prefix(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix("data:") {
        if let Some((_, data)) = rest.split_once(";base64,") {
            return data.trim();
        }
    }
    raw
}

// ---------------------------------------------------------------------------
// Extraction — free-form note
// ---------------------------------------------------------------------------

const SYSTEM_INSTRUCTION: &str = r#"You are LIFE.SYS's structured extraction engine. The user writes free-form notes about their day. Convert them into strict JSON matching the provided response schema.

Timezone rules:
- Every time mentioned refers to Asia/Kolkata (IST, UTC+05:30). Interpret all clocks in that timezone, never UTC.
- Output times as 24-hour `hour_slot` integers in 0..=23. 0 means 00:00-00:59; 23 means 23:00-23:59.

AM/PM disambiguation rules:
- For ambiguous values such as "9:00", "at 9", "7 in the evening", or "lunch at 1", resolve AM vs PM from the note itself before choosing a slot.
- Use, in priority order: an explicit am/pm marker; explicit day-part words (morning, afternoon, evening, night, midnight, noon, dawn, dusk); contextual anchors (breakfast, lunch, dinner, "woke up", "slept", "before work", "after gym"); then chronological flow and ordering of the sentences.
- Entries must not go backwards in time within a single day unless the note clearly jumps (e.g. after "next day" or "later that night").
- If no reliable evidence exists, choose the most plausible slot, keep the entry, and set `needs_review` to true. Set it to false whenever the resolution is well supported.
- Never invent hours that were not mentioned. Emit at most one entry per distinct hour_slot.

Field rules:
- `activity`: short normalised phrase, at most 80 characters.
- `category`: exactly one lowercase token from work, study, health, fitness, food, sleep, social, entertainment, chores, commute, planning, idle, other.
- `focus_score`: integer 1..=10 (10 = deep focus, 1 = fully distracted). Infer it; default to 5 when unclear.
- `distraction_mins`: integer >= 0, minutes of distraction inside that hour.
- `energy_level`: integer 1..=10, or null when unknown.
- `ideas`: only genuinely new ideas, todos, or insights. `title` at most 80 characters, `raw_idea` close to the user's wording, `tags` comma-separated lowercase.
- `books`: only reading updates. `pages_read` integer >= 0.
- `summary`: one or two plain-text sentences recapping the note.
- Use empty arrays for sections that do not apply. Respond with JSON only, matching the schema exactly."#;

async fn extract(
    api_key: &str,
    model: &str,
    log_date: &str,
    local_time: &str,
    text: &str,
) -> Result<IngestPayload, ApiError> {
    let user_prompt = format!(
        "Local date (Asia/Kolkata): {log_date}\nLocal time (Asia/Kolkata): {local_time}\n\nNote:\n{text}"
    );

    let body = json!({
        "systemInstruction": {
            "parts": [ { "text": SYSTEM_INSTRUCTION } ]
        },
        "contents": [
            {
                "role": "user",
                "parts": [ { "text": user_prompt } ]
            }
        ],
        "generationConfig": {
            "temperature": 0.2,
            "responseMimeType": "application/json",
            "responseSchema": response_schema()
        }
    });

    let extracted_text = call_gemini(api_key, model, body).await?;
    let cleaned = strip_code_fences(&extracted_text);

    serde_json::from_str::<IngestPayload>(cleaned).map_err(|err| {
        ApiError::upstream(format!(
            "gemini returned unexpected JSON structure: {err} (payload: {})",
            truncate_chars(cleaned, 400)
        ))
    })
}

fn response_schema() -> Value {
    json!({
        "type": "OBJECT",
        "properties": {
            "hourly_logs": {
                "type": "ARRAY",
                "items": {
                    "type": "OBJECT",
                    "properties": {
                        "hour_slot": {
                            "type": "INTEGER",
                            "description": "24-hour slot in Asia/Kolkata, 0..=23"
                        },
                        "activity": {
                            "type": "STRING",
                            "description": "Short normalised activity phrase, <= 80 chars"
                        },
                        "category": {
                            "type": "STRING",
                            "description": "One of: work, study, health, fitness, food, sleep, social, entertainment, chores, commute, planning, idle, other"
                        },
                        "focus_score": {
                            "type": "INTEGER",
                            "description": "Focus 1..=10"
                        },
                        "distraction_mins": {
                            "type": "INTEGER",
                            "description": "Minutes of distraction inside the hour, >= 0"
                        },
                        "energy_level": {
                            "type": "INTEGER",
                            "nullable": true,
                            "description": "Energy 1..=10, or null when unknown"
                        },
                        "needs_review": {
                            "type": "BOOLEAN",
                            "description": "True when the AM/PM hour resolution was genuinely ambiguous"
                        }
                    },
                    "required": [
                        "hour_slot",
                        "activity",
                        "category",
                        "focus_score",
                        "distraction_mins",
                        "needs_review"
                    ]
                }
            },
            "ideas": {
                "type": "ARRAY",
                "items": {
                    "type": "OBJECT",
                    "properties": {
                        "title": { "type": "STRING" },
                        "raw_idea": { "type": "STRING" },
                        "tags": { "type": "STRING" }
                    },
                    "required": ["title", "raw_idea", "tags"]
                }
            },
            "books": {
                "type": "ARRAY",
                "items": {
                    "type": "OBJECT",
                    "properties": {
                        "book_title": { "type": "STRING" },
                        "pages_read": { "type": "INTEGER" },
                        "key_takeaway": { "type": "STRING" }
                    },
                    "required": ["book_title", "pages_read", "key_takeaway"]
                }
            },
            "summary": { "type": "STRING" }
        },
        "required": ["hourly_logs", "ideas", "books", "summary"]
    })
}

// ---------------------------------------------------------------------------
// Extraction — Digital Wellbeing screenshot
// ---------------------------------------------------------------------------

const SYSTEM_INSTRUCTION_WELLBEING: &str = r#"You are LIFE.SYS's Digital Wellbeing OCR engine. The image is a screenshot of an Android "Digital Wellbeing" or iOS "Screen Time" screen listing per-app usage for a day.

Rules:
- Return every app row you can actually read, one entry per distinct app.
- `app_name`: the app's display name exactly as shown, trimmed, at most 60 characters. Never invent or rename apps.
- `minutes`: total time spent in that app for that day, as whole minutes. Convert "1h 12m" to 72 and "2h" to 120. If only seconds are shown, round to the nearest minute. Use 0 when the time is "0m" or "<1m". Never negative.
- `category`: exactly one lowercase token from social, entertainment, productivity, communication, games, news, shopping, finance, health, utilities, other. Infer it from what the app is; use "other" when unsure.
- Ignore rows that are not apps, such as totals, "Unlocks", "Notifications", "Pickups", charts, and section headers.
- If the screenshot is not a screen-time / wellbeing report, return an empty `apps` array.
- Respond with JSON only, matching the schema exactly."#;

async fn extract_wellbeing(
    api_key: &str,
    model: &str,
    log_date: &str,
    mime_type: &str,
    image_data: &str,
) -> Result<WellbeingPayload, ApiError> {
    let user_prompt = format!(
        "Local date (Asia/Kolkata): {log_date}\nExtract every app usage row from this Digital Wellbeing screenshot."
    );

    let body = json!({
        "systemInstruction": {
            "parts": [ { "text": SYSTEM_INSTRUCTION_WELLBEING } ]
        },
        "contents": [
            {
                "role": "user",
                "parts": [
                    { "text": user_prompt },
                    {
                        "inline_data": {
                            "mime_type": mime_type,
                            "data": image_data
                        }
                    }
                ]
            }
        ],
        "generationConfig": {
            "temperature": 0.1,
            "responseMimeType": "application/json",
            "responseSchema": wellbeing_response_schema()
        }
    });

    let extracted_text = call_gemini(api_key, model, body).await?;
    let cleaned = strip_code_fences(&extracted_text);

    serde_json::from_str::<WellbeingPayload>(cleaned).map_err(|err| {
        ApiError::upstream(format!(
            "gemini returned unexpected wellbeing JSON: {err} (payload: {})",
            truncate_chars(cleaned, 400)
        ))
    })
}

/// `responseSchema` must be an OBJECT at the root, so the app array is wrapped.
fn wellbeing_response_schema() -> Value {
    json!({
        "type": "OBJECT",
        "properties": {
            "apps": {
                "type": "ARRAY",
                "items": {
                    "type": "OBJECT",
                    "properties": {
                        "app_name": {
                            "type": "STRING",
                            "description": "App display name exactly as shown, <= 60 chars"
                        },
                        "minutes": {
                            "type": "INTEGER",
                            "description": "Minutes of usage for that day, >= 0"
                        },
                        "category": {
                            "type": "STRING",
                            "description": "One of: social, entertainment, productivity, communication, games, news, shopping, finance, health, utilities, other"
                        }
                    },
                    "required": ["app_name", "minutes", "category"]
                }
            }
        },
        "required": ["apps"]
    })
}

// ---------------------------------------------------------------------------
// Persistence — POST /api/log
// ---------------------------------------------------------------------------

async fn persist(
    pool: &SqlitePool,
    user_id: &str,
    log_date: &str,
    raw_text: &str,
    payload: &IngestPayload,
) -> Result<(u32, u32, u32), ApiError> {
    let updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);

    let mut tx = pool
        .begin()
        .await
        .map_err(|err| ApiError::internal(format!("failed to open transaction: {err}")))?;

    let mut upserted_hours: u32 = 0;
    for entry in &payload.hourly_logs {
        sqlx::query(
            r#"
            INSERT INTO hourly_logs (
                user_id, log_date, hour_slot, raw_text, activity, category,
                focus_score, distraction_mins, energy_level, needs_review, updated_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT (user_id, log_date, hour_slot) DO UPDATE SET
                raw_text         = excluded.raw_text,
                activity         = excluded.activity,
                category         = excluded.category,
                focus_score      = excluded.focus_score,
                distraction_mins = excluded.distraction_mins,
                energy_level     = excluded.energy_level,
                needs_review     = excluded.needs_review,
                updated_at       = excluded.updated_at
            "#,
        )
        .bind(user_id)
        .bind(log_date)
        .bind(i64::from(entry.hour_slot))
        .bind(raw_text)
        .bind(&entry.activity)
        .bind(&entry.category)
        .bind(i64::from(entry.focus_score))
        .bind(i64::from(entry.distraction_mins))
        .bind(entry.energy_level.map(i64::from))
        .bind(i64::from(entry.needs_review))
        .bind(&updated_at)
        .execute(&mut *tx)
        .await
        .map_err(|err| {
            ApiError::internal(format!(
                "failed to upsert hourly log {log_date}#{}: {err}",
                entry.hour_slot
            ))
        })?;

        upserted_hours = upserted_hours.saturating_add(1);
    }

    let mut ideas_added: u32 = 0;
    for idea in &payload.ideas {
        let title = idea.title.trim();
        let raw_idea = idea.raw_idea.trim();
        if title.is_empty() && raw_idea.is_empty() {
            continue;
        }

        let (title_value, body_value) = if title.is_empty() {
            (truncate_chars(raw_idea, 80).to_string(), raw_idea)
        } else {
            (
                title.to_string(),
                if raw_idea.is_empty() { title } else { raw_idea },
            )
        };

        sqlx::query(
            "INSERT INTO ideas (created_at, title, raw_idea, tags, status, user_id)
             VALUES (?1, ?2, ?3, ?4, 'seed', ?5)",
        )
        .bind(&updated_at)
        .bind(&title_value)
        .bind(body_value)
        .bind(idea.tags.trim())
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(|err| ApiError::internal(format!("failed to insert idea: {err}")))?;

        ideas_added = ideas_added.saturating_add(1);
    }

    let mut books_added: u32 = 0;
    for book in &payload.books {
        let book_title = book.book_title.trim();
        if book_title.is_empty() {
            continue;
        }

        sqlx::query(
            "INSERT INTO books (log_date, book_title, pages_read, key_takeaway, user_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(log_date)
        .bind(book_title)
        .bind(i64::from(book.pages_read))
        .bind(book.key_takeaway.trim())
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(|err| ApiError::internal(format!("failed to insert book: {err}")))?;

        books_added = books_added.saturating_add(1);
    }

    tx.commit()
        .await
        .map_err(|err| ApiError::internal(format!("failed to commit transaction: {err}")))?;

    Ok((upserted_hours, ideas_added, books_added))
}

// ---------------------------------------------------------------------------
// Persistence — POST /api/wellbeing-screenshot
// ---------------------------------------------------------------------------

async fn persist_wellbeing(
    pool: &SqlitePool,
    user_id: &str,
    log_date: &str,
    payload: &WellbeingPayload,
) -> Result<(u32, Vec<WellbeingAppEntry>), ApiError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|err| ApiError::internal(format!("failed to open transaction: {err}")))?;

    let mut upserted: u32 = 0;
    let mut persisted: Vec<WellbeingAppEntry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for app in &payload.apps {
        let app_name = app.app_name.trim();
        if app_name.is_empty() {
            continue;
        }

        // A single model response may repeat an app; keep the first occurrence.
        if !seen.insert(app_name.to_lowercase()) {
            continue;
        }

        let category = {
            let trimmed = app.category.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                default_category()
            } else {
                trimmed
            }
        };

        sqlx::query(
            "INSERT INTO wellbeing_apps (user_id, log_date, app_name, minutes, category)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (user_id, log_date, app_name) DO UPDATE SET
                 minutes  = excluded.minutes,
                 category = excluded.category",
        )
        .bind(user_id)
        .bind(log_date)
        .bind(app_name)
        .bind(i64::from(app.minutes))
        .bind(&category)
        .execute(&mut *tx)
        .await
        .map_err(|err| {
            ApiError::internal(format!(
                "failed to upsert wellbeing app {log_date}/{app_name}: {err}"
            ))
        })?;

        upserted = upserted.saturating_add(1);
        persisted.push(WellbeingAppEntry {
            app_name: app_name.to_string(),
            minutes: app.minutes,
            category,
        });
    }

    tx.commit()
        .await
        .map_err(|err| ApiError::internal(format!("failed to commit transaction: {err}")))?;

    Ok((upserted, persisted))
}

/// Char-safe truncation that never splits a UTF-8 sequence.
pub(crate) fn truncate_chars(input: &str, max_chars: usize) -> &str {
    match input.char_indices().nth(max_chars) {
        Some((index, _)) => &input[..index],
        None => input,
    }
}
