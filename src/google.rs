//! Read-only Google Calendar + Tasks agenda for a single Kolkata day.
//!
//! The browser mints an OAuth access token (Calendar read-only, Tasks
//! read-only, plus Drive appdata for backups) and hands it to
//! `POST /api/google/token`; it is stored per user in `google_tokens` and used
//! only here. Missing or expired tokens answer with empty lists so the calendar
//! UI degrades quietly instead of showing an error.

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::auth::extract_user_id;
use crate::ingest::ApiError;

const CALENDAR_URL: &str = "https://www.googleapis.com/calendar/v3/calendars/primary/events";
const TASKS_URL: &str = "https://tasks.googleapis.com/tasks/v1/lists/@default/tasks";

/// Treat a token as expired this many seconds early, so it cannot lapse
/// between the check and Google's reply.
const TOKEN_SKEW_SECS: i64 = 60;

/// GIS tokens last an hour; used when the browser omits `expires_in`.
const DEFAULT_TOKEN_TTL_SECS: i64 = 3_300;

fn kolkata() -> FixedOffset {
    // UTC+05:30; `east_opt` only fails beyond ±24h.
    FixedOffset::east_opt(5 * 3600 + 1800).expect("Asia/Kolkata is UTC+05:30")
}

#[derive(Deserialize)]
pub(crate) struct TokenRequest {
    access_token: String,
    #[serde(default)]
    expires_in: Option<Value>,
    #[serde(default)]
    scope: Option<String>,
}

/// `POST /api/google/token` — persist the access token minted by the browser.
pub(crate) async fn store_token(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    Json(request): Json<TokenRequest>,
) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    let token = request.access_token.trim();
    if token.is_empty() {
        return bad_request("access_token is required");
    }

    let ttl = match request.expires_in.as_ref().and_then(seconds) {
        Some(value) if value > 0 => value,
        _ => DEFAULT_TOKEN_TTL_SECS,
    };
    let expires_at = Utc::now().timestamp() + ttl - TOKEN_SKEW_SECS;

    if let Err(err) = sqlx::query(
        "INSERT INTO google_tokens (user_id, access_token, expires_at, scope)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(user_id) DO UPDATE SET
             access_token = excluded.access_token,
             expires_at   = excluded.expires_at,
             scope        = excluded.scope",
    )
    .bind(&user_id)
    .bind(token)
    .bind(expires_at)
    .bind(request.scope.as_deref())
    .execute(&pool)
    .await
    {
        tracing::error!("failed to store the Google token for {user_id}: {err}");
        return ApiError::internal("could not store the Google token").into_response();
    }

    Json(json!({ "connected": true })).into_response()
}

#[derive(Deserialize)]
pub(crate) struct AgendaQuery {
    date: String,
}

/// `GET /api/google/agenda?date=YYYY-MM-DD` — that day's events and tasks.
pub(crate) async fn agenda(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    Query(query): Query<AgendaQuery>,
) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    let Ok(date) = NaiveDate::parse_from_str(query.date.trim(), "%Y-%m-%d") else {
        return bad_request("date must be YYYY-MM-DD");
    };

    let stored = sqlx::query_as::<_, (String, i64)>(
        "SELECT access_token, expires_at FROM google_tokens WHERE user_id = ?1",
    )
    .bind(&user_id)
    .fetch_optional(&pool)
    .await;

    let token = match stored {
        Ok(Some((token, expires_at))) if expires_at > Utc::now().timestamp() => token,
        Ok(Some(_)) => {
            // Expired: drop it so the UI reconnects instead of retrying a dead
            // token on every calendar tap.
            let _ = sqlx::query("DELETE FROM google_tokens WHERE user_id = ?1")
                .bind(&user_id)
                .execute(&pool)
                .await;

            return empty_agenda("expired").into_response();
        }
        Ok(None) => return empty_agenda("not-connected").into_response(),
        Err(err) => {
            tracing::error!("failed to read the Google token for {user_id}: {err}");
            return ApiError::internal("could not read the Google token").into_response();
        }
    };

    let day_start = format!("{date}T00:00:00+05:30");
    let day_end = format!("{}T00:00:00+05:30", date + Duration::days(1));

    // The Tasks API stores due dates and ignores the time part, so widen the
    // window and compare Kolkata calendar dates below.
    let tasks_min = format!("{}T00:00:00Z", date - Duration::days(1));
    let tasks_max = format!("{}T00:00:00Z", date + Duration::days(2));

    let client = reqwest::Client::new();
    let (events, tasks) = tokio::join!(
        fetch_events(&client, &token, &day_start, &day_end),
        fetch_tasks(&client, &token, &tasks_min, &tasks_max, date),
    );

    let mut expired = false;

    let events = match events {
        Ok(events) => events,
        Err(GoogleError::Unauthorized) => {
            expired = true;
            Vec::new()
        }
        Err(GoogleError::Other(err)) => {
            tracing::warn!("calendar request failed for {user_id}: {err}");
            Vec::new()
        }
    };

    let tasks = match tasks {
        Ok(tasks) => tasks,
        Err(GoogleError::Unauthorized) => {
            expired = true;
            Vec::new()
        }
        Err(GoogleError::Other(err)) => {
            tracing::warn!("tasks request failed for {user_id}: {err}");
            Vec::new()
        }
    };

    if expired {
        let _ = sqlx::query("DELETE FROM google_tokens WHERE user_id = ?1")
            .bind(&user_id)
            .execute(&pool)
            .await;

        return empty_agenda("expired").into_response();
    }

    Json(json!({
        "connected": true,
        "date": date.format("%Y-%m-%d").to_string(),
        "events": events,
        "tasks": tasks,
    }))
    .into_response()
}

enum GoogleError {
    Unauthorized,
    Other(String),
}

async fn fetch_events(
    client: &reqwest::Client,
    token: &str,
    time_min: &str,
    time_max: &str,
) -> Result<Vec<Value>, GoogleError> {
    let response = client
        .get(CALENDAR_URL)
        .bearer_auth(token)
        .query(&[
            ("timeMin", time_min),
            ("timeMax", time_max),
            ("singleEvents", "true"),
            ("orderBy", "startTime"),
            ("maxResults", "50"),
        ])
        .send()
        .await
        .map_err(|err| GoogleError::Other(err.to_string()))?;

    let status = response.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(GoogleError::Unauthorized);
    }
    if !status.is_success() {
        return Err(GoogleError::Other(format!("calendar responded {status}")));
    }

    let body: Value = response
        .json()
        .await
        .map_err(|err| GoogleError::Other(err.to_string()))?;

    let items = body
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    Ok(items.iter().filter_map(event_value).collect())
}

async fn fetch_tasks(
    client: &reqwest::Client,
    token: &str,
    due_min: &str,
    due_max: &str,
    date: NaiveDate,
) -> Result<Vec<Value>, GoogleError> {
    let response = client
        .get(TASKS_URL)
        .bearer_auth(token)
        .query(&[
            ("dueMin", due_min),
            ("dueMax", due_max),
            ("showCompleted", "true"),
            ("maxResults", "100"),
        ])
        .send()
        .await
        .map_err(|err| GoogleError::Other(err.to_string()))?;

    let status = response.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(GoogleError::Unauthorized);
    }
    if !status.is_success() {
        return Err(GoogleError::Other(format!("tasks responded {status}")));
    }

    let body: Value = response
        .json()
        .await
        .map_err(|err| GoogleError::Other(err.to_string()))?;

    let items = body
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut tasks: Vec<Value> = items
        .iter()
        .filter_map(|item| task_value(item, date))
        .collect();

    tasks.sort_by_key(|task| task.get("completed").and_then(Value::as_bool).unwrap_or(false));

    Ok(tasks)
}

fn event_value(item: &Value) -> Option<Value> {
    let start = item.get("start")?;
    let title = item
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("(no title)");

    let (when, all_day) = if let Some(raw) = start.get("dateTime").and_then(Value::as_str) {
        let begin = DateTime::parse_from_rfc3339(raw).ok();
        let finish = item
            .get("end")
            .and_then(|end| end.get("dateTime"))
            .and_then(Value::as_str)
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok());

        let when = match (begin, finish) {
            (Some(begin), Some(finish)) => format!(
                "{}\u{2013}{}",
                begin.with_timezone(&kolkata()).format("%H:%M"),
                finish.with_timezone(&kolkata()).format("%H:%M")
            ),
            (Some(begin), None) => begin
                .with_timezone(&kolkata())
                .format("%H:%M")
                .to_string(),
            _ => "\u{2014}".to_string(),
        };

        (when, false)
    } else {
        let day = start.get("date").and_then(Value::as_str)?;
        (format!("all day \u{00b7} {day}"), true)
    };

    Some(json!({
        "title": title,
        "when": when,
        "all_day": all_day,
        "location": item.get("location").and_then(Value::as_str),
        "link": item.get("htmlLink").and_then(Value::as_str),
    }))
}

fn task_value(item: &Value, date: NaiveDate) -> Option<Value> {
    let due = item.get("due").and_then(Value::as_str)?;
    let due_at = DateTime::parse_from_rfc3339(due).ok()?;
    let local = due_at.with_timezone(&kolkata());

    if local.date_naive() != date {
        return None;
    }

    Some(json!({
        "title": item.get("title").and_then(Value::as_str).unwrap_or("(untitled)"),
        "completed": item.get("status").and_then(Value::as_str) == Some("completed"),
        "notes": item.get("notes").and_then(Value::as_str),
    }))
}

/// Empty agenda used when there is nothing to fetch (or the token died).
fn empty_agenda(note: &str) -> Json<Value> {
    Json(json!({
        "connected": false,
        "note": note,
        "events": Vec::<Value>::new(),
        "tasks": Vec::<Value>::new(),
    }))
}

fn bad_request(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
}

/// GIS sends `expires_in` as a number, but tolerate a numeric string.
fn seconds(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|number| number as i64))
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}
