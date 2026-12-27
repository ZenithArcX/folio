//! Sprint 4 / Ticket 1.5 — Notes & Memories, single-day inspector, stats rollup.
//!
//! `POST /api/notes`  free-form note -> optional Gemini title/summary/tags
//! `GET  /api/notes`  list with optional date filter and LIKE search
//! `GET  /api/day`    everything recorded on one (Asia/Kolkata) date
//! `GET  /api/stats`  per-day green/red hours, distraction, wellbeing, notes

use axum::{
    extract::{rejection::JsonRejection, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Duration as ChronoDuration, NaiveDate, SecondsFormat, Utc};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
use sqlx::{FromRow, SqlitePool};

use crate::auth::extract_user_id;
use crate::ingest::{
    call_gemini, gemini_config, resolve_log_date, strip_code_fences, truncate_chars, ApiError,
};
use crate::sync::{BookRow, HourlyLogRow, IdeaRow, WellbeingAppRow};

/// Asia/Kolkata is a fixed UTC+05:30 offset (no DST).
const KOLKATA_OFFSET_SECS: i64 = 19_800;

/// Upper bound on rows returned by `GET /api/notes`.
const NOTES_LIMIT: i64 = 500;

/// Column list shared by the two `notes` SELECTs.
const NOTE_COLUMNS: &str =
    "id, log_date, title, raw_content, summary, tags, is_memory, created_at, updated_at";

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, FromRow)]
pub struct NoteRow {
    pub id: i64,
    pub log_date: String,
    pub title: String,
    pub raw_content: String,
    pub summary: String,
    pub tags: String,
    /// Stored as INTEGER; emitted as a JSON bool.
    #[serde(serialize_with = "flag_as_bool")]
    pub is_memory: i64,
    pub created_at: String,
    pub updated_at: String,
}

/// Renders an SQLite `INTEGER` flag as a JSON boolean.
fn flag_as_bool<S>(value: &i64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_bool(*value != 0)
}

// ---------------------------------------------------------------------------
// `POST /api/notes`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct CreateNoteRequest {
    /// Required, non-empty note body.
    pub raw_content: String,
    /// Optional headline; generated when blank and `summarize` is set.
    #[serde(default)]
    pub title: Option<String>,
    /// Optional `YYYY-MM-DD`; defaults to today in Asia/Kolkata.
    #[serde(default)]
    pub log_date: Option<String>,
    /// Optional comma-separated tags; generated when blank and `summarize` is set.
    #[serde(default)]
    pub tags: Option<String>,
    /// Marks the note as a memory; defaults to false.
    #[serde(default)]
    pub is_memory: Option<bool>,
    /// When true, Gemini fills any blank title/tags and always writes the summary.
    #[serde(default)]
    pub summarize: bool,
}

pub async fn post_notes(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    payload: Result<Json<CreateNoteRequest>, JsonRejection>,
) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    match handle_create(pool, user_id, payload).await {
        Ok(json) => json.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn handle_create(
    pool: SqlitePool,
    user_id: String,
    payload: Result<Json<CreateNoteRequest>, JsonRejection>,
) -> Result<Json<NoteRow>, ApiError> {
    let Json(req) = payload.map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;

    let raw_content = req.raw_content.trim();
    if raw_content.is_empty() {
        return Err(ApiError::bad_request(
            "`raw_content` must be a non-empty string",
        ));
    }

    let log_date = resolve_log_date(req.log_date.as_deref())?;
    let is_memory = req.is_memory.unwrap_or(false);

    let mut title = clean_optional(req.title.as_deref());
    let mut tags = clean_optional(req.tags.as_deref());
    let mut summary = String::new();

    if req.summarize {
        // Only touch the environment / network when summarisation was asked for.
        let (api_key, model) = gemini_config()?;
        let generated = summarize(&api_key, &model, &log_date, raw_content).await?;

        if title.is_empty() {
            title = generated.title.trim().to_string();
        }
        if tags.is_empty() {
            tags = generated.tags.trim().to_string();
        }
        summary = generated.summary.trim().to_string();
    }

    let title = truncate_chars(&title, 200).to_string();
    let tags = truncate_chars(&tags, 200).to_string();
    let summary = truncate_chars(&summary, 600).to_string();

    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);

    let mut tx = pool
        .begin()
        .await
        .map_err(|err| ApiError::internal(format!("failed to open transaction: {err}")))?;

    let inserted = sqlx::query(
        "INSERT INTO notes (
             user_id, log_date, title, raw_content, summary, tags, is_memory, created_at, updated_at
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )
    .bind(user_id.as_str())
    .bind(&log_date)
    .bind(&title)
    .bind(raw_content)
    .bind(&summary)
    .bind(&tags)
    .bind(i64::from(is_memory))
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await
    .map_err(|err| ApiError::internal(format!("failed to insert note: {err}")))?;

    let note_id = inserted.last_insert_rowid();

    let row: NoteRow = sqlx::query_as(&format!(
        "SELECT {NOTE_COLUMNS} FROM notes WHERE id = ?1"
    ))
    .bind(note_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|err| {
        ApiError::internal(format!("failed to read back note {note_id}: {err}"))
    })?;

    tx.commit()
        .await
        .map_err(|err| ApiError::internal(format!("failed to commit transaction: {err}")))?;

    Ok(Json(row))
}

/// Trimmed owned string, or `""` when absent.
fn clean_optional(raw: Option<&str>) -> String {
    raw.map(str::trim).unwrap_or("").to_string()
}

// ---------------------------------------------------------------------------
// Gemini summarisation (`summarize: true`)
// ---------------------------------------------------------------------------

/// Shape the model must return.
#[derive(Debug, Clone, Deserialize)]
struct GeneratedNote {
    #[serde(default)]
    title: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    tags: String,
}

const NOTE_SUMMARY_INSTRUCTION: &str = r#"You are LIFE.SYS's note archivist. The user gives one free-form note about their day. Reply with strict JSON matching the provided schema.

Rules:
- `title`: a plain-text headline, at most 80 characters, no surrounding quotes or trailing full stop.
- `summary`: one or two sentences stating what the note says. No first-person framing, no advice, no invented detail.
- `tags`: two to five lowercase tags, comma-separated, no spaces around the commas, no leading '#'.
- Preserve the note's own wording for names, tools, places and book titles.
- Times in the note are Asia/Kolkata (IST, UTC+05:30); keep any time you mention in that timezone.
- Respond with JSON only, matching the schema exactly."#;

async fn summarize(
    api_key: &str,
    model: &str,
    log_date: &str,
    raw_content: &str,
) -> Result<GeneratedNote, ApiError> {
    let user_prompt = format!(
        "Local date (Asia/Kolkata): {log_date}\n\nNote:\n{raw_content}"
    );

    let body = json!({
        "systemInstruction": {
            "parts": [ { "text": NOTE_SUMMARY_INSTRUCTION } ]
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
            "responseSchema": note_summary_schema()
        }
    });

    let extracted_text = call_gemini(api_key, model, body).await?;
    let cleaned = strip_code_fences(&extracted_text);

    serde_json::from_str::<GeneratedNote>(cleaned).map_err(|err| {
        ApiError::upstream(format!(
            "gemini returned unexpected note JSON: {err} (payload: {})",
            truncate_chars(cleaned, 200)
        ))
    })
}

fn note_summary_schema() -> Value {
    json!({
        "type": "OBJECT",
        "properties": {
            "title": {
                "type": "STRING",
                "description": "Headline, <= 80 characters"
            },
            "summary": {
                "type": "STRING",
                "description": "One or two plain-text sentences"
            },
            "tags": {
                "type": "STRING",
                "description": "Two to five lowercase comma-separated tags"
            }
        },
        "required": ["title", "summary", "tags"]
    })
}

// ---------------------------------------------------------------------------
// `GET /api/notes`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct NotesQuery {
    /// `YYYY-MM-DD`; restricts the list to a single day.
    #[serde(default)]
    pub log_date: Option<String>,
    /// Substring matched against title, raw_content, summary and tags.
    #[serde(default)]
    pub q: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct NotesResponse {
    pub notes: Vec<NoteRow>,
}

pub async fn get_notes(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    Query(params): Query<NotesQuery>,
) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    match handle_list(pool, user_id, params).await {
        Ok(json) => json.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn handle_list(
    pool: SqlitePool,
    user_id: String,
    params: NotesQuery,
) -> Result<Json<NotesResponse>, ApiError> {
    let log_date = match params.log_date.as_deref().map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) => Some(
            NaiveDate::parse_from_str(raw, "%Y-%m-%d")
                .map(|date| date.format("%Y-%m-%d").to_string())
                .map_err(|_| ApiError::bad_request("`log_date` must be in YYYY-MM-DD format"))?,
        ),
        None => None,
    };

    let pattern = params
        .q
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(like_pattern);

    let notes: Vec<NoteRow> = sqlx::query_as(
        r#"
        SELECT id, log_date, title, raw_content, summary, tags, is_memory, created_at, updated_at
        FROM notes
        WHERE user_id = ?1
          AND (?2 IS NULL OR log_date = ?2)
          AND (
                ?3 IS NULL
             OR title       LIKE ?3 ESCAPE '\'
             OR raw_content LIKE ?3 ESCAPE '\'
             OR summary     LIKE ?3 ESCAPE '\'
             OR tags        LIKE ?3 ESCAPE '\'
          )
        ORDER BY log_date DESC, id DESC
        LIMIT ?4
        "#,
    )
    .bind(user_id.as_str())
    .bind(log_date.as_deref())
    .bind(pattern.as_deref())
    .bind(NOTES_LIMIT)
    .fetch_all(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load notes: {err}")))?;

    Ok(Json(NotesResponse { notes }))
}

/// Wraps `raw` in `%…%`, escaping LIKE metacharacters so they match literally.
fn like_pattern(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len() + 2);
    escaped.push('%');
    for ch in raw.chars() {
        if ch == '\\' || ch == '%' || ch == '_' {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped.push('%');
    escaped
}

// ---------------------------------------------------------------------------
// `GET /api/day`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct DayQuery {
    /// `YYYY-MM-DD`; defaults to today in Asia/Kolkata.
    #[serde(default)]
    pub date: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DayResponse {
    pub log_date: String,
    pub hourly_logs: Vec<HourlyLogRow>,
    pub ideas: Vec<IdeaRow>,
    pub books: Vec<BookRow>,
    pub notes: Vec<NoteRow>,
    pub wellbeing_apps: Vec<WellbeingAppRow>,
}

pub async fn get_day(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    Query(params): Query<DayQuery>,
) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    match handle_day(pool, user_id, params).await {
        Ok(json) => json.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn handle_day(
    pool: SqlitePool,
    user_id: String,
    params: DayQuery,
) -> Result<Json<DayResponse>, ApiError> {
    let log_date = resolve_log_date(params.date.as_deref())?;

    let hourly_logs: Vec<HourlyLogRow> = sqlx::query_as(
        "SELECT id, log_date, hour_slot, raw_text, activity, category, focus_score,
                distraction_mins, energy_level, needs_review, updated_at
         FROM hourly_logs
         WHERE user_id = ?1 AND log_date = ?2
         ORDER BY hour_slot ASC",
    )
    .bind(user_id.as_str())
    .bind(&log_date)
    .fetch_all(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load hourly_logs: {err}")))?;

    let books: Vec<BookRow> = sqlx::query_as(
        "SELECT id, log_date, book_title, pages_read, key_takeaway
         FROM books
         WHERE user_id = ?1 AND log_date = ?2
         ORDER BY id DESC",
    )
    .bind(user_id.as_str())
    .bind(&log_date)
    .fetch_all(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load books: {err}")))?;

    let notes: Vec<NoteRow> = sqlx::query_as(
        "SELECT id, log_date, title, raw_content, summary, tags, is_memory, created_at, updated_at
         FROM notes
         WHERE user_id = ?1 AND log_date = ?2
         ORDER BY id DESC",
    )
    .bind(user_id.as_str())
    .bind(&log_date)
    .fetch_all(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load notes: {err}")))?;

    let wellbeing_apps: Vec<WellbeingAppRow> = sqlx::query_as(
        "SELECT id, log_date, app_name, minutes, category
         FROM wellbeing_apps
         WHERE user_id = ?1 AND log_date = ?2
         ORDER BY minutes DESC, app_name ASC",
    )
    .bind(user_id.as_str())
    .bind(&log_date)
    .fetch_all(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load wellbeing_apps: {err}")))?;

    // `ideas` has no `log_date`, so window it on `created_at` instead.
    let (window_start, window_end) = kolkata_day_window_utc(&log_date)?;

    let ideas: Vec<IdeaRow> = sqlx::query_as(
        "SELECT id, created_at, title, raw_idea, tags, status
         FROM ideas
         WHERE user_id = ?1 AND created_at >= ?2 AND created_at < ?3
         ORDER BY id DESC",
    )
    .bind(user_id.as_str())
    .bind(&window_start)
    .bind(&window_end)
    .fetch_all(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load ideas: {err}")))?;

    Ok(Json(DayResponse {
        log_date,
        hourly_logs,
        ideas,
        books,
        notes,
        wellbeing_apps,
    }))
}

/// `[start, end)` of an Asia/Kolkata day, expressed as UTC `…Z` strings.
///
/// The comparison relies on every timestamp being written by
/// `to_rfc3339_opts(SecondsFormat::Secs, true)`: fixed-width `YYYY-MM-DDTHH:MM:SSZ`,
/// which sorts lexicographically in chronological order.
fn kolkata_day_window_utc(log_date: &str) -> Result<(String, String), ApiError> {
    let day = NaiveDate::parse_from_str(log_date, "%Y-%m-%d")
        .map_err(|_| ApiError::bad_request("`date` must be in YYYY-MM-DD format"))?;

    let start_local = day
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| ApiError::internal("failed to build the start of the day"))?;

    let start_utc = start_local - ChronoDuration::seconds(KOLKATA_OFFSET_SECS);
    let end_utc = start_utc + ChronoDuration::days(1);

    Ok((
        start_utc.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        end_utc.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    ))
}

// ---------------------------------------------------------------------------
// `GET /api/stats`
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, FromRow)]
pub struct DayStats {
    pub log_date: String,
    /// Hours whose category counts as productive.
    pub green_hours: i64,
    /// Hours whose category counts as draining.
    pub red_hours: i64,
    pub distraction_mins: i64,
    pub wellbeing_mins: i64,
    pub notes_count: i64,
    /// True when at least one note for the day is flagged `is_memory`.
    #[serde(serialize_with = "flag_as_bool")]
    pub has_memory: i64,
}

#[derive(Debug, Serialize)]
pub struct StatsResponse {
    pub days: Vec<DayStats>,
}

pub async fn get_stats(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    match handle_stats(pool, user_id).await {
        Ok(json) => json.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn handle_stats(pool: SqlitePool, user_id: String) -> Result<Json<StatsResponse>, ApiError> {
    // Green: work, coding, study, fitness, health, reading, deep_work.
    // Red:   entertainment, distraction, social, gaming, other.
    // Categories outside both lists (food, sleep, chores, commute, planning,
    // idle, …) are counted in neither bucket.
    //
    // `days` is the union of every date that has hours, wellbeing rows or
    // notes, so a day with only a memory still appears.
    let days: Vec<DayStats> = sqlx::query_as(
        r#"
        WITH days AS (
            SELECT log_date FROM hourly_logs    WHERE user_id = ?1
            UNION
            SELECT log_date FROM wellbeing_apps WHERE user_id = ?1
            UNION
            SELECT log_date FROM notes          WHERE user_id = ?1
        ),
        hours AS (
            SELECT log_date,
                   SUM(CASE WHEN LOWER(category) IN (
                            'work', 'coding', 'study', 'fitness',
                            'health', 'reading', 'deep_work'
                        ) THEN 1 ELSE 0 END) AS green_hours,
                   SUM(CASE WHEN LOWER(category) IN (
                            'entertainment', 'distraction', 'social',
                            'gaming', 'other'
                        ) THEN 1 ELSE 0 END) AS red_hours,
                   SUM(distraction_mins) AS distraction_mins
            FROM hourly_logs
            WHERE user_id = ?1
            GROUP BY log_date
        ),
        apps AS (
            SELECT log_date, SUM(minutes) AS wellbeing_mins
            FROM wellbeing_apps
            WHERE user_id = ?1
            GROUP BY log_date
        ),
        memo AS (
            SELECT log_date,
                   COUNT(*) AS notes_count,
                   MAX(is_memory) AS has_memory
            FROM notes
            WHERE user_id = ?1
            GROUP BY log_date
        )
        SELECT d.log_date                    AS log_date,
               COALESCE(h.green_hours, 0)    AS green_hours,
               COALESCE(h.red_hours, 0)      AS red_hours,
               COALESCE(h.distraction_mins, 0) AS distraction_mins,
               COALESCE(a.wellbeing_mins, 0) AS wellbeing_mins,
               COALESCE(m.notes_count, 0)    AS notes_count,
               COALESCE(m.has_memory, 0)     AS has_memory
        FROM days d
        LEFT JOIN hours h ON h.log_date = d.log_date
        LEFT JOIN apps  a ON a.log_date = d.log_date
        LEFT JOIN memo  m ON m.log_date = d.log_date
        ORDER BY d.log_date DESC
        "#,
    )
    .bind(user_id.as_str())
    .fetch_all(&pool)
    .await
    .map_err(|err| ApiError::internal(format!("failed to load stats: {err}")))?;

    Ok(Json(StatsResponse { days }))
}
