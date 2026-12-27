//! Per-entry deletes, scoped strictly to the authenticated user.
//!
//! `DELETE /api/logs/{id}`   -> hourly_logs
//! `DELETE /api/notes/{id}`  -> notes
//! `DELETE /api/ideas/{id}`  -> ideas
//! `DELETE /api/books/{id}`  -> books
//!
//! Every statement filters on `user_id`, so an id belonging to another user is
//! indistinguishable from a missing row: both answer 404.

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use sqlx::SqlitePool;

use crate::auth::extract_user_id;
use crate::ingest::ApiError;

/// `DELETE /api/logs/{id}`
pub async fn delete_log(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    remove(pool, headers, "hourly_logs", id).await
}

/// `DELETE /api/notes/{id}`
pub async fn delete_note(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    remove(pool, headers, "notes", id).await
}

/// `DELETE /api/ideas/{id}`
pub async fn delete_idea(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    remove(pool, headers, "ideas", id).await
}

/// `DELETE /api/books/{id}`
pub async fn delete_book(
    State(pool): State<SqlitePool>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    remove(pool, headers, "books", id).await
}

/// `table` is always one of the literals above, never user input.
async fn remove(pool: SqlitePool, headers: HeaderMap, table: &'static str, id: i64) -> Response {
    let user_id = match extract_user_id(&headers) {
        Ok(user_id) => user_id,
        Err(err) => return err.into_response(),
    };

    let statement = format!("DELETE FROM {table} WHERE id = ?1 AND user_id = ?2");

    match sqlx::query(&statement)
        .bind(id)
        .bind(user_id.as_str())
        .execute(&pool)
        .await
    {
        Ok(result) if result.rows_affected() == 0 => {
            ApiError::not_found(format!("no {table} row with id {id}")).into_response()
        }
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            ApiError::internal(format!("failed to delete {table} row {id}: {err}")).into_response()
        }
    }
}
