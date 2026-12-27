//! Google sign-in endpoints for the Folio front end.
//!
//! `POST /api/auth/google` exchanges a Google `id_token` for an `HttpOnly`
//! session cookie (see [`crate::auth`]), `GET /api/auth/me` reports the
//! signed-in user, and `POST /api/auth/logout` clears the cookie.

use std::{sync::OnceLock, time::Duration};

use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{Row, SqlitePool};

use crate::auth;

/// Google endpoint that validates an `id_token` and echoes its claims.
const GOOGLE_TOKENINFO_URL: &str = "https://oauth2.googleapis.com/tokeninfo";

/// Upper bound on a single token verification call.
const TOKEN_INFO_TIMEOUT: Duration = Duration::from_secs(10);

/// Request body for `POST /api/auth/google`.
#[derive(Debug, Deserialize)]
pub(crate) struct GoogleSignInRequest {
    id_token: String,
}

/// The user shape both auth endpoints return.
#[derive(Debug, Serialize)]
pub(crate) struct UserResponse {
    user_id: String,
    email: String,
    name: String,
    picture_url: String,
}

/// Subset of Google's tokeninfo claims that we rely on.
#[derive(Debug, Deserialize)]
struct TokenInfo {
    #[serde(default)]
    sub: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    picture: String,
    #[serde(default)]
    aud: String,
    #[serde(default)]
    exp: Option<Value>,
}

/// `POST /api/auth/google` — verify a Google id token and start a session.
pub(crate) async fn google_signin(
    State(pool): State<SqlitePool>,
    Json(body): Json<GoogleSignInRequest>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let expected_aud = google_client_id().ok_or_else(|| {
        fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "GOOGLE_CLIENT_ID is not configured",
        )
    })?;

    let info = verify_google_token(&body.id_token).await?;

    let user_id = info.sub.trim().to_owned();
    if user_id.is_empty() {
        return Err(fail(
            StatusCode::UNAUTHORIZED,
            "id_token carries no subject",
        ));
    }

    if info.aud != expected_aud {
        tracing::warn!(aud = %info.aud, "id_token audience mismatch");
        return Err(fail(
            StatusCode::UNAUTHORIZED,
            "id_token was not issued for this app",
        ));
    }

    let expiry = info
        .exp
        .as_ref()
        .and_then(value_as_i64)
        .ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "id_token has no expiry"))?;
    if expiry <= Utc::now().timestamp() {
        return Err(fail(StatusCode::UNAUTHORIZED, "id_token has expired"));
    }

    let email = info.email.trim().to_owned();
    let name = info.name.trim().to_owned();
    let picture_url = info.picture.trim().to_owned();
    let now = Utc::now().to_rfc3339();

    sqlx::query(
        "INSERT INTO users (user_id, email, name, picture_url, created_at, last_login) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?5) \
         ON CONFLICT(user_id) DO UPDATE SET \
             email = excluded.email, \
             name = excluded.name, \
             picture_url = excluded.picture_url, \
             last_login = excluded.last_login",
    )
    .bind(user_id.as_str())
    .bind(email.as_str())
    .bind(name.as_str())
    .bind(picture_url.as_str())
    .bind(now.as_str())
    .execute(&pool)
    .await
    .map_err(|err| {
        tracing::error!("failed to upsert user {user_id}: {err}");
        fail(StatusCode::INTERNAL_SERVER_ERROR, "could not save the user")
    })?;

    tracing::info!(user = %email, "google sign-in");

    // Built before `user_id` is moved into the response body.
    let cookie = match auth::issue_session(&pool, &user_id).await {
        Ok(cookie) => cookie,
        Err(err) => {
            tracing::error!("failed to create the session for {user_id}: {err}");
            return Err(fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not start the session",
            ));
        }
    };

    let mut response = Json(UserResponse {
        user_id,
        email,
        name,
        picture_url,
    })
    .into_response();

    if let Some(cookie) = cookie {
        let value = HeaderValue::from_str(&cookie).map_err(|err| {
            tracing::error!("invalid session cookie header: {err}");
            fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not issue the session cookie",
            )
        })?;
        response.headers_mut().insert(header::SET_COOKIE, value);
    }

    Ok(response)
}

/// `GET /api/auth/me` — report the user behind the session cookie.
pub(crate) async fn me(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
) -> Result<Json<UserResponse>, (StatusCode, Json<Value>)> {
    let user_id = auth::extract_user_id(&headers)
        .map_err(|_| fail(StatusCode::UNAUTHORIZED, "not signed in"))?;

    let row = sqlx::query("SELECT email, name, picture_url FROM users WHERE user_id = ?1")
        .bind(user_id.as_str())
        .fetch_optional(&pool)
        .await
        .map_err(|err| {
            tracing::error!("failed to load user {user_id}: {err}");
            fail(StatusCode::INTERNAL_SERVER_ERROR, "could not load the user")
        })?;

    let Some(row) = row else {
        return Err(fail(StatusCode::UNAUTHORIZED, "not signed in"));
    };

    Ok(Json(UserResponse {
        user_id,
        email: row.try_get::<String, _>("email").unwrap_or_default(),
        name: row.try_get::<String, _>("name").unwrap_or_default(),
        picture_url: row.try_get::<String, _>("picture_url").unwrap_or_default(),
    }))
}

/// `POST /api/auth/logout` — drop the session row and clear the cookie.
pub(crate) async fn logout(State(pool): State<SqlitePool>, headers: HeaderMap) -> Response {
    if let Some(token) = auth::session_cookie(&headers) {
        if let Err(err) = sqlx::query("DELETE FROM sessions WHERE token = ?1")
            .bind(token)
            .execute(&pool)
            .await
        {
            tracing::warn!("failed to delete the session: {err}");
        }
    }

    let mut response = StatusCode::NO_CONTENT.into_response();

    match HeaderValue::from_str(&auth::clear_session_cookie_header()) {
        Ok(value) => {
            response.headers_mut().insert(header::SET_COOKIE, value);
        }
        Err(err) => tracing::error!("invalid clear-cookie header: {err}"),
    }

    response
}

/// Asks Google's tokeninfo endpoint to validate `id_token`.
async fn verify_google_token(id_token: &str) -> Result<TokenInfo, (StatusCode, Json<Value>)> {
    let token = id_token.trim();
    if token.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "id_token is required"));
    }

    let response = http_client()
        .get(GOOGLE_TOKENINFO_URL)
        .query(&[("id_token", token)])
        .timeout(TOKEN_INFO_TIMEOUT)
        .send()
        .await
        .map_err(|err| {
            tracing::error!("google tokeninfo request failed: {err}");
            fail(
                StatusCode::BAD_GATEWAY,
                "could not reach Google to verify the id_token",
            )
        })?;

    if !response.status().is_success() {
        tracing::warn!(status = %response.status(), "google rejected the id_token");
        return Err(fail(
            StatusCode::UNAUTHORIZED,
            "Google rejected the id_token",
        ));
    }

    let body = response.text().await.map_err(|err| {
        tracing::error!("could not read the tokeninfo response: {err}");
        fail(
            StatusCode::BAD_GATEWAY,
            "could not read Google's response",
        )
    })?;

    serde_json::from_str(&body).map_err(|err| {
        tracing::error!("tokeninfo returned unexpected JSON: {err}");
        fail(
            StatusCode::BAD_GATEWAY,
            "Google returned an unexpected response",
        )
    })
}

/// Shared HTTP client for outbound auth calls.
fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(TOKEN_INFO_TIMEOUT)
            .build()
            .unwrap_or_else(|err| {
                tracing::warn!("could not build the shared HTTP client: {err}");
                reqwest::Client::new()
            })
    })
}

/// Reads `GOOGLE_CLIENT_ID`, treating blank values as absent.
fn google_client_id() -> Option<String> {
    std::env::var("GOOGLE_CLIENT_ID")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Coerces a JSON claim to an integer; tokeninfo returns numbers as strings.
fn value_as_i64(value: &Value) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(number);
    }

    value.as_str()?.trim().parse::<i64>().ok()
}

/// Builds an error response in the `{ "error": … }` shape the UI expects.
fn fail(status: StatusCode, message: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": message })))
}
